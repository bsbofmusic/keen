//! SQLite schema, connection setup, and profile guards.
//!
//! One database file per collection. `meta.profile_hash` pins the tuple
//! `(provider, model, dims, quant)`; opening a collection with a
//! different profile is refused rather than silently mixing vector spaces — a
//! failure mode that produces plausible-looking but meaningless similarity.

use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

pub const SCHEMA_VERSION: &str = "2";
/// `KEE2` keeps older binaries, which check only application_id, out of v2.
pub const APPLICATION_ID: i64 = 0x4B45_4532;
const LEGACY_APPLICATION_ID: i64 = 0x4B45_454E;
const PAGES_SCHEMA: &str = "CREATE TABLE turso_pages(pos INTEGER PRIMARY KEY, data BLOB NOT NULL)";

/// SQLITE_VEC_VEC0_MAX_DIMENSIONS in the pinned sqlite-vec 0.1.9 amalgamation.
pub const MAX_STORAGE_DIMS: usize = 8192;

fn register_sqlite_vec() -> rusqlite::Result<()> {
    use rusqlite::auto_extension::{register_auto_extension, RawAutoExtension};
    // sqlite-vec declares the entry point without its SQLite callback arguments.
    // SQLite deduplicates repeated registrations of the same function pointer.
    unsafe {
        register_auto_extension(std::mem::transmute::<*const (), RawAutoExtension>(
            sqlite_vec::sqlite3_vec_init as *const (),
        ))
    }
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

/// Identify the index format without probing the vector payload.
pub fn is_legacy(conn: &Connection) -> Result<bool> {
    let app: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    match app {
        LEGACY_APPLICATION_ID => Ok(true),
        APPLICATION_ID => Ok(false),
        _ => Err(anyhow!(
            "{} is not a keen index (application_id={app:#x})",
            conn.path().unwrap_or("database")
        )),
    }
}

fn check_version(conn: &Connection) -> Result<bool> {
    let legacy = is_legacy(conn)?;
    let expected = if legacy { "1" } else { SCHEMA_VERSION };
    let version = get_meta(conn, "schema_version").context("missing keen schema version")?;
    ensure!(
        version == expected,
        "unsupported keen schema version {version} (expected {expected})"
    );
    Ok(legacy)
}

/// Open a collection database read-write (index path only).
pub fn open_rw(path: &Path, dims: usize, quant: &str) -> Result<Connection> {
    vec_column_type(quant)?;
    ensure!(
        (1..=MAX_STORAGE_DIMS).contains(&dims),
        "unsupported vector width {dims}"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    register_sqlite_vec()?;
    let mut conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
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
        ensure!(
            !check_version(&conn)?,
            "{} uses legacy vectors. Run `keen migrate --collection <name>` before indexing",
            path.display()
        );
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
    let tx = conn.transaction()?;
    if page_count == 0 {
        init_schema(&tx, dims, quant)?;
    } else {
        // Older collections can predate link extraction.
        tx.execute_batch(crate::backlink::LINKS_SCHEMA)?;
    }
    tx.commit()?;
    Ok(conn)
}

/// Open a collection database strictly read-only (search path).
pub fn open_ro(path: &Path) -> Result<Connection> {
    register_sqlite_vec()?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open read-only {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // Use the OS page cache for large FTS and vector scans.
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-8000; PRAGMA mmap_size=268435456;")?;
    let tx = conn.unchecked_transaction()?;
    check_version(&tx)?;
    tx.commit()?;
    Ok(conn)
}

fn legacy_profile(conn: &Connection) -> Result<(usize, String)> {
    let field = |key: &str| get_meta(conn, key).with_context(|| format!("missing profile field {key}"));
    let dims = field("dims")?.parse::<usize>()?;
    ensure!(
        (1..=MAX_STORAGE_DIMS).contains(&dims),
        "unsupported vector width {dims}"
    );
    let quant = field("quant")?;
    let column = vec_column_type(&quant)?;
    let hash = profile_hash(&field("provider")?, &field("model")?, dims, &quant);
    ensure!(field("profile_hash")? == hash, "inconsistent legacy profile hash");

    // Validate the declaration before asking the legacy extension for blobs.
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='vec'",
        [],
        |r| r.get(0),
    )?;
    let declaration = sql.split_whitespace().collect::<String>().to_ascii_lowercase();
    let prefix = format!("createvirtualtablevecusingvec0(embedding{column}[{dims}]");
    ensure!(
        matches!(
            declaration.strip_prefix(&prefix),
            Some(")" | "distance_metric=cosine)")
        ),
        "legacy vec0 declaration does not match the stored profile"
    );
    Ok((dims, quant))
}

// sqlite-vec 0.1.9 scans vec_rowids for public rows, but KNN reads live bits and
// native-endian i64 IDs from vec_chunks. Compare both streams before vec0 uses
// an unchecked offset to address the payload. Keen never overrides chunk_size.
fn check_legacy_slots(conn: &Connection, dims: usize, quant: &str) -> Result<()> {
    const SLOTS: usize = 1024;
    let bytes = SLOTS * dims * if quant == "f32" { 4 } else { 1 };
    let mut index =
        conn.prepare("SELECT chunk_id, chunk_offset, rowid FROM vec_rowids ORDER BY chunk_id, chunk_offset")?;
    let mut positions = index.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
    })?;
    // vec_vector_chunks00.rowid is NOT an alias for the SQLite _rowid_ used
    // by sqlite3_blob_open. Both must match the chunk, including after deletes.
    let mut chunks = conn.prepare(
        "SELECT c.chunk_id, c.size, v.rowid, typeof(v.vectors), length(v.vectors),
                CASE WHEN length(c.validity)=?1 THEN c.validity END,
                CASE WHEN length(c.rowids)=?2 THEN c.rowids END
         FROM vec_chunks c LEFT JOIN vec_vector_chunks00 v ON v._rowid_=c.chunk_id
         ORDER BY c.chunk_id",
    )?;
    let mut rows = chunks.query([(SLOTS / 8) as i64, (SLOTS * 8) as i64])?;
    let mut count = 0_i64;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        ensure!(
            id > 0
                && row.get::<_, i64>(1)? == SLOTS as i64
                && row.get::<_, i64>(2)? == id
                && row.get::<_, String>(3)? == "blob"
                && row.get::<_, i64>(4)? == bytes as i64,
            "invalid vector chunk {id}"
        );
        let validity: &[u8; SLOTS / 8] = row.get_ref(5)?.as_blob()?.try_into()?;
        let ids: &[u8; SLOTS * 8] = row.get_ref(6)?.as_blob()?.try_into()?;
        for (slot, &raw) in ids.as_chunks::<8>().0.iter().enumerate() {
            if validity[slot / 8] & (1 << (slot % 8)) != 0 {
                let expected = (id, slot as i64, i64::from_ne_bytes(raw));
                ensure!(
                    positions.next().transpose()? == Some(expected),
                    "mismatched vector slot {id}/{slot}"
                );
            }
        }
        count += 1;
    }
    ensure!(
        positions.next().transpose()?.is_none(),
        "unmatched vector position"
    );
    let payloads: i64 = conn.query_row("SELECT count(*) FROM vec_vector_chunks00", [], |r| r.get(0))?;
    ensure!(count == payloads, "unmatched vector payload chunk");
    Ok(())
}

