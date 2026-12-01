//! Index writing: the only module allowed to modify a collection database.
//!
//! Two invariants:
//!   1. Slow work (reading files, hashing, HTTP embedding) happens *outside*
//!      any transaction. `BEGIN IMMEDIATE` around a network call makes every
//!      sibling writer fail after the busy timeout.
//!   2. Vectors are keyed by content, not by chunk id. Re-flowing a note must
//!      not invalidate the embeddings of paragraphs that did not change.

use crate::chunk::{breadcrumb, chunk_body_for, ChunkOptions};
use crate::model::{Chunk, Doc};
use crate::parse::{parse_document, sha256_hex};
use crate::scan::{scan, ScanOptions};
use crate::schema::{get_meta, open_rw, profile_hash, upsert_meta};
use crate::tokenize::index_text;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct IndexReport {
    pub scanned: usize,
    pub indexed: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub chunks_written: usize,
    pub chunks_reused: usize,
    pub embedded: usize,
    pub errors: usize,
    /// First failure message, surfaced by the CLI so a silent skip is visible.
    pub first_error: Option<String>,
}

/// Everything the writer needs that is not derived from the vault.
pub struct IndexPlan<'a> {
    pub vault_root: &'a Path,
    pub db_path: &'a Path,
    pub collection: &'a str,
    pub scan: ScanOptions,
    pub chunk: ChunkOptions,
    pub dims: usize,
    pub quant: &'a str,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    /// When set, missing embeddings are computed after the structural pass.
    pub embed: Option<EmbedPass<'a>>,
}

/// Embedding work, deliberately executed outside any transaction.
pub struct EmbedPass<'a> {
    pub embedder: &'a crate::provider::Embedder,
    /// Storage dimension (after optional MRL truncation).
    pub dims: usize,
    pub quant: &'a str,
    /// Number of batches in flight at once.
    pub concurrency: usize,
}

/// Version of the *derived* chunk/vector semantics.
///
/// Bump this whenever a change alters what a stored chunk row means — chunk
/// boundaries, the text a chunk contains, or the line numbers it reports — but
/// not when only the reader changes. The incremental pass trusts
/// `(mtime, size)` to skip a file, and `doc_hash` to skip a rewrite, and both are
/// blind to "the indexer now produces different rows for the same bytes": after
/// a parser fix every document is byte-identical to what was indexed before, so
/// without a format revision the stale rows survive forever and the fix appears
/// to do nothing.
///
/// Vectors are keyed on chunk text hash, so a revision re-reads and re-chunks
/// every document while re-embedding only the chunks whose text actually
/// changed. That keeps a correctness fix from turning into a full re-embed.
pub const FORMAT_REV: &str = "2";

/// Largest Markdown file the indexer reads. A note this size is an export or a
/// log, not a note; reading it whole (plus per-character offsets for chunking)
/// would cost several times its size in memory. Skipped files are counted in
/// `errors` and named in `first_error`, never dropped silently.
pub const MAX_DOC_BYTES: u64 = 64 * 1024 * 1024;

