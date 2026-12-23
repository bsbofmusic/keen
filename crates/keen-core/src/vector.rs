//! Vector storage and KNN over sqlite-vec.
//!
//! Measured capabilities of sqlite-vec 0.1.9 that this module depends on:
//!   * `vec0(embedding int8[N])` and `bit[N]` are supported.
//!   * the int8 quantizer is `vec_quantize_int8(vec_f32(v), 'unit')`.
//!     `vec_quantize_i8` does **not** exist.
//!   * `vec_slice(v, 0, d)` + `vec_normalize(v)` implement MRL truncation.
//!
//! Encoding a vector is therefore three SQL calls' worth of semantics expressed
//! as one INSERT expression, so that storage and query agree byte-for-byte.

use crate::filter::CompiledFilter;
use anyhow::{bail, Result};
use rusqlite::types::Value;
use rusqlite::Connection;

/// Build the SQL expression that turns a `float32` blob into the stored form.
///
/// `dims` is the storage dimension. When it is smaller than the model's native
/// dimension, the vector is sliced (MRL) and re-normalized — normalization is
/// mandatory after slicing, because truncating a unit vector un-normalizes it.
pub fn encode_expr(dims: usize, quant: &str) -> String {
    let sliced = format!("vec_normalize(vec_slice(vec_f32(?{{BLOB}}), 0, {dims}))");
    match quant {
        "int8" => format!("vec_quantize_int8({sliced}, 'unit')"),
        // `f32` is stored as-is in a `float[N]` column (`schema::vec_column_type`).
        _ => sliced,
    }
}

/// SQL expression that re-materialises a vector that is *already stored* in the
/// column's own encoding, reading `source` (a blob column or a `?n` placeholder).
///
/// sqlite-vec reads a bare blob as float32, so `VALUES(?1, ?2)` fails on an
/// `int8[N]` column with "expected to be of type int8, but a float32 vector was
/// provided". Copying a stored vector therefore has to name its type explicitly.
/// `quant` picks the constructor that matches the column: `int8[N]` or `float[N]`.
pub fn stored_expr_for(quant: &str, source: &str) -> String {
    match quant {
        "f32" => format!("vec_f32({source})"),
        _ => format!("vec_int8({source})"),
    }
}

/// Validate the prefix sqlite-vec will normalize for this collection.
pub(crate) fn validate_embedding_prefix(vector: &[f32], dims: usize) -> Result<()> {
    let Some(prefix) = vector.get(..dims) else {
        bail!("embedding length {} is shorter than storage dimension {dims}", vector.len());
    };
    if !crate::provider::valid_embedding(prefix) {
        bail!("invalid embedding prefix for storage dimension {dims}: expected a finite, nonzero f32 L2 norm");
    }
    Ok(())
}

/// Insert or replace a vector for `rowid`.
pub fn put(conn: &Connection, rowid: i64, blob: &[u8], dims: usize, quant: &str) -> Result<()> {
    if !blob.len().is_multiple_of(size_of::<f32>()) {
        bail!("embedding blob must contain whole f32 values");
    }
    validate_embedding_prefix(&blob_to_f32(blob), dims)?;
    let expr = encode_expr(dims, quant);
    let sql = format!("INSERT OR REPLACE INTO vec(rowid, embedding) VALUES(?1, {expr})");
    let blob_ph = sql.replace("{BLOB}", "2");
    conn.execute(&blob_ph, rusqlite::params![rowid, blob])?;
    Ok(())
}

/// Words that appear verbatim in the FTS breadcrumb header (`[path]`, `[src]`,
/// `source_type=...`, etc.) and therefore cannot be excluded via FTS alone
/// without risking false exclusion of chunks whose prose never mentions them.
const BREADCRUMB_RESERVED: &[&str] = &[
    "path",
    "heading",
    "date",
    "src",
    "type",
    "status",
    "confidence",
    "source_type",
    "source",
];

