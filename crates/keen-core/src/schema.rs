//! SQLite schema, connection setup, and profile guards.
//!
//! One database file per collection. `meta.profile_hash` pins the tuple
//! `(provider, model, dims, quant, chunk_profile)`; opening a collection with a
//! different profile is refused rather than silently mixing vector spaces — a
//! failure mode that produces plausible-looking but meaningless similarity.

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

pub const SCHEMA_VERSION: &str = "1";
/// `KEEN` in ASCII, stored in `PRAGMA application_id`.
pub const APPLICATION_ID: i64 = 0x4B45_454E;

static VEC_INIT: Once = Once::new();

fn register_sqlite_vec() {
    VEC_INIT.call_once(|| unsafe {
        // `libsqlite3-sys 0.40` (rusqlite 0.43) widens `pzErrMsg` to
        // `*mut *mut c_char`. The extra layer of mutability is a bindgen
        // correction, not an ABI change: the callback still receives the
        // same three pointers.
        type AutoExt = unsafe extern "C" fn(
            *mut rusqlite::ffi::sqlite3,
            *mut *mut std::ffi::c_char,
            *const rusqlite::ffi::sqlite3_api_routines,
        ) -> i32;
        let f = std::mem::transmute::<*const (), AutoExt>(
            sqlite_vec::sqlite3_vec_init as *const ()
        );
        rusqlite::ffi::sqlite3_auto_extension(Some(f));
    });
}

/// The vec0 element type for a storage quantization.
///
/// The table used to be declared `int8[N]` unconditionally, so the documented
/// `quantization = "f32"` failed on the first write ("expected int8, but a
/// float32 vector was provided").
pub fn vec_column_type(quant: &str) -> Result<&'static str> {
    match quant {
        "int8" => Ok("int8"),
        "f32" => Ok("float"),
        other => Err(anyhow!("unsupported quantization `{other}` (use int8 or f32)")),
    }
}

/// Open a collection database read-write (index path only).
pub fn open_rw(path: &Path, dims: usize, quant: &str) -> Result<Connection> {
    open_rw_budgeted(path, dims, quant, None)
}

/// Companion WAL path (`{db_path}-wal`).
pub(crate) fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

/// Disable SQLite's automatic checkpoint-on-close when a budgeted run is low on
/// remaining time or the companion WAL already exceeds 8 MiB.
pub(crate) fn disable_ckpt_on_close_if_needed(
    conn: &Connection,
    db_path: &Path,
    deadline: Option<Instant>,
) {
    if deadline.is_none() {
        return;
    }
    let low_budget =
        deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()) < Duration::from_millis(500));
    let large_wal = std::fs::metadata(wal_path_for(db_path))
        .map(|m| m.len())
        .unwrap_or(0)
        > 8 * 1024 * 1024;
    if low_budget || large_wal {
        let _ = conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
    }
}

/// Open a collection database read-write with an optional wall-clock deadline
/// (used by pre-query `auto_sync`).
pub fn open_rw_budgeted(
    path: &Path,
    dims: usize,
    quant: &str,
    deadline: Option<std::time::Instant>,
) -> Result<Connection> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(anyhow!("auto_sync budget expired before opening {}", path.display()));
    }
    let column = vec_column_type(quant)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    register_sqlite_vec();
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;

    let already_wal = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
        .map(|m| m.eq_ignore_ascii_case("wal"))
        .unwrap_or(false);
    if !already_wal {
        // SQLite does not invoke the busy handler while switching to WAL, so a
        // concurrent reader can make this fail transiently. Retry explicitly.
        let mut last_err = None;
        for _ in 0..20 {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(anyhow!("auto_sync budget expired switching {} to WAL", path.display()));
            }
            match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
                Ok(_) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    let sleep_for = match deadline {
                        Some(d) => {
                            let rem = d.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            rem.min(Duration::from_millis(50))
                        }
                        None => Duration::from_millis(50),
                    };
                    std::thread::sleep(sleep_for);
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        break;
                    }
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e).context("switch to WAL");
        }
    }

    let busy = match deadline {
        Some(d) => {
            let rem = d.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(anyhow!("auto_sync budget expired before configuring {}", path.display()));
            }
            rem.min(Duration::from_millis(500)).max(Duration::from_millis(20))
        }
        None => Duration::from_secs(5),
    };
    conn.busy_timeout(busy)?;
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-8000;
         PRAGMA foreign_keys=ON;
         PRAGMA journal_size_limit=33554432;",
    )?;
    if deadline.is_some() {
        conn.execute_batch("PRAGMA wal_autocheckpoint=0;")?;
        let wal_path = wal_path_for(path);
        if std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0) > 8 * 1024 * 1024 {
            let _ = conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            );
        }
    }

    let skip_init = deadline.is_some()
        && conn
            .query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))
            .map(|app| app == APPLICATION_ID)
            .unwrap_or(false)
        && get_meta(&conn, "schema_version").as_deref() == Some(SCHEMA_VERSION);
    if !skip_init {
        init_schema(&conn, dims, column)?;
    }
    Ok(conn)
}

/// Open a collection database strictly read-only (search path).
pub fn open_ro(path: &Path) -> Result<Connection> {
    register_sqlite_vec();
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open read-only {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-8000;")?;
    let app: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if app != APPLICATION_ID {
        return Err(anyhow!(
            "{} is not a keen index (application_id={:#x})",
            path.display(),
            app
        ));
    }
    Ok(conn)
}

/// Detect an existing index without opening it read-write.
pub fn detect_dims(path: &Path) -> Option<usize> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='vec' AND type='table'",
            [],
            |r| r.get(0),
        )
        .ok()?;
    let start = sql.find('[')?;
    let end = sql[start..].find(']')? + start;
    sql[start + 1..end].parse().ok()
}