pub fn index_collection(plan: &IndexPlan<'_>) -> Result<IndexReport> {
    let mut report = IndexReport::default();
    let conn = open_rw(plan.db_path, plan.dims, plan.quant)?;

    // A format revision invalidates the *content* shortcuts, not the profile:
    // the same provider/model can still answer, it just has to be re-chunked.
    let format_changed = get_meta(&conn, "format_rev").as_deref() != Some(FORMAT_REV);

    let want_profile = profile_hash(plan.provider_id, plan.model_id, plan.dims, plan.quant);
    if let Some(existing) = get_meta(&conn, "profile_hash") {
        if existing != want_profile {
            anyhow::bail!(
                "collection `{}` was built with profile {} but this run wants {}. \
                 Delete {} and re-index, or restore the previous provider settings.",
                plan.collection,
                existing.get(..12).unwrap_or(&existing),
                &want_profile[..12],
                plan.db_path.display()
            );
        }
    }
    upsert_meta(&conn, "profile_hash", &want_profile)?;
    upsert_meta(&conn, "collection", plan.collection)?;
    upsert_meta(&conn, "provider", plan.provider_id)?;
    upsert_meta(&conn, "model", plan.model_id)?;
    upsert_meta(&conn, "dims", &plan.dims.to_string())?;
    upsert_meta(&conn, "quant", plan.quant)?;

    let files = scan(plan.vault_root, &plan.scan);
    report.scanned = files.len();

    let mut known: HashMap<String, (String, i64, i64)> = HashMap::new();
    {
        // Active rows only. A soft-deleted row kept its old mtime/size/hash, so
        // a file moved away and back again matched the "unchanged" shortcuts
        // and stayed out of the index for good (and every idle run re-reported
        // it as `removed`).
        let mut stmt =
            conn.prepare("SELECT path, doc_hash, mtime, size FROM docs WHERE active = 1")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (p, h, m, s) = row?;
            known.insert(p, (h, m, s));
        }
    }

    let seen: std::collections::HashSet<String> = files.iter().map(|f| f.rel.clone()).collect();

    for f in &files {
        let meta = match std::fs::metadata(&f.abs) {
            Ok(m) => m,
            Err(e) => {
                report.errors += 1;
                report.first_error.get_or_insert(format!("{}: stat: {e}", f.rel));
                continue;
            }
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;

        if let Some((_, kmtime, ksize)) = known.get(&f.rel) {
            if *kmtime == mtime && *ksize == size && !format_changed {
                report.unchanged += 1;
                continue;
            }
        }
        if meta.len() > MAX_DOC_BYTES {
            report.errors += 1;
            report.first_error.get_or_insert(format!(
                "{}: {} bytes exceeds the {} byte limit; not indexed",
                f.rel,
                meta.len(),
                MAX_DOC_BYTES
            ));
            continue;
        }

        let raw = match std::fs::read_to_string(&f.abs) {
            Ok(r) => r,
            Err(e) => {
                report.errors += 1;
                report.first_error.get_or_insert(format!("{}: read: {e}", f.rel));
                continue;
            }
        };
        let doc = parse_document(&f.rel, &raw, mtime, size);

        if let Some((hash, _, _)) = known.get(&f.rel) {
            if *hash == doc.doc_hash && !format_changed {
                // Content identical: refresh mtime only, keep all embeddings.
                // A failed refresh is harmless (the file is re-hashed next run)
                // but still reported, not swallowed.
                if let Err(e) = conn.execute(
                    "UPDATE docs SET mtime=?2, size=?3 WHERE path=?1",
                    params![f.rel, mtime, size],
                ) {
                    report.errors += 1;
                    report.first_error.get_or_insert(format!("{}: refresh mtime: {e}", f.rel));
                }
                report.unchanged += 1;
                continue;
            }
            report.updated += 1;
        } else {
            report.indexed += 1;
        }

        match write_document(&conn, &doc, &plan.chunk, plan) {
            Ok((written, reused)) => {
                report.chunks_written += written;
                report.chunks_reused += reused;
            }
            Err(e) => {
                report.errors += 1;
                report.first_error.get_or_insert(format!("{}: {e:#}", f.rel));
            }
        }
    }

    // Soft-delete documents that vanished from the scan.
    for path in known.keys() {
        if !seen.contains(path) {
            delete_document(&conn, path)?;
            report.removed += 1;
        }
    }
    let document_errors = report.errors;

    if let Some(pass) = &plan.embed {
        report.embedded = embed_missing(&conn, pass, plan.dims, plan.quant, &mut report)?;
    }

    // `built_at` is the time the index content last changed, not the time a
    // new file last appeared.
    if report.indexed + report.updated + report.removed + report.embedded > 0
        || get_meta(&conn, "built_at").is_none()
    {
        upsert_meta(&conn, "built_at", &now_iso())?;
    }

    // Record the revision only after every document was rewritten under it. A
    // crash midway, or a document that failed, leaves the old value, so the
    // next run redoes the migration instead of trusting a half-rebuilt
    // collection (a failed document keeps its old mtime and would otherwise be
    // skipped as unchanged forever).
    if document_errors == 0 {
        upsert_meta(&conn, "format_rev", FORMAT_REV)?;
    }

    Ok(report)
}