/// Convert one existing collection without embedding or changing its profile.
pub fn migrate(path: &Path) -> Result<usize> {
    // Reject missing, blank, foreign and unsupported files before creating a lock.
    let probe = open_ro(path)?;
    if !is_legacy(&probe)? {
        probe.prepare("SELECT rowid FROM vec")?;
        probe.prepare("SELECT pos, data FROM turso_pages")?;
        return Ok(0);
    }
    drop(probe);
    let lock = crate::autosync::open_lock_file(&crate::autosync::sync_lock_path(path), true)?;
    crate::autosync::lock(&lock).context("acquire collection migration lock")?;
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Another migrator could have completed while we waited for the lock.
    if !check_version(&tx)? {
        return Ok(0);
    }
    let (dims, quant) = legacy_profile(&tx)?;
    check_legacy_slots(&tx, dims, &quant).context("invalid legacy vec0 slots")?;
    tx.prepare("SELECT path FROM docs")?;
    tx.prepare("SELECT rowid FROM fts")?;
    let bad_map: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM vectors v LEFT JOIN chunks c ON c.chunk_id=v.chunk_id
                       WHERE c.id IS NULL OR length(v.vhash)=0)
             OR EXISTS(SELECT 1 FROM chunks c LEFT JOIN vectors v ON v.chunk_id=c.chunk_id
                       WHERE v.rowid IS NULL)",
        [],
        |r| r.get(0),
    )?;
    ensure!(!bad_map, "inconsistent legacy chunk/vector mapping");

    // Sort just the public vec0 IDs. A map without a payload is pending, but a
    // payload without its map must never silently disappear in an inner join.
    tx.execute_batch(
        "CREATE TEMP TABLE members(rowid INTEGER PRIMARY KEY);
         INSERT INTO members SELECT rowid FROM vec;",
    )?;
    let orphan: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM members m LEFT JOIN vectors v ON v.rowid=m.rowid
                       WHERE v.rowid IS NULL)",
        [],
        |r| r.get(0),
    )?;
    ensure!(!orphan, "legacy vector has no chunk mapping");
    tx.execute_batch(PAGES_SCHEMA)?;
    let count = usize::try_from(tx.query_row("SELECT count(*) FROM members", [], |r| r.get::<_, i64>(0))?)?;
    if count > 0 {
        // Re-read every batch after the last checkpoint, including the earliest
        // rows whose B-tree pages may have changed during subsequent imports.
        let mut select = tx.prepare(
            "SELECT m.rowid, e.embedding FROM members m LEFT JOIN vec e ON e.rowid=m.rowid
             ORDER BY m.rowid",
        )?;
        for verify in [false, true] {
            let mut rows = select.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
            let mut seen = 0;
            loop {
                let batch = rows.by_ref().take(1024).collect::<rusqlite::Result<Vec<_>>>()?;
                if batch.is_empty() {
                    break;
                }
                if verify {
                    crate::turso_store::verify_batch(&tx, dims, &quant, &batch)?;
                } else {
                    crate::vector::import_legacy(&tx, dims, &quant, &batch)?;
                }
                seen += batch.len();
            }
            ensure!(seen == count, "expected {count} legacy vectors, read {seen}");
        }
    }
    // sqlite-vec has no xRename. Drop only after successful verification, in
    // the same transaction as the replacement, pages and both format markers.
    tx.execute_batch(
        "DROP TABLE vec;
         CREATE TABLE vec(rowid INTEGER PRIMARY KEY);
         INSERT INTO vec SELECT rowid FROM members;",
    )?;
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    upsert_meta(&tx, "schema_version", SCHEMA_VERSION)?;
    ensure!(!check_version(&tx)?, "failed to publish the new index version");
    tx.commit()?;
    Ok(count)
}

