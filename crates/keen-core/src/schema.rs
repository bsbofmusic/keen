//! SQLite schema, connection setup, and profile guards.
//!
//! One database file per collection. `meta.profile_hash` pins the tuple
//! `(provider, model, dims, quant)` so different vector spaces cannot be mixed.

use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::time::Duration;

pub const SCHEMA_VERSION: &str = "2";
/// `KEE2` identifies collections with embedded Turso pages.
pub const APPLICATION_ID: i64 = 0x4B45_4532;
/// Even a JSON array of single digits needs two bytes per coordinate.
pub const MAX_STORAGE_DIMS: usize = crate::provider::MAX_EMBED_BODY as usize / 2;
pub(crate) const FTS_REV: &str = "2";

const REBUILD: &str = "Rebuild in a fresh index directory.";

pub(crate) fn check_owner(conn: &Connection) -> Result<()> {
    let path = conn.path().unwrap_or("database");
    let app: i64 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .map_err(|err| match err.sqlite_error_code() {
            Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
                anyhow!(err).context(format!("{path} is not a keen index. {REBUILD}"))
            }
            _ => err.into(),
        })?;
    ensure!(
        app == APPLICATION_ID,
        "{path} is not a keen index (application_id={app:#x}). {REBUILD}"
    );
    let current = conn
        .prepare_cached(
            "SELECT count(*) = 3 FROM meta WHERE (k='schema_version' AND v=?1)
            OR (k='fts_rev' AND v=?2) OR (k='links_rev' AND v IN (?3,?4))",
        )
        .and_then(|mut stmt| {
            stmt.query_row(
                [
                    SCHEMA_VERSION,
                    FTS_REV,
                    crate::backlink::LINKS_REV,
                    crate::backlink::LINKS_DIRTY,
                ],
                |r| r.get::<_, bool>(0),
            )
        })
        .with_context(|| format!("{path} has invalid index metadata. {REBUILD}"))?;
    ensure!(
        current,
        "{path} has a missing or unsupported index revision (expected schema {SCHEMA_VERSION}). {REBUILD}"
    );
    Ok(())
}

/// Check the whole collection once per open, outside per-vector savepoints.
pub(crate) fn check_version(conn: &Connection) -> Result<()> {
    check_owner(conn)?;
    let path = conn.path().unwrap_or("database");
    // Step the cached statement so SQLite revalidates it after a schema change.
    // LIMIT 0 checks the columns without reading a single vector page.
    conn.prepare_cached(
        "SELECT docs.id, docs.path, docs.title, docs.doc_hash, docs.mtime, docs.size, docs.active,
                docs.indexed_at, docs.mtime_subsec_ns, chunks.id, chunks.chunk_id, chunks.path,
                chunks.seq, chunks.line_start, chunks.line_end, chunks.heading, chunks.meta_json,
                chunks.text, chunks.text_hash, vectors.rowid, vectors.chunk_id, vectors.vhash,
                vec.rowid, turso_pages.pos, turso_pages.data, links.src_path, links.dst_path,
                link_targets.src_path, link_targets.target, fts.rowid, fts.chunk_id,
                fts.path, fts.title, fts.heading, fts.body, fts.tags
         FROM docs, chunks, vectors, vec, turso_pages, links, link_targets, fts LIMIT 0",
    )
    .and_then(|mut statement| statement.exists([]))
    .with_context(|| format!("{path} has an incomplete keen index. {REBUILD}"))?;
    if conn.prepare("SELECT 1 FROM vec LIMIT 1")?.exists([])? {
        require_profile(conn)?;
        ensure!(
            conn.prepare(
                "SELECT 1 FROM turso_pages WHERE pos=0 AND typeof(data)='blob' AND length(data)>=512"
            )?
            .exists([])?,
            "{path} is missing its Turso pages. {REBUILD}"
        );
    }
    Ok(())
}

pub(crate) fn require_profile(conn: &Connection) -> Result<()> {
    let valid = conn
        .prepare_cached(
            "SELECT 1 FROM meta WHERE k='profile_hash' AND length(v)=16 AND v NOT GLOB '*[^0-9a-f]*'",
        )?
        .exists([])?;
    ensure!(valid, "missing or invalid vector profile. {REBUILD}");
    Ok(())
}

