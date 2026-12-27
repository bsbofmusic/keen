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
use rusqlite::{Connection, OptionalExtension};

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

pub(crate) use crate::lexical::{pushdown_bare_exclusions, PushdownExclusions};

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
    let mut expr = encode_expr(dims, quant).replace("{BLOB}", "1");
    let mut blob = f32_blob(query);
    // Keep the eligibility check, point reads and any MATCH fallback in one
    // snapshot. A locally opened read-only transaction ends on drop.
    let _snapshot;
    if let (1024, "int8", 80, None, Some(path)) =
        (dims, quant, k, exclusions, filter.and_then(CompiledFilter::exact_path))
    {
        _snapshot = conn.is_autocommit().then(|| conn.unchecked_transaction()).transpose()?;
        let mut stmt = conn.prepare(
            "SELECT v.rowid FROM chunks c INDEXED BY idx_chunks_path
             LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
             WHERE c.path = ?1 AND EXISTS (SELECT 1 FROM docs WHERE path = ?1) LIMIT 81",
        )?;
        let ids = stmt.query_map([path], |r| r.get::<_, Option<i64>>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if ids.len() <= k {
            blob = conn.query_row(&format!("SELECT {expr}"), [&blob], |r| r.get(0))?;
            expr = stored_expr_for(quant, "?1");
            if let Some(hits) = point_distances(conn, &ids, &blob)? {
                return Ok(hits);
            }
        }
    }
    let (sql, args) = build_knn_sql(blob, &expr, k, filter, exclusions);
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

fn point_distances(conn: &Connection, ids: &[Option<i64>], query: &[u8]) -> Result<Option<Vec<(i64, f32)>>> {
    let mut stmt = conn.prepare(
        "SELECT vec_distance_cosine(embedding, vec_int8(?1)) FROM vec WHERE rowid = ?2",
    )?;
    let mut hits = Vec::with_capacity(ids.len());
    for &id in ids.iter().flatten() {
        match stmt.query_row((query, id), |r| r.get::<_, Option<f32>>(0)).optional()? {
            None => continue, // mapping exists, embedding is still pending
            Some(Some(d)) if d.is_finite() => hits.push((id, d)),
            _ => return Ok(None),
        }
    }
    hits.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    // Only MATCH knows vec0's tie order.
    Ok((!hits.windows(2).any(|w| w[0].1 == w[1].1)).then_some(hits))
}

fn build_knn_sql(
    blob: Vec<u8>,
    expr: &str,
    k: usize,
    filter: Option<&CompiledFilter>,
    exclusions: Option<&PushdownExclusions>,
) -> (String, Vec<Value>) {
    let mut sql = format!("SELECT rowid, distance FROM vec WHERE embedding MATCH {expr} AND k = ?2");
    let mut args = vec![Value::Blob(blob), Value::Integer(k.max(1) as i64)];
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
            excl.append_sql("c.id", &mut clauses, &mut args);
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
pub const MISSING_VECTORS_SQL: &str = "SELECT c.id, c.chunk_id, c.text, COALESCE(v.vhash, c.text_hash), c.path
         FROM chunks c
         LEFT JOIN vectors v ON v.chunk_id = c.chunk_id
         WHERE c.id > ?1
           AND (v.rowid IS NULL OR NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = v.rowid))
         ORDER BY c.id ASC LIMIT ?2";

/// Scope the same keyset query for the spend guard and every dispatch page.
/// A single JSON parameter also works for lists larger than SQLite's bind limit.
pub(crate) struct MissingVectors<'a> {
    sql: std::borrow::Cow<'static, str>,
    paths: Option<&'a str>,
}

impl<'a> MissingVectors<'a> {
    pub(crate) fn excluding(failed: &'a str) -> Self {
        if failed == "[]" {
            Self { sql: MISSING_VECTORS_SQL.into(), paths: None }
        } else {
            Self::filtered("NOT IN", failed)
        }
    }

    pub(crate) fn only(targets: &'a str) -> Self {
        Self::filtered("IN", targets)
    }

    fn filtered(op: &str, paths: &'a str) -> Self {
        let sql = format!("WITH chunks AS (SELECT * FROM main.chunks
            WHERE path {op} (SELECT value FROM json_each(?3))) {MISSING_VECTORS_SQL}");
        Self { sql: sql.into(), paths: Some(paths) }
    }

