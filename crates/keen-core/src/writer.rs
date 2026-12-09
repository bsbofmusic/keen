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
use crate::scan::ScanOptions;
use crate::schema::{get_meta, open_rw_budgeted, profile_hash, upsert_meta};
use crate::tokenize::index_text;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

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
    pub mtime_refreshed: usize,
    pub errors: usize,
    /// First failure message, surfaced by the CLI so a silent skip is visible.
    pub first_error: Option<String>,
    /// Every document that could not be indexed, with the reason. A file that
    /// is not UTF-8, unreadable, or over the size cap lands here instead of
    /// only bumping `errors`, so a caller can see *which* notes are missing
    /// from the index rather than just how many failures happened.
    pub failed_paths: Vec<(String, String)>,
    /// Markdown files an ignore file inside the collection root excluded. Only
    /// non-empty when the root actually holds one (see `ScanReport::ignored`),
    /// because honouring ignore rules is new in v0.2.0 and a stale rule would
    /// otherwise remove notes with no trace.
    pub ignored_by_ignore_files: Vec<String>,
    /// Chunks that have no stored vector after this run (fresh text waiting for
    /// an embedding, or a backlog an interrupted run left behind).
    pub pending_chunks: usize,
    /// Edges resolved from `[[wikilinks]]` and frontmatter `sources` into the
    /// `links` table, which feeds the bounded in-degree boost.
    pub links_resolved: usize,
    /// Why the embedding pass did not run (or halted early): either waiting
    /// chunks exceeded [`EmbedPass::max_pending`] or the consecutive-failure
    /// circuit breaker tripped.
    pub embed_skipped: Option<String>,
    /// `true` when a time-budgeted run ([`index_collection_budgeted`]) stopped
    /// early because its deadline expired; the next run picks up the remainder.
    pub partial: bool,
    /// Phase where a budgeted run stopped or deferred work (e.g. `"scan"`,
    /// `"diff"`, `"write"`, `"mtime_verify"`, `"delete"`, `"embed"`, `"links"`,
    /// `"large_doc"`).
    pub stop_phase: Option<String>,
    /// Number of large documents or large deletions skipped by `auto_sync`
    /// cost guards so a single big file never stalls pre-query search.
    pub deferred_large_docs: usize,
    /// Estimated count of remaining unprocessed/deferred documents or pending
    /// slices when `partial` is `true`.
    pub remaining_est: usize,
    /// Documents whose frontmatter could not be read as YAML. Their body is
    /// still indexed with empty frontmatter, so the note is findable; the count
    /// and the first message say the metadata is missing.
    pub frontmatter_warnings: usize,
    pub first_frontmatter_warning: Option<String>,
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
    /// Spend guard: when more chunks than this are waiting for a vector, the
    /// pass is skipped and reported (`IndexReport::embed_skipped`) instead of
    /// starting an unbounded run against a paid API. `0` means no limit. A
    /// normal edit leaves a handful pending; a first build, a re-chunk or an
    /// interrupted backlog leaves thousands and has to be confirmed.
    pub max_pending: usize,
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
///
/// Revision 3: headings come from a CommonMark parse. `# comment` lines in code
/// blocks, `#tag` lines and indented `#` stop counting, setext headings start
/// counting. Chunk text, boundaries and lines are unchanged, so only
/// `chunks.heading` and the FTS rows are rewritten and no vector is re-embedded.
pub const FORMAT_REV: &str = "3";

/// Largest Markdown file the indexer reads. A note this size is an export or a
/// log, not a note; reading it whole (plus per-character offsets for chunking)
/// would cost several times its size in memory. Skipped files are counted in
/// `errors` and named in `first_error`, never dropped silently.
pub const MAX_DOC_BYTES: u64 = 64 * 1024 * 1024;

/// `meta` key holding the documents that failed last run, one JSON array.
///
/// A failed document must be retried even though its `(mtime, size)` and
/// `doc_hash` make it look unchanged: without this, one unreadable or non-UTF-8
/// file both blocks the format revision (because the pass "had errors") and then
/// hides behind the unchanged shortcut forever.
/// `meta` key holding the documents that failed last run, one JSON array.
///
/// A failed document must be retried even though its `(mtime, size)` and
/// `doc_hash` make it look unchanged: without this, one unreadable or non-UTF-8
/// file both blocks the format revision (because the pass "had errors") and then
/// hides behind the unchanged shortcut forever.
pub(crate) const FAILED_DOCS_META: &str = "failed_docs";
pub(crate) const PENDING_EMBED_META: &str = "auto_sync_pending_embed";
const STAT_DOCS_META: &str = "stat_docs";
const STAT_CHUNKS_META: &str = "stat_chunks";
const STAT_VECTORS_META: &str = "stat_vectors";

/// Stop the embedding pass after this many consecutive provider batch failures.
///
/// With `[index].embed_limit` defaulting to `0` (no hard cap), per-run `vhash`
/// idempotency plus this consecutive-failure breaker are what prevent a bug or
/// outage from burning requests in a loop.
pub const MAX_CONSECUTIVE_EMBED_FAILURES: usize = 3;

/// Maximum vector row deletions `auto_sync` will perform for a single document.
/// In `sqlite-vec 0.1.9`, each vector delete rewrites a ~1 MiB chunk BLOB to WAL.
pub(crate) const MAX_AUTOSYNC_VEC_DELETES: usize = 64;
/// Maximum total chunks for a single document in budgeted `auto_sync` with vectors.
pub(crate) const MAX_AUTOSYNC_DOC_CHUNKS: usize = 256;
/// Maximum total chunks for a single document in budgeted `auto_sync` offline.
pub(crate) const MAX_AUTOSYNC_OFFLINE_CHUNKS: usize = 512;
const MTIME_BATCH_SIZE: usize = 64;
const PATH_EMBED_BATCH: usize = 200;

#[derive(Debug, Clone)]
pub(crate) struct ScannedMeta {
    pub abs: PathBuf,
    pub rel: String,
    #[allow(dead_code)]
    pub mtime: i64,
    pub size: i64,
}

pub(crate) struct Prescan {
    pub scanned: usize,
    pub known: HashMap<String, (String, i64, i64)>,
    pub remaining_retry: HashSet<String>,
    pub seen: HashSet<String>,
    pub priority_docs: Vec<ScannedMeta>,
    pub mtime_only_docs: Vec<ScannedMeta>,
    pub vanished: Vec<String>,
    pub stat_errors: Vec<(String, String)>,
    pub ignored: Vec<String>,
    pub pending_embed: Vec<String>,
    pub unchanged: usize,
    pub format_changed: bool,
}

impl Prescan {
    pub(crate) fn pending_work_count(&self) -> usize {
        self.priority_docs.len()
            + self.mtime_only_docs.len()
            + self.vanished.len()
            + self.pending_embed.len()
    }
}

#[inline]
fn deadline_hit(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Extract `(mtime_secs, size_bytes)` from filesystem metadata.
pub(crate) fn file_mtime_size(meta: &std::fs::Metadata) -> (i64, i64) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (mtime, meta.len() as i64)
}

/// Read the `failed_docs` retry list from `meta`.
pub(crate) fn load_failed_docs(conn: &Connection) -> HashSet<String> {
    get_meta(conn, FAILED_DOCS_META)
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// Read the `auto_sync_pending_embed` path queue from `meta`.
pub(crate) fn load_pending_embed(conn: &Connection) -> Vec<String> {
    get_meta(conn, PENDING_EMBED_META)
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
}

/// Bounded FD-fstat file read eliminating TOCTOU between stat and read.
fn read_doc_bounded(path: &Path, max_bytes: u64) -> Result<(String, i64, i64)> {
    use std::io::Read;
    let file = std::fs::File::open(path).context("read")?;
    let meta = file.metadata().context("read")?;
    let (mtime, _) = file_mtime_size(&meta);
    if meta.len() > max_bytes {
        anyhow::bail!("{} bytes exceeds the {} byte limit; not indexed", meta.len(), max_bytes);
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(max_bytes + 1).read_to_end(&mut buf).context("read")?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!("{} bytes exceeds the {} byte limit; not indexed", buf.len(), max_bytes);
    }
    let buf_len = buf.len() as i64;
    let raw = String::from_utf8(buf).context("read: stream did not contain valid UTF-8")?;
    Ok((raw, mtime, buf_len))
}

/// Open a collection DB read-write, enforce its `profile_hash`, and refresh
/// the profile metadata keys. Returns `(conn, format_changed)`.
fn prepare_db(plan: &IndexPlan<'_>) -> Result<(Connection, bool)> {
    prepare_db_budgeted(plan, None)
}

fn prepare_db_budgeted(
    plan: &IndexPlan<'_>,
    deadline: Option<Instant>,
) -> Result<(Connection, bool)> {
    let conn = open_rw_budgeted(plan.db_path, plan.dims, plan.quant, deadline)?;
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
    let dims_str = plan.dims.to_string();
    let pairs = [
        ("profile_hash", want_profile.as_str()),
        ("collection", plan.collection),
        ("provider", plan.provider_id),
        ("model", plan.model_id),
        ("dims", dims_str.as_str()),
        ("quant", plan.quant),
    ];
    for (k, v) in pairs {
        if deadline.is_none() || get_meta(&conn, k).as_deref() != Some(v) {
            upsert_meta(&conn, k, v)?;
        }
    }
    Ok((conn, format_changed))
}

/// Resolve and validate one vault-relative target path for `keen index --path`.
///
/// Rejects blank paths, absolute paths, `..` traversal components, symlinks
/// escaping the collection root, missing files, and directories. Returns the
/// canonical `/` vault-relative key (matching `docs.path`) and the canonical
/// absolute path.
pub fn resolve_target_path(
    vault_root: &Path,
    raw: &str,
    collection: &str,
) -> Result<(String, PathBuf)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--path must not be blank");
    }
    let rel_input = Path::new(trimmed);
    if rel_input.is_absolute() {
        anyhow::bail!(
            "path `{trimmed}` must be relative to collection `{collection}`, not absolute"
        );
    }
    for comp in rel_input.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            anyhow::bail!(
                "path traversal is not allowed in `{trimmed}` (collection `{collection}`)"
            );
        }
    }
    let root_canon = vault_root
        .canonicalize()
        .with_context(|| format!("collection `{collection}` root {}", vault_root.display()))?;
    let candidate = root_canon.join(rel_input);
    let file_canon = candidate.canonicalize().with_context(|| {
        format!("path `{trimmed}` does not exist inside collection `{collection}`")
    })?;
    if !file_canon.starts_with(&root_canon) {
        anyhow::bail!(
            "path `{trimmed}` escapes collection `{collection}` root {}",
            vault_root.display()
        );
    }
    if !file_canon.is_file() {
        anyhow::bail!("path `{trimmed}` is not a regular file in collection `{collection}`");
    }
    let rel = file_canon
        .strip_prefix(&root_canon)
        .context("strip vault root")?
        .to_string_lossy()
        .replace('\\', "/");
    Ok((rel, file_canon))
}

/// Acquire the per-collection advisory sync lock (`<db>.sync`) blocking until
/// any sibling writer or pre-query `auto_sync` releases it.
///
/// Holding this lock during manual `keen index` / `keen index --path` makes
/// concurrent `auto_sync` searches skip immediately (`TryLockError::WouldBlock`)
/// rather than duplicating embedding calls or stalling on SQLite `busy_timeout`.
fn acquire_index_lock(db_path: &Path) -> Result<std::fs::File> {
    let lpath = crate::autosync::sync_lock_path(db_path);
    if let Some(parent) = lpath.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lpath)
        .with_context(|| format!("open index lock {}", lpath.display()))?;
    file.lock()
        .with_context(|| format!("acquire index lock {}", lpath.display()))?;
    Ok(file)
}