/// Write one document: replace its chunks, reuse vectors whose `vhash` already
/// exists anywhere in this collection database.
fn write_document(
    conn: &Connection,
    doc: &Doc,
    chunk_opts: &ChunkOptions,
    plan: &IndexPlan<'_>,
) -> Result<(usize, usize)> {
    let mut chunks = chunk_body_for(&doc.path, &doc.body, *chunk_opts);
    // Chunk offsets are body-relative; shift them into file coordinates so a
    // reported `line_start` can actually be opened at that line.
    let shift = doc.body_first_line.saturating_sub(1);
    if shift > 0 {
        for c in &mut chunks {
            c.line_start += shift;
            c.line_end += shift;
        }
    }

    let mut reused = 0usize;
    let mut written = 0usize;

    let tx = conn.unchecked_transaction()?;

    // Upsert the document row first: the incremental pass keys off it, and a
    // document with zero chunks still has to be recorded or it will be
    // re-read on every run.
    tx.execute(
        "INSERT INTO docs(path, title, doc_hash, mtime, size, active, indexed_at)
         VALUES(?1, ?2, ?3, ?4, ?5, 1, ?6)
         ON CONFLICT(path) DO UPDATE SET
            title = excluded.title,
            doc_hash = excluded.doc_hash,
            mtime = excluded.mtime,
            size = excluded.size,
            active = 1,
            indexed_at = excluded.indexed_at",
        params![
            doc.path,
            doc.title,
            doc.doc_hash,
            doc.mtime,
            doc.size,
            now_iso()
        ],
    )?;

    // Stash this document's own vectors before deleting them.
    //
    // Reuse below is keyed on `vhash` (a hash of the chunk text), and the rows
    // holding those hashes belong to *this* path — which is exactly what the
    // delete is about to remove. Without this step a re-chunked document can only
    // reuse vectors from *another* document with identical text, so a change to
    // one chunk's text re-embeds the whole file. Collect first, then delete.
    let mut own_vectors: std::collections::HashMap<String, Vec<u8>> =
        std::collections::HashMap::new();
    if plan.embed_enabled() {
        let wanted: Vec<String> = chunks
            .iter()
            .map(|c| vector_hash(plan, &c.text_hash))
            .collect();
        if !wanted.is_empty() {
            let mut stmt = tx.prepare(
                "SELECT v.vhash, e.embedding
                   FROM vectors v
                   JOIN chunks c ON c.chunk_id = v.chunk_id
                   JOIN vec e ON e.rowid = v.rowid
                  WHERE c.path = ?1",
            )?;
            let rows = stmt.query_map([doc.path.as_str()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows.flatten() {
                own_vectors.insert(row.0, row.1);
            }
        }
    }

    // Remove previous rows for this path. FTS is contentless, so it must be
    // deleted explicitly and *before* the chunk rows so the join still works.
    delete_chunk_rows(&tx, &doc.path)?;

    let tags = doc.frontmatter.tags.join(" ");
    let meta_json = serde_json::json!({
        "tags": doc.frontmatter.tags,
        "status": doc.frontmatter.status,
        "confidence": doc.frontmatter.confidence,
        "source_type": doc.frontmatter.source_type,
        "date": doc.frontmatter.date,
        "updated": doc.frontmatter.updated,
        "valid_from": doc.frontmatter.valid_from,
        "valid_until": doc.frontmatter.valid_until,
        "extra": doc.frontmatter.extra,
    })
    .to_string();

    for chunk in &chunks {
        let vhash = vector_hash(plan, &chunk.text_hash);
        let rowid = insert_chunk(&tx, doc, chunk, &meta_json, &tags)?;
        insert_fts(&tx, rowid, doc, chunk, &tags)?;
        written += 1;

        // Reuse an existing vector for identical content, elsewhere in the db.
        // "No such row" is the normal miss; any other error is a real failure.
        let existing: Option<i64> = tx
            .query_row(
                "SELECT rowid FROM vectors WHERE vhash = ?1 AND rowid IN (SELECT rowid FROM vec)",
                [vhash.as_str()],
                |r| r.get(0),
            )
            .optional()
            .context("look up a reusable vector")?;
        match existing {
            Some(src) => {
                tx.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk.chunk_id, vhash],
                )?;
                if plan.embed_enabled() {
                    // Copy the stored vector blob rather than re-embedding.
                    //
                    // `.ok()` used to hide a failure here: the chunk was still
                    // reported as `reused`, but the `vec` row never appeared, so
                    // the vector arm could never return it and the only symptom
                    // was a silently degraded answer. Fail loudly instead.
                    let copy_sql = format!(
                        "INSERT INTO vec(rowid, embedding)
                         SELECT ?1, {} FROM vec WHERE rowid = ?2",
                        crate::vector::stored_expr_for(plan.quant, "embedding")
                    );
                    let copied = tx
                        .execute(&copy_sql, params![rowid, src])
                        .with_context(|| {
                            format!("copy vector for chunk {}", chunk.chunk_id)
                        })?;
                    if copied == 0 {
                        anyhow::bail!(
                            "vector row {src} for chunk {} vanished before it could be reused",
                            chunk.chunk_id
                        );
                    }
                }
                reused += 1;
            }
            None if own_vectors.get(&vhash).is_some() => {
                // Same text as this document's own previous chunk: the vector is
                // still correct even though the row is gone.
                tx.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk.chunk_id, vhash],
                )?;
                if let Some(blob) = own_vectors.get(&vhash) {
                    // Same rule as the cross-document copy above: a failed blob
                    // write must never be counted as a successful reuse, and the
                    // stored blob has to be re-typed with `vec_int8`; a bare
                    // blob would be read as float32 and rejected.
                    let restore_sql = format!(
                        "INSERT INTO vec(rowid, embedding) VALUES(?1, {})",
                        crate::vector::stored_expr_for(plan.quant, "?2")
                    );
                    tx.execute(&restore_sql, params![rowid, blob.as_slice()])
                        .with_context(|| {
                            format!("restore own vector for chunk {}", chunk.chunk_id)
                        })?;
                }
                reused += 1;
            }
            None => {
                tx.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk.chunk_id, vhash],
                )?;
            }
        }
    }

    tx.commit()?;
    Ok((written, reused))
}