/// Detect an existing index without opening it read-write.
pub fn detect_dims(path: &Path) -> Option<usize> {
    let conn = open_ro(path).ok()?;
    if !is_legacy(&conn).ok()? {
        return get_meta(&conn, "dims")?.parse().ok();
    }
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

fn init_schema(conn: &Connection, dims: usize, quant: &str) -> Result<()> {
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
        CREATE TABLE vec(rowid INTEGER PRIMARY KEY);
        {PAGES_SCHEMA};
        "#,
        app = APPLICATION_ID,
    ))?;
    // The link tables are part of the schema, created here and only here. The
    // read-only `open_ro` path never runs DDL, so an index that predates the
    // link tables is simply read without them (see `backlink::indegrees`).
    conn.execute_batch(crate::backlink::LINKS_SCHEMA)?;
    upsert_meta(conn, "dims", &dims.to_string())?;
    upsert_meta(conn, "quant", quant)?;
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
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("keen-test-{}-{}", name, std::process::id()))
    }

    fn legacy(name: &str) -> std::path::PathBuf {
        let p = tmp(name);
        let _ = std::fs::remove_file(&p);
        let c = open_rw(&p, 8, "int8").unwrap();
        c.execute_batch(
            "DROP TABLE vec;
             DROP TABLE turso_pages;
             PRAGMA application_id = 0x4B45454E;
             UPDATE meta SET v='1' WHERE k='schema_version';
             CREATE VIRTUAL TABLE vec USING vec0(embedding int8[8] distance_metric=cosine);
             INSERT INTO meta VALUES ('provider','test'), ('model','local');
             INSERT INTO chunks(id,chunk_id,path,seq,line_start,line_end,text,text_hash)
                VALUES(7,'a','a.md',0,1,1,'needle','h'),(23,'b','a.md',1,2,2,'next','i');
             INSERT INTO fts(rowid,body) VALUES(7,'needle');
             INSERT INTO vectors VALUES(7,'a','v'),(23,'b','w');
             INSERT INTO vec(rowid,embedding) VALUES(7,vec_int8(x'807F00FF00000000'));",
        )
        .unwrap();
        upsert_meta(&c, "profile_hash", &profile_hash("test", "local", 8, "int8")).unwrap();
        p
    }

    #[test]
    fn migrate_empty_legacy_vectors_without_creating_engine_pages() -> Result<()> {
        let p = legacy("lexical.sqlite");
        Connection::open(&p)?.execute_batch("DELETE FROM vec WHERE rowid=7")?;
        assert_eq!(migrate(&p)?, 0);
        let c = open_ro(&p)?;
        assert!(!is_legacy(&c)?);
        assert_eq!(
            c.query_row("SELECT count(*) FROM turso_pages", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM vectors", [], |r| r.get::<_, i64>(0))?,
            2
        );
        drop(c);
        std::fs::remove_file(crate::autosync::sync_lock_path(&p))?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn migrate_float_vectors_across_batches() -> Result<()> {
        let p = legacy("float.sqlite");
        let c = Connection::open(&p)?;
        c.execute_batch(
            "DROP TABLE vec;
             CREATE VIRTUAL TABLE vec USING vec0(embedding float[8] distance_metric=cosine);
             WITH RECURSIVE ids(i) AS (VALUES(100) UNION ALL SELECT i+1 FROM ids WHERE i<1124)
             INSERT INTO chunks(id,chunk_id,path,seq,line_start,line_end,text,text_hash)
             SELECT i,'c'||i,'b.md',i,1,1,'text','h' FROM ids;
             INSERT INTO vectors SELECT id,chunk_id,'v' FROM chunks WHERE id>=100;",
        )?;
        upsert_meta(&c, "quant", "f32")?;
        upsert_meta(&c, "profile_hash", &profile_hash("test", "local", 8, "f32"))?;
        let bytes = |id: i64| crate::vector::f32_blob(&[id as f32, -0.0, 0.25, -1., 0., 0., 0., 0.]);
        let tx = c.unchecked_transaction()?;
        for id in (100_i64..=1124).rev() {
            tx.execute(
                "INSERT INTO vec(rowid,embedding) VALUES(?1,?2)",
                rusqlite::params![id, bytes(id)],
            )?;
        }
        tx.commit()?;
        drop(c);
        assert_eq!(migrate(&p)?, 1025);
        let c = open_ro(&p)?;
        for id in [100, 1123, 1124] {
            assert_eq!(crate::vector::read_blob(&c, id)?, Some(bytes(id)));
        }
        drop(c);
        std::fs::remove_file(crate::autosync::sync_lock_path(&p))?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn migrate_preserves_bytes_fts_and_pending_rows() -> Result<()> {
        let p = legacy("convert.sqlite");
        Connection::open(&p)?.execute("UPDATE vectors SET rowid=24 WHERE rowid=23", [])?;
        assert!(is_legacy(&open_ro(&p)?)?);
        assert!(open_rw(&p, 8, "int8")
            .unwrap_err()
            .to_string()
            .contains("keen migrate"));
        assert_eq!(migrate(&p)?, 1);
        assert_eq!(migrate(&p)?, 0);
        let c = open_ro(&p)?;
        assert!(!is_legacy(&c)?);
        assert_eq!(
            c.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))?,
            APPLICATION_ID
        );
        assert_eq!(
            c.query_row("SELECT rowid FROM fts WHERE fts MATCH 'needle'", [], |r| r
                .get::<_, i64>(0))?,
            7
        );
        assert_eq!(
            c.query_row(
                "SELECT rowid FROM vectors EXCEPT SELECT rowid FROM vec",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            24
        );
        assert_eq!(
            crate::vector::read_blob(&c, 7)?,
            Some(vec![128, 127, 0, 255, 0, 0, 0, 0])
        );
        assert!(!table_exists(&c, "vec_rowids"));
        drop(c);
        std::fs::remove_file(crate::autosync::sync_lock_path(&p))?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn failure_at_version_switch_rolls_back_and_can_retry() -> Result<()> {
        let p = legacy("retry.sqlite");
        Connection::open(&p)?.execute_batch(
            "CREATE TRIGGER fail_version BEFORE UPDATE ON meta WHEN NEW.k='schema_version'
             BEGIN SELECT RAISE(ABORT, 'version blocked'); END;",
        )?;
        assert!(format!("{:#}", migrate(&p).unwrap_err()).contains("version blocked"));
        let c = open_ro(&p)?;
        assert!(is_legacy(&c)?);
        assert!(!table_exists(&c, "turso_pages"));
        assert_eq!(
            c.query_row("SELECT hex(embedding) FROM vec WHERE rowid=7", [], |r| r
                .get::<_, String>(0))?,
            "807F00FF00000000"
        );
        drop(c);
        Connection::open(&p)?.execute_batch("DROP TRIGGER fail_version")?;
        assert_eq!(migrate(&p)?, 1);
        std::fs::remove_file(crate::autosync::sync_lock_path(&p))?;
        std::fs::remove_file(p)?;
        Ok(())
    }

    #[test]
    fn migration_rejects_inconsistent_vec0_slots_before_reading_embeddings() -> Result<()> {
        for sql in [
            "DELETE FROM vec_rowids WHERE rowid=7",
            "UPDATE vec_rowids SET chunk_offset=1-chunk_offset",
            "UPDATE vec_rowids SET chunk_offset=-1 WHERE rowid=7",
            "UPDATE vec_rowids SET chunk_offset=1024 WHERE rowid=23",
            "UPDATE vec_rowids SET chunk_id=-1",
            "UPDATE vec_chunks SET validity=zeroblob(128)",
            "UPDATE vec_chunks SET validity=zeroblob(1)",
            "UPDATE vec_chunks SET rowids=zeroblob(8192)",
            "UPDATE vec_chunks SET rowids=zeroblob(8191)",
            "UPDATE vec_chunks SET size=-1",
            "UPDATE vec_vector_chunks00 SET rowid=99",
            "INSERT INTO vec_vector_chunks00(_rowid_,rowid,vectors) VALUES(99,99,zeroblob(8192))",
            "UPDATE vec_vector_chunks00 SET vectors=zeroblob(8191)",
            "DELETE FROM vec_vector_chunks00",
        ] {
            let p = legacy("bad-slots.sqlite");
            let c = Connection::open(&p)?;
            c.execute_batch("INSERT INTO vec(rowid,embedding) VALUES(23,vec_int8(x'0102030405060708'))")?;
            c.execute_batch(sql)?;
            drop(c);
            let before = std::fs::read(&p)?;
            let err = migrate(&p).expect_err(sql);
            assert!(err.to_string().contains("legacy vec0 slots"), "{sql}: {err:#}");
            assert_eq!(std::fs::read(&p)?, before, "changed legacy file after {sql}");
            let c = open_ro(&p)?;
            assert!(is_legacy(&c)? && !table_exists(&c, "turso_pages"));
            drop(c);
            std::fs::remove_file(crate::autosync::sync_lock_path(&p))?;
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    #[test]
    fn migration_refuses_damaged_legacy_data() -> Result<()> {
        for sql in [
            "DELETE FROM vectors WHERE rowid=7",
            "UPDATE vectors SET chunk_id='wrong' WHERE rowid=7",
            "UPDATE meta SET v='bad' WHERE k='profile_hash'",
            "UPDATE meta SET v='999' WHERE k='schema_version'",
            "INSERT INTO vec(rowid,embedding) VALUES(23,vec_int8(zeroblob(8)))",
        ] {
            let p = legacy("damaged.sqlite");
            Connection::open(&p)?.execute_batch(sql)?;
            let err = migrate(&p).expect_err(sql);
            if sql.contains("zeroblob") {
                let text = format!("{err:#}");
                assert!(text.contains("vector 23") && text.contains("a.md") && text.contains("--no-embed"));
            }
            let c = Connection::open(&p)?;
            assert!(table_exists(&c, "vec_rowids"));
            assert!(!table_exists(&c, "turso_pages"));
            drop(c);
            let _ = std::fs::remove_file(crate::autosync::sync_lock_path(&p));
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    #[test]
    fn migration_does_not_initialize_missing_blank_or_foreign_files() -> Result<()> {
        let p = tmp("refuse.sqlite");
        let _ = std::fs::remove_file(&p);
        assert!(migrate(&p).is_err());
        assert!(!p.exists());
        std::fs::write(&p, b"")?;
        assert!(migrate(&p).is_err());
        assert_eq!(std::fs::metadata(&p)?.len(), 0);
        Connection::open(&p)?.execute_batch("CREATE TABLE t(x)")?;
        let before = std::fs::read(&p)?;
        assert!(migrate(&p).is_err());
        assert_eq!(std::fs::read(&p)?, before);
        std::fs::remove_file(p)?;
        Ok(())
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
        assert_eq!(
            mode.to_ascii_lowercase(),
            "delete",
            "journal_mode must stay DELETE"
        );
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM unrelated", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the unrelated table and its row must survive");
        for t in [
            "docs",
            "chunks",
            "meta",
            "links",
            "link_targets",
            "vec",
            "fts",
            "vectors",
        ] {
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

    #[test]
    fn fresh_membership_has_no_payload_or_engine_pages() {
        let p = std::env::temp_dir().join(format!("keen-dm-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = open_rw(&p, 8, "int8").unwrap();
        conn.execute("INSERT INTO vec(rowid) VALUES (7)", []).unwrap();
        assert!(conn.prepare("SELECT embedding FROM vec").is_err());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM turso_pages", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_ne!(
            conn.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0x4B45_454E
        );
        let _ = std::fs::remove_file(&p);
    }

    /// Orthogonal vectors must still produce cosine-scale distances.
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