/// Probe only the checkpointed main file, without creating WAL or SHM files.
/// Never use this connection to serve a live collection.
pub(crate) fn open_immutable(path: &Path) -> Result<Connection> {
    let raw = path.to_str().context("index path is not UTF-8")?;
    // Escape URI delimiters, including a possible leading // authority.
    let uri = raw
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23")
        .replace("//", "%2F%2F");
    Connection::open_with_flags(
        format!("file:{uri}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("inspect {}", path.display()))
}

fn wal_path(path: &Path) -> std::path::PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    wal.into()
}

/// Open a collection database read-write (index path only).
pub fn open_rw(path: &Path, dims: usize, quant: &str) -> Result<Connection> {
    ensure!(
        matches!(quant, "int8" | "f32"),
        "unsupported quantization `{quant}` (use int8 or f32)"
    );
    ensure!(
        (1..=MAX_STORAGE_DIMS).contains(&dims),
        "unsupported vector width {dims}"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    // Closing the last writable handle can checkpoint even a rejected file's WAL.
    // Probe existing files read-only first. A live WAL may hold the schema itself.
    if path.metadata().is_ok_and(|m| m.len() != 0) {
        let probe = if path.to_str().is_none() || wal_path(path).metadata().is_ok_and(|m| m.len() != 0) {
            open_ro(path)?
        } else {
            let db = open_immutable(path)?;
            check_version(&db)?;
            db
        };
        crate::turso_store::check_pages(&probe)
            .with_context(|| format!("{} has an incomplete vector store. {REBUILD}", path.display()))?;
    }
    let mut conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;

    // Recheck the actual handle before changing the journal mode. Only a new
    // or zero-byte file can be initialized without an existing schema.
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .with_context(|| format!("inspect {}", path.display()))?;
    if page_count > 0 {
        check_version(&conn)?;
    }

    let already_wal = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
        .map(|m| m.eq_ignore_ascii_case("wal"))
        .unwrap_or(false);
    if !already_wal {
        // SQLite does not invoke the busy handler while switching to WAL, so a
        // concurrent reader can make this fail transiently. A contended handle
        // can also return `Ok("delete")` without error. Verify the actual mode.
        let mut last_err: Option<anyhow::Error> = None;
        for _ in 0..20 {
            match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
                Ok(m) if m.eq_ignore_ascii_case("wal") => {
                    last_err = None;
                    break;
                }
                Ok(m) => {
                    last_err = Some(anyhow!("journal_mode=WAL returned `{m}`, expected `wal`"));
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
    if page_count == 0 {
        let tx = conn.transaction()?;
        init_schema(&tx, dims, quant)?;
        tx.commit()?;
    }
    Ok(conn)
}

/// Open a collection database strictly read-only (search path).
pub fn open_ro(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open read-only {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let tx = conn.unchecked_transaction()?;
    check_version(&tx)?;
    tx.commit()?;
    // Use the OS page cache for large FTS and vector scans.
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-8000; PRAGMA mmap_size=268435456;")?;
    Ok(conn)
}

/// Detect an existing index without opening it read-write.
pub fn detect_dims(path: &Path) -> Option<usize> {
    let conn = open_ro(path).ok()?;
    get_meta(&conn, "dims")?.parse().ok()
}

fn init_schema(conn: &Connection, dims: usize, quant: &str) -> Result<()> {
    conn.execute_batch(&format!(
        r#"
        PRAGMA application_id = {APPLICATION_ID};
        CREATE TABLE meta (
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL
        );
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            title TEXT,
            doc_hash TEXT NOT NULL,
            mtime INTEGER NOT NULL,
            size INTEGER NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            indexed_at TEXT NOT NULL,
            mtime_subsec_ns INTEGER
        );
        CREATE TABLE chunks (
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
        CREATE INDEX idx_chunks_path ON chunks(path);
        CREATE TABLE vectors (
            rowid INTEGER PRIMARY KEY,
            chunk_id TEXT NOT NULL,
            vhash TEXT NOT NULL,
            UNIQUE(chunk_id)
        );
        CREATE INDEX idx_vectors_vhash ON vectors(vhash);
        CREATE VIRTUAL TABLE fts USING fts5(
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
        CREATE TABLE vec(rowid INTEGER PRIMARY KEY);
        CREATE TABLE turso_pages(pos INTEGER PRIMARY KEY, data BLOB NOT NULL);
        "#,
    ))?;
    conn.execute_batch(crate::backlink::LINKS_SCHEMA)?;
    upsert_meta(conn, "dims", &dims.to_string())?;
    upsert_meta(conn, "quant", quant)?;
    upsert_meta(conn, "schema_version", SCHEMA_VERSION)?;
    upsert_meta(conn, "fts_rev", FTS_REV)?;
    upsert_meta(conn, crate::backlink::LINKS_META, crate::backlink::LINKS_REV)?;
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

/// A failed read must never be mistaken for an unbound collection.
pub(crate) fn stored_profile(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT v FROM meta WHERE k='profile_hash'", [], |r| r.get(0))
        .optional()?)
}

/// Refuse to search a collection whose profile differs from the requested one.
pub fn check_profile(conn: &Connection, want: &str) -> Result<()> {
    match stored_profile(conn)? {
        Some(got) if got != want => Err(anyhow!(
            "index profile mismatch: built with {}, request wants {}. Rebuild the collection \
             or restore the provider settings it was built with.",
            got.get(..12).unwrap_or(&got),
            want.get(..12).unwrap_or(want)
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
pub(crate) fn test_vector_db(path: &Path, dims: usize, quant: &str) -> Result<Connection> {
    let db = open_rw(path, dims, quant)?;
    upsert_meta(&db, "profile_hash", &profile_hash("test", "fixture", dims, quant))?;
    Ok(db)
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
    fn unsupported_files_are_rejected_without_changes_on_both_paths() -> Result<()> {
        for (name, sql) in [
            ("other", "PRAGMA application_id=99887; CREATE TABLE unrelated(x); INSERT INTO unrelated VALUES('keep me')"),
            ("v1", "PRAGMA application_id=0x4B45454E; UPDATE meta SET v='1' WHERE k='schema_version'"),
            ("wrong-id", "PRAGMA application_id=0x4B45454E"),
            ("unknown", "UPDATE meta SET v='99' WHERE k='schema_version'"),
            ("missing", "DELETE FROM meta WHERE k='schema_version'"),
            ("partial", "DROP TABLE turso_pages"),
            ("no-timestamp", "ALTER TABLE docs DROP COLUMN mtime_subsec_ns"),
            ("no-links", "DROP TABLE links"),
            ("no-targets", "DROP TABLE link_targets"),
            ("no-fts", "DROP TABLE fts"),
            ("no-text", "ALTER TABLE chunks DROP COLUMN text"),
            ("tokenizer", "INSERT OR REPLACE INTO meta VALUES('fts_rev','1')"),
            ("link-format", "INSERT OR REPLACE INTO meta VALUES('links_rev','1')"),
            ("missing-links-rev", "DELETE FROM meta WHERE k='links_rev'"),
            ("plain", ""),
        ] {
            let p = tmp(&format!("refuse-{name}#%20")).with_extension("sqlite");
            let _ = std::fs::remove_file(&p);
            match name {
                "plain" => std::fs::write(&p, b"not a database")?,
                "other" => Connection::open(&p)?.execute_batch(sql)?,
                _ => open_rw(&p, 8, "int8")?.execute_batch(sql)?,
            }
            let before = std::fs::read(&p)?;
            let err = open_rw(&p, 8, "int8").expect_err(name);
            assert!(err.to_string().contains("fresh index directory"), "{name}: {err:#}");
            if name == "other" {
                assert!(err.to_string().contains("application_id=0x1862f"));
            }
            assert_eq!(std::fs::read(&p)?, before, "{name}: write open changed database");
            assert!(!wal_path(&p).exists(), "{name}: write open created WAL");
            assert!(!p.with_extension("sqlite-shm").exists(), "{name}: write open created SHM");

            let err = open_ro(&p).expect_err(name);
            assert!(err.to_string().contains("fresh index directory"), "{name}: {err:#}");
            assert_eq!(detect_dims(&p), None);
            assert_eq!(std::fs::read(&p)?, before, "{name}: read open changed database");
            // A read-only SQLite connection can create zero-length WAL and shared memory.
            let _ = std::fs::remove_file(wal_path(&p));
            let _ = std::fs::remove_file(p.with_extension("sqlite-shm"));
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    #[test]
    fn vectors_require_a_profile_and_durable_pages() -> Result<()> {
        for field in ["profile_hash", "pages"] {
            let path = tmp(field).with_extension("sqlite");
            let db = open_rw(&path, 2, "int8")?;
            upsert_meta(&db, "profile_hash", &profile_hash("test", "model", 2, "int8"))?;
            crate::vector::write_embeddings(&db, 2, "int8", &[(1, vec![1., 0.])])?;
            check_version(&db)?;
            db.execute(
                if field == "pages" {
                    "DELETE FROM turso_pages"
                } else {
                    "DELETE FROM meta WHERE k='profile_hash'"
                },
                [],
            )?;
            drop(db);
            let before = std::fs::read(&path)?;
            assert!(open_ro(&path).is_err());
            assert!(open_rw(&path, 2, "int8").is_err());
            assert_eq!(std::fs::read(&path)?, before);
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn opens_a_new_index_while_its_schema_is_still_in_the_wal() -> Result<()> {
        let p = tmp("live#%20.sqlite");
        let _ = std::fs::remove_file(&p);
        let writer = open_rw(&p, 8, "f32")?;
        assert_eq!(detect_dims(&p), Some(8));
        assert_eq!(get_meta(&open_rw(&p, 8, "f32")?, "quant").as_deref(), Some("f32"));
        drop(writer);
        assert_eq!(get_meta(&open_rw(&p, 8, "f32")?, "dims").as_deref(), Some("8"));
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn refused_open_does_not_checkpoint_an_unowned_wal() -> Result<()> {
        let p = tmp("unowned-wal").with_extension("sqlite");
        let _ = std::fs::remove_file(&p);
        let writer = open_rw(&p, 8, "int8")?;
        writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA application_id=99887;")?;
        // Reproduce the durable files left after an unclean exit. The main file
        // alone still has the supported marker, but the last commit changed it.
        let main = std::fs::read(&p)?;
        let wal = std::fs::read(wal_path(&p))?;
        drop(writer);
        std::fs::write(&p, &main)?;
        std::fs::write(wal_path(&p), &wal)?;
        assert!(open_rw(&p, 8, "int8").is_err());
        assert!(open_ro(&p).is_err());
        assert_eq!(std::fs::read(&p)?, main);
        assert_eq!(std::fs::read(wal_path(&p))?, wal);
        let _ = std::fs::remove_file(p.with_extension("sqlite-shm"));
        std::fs::remove_file(wal_path(&p))?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn invalid_storage_options_never_create_an_index() {
        let p = tmp("bad-options.sqlite");
        let _ = std::fs::remove_file(&p);
        for (dims, quant) in [(0, "f32"), (MAX_STORAGE_DIMS + 1, "int8"), (8, "unsupported")] {
            assert!(open_rw(&p, dims, quant).is_err());
            assert!(!p.exists());
        }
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

    #[test]
    fn open_rw_creates_a_fresh_database() {
        let p = tmp("fresh.sqlite");
        let _ = std::fs::remove_file(&p);
        let c = open_rw(&p, 8, "int8").unwrap();
        let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0)).unwrap();
        assert_eq!(app, 0x4B45_4532);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal", "a fresh index is WAL");
        assert_eq!(get_meta(&c, "schema_version").as_deref(), Some("2"));
        assert!(c.column_exists(Some("main"), "docs", "mtime_subsec_ns").unwrap());
        for t in [
            "docs",
            "chunks",
            "meta",
            "links",
            "link_targets",
            "vec",
            "vectors",
            "fts",
            "turso_pages",
        ] {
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
            assert!(
                table_exists(&c, t),
                "initialised zero-byte file must contain `{t}`"
            );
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
    fn schema_checks_notice_changes_on_a_reused_connection() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn, 8, "int8")?;
        check_version(&conn)?;
        conn.execute_batch("DROP TABLE turso_pages")?;
        assert!(check_version(&conn).is_err());
        Ok(())
    }

    #[test]
    fn fresh_membership_has_no_payload_or_engine_pages() {
        let p = tmp("membership.sqlite");
        let _ = std::fs::remove_file(&p);
        let conn = open_rw(&p, 8, "int8").unwrap();
        conn.execute("INSERT INTO vec(rowid) VALUES (7)", []).unwrap();
        assert!(conn.prepare("SELECT embedding FROM vec").is_err());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM turso_pages", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let _ = std::fs::remove_file(&p);
    }

    /// Orthogonal vectors must still produce cosine-scale distances.
    #[test]
    fn stored_vectors_report_cosine_scale_distances() {
        let p = tmp("cosine.sqlite");
        let _ = std::fs::remove_file(&p);
        let conn = test_vector_db(&p, 8, "int8").unwrap();
        let a = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b = vec![0.0f32, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        crate::vector::put(&conn, 1, &crate::vector::f32_blob(&a), 8, "int8").unwrap();
        crate::vector::put(&conn, 2, &crate::vector::f32_blob(&b), 8, "int8").unwrap();
        let hits = crate::vector::knn(&conn, &a, 8, "int8", 2).unwrap();
        assert_eq!(hits[0].0, 1);
        assert!(
            hits[1].1 <= 2.0,
            "distance {} looks like L2, not cosine",
            hits[1].1
        );
        let _ = std::fs::remove_file(&p);
    }
}