impl IndexPlan<'_> {
    fn embed_enabled(&self) -> bool {
        self.provider_id != "none" && !self.model_id.is_empty()
    }
}

/// Compute embeddings for chunks that do not have a vector row yet.
///
/// Reads happen first, the HTTP batch happens outside any transaction, and only
/// the finished vectors are written — so a network failure leaves the index in a
/// valid state with fewer vectors, never with half-written rows.
fn embed_missing(
    conn: &Connection,
    pass: &EmbedPass<'_>,
    dims: usize,
    quant: &str,
    report: &mut IndexReport,
) -> Result<usize> {
    let concurrency = pass.concurrency.clamp(1, 16);
    let batch = pass.embedder.batch_size();
    let mut total = 0usize;
    let mut round = 0usize;

    loop {
        // Pull a round's worth of work, then embed it in parallel. Reading and
        // writing stay on this thread; only the HTTP calls are concurrent, so
        // there is no database threading to reason about.
        let want = batch * concurrency;
        let pending = crate::vector::chunks_missing_vectors(conn, want)?;
        if pending.is_empty() {
            break;
        }
        round += 1;
        if round > 10_000 {
            report.first_error.get_or_insert("embedding loop exceeded 10k rounds".into());
            report.errors += 1;
            break;
        }

        let chunks: Vec<Vec<(i64, String, String)>> = pending
            .chunks(batch)
            .map(|c| c.to_vec())
            .collect();

        let results: Vec<Result<Vec<Vec<f32>>>> = std::thread::scope(|sc| {
            let mut handles = Vec::with_capacity(chunks.len());
            for group in &chunks {
                let embedder = pass.embedder;
                let texts: Vec<String> = group.iter().map(|(_, _, t)| t.clone()).collect();
                handles.push(sc.spawn(move || embedder.embed_documents(&texts)));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("embedding worker panicked"))))
                .collect()
        });

        let mut failed = false;
        for (group, result) in chunks.iter().zip(results.into_iter()) {
            match result {
                Ok(vectors) => {
                    let items: Vec<(i64, Vec<f32>)> = group
                        .iter()
                        .zip(vectors.into_iter())
                        .map(|((rowid, _, _), mut v)| {
                            if dims < v.len() {
                                v = crate::vector::truncate_normalized(&v, dims);
                            } else {
                                crate::vector::normalize(&mut v);
                            }
                            (*rowid, v)
                        })
                        .collect();
                    total += crate::vector::write_embeddings(conn, dims, quant, &items)?;
                }
                Err(err) => {
                    failed = true;
                    report.first_error.get_or_insert(format!("embedding: {err:#}"));
                    report.errors += 1;
                }
            }
        }
        if failed {
            break;
        }
    }
    Ok(total)
}

