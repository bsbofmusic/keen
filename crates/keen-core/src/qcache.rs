//! Persistent LRU cache for query embeddings.
//!
//! Kept in its own database (`<index_dir>/query_cache.db`), never inside a
//! collection index. Two reasons:
//!
//! 1. Collection databases are opened `SQLITE_OPEN_READ_ONLY` during search.
//!    Writing a cache row into one would either fail or force a read-write
//!    handle on data the engine promises not to mutate.
//! 2. The cache is pure derived state. If it is deleted, the only consequence is
//!    one extra provider round trip — it must never be able to corrupt an index.
//!
//! The key includes the provider identity, so switching model, dimension or
//! instruction template can never serve a vector from a different embedding
//! space. That mistake produces plausible-looking nonsense rather than an
//! error, which is why it is guarded structurally instead of by convention.

use anyhow::Result;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Smallest capacity the cache will run with.
///
/// The LRU policy only bumps `last_used` once the table is at least half full
/// (`max_entries / 2`). Below 16 that window is a couple of rows, so the
/// "half full" trigger would fire on nearly every hit and the tick churn would
/// dominate the cost of a lookup. Clamping the floor keeps the policy
/// meaningful; it is also why an operator asking for a tiny cache still gets a
/// usable one.
pub const MIN_CAPACITY: usize = 16;

/// The capacity a cache actually runs with: the requested value, but never
/// below [`MIN_CAPACITY`]. Exposed so callers and tests can see the real bound
/// instead of re-deriving the clamp.
pub fn effective_capacity(max_entries: usize) -> usize {
    max_entries.max(MIN_CAPACITY)
}

/// Cache key: everything that changes the meaning of a query vector.
///
/// `instruction` is the *effective* query-instruction template (`None` when the
/// feature is off), not merely the rendered text. Two configurations can render
/// the same string — an empty template and a disabled one, or two templates that
/// differ only in whitespace — and a cache keyed on the rendered text alone
/// would then serve a vector produced under a different contract. Hashing the
/// state makes "toggling `query_instruction` cannot hit an old entry" a
/// structural property instead of a coincidence of the template.
///
/// `endpoint` (`base_url + endpoint_path`) is part of the identity too: the same
/// model name served by two servers (a gateway alias, a local quantized build)
/// is not guaranteed to be the same vector space.
pub fn key(
    provider: &str,
    endpoint: &str,
    model: &str,
    dims: usize,
    instruction: Option<&str>,
    effective_query: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(provider.as_bytes());
    h.update(b"\0");
    h.update(endpoint.as_bytes());
    h.update(b"\0");
    h.update(model.as_bytes());
    h.update(b"\0");
    h.update(dims.to_string().as_bytes());
    h.update(b"\0");
    h.update(match instruction {
        Some(t) => t.as_bytes(),
        None => b"<no-instruction>",
    });
    h.update(b"\0");
    h.update(effective_query.as_bytes());
    hex::encode(h.finalize())
}

pub struct QueryCache {
    conn: Connection,
    max_entries: usize,
}