/// SQLite `GLOB` pattern matching any character that FTS5 `unicode61
/// remove_diacritics 2` could fold into an ASCII letter or digit (Latin
/// extended/diacritics, combining marks, presentation ligatures, and fullwidth
/// ASCII alphanumerics — deliberately excluding CJK ideographs and Chinese
/// fullwidth punctuation such as `，` and `：`).
const DIACRITIC_OR_FULLWIDTH_GLOB: &str = "*[\u{00AA}\u{00B2}-\u{00B5}\u{00B9}-\u{00BA}\u{00C0}-\u{036F}\u{1AB0}-\u{1EFF}\u{2C60}-\u{2C7F}\u{A720}-\u{A7FF}\u{FB00}-\u{FB4F}\u{FE20}-\u{FE2F}\u{FF10}-\u{FF19}\u{FF21}-\u{FF3A}\u{FF41}-\u{FF5A}]*";

/// Bare exclusions that can be safely pushed down into SQL before sqlite-vec
/// selects its top-k nearest neighbors. Only terms whose FTS5 match is provably
/// equivalent to [`crate::query::Operators::accepts_bare`] (under the row-level
/// breadcrumb and diacritic guards) are included; everything else falls through
/// to the post-KNN check on original fields.
#[derive(Debug, Default)]
pub(crate) struct PushdownExclusions {
    /// `(fts_phrase, raw_cjk, is_multi_char)`
    cjk_phrases: Vec<(String, String, bool)>,
    /// `(fts_phrase, lowercase_ascii_word)`
    ascii_words: Vec<(String, String)>,
}

impl PushdownExclusions {
    pub(crate) fn is_empty(&self) -> bool {
        self.cjk_phrases.is_empty() && self.ascii_words.is_empty()
    }
}

/// Partition bare exclusions into the subset that can be safely pushed down
/// into SQLite before KNN selection without ever falsely excluding a row.
pub(crate) fn pushdown_bare_exclusions(
    excluded: &[String],
    tok_opts: crate::tokenize::TokenizeOptions,
) -> PushdownExclusions {
    let mut out = PushdownExclusions::default();
    // FTS is always indexed with `identifier_split = true`; if the caller turned
    // it off for this query, leave all exclusions to post-KNN verification.
    if !tok_opts.identifier_split {
        return out;
    }
    let mut seen = std::collections::HashSet::new();
    for raw in excluded.iter().take(crate::query::MAX_EXCLUSIONS) {
        if raw.is_empty() {
            continue;
        }
        if raw.chars().all(crate::tokenize::is_cjk_char) {
            let toks = crate::tokenize::index_text_with(raw, tok_opts);
            if !toks.is_empty() && seen.insert(toks.clone()) {
                let is_multi = raw.chars().nth(1).is_some();
                out.cjk_phrases.push((format!("\"{toks}\""), raw.clone(), is_multi));
            }
            continue;
        }
        if raw.len() >= 2 && raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
            let lower = raw.to_ascii_lowercase();
            let parts = crate::tokenize::split_identifier(raw);
            if parts.len() == 1
                && parts[0] == lower
                && !BREADCRUMB_RESERVED.contains(&lower.as_str())
                && seen.insert(lower.clone())
            {
                out.ascii_words.push((format!("\"{lower}\""), lower));
            }
        }
    }
    out
}

/// Guard ensuring none of the five metadata fields injected into the FTS
/// breadcrumb (`date`, `status`, `confidence`, `source_type`, `extra.type`)
/// contains non-ASCII characters (so a CJK match cannot come from breadcrumbs).
const META_BREADCRUMB_ASCII_SQL: &str = "json_valid(c2.meta_json) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.date'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.date'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.status'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.status'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')) \
    AND NOT EXISTS (SELECT 1 FROM json_each(c2.meta_json, '$.extra') e \
        WHERE json_extract(e.value, '$[0]') = 'type' \
          AND length(COALESCE(json_extract(e.value, '$[1]'), '')) != octet_length(COALESCE(json_extract(e.value, '$[1]'), '')))";