pub fn vector_hash(plan: &IndexPlan<'_>, text_hash: &str) -> String {
    sha256_hex(format!("{}|{}|{}|{}", plan.provider_id, plan.model_id, plan.dims, text_hash).as_bytes())
}

fn insert_chunk(
    conn: &Connection,
    doc: &Doc,
    chunk: &Chunk,
    meta_json: &str,
    _tags: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            chunk.chunk_id,
            doc.path,
            chunk.seq as i64,
            chunk.line_start as i64,
            chunk.line_end as i64,
            chunk.heading,
            meta_json,
            chunk.text,
            chunk.text_hash
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn insert_fts(
    conn: &Connection,
    rowid: i64,
    doc: &Doc,
    chunk: &Chunk,
    tags: &str,
) -> Result<()> {
    // The breadcrumb header is indexed but not stored in `chunks.text`, so the
    // snippet built later always shows the reader real prose.
    let body = format!(
        "{}{}",
        breadcrumb(
            &doc.path,
            chunk.heading.as_deref(),
            doc.frontmatter.get("date"),
            &meta_summary(&doc.frontmatter),
        ),
        chunk.text
    );
    conn.execute(
        "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            rowid,
            chunk.chunk_id,
            index_text(&doc.path),
            index_text(doc.title.as_deref().unwrap_or("")),
            index_text(chunk.heading.as_deref().unwrap_or("")),
            index_text(&body),
            index_text(tags)
        ],
    )?;
    Ok(())
}

fn meta_summary(fm: &crate::model::Frontmatter) -> String {
    let mut parts = Vec::new();
    if let Some(t) = fm.get("type") {
        parts.push(format!("type={t}"));
    }
    if let Some(s) = &fm.status {
        parts.push(format!("status={s}"));
    }
    if let Some(c) = &fm.confidence {
        parts.push(format!("confidence={c}"));
    }
    if let Some(s) = &fm.source_type {
        parts.push(format!("source_type={s}"));
    }
    parts.join(" · ")
}

/// Remove every chunk of `path` together with its FTS row, vector map row and
/// stored vector, inside the caller's transaction.
///
/// FTS is contentless, so it must be deleted explicitly and *before* the chunk
/// rows. Each delete propagates its error: these used to be `.ok()`, so a
/// failed `vec` delete left an orphan vector the transaction then committed.
fn delete_chunk_rows(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare("SELECT id, chunk_id FROM chunks WHERE path = ?1")?;
        let it = stmt.query_map([path], |r| Ok((r.get(0)?, r.get(1)?)))?;
        it.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (rowid, cid) in rows {
        tx.execute("DELETE FROM fts WHERE rowid = ?1", [rowid])
            .with_context(|| format!("delete fts row of {cid}"))?;
        tx.execute(
            "DELETE FROM vec WHERE rowid = (SELECT rowid FROM vectors WHERE chunk_id = ?1)",
            [cid.as_str()],
        )
        .with_context(|| format!("delete vector of {cid}"))?;
        tx.execute("DELETE FROM vectors WHERE chunk_id = ?1", [cid.as_str()])
            .with_context(|| format!("delete vector map row of {cid}"))?;
    }
    tx.execute("DELETE FROM chunks WHERE path = ?1", [path])?;
    Ok(())
}