impl QueryCache {
    /// Open (creating if needed) the cache database. Failure is non-fatal: the
    /// caller treats a missing cache as "always miss".
    pub fn open(path: &Path, max_entries: usize) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_millis(500))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version != 1 {
            let already_wal = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .map(|m| m.eq_ignore_ascii_case("wal"))
                .unwrap_or(false);
            if !already_wal {
                conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))?;
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS query_cache (
                     k TEXT PRIMARY KEY,
                     v BLOB NOT NULL,
                     dims INTEGER NOT NULL,
                     hits INTEGER NOT NULL DEFAULT 0,
                     created_at INTEGER NOT NULL,
                     last_used INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_qc_last_used ON query_cache(last_used);
                 PRAGMA user_version = 1;",
            )?;
        }
        Ok(Self { conn, max_entries: effective_capacity(max_entries) })
    }

    /// Whether the cache could be used, without creating or changing anything:
    /// a missing file is fine (it is created on the first search), an existing
    /// file that cannot be opened or is not a cache is not.
    pub fn check(path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.query_row("SELECT COUNT(*) FROM query_cache", [], |r| r.get::<_, i64>(0))?;
        Ok(())
    }

    /// Pruning requires a dedicated cache, not just a usable table in a
    /// database that could also contain unrelated data.
    pub(crate) fn owns_database(conn: &Connection) -> bool {
        conn.prepare(
            "SELECT k, v, dims, hits, created_at, last_used FROM query_cache INDEXED BY idx_qc_last_used",
        ).is_ok() && conn.query_row(
            "SELECT application_id = 0 AND user_version = 1 AND NOT EXISTS (
                 SELECT 1 FROM sqlite_schema WHERE type = 'table'
                   AND name <> 'query_cache' AND name NOT GLOB 'sqlite_*'
             ) FROM pragma_application_id, pragma_user_version",
            [], |r| r.get(0),
        ).unwrap_or(false)
    }

    pub fn get(&self, key: &str, dims: usize) -> Option<Vec<f32>> {
        let row: Option<(Vec<u8>, i64, i64)> = self
            .conn
            .query_row(
                "SELECT v, dims, last_used FROM query_cache WHERE k = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let (blob, stored_dims, last_used) = row?;
        let vector = crate::vector::blob_to_f32(&blob);
        // The cache can contain a malformed reply written by an older keen.
        // Match the blob so this delete can't discard a concurrent repair.
        if stored_dims as usize != dims
            || !blob.len().is_multiple_of(size_of::<f32>())
            || (dims != 0 && vector.len() != dims)
            || !crate::provider::valid_embedding(&vector)
        {
            let _ = self.conn.execute(
                "DELETE FROM query_cache WHERE k = ?1 AND dims = ?2 AND v = ?3",
                params![key, stored_dims, blob],
            );
            return None;
        }
        if let Ok((count, max_tick)) = self.conn.query_row(
            // The count is a scalar subquery so it does not couple the outer
            // aggregate; the outer `MAX(last_used)` is then served by
            // `idx_qc_last_used` as a covering index-max scan (`SEARCH ...
            // USING COVERING INDEX`), never a row-by-row walk. See
            // `max_last_used_uses_the_index` below.
            "SELECT (SELECT COUNT(*) FROM query_cache), COALESCE(MAX(last_used), 0) FROM query_cache",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ) {
            let age = max_tick - last_used;
            let min_age = (self.max_entries / 4).max(1) as i64;
            if count as usize >= self.max_entries / 2 && age >= min_age {
                let _ = self.conn.execute(
                    "UPDATE query_cache SET hits = hits + 1,
                     last_used = (SELECT COALESCE(MAX(last_used), 0) + 1 FROM query_cache) WHERE k = ?1",
                    [key],
                );
            }
        }
        Some(vector)
    }

    pub fn put(&self, key: &str, dims: usize, vector: &[f32]) -> Result<()> {
        // Advance the LRU tick inside the write so concurrent users can't tie.
        self.conn.execute(
            "INSERT INTO query_cache(k, v, dims, hits, created_at, last_used)
             VALUES(?1, ?2, ?3, 0, ?4, (SELECT COALESCE(MAX(last_used), 0) + 1 FROM query_cache))
             ON CONFLICT(k) DO UPDATE SET v = excluded.v, dims = excluded.dims, last_used = excluded.last_used",
            params![key, crate::vector::f32_blob(vector), dims as i64, now_secs()],
        )?;
        self.evict_if_needed()?;
        Ok(())
    }

    /// Drop least-recently-used rows until the table is within budget.
    fn evict_if_needed(&self) -> Result<()> {
        let count: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM query_cache", [], |r| r.get(0))?;
        if count as usize <= self.max_entries {
            return Ok(());
        }
        let excess = count as usize - self.max_entries;
        self.conn.execute(
            "DELETE FROM query_cache WHERE k IN (
                 SELECT k FROM query_cache ORDER BY last_used ASC LIMIT ?1
             )",
            [excess as i64],
        )?;
        Ok(())
    }

    pub fn len(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM query_cache", [], |r| r.get(0))
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM query_cache", [])?;
        Ok(())
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-qc-{}-{}.sqlite", name, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn roundtrip_hit_and_miss() {
        let p = tmp("rt");
        let c = QueryCache::open(&p, 16).unwrap();
        for dims in [0, 3] {
            let k = key("openai-compatible", "http://x/v1/embeddings", "m", dims, None, "现金流");
            assert!(c.get(&k, dims).is_none(), "cold cache must miss");
            c.put(&k, dims, &[0.1, 0.2, 0.3]).unwrap();
            assert_eq!(c.get(&k, dims).unwrap(), vec![0.1f32, 0.2, 0.3]);
        }
        assert_eq!(c.len(), 2);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn provider_numeric_invalidates_malformed_cached_vectors() {
        let p = tmp("malformed");
        let c = QueryCache::open(&p, 16).unwrap();
        for mut blob in [
            crate::vector::f32_blob(&[1.0; 7]),
            crate::vector::f32_blob(&[0.0; 8]),
            crate::vector::f32_blob(&[f32::INFINITY; 8]),
            crate::vector::f32_blob(&[1.0e20; 8]),
        ] {
            c.put("q", 8, &[1.0; 8]).unwrap();
            c.conn.execute("UPDATE query_cache SET v = ?1 WHERE k = 'q'", [&blob]).unwrap();
            assert!(c.get("q", 8).is_none(), "invalid entry was reused");
            assert!(c.is_empty(), "invalid entry was retained");
            blob.push(1);
            c.put("q", 0, &[1.0; 8]).unwrap();
            c.conn.execute("UPDATE query_cache SET v = ?1 WHERE k = 'q'", [&blob]).unwrap();
            assert!(c.get("q", 0).is_none(), "partial float was reused with unknown dimensions");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn key_separates_models_and_dimensions() {
        let a = key("p", "http://x/v1/embeddings", "model-a", 1024, None, "q");
        let b = key("p", "http://x/v1/embeddings", "model-b", 1024, None, "q");
        let c = key("p", "http://x/v1/embeddings", "model-a", 512, None, "q");
        let d = key("p", "http://x/v1/embeddings", "model-a", 1024, None, "q2");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(a, key("p", "http://x/v1/embeddings", "model-a", 1024, None, "q"));
        let e = key("p", "http://y/v1/embeddings", "model-a", 1024, None, "q");
        assert_ne!(a, e, "another server is another cache identity");
    }

    #[test]
    fn instruction_state_is_part_of_the_key() {
        // Same provider/model/dims/query, different instruction contract.
        let off = key("p", "http://x/v1/embeddings", "m", 8, None, "现金流");
        let on = key("p", "http://x/v1/embeddings", "m", 8, Some("Instruct: {q}"), "现金流");
        let other = key("p", "http://x/v1/embeddings", "m", 8, Some("Instruct: find passages\nQuery: {q}"), "现金流");
        assert_ne!(off, on, "toggling query_instruction must miss the cache");
        assert_ne!(on, other, "changing the template must miss the cache");
        assert_eq!(on, key("p", "http://x/v1/embeddings", "m", 8, Some("Instruct: {q}"), "现金流"));
    }

    #[test]
    fn dimension_mismatch_invalidates_the_row() {
        let p = tmp("dims");
        let c = QueryCache::open(&p, 16).unwrap();
        let k = key("p", "http://x/v1/embeddings", "m", 8, None, "q");
        c.put(&k, 8, &[1.0; 8]).unwrap();
        assert!(c.get(&k, 16).is_none(), "must not return a vector of the wrong width");
        assert_eq!(c.len(), 0, "the poisoned row must be removed");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn lru_eviction_keeps_the_budget() {
        let p = tmp("lru");
        let c = QueryCache::open(&p, 16).unwrap();
        for i in 0..40 {
            c.put(&key("p", "http://x/v1/embeddings", "m", 4, None, &format!("q{i}")), 4, &[i as f32; 4]).unwrap();
        }
        assert!(c.len() <= 16, "cache grew to {}", c.len());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn recently_used_entries_survive_eviction() {
        let p = tmp("recent");
        let c = QueryCache::open(&p, 16).unwrap();
        let hot = key("p", "http://x/v1/embeddings", "m", 4, None, "hot");
        let cold = key("p", "http://x/v1/embeddings", "m", 4, None, "cold");
        c.put(&cold, 4, &[1.0; 4]).unwrap();
        c.put(&hot, 4, &[9.0; 4]).unwrap();
        // Fill exactly to the budget: 14 more entries, no eviction yet.
        for i in 0..14 {
            c.put(&key("p", "http://x/v1/embeddings", "m", 4, None, &format!("c{i}")), 4, &[i as f32; 4]).unwrap();
        }
        assert_eq!(c.len(), 16, "at budget");
        // Touch `hot`, making it the most recent.
        assert!(c.get(&hot, 4).is_some());
        // Now overflow by 5. The 5 least-recently-used entries must go; `cold`
        // (never touched) is among them, `hot` is not.
        for i in 14..19 {
            c.put(&key("p", "http://x/v1/embeddings", "m", 4, None, &format!("c{i}")), 4, &[i as f32; 4]).unwrap();
        }
        assert!(c.get(&hot, 4).is_some(), "the touched entry must survive");
        assert!(c.get(&cold, 4).is_none(), "the never-touched entry must be evicted");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn open_sets_user_version_and_throttles_hits_below_half_capacity() {
        let p = tmp("throttle");
        let c = QueryCache::open(&p, 16).unwrap();
        let uv: i64 = c.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(uv, 1, "QueryCache::open must set user_version = 1");

        let k = key("p", "http://x/v1/embeddings", "m", 4, None, "q0");
        c.put(&k, 4, &[1.0; 4]).unwrap();
        let (hits_before, last_before): (i64, i64) = c
            .conn
            .query_row("SELECT hits, last_used FROM query_cache WHERE k = ?1", [&k], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(c.get(&k, 4).is_some());
        let (hits_after, last_after): (i64, i64) = c
            .conn
            .query_row("SELECT hits, last_used FROM query_cache WHERE k = ?1", [&k], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(hits_after, hits_before, "below half capacity must not bump hits");
        assert_eq!(last_after, last_before, "below half capacity must not bump last_used");
        let _ = std::fs::remove_file(&p);
    }

    fn row_stats(c: &QueryCache, k: &str) -> (i64, i64) {
        c.conn
            .query_row("SELECT hits, last_used FROM query_cache WHERE k = ?1", [k], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
    }

    #[test]
    fn effective_capacity_has_a_sixteen_floor() {
        for requested in [0usize, 1, 15] {
            assert_eq!(effective_capacity(requested), MIN_CAPACITY);
        }
        assert_eq!(MIN_CAPACITY, 16);
        for requested in [16usize, 64, 1024] {
            assert_eq!(effective_capacity(requested), requested);
        }
        // `open` must store the effective value, not the requested one.
        let p = tmp("effcap-low");
        let low = QueryCache::open(&p, 1).unwrap();
        assert_eq!(low.max_entries, MIN_CAPACITY, "open must clamp a tiny budget up to the floor");
        let _ = std::fs::remove_file(&p);
        let p = tmp("effcap-high");
        let high = QueryCache::open(&p, 64).unwrap();
        assert_eq!(high.max_entries, 64, "open must honour a budget above the floor");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn empty_cache_misses_without_writing_anything() {
        let p = tmp("empty");
        let c = QueryCache::open(&p, 16).unwrap();
        assert!(c.is_empty());
        assert!(c.get("absent", 0).is_none(), "empty cache must miss");
        assert!(c.is_empty(), "a miss must not write a row");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn hit_tracking_needs_both_half_full_and_age() {
        let p = tmp("aged");
        let c = QueryCache::open(&p, 16).unwrap();
        // Half-full threshold for capacity 16 is 8 rows.
        let k = key("p", "http://x/v1/embeddings", "m", 4, None, "q0");
        c.put(&k, 4, &[1.0; 4]).unwrap();
        let (h0, l0) = row_stats(&c, &k);
        assert!(c.get(&k, 4).is_some());
        assert_eq!(row_stats(&c, &k), (h0, l0), "below half capacity: no hit/age bump");

        // Fill up to the half-full threshold. `q0` was written first, so its
        // last_used sits far enough behind the max for the age gate to open.
        for i in 1..8 {
            c.put(&key("p", "http://x/v1/embeddings", "m", 4, None, &format!("q{i}")), 4, &[i as f32; 4]).unwrap();
        }
        assert_eq!(c.len(), 8, "at half capacity");
        let (h0, l0) = row_stats(&c, &k);
        assert!(c.get(&k, 4).is_some());
        let (h1, l1) = row_stats(&c, &k);
        assert_eq!(h1, h0 + 1, "half full + aged: hits must advance");
        assert!(l1 > l0, "half full + aged: last_used must advance");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn max_last_used_uses_the_index() {
        let p = tmp("plan");
        let c = QueryCache::open(&p, 16).unwrap();
        // Populate so the planner reasons about a non-trivial table.
        for i in 0..32 {
            c.put(&key("p", "http://x/v1/embeddings", "m", 4, None, &format!("q{i}")), 4, &[i as f32; 4]).unwrap();
        }
        let mut stmt = c
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT (SELECT COUNT(*) FROM query_cache), COALESCE(MAX(last_used), 0) FROM query_cache",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan.iter().any(|d| d.contains("idx_qc_last_used")),
            "the scalar-subquery form must let SQLite serve MAX(last_used) from the index; plan = {plan:?}"
        );
        let _ = std::fs::remove_file(&p);
    }
}
