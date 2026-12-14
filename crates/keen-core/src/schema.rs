//! SQLite schema, connection setup, and profile guards.
//!
//! One database file per collection. `meta.profile_hash` pins the tuple
//! `(provider, model, dims, quant)`; opening a collection with a
//! different profile is refused rather than silently mixing vector spaces — a
//! failure mode that produces plausible-looking but meaningless similarity.

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::Once;
use std::time::Duration;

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
    let column = vec_column_type(quant)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    register_sqlite_vec();
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    // Fix an explicit 5 s busy timeout before the first probe. It does not rely
    // on any rusqlite default: a concurrent writer can hold the file at
    // `Connection::open` time, and the `page_count` and `application_id` probes
    // below should wait the other handle out rather than fail immediately with
    // `SQLITE_BUSY`. A busy timeout is a pure in-memory connection setting: it
    // writes nothing to the database.
    conn.busy_timeout(Duration::from_secs(5))?;

    // Guard against opening a foreign SQLite file read-write. This must happen
    // before any `PRAGMA journal_mode=WAL` or `init_schema`: switching the
    // journal mode rewrites the file header and creating tables would mutate a
    // database that is not ours. A 0-byte or brand-new file reports
    // `page_count = 0` and is ours to initialise; anything else must already
    // carry our `APPLICATION_ID`.
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .with_context(|| format!("inspect {}", path.display()))?;
    if page_count > 0 {
        let app: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
        if app != APPLICATION_ID {
            return Err(anyhow!(
                "{} is not a keen index (application_id={:#x})",
                path.display(),
                app
            ));
        }
    }

    let already_wal = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
        .map(|m| m.eq_ignore_ascii_case("wal"))
        .unwrap_or(false);
    if !already_wal {
        // SQLite does not invoke the busy handler while switching to WAL, so a
        // concurrent reader can make this fail transiently. Retry explicitly,
        // and insist on the requested mode: a read-only or contended handle can
        // return `Ok("delete")` without error, which the old `Ok(_)` treated as
        // success and then wrote to a non-WAL file.
        let mut last_err: Option<anyhow::Error> = None;
        for _ in 0..20 {
            match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
                Ok(m) if m.eq_ignore_ascii_case("wal") => {
                    last_err = None;
                    break;
                }
                Ok(m) => {
                    last_err = Some(anyhow!(
                        "journal_mode=WAL returned `{m}`, expected `wal`"
                    ));
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    last_err = Some(e.into());
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e).context("switch to WAL");
        }
    }

    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-8000;
         PRAGMA foreign_keys=ON;
         PRAGMA journal_size_limit=33554432;",
    )?;
    init_schema(&conn, dims, column)?;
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
    // `mmap_size` lets the read-only side read pages through the page cache
    // instead of one `pread()` per page, which is what a `sqlite-vec` scan over
    // a 600 MB+ collection spends its time on.
    conn.execute_batch(
        "PRAGMA query_only=ON; PRAGMA cache_size=-8000; PRAGMA mmap_size=268435456;",
    )?;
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
    // The link tables are part of the schema, created here and only here. The
    // read-only `open_ro` path never runs DDL, so an index that predates the
    // link tables is simply read without them (see `backlink::indegrees`).
    conn.execute_batch(crate::backlink::LINKS_SCHEMA)?;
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

/// `sha256(provider|model|dims|quant)` truncated to 16 hex chars.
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

    #[test]
    fn open_ro_requests_the_read_only_mmap() {
        let p = tmp("mmap.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let _c = open_rw(&p, 8, "int8").unwrap();
        }
        let c = open_ro(&p).unwrap();
        let m: i64 = c.query_row("PRAGMA mmap_size", [], |r| r.get(0)).unwrap();
        assert!(
            m == 268_435_456 || m == 0,
            "open_ro must request the 256 MiB read-only mmap (0 means this SQLite build compiled mmap out): {m}"
        );
        let _ = std::fs::remove_file(&p);
    }

    fn table_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','index','view') AND name = ?1",
            [name],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    }

    fn wal_path(p: &std::path::Path) -> std::path::PathBuf {
        let mut s = p.as_os_str().to_os_string();
        s.push("-wal");
        std::path::PathBuf::from(s)
    }

    #[test]
    fn open_rw_creates_a_fresh_database() {
        let p = tmp("fresh.sqlite");
        let _ = std::fs::remove_file(&p);
        let c = open_rw(&p, 8, "int8").unwrap();
        let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0)).unwrap();
        assert_eq!(app, APPLICATION_ID);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal", "a fresh index is WAL");
        assert_eq!(get_meta(&c, "schema_version").as_deref(), Some(SCHEMA_VERSION));
        for t in ["docs", "chunks", "meta", "links", "link_targets"] {
            assert!(table_exists(&c, t), "fresh index must contain `{t}`");
        }
        drop(c);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn open_rw_accepts_a_zero_byte_file() {
        let p = tmp("zero-byte.sqlite");
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, b"").unwrap();
        let c = open_rw(&p, 8, "int8").unwrap();
        let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0)).unwrap();
        assert_eq!(app, APPLICATION_ID);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        for t in ["docs", "chunks", "meta", "links"] {
            assert!(table_exists(&c, t), "initialised zero-byte file must contain `{t}`");
        }
        drop(c);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn open_rw_reopens_an_existing_keen_index() {
        let p = tmp("reopen.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let c = open_rw(&p, 8, "int8").unwrap();
            upsert_meta(&c, "profile_hash", "deadbeefdeadbeef").unwrap();
        }
        // Re-opening a real Keen index must pass the guard and keep its data.
        let c = open_rw(&p, 8, "int8").unwrap();
        assert_eq!(get_meta(&c, "profile_hash").as_deref(), Some("deadbeefdeadbeef"));
        let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0)).unwrap();
        assert_eq!(app, APPLICATION_ID);
        drop(c);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn open_rw_refuses_a_foreign_database_without_touching_it() {
        let p = tmp("foreign-rw.sqlite");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(wal_path(&p));
        // A plausible unrelated SQLite database: its own application_id, a
        // table with data, and the default `DELETE` journal mode.
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(
                "PRAGMA application_id = 99887;
                 PRAGMA journal_mode = DELETE;
                 CREATE TABLE unrelated(thing TEXT);
                 INSERT INTO unrelated(thing) VALUES('keep me');",
            )
            .unwrap();
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "delete");
        }

        // The write-path open must fail loudly ...
        let err = open_rw(&p, 8, "int8").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("is not a keen index") && msg.contains("application_id=0x1862f"),
            "unexpected error: {msg}"
        );

        // ... and leave the file byte-for-byte a foreign database: same id,
        // same journal mode, no WAL sidecar, table intact, no Keen tables.
        let c = Connection::open(&p).unwrap();
        let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0)).unwrap();
        assert_eq!(app, 99887, "application_id must not be rewritten");
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "delete", "journal_mode must stay DELETE");
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM unrelated", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the unrelated table and its row must survive");
        for t in ["docs", "chunks", "meta", "links", "link_targets", "vec", "fts", "vectors"] {
            assert!(!table_exists(&c, t), "refused open must not create `{t}`");
        }
        drop(c);
        assert!(
            !wal_path(&p).exists(),
            "a refused open must not leave a -wal sidecar behind"
        );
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