fn delete_document(conn: &Connection, path: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    delete_chunk_rows(&tx, path)?;
    tx.execute("UPDATE docs SET active = 0 WHERE path = ?1", [path])?;
    tx.commit()?;
    Ok(())
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Counts for `keen status`.
pub fn collection_stats(conn: &Connection, name: &str) -> Result<crate::model::CollectionStats> {
    let docs: i64 = conn.query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))?;
    let chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let vectors: i64 = conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0))?;
    let profile = get_meta(conn, "profile_hash").unwrap_or_default();
    let built_at = get_meta(conn, "built_at").unwrap_or_default();
    Ok(crate::model::CollectionStats {
        name: name.to_string(),
        docs,
        chunks,
        vectors,
        profile_hash: profile,
        built_at,
        stale: false,
        error: None,
    })
}

pub fn open_existing(path: &Path) -> Result<Connection> {
    crate::schema::open_ro(path).with_context(|| format!("open {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-w-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn index_then_reindex_is_incremental() {
        let root = tmpdir("incr");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "---\nstatus: stable\n---\n# A\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n第二大脑的检索底座切换记录。\n").unwrap();
        let db = root.join("wiki.sqlite");

        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let r1 = index_collection(&plan).unwrap();
        assert_eq!(r1.errors, 0, "{:?}", r1.first_error);
        assert_eq!(r1.indexed, 2, "report={:?}", r1);
        assert_eq!(r1.scanned, 2);
        assert_eq!(r1.indexed, 2);
        assert!(r1.chunks_written >= 2);
        assert_eq!(r1.embedded, 0, "provider=none must not embed");

        let r2 = index_collection(&plan).unwrap();
        assert_eq!(r2.unchanged, 2);
        assert_eq!(r2.indexed, 0);

        fs::remove_file(vault.join("b.md")).unwrap();
        let r3 = index_collection(&plan).unwrap();
        assert_eq!(r3.removed, 1);

        let conn = crate::schema::open_ro(&db).unwrap();
        let docs: i64 = conn.query_row("SELECT COUNT(*) FROM docs WHERE active=1", [], |r| r.get(0)).unwrap();
        assert_eq!(docs, 1);
    }

    #[test]
    fn two_files_with_identical_text_are_both_indexed() {
        let root = tmpdir("dup");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = "# 同文\n\n这一段正文在两个文件里完全一样。\n";
        fs::write(vault.join("a.md"), body).unwrap();
        fs::write(vault.join("b.md"), body).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let r = index_collection(&plan).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.indexed, 2);
        let conn = crate::schema::open_ro(&db).unwrap();
        let docs: i64 = conn
            .query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |x| x.get(0))
            .unwrap();
        assert_eq!(docs, 2, "both files must survive");
    }

    #[test]
    fn profile_mismatch_refuses_to_mix_spaces() {
        let root = tmpdir("profile");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\nhello\n").unwrap();
        let db = root.join("c.sqlite");

        let mk = |model: &'static str| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "test",
            model_id: model,
            embed: None,
        };
        index_collection(&mk("model-a")).unwrap();
        let err = index_collection(&mk("model-b")).unwrap_err();
        assert!(format!("{err:#}").contains("profile"), "{err:#}");
    }

    #[test]
    fn changing_one_chunk_keeps_every_other_vector() {
        // Content-addressed vectors exist so that editing one paragraph does not
        // invalidate the vectors of the paragraphs that did not change. The
        // failure this guards against is the opposite of a stale vector: the
        // reuse branch used to swallow its own write error, so a chunk was
        // reported as `reused` while its `vec` row silently never appeared and
        // the vector arm could never return it.
        let root = tmpdir("reuse");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = |last: &str| {
            format!(
                "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
                 ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
                 ## 三\n\n{last}\n"
            )
        };
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填成本。")).unwrap();
        let db = root.join("c.sqlite");

        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 60,
                overlap_chars: 0,
                min_chars: 10,
                breadcrumbs: true,
            },
            dims: 8,
            quant: "int8",
            provider_id: "test",
            model_id: "fake-embed",
            embed: None, // structural pass only; the vectors are seeded below
        };
        let first = index_collection(&plan).unwrap();
        assert_eq!(first.errors, 0, "{}", first.first_error.clone().unwrap_or_default());
        let total = first.chunks_written;
        assert!(total >= 2, "the fixture must split into several chunks, got {total}");

        // Seed one vector per chunk exactly the way the embed pass would, then
        // assert the table really holds them so a dropped write cannot hide
        // behind a passing assertion later.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            let mut stmt = conn
                .prepare("SELECT id, chunk_id, text_hash FROM chunks WHERE path = 'a.md' ORDER BY id")
                .unwrap();
            let rows: Vec<(i64, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            drop(stmt);
            for (rowid, chunk_id, text_hash) in rows {
                let vhash = vector_hash(&plan, &text_hash);
                conn.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk_id, vhash],
                )
                .unwrap();
                let v: Vec<f32> = (0..8).map(|i| ((rowid + i as i64) as f32).sin()).collect();
                crate::vector::put(&conn, rowid, &crate::vector::f32_blob(&v), 8, "int8").unwrap();
            }
        }
        let vec_before: i64 = {
            let conn = crate::schema::open_ro(&db).unwrap();
            conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(vec_before, total as i64, "every chunk must start with a vector");

        // Rewrite the last section only, at the same length so the chunker
        // cannot legitimately move a boundary: the test is about vector reuse,
        // not about chunk-layout stability.
        // The incremental pass compares mtime at one-second resolution, so the
        // rewrite has to land in a later second or it looks "unchanged".
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填开销。")).unwrap();

        let second = index_collection(&plan).unwrap();
        assert_eq!(second.errors, 0, "{}", second.first_error.clone().unwrap_or_default());
        assert_eq!(second.updated, 1);
        assert_eq!(second.chunks_written, total, "the chunk layout must not drift");
        assert_eq!(
            second.chunks_reused,
            total - 1,
            "only the rewritten chunk may need a new embedding: {second:?}"
        );

        let conn = crate::schema::open_ro(&db).unwrap();
        let vec_after: i64 = conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0)).unwrap();
        assert_eq!(
            vec_after,
            vec_before - 1,
            "reuse must keep every untouched vector; only the rewritten chunk loses one"
        );
        let orphan_vectors: i64 = conn
            .query_row("SELECT COUNT(*) FROM vec WHERE rowid NOT IN (SELECT id FROM chunks)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphan_vectors, 0, "a vector row may never outlive its chunk");
    }
}