/// Index (or with `force = true`, clear and rebuild) only the explicitly named
/// vault-relative path(s) in one collection, leaving every other document,
/// chunk, vector, and edge in the collection untouched.
///
/// Vault files remain strictly read-only.
pub fn index_paths(
    plan: &IndexPlan<'_>,
    raw_paths: &[String],
    force: bool,
) -> Result<IndexReport> {
    if raw_paths.is_empty() {
        anyhow::bail!("at least one --path is required");
    }
    let root_canon = plan
        .vault_root
        .canonicalize()
        .with_context(|| format!("collection `{}` root {}", plan.collection, plan.vault_root.display()))?;
    // Validate path safety, scan-rule membership, and deduplicate before touching SQLite.
    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_rel: HashSet<String> = HashSet::new();
    for raw in raw_paths {
        let (rel, abs) = resolve_target_path(plan.vault_root, raw, plan.collection)?;
        crate::scan::validate_target_file(&root_canon, &abs, &rel, &plan.scan, plan.collection)?;
        if seen_rel.insert(rel.clone()) {
            targets.push((rel, abs));
        }
    }

    let _sync_lock = acquire_index_lock(plan.db_path)?;
    let mut report = IndexReport::default();
    let (conn, format_changed) = prepare_db(plan)?;
    let fresh_db = get_meta(&conn, "format_rev").is_none()
        && conn
            .query_row("SELECT COUNT(*) FROM docs", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            == 0;
    let mut failed_set = load_failed_docs(&conn);
    let mut target_rels: Vec<String> = Vec::with_capacity(targets.len());

    for (rel, abs) in &targets {
        report.scanned += 1;
        target_rels.push(rel.clone());

        let meta = match std::fs::metadata(abs) {
            Ok(m) => m,
            Err(e) => {
                report.errors += 1;
                let why = format!("stat: {e}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
                continue;
            }
        };
        let (mtime, size) = file_mtime_size(&meta);

        let known: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT doc_hash, mtime, size FROM docs WHERE path = ?1 AND active = 1",
                [rel.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let must_retry = failed_set.contains(rel);

        if !force && !must_retry {
            if let Some((_, kmtime, ksize)) = &known {
                if *kmtime == mtime && *ksize == size && !format_changed {
                    report.unchanged += 1;
                    continue;
                }
            }
        }
        let (raw, mtime, size) = match read_doc_bounded(abs, MAX_DOC_BYTES) {
            Ok(v) => v,
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
                continue;
            }
        };
        let doc = parse_document(rel, &raw, mtime, size);

        if let Some((hash, _, _)) = &known {
            if !force && *hash == doc.doc_hash && !format_changed && !must_retry {
                if let Err(e) = conn.execute(
                    "UPDATE docs SET mtime=?2, size=?3 WHERE path=?1",
                    params![rel, mtime, size],
                ) {
                    report.errors += 1;
                    report.first_error.get_or_insert(format!("{rel}: refresh mtime: {e}"));
                    report.failed_paths.push((rel.clone(), format!("refresh mtime: {e}")));
                    failed_set.insert(rel.clone());
                } else {
                    failed_set.remove(rel);
                }
                report.unchanged += 1;
                continue;
            }
            report.updated += 1;
        } else {
            report.indexed += 1;
        }
        if let Some(w) = &doc.frontmatter_warning {
            report.frontmatter_warnings += 1;
            report.first_frontmatter_warning.get_or_insert(format!("{rel}: {w}"));
        }

        match write_document(&conn, &doc, &plan.chunk, plan, format_changed || force, force) {
            Ok((written, reused)) => {
                report.chunks_written += written;
                report.chunks_reused += reused;
                failed_set.remove(rel);
            }
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
            }
        }
    }

    let failed_vec: Vec<&String> = failed_set.iter().collect();
    let failed_json = serde_json::to_string(&failed_vec).unwrap_or_else(|_| "[]".into());
    upsert_meta(&conn, FAILED_DOCS_META, &failed_json)?;

    // Embed ONLY chunks belonging to the targeted path(s), so a targeted
    // refresh never touches unrelated pending backlogs in the collection.
    if let Some(pass) = &plan.embed {
        let waiting = crate::vector::count_missing_for_paths(&conn, &target_rels)?;
        if pass.max_pending > 0 && waiting > pass.max_pending {
            report.embed_skipped = Some(format!(
                "{waiting} chunk(s) in the targeted path(s) are waiting for a vector, above the limit of {}; \
                 nothing was sent to the provider.",
                pass.max_pending
            ));
        } else if waiting > 0 {
            report.embedded = embed_missing(
                &conn,
                pass,
                plan.dims,
                plan.quant,
                None,
                Some(&target_rels),
                !force,
                &mut report,
            )?;
        }
    }
    report.pending_chunks = if plan.embed_enabled() { pending_chunks(&conn)? } else { 0 };
    if plan.embed.is_some() && report.embed_skipped.is_none() {
        let mut pending = load_pending_embed(&conn);
        if !pending.is_empty() {
            let target_set: HashSet<&str> = target_rels.iter().map(String::as_str).collect();
            let mut still_missing_targets = HashSet::new();
            for slice in target_rels.chunks(PATH_EMBED_BATCH) {
                for p in crate::vector::paths_missing_vectors(&conn, slice)? {
                    still_missing_targets.insert(p);
                }
            }
            let before_len = pending.len();
            pending.retain(|p| !target_set.contains(p.as_str()) || still_missing_targets.contains(p));
            if pending.len() != before_len {
                let json = serde_json::to_string(&pending).unwrap_or_else(|_| "[]".into());
                upsert_meta(&conn, PENDING_EMBED_META, &json)?;
            }
        }
    }

    if report.indexed + report.updated + report.embedded > 0 || get_meta(&conn, "built_at").is_none()
    {
        upsert_meta(&conn, "built_at", &now_iso())?;
    }

    finalize_links(&conn, &mut report, None)?;
    if fresh_db {
        upsert_meta(&conn, "format_rev", FORMAT_REV)?;
    }
    refresh_cached_stats(&conn)?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(report)
}

pub fn index_collection(plan: &IndexPlan<'_>) -> Result<IndexReport> {
    index_collection_budgeted(plan, None)
}

/// Like [`index_collection`], with an optional wall-clock `deadline` (used by
/// pre-query `auto_sync`). When `deadline` expires, the run stops before the
/// next changed file / deletion / embedding batch, commits everything already
/// processed, leaves `format_rev` untouched until a full pass completes, and
/// sets `IndexReport::partial = true`.
pub fn index_collection_budgeted(
    plan: &IndexPlan<'_>,
    deadline: Option<std::time::Instant>,
) -> Result<IndexReport> {
    // Manual runs (`deadline.is_none()`) take the shared sync lock so concurrent
    // pre-query `auto_sync` skips cleanly instead of racing on `embed_missing`.
    // Budgeted `auto_sync` callers already hold the lock.
    let mut sync_lock = if deadline.is_none() {
        Some(acquire_index_lock(plan.db_path)?)
    } else {
        None
    };
    if deadline_hit(deadline) {
        return Ok(IndexReport {
            partial: true,
            stop_phase: Some("prepare".to_string()),
            ..Default::default()
        });
    }
    let (conn, format_changed) = match prepare_db_budgeted(plan, deadline) {
        Ok(v) => v,
        Err(e) if deadline_hit(deadline) => {
            let _ = e;
            return Ok(IndexReport {
                partial: true,
                stop_phase: Some("open_rw".to_string()),
                ..Default::default()
            });
        }
        Err(e) => return Err(e),
    };

    let scan_report = crate::scan::scan_report_budgeted(plan.vault_root, &plan.scan, deadline);
    if deadline.is_none() {
        for w in &scan_report.warnings {
            eprintln!("keen: scan {}: {w}", plan.vault_root.display());
        }
    }
    if scan_report.truncated {
        if deadline.is_some() {
            crate::schema::disable_ckpt_on_close_if_needed(&conn, plan.db_path, deadline);
        }
        return Ok(IndexReport {
            partial: true,
            stop_phase: Some("scan".to_string()),
            ..Default::default()
        });
    }

    let remaining_retry = load_failed_docs(&conn);
    let raw_pending_embed = load_pending_embed(&conn);
    let mut known: HashMap<String, (String, i64, i64)> = HashMap::new();
    {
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

    let files = scan_report.files;
    let total_files = files.len();
    let mut seen: HashSet<String> = HashSet::with_capacity(total_files);
    let mut priority_docs: Vec<ScannedMeta> = Vec::new();
    let mut mtime_only_docs: Vec<ScannedMeta> = Vec::new();
    let mut stat_errors: Vec<(String, String)> = Vec::new();
    let mut unchanged = 0usize;

    for (idx, f) in files.into_iter().enumerate() {
        if deadline.is_some() && idx % 64 == 0 && deadline_hit(deadline) {
            crate::schema::disable_ckpt_on_close_if_needed(&conn, plan.db_path, deadline);
            return Ok(IndexReport {
                scanned: total_files,
                partial: true,
                stop_phase: Some("diff".to_string()),
                remaining_est: total_files.saturating_sub(idx),
                ..Default::default()
            });
        }
        seen.insert(f.rel.clone());
        let meta = match std::fs::metadata(&f.abs) {
            Ok(m) => m,
            Err(e) => {
                stat_errors.push((f.rel, format!("stat: {e}")));
                continue;
            }
        };
        let (mtime, size) = file_mtime_size(&meta);
        let must_retry = remaining_retry.contains(&f.rel);
        if let Some((_, kmtime, ksize)) = known.get(&f.rel) {
            if !must_retry && !format_changed {
                if *kmtime == mtime && *ksize == size {
                    unchanged += 1;
                } else if *ksize == size {
                    mtime_only_docs.push(ScannedMeta {
                        abs: f.abs,
                        rel: f.rel,
                        mtime,
                        size,
                    });
                } else {
                    priority_docs.push(ScannedMeta {
                        abs: f.abs,
                        rel: f.rel,
                        mtime,
                        size,
                    });
                }
            } else {
                priority_docs.push(ScannedMeta {
                    abs: f.abs,
                    rel: f.rel,
                    mtime,
                    size,
                });
            }
        } else {
            priority_docs.push(ScannedMeta {
                abs: f.abs,
                rel: f.rel,
                mtime,
                size,
            });
        }
    }
    priority_docs.sort_by(|a, b| a.size.cmp(&b.size).then_with(|| a.rel.cmp(&b.rel)));
    let mut vanished: Vec<String> = known
        .keys()
        .filter(|p| !seen.contains(*p))
        .cloned()
        .collect();
    vanished.sort();

    let mut pending_seen = HashSet::new();
    let pending_embed: Vec<String> = raw_pending_embed
        .into_iter()
        .filter(|p| seen.contains(p) && pending_seen.insert(p.clone()))
        .collect();

    let prescan = Prescan {
        scanned: total_files,
        known,
        remaining_retry,
        seen,
        priority_docs,
        mtime_only_docs,
        vanished,
        stat_errors,
        ignored: scan_report.ignored,
        pending_embed,
        unchanged,
        format_changed,
    };
    let report = run_prescan_plan(&conn, plan, prescan, deadline, plan.embed_enabled())?;
    if deadline.is_none() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        if report.errors == 0 && !report.partial {
            let clear_embed_deferred = report.embed_skipped.is_none()
                && !(plan.embed_enabled() && report.pending_chunks > 0);
            if let Some(lock_file) = sync_lock.as_mut() {
                crate::autosync::clear_backoff_stamp(lock_file, clear_embed_deferred);
            }
        }
    } else {
        crate::schema::disable_ckpt_on_close_if_needed(&conn, plan.db_path, deadline);
    }
    Ok(report)
}

/// Execute incremental indexing from a pre-computed read-only [`Prescan`],
/// avoiding duplicate directory walks, `stat` calls, and `docs` table scans.
/// Caller (`autosync`) must already hold the per-collection sync lock.
#[cfg(test)]
pub(crate) fn index_collection_with_prescan(
    plan: &IndexPlan<'_>,
    prescan: Prescan,
    deadline: Option<Instant>,
) -> Result<IndexReport> {
    index_collection_with_prescan_opts(plan, prescan, deadline, plan.embed_enabled())
}

pub(crate) fn index_collection_with_prescan_opts(
    plan: &IndexPlan<'_>,
    prescan: Prescan,
    deadline: Option<Instant>,
    expect_embed: bool,
) -> Result<IndexReport> {
    if deadline_hit(deadline) {
        return Ok(IndexReport {
            scanned: prescan.scanned,
            unchanged: prescan.unchanged,
            partial: true,
            stop_phase: Some("prepare".to_string()),
            remaining_est: prescan.pending_work_count(),
            ..Default::default()
        });
    }
    let (conn, _) = match prepare_db_budgeted(plan, deadline) {
        Ok(v) => v,
        Err(e) if deadline_hit(deadline) => {
            let _ = e;
            return Ok(IndexReport {
                scanned: prescan.scanned,
                unchanged: prescan.unchanged,
                partial: true,
                stop_phase: Some("open_rw".to_string()),
                remaining_est: prescan.pending_work_count(),
                ..Default::default()
            });
        }
        Err(e) => return Err(e),
    };
    let report = run_prescan_plan(&conn, plan, prescan, deadline, expect_embed)?;
    if deadline.is_some() {
        crate::schema::disable_ckpt_on_close_if_needed(&conn, plan.db_path, deadline);
    }
    Ok(report)
}

fn flush_mtime_batch(
    conn: &Connection,
    batch: &mut Vec<(String, i64, i64)>,
    mtime_refreshed: &mut usize,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare("UPDATE docs SET mtime=?2, size=?3 WHERE path=?1")?;
        for (rel, mtime, size) in batch.iter() {
            stmt.execute(params![rel, mtime, size])?;
        }
    }
    tx.commit()?;
    *mtime_refreshed += batch.len();
    batch.clear();
    Ok(())
}