/// KNN search across all stored vectors.
pub fn knn(
    conn: &Connection,
    query: &[f32],
    dims: usize,
    quant: &str,
    k: usize,
) -> Result<Vec<(i64, f32)>> {
    knn_with_filter(conn, query, dims, quant, k, None, None)
}

/// A `rowid IN` constraint lets sqlite-vec apply the metadata filter and any
/// provably equivalent bare exclusions before selecting the nearest k vectors.
/// The filter uses `c` as its chunk alias.
pub(crate) fn knn_with_filter(
    conn: &Connection,
    query: &[f32],
    dims: usize,
    quant: &str,
    k: usize,
    filter: Option<&CompiledFilter>,
    exclusions: Option<&PushdownExclusions>,
) -> Result<Vec<(i64, f32)>> {
    validate_embedding_prefix(query, dims)?;
    let (sql, args) = build_knn_sql(query, dims, quant, k, filter, exclusions);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, f32>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn build_knn_sql(
    query: &[f32],
    dims: usize,
    quant: &str,
    k: usize,
    filter: Option<&CompiledFilter>,
    exclusions: Option<&PushdownExclusions>,
) -> (String, Vec<Value>) {
    let expr = encode_expr(dims, quant).replace("{BLOB}", "1");
    let mut sql = format!("SELECT rowid, distance FROM vec WHERE embedding MATCH {expr} AND k = ?2");
    let mut args = vec![Value::Blob(f32_blob(query)), Value::Integer(k.max(1) as i64)];
    let excl = exclusions.filter(|e| !e.is_empty());

    if filter.is_some() || excl.is_some() {
        let mut clauses: Vec<String> = Vec::new();
        if let Some(filter) = filter {
            let predicate = filter.sql_at(args.len());
            args.extend(filter.args.iter().cloned());
            if filter.is_doc_level() && excl.is_none() {
                // The writer repeats identical frontmatter on every chunk. Probe one
                // per document, then use idx_chunks_path to expand only matched paths.
                clauses.push(format!(
                    "c.path IN (SELECT c.path FROM docs d JOIN chunks c ON c.id = \
                     (SELECT x.id FROM chunks x WHERE x.path = d.path LIMIT 1) \
                     WHERE {predicate})"
                ));
            } else {
                clauses.push(format!("({predicate})"));
            }
        }
        if let Some(excl) = excl {
            // Each exclusion runs its guards inside a `c.id NOT IN (SELECT c2.id ...)`
            // subquery driven by `c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?)`.
            // SQLite resolves the FTS hit set first and probes `chunks` by primary key,
            // so `GLOB` / `json_extract` / `json_each` never scan non-matching rows
            // even on a 200k+ chunk collection.
            for (fts_phrase, raw, is_multi) in &excl.cjk_phrases {
                args.push(Value::Text(fts_phrase.clone()));
                let p_fts = args.len();
                if *is_multi {
                    args.push(Value::Text(raw.clone()));
                    let p_raw = args.len();
                    // Multi-char CJK could theoretically bridge the end of a
                    // CJK breadcrumb heading into the start of `chunks.text`.
                    // Confirm either a real substring in one of the indexed
                    // text columns or that heading+path are pure ASCII.
                    clauses.push(format!(
                        "c.id NOT IN (SELECT c2.id FROM chunks c2 LEFT JOIN docs d2 ON d2.path = c2.path \
                         WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                         AND {META_BREADCRUMB_ASCII_SQL} \
                         AND (INSTR(c2.text, ?{p_raw}) > 0 \
                              OR INSTR(COALESCE(c2.heading, ''), ?{p_raw}) > 0 \
                              OR INSTR(COALESCE(d2.title, ''), ?{p_raw}) > 0 \
                              OR INSTR(c2.path, ?{p_raw}) > 0 \
                              OR (length(COALESCE(c2.heading, '')) = octet_length(COALESCE(c2.heading, '')) \
                                  AND length(c2.path) = octet_length(c2.path))))"
                    ));
                } else {
                    clauses.push(format!(
                        "c.id NOT IN (SELECT c2.id FROM chunks c2 \
                         WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                         AND {META_BREADCRUMB_ASCII_SQL})"
                    ));
                }
            }
            if !excl.ascii_words.is_empty() {
                args.push(Value::Text(DIACRITIC_OR_FULLWIDTH_GLOB.to_string()));
                let p_glob = args.len();
                let no_diacritics = format!(
                    "NOT (c2.path GLOB ?{p_glob} \
                     OR COALESCE(d2.title, '') GLOB ?{p_glob} \
                     OR COALESCE(c2.heading, '') GLOB ?{p_glob} \
                     OR c2.text GLOB ?{p_glob} \
                     OR c2.meta_json GLOB ?{p_glob})"
                );
                for (fts_phrase, lower) in &excl.ascii_words {
                    args.push(Value::Text(fts_phrase.clone()));
                    let p_fts = args.len();
                    args.push(Value::Text(lower.clone()));
                    let p_low = args.len();
                    clauses.push(format!(
                        "c.id NOT IN (SELECT c2.id FROM chunks c2 LEFT JOIN docs d2 ON d2.path = c2.path \
                         WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                         AND {META_BREADCRUMB_ASCII_SQL} \
                         AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.date'), '')), ?{p_low}) = 0 \
                         AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.status'), '')), ?{p_low}) = 0 \
                         AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')), ?{p_low}) = 0 \
                         AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')), ?{p_low}) = 0 \
                         AND NOT EXISTS (SELECT 1 FROM json_each(c2.meta_json, '$.extra') e \
                             WHERE json_extract(e.value, '$[0]') = 'type' \
                               AND INSTR(lower(COALESCE(json_extract(e.value, '$[1]'), '')), ?{p_low}) > 0) \
                         AND {no_diacritics})"
                    ));
                }
            }
        }
        sql.push_str(&format!(
            " AND rowid IN (SELECT v.rowid FROM chunks c JOIN vectors v ON v.chunk_id = c.chunk_id WHERE {})",
            clauses.join(" AND ")
        ));
    }
    sql.push_str(" ORDER BY distance ASC");
    (sql, args)
}

/// Populate the `vec` table for every chunk that has a computed embedding.
///
/// Embeddings are computed outside any transaction; this function only writes.
pub fn write_embeddings(
    conn: &Connection,
    dims: usize,
    quant: &str,
    items: &[(i64, Vec<f32>)],
) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let expr = encode_expr(dims, quant);
    let sql = format!("INSERT OR REPLACE INTO vec(rowid, embedding) VALUES(?1, {expr})");
    let sql = sql.replace("{BLOB}", "2");
    let tx = conn.unchecked_transaction()?;
    let mut n = 0usize;
    {
        let mut stmt = tx.prepare(&sql)?;
        for (rowid, v) in items {
            validate_embedding_prefix(v, dims)?;
            stmt.execute(rusqlite::params![rowid, f32_blob(v)])?;
            n += 1;
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Chunks whose vector row is missing, oldest first, with their text.
/// Chunks after `after_id` that have no stored vector. Keyset pagination
/// (`c.id > ?1`) so a long backlog is scanned once, not from the start for every
/// page; and a correlated point lookup into `vec` instead of
/// `NOT IN (SELECT rowid FROM vec)`, which materialised every vector rowid of the
/// collection on each call.
pub const MISSING_VECTORS_SQL: &str = "SELECT c.id, c.chunk_id, c.text, COALESCE(v.vhash, c.text_hash)
         FROM chunks c
         LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
         WHERE c.id > ?1
           AND (v.rowid IS NULL OR NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid))
         ORDER BY c.id ASC LIMIT ?2";

pub fn chunks_missing_vectors(
    conn: &Connection,
    after_id: i64,
    limit: usize,
) -> Result<Vec<(i64, String, String, String)>> {
    let mut stmt = conn.prepare(MISSING_VECTORS_SQL)?;
    let rows = stmt.query_map(rusqlite::params![after_id, limit as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Like [`chunks_missing_vectors`], restricted to chunks belonging to `paths`.
///
/// Used by targeted `keen index --path <rel>` so re-indexing one document never
/// pulls unrelated pending chunks from the rest of the collection.
pub fn chunks_missing_vectors_for_paths(
    conn: &Connection,
    paths: &[String],
    after_id: i64,
    limit: usize,
) -> Result<Vec<(i64, String, String, String)>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (0..paths.len())
        .map(|i| format!("?{}", i + 3))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT c.id, c.chunk_id, c.text, COALESCE(v.vhash, c.text_hash)
           FROM chunks c
           LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
          WHERE c.id > ?1
            AND c.path IN ({placeholders})
            AND (v.rowid IS NULL OR NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid))
          ORDER BY c.id ASC LIMIT ?2"
    );
    let mut args: Vec<rusqlite::types::Value> = Vec::with_capacity(paths.len() + 2);
    args.push(rusqlite::types::Value::Integer(after_id));
    args.push(rusqlite::types::Value::Integer(limit as i64));
    for p in paths {
        args.push(rusqlite::types::Value::Text(p.clone()));
    }
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Count chunks without a stored vector among `paths` only.
pub fn count_missing_for_paths(conn: &Connection, paths: &[String]) -> Result<usize> {
    if paths.is_empty() {
        return Ok(0);
    }
    let placeholders = (0..paths.len())
        .map(|i| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT COUNT(*)
           FROM chunks c
           LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
          WHERE c.path IN ({placeholders})
            AND (v.rowid IS NULL OR NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid))"
    );
    let args: Vec<rusqlite::types::Value> = paths
        .iter()
        .map(|p| rusqlite::types::Value::Text(p.clone()))
        .collect();
    let n: i64 = conn.query_row(&sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// Distinct document paths among `paths` that still have at least one chunk
/// without a stored vector in `vec`.
pub fn paths_missing_vectors(conn: &Connection, paths: &[String]) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut missing = std::collections::HashSet::new();
    for chunk in paths.chunks(500) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT c.path
               FROM chunks c
               LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
              WHERE c.path IN ({placeholders})
                AND (v.rowid IS NULL OR NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid))"
        );
        let args: Vec<rusqlite::types::Value> = chunk
            .iter()
            .map(|p| rusqlite::types::Value::Text(p.clone()))
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        for r in rows {
            missing.insert(r?);
        }
    }
    Ok(paths
        .iter()
        .filter(|p| missing.remove(p.as_str()))
        .cloned()
        .collect())
}

