//! The collection snapshot owns membership and filtering. Turso owns the
//! vector B-tree, the encoded payloads and exact cosine distance.

use crate::filter::CompiledFilter;
use crate::{schema, turso_codec, turso_store};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

pub(crate) fn location(conn: &Connection, id: i64) -> String {
    let path = conn.query_row(
        "SELECT c.path FROM vectors v JOIN chunks c USING(chunk_id) WHERE v.rowid=?1",
        [id], |r| r.get::<_, String>(0),
    );
    match path {
        Ok(path) => format!("vector {id} in {path:?}"),
        Err(_) => format!("vector {id}"),
    }
}

/// Return the norm of the exact prefix stored in this collection.
pub(crate) fn validate_embedding_prefix(vector: &[f32], dims: usize) -> Result<f32> {
    let Some(prefix) = vector.get(..dims) else {
        bail!("embedding length {} is shorter than storage dimension {dims}", vector.len());
    };
    crate::provider::embedding_norm(prefix).with_context(|| format!(
        "invalid embedding prefix for storage dimension {dims}: expected a finite, nonzero f32 L2 norm"
    ))
}

/// Insert or replace a vector for `rowid`.
pub fn put(conn: &Connection, rowid: i64, blob: &[u8], dims: usize, quant: &str) -> Result<()> {
    if !blob.len().is_multiple_of(size_of::<f32>()) {
        bail!("embedding blob must contain whole f32 values");
    }
    write_embeddings(conn, dims, quant, &[(rowid, blob_to_f32(blob))]).map(|_| ())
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
    Ok(knn_with_filter(conn, query, dims, quant, k, None, None)?.rows)
}

#[derive(Default)]
pub(crate) struct Neighbors {
    pub rows: Vec<(i64, f32)>,
    pub first_invalid: Option<i64>,
}

/// Pin metadata, exclusions, vector pages and the chunk mapping together.
pub(crate) fn knn_with_filter(
    conn: &Connection,
    query: &[f32],
    dims: usize,
    quant: &str,
    k: usize,
    filter: Option<&CompiledFilter>,
    exclusions: Option<&PushdownExclusions>,
) -> Result<Neighbors> {
    let encoded = turso_codec::encode(query, dims, quant)?;
    let _snapshot = conn.is_autocommit().then(|| conn.unchecked_transaction()).transpose()?;
    if !conn.query_row("SELECT EXISTS(SELECT 1 FROM vec)", [], |r| r.get::<_,bool>(0))? { return Ok(Neighbors::default()); }
    let (width, encoding) = shape(conn)?;
    ensure!(dims == width && encoding == quant, "vector profile mismatch");
    let mut args = Vec::new();
    let ids = if let Some(sql) = eligible_sql(&mut args, filter, exclusions) {
        // Exclude pending mappings before estimating selectivity or opening Turso.
        let mut stmt = conn.prepare(&format!("{sql} AND {}", has_vector_sql("v.rowid")))?;
        let mut ids = stmt.query_map(rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.is_empty() { return Ok(Neighbors::default()); }
        ids.sort_unstable();
        Some(ids)
    } else { None };
    turso_store::nearest(conn, encoded, dims, quant, k.max(1), ids.as_deref())
}

fn eligible_sql(
    args: &mut Vec<Value>,
    filter: Option<&CompiledFilter>,
    exclusions: Option<&PushdownExclusions>,
) -> Option<String> {
    let excl = exclusions.filter(|e| !e.is_empty());
    if let (Some(path), None) = (filter.and_then(CompiledFilter::exact_path), excl) {
        args.push(Value::Text(path.to_owned()));
        let n = args.len();
        return Some(format!("SELECT v.rowid FROM chunks c INDEXED BY idx_chunks_path
            JOIN vectors v ON v.chunk_id=c.chunk_id WHERE c.path=?{n}
            AND EXISTS (SELECT 1 FROM docs WHERE path=?{n})"));
    }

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
            excl.append_sql("c.id", &mut clauses, args);
        }
        return Some(format!(
            "SELECT v.rowid FROM chunks c JOIN vectors v ON v.chunk_id = c.chunk_id WHERE {}",
            clauses.join(" AND ")
        ));
    }
    None
}

/// Populate the `vec` table for every chunk that has a computed embedding.
///
/// Bind the collection's `profile_hash` before its first vector write.
pub fn write_embeddings(
    conn: &Connection,
    dims: usize,
    quant: &str,
    items: &[(i64, Vec<f32>)],
) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    persist(conn, dims, quant, items.iter().map(|(id, v)| Ok((*id, turso_codec::encode(v, dims, quant)?))))?;
    Ok(items.len())
}