fn run_prescan_plan(
    conn: &Connection,
    plan: &IndexPlan<'_>,
    mut prescan: Prescan,
    deadline: Option<Instant>,
    expect_embed: bool,
) -> Result<IndexReport> {
    let mut report = IndexReport {
        scanned: prescan.scanned,
        unchanged: prescan.unchanged,
        ignored_by_ignore_files: std::mem::take(&mut prescan.ignored),
        ..Default::default()
    };

    for (rel, why) in &prescan.stat_errors {
        report.errors += 1;
        report.first_error.get_or_insert(format!("{rel}: {why}"));
        report.failed_paths.push((rel.clone(), why.clone()));
        prescan.remaining_retry.remove(rel);
    }

    let mut touched_paths: Vec<String> = Vec::new();
    let mut mtime_batch: Vec<(String, i64, i64)> = Vec::new();
    let mut priority_idx = 0usize;
    let mut mtime_idx = 0usize;
    let mut vanished_idx = 0usize;
    let mut budget_stopped = false;

    while priority_idx < prescan.priority_docs.len() {
        if deadline_hit(deadline) {
            report.partial = true;
            budget_stopped = true;
            report.stop_phase.get_or_insert_with(|| "write".to_string());
            break;
        }
        let f = &prescan.priority_docs[priority_idx];
        priority_idx += 1;

        let must_retry = prescan.remaining_retry.remove(&f.rel);
        if f.size as u64 > MAX_DOC_BYTES {
            report.errors += 1;
            let why = format!("{} bytes exceeds the {} byte limit; not indexed", f.size, MAX_DOC_BYTES);
            report.first_error.get_or_insert(format!("{}: {why}", f.rel));
            report.failed_paths.push((f.rel.clone(), why));
            continue;
        }
        let known_entry = prescan.known.get(&f.rel);
        if deadline.is_some()
            && known_entry.is_none_or(|(_, _, ksize)| *ksize != f.size)
            && (f.size as usize) > autosync_byte_bound(plan, &plan.chunk).saturating_add(65_536)
        {
            report.partial = true;
            report.deferred_large_docs += 1;
            report
                .stop_phase
                .get_or_insert_with(|| "large_doc".to_string());
            if must_retry {
                prescan.remaining_retry.insert(f.rel.clone());
            }
            continue;
        }

        let (raw, actual_mtime, actual_size) = match read_doc_bounded(&f.abs, MAX_DOC_BYTES) {
            Ok(v) => v,
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                report.failed_paths.push((f.rel.clone(), why));
                continue;
            }
        };

        let doc_hash = crate::parse::doc_hash_of(&raw);
        if let Some((known_hash, _, _)) = known_entry {
            if !must_retry && !prescan.format_changed && *known_hash == doc_hash {
                mtime_batch.push((f.rel.clone(), actual_mtime, actual_size));
                report.unchanged += 1;
                if mtime_batch.len() >= MTIME_BATCH_SIZE {
                    flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
                }
                continue;
            }
        }

        flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
        let doc = parse_document(&f.rel, &raw, actual_mtime, actual_size);
        if let Some(w) = &doc.frontmatter_warning {
            report.frontmatter_warnings += 1;
            report
                .first_frontmatter_warning
                .get_or_insert(format!("{}: {w}", f.rel));
        }
        let is_update = known_entry.is_some();
        match write_document_budgeted(
            conn,
            &doc,
            &plan.chunk,
            plan,
            prescan.format_changed,
            false,
            deadline,
        ) {
            Ok(WriteOutcome::Written { written, reused }) => {
                if is_update {
                    report.updated += 1;
                } else {
                    report.indexed += 1;
                }
                report.chunks_written += written;
                report.chunks_reused += reused;
                touched_paths.push(f.rel.clone());
            }
            Ok(WriteOutcome::DeferredLargeDoc) => {
                report.partial = true;
                report.deferred_large_docs += 1;
                report
                    .stop_phase
                    .get_or_insert_with(|| "large_doc".to_string());
                if must_retry {
                    prescan.remaining_retry.insert(f.rel.clone());
                }
            }
            Ok(WriteOutcome::BudgetExceeded) => {
                report.partial = true;
                budget_stopped = true;
                report.stop_phase = Some("write".to_string());
                if must_retry {
                    prescan.remaining_retry.insert(f.rel.clone());
                }
                priority_idx -= 1;
                break;
            }
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                report.failed_paths.push((f.rel.clone(), why));
            }
        }
    }

    if !budget_stopped {
        while mtime_idx < prescan.mtime_only_docs.len() {
            if deadline_hit(deadline) {
                flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
                report.partial = true;
                budget_stopped = true;
                report
                    .stop_phase
                    .get_or_insert_with(|| "mtime_verify".to_string());
                break;
            }
            let f = &prescan.mtime_only_docs[mtime_idx];
            mtime_idx += 1;

            if f.size as u64 > MAX_DOC_BYTES {
                report.errors += 1;
                let why = format!("{} bytes exceeds the {} byte limit; not indexed", f.size, MAX_DOC_BYTES);
                report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                report.failed_paths.push((f.rel.clone(), why));
                continue;
            }
            let (raw, actual_mtime, actual_size) = match read_doc_bounded(&f.abs, MAX_DOC_BYTES) {
                Ok(v) => v,
                Err(e) => {
                    report.errors += 1;
                    let why = format!("{e:#}");
                    report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                    report.failed_paths.push((f.rel.clone(), why));
                    continue;
                }
            };
            let doc_hash = crate::parse::doc_hash_of(&raw);
            let known_hash = prescan.known.get(&f.rel).map(|(h, _, _)| h.as_str());
            if known_hash == Some(doc_hash.as_str()) {
                mtime_batch.push((f.rel.clone(), actual_mtime, actual_size));
                report.unchanged += 1;
                if mtime_batch.len() >= MTIME_BATCH_SIZE {
                    flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
                }
            } else {
                flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
                let doc = parse_document(&f.rel, &raw, actual_mtime, actual_size);
                if let Some(w) = &doc.frontmatter_warning {
                    report.frontmatter_warnings += 1;
                    report
                        .first_frontmatter_warning
                        .get_or_insert(format!("{}: {w}", f.rel));
                }
                match write_document_budgeted(
                    conn,
                    &doc,
                    &plan.chunk,
                    plan,
                    prescan.format_changed,
                    false,
                    deadline,
                ) {
                    Ok(WriteOutcome::Written { written, reused }) => {
                        report.updated += 1;
                        report.chunks_written += written;
                        report.chunks_reused += reused;
                        touched_paths.push(f.rel.clone());
                    }
                    Ok(WriteOutcome::DeferredLargeDoc) => {
                        report.partial = true;
                        report.deferred_large_docs += 1;
                        report
                            .stop_phase
                            .get_or_insert_with(|| "large_doc".to_string());
                    }
                    Ok(WriteOutcome::BudgetExceeded) => {
                        report.partial = true;
                        budget_stopped = true;
                        report.stop_phase = Some("write".to_string());
                        mtime_idx -= 1;
                        break;
                    }
                    Err(e) => {
                        report.errors += 1;
                        let why = format!("{e:#}");
                        report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                        report.failed_paths.push((f.rel.clone(), why));
                    }
                }
            }
        }
    }
    flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;

    // Soft-delete documents that vanished from the complete scan.
    if !budget_stopped {
        while vanished_idx < prescan.vanished.len() {
            if deadline_hit(deadline) {
                report.partial = true;
                report.stop_phase.get_or_insert_with(|| "delete".to_string());
                break;
            }
            let path = &prescan.vanished[vanished_idx];
            vanished_idx += 1;
            if deadline.is_some() && plan.embed_enabled() {
                let chunk_count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM chunks WHERE path = ?1", [path.as_str()], |r| r.get(0))
                    .unwrap_or(0);
                if chunk_count as usize > MAX_AUTOSYNC_VEC_DELETES {
                    report.partial = true;
                    report.deferred_large_docs += 1;
                    report
                        .stop_phase
                        .get_or_insert_with(|| "large_doc".to_string());
                    continue;
                }
            }
            delete_document(conn, path)?;
            report.removed += 1;
        }
    }

    // Remember which documents failed, so the next pass retries them instead of
    // trusting their `(mtime, size)` / `doc_hash` shortcuts. On a partial run,
    // keep any unvisited or deferred retry entries so they are not dropped.
    let mut failed_names: Vec<String> = report.failed_paths.iter().map(|(p, _)| p.clone()).collect();
    if report.partial {
        for p in prescan.remaining_retry {
            if prescan.seen.contains(&p) && !failed_names.iter().any(|x| x == &p) {
                failed_names.push(p);
            }
        }
    }
    let failed_json = serde_json::to_string(&failed_names).unwrap_or_else(|_| "[]".into());
    upsert_meta(conn, FAILED_DOCS_META, &failed_json)?;

    let vanished_set: HashSet<&str> = prescan.vanished.iter().map(String::as_str).collect();
    let mut embed_targets: Vec<String> = Vec::new();
    let mut embed_seen: HashSet<String> = HashSet::new();
    for p in prescan.pending_embed.iter().chain(touched_paths.iter()) {
        if !vanished_set.contains(p.as_str()) && embed_seen.insert(p.clone()) {
            embed_targets.push(p.clone());
        }
    }

    let mut embed_remaining = 0usize;
    if deadline.is_none() {
        if let Some(pass) = &plan.embed {
            let waiting = pending_chunks(conn)?;
            if pass.max_pending > 0 && waiting > pass.max_pending {
                let avg: f64 = conn
                    .query_row("SELECT COALESCE(AVG(length(text)), 0) FROM chunks", [], |r| r.get(0))
                    .context("estimate chunk size")?;
                report.embed_skipped = Some(format!(
                    "{waiting} chunks are waiting for a vector (about {} characters), above the limit of {}; \
                     nothing was sent to the provider. Re-run with the embed limit raised or removed to confirm.",
                    (waiting as f64 * avg) as u64,
                    pass.max_pending
                ));
            } else if waiting > 0 {
                report.embedded = embed_missing(
                    conn,
                    pass,
                    plan.dims,
                    plan.quant,
                    None,
                    None,
                    true,
                    &mut report,
                )?;
            }
        }
        // Offline (no provider) a chunk never waits for a vector, and budgeted
        // `auto_sync` avoids full-table `pending_chunks` scans on large collections.
        report.pending_chunks = if plan.embed_enabled() {
            pending_chunks(conn)?
        } else {
            0
        };
        if !plan.embed_enabled() || report.pending_chunks == 0 {
            upsert_meta(conn, PENDING_EMBED_META, "[]")?;
        } else {
            // `--no-embed` (`plan.embed.is_none()`) is an explicit user choice
            // not to embed, so it must not enqueue new paths for `auto_sync`
            // to embed behind the user's back on idle searches.
            let candidates: Vec<String> = if plan.embed.is_some() {
                embed_targets
            } else {
                prescan
                    .pending_embed
                    .iter()
                    .filter(|p| !vanished_set.contains(p.as_str()))
                    .cloned()
                    .collect()
            };
            if !candidates.is_empty() || !prescan.pending_embed.is_empty() {
                let mut still_missing = Vec::new();
                for slice in candidates.chunks(PATH_EMBED_BATCH) {
                    still_missing.extend(crate::vector::paths_missing_vectors(conn, slice)?);
                }
                let json = serde_json::to_string(&still_missing).unwrap_or_else(|_| "[]".into());
                upsert_meta(conn, PENDING_EMBED_META, &json)?;
            }
        }
    } else if let Some(pass) = &plan.embed {
        if !embed_targets.is_empty() {
            let mut remaining_embed: Vec<String> = Vec::new();
            if deadline_hit(deadline) {
                report.partial = true;
                report.stop_phase.get_or_insert_with(|| "embed".to_string());
                remaining_embed = embed_targets;
            } else {
                let mut over_limit = false;
                let mut count_budget_hit = false;
                if pass.max_pending > 0 {
                    let mut waiting = 0usize;
                    for slice in embed_targets.chunks(PATH_EMBED_BATCH) {
                        if deadline_hit(deadline) {
                            count_budget_hit = true;
                            break;
                        }
                        waiting += crate::vector::count_missing_for_paths(conn, slice)?;
                    }
                    if !count_budget_hit && waiting > pass.max_pending {
                        report.embed_skipped = Some(format!(
                            "{waiting} chunk(s) in touched document(s) are waiting for a vector, above the limit of {}; \
                             nothing was sent to the provider.",
                            pass.max_pending
                        ));
                        report.partial = true;
                        report.stop_phase.get_or_insert_with(|| "embed".to_string());
                        remaining_embed = embed_targets.clone();
                        over_limit = true;
                    }
                }
                if count_budget_hit {
                    report.partial = true;
                    report.stop_phase.get_or_insert_with(|| "embed".to_string());
                    remaining_embed = embed_targets;
                } else if !over_limit {
                    for (slice_idx, slice) in embed_targets.chunks(PATH_EMBED_BATCH).enumerate() {
                        if deadline_hit(deadline) {
                            report.partial = true;
                            report.stop_phase.get_or_insert_with(|| "embed".to_string());
                            remaining_embed
                                .extend_from_slice(&embed_targets[slice_idx * PATH_EMBED_BATCH..]);
                            break;
                        }
                        let errors_before = report.errors;
                        let emb = embed_missing(
                            conn,
                            pass,
                            plan.dims,
                            plan.quant,
                            deadline,
                            Some(slice),
                            true,
                            &mut report,
                        )?;
                        report.embedded += emb;
                        if report.embed_skipped.is_some()
                            || (report.partial && deadline_hit(deadline))
                            || report.errors > errors_before
                        {
                            report.partial = true;
                            report.stop_phase.get_or_insert_with(|| "embed".to_string());
                            let still = crate::vector::paths_missing_vectors(conn, slice)?;
                            remaining_embed.extend(still);
                            let rest_start = ((slice_idx + 1) * PATH_EMBED_BATCH).min(embed_targets.len());
                            remaining_embed.extend_from_slice(&embed_targets[rest_start..]);
                            break;
                        }
                    }
                }
            }
            let json = serde_json::to_string(&remaining_embed).unwrap_or_else(|_| "[]".into());
            upsert_meta(conn, PENDING_EMBED_META, &json)?;
            embed_remaining = remaining_embed.len();
        } else if !prescan.pending_embed.is_empty() {
            upsert_meta(conn, PENDING_EMBED_META, "[]")?;
        }
    } else if expect_embed && plan.embed_enabled() {
        if !embed_targets.is_empty() {
            let mut still_missing: Vec<String> = Vec::new();
            for (slice_idx, slice) in embed_targets.chunks(PATH_EMBED_BATCH).enumerate() {
                if deadline_hit(deadline) {
                    still_missing
                        .extend_from_slice(&embed_targets[slice_idx * PATH_EMBED_BATCH..]);
                    break;
                }
                still_missing.extend(crate::vector::paths_missing_vectors(conn, slice)?);
            }
            if !still_missing.is_empty() {
                let json =
                    serde_json::to_string(&still_missing).unwrap_or_else(|_| "[]".into());
                upsert_meta(conn, PENDING_EMBED_META, &json)?;
                report.partial = true;
                report
                    .stop_phase
                    .get_or_insert_with(|| "embed_deferred".to_string());
                embed_remaining = still_missing.len();
            } else {
                upsert_meta(conn, PENDING_EMBED_META, "[]")?;
            }
        } else if !prescan.pending_embed.is_empty() {
            upsert_meta(conn, PENDING_EMBED_META, "[]")?;
        }
    }

    // `built_at` is the time the index content last changed, not the time a
    // new file last appeared.
    if report.indexed + report.updated + report.removed + report.embedded > 0
        || get_meta(conn, "built_at").is_none()
    {
        upsert_meta(conn, "built_at", &now_iso())?;
    }

    finalize_links(conn, &mut report, deadline)?;

    // Record the revision once the whole pass completed (never on a budgeted
    // partial run, so remaining unvisited documents still get migrated next).
    if !report.partial {
        upsert_meta(conn, "format_rev", FORMAT_REV)?;
    }
    if deadline.is_none()
        && (report.indexed + report.updated + report.removed + report.embedded > 0
            || read_cached_stats(conn).is_none())
    {
        refresh_cached_stats(conn)?;
    }

    if report.partial {
        report.remaining_est = prescan.priority_docs.len().saturating_sub(priority_idx)
            + prescan.mtime_only_docs.len().saturating_sub(mtime_idx)
            + prescan.vanished.len().saturating_sub(vanished_idx)
            + report.deferred_large_docs
            + embed_remaining;
    }

    Ok(report)
}