pub fn count_vectors(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0))?)
}

// ---------------------------------------------------------------------------
// The storage boundary.
//
// Everything that touches the `vec` virtual table lives in this module, and the
// rest of the engine only calls the functions below (plus `put`, `knn`,
// `write_embeddings`, `chunks_missing_vectors`). Replacing sqlite-vec with
// another ANN backend (usearch, a future sqlite-vec IVF index) changes this
// file and the `CREATE VIRTUAL TABLE` line in `schema.rs`, nothing else: the
// chunk, FTS and `vectors` (rowid <-> chunk_id <-> content hash) tables are
// ordinary SQLite and stay as they are.
// ---------------------------------------------------------------------------

/// SQL predicate: a stored vector exists for the row id given by `rowid_expr`
/// (a correlated point lookup; never write it as `IN (SELECT rowid FROM vec)`,
/// which materialises the whole table for every row it is evaluated for).
pub fn has_vector_sql(rowid_expr: &str) -> String {
    format!("EXISTS (SELECT 1 FROM vec e WHERE e.rowid = {rowid_expr})")
}

/// Whether the table holds at least one vector. An existence probe, not a
/// count: the tables hold hundreds of thousands of rows.
pub fn any_stored(conn: &Connection) -> bool {
    conn.query_row("SELECT 1 FROM vec LIMIT 1", [], |_| Ok(())).is_ok()
}