/// The reuse invariant through the real embedding client, against a local
/// OpenAI-compatible stub that records every text it is asked to embed.
#[cfg(test)]
mod mock_embedding_tests {
    use super::*;
    use crate::testutil::start_stub;
    use std::fs;

    fn count(db: &Path, sql: &str) -> i64 {
        let conn = crate::schema::open_ro(db).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn editing_one_chunk_re_embeds_exactly_that_chunk() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();

        let root = std::env::temp_dir().join(format!("keen-w-mock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = |last: &str| {
            format!(
                "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
                 ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
                 ## 三\n\n{last}\n"
            )
        };
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填成本。")).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, breadcrumbs: true },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 2 }),
        };
        let orphans = "SELECT COUNT(*) FROM vec WHERE rowid NOT IN (SELECT id FROM chunks)";
        let unembedded = "SELECT COUNT(*) FROM chunks WHERE id NOT IN (SELECT rowid FROM vec)";

        // 1. Cold build: every chunk is embedded once, through the stub.
        let first = index_collection(&plan).unwrap();
        assert_eq!(first.errors, 0, "{:?}", first.first_error);
        let total = first.chunks_written;
        assert!(total >= 2, "fixture must split into several chunks, got {total}");
        assert_eq!(first.embedded, total);
        assert_eq!(log.lock().unwrap().len(), total, "one request input per chunk");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64);
        assert_eq!(count(&db, unembedded), 0);