/// Resolve the backlink edge table once per run when anything changed or the
/// index predates `links_rev`. Idle runs keep their existing edges in O(1).
fn finalize_links(
    conn: &Connection,
    report: &mut IndexReport,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    let links_meta = get_meta(conn, crate::backlink::LINKS_META);
    let needs_backfill = !matches!(
        links_meta.as_deref(),
        Some(crate::backlink::LINKS_REV) | Some(crate::backlink::LINKS_DIRTY)
    );
    let needs_links = report.indexed + report.updated + report.removed > 0
        || links_meta.as_deref() != Some(crate::backlink::LINKS_REV);
    if needs_links {
        if deadline_hit(deadline) {
            report.partial = true;
            report.stop_phase.get_or_insert_with(|| "links".to_string());
            if report.indexed + report.updated + report.removed > 0 && !needs_backfill {
                upsert_meta(conn, crate::backlink::LINKS_META, crate::backlink::LINKS_DIRTY)?;
            }
            report.links_resolved = crate::backlink::count_links(conn);
        } else {
            let res = crate::backlink::backfill_targets_if_needed(conn).and_then(|_| {
                upsert_meta(conn, crate::backlink::LINKS_META, crate::backlink::LINKS_DIRTY)?;
                crate::backlink::rebuild_links(conn)
            });
            match res {
                Ok(n) => report.links_resolved = n,
                Err(e) => {
                    report.errors += 1;
                    report.first_error.get_or_insert(format!("links: {e:#}"));
                }
            }
        }
    } else {
        report.links_resolved = crate::backlink::count_links(conn);
    }
    Ok(())
}

/// Write one document: replace its chunks, reuse vectors whose `vhash` already
/// exists anywhere in this collection database.
///
/// The rewrite is a *diff by `chunk_id`*, not a delete-and-reinsert. A chunk id
/// is `hash(path, seq, text)`, so an id that survives has identical text: its
/// row, its `vec` row and its `vectors` row stay exactly where they are and only
/// the fields that can legitimately differ (line numbers, heading, frontmatter
/// metadata, and the FTS row built from them) are refreshed. A header-only edit
/// of a 2,000-note collection therefore touches no vector at all. Only ids that
/// vanished are deleted, and only ids that are new are inserted.
///
/// `rebuild_fts` forces the FTS refresh for surviving chunks even when none of
/// its inputs changed: a format revision may change how those inputs are
/// tokenized.
enum WriteOutcome {
    Written { written: usize, reused: usize },
    DeferredLargeDoc,
    BudgetExceeded,
}

fn write_document(
    conn: &Connection,
    doc: &Doc,
    chunk_opts: &ChunkOptions,
    plan: &IndexPlan<'_>,
    rebuild_fts: bool,
    force: bool,
) -> Result<(usize, usize)> {
    match write_document_budgeted(conn, doc, chunk_opts, plan, rebuild_fts, force, None)? {
        WriteOutcome::Written { written, reused } => Ok((written, reused)),
        WriteOutcome::DeferredLargeDoc | WriteOutcome::BudgetExceeded => {
            unreachable!("unbudgeted write_document cannot defer or exceed budget")
        }
    }
}

fn autosync_byte_bound(plan: &IndexPlan<'_>, chunk_opts: &ChunkOptions) -> usize {
    let chunk_limit = if plan.embed_enabled() {
        MAX_AUTOSYNC_DOC_CHUNKS
    } else {
        MAX_AUTOSYNC_OFFLINE_CHUNKS
    };
    chunk_limit
        .saturating_mul(chunk_opts.target_chars.max(64))
        .saturating_mul(4)
}

fn write_document_budgeted(
    conn: &Connection,
    doc: &Doc,
    chunk_opts: &ChunkOptions,
    plan: &IndexPlan<'_>,
    rebuild_fts: bool,
    force: bool,
    deadline: Option<Instant>,
) -> Result<WriteOutcome> {
    if deadline_hit(deadline) {
        return Ok(WriteOutcome::BudgetExceeded);
    }
    if deadline.is_some() && !force && doc.body.len() > autosync_byte_bound(plan, chunk_opts) {
        return Ok(WriteOutcome::DeferredLargeDoc);
    }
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

    // What this document currently holds: id, stored line range / heading /
    // metadata, and whether the chunk has its vector.
    struct Old {
        id: i64,
        line_start: i64,
        line_end: i64,
        heading: Option<String>,
        meta_json: String,
        has_vector: bool,
    }
    let mut old: HashMap<String, Old> = HashMap::new();
    let mut removed_cids: Vec<(String, i64)> = Vec::new();
    if !force {
        let mut stmt = conn.prepare(&format!(
            "SELECT c.chunk_id, c.id, c.line_start, c.line_end, c.heading, c.meta_json, {}
               FROM chunks c WHERE c.path = ?1",
            crate::vector::has_vector_sql("c.id")
        ))?;
        let rows = stmt.query_map([doc.path.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Old {
                    id: r.get(1)?,
                    line_start: r.get(2)?,
                    line_end: r.get(3)?,
                    heading: r.get(4)?,
                    meta_json: r.get(5)?,
                    has_vector: r.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (cid, o) = row?;
            old.insert(cid, o);
        }
        let keep: HashSet<&str> = chunks.iter().map(|c| c.chunk_id.as_str()).collect();
        for (cid, o) in &old {
            if !keep.contains(cid.as_str()) {
                removed_cids.push((cid.clone(), o.id));
            }
        }
        if deadline.is_some() {
            let too_large = if plan.embed_enabled() {
                removed_cids.len() > MAX_AUTOSYNC_VEC_DELETES
                    || chunks.len() > MAX_AUTOSYNC_DOC_CHUNKS
            } else {
                chunks.len() > MAX_AUTOSYNC_OFFLINE_CHUNKS
            };
            if too_large {
                return Ok(WriteOutcome::DeferredLargeDoc);
            }
        }
    }

    if deadline_hit(deadline) {
        return Ok(WriteOutcome::BudgetExceeded);
    }

    let mut reused = 0usize;
    let mut written = 0usize;

    let tx = conn.unchecked_transaction()?;

    // The previous title is an input of every FTS row of this document.
    let old_title: Option<Option<String>> = tx
        .query_row("SELECT title FROM docs WHERE path = ?1", [doc.path.as_str()], |r| r.get(0))
        .optional()
        .context("read the previous title")?;
    let title_changed = old_title.as_ref().map(|t| t != &doc.title).unwrap_or(true);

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

    let mut own_vectors: HashMap<String, Vec<u8>> = HashMap::new();
    if force {
        // Forced single-document rebuild: clear ONLY this document's own chunks,
        // FTS rows, vector map rows, and stored vector rows; never touch vectors
        // belonging to other documents.
        delete_chunk_rows(&tx, &doc.path)?;
    } else {
        // Stash the vectors of the chunks about to be deleted so moved chunks
        // keep their embeddings without re-calling the provider.
        if plan.embed_enabled() {
            for (idx, (cid, _)) in removed_cids.iter().enumerate() {
                if idx % 8 == 0 && deadline_hit(deadline) {
                    return Ok(WriteOutcome::BudgetExceeded);
                }
                if let Some((h, blob)) = crate::vector::stored_for_chunk(&tx, cid)? {
                    own_vectors.insert(h, blob);
                }
            }
        }
        for (idx, (cid, rowid)) in removed_cids.iter().enumerate() {
            if idx % 8 == 0 && deadline_hit(deadline) {
                return Ok(WriteOutcome::BudgetExceeded);
            }
            delete_chunk(&tx, *rowid, cid)?;
        }
    }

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

    for (idx, chunk) in chunks.iter().enumerate() {
        if idx % 8 == 0 && deadline_hit(deadline) {
            return Ok(WriteOutcome::BudgetExceeded);
        }
        written += 1;
        if let Some(o) = old.get(&chunk.chunk_id) {
            // Same id, same text. Refresh only what can differ.
            let unchanged = o.line_start == chunk.line_start as i64
                && o.line_end == chunk.line_end as i64
                && o.heading == chunk.heading
                && o.meta_json == meta_json;
            if !unchanged {
                tx.execute(
                    "UPDATE chunks SET line_start = ?2, line_end = ?3, heading = ?4, meta_json = ?5
                      WHERE id = ?1",
                    params![o.id, chunk.line_start as i64, chunk.line_end as i64, chunk.heading, meta_json],
                )
                .with_context(|| format!("refresh chunk {}", chunk.chunk_id))?;
            }
            if rebuild_fts || title_changed || !unchanged {
                tx.execute("DELETE FROM fts WHERE rowid = ?1", [o.id])
                    .with_context(|| format!("delete fts row of {}", chunk.chunk_id))?;
                insert_fts(&tx, o.id, doc, chunk, &tags)?;
            }
            if o.has_vector {
                reused += 1;
            }
            continue;
        }

        let vhash = vector_hash(plan, &chunk.text_hash);
        let rowid = insert_chunk(&tx, doc, chunk, &meta_json, &tags)?;
        insert_fts(&tx, rowid, doc, chunk, &tags)?;

        // Reuse an existing vector for identical content, elsewhere in the db.
        // "No such row" is the normal miss; any other error is a real failure.
        //
        // The existence check is a correlated point lookup into `vec`. The
        // former `rowid IN (SELECT rowid FROM vec)` made SQLite materialise
        // every vector rowid of the collection for each chunk: 132 ms per
        // chunk on a 197k-vector collection, which is what capped indexing at
        // ~300 chunks a minute. The point lookup is 0.04 ms.
        let existing: Option<i64> = if force {
            None
        } else {
            crate::vector::find_reusable(&tx, &vhash).context("look up a reusable vector")?
        };
        match existing {
            Some(src) => {
                tx.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk.chunk_id, vhash],
                )?;
                if plan.embed_enabled() {
                    // Copy the stored vector blob rather than re-embedding.
                    //
                    // The blob is read into Rust and written back through the
                    // typed constructor, never `INSERT INTO vec ... SELECT
                    // vec_int8(embedding) FROM vec`: SQLite materialises a
                    // SELECT that reads the table it inserts into, the
                    // materialised value loses sqlite-vec's int8 subtype, and
                    // the insert is rejected ("expected int8, but a float32
                    // vector was provided"). That statement failed for every
                    // single copy, so any chunk whose text also existed in
                    // another document aborted that whole document.
                    let blob = crate::vector::read_blob(&tx, src)
                        .with_context(|| format!("read vector {src} for chunk {}", chunk.chunk_id))?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "vector row {src} for chunk {} vanished before it could be reused",
                                chunk.chunk_id
                            )
                        })?;
                    crate::vector::store_blob(&tx, rowid, &blob, plan.quant)
                        .with_context(|| format!("copy vector for chunk {}", chunk.chunk_id))?;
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
                    crate::vector::store_blob(&tx, rowid, blob, plan.quant)
                        .with_context(|| format!("restore own vector for chunk {}", chunk.chunk_id))?;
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

    // Link edges are derived from text the writer already holds, so recording
    // them costs no provider call and invalidates no vector. Only the raw targets
    // are stored here; resolving them needs the full document set and happens
    // once per index run (`rebuild_links`).
    let mut body = String::with_capacity(doc.body.len());
    for chunk in &chunks {
        body.push_str(&chunk.text);
        body.push('\n');
    }
    crate::backlink::write_document_targets(&tx, &doc.path, &body, &meta_json)?;

    clear_cached_stats(&tx)?;
    tx.commit()?;
    Ok(WriteOutcome::Written { written, reused })
}

impl IndexPlan<'_> {
    fn embed_enabled(&self) -> bool {
        self.provider_id != "none" && !self.model_id.is_empty()
    }
}