/// Row ids with this content hash (`vectors.vhash`) and a stored vector.
pub const REUSABLE_VECTOR_SQL: &str = "SELECT v.rowid FROM vectors v
      WHERE v.vhash = ?1 AND EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid)";

/// Read the first usable blob for this hash. An invalid legacy row may share
/// the hash of a valid vector produced by a later embedding pass.
pub(crate) fn find_reusable(
    conn: &Connection,
    vhash: &str,
    dims: usize,
    quant: &str,
) -> Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare_cached(REUSABLE_VECTOR_SQL)?;
    let mut rows = stmt.query([vhash])?;
    while let Some(row) = rows.next()? {
        if let Some(blob) = read_blob(conn, row.get(0)?)? {
            if reusable_blob(&blob, dims, quant) {
                return Ok(Some(blob));
            }
        }
    }
    Ok(None)
}

/// The stored (already encoded) bytes of one vector.
pub fn read_blob(conn: &Connection, rowid: i64) -> Result<Option<Vec<u8>>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row("SELECT embedding FROM vec WHERE rowid = ?1", [rowid], |r| r.get(0))
        .optional()?)
}

/// `(vhash, bytes)` of a usable stored vector for one chunk, if any.
pub(crate) fn stored_for_chunk(
    conn: &Connection,
    chunk_id: &str,
    dims: usize,
    quant: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    use rusqlite::OptionalExtension;
    let stored: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT v.vhash, e.embedding FROM vectors v JOIN vec e ON e.rowid = v.rowid
              WHERE v.chunk_id = ?1",
            [chunk_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(stored.filter(|(_, blob)| reusable_blob(blob, dims, quant)))
}

fn reusable_blob(blob: &[u8], dims: usize, quant: &str) -> bool {
    match quant {
        "f32" => {
            dims.checked_mul(size_of::<f32>()) == Some(blob.len())
                && crate::provider::valid_embedding(&blob_to_f32(blob))
        }
        "int8" => blob.len() == dims && blob.iter().any(|&byte| byte != 0),
        _ => false,
    }
}

/// Write an already-encoded vector (bytes as read back by [`read_blob`]) into
/// `rowid`. It has to be re-typed with the column's constructor: a bare blob is
/// read as float32 and rejected by an `int8[N]` column. Never express this as
/// `INSERT .. SELECT vec_int8(embedding) FROM vec`: SQLite materialises a SELECT
/// that reads the table it inserts into, the int8 subtype is lost, and the
/// insert fails every time.
pub fn store_blob(conn: &Connection, rowid: i64, blob: &[u8], quant: &str) -> Result<()> {
    let sql = format!("INSERT INTO vec(rowid, embedding) VALUES(?1, {})", stored_expr_for(quant, "?2"));
    conn.execute(&sql, rusqlite::params![rowid, blob])?;
    Ok(())
}

/// Delete the vector of a chunk (found through the `vectors` map).
pub fn delete_for_chunk(conn: &Connection, chunk_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM vec WHERE rowid = (SELECT rowid FROM vectors WHERE chunk_id = ?1)",
        [chunk_id],
    )?;
    Ok(())
}