    fn params(&self, after: i64, limit: i64) -> impl rusqlite::Params + '_ {
        use rusqlite::types::ValueRef;
        let page = [ValueRef::Integer(after), ValueRef::Integer(limit)];
        rusqlite::params_from_iter(page.into_iter().chain(self.paths.map(|p| ValueRef::Text(p.as_bytes()))))
    }

    /// Lift the page limit inside SQLite before spending any limited budget.
    pub(crate) fn totals(&self, conn: &Connection) -> Result<(usize, i64)> {
        let sql = format!("SELECT COUNT(*), COALESCE(SUM(length(text)), 0) FROM ({})", self.sql);
        let (count, chars): (i64, i64) = conn.query_row(&sql, self.params(0, -1), |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((usize::try_from(count)?, chars))
    }

    pub(crate) fn count(&self, conn: &Connection) -> Result<usize> {
        let sql = format!("SELECT COUNT(*) FROM ({})", self.sql);
        let count: i64 = conn.query_row(&sql, self.params(0, -1), |r| r.get(0))?;
        Ok(usize::try_from(count)?)
    }

    pub(crate) fn pending_paths(&self, conn: &Connection) -> Result<Vec<String>> {
        let sql = format!("SELECT DISTINCT path FROM ({})", self.sql);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(self.params(0, -1), |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn page(
        &self,
        conn: &Connection,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String, String)>> {
        let mut stmt = conn.prepare_cached(&self.sql)?;
        let rows = stmt.query_map(self.params(after_id, limit as i64), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

pub fn chunks_missing_vectors(
    conn: &Connection,
    after_id: i64,
    limit: usize,
) -> Result<Vec<(i64, String, String, String)>> {
    MissingVectors::excluding("[]").page(conn, after_id, limit)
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
    MissingVectors::only(&serde_json::to_string(paths)?).page(conn, after_id, limit)
}

/// Count chunks without a stored vector among `paths` only.
pub fn count_missing_for_paths(conn: &Connection, paths: &[String]) -> Result<usize> {
    MissingVectors::only(&serde_json::to_string(paths)?).count(conn)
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
    fn exact_path_points_match_vec0_and_defer_ambiguous_cases() -> Result<()> {
        let p = tmpdb("exact-path");
        let conn = open_rw(&p, 1024, "int8")?;
        conn.execute_batch(
            "INSERT INTO docs(path, doc_hash, mtime, size, indexed_at) VALUES('a', 'h', 0, 0, 'now');
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<80)
             INSERT INTO chunks(chunk_id,path,seq,line_start,line_end,text,text_hash)
             SELECT i, 'a', i, 1, 1, '', '' FROM n;
             INSERT INTO vectors(rowid,chunk_id,vhash) SELECT 500-id,chunk_id,'' FROM chunks WHERE id<=80;",
        )?;
        let mut q = [0.0; 1024];
        q[0] = 1.0;
        let mut blob = [0_u8; 1024];
        blob[0] = 100;
        for i in 1..=79 {
            blob[1] = i;
            conn.execute(
                "INSERT INTO vec(rowid,embedding) VALUES(?1,vec_int8(?2))",
                rusqlite::params![500 - i64::from(i), &blob[..]],
            )?;
        }
        let search = |input: &str, k, excl: Option<&PushdownExclusions>| {
            let f = crate::filter::compile(input, "c")?;
            knn_with_filter(&conn, &q, 1024, "int8", k, f.as_ref(), excl)
        };
        let exact = "((PATH == 'a'))";
        let bits = |v: Vec<(i64, f32)>| {
            v.into_iter().map(|(id, d)| (id, d.to_bits())).collect::<Vec<_>>()
        };
        let expected = bits(search(exact, 400, None)?);
        assert_eq!(expected.len(), 79); // 80 mappings, one pending
        assert_eq!(bits(search(exact, 80, None)?), expected);
        assert!(conn.is_autocommit());
        let tx = conn.unchecked_transaction()?;
        // Hide MATCH-only columns while retaining the actual vec0 point reads.
        conn.execute_batch("CREATE TEMP VIEW vec AS SELECT rowid, embedding FROM main.vec")?;
        assert_eq!(bits(search(exact, 80, None)?), expected);
        assert!(!conn.is_autocommit());
        let expect_match = |input, k, excl| {
            let err = search(input, k, excl).unwrap_err();
            assert!(err.to_string().contains("no such column: distance"), "{input}: {err:#}");
        };
        for input in [
            "path != 'b'", "path startswith 'a'", "date == 'a'", "tag == 'a'",
            "path == 'a' && has:tags", "has:path || path == 'a'", "path == 'a' || path == 'b'",
        ] {
            expect_match(input, 80, None);
        }
        expect_match(exact, 400, None);
        let excl = pushdown_bare_exclusions(&["blocked".into()], Default::default());
        expect_match(exact, 80, Some(&excl));
        conn.execute("INSERT INTO main.vec(rowid,embedding) VALUES(420,vec_int8(zeroblob(1024)))", [])?;
        expect_match(exact, 80, None); // undefined cosine
        conn.execute("DELETE FROM main.vec WHERE rowid=420", [])?;
        conn.execute("INSERT INTO main.vec(rowid,embedding) VALUES(420,vec_int8(?1))", [&blob[..]])?;
        expect_match(exact, 80, None); // two identical distances
        conn.execute("DROP VIEW temp.vec", [])?;
        assert_eq!(bits(search(exact, 80, None)?), bits(search(exact, 400, None)?));
        conn.execute("DELETE FROM main.vec WHERE rowid=420", [])?;
        blob[1] = 80;
        conn.execute("INSERT INTO main.vec(rowid,embedding) VALUES(420,vec_int8(?1))", [&blob[..]])?;
        let eighty = bits(search(exact, 400, None)?);
        assert_eq!(eighty.len(), 80);
        assert_eq!(bits(search(exact, 80, None)?), eighty);
        // An 81st chunk closes the shortcut even before it has a vector mapping.
        conn.execute("INSERT INTO chunks(chunk_id,path,seq,line_start,line_end,text,text_hash)
                      VALUES('81','a',81,1,1,'','')", [])?;
        conn.execute("CREATE TEMP VIEW vec AS SELECT rowid FROM main.vec", [])?;
        expect_match(exact, 80, None);
        conn.execute("INSERT INTO vectors VALUES(419, '81', '')", [])?;
        expect_match(exact, 80, None);
        conn.execute("DROP VIEW temp.vec", [])?;
        assert_eq!(bits(search(exact, 80, None)?), eighty);
        conn.execute("DELETE FROM docs", [])?;
        assert!(search(exact, 80, None)?.is_empty());
        tx.commit()?;
        drop(conn);
        std::fs::remove_file(p)?;
        Ok(())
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
            let (sql, args) = build_knn_sql(vec![1; 8], "vec_int8(?1)", 10, filter.as_ref(), exclusions);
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
        let (sql, args) = build_knn_sql(vec![1; 8], "vec_int8(?1)", 10, None, Some(&excl));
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