/// Chunks without a stored vector. Every chunk owns exactly one `vec` row and
/// deletes propagate, so the difference of the two counts is the backlog.
pub(crate) fn pending_chunks(conn: &Connection) -> Result<usize> {
    let chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let vectors = crate::vector::count_vectors(conn)?;
    Ok((chunks - vectors).max(0) as usize)
}

/// Compute embeddings for chunks that do not have a vector row yet.
///
/// Reads happen first, the HTTP batch happens outside any transaction, and only
/// the finished vectors are written — so a network failure leaves the index in a
/// valid state with fewer vectors, never with half-written rows.
///
/// Two built-in anti-runaway guards protect paid endpoints even when
/// `max_pending == 0`:
/// 1. **Per-run `vhash` idempotency**: a content hash is never sent to the
///    provider twice in the same run; duplicate chunks in the same batch or
///    later rounds copy the vector locally instead.
/// 2. **Consecutive-failure circuit breaker**: after
///    [`MAX_CONSECUTIVE_EMBED_FAILURES`] consecutive batch failures, the pass
///    aborts immediately and records the reason in `report.embed_skipped`.
fn embed_missing(
    conn: &Connection,
    pass: &EmbedPass<'_>,
    dims: usize,
    quant: &str,
    deadline: Option<std::time::Instant>,
    only_paths: Option<&[String]>,
    allow_cross_doc_reuse: bool,
    report: &mut IndexReport,
) -> Result<usize> {
    let concurrency = if deadline.is_some() { 1 } else { pass.concurrency.clamp(1, 16) };
    let batch = pass.embedder.batch_size();
    let mut total = 0usize;
    // Keyset cursor: chunks that could not be embedded this run are skipped, not
    // retried in a loop, and picked up by the next run.
    let mut after = 0i64;
    // Maps each `vhash` dispatched in this run to `Some(written_rowid)` once
    // persisted, or `None` while in-flight / if its batch failed.
    let mut seen_vhashes: HashMap<String, Option<i64>> = HashMap::new();
    let mut consecutive_failures = 0usize;
    let mut stats_cleared = false;

    struct UniqueItem {
        vhash: String,
        text: String,
        rowids: Vec<i64>,
    }

    loop {
        // Pull a round's worth of work, then embed it in parallel. Reading and
        // writing stay on this thread; only the HTTP calls are concurrent, so
        // there is no database threading to reason about.
        let want = batch * concurrency;
        let pending = match only_paths {
            Some(paths) => crate::vector::chunks_missing_vectors_for_paths(conn, paths, after, want)?,
            None => crate::vector::chunks_missing_vectors(conn, after, want)?,
        };
        let Some(last) = pending.last() else { break };
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            report.partial = true;
            break;
        }
        after = last.0;

        let mut unique: Vec<UniqueItem> = Vec::new();
        let mut round_idx: HashMap<String, usize> = HashMap::new();
        let mut reuse_stopped = false;
        for (idx, (rowid, cid, text, vhash)) in pending.into_iter().enumerate() {
            if idx % 16 == 0 && deadline_hit(deadline) {
                report.partial = true;
                reuse_stopped = true;
                break;
            }
            if let Some(&idx) = round_idx.get(&vhash) {
                unique[idx].rowids.push(rowid);
                continue;
            }
            if let Some(in_run_src) = seen_vhashes.get(&vhash) {
                // Already dispatched earlier in this run: never call the
                // provider a second time. Copy ONLY from the row written in
                // this run (so `--force` never copies another doc's old vector,
                // and a failed earlier batch stays pending).
                if let Some(src) = *in_run_src {
                    if let Some(blob) = crate::vector::read_blob(conn, src)? {
                        if !stats_cleared {
                            clear_cached_stats(conn)?;
                            stats_cleared = true;
                        }
                        crate::vector::store_blob(conn, rowid, &blob, quant)
                            .with_context(|| format!("reuse in-run vector for chunk {cid}"))?;
                        report.chunks_reused += 1;
                    }
                }
                continue;
            }
            if allow_cross_doc_reuse {
                if let Some(src) = crate::vector::find_reusable(conn, &vhash)? {
                    if let Some(blob) = crate::vector::read_blob(conn, src)? {
                        if !stats_cleared {
                            clear_cached_stats(conn)?;
                            stats_cleared = true;
                        }
                        crate::vector::store_blob(conn, rowid, &blob, quant)
                            .with_context(|| format!("reuse stored vector for chunk {cid}"))?;
                        seen_vhashes.insert(vhash, Some(rowid));
                        report.chunks_reused += 1;
                        continue;
                    }
                }
            }
            seen_vhashes.insert(vhash.clone(), None);
            round_idx.insert(vhash.clone(), unique.len());
            unique.push(UniqueItem { vhash, text, rowids: vec![rowid] });
        }
        if reuse_stopped {
            break;
        }
        if unique.is_empty() {
            continue;
        }

        let groups: Vec<&[UniqueItem]> = unique.chunks(batch).collect();
        let results: Vec<Result<Option<Vec<Vec<f32>>>>> = if groups.len() == 1 || concurrency == 1 {
            let mut out = Vec::with_capacity(groups.len());
            for group in &groups {
                if let Some(d) = deadline {
                    let rem = d.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        report.partial = true;
                        out.push(Ok(None));
                        continue;
                    }
                    let texts: Vec<String> = group.iter().map(|u| u.text.clone()).collect();
                    out.push(
                        pass.embedder
                            .embed_documents_bounded(&texts, rem.min(pass.embedder.timeout()), 1)
                            .map(Some),
                    );
                } else {
                    let texts: Vec<String> = group.iter().map(|u| u.text.clone()).collect();
                    out.push(pass.embedder.embed_documents(&texts).map(Some));
                }
            }
            out
        } else {
            std::thread::scope(|sc| {
                let mut handles = Vec::with_capacity(groups.len());
                for group in &groups {
                    let embedder = pass.embedder;
                    let texts: Vec<String> = group.iter().map(|u| u.text.clone()).collect();
                    handles.push(sc.spawn(move || embedder.embed_documents(&texts).map(Some)));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("embedding worker panicked"))))
                    .collect()
            })
        };

        let mut tripped = false;
        let mut budget_hit = report.partial;
        for (group, result) in groups.iter().zip(results.into_iter()) {
            match result {
                Ok(Some(vectors)) => {
                    // Always persist already-paid vectors returned by sibling
                    // workers in this round, even if another worker tripped the
                    // breaker or the deadline just passed.
                    consecutive_failures = 0;
                    let mut items: Vec<(i64, Vec<f32>)> = Vec::new();
                    let mut extra_copies = 0usize;
                    for (item, mut v) in group.iter().zip(vectors.into_iter()) {
                        if dims < v.len() {
                            v = crate::vector::truncate_normalized(&v, dims);
                        } else {
                            crate::vector::normalize(&mut v);
                        }
                        for (i, &rowid) in item.rowids.iter().enumerate() {
                            items.push((rowid, v.clone()));
                            if i > 0 {
                                extra_copies += 1;
                            }
                        }
                    }
                    if !stats_cleared {
                        clear_cached_stats(conn)?;
                        stats_cleared = true;
                    }
                    let written = crate::vector::write_embeddings(conn, dims, quant, &items)?;
                    for item in *group {
                        if let Some(&first_rowid) = item.rowids.first() {
                            seen_vhashes.insert(item.vhash.clone(), Some(first_rowid));
                        }
                    }
                    total += written.saturating_sub(extra_copies);
                    report.chunks_reused += extra_copies;
                }
                Ok(None) => {}
                Err(err) => {
                    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                        report.partial = true;
                        budget_hit = true;
                        continue;
                    }
                    if tripped {
                        continue;
                    }
                    consecutive_failures += 1;
                    report.first_error.get_or_insert(format!("embedding: {err:#}"));
                    report.errors += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_EMBED_FAILURES {
                        report.embed_skipped = Some(format!(
                            "embedding aborted after {consecutive_failures} consecutive provider failures: {err:#}"
                        ));
                        tripped = true;
                    }
                }
            }
        }
        if tripped || budget_hit {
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
        delete_chunk(tx, rowid, &cid)?;
    }
    Ok(())
}

/// One chunk and everything derived from it: FTS row, stored vector, vector
/// map row, then the chunk itself. Each step propagates its error.
fn delete_chunk(tx: &rusqlite::Transaction<'_>, rowid: i64, cid: &str) -> Result<()> {
    tx.execute("DELETE FROM fts WHERE rowid = ?1", [rowid])
        .with_context(|| format!("delete fts row of {cid}"))?;
    crate::vector::delete_for_chunk(tx, cid).with_context(|| format!("delete vector of {cid}"))?;
    tx.execute("DELETE FROM vectors WHERE chunk_id = ?1", [cid])
        .with_context(|| format!("delete vector map row of {cid}"))?;
    tx.execute("DELETE FROM chunks WHERE id = ?1", [rowid])
        .with_context(|| format!("delete chunk {cid}"))?;
    Ok(())
}

fn delete_document(conn: &Connection, path: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    delete_chunk_rows(&tx, path)?;
    tx.execute("UPDATE docs SET active = 0 WHERE path = ?1", [path])?;
    // A retired note must not keep emitting edges: its outbound links were
    // evidence about the corpus, and the note is no longer part of it. Before
    // link extraction ever ran the table does not exist, and there is nothing
    // to clean up — that is the only case where the delete may fail.
    if let Err(e) = tx.execute("DELETE FROM link_targets WHERE src_path = ?1", [path]) {
        if !e.to_string().contains("no such table") {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("delete link targets of {path}"));
        }
    }
    clear_cached_stats(&tx)?;
    tx.commit()?;
    Ok(())
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn clear_cached_stats(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE k IN ('stat_docs', 'stat_chunks', 'stat_vectors')",
        [],
    )?;
    Ok(())
}