/// `1 - cosine_distance`, clamped to `[0, 1]`.
///
/// The `vec` table **must** be declared `distance_metric=cosine`. Without it
/// sqlite-vec defaults to L2, and for int8-quantized vectors L2 distances are in
/// the tens (two nearby unit vectors at 512 dims measure ~36), so `1 - d`
/// clamps to zero and the entire vector arm silently contributes nothing.
/// Measured on the same pair: L2 gave 36.77, cosine gave 0.0427.
pub fn distance_to_sim(distance: f32) -> f32 {
    (1.0 - distance).clamp(0.0, 1.0)
}

pub fn f32_blob(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

pub fn blob_to_f32(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>().0.iter()
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// L2-normalize in place. Safe on a zero vector (leaves it untouched).
pub fn normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Client-side truncation mirror of `encode_expr`, used for validation tests.
pub fn truncate_normalized(v: &[f32], dims: usize) -> Vec<f32> {
    let mut out: Vec<f32> = v.iter().take(dims).cloned().collect();
    normalize(&mut out);
    out
}

pub fn validate_dims(actual: usize, expected: usize) -> Result<()> {
    if actual != expected {
        bail!("vector length {actual} != storage dimension {expected}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::open_rw;

    fn tmpdb(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-vec-{}-{}.sqlite", name, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn encode_expr_matches_measured_api() {
        let e = encode_expr(512, "int8");
        assert!(e.contains("vec_quantize_int8"), "{e}");
        assert!(e.contains("vec_slice"), "{e}");
        assert!(e.contains("vec_normalize"), "{e}");
        assert!(!e.contains("vec_quantize_i8("), "the nonexistent function must never appear: {e}");
    }

    #[test]
    fn put_and_knn_roundtrip_through_int8() {
        let p = tmpdb("rt");
        let conn = open_rw(&p, 8, "int8").unwrap();
        // Two orthogonal-ish vectors; the query matches the first.
        let a = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b = vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        put(&conn, 1, &f32_blob(&a), 8, "int8").unwrap();
        put(&conn, 2, &f32_blob(&b), 8, "int8").unwrap();
        let hits = knn(&conn, &a, 8, "int8", 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 1, "exact match must rank first: {hits:?}");
        assert!(hits[0].1 < hits[1].1);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn f32_quantization_writes_reuses_and_searches() {
        let p = tmpdb("f32");
        let conn = open_rw(&p, 8, "f32").unwrap();
        let a = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b = vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(write_embeddings(&conn, 8, "f32", &[(1, a.clone()), (2, b)]).unwrap(), 2);
        // The reuse path copies a stored vector in its own encoding.
        let n = conn
            .execute(
                &format!("INSERT INTO vec(rowid, embedding) SELECT 3, {} FROM vec WHERE rowid = 1", stored_expr_for("f32", "embedding")),
                [],
            )
            .unwrap();
        assert_eq!(n, 1);
        let hits = knn(&conn, &a, 8, "f32", 3).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits[0].1 < 1e-5 && hits[1].1 < 1e-5, "{hits:?}");
        let _ = std::fs::remove_file(&p);
    }

    const ZERO_PREFIX: [f32; 8] = [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0];

    #[test]
    fn batch_write_rejects_degenerate_mrl_prefix_and_rolls_back() {
        let p = tmpdb("batch-zero-prefix");
        let conn = open_rw(&p, 4, "f32").unwrap();
        let valid = vec![1.0, 0.0, 0.0, 0.0];
        let retained = truncate_normalized(&ZERO_PREFIX, 4);

        let result = write_embeddings(&conn, 4, "f32", &[(1, valid), (2, retained)]);
        assert!(result.is_err(), "invalid prefix was accepted: {result:?}");
        assert_eq!(count_vectors(&conn).unwrap(), 0, "failed batch must leave no vector rows");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn put_rejects_degenerate_mrl_prefix() {
        let p = tmpdb("put-zero-prefix");
        let conn = open_rw(&p, 4, "f32").unwrap();

        let result = put(&conn, 1, &f32_blob(&ZERO_PREFIX), 4, "f32");
        assert!(result.is_err(), "invalid prefix was accepted: {result:?}");
        assert_eq!(count_vectors(&conn).unwrap(), 0);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn knn_rejects_degenerate_mrl_query_at_the_collection_dimension() {
        let p = tmpdb("knn-zero-prefix");
        let conn = open_rw(&p, 4, "f32").unwrap();
        put(&conn, 1, &f32_blob(&[1.0, 0.0, 0.0, 0.0]), 4, "f32").unwrap();

        let err = knn(&conn, &ZERO_PREFIX, 4, "f32", 1).unwrap_err();
        assert!(err.to_string().contains("invalid embedding prefix"), "{err:#}");

        let native = tmpdb("knn-native-prefix");
        let native_conn = open_rw(&native, 8, "f32").unwrap();
        put(&native_conn, 1, &f32_blob(&ZERO_PREFIX), 8, "f32").unwrap();
        let hits = knn(&native_conn, &ZERO_PREFIX, 8, "f32", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].1.abs() < 1e-5, "expected an exact match: {hits:?}");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&native);
    }

    #[test]
    fn mrl_truncation_renormalizes() {
        let mut v = vec![0.6, 0.8, 0.0, 0.0];
        normalize(&mut v);
        let t = truncate_normalized(&v, 2);
        let norm: f32 = t.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "norm={norm}");
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn distance_maps_to_similarity() {
        assert!((distance_to_sim(0.0) - 1.0).abs() < 1e-6);
        assert!((distance_to_sim(2.0) - 0.0).abs() < 1e-6);
        assert_eq!(distance_to_sim(5.0), 0.0);
    }

    #[test]
    fn validate_dims_rejects_mismatch() {
        assert!(validate_dims(8, 8).is_ok());
        assert!(validate_dims(4, 8).is_err());
    }

    #[test]
    fn paths_missing_vectors_preserves_caller_order_and_deduplicates() {
        let p = tmpdb("missing-paths");
        let conn = open_rw(&p, 8, "int8").unwrap();
        let a = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        conn.execute(
            "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, text, text_hash)
             VALUES('c1', 'a.md', 0, 1, 2, 't1', 'h1'),
                   ('c2', 'b.md', 0, 1, 2, 't2', 'h2'),
                   ('c3', 'c.md', 0, 1, 2, 't3', 'h3')",
            [],
        )
        .unwrap();
        let row_a: i64 = conn
            .query_row("SELECT id FROM chunks WHERE chunk_id='c1'", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO vectors(rowid, chunk_id, vhash) VALUES(?1, 'c1', 'vh1')",
            [row_a],
        )
        .unwrap();
        put(&conn, row_a, &f32_blob(&a), 8, "int8").unwrap();

        let out = paths_missing_vectors(
            &conn,
            &["c.md".into(), "a.md".into(), "b.md".into(), "c.md".into()],
        )
        .unwrap();
        assert_eq!(out, vec!["c.md", "b.md"]);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn document_filter_probes_one_chunk_then_expands_matching_paths() {
        let p = tmpdb("doc-filter-plan");
        let conn = open_rw(&p, 8, "int8").unwrap();
        let excl = pushdown_bare_exclusions(
            &["blocked".to_string()],
            crate::tokenize::TokenizeOptions::default(),
        );
        for (input, exclusions, expand) in [
            ("status == 'stable' && has:tags && scope != 'private'", None, true),
            ("has:status", Some(&excl), false),
            ("has:Heading || has:status", None, false),
            ("has:title && Text between 'a'..'z'", None, false),
        ] {
            let filter = crate::filter::compile(input, "c").unwrap();
            let (sql, args) = build_knn_sql(&[1.; 8], 8, "int8", 10, filter.as_ref(), exclusions);
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan = stmt
                .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let probes = plan.iter().filter(|s| s.starts_with("SEARCH ") && s.contains("idx_chunks_path")).count();
            assert_eq!(probes, if expand { 2 } else { 0 }, "{input}: {plan:?}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn bare_exclusion_pushdown_drives_guard_subquery_from_fts_by_pk() {
        let p = tmpdb("pushdown-plan");
        let conn = open_rw(&p, 8, "int8").unwrap();
        let excl = pushdown_bare_exclusions(
            &["blocked".to_string(), "草稿".to_string()],
            crate::tokenize::TokenizeOptions::default(),
        );
        let q = [1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let (sql, args) = build_knn_sql(&q, 8, "int8", 10, None, Some(&excl));
        let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = conn.prepare(&explain_sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = plan.join("\n");
        assert!(
            joined.contains("SEARCH c2 USING INTEGER PRIMARY KEY (rowid=?)"),
            "expected inner exclusion guard to probe c2 by FTS rowid PK, got:\n{joined}"
        );
        let _ = std::fs::remove_file(&p);
    }
}