// A caller may already be writing a document. Preserve its other changes if
// it catches an error, and never let it commit a partially written vector.
fn atomic(conn: &Connection, change: impl FnOnce() -> Result<()>) -> Result<()> {
    conn.execute_batch("SAVEPOINT keen_vectors")?;
    let result = (|| {
        schema::check_owner(conn)?;
        change()?;
        Ok(conn.execute_batch("RELEASE keen_vectors")?)
    })();
    if result.is_err() && !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK TO keen_vectors; RELEASE keen_vectors")?;
    }
    result
}

pub(crate) fn persist(conn: &Connection, dims: usize, quant: &str, rows: impl Iterator<Item = Result<(i64, Vec<u8>)>>) -> Result<()> {
    atomic(conn, || {
        schema::require_profile(conn)?;
        let (width, encoding) = shape(conn)?;
        ensure!(dims == width && encoding == quant, "vector profile mismatch");
        turso_store::write(conn, |db| {
            let mut members = conn.prepare_cached("INSERT OR REPLACE INTO vec(rowid) VALUES(?1)")?;
            turso_store::insert(db, rows.map(|row| {
                let (id, bytes) = row?;
                members.insert([id])?;
                Ok((id, bytes))
            }))
        })
    })
}

fn shape(conn: &Connection) -> Result<(usize, String)> {
    let dims = schema::get_meta(conn, "dims").context("missing vector dimensions")?.parse()?;
    Ok((dims, schema::get_meta(conn, "quant").context("missing vector quantization")?))
}

/// Chunks whose vector row is missing, oldest first, with their text.
/// Chunks after `after_id` that have no stored vector. Keyset pagination
/// (`c.id > ?1`) so a long backlog is scanned once, not from the start for every
/// page; and a correlated point lookup into `vec` instead of
/// `NOT IN (SELECT rowid FROM vec)`, which materialised every vector rowid of the
/// collection on each call.
pub const MISSING_VECTORS_SQL: &str = "SELECT c.id, c.chunk_id, c.text, COALESCE(v.vhash, c.text_hash), c.path, v.rowid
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

    /// The page cursor is a chunk id. The embedding destination is the mapped
    /// vector id. Missing mappings must fail before a billable request.
    pub(crate) fn for_embedding(&self, conn: &Connection, cursor: &mut i64, limit: usize)
        -> Result<Vec<(i64, String, String, String)>> {
        let mut stmt = conn.prepare_cached(&self.sql)?;
        let mut rows = stmt.query(self.params(*cursor, limit as i64))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            *cursor = row.get(0)?;
            let id = row.get::<_, Option<i64>>(5)?.context("missing vector mapping, re-index the affected note")?;
            out.push((id, row.get(1)?, row.get(2)?, row.get(3)?));
        }
        Ok(out)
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

/// Read the first usable blob for this hash. A damaged row may share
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
            if turso_codec::decode(&blob, dims, quant).is_ok() {
                return Ok(Some(blob));
            }
        }
    }
    Ok(None)
}

/// Read the original Turso BLOB, including its encoding and scale.
pub fn read_blob(conn: &Connection, rowid: i64) -> Result<Option<Vec<u8>>> {
    let _snapshot = conn.is_autocommit().then(|| conn.unchecked_transaction()).transpose()?;
    if !conn.query_row("SELECT EXISTS(SELECT 1 FROM vec WHERE rowid=?1)", [rowid], |r| r.get::<_, bool>(0))? {
        return Ok(None);
    }
    Ok(Some(turso_store::get(conn, rowid)?.context("missing Turso vector")?))
}