        // 2. Edit one chunk (same length, so no boundary can move): exactly
        //    that text goes to the provider, and the table stays the same size.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填开销。")).unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&plan).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.chunks_written, total, "layout must not drift");
        assert_eq!(second.chunks_reused, total - 1);
        assert_eq!(second.embedded, 1, "only the edited chunk is re-embedded");
        let sent = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "provider saw {sent:?}");
        assert!(sent[0].contains("回填开销"), "{sent:?}");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64, "vec row count is unchanged");
        assert_eq!(count(&db, orphans), 0);
        assert_eq!(count(&db, unembedded), 0);

        // 3. Idle run: nothing is sent.
        log.lock().unwrap().clear();
        let idle = index_collection(&plan).unwrap();
        assert_eq!((idle.unchanged, idle.embedded), (1, 0));
        assert!(log.lock().unwrap().is_empty());

        // 4. Move the file away: its vectors go with it, and a second run does
        //    not report the same removal again.
        fs::rename(vault.join("a.md"), root.join("a.md.away")).unwrap();
        assert_eq!(index_collection(&plan).unwrap().removed, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 0);
        assert_eq!(index_collection(&plan).unwrap().removed, 0, "a removal is reported once");

        // 5. Move it back unchanged (same bytes, same mtime): it is indexed
        //    again instead of matching the soft-deleted row's shortcuts.
        fs::rename(root.join("a.md.away"), vault.join("a.md")).unwrap();
        let back = index_collection(&plan).unwrap();
        assert_eq!(back.indexed, 1, "{back:?}");
        assert_eq!(back.chunks_written, total);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64);
        assert_eq!(count(&db, orphans), 0);
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod format_revision_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use std::fs;

    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-fmt-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "---\nx: 1\n---\n# T\n\nbody line\n").unwrap();
        let db = root.join("c.sqlite");
        (vault, db)
    }

    fn index(vault: &std::path::Path, db: &std::path::Path) -> IndexReport {
        let plan = IndexPlan {
            vault_root: vault,
            db_path: db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_collection(&plan).unwrap()
    }

    #[test]
    fn a_second_run_skips_unchanged_documents() {
        let (vault, db) = setup("stable");
        let first = index(&vault, &db);
        assert_eq!(first.indexed, 1);
        let second = index(&vault, &db);
        assert_eq!(second.unchanged, 1, "nothing changed, so nothing is rewritten");
        assert_eq!(second.updated, 0);
        let _ = fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn a_format_revision_forces_a_rechunk_even_when_bytes_are_identical() {
        // This is the failure that hid the frontmatter line-number fix: the file
        // is byte-identical, mtime is identical, doc_hash is identical, so every
        // incremental shortcut says "unchanged" and the stale rows survive.
        let (vault, db) = setup("rev");
        let first = index(&vault, &db);
        assert_eq!(first.indexed, 1);

        // Simulate an index built by an older revision.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            upsert_meta(&conn, "format_rev", "1").unwrap();
        }
        let second = index(&vault, &db);
        assert_eq!(second.unchanged, 0, "a revision bump must re-read every document");
        assert!(second.updated >= 1, "the document must be rebuilt, got {second:?}");
        let conn = open_rw(&db, 8, "int8").unwrap();
        assert_eq!(get_meta(&conn, "format_rev").as_deref(), Some(FORMAT_REV));
        let _ = fs::remove_dir_all(vault.parent().unwrap());
    }
}