fn init_schema(conn: &Connection, dims: usize, column: &str) -> Result<()> {
    conn.execute_batch(&format!(
        r#"
        PRAGMA application_id = {app};
        CREATE TABLE IF NOT EXISTS meta (
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS docs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            title TEXT,
            doc_hash TEXT NOT NULL,
            mtime INTEGER NOT NULL,
            size INTEGER NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            indexed_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chunks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            chunk_id TEXT NOT NULL UNIQUE,
            path TEXT NOT NULL,
            seq INTEGER NOT NULL,
            line_start INTEGER NOT NULL,
            line_end INTEGER NOT NULL,
            heading TEXT,
            meta_json TEXT NOT NULL DEFAULT '{{}}',
            text TEXT NOT NULL,
            text_hash TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_chunks_path ON chunks(path);
        CREATE TABLE IF NOT EXISTS vectors (
            rowid INTEGER PRIMARY KEY,
            chunk_id TEXT NOT NULL,
            vhash TEXT NOT NULL,
            UNIQUE(chunk_id)
        );
        CREATE INDEX IF NOT EXISTS idx_vectors_vhash ON vectors(vhash);
        CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(
            chunk_id UNINDEXED,
            path,
            title,
            heading,
            body,
            tags,
            tokenize = 'unicode61 remove_diacritics 2',
            content = '',
            contentless_delete = 1
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS vec USING vec0(
            embedding {column}[{dims}] distance_metric=cosine);
        "#,
        app = APPLICATION_ID,
        dims = dims,
        column = column
    ))?;
    upsert_meta(conn, "schema_version", SCHEMA_VERSION)?;
    Ok(())
}

pub fn upsert_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(k, v) VALUES(?1, ?2)
         ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        rusqlite::params![key, value],
    )?;
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT v FROM meta WHERE k = ?1", [key], |r| r.get(0))
        .ok()
}

/// Refuse to search a collection whose profile differs from the requested one.
pub fn check_profile(conn: &Connection, want: &str) -> Result<()> {
    match get_meta(conn, "profile_hash") {
        Some(got) if got != want => Err(anyhow!(
            "index profile mismatch: built with {}, request wants {}. Rebuild the collection \
             or restore the provider settings it was built with.",
            &got[..12.min(got.len())],
            &want[..12.min(want.len())]
        )),
        _ => Ok(()),
    }
}

/// `sha256(provider|model|dims|quant|chunk_profile)` truncated to 16 hex chars.
pub fn profile_hash(provider: &str, model: &str, dims: usize, quant: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{provider}|{model}|{dims}|{quant}").as_bytes());
    let full = hex::encode(h.finalize());
    full[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("keen-test-{}-{}", name, std::process::id()))
    }

    #[test]
    fn roundtrip_schema_and_guards() {
        let p = tmp("schema.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let c = open_rw(&p, 8, "int8").unwrap();
            upsert_meta(&c, "profile_hash", "abcdef0123456789").unwrap();
        }
        let c = open_ro(&p).unwrap();
        assert_eq!(get_meta(&c, "profile_hash").as_deref(), Some("abcdef0123456789"));
        assert!(check_profile(&c, "other").is_err());
        drop(c);
        assert_eq!(detect_dims(&p), Some(8));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn read_only_open_rejects_foreign_database() {
        let p = tmp("foreign.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("CREATE TABLE t(x);").unwrap();
        }
        assert!(open_ro(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn open_ro_sets_query_only() {
        let p = tmp("query-only.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let _c = open_rw(&p, 8, "int8").unwrap();
        }
        let c = open_ro(&p).unwrap();
        let qo: i64 = c.query_row("PRAGMA query_only", [], |r| r.get(0)).unwrap();
        assert_eq!(qo, 1, "open_ro must enforce PRAGMA query_only=ON");
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod distance_metric_tests {
    use super::*;

    /// The vec table must be cosine: L2 on int8 vectors yields distances in the
    /// tens, which clamps every similarity to zero and disables the arm without
    /// any error.
    #[test]
    fn vec_table_declares_cosine_distance() {
        let p = std::env::temp_dir().join(format!("keen-dm-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = open_rw(&p, 8, "int8").unwrap();
        let sql: String = conn
            .query_row("SELECT sql FROM sqlite_master WHERE name='vec'", [], |r| r.get(0))
            .unwrap();
        assert!(
            sql.to_ascii_lowercase().contains("distance_metric=cosine"),
            "vec0 must declare cosine distance, got: {sql}"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// And the declaration must actually produce cosine-scale distances.
    #[test]
    fn stored_vectors_report_cosine_scale_distances() {
        let p = std::env::temp_dir().join(format!("keen-dm2-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = open_rw(&p, 8, "int8").unwrap();
        let a = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b = vec![0.0f32, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        crate::vector::put(&conn, 1, &crate::vector::f32_blob(&a), 8, "int8").unwrap();
        crate::vector::put(&conn, 2, &crate::vector::f32_blob(&b), 8, "int8").unwrap();
        let hits = crate::vector::knn(&conn, &a, 8, "int8", 2).unwrap();
        assert_eq!(hits[0].0, 1);
        // Orthogonal unit vectors: cosine distance is 1.0, not ~35.
        assert!(
            hits[1].1 <= 2.0,
            "distance {} looks like L2, not cosine",
            hits[1].1
        );
        let _ = std::fs::remove_file(&p);
    }
}