/// `(vhash, bytes)` of a usable stored vector for one chunk, if any.
pub(crate) fn stored_for_chunk(
    conn: &Connection,
    chunk_id: &str,
    dims: usize,
    quant: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    let stored: Option<(String, i64)> = conn.query_row(
        "SELECT vhash, rowid FROM vectors WHERE chunk_id=?1", [chunk_id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((hash, id)) = stored else { return Ok(None) };
    Ok(read_blob(conn, id)?.filter(|b| turso_codec::decode(b, dims, quant).is_ok()).map(|b| (hash, b)))
}

/// Reuse original bytes without a second quantization step.
pub fn store_blob(conn: &Connection, rowid: i64, blob: &[u8], quant: &str) -> Result<()> {
    let (dims, _) = shape(conn)?;
    turso_codec::decode(blob, dims, quant)?;
    persist(conn, dims, quant, std::iter::once(Ok((rowid, blob.to_vec()))))
}

/// Delete the vector of a chunk (found through the `vectors` map).
pub fn delete_for_chunk(conn: &Connection, chunk_id: &str) -> Result<()> {
    atomic(conn, || {
        let id: Option<i64> = conn.query_row(
            "DELETE FROM vec WHERE rowid=(SELECT rowid FROM vectors WHERE chunk_id=?1) RETURNING rowid",
            [chunk_id], |r| r.get(0),
        ).optional()?;
        if let Some(id) = id { turso_store::delete(conn, id)?; }
        Ok(())
    })
}

/// `1 - cosine_distance`, clamped to `[0, 1]`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::test_vector_db;

    fn tmpdb(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-vec-{}-{}.sqlite", name, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn unbound_writes_never_leave_an_unreadable_collection() -> Result<()> {
        let p = tmpdb("unbound");
        let db = schema::open_rw(&p, 2, "f32")?;
        let values = [1., 0.];
        assert!(put(&db, 1, &f32_blob(&values), 2, "f32").is_err());
        assert!(store_blob(&db, 1, &f32_blob(&values), "f32").is_err());
        assert_eq!(count_vectors(&db)?, 0);
        drop(db);
        schema::open_ro(&p)?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn wide_turso_vectors_round_trip_across_pages() -> Result<()> {
        for quant in ["int8", "f32"] {
            let p = tmpdb(&format!("wide-{quant}"));
            let dims = 32_769;
            let mut v = vec![0.; dims];
            v[dims - 1] = 1.;
            let db = test_vector_db(&p, dims, quant)?;
            write_embeddings(&db, dims, quant, &[(1, v.clone())])?;
            drop(db);
            let conn = schema::open_ro(&p)?;
            assert_eq!(knn(&conn, &v, dims, quant, 1)?, [(1, 0.)]);
            drop(conn);
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    #[test]
    fn int8_reuse_preserves_the_native_turso_payload() -> Result<()> {
        let p = tmpdb("native-copy");
        let conn = test_vector_db(&p, 3, "int8")?;
        put(&conn, 1, &f32_blob(&[3., -4., 0.]), 3, "int8")?;
        let original = turso_store::get(&conn, 1)?.unwrap();
        assert_eq!(read_blob(&conn, 1)?.unwrap(), original);
        store_blob(&conn, 2, &original, "int8")?;
        assert_eq!(turso_store::get(&conn, 2)?.unwrap(), original);
        assert!(store_blob(&conn, 3, &[1, 2, 3], "int8").is_err());
        assert_eq!(count_vectors(&conn)?, 2);
        drop(conn);
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn put_and_knn_roundtrip_through_int8() {
        let p = tmpdb("rt");
        let conn = test_vector_db(&p, 8, "int8").unwrap();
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
        let conn = test_vector_db(&p, 8, "f32").unwrap();
        let a = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b = vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(write_embeddings(&conn, 8, "f32", &[(1, a.clone()), (2, b)]).unwrap(), 2);
        // The reuse path copies a stored vector in its own encoding.
        let bytes = read_blob(&conn, 1).unwrap().unwrap();
        store_blob(&conn, 3, &bytes, "f32").unwrap();
        assert_eq!(read_blob(&conn, 3).unwrap().unwrap(), bytes);
        let hits = knn(&conn, &a, 8, "f32", 3).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits[0].1 < 1e-5 && hits[1].1 < 1e-5, "{hits:?}");
        let _ = std::fs::remove_file(&p);
    }

    const ZERO_PREFIX: [f32; 8] = [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0];

    #[test]
    fn batch_write_rejects_degenerate_mrl_prefix_and_rolls_back() {
        let p = tmpdb("batch-zero-prefix");
        let conn = test_vector_db(&p, 4, "f32").unwrap();
        let valid = vec![1.0, 0.0, 0.0, 0.0];
        let result = write_embeddings(&conn, 4, "f32", &[(1, valid), (2, ZERO_PREFIX.to_vec())]);
        assert!(result.is_err(), "invalid prefix was accepted: {result:?}");
        assert_eq!(count_vectors(&conn).unwrap(), 0, "failed batch must leave no vector rows");
        let tx = conn.unchecked_transaction().unwrap();
        let batch = [(3, vec![1.; 4]), (4, vec![0.; 4])];
        assert!(write_embeddings(&tx, 4, "f32", &batch).is_err());
        tx.commit().unwrap();
        assert_eq!(count_vectors(&conn).unwrap(), 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM turso_pages", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn put_rejects_degenerate_mrl_prefix() {
        let p = tmpdb("put-zero-prefix");
        let conn = test_vector_db(&p, 4, "f32").unwrap();

        let result = put(&conn, 1, &f32_blob(&ZERO_PREFIX), 4, "f32");
        assert!(result.is_err(), "invalid prefix was accepted: {result:?}");
        assert_eq!(count_vectors(&conn).unwrap(), 0);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn knn_rejects_degenerate_mrl_query_at_the_collection_dimension() {
        let p = tmpdb("knn-zero-prefix");
        let conn = test_vector_db(&p, 4, "f32").unwrap();
        put(&conn, 1, &f32_blob(&[1.0, 0.0, 0.0, 0.0]), 4, "f32").unwrap();

        let err = knn(&conn, &ZERO_PREFIX, 4, "f32", 1).unwrap_err();
        assert!(err.to_string().contains("invalid embedding prefix"), "{err:#}");

        let native = tmpdb("knn-native-prefix");
        let native_conn = test_vector_db(&native, 8, "f32").unwrap();
        put(&native_conn, 1, &f32_blob(&ZERO_PREFIX), 8, "f32").unwrap();
        let hits = knn(&native_conn, &ZERO_PREFIX, 8, "f32", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].1.abs() < 1e-5, "expected an exact match: {hits:?}");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&native);
    }

    #[test]
    fn mrl_truncation_renormalizes() {
        let t = blob_to_f32(&turso_codec::encode(&[3., 4., 99.], 2, "f32").unwrap());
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
    fn paths_missing_vectors_preserves_caller_order_and_deduplicates() {
        let p = tmpdb("missing-paths");
        let conn = test_vector_db(&p, 8, "int8").unwrap();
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
    fn exact_path_reads_mapped_ids_and_omits_pending_vectors() -> Result<()> {
        let p = tmpdb("exact-path");
        let conn = test_vector_db(&p, 1024, "int8")?;
        conn.execute_batch(
            "INSERT INTO docs(path, doc_hash, mtime, size, indexed_at) VALUES('a', 'h', 0, 0, 'now');
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<80)
             INSERT INTO chunks(chunk_id,path,seq,line_start,line_end,text,text_hash)
             SELECT i, 'a', i, 1, 1, '', '' FROM n;
             INSERT INTO vectors(rowid,chunk_id,vhash) SELECT 500-id,chunk_id,'' FROM chunks WHERE id<=80;",
        )?;
        let mut q = [0.0; 1024];
        q[0] = 1.0;
        let vector = |i: u8| {
            let mut v = [0.; 1024];
            v[0] = 100.;
            v[1] = f32::from(i);
            turso_codec::encode(&v, 1024, "int8")
        };
        for i in 1..=79 {
            store_blob(&conn, 500 - i64::from(i), &vector(i)?, "int8")?;
        }
        let search = |input: &str, k, excl: Option<&PushdownExclusions>| {
            let f = crate::filter::compile(input, "c")?;
            knn_with_filter(&conn, &q, 1024, "int8", k, f.as_ref(), excl).map(|n| n.rows)
        };
        let exact = "((PATH == 'a'))";
        let bits = |v: Vec<(i64, f32)>| {
            v.into_iter().map(|(id, d)| (id, d.to_bits())).collect::<Vec<_>>()
        };
        let expected = bits(search(exact, 400, None)?);
        assert_eq!(expected.len(), 79); // 80 mappings, one pending
        let mut cursor = 0;
        let pending = MissingVectors::excluding("[]").for_embedding(&conn, &mut cursor, 3)?;
        assert_eq!((pending[0].0,cursor), (420,80));
        assert_eq!(bits(search(exact, 80, None)?), expected);
        assert!(conn.is_autocommit());
        let tx = conn.unchecked_transaction()?;
        assert_eq!(bits(search(exact, 80, None)?), expected);
        assert!(!conn.is_autocommit());
        for input in ["path != 'b'", "path startswith 'a'", "path == 'a' || path == 'b'"] {
            assert_eq!(bits(search(input, 80, None)?), expected);
        }
        for input in ["date == 'a'", "tag == 'a'", "path == 'a' && has:tags"] {
            assert!(search(input, 80, None)?.is_empty());
        }
        let excl = pushdown_bare_exclusions(&["blocked".into()], Default::default());
        assert_eq!(bits(search(exact, 80, Some(&excl))?), expected);
        assert!(store_blob(&conn, 420, &[0;1024], "int8").is_err());
        store_blob(&conn, 420, &vector(79)?, "int8")?;
        assert_eq!(bits(search(exact, 80, None)?), bits(search(exact, 400, None)?));
        store_blob(&conn, 420, &vector(80)?, "int8")?;
        let eighty = bits(search(exact, 400, None)?);
        assert_eq!(eighty.len(), 80);
        assert_eq!(bits(search(exact, 80, None)?), eighty);
        // An 81st chunk has no stored vector, before or after its mapping arrives.
        conn.execute("INSERT INTO chunks(chunk_id,path,seq,line_start,line_end,text,text_hash)
                      VALUES('81','a',81,1,1,'','')", [])?;
        assert_eq!(bits(search(exact, 80, None)?), eighty);
        conn.execute("INSERT INTO vectors VALUES(419, '81', '')", [])?;
        assert_eq!(bits(search(exact, 80, None)?), eighty);
        // A filter matching only pending chunks must not touch the embedding store.
        conn.execute_batch("UPDATE chunks SET heading='waiting' WHERE chunk_id='81'; DROP TABLE turso_pages")?;
        assert!(search("heading == 'waiting'", 80, None)?.is_empty());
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
        let conn = test_vector_db(&p, 8, "int8").unwrap();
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
            let mut args = Vec::new();
            let sql = eligible_sql(&mut args, filter.as_ref(), exclusions).unwrap();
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
        let conn = test_vector_db(&p, 8, "int8").unwrap();
        let excl = pushdown_bare_exclusions(
            &["blocked".to_string(), "草稿".to_string()],
            crate::tokenize::TokenizeOptions::default(),
        );
        let mut args = Vec::new();
        let sql = eligible_sql(&mut args, None, Some(&excl)).unwrap();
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