fn read_cached_stats(conn: &Connection) -> Option<(i64, i64, i64)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT k, v FROM meta WHERE k IN ('stat_docs', 'stat_chunks', 'stat_vectors')",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()?;
    let mut docs = None;
    let mut chunks = None;
    let mut vectors = None;
    for row in rows {
        let (k, v) = row.ok()?;
        let parsed = v.parse::<i64>().ok().filter(|&n| n >= 0)?;
        match k.as_str() {
            STAT_DOCS_META => docs = Some(parsed),
            STAT_CHUNKS_META => chunks = Some(parsed),
            STAT_VECTORS_META => vectors = Some(parsed),
            _ => {}
        }
    }
    Some((docs?, chunks?, vectors?))
}

fn refresh_cached_stats(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let docs: i64 = tx.query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))?;
    let chunks: i64 = tx.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let vectors = crate::vector::count_vectors(&tx)?;
    upsert_meta(&tx, STAT_DOCS_META, &docs.to_string())?;
    upsert_meta(&tx, STAT_CHUNKS_META, &chunks.to_string())?;
    upsert_meta(&tx, STAT_VECTORS_META, &vectors.to_string())?;
    tx.commit()?;
    Ok(())
}

/// Counts for `keen status`.
pub fn collection_stats(conn: &Connection, name: &str) -> Result<crate::model::CollectionStats> {
    let (docs, chunks, vectors) = match read_cached_stats(conn) {
        Some(triple) => triple,
        None => (
            conn.query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))?,
            conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?,
            crate::vector::count_vectors(conn)?,
        ),
    };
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
    use crate::schema::open_rw;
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
                ..ChunkOptions::default()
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
    use crate::schema::open_rw;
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
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, breadcrumbs: true, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 2, max_pending: 0 }),
        };
        let orphans = "SELECT COUNT(*) FROM vec WHERE rowid NOT IN (SELECT id FROM chunks)";
        let unembedded = "SELECT COUNT(*) FROM chunks c WHERE NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = c.id)";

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

    /// The reuse lookup must stay a point lookup. Spelled with
    /// `rowid IN (SELECT rowid FROM vec)` SQLite materialises every vector rowid
    /// of the collection for each chunk (132 ms per chunk at 197k vectors, ~300
    /// chunks a minute); the plan is the deterministic thing to pin, not a
    /// timing.
    #[test]
    fn the_reuse_lookup_never_materialises_the_vec_table() {
        let root = std::env::temp_dir().join(format!("keen-w-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::schema::open_rw(&root.join("c.sqlite"), 8, "int8").unwrap();
        let plans = |sql: &str| -> String {
            let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows = st.query_map(rusqlite::params!["x"], |r| r.get::<_, String>(3)).unwrap();
            rows.map(|r| r.unwrap()).collect::<Vec<_>>().join(" | ")
        };
        let reuse = plans(crate::vector::REUSABLE_VECTOR_SQL);
        assert!(!reuse.contains("LIST SUBQUERY") && !reuse.contains("SCAN vec"), "{reuse}");
        let pending = {
            let mut st = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {}", crate::vector::MISSING_VECTORS_SQL))
                .unwrap();
            let rows = st.query_map(rusqlite::params![0i64, 10i64], |r| r.get::<_, String>(3)).unwrap();
            rows.map(|r| r.unwrap()).collect::<Vec<_>>().join(" | ")
        };
        assert!(!pending.contains("LIST SUBQUERY"), "{pending}");
        let _ = fs::remove_dir_all(&root);
    }

    /// One document that can never be indexed must not freeze the format
    /// revision: gated on "no errors at all", it would keep `format_changed`
    /// true forever and make every later run re-read and rewrite the whole
    /// collection. It is named in `failed_paths` and retried next run.
    #[test]
    fn a_document_that_can_never_be_indexed_does_not_freeze_the_revision() {
        let root = std::env::temp_dir().join(format!("keen-w-poison-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("ok.md"), "# 正常\n\n这一段可以正常索引。\n").unwrap();
        // Not valid UTF-8: `read_to_string` has no way to index it.
        fs::write(vault.join("bad.md"), [0x23, 0x20, 0xff, 0xfe, b'\n']).unwrap();
        let db = root.join("c.sqlite");
        let plan = || IndexPlan {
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
        let first = index_collection(&plan()).unwrap();
        assert_eq!(first.errors, 1, "{first:?}");
        assert_eq!(first.failed_paths.len(), 1);
        assert_eq!(first.failed_paths[0].0, "bad.md");
        assert!(first.failed_paths[0].1.contains("read"), "{:?}", first.failed_paths);
        assert_eq!(first.indexed, 1);
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, "format_rev").as_deref(), Some(FORMAT_REV),
                "the pass completed; one unindexable note must not block the revision");
        }

        // Second run: the healthy note is untouched (not `updated`), the broken
        // one is retried (it is in `failed_docs`), and the revision holds.
        let second = index_collection(&plan()).unwrap();
        assert_eq!((second.unchanged, second.updated), (1, 0), "{second:?}");
        assert_eq!(second.errors, 1);
        assert_eq!(second.failed_paths[0].0, "bad.md");

        // Fixing the document clears the retry entry.
        fs::write(vault.join("bad.md"), "# 修好了\n\n现在这一份也是合法 UTF-8。\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let third = index_collection(&plan()).unwrap();
        assert_eq!(third.errors, 0, "{third:?}");
        assert!(third.failed_paths.is_empty());
        assert_eq!(third.indexed, 1, "the retried document is indexed");
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, FAILED_DOCS_META).as_deref(), Some("[]"));
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// The spend guard: a backlog above `max_pending` is reported and nothing
    /// is sent; raising the limit lets the same pass run.
    #[test]
    fn a_backlog_above_the_limit_is_reported_not_sent() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 0..4 {
            fs::write(vault.join(format!("n{i}.md")), format!("# 笔记{i}\n\n第{i}篇独有的内容，用来产生互不相同的文本。\n")).unwrap();
        }
        let db = root.join("c.sqlite");
        let mk = |max_pending: usize| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 1, max_pending }),
        };
        let guarded = index_collection(&mk(2)).unwrap();
        assert_eq!(guarded.errors, 0);
        assert_eq!((guarded.embedded, guarded.pending_chunks), (0, 4));
        let why = guarded.embed_skipped.expect("the guard must say why it did nothing");
        assert!(why.contains("4 chunks") && why.contains("limit of 2"), "{why}");
        assert!(log.lock().unwrap().is_empty(), "nothing may reach the provider");

        let confirmed = index_collection(&mk(0)).unwrap();
        assert_eq!((confirmed.embedded, confirmed.pending_chunks), (4, 0), "{confirmed:?}");
        assert!(confirmed.embed_skipped.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// A chunk whose text already exists in another document reuses that
    /// document's vector through the copy path. The copy used to be a single
    /// `INSERT ... SELECT vec_int8(embedding) FROM vec`, which sqlite-vec
    /// rejects every time, so the second document was not indexed at all.
    #[test]
    fn identical_text_in_another_document_copies_its_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let shared = "资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。";
        fs::write(vault.join("a.md"), format!("# 共用\n\n{shared}\n")).unwrap();
        let db = root.join("c.sqlite");
        let mk = || IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 200, overlap_chars: 0, min_chars: 10, breadcrumbs: true, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        };
        let first = index_collection(&mk()).unwrap();
        assert_eq!((first.errors, first.embedded), (0, 1), "{:?}", first.first_error);

        // Later a second document repeats the paragraph verbatim.
        fs::write(vault.join("b.md"), format!("# 共用\n\n{shared}\n")).unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&mk()).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.indexed, 1);
        assert_eq!(second.chunks_reused, 1, "the repeated paragraph reuses a stored vector");
        assert_eq!(second.embedded, 0);
        assert!(log.lock().unwrap().is_empty(), "provider saw {:?}", log.lock().unwrap());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 2);
        let same: i64 = count(
            &db,
            "SELECT COUNT(DISTINCT embedding) FROM vec",
        );
        assert_eq!(same, 1, "both rows hold the same vector bytes");
        let _ = fs::remove_dir_all(&root);
    }

    /// A frontmatter-only edit (the shape of an OKF header migration) must not
    /// touch a single vector: same chunk rows, same `vec` rowids, nothing sent
    /// to the provider, but the new metadata is searchable and line numbers
    /// follow the longer header.
    #[test]
    fn a_header_only_edit_touches_no_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-header-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = "# 笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n";
        fs::write(vault.join("a.md"), format!("---\ntype: note\n---\n{body}")).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, breadcrumbs: true, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        };
        let first = index_collection(&plan).unwrap();
        assert_eq!(first.errors, 0, "{:?}", first.first_error);
        let ids = |db: &Path| -> Vec<(i64, String, i64)> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn.prepare("SELECT id, chunk_id, line_start FROM chunks ORDER BY id").unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let vec_rowids = |db: &Path| -> Vec<i64> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn.prepare("SELECT rowid FROM vec ORDER BY rowid").unwrap();
            let rows = st.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let before_chunks = ids(&db);
        let before_vec = vec_rowids(&db);
        assert!(before_chunks.len() >= 2);

        // Grow the header: new fields, 3 more lines, identical body.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(
            vault.join("a.md"),
            format!("---\ntype: note\ntags: [okf0two]\nsources: [x]\ngenerated:\n  by: tool\n---\n{body}"),
        )
        .unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&plan).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.updated, 1);
        assert_eq!(second.embedded, 0, "no text changed, so nothing is embedded");
        assert!(log.lock().unwrap().is_empty(), "provider saw {:?}", log.lock().unwrap());
        assert_eq!(second.chunks_reused, second.chunks_written, "{second:?}");

        let after_chunks = ids(&db);
        assert_eq!(after_chunks.len(), before_chunks.len());
        for (b, a) in before_chunks.iter().zip(&after_chunks) {
            assert_eq!((b.0, &b.1), (a.0, &a.1), "chunk rows must be kept, not re-created");
            assert!(a.2 > b.2, "line numbers follow the longer header: {b:?} -> {a:?}");
        }
        assert_eq!(vec_rowids(&db), before_vec, "not one vector row may be touched");
        // The new metadata is searchable.
        let hits = {
            let conn = crate::schema::open_ro(&db).unwrap();
            crate::lexical::search(&conn, "okf0two", None, 10).unwrap().0.len()
        };
        assert!(hits > 0, "the refreshed FTS rows must carry the new tag");
        let _ = fs::remove_dir_all(&root);
    }

    /// Same-run `vhash` idempotency: when two newly-added documents share an
    /// identical paragraph (both within one batch and across separate rounds),
    /// the provider is only called once for that `vhash` and every duplicate
    /// chunk receives the vector locally.
    #[test]
    fn same_run_vhash_idempotency_never_sends_duplicate_text_twice() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-idem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let dup = "# 共享\n\n同一段正文在多篇新笔记里重复出现，单轮内绝不能向嵌入接口发两次。\n";
        let mid = "# 独立\n\n中间放一篇完全不同的笔记，保证重复内容跨过不同 batch 轮次。\n";
        // Round 1 (batch_size=2): a.md + b.md -> intra-round vhash dedup.
        // Round 2 (batch_size=2): c.md + d.md -> cross-round vhash dedup against a.md.
        fs::write(vault.join("a.md"), dup).unwrap();
        fs::write(vault.join("b.md"), dup).unwrap();
        fs::write(vault.join("c.md"), mid).unwrap();
        fs::write(vault.join("d.md"), dup).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 200, overlap_chars: 0, min_chars: 10, breadcrumbs: true, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        };
        let r = index_collection(&plan).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.pending_chunks, 0, "every chunk must end up with a stored vector: {r:?}");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 4);
        let sent = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "duplicate vhash must never be sent twice in one run: {sent:?}");
        assert_eq!(r.embedded, 2, "{r:?}");
        assert_eq!(r.chunks_reused, 2, "{r:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Consecutive-failure circuit breaker: when the embedding provider fails
    /// `MAX_CONSECUTIVE_EMBED_FAILURES` batches in a row, the pass stops
    /// immediately instead of hammering through the remaining backlog, and
    /// records the reason in `embed_skipped`. A succeeding batch resets the
    /// failure streak so a single transient error does not trip the breaker.
    #[test]
    fn consecutive_provider_failures_trip_circuit_breaker() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn start_flaky_stub(fail_predicate: impl Fn(usize) -> bool + Send + Sync + 'static) -> (String, Arc<AtomicUsize>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_bg = Arc::clone(&hits);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut stream = stream;
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    if fail_predicate(n) {
                        let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail";
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            });
            (format!("http://{addr}/v1"), hits)
        }

        // Case 1: always 500 on 6 distinct files (batch_size=1, concurrency=1).
        // Each batch tries 3 times inside `embed_documents`, and after 3
        // consecutive failed batches the breaker stops — batches 4..6 are never sent.
        let (url, calls) = start_flaky_stub(|_| true);
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\ntimeout_secs = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-breaker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 0..6 {
            fs::write(vault.join(format!("n{i}.md")), format!("# Note {i}\n\nDistinct body number {i} for breaker test.\n")).unwrap();
        }
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        };
        let r = index_collection(&plan).unwrap();
        assert_eq!(r.errors, MAX_CONSECUTIVE_EMBED_FAILURES, "{r:?}");
        assert_eq!(r.embedded, 0);
        assert_eq!(r.pending_chunks, 6);
        let why = r.embed_skipped.as_deref().expect("circuit breaker must explain abort");
        assert!(why.contains("consecutive provider failures"), "{why}");
        // 3 batches * 3 internal retries = 9 HTTP calls (not 6 * 3 = 18).
        assert_eq!(calls.load(Ordering::SeqCst), MAX_CONSECUTIVE_EMBED_FAILURES * 3);

        // Case 2: fail only the first batch (HTTP calls 1..=3), then succeed on
        // the rest -> streak resets on batch 2 and the remaining 5 chunks embed.
        let (url2, _) = start_flaky_stub(|n| n <= 3);
        let cfg2: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url2}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\ntimeout_secs = 2\n"
        ))
        .unwrap();
        let embedder2 = crate::provider::Embedder::from_config(&cfg2).unwrap().unwrap();
        let plan2 = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder2.provider_id(),
            model_id: embedder2.model_id(),
            embed: Some(EmbedPass { embedder: &embedder2, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        };
        let r2 = index_collection(&plan2).unwrap();
        assert_eq!(r2.errors, 1, "{r2:?}");
        assert_eq!(r2.embedded, 5, "transient 1-batch error must not abort remaining batches: {r2:?}");
        assert!(r2.embed_skipped.is_none(), "{r2:?}");
        assert_eq!(r2.pending_chunks, 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// Targeted `index_paths` with `force = true` must clear and rebuild ONLY
    /// the named path's own chunks/vectors/links, preserve every other
    /// document's rows (including another document holding identical text/vhash),
    /// reject traversal/missing paths, and never embed unrelated pending docs.
    #[test]
    fn index_paths_rebuilds_only_target_and_preserves_shared_vectors_of_other_docs() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let shared = "跨文档共享的同一段正文，用来验证局部强制重算绝不误伤其他文档的向量行。";
        fs::write(vault.join("a.md"), format!("# 共享\n\n{shared}\n\n参见 [[b]]。\n")).unwrap();
        fs::write(vault.join("b.md"), format!("# 共享\n\n{shared}\n\n参见 [[b]]。\n")).unwrap();
        fs::write(vault.join("c.md"), "# 丙\n\n完全独立的第三篇笔记。\n").unwrap();
        let db = root.join("c.sqlite");
        let mk = |with_embed: bool| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 300, overlap_chars: 0, min_chars: 10, breadcrumbs: true, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: with_embed.then_some(EmbedPass {
                embedder: &embedder,
                dims: 8,
                quant: "int8",
                concurrency: 1,
                max_pending: 0,
            }),
        };

        let init = index_collection(&mk(true)).unwrap();
        assert_eq!(init.errors, 0, "{:?}", init.first_error);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 3);

        let doc_row = |path: &str| -> (i64, Vec<u8>) {
            let conn = crate::schema::open_ro(&db).unwrap();
            let id: i64 = conn
                .query_row("SELECT id FROM chunks WHERE path = ?1", [path], |r| r.get(0))
                .unwrap();
            let blob = crate::vector::read_blob(&conn, id).unwrap().expect("vector present");
            (id, blob)
        };
        let b_before = doc_row("b.md");
        let c_before = doc_row("c.md");

        // Invalid / traversal / missing paths fail explicitly before touching DB.
        for bad in ["", "../outside.md", "/etc/passwd", "no-such-file.md"] {
            assert!(
                index_paths(&mk(true), &[bad.to_string()], true).is_err(),
                "expected error for `{bad}`"
            );
        }

        // Incremental `--path a.md` without `--force` skips unchanged file.
        log.lock().unwrap().clear();
        let inc = index_paths(&mk(true), &["a.md".into()], false).unwrap();
        assert_eq!((inc.scanned, inc.unchanged, inc.updated, inc.embedded), (1, 1, 0, 0), "{inc:?}");
        assert!(log.lock().unwrap().is_empty());

        // Forced `--path a.md --force` clears ONLY a.md's own rows and re-embeds
        // a.md through the provider, while b.md (same text/vhash!) and c.md keep
        // their exact rowids and vector bytes untouched.
        log.lock().unwrap().clear();
        let forced = index_paths(&mk(true), &["./a.md".into()], true).unwrap();
        assert_eq!(forced.errors, 0, "{:?}", forced.first_error);
        assert_eq!((forced.scanned, forced.updated, forced.chunks_reused, forced.embedded), (1, 1, 0, 1), "{forced:?}");
        assert_eq!(log.lock().unwrap().len(), 1, "provider must embed only a.md");
        assert_eq!(doc_row("b.md"), b_before, "shared-text sibling b.md must be untouched");
        assert_eq!(doc_row("c.md"), c_before, "unrelated sibling c.md must be untouched");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 3);
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(crate::backlink::count_links(&ro), 1, "a.md -> b.md link preserved");

        // Adding a fourth unembedded note (d.md via --no-embed) must NOT be
        // embedded when targeting only a.md.
        fs::write(vault.join("d.md"), "# 丁\n\n尚未嵌入的第四篇笔记。\n").unwrap();
        let d_only = index_paths(&mk(false), &["d.md".into()], false).unwrap();
        assert_eq!((d_only.indexed, d_only.embedded), (1, 0));
        log.lock().unwrap().clear();
        let re_a = index_paths(&mk(true), &["a.md".into()], true).unwrap();
        assert_eq!(re_a.embedded, 1, "only a.md embedded, never unrelated pending d.md: {re_a:?}");
        assert_eq!(re_a.pending_chunks, 1, "d.md stays pending");
        assert_eq!(log.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// `index_paths` enforces the collection's `ScanOptions` (`.md`, `SKIP_DIRS`,
    /// `include_prefixes`, `exclude_prefixes`, `exclude_globs`, `.keenignore`)
    /// and stamps `format_rev` on a freshly-created DB so repeated `--path` calls
    /// hit the incremental `(mtime, size)` shortcut.
    #[test]
    fn index_paths_enforces_scan_rules_and_sets_format_rev_on_fresh_db() {
        let root = std::env::temp_dir().join(format!("keen-w-path-rules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("notes/drafts")).unwrap();
        fs::create_dir_all(vault.join("notes/ignored")).unwrap();
        fs::create_dir_all(vault.join("notes/.git")).unwrap();
        fs::create_dir_all(vault.join("other")).unwrap();
        fs::write(vault.join(".keenignore"), "notes/ignored/\n").unwrap();
        fs::write(vault.join("notes/ok.md"), "# 合法笔记\n\n符合扫描规则。\n").unwrap();
        fs::write(vault.join("notes/secret.env"), "TOKEN=nope\n").unwrap();
        fs::write(vault.join("notes/.git/config.md"), "# 跳过目录\n").unwrap();
        fs::write(vault.join("notes/drafts/wip.md"), "# 草稿\n").unwrap();
        fs::write(vault.join("notes/ignored/hide.md"), "# 被忽略\n").unwrap();
        fs::write(vault.join("notes/skip.tmp.md"), "# 排除通配\n").unwrap();
        fs::write(vault.join("other/out.md"), "# 不在前缀内\n").unwrap();

        let db = root.join("fresh.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions {
                include_prefixes: vec!["notes/".into()],
                exclude_prefixes: vec!["notes/drafts/".into()],
                exclude_globs: vec!["**/*.tmp.md".into()],
                respect_ignore: true,
                latest_release_only: true,
            },
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        for (bad, why) in [
            ("notes/secret.env", "Markdown"),
            ("notes/.git/config.md", "skipped directory"),
            ("notes/drafts/wip.md", "exclude_prefixes"),
            ("notes/ignored/hide.md", "ignore rules"),
            ("notes/skip.tmp.md", "exclude_globs"),
            ("other/out.md", "include_prefixes"),
        ] {
            let err = index_paths(&plan, &[bad.to_string()], false)
                .expect_err(&format!("expected rejection for `{bad}`"));
            assert!(
                err.to_string().contains(why),
                "rejection for `{bad}` should mention `{why}`, got: {err:#}"
            );
        }
        assert!(!db.exists(), "rejected --path calls must fail before creating DB");

        // Fresh DB created via `--path` records FORMAT_REV so the second
        // incremental call hits `(mtime, size)` and reports `unchanged = 1`.
        let r1 = index_paths(&plan, &["notes/ok.md".into()], false).unwrap();
        assert_eq!((r1.scanned, r1.indexed, r1.unchanged), (1, 1, 0), "{r1:?}");
        let r2 = index_paths(&plan, &["notes/ok.md".into()], false).unwrap();
        assert_eq!((r2.scanned, r2.indexed, r2.updated, r2.unchanged), (1, 0, 0, 1), "{r2:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Under `--force` (`allow_cross_doc_reuse = false`), if a document has two
    /// chunks with the same `vhash` across separate `embed_missing` rounds while
    /// a sibling document already holds an older vector for that `vhash`, Round 2
    /// must copy this run's newly embedded vector — never the sibling's stale one.
    #[test]
    fn force_cross_round_duplicate_vhash_never_copies_sibling_old_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-force-xround-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        let para = "重复段落内容用于测试跨轮次强制重算时绝不回退复制兄弟文档的旧向量。";
        let mid = "中间隔离段落，保证前后两个相同内容的分块落入不同的嵌入批次轮次。";
        fs::write(vault.join("b.md"), format!("{para}\n")).unwrap();
        fs::write(vault.join("a.md"), format!("{para}\n\n{mid}\n\n{para}\n")).unwrap();

        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 45,
                overlap_chars: 0,
                min_chars: 10,
                breadcrumbs: true,
                ..ChunkOptions::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                dims: 8,
                quant: "int8",
                concurrency: 1,
                max_pending: 0,
            }),
        };
        index_collection(&plan).unwrap();

        // Replace b.md's stored vector with a distinct sentinel vector so any
        // accidental copy from b.md is immediately detectable.
        let sentinel = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b_sentinel_blob = {
            let conn = open_rw(&db, 8, "int8").unwrap();
            let b_id: i64 = conn
                .query_row("SELECT id FROM chunks WHERE path = 'b.md'", [], |r| r.get(0))
                .unwrap();
            conn.execute("DELETE FROM vec WHERE rowid = ?1", [b_id]).unwrap();
            crate::vector::put(&conn, b_id, &crate::vector::f32_blob(&sentinel), 8, "int8").unwrap();
            crate::vector::read_blob(&conn, b_id).unwrap().unwrap()
        };

        log.lock().unwrap().clear();
        let forced = index_paths(&plan, &["a.md".into()], true).unwrap();
        assert_eq!(forced.errors, 0, "{:?}", forced.first_error);
        assert_eq!(forced.pending_chunks, 0, "{forced:?}");
        // a.md has 3 chunks (para, mid, para): para embedded once, mid once, 2nd para reused in-run.
        assert_eq!(forced.embedded, 2, "{forced:?}");
        assert_eq!(forced.chunks_reused, 1, "{forced:?}");
        assert_eq!(log.lock().unwrap().len(), 2);

        let conn = crate::schema::open_ro(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM chunks WHERE path = 'a.md' ORDER BY seq ASC")
            .unwrap();
        let a_ids: Vec<i64> = stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(a_ids.len(), 3, "a.md must split into 3 chunks");
        let b0 = crate::vector::read_blob(&conn, a_ids[0]).unwrap().unwrap();
        let b2 = crate::vector::read_blob(&conn, a_ids[2]).unwrap().unwrap();
        assert_eq!(b0, b2, "a.md's duplicate chunks must share this run's fresh vector");
        assert_ne!(b2, b_sentinel_blob, "Round 2 must never copy b.md's stale vector under --force");
        let b_id: i64 = conn
            .query_row("SELECT id FROM chunks WHERE path = 'b.md'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            crate::vector::read_blob(&conn, b_id).unwrap().unwrap(),
            b_sentinel_blob,
            "b.md's own vector must stay untouched"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod format_revision_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::schema::open_rw;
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

#[cfg(test)]
mod autosync_budget_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::schema::open_rw;
    use crate::testutil::start_stub;
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn budgeted_mtime_storm_prioritizes_new_docs_and_batches_verified_mtimes() {
        let root = std::env::temp_dir().join(format!("keen-w-storm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        // Create 105 small notes + 1 large dummy payload file referenced by mtime_only_docs
        // in the partial-stop subcheck below.
        for i in 0..105 {
            fs::write(vault.join(format!("n{i:03}.md")), format!("# Note {i}\n\nbody {i:03}\n")).unwrap();
        }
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
        let init = index_collection(&plan).unwrap();
        assert_eq!(init.indexed, 105);

        // Simulate an mtime storm: shift stored mtime back by 100s on all 105 docs,
        // edit n000.md with the EXACT SAME byte length, and add brand_new.md.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("UPDATE docs SET mtime = mtime - 100", []).unwrap();
        }
        fs::write(vault.join("n000.md"), "# Note 0\n\nEDIT 000\n").unwrap();
        fs::write(vault.join("brand_new.md"), "# Brand New\n\nfresh token zeta\n").unwrap();

        let full = index_collection_budgeted(&plan, Some(Instant::now() + Duration::from_secs(10))).unwrap();
        assert!(!full.partial, "{full:?}");
        assert_eq!(full.indexed, 1, "brand_new.md indexed");
        assert_eq!(full.updated, 1, "same-size edit n000.md must NOT be skipped");
        assert_eq!(full.unchanged, 104, "104 unchanged notes batch-refreshed mtime");

        // Next idle run confirms all 106 mtimes were persisted in SQLite.
        let idle = index_collection_budgeted(&plan, Some(Instant::now() + Duration::from_secs(10))).unwrap();
        assert_eq!(idle.unchanged, 106);
        assert_eq!(idle.indexed + idle.updated, 0);

        // Now verify mid-mtime_verify timeout: construct a Prescan with 1 tiny
        // priority doc and 400 heavy (512 KiB) mtime_only_docs so SHA-256 hits
        // the deadline mid-mtime_verify AFTER indexing the priority doc.
        let big_blob_path = root.join("heavy.md");
        fs::write(&big_blob_path, format!("# Heavy\n\n{}\n", "a".repeat(512 * 1024))).unwrap();
        let heavy_meta = fs::metadata(&big_blob_path).unwrap();
        let (hmtime, hsize) = file_mtime_size(&heavy_meta);
        fs::write(vault.join("small_prio.md"), "# Prio\n\nsmall prio body\n").unwrap();
        let prio_meta = fs::metadata(vault.join("small_prio.md")).unwrap();
        let (pmtime, psize) = file_mtime_size(&prio_meta);

        let mut known = HashMap::new();
        let mut seen = HashSet::new();
        let mut mtime_only_docs = Vec::new();
        let conn = open_rw(&db, 8, "int8").unwrap();
        let heavy_hash = crate::parse::doc_hash_of(&fs::read_to_string(&big_blob_path).unwrap());
        for i in 0..400 {
            let rel = format!("heavy_{i:03}.md");
            seen.insert(rel.clone());
            known.insert(rel.clone(), (heavy_hash.clone(), hmtime - 50, hsize));
            conn.execute(
                "INSERT INTO docs(path, title, doc_hash, mtime, size, active, indexed_at)
                 VALUES(?1, 'H', ?2, ?3, ?4, 1, '2026-01-01T00:00:00Z')",
                params![rel, heavy_hash, hmtime - 50, hsize],
            )
            .unwrap();
            mtime_only_docs.push(ScannedMeta {
                abs: big_blob_path.clone(),
                rel,
                mtime: hmtime,
                size: hsize,
            });
        }
        drop(conn);
        seen.insert("small_prio.md".into());
        let prescan = Prescan {
            scanned: 401,
            known,
            remaining_retry: HashSet::new(),
            seen,
            priority_docs: vec![ScannedMeta {
                abs: vault.join("small_prio.md"),
                rel: "small_prio.md".into(),
                mtime: pmtime,
                size: psize,
            }],
            mtime_only_docs,
            vanished: Vec::new(),
            stat_errors: Vec::new(),
            ignored: Vec::new(),
            pending_embed: Vec::new(),
            unchanged: 0,
            format_changed: false,
        };
        let partial = index_collection_with_prescan(
            &plan,
            prescan,
            Some(Instant::now() + Duration::from_millis(5)),
        )
        .unwrap();
        assert!(partial.partial, "{partial:?}");
        assert_eq!(partial.indexed, 1, "priority doc must index before mtime_verify");
        assert_eq!(partial.stop_phase.as_deref(), Some("mtime_verify"), "{partial:?}");
        assert!(partial.remaining_est > 0, "{partial:?}");
        // Last unvisited heavy doc must keep its old mtime in SQLite.
        let ro = crate::schema::open_ro(&db).unwrap();
        let last_mtime: i64 = ro
            .query_row("SELECT mtime FROM docs WHERE path = 'heavy_399.md'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(last_mtime, hmtime - 50);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn budgeted_large_doc_is_deferred_while_small_doc_succeeds() {
        let (url, _log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 32\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();

        let root = std::env::temp_dir().join(format!("keen-w-largedef-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        let mk_paras = |prefix: &str, n: usize| -> String {
            (0..n)
                .map(|i| format!("## {prefix} {i}\n\n段落内容 {prefix} 编号 {i}，足够长以切分成独立分块进行向量存储。\n\n"))
                .collect()
        };
        // Large doc initially has >64 chunks.
        fs::write(vault.join("large.md"), mk_paras("old", 70)).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 40,
                overlap_chars: 0,
                min_chars: 10,
                breadcrumbs: true,
                ..ChunkOptions::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                dims: 8,
                quant: "int8",
                concurrency: 1,
                max_pending: 0,
            }),
        };
        let init = index_collection(&plan).unwrap();
        assert_eq!(init.errors, 0);
        let old_hash: String = crate::schema::open_ro(&db)
            .unwrap()
            .query_row("SELECT doc_hash FROM docs WHERE path = 'large.md'", [], |r| r.get(0))
            .unwrap();
        let old_chunks: i64 = crate::schema::open_ro(&db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM chunks WHERE path = 'large.md'", [], |r| r.get(0))
            .unwrap();
        assert!(old_chunks as usize > MAX_AUTOSYNC_VEC_DELETES);

        // Rewrite large.md (>64 vector deletes) and also add small.md.
        std::thread::sleep(Duration::from_millis(1100));
        fs::write(vault.join("large.md"), mk_paras("new", 70)).unwrap();
        fs::write(vault.join("small.md"), "# Small\n\nquick small note\n").unwrap();

        let partial = index_collection_budgeted(&plan, Some(Instant::now() + Duration::from_secs(10))).unwrap();
        assert!(partial.partial, "{partial:?}");
        assert_eq!(partial.deferred_large_docs, 1, "{partial:?}");
        assert_eq!(partial.stop_phase.as_deref(), Some("large_doc"));
        assert_eq!(partial.indexed, 1, "small.md must still be indexed: {partial:?}");
        assert_eq!(partial.updated, 0, "deferred large.md must not be counted updated");

        // Old rows/hash for large.md remain completely untouched in SQLite.
        let ro = crate::schema::open_ro(&db).unwrap();
        let cur_hash: String = ro
            .query_row("SELECT doc_hash FROM docs WHERE path = 'large.md'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cur_hash, old_hash);
        drop(ro);

        // Manual full index catches up the deferred large doc cleanly.
        let caught_up = index_collection(&plan).unwrap();
        assert!(!caught_up.partial);
        assert_eq!(caught_up.deferred_large_docs, 0);
        assert_eq!(caught_up.updated, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn budgeted_truncated_scan_preserves_existing_docs_and_failed_docs() {
        let root = std::env::temp_dir().join(format!("keen-w-trunc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("ok.md"), "# Ok\n\nhealthy note\n").unwrap();
        fs::write(vault.join("bad.md"), [0xffu8, 0xfe]).unwrap();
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
        let init = index_collection(&plan).unwrap();
        assert_eq!(init.indexed, 1);
        assert_eq!(init.errors, 1);

        // Even if expired deadline truncates scan, ok.md is NOT deleted and failed_docs is untouched.
        let expired = Instant::now() - Duration::from_millis(1);
        let rep = index_collection_budgeted(&plan, Some(expired)).unwrap();
        assert!(rep.partial);
        assert_eq!(rep.removed, 0);

        let ro = crate::schema::open_ro(&db).unwrap();
        let active_docs: i64 = ro
            .query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(active_docs, 1);
        assert_eq!(get_meta(&ro, FAILED_DOCS_META).as_deref(), Some("[\"bad.md\"]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_links_budget_expiry_marks_links_dirty_for_next_run() {
        let root = std::env::temp_dir().join(format!("keen-w-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("hub.md"), "# Hub\n\ncenter\n").unwrap();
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
        index_collection(&plan).unwrap();

        // Simulate indexing one new linking doc, then deadline expiring right before finalize_links.
        let conn = open_rw(&db, 8, "int8").unwrap();
        let mut rep = IndexReport {
            indexed: 1,
            ..Default::default()
        };
        let expired = Instant::now() - Duration::from_millis(1);
        finalize_links(&conn, &mut rep, Some(expired)).unwrap();
        assert!(rep.partial);
        assert_eq!(rep.stop_phase.as_deref(), Some("links"));
        assert_eq!(
            get_meta(&conn, crate::backlink::LINKS_META).as_deref(),
            Some(crate::backlink::LINKS_DIRTY)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn budgeted_prechunk_byte_bound_defers_oversized_doc_without_reading_or_mutating() {
        let root = std::env::temp_dir().join(format!("keen-w-prechunk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("big.md"), "# Big\n\ninitial short version\n").unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 64,
                overlap_chars: 0,
                min_chars: 10,
                breadcrumbs: false,
                ..ChunkOptions::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_collection(&plan).unwrap();
        let old_hash: String = crate::schema::open_ro(&db)
            .unwrap()
            .query_row("SELECT doc_hash FROM docs WHERE path = 'big.md'", [], |r| r.get(0))
            .unwrap();

        // Write a body exceeding autosync_byte_bound (512 * 64 * 4 = 131_072) + 65_536 headroom.
        let oversized = "# Oversized\n\n".to_string() + &"a ".repeat(110_000);
        fs::write(vault.join("big.md"), oversized).unwrap();
        fs::write(vault.join("small.md"), "# Small\n\nquick note\n").unwrap();

        let partial =
            index_collection_budgeted(&plan, Some(Instant::now() + Duration::from_secs(10)))
                .unwrap();
        assert!(partial.partial, "{partial:?}");
        assert_eq!(partial.deferred_large_docs, 1, "{partial:?}");
        assert_eq!(partial.stop_phase.as_deref(), Some("large_doc"));
        assert_eq!(partial.indexed, 1, "{partial:?}");
        assert_eq!(partial.updated, 0, "{partial:?}");

        let ro = crate::schema::open_ro(&db).unwrap();
        let cur_hash: String = ro
            .query_row("SELECT doc_hash FROM docs WHERE path = 'big.md'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cur_hash, old_hash);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_doc_bounded_rejects_oversized_file() {
        let p = std::env::temp_dir().join(format!("keen-w-bounded-{}.md", std::process::id()));
        fs::write(&p, "x".repeat(200)).unwrap();
        let err = read_doc_bounded(&p, 100).unwrap_err();
        assert!(format!("{err:#}").contains("exceeds the 100 byte limit"), "{err:#}");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn collection_stats_uses_cached_meta_and_falls_back_cleanly() {
        let root = std::env::temp_dir().join(format!("keen-w-stats-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nfirst note\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n\nsecond note\n").unwrap();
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
        index_collection(&plan).unwrap();

        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("2"));
        assert_eq!(get_meta(&ro, "stat_chunks").as_deref(), Some("2"));
        assert_eq!(get_meta(&ro, "stat_vectors").as_deref(), Some("0"));
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (2, 2, 0));
        drop(ro);

        // index_paths keeps cached stats in sync.
        fs::write(vault.join("c.md"), "# C\n\nthird note\n").unwrap();
        index_paths(&plan, &["c.md".to_string()], false).unwrap();
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("3"));
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);

        // Deleting or poisoning cached stats falls back cleanly to exact live COUNT(*).
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            upsert_meta(&rw, "stat_docs", "not-a-number").unwrap();
        }
        let ro = crate::schema::open_ro(&db).unwrap();
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            clear_cached_stats(&rw).unwrap();
        }
        let ro = crate::schema::open_ro(&db).unwrap();
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);

        // Budgeted partial mutation clears stale stat_* and leaves them cleared
        // rather than reporting stale numbers.
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            refresh_cached_stats(&rw).unwrap();
        }
        let oversized = "# Oversized\n\n".to_string() + &"a ".repeat(110_000);
        fs::write(vault.join("big.md"), oversized).unwrap();
        fs::write(vault.join("d.md"), "# D\n\nfourth note\n").unwrap();
        let partial =
            index_collection_budgeted(&plan, Some(Instant::now() + Duration::from_secs(10)))
                .unwrap();
        assert!(partial.partial && partial.indexed >= 1, "{partial:?}");
        let ro = crate::schema::open_ro(&db).unwrap();
        assert!(get_meta(&ro, "stat_docs").is_none(), "partial budgeted mutation must leave stat_* cleared");
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (4, 4, 0));
        let _ = fs::remove_dir_all(&root);
    }
}
