//! Embedded Turso owns the vector B-tree. Its durable pages participate in
//! the collection's existing transaction, together with the FTS and ID maps.

use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BinaryHeap;
use std::sync::Arc;
use turso_core::{
    io::FileSyncType, storage::database::DatabaseFile, Buffer, CheckpointMode, Completion,
    Connection as Turso, Database, File, LimboError, MemoryIO, OpenFlags, OpenOptions, SqliteDialect,
};

// Turso's File is 'static + Send + Sync, but a rusqlite snapshot is borrowed
// and single-threaded. Only synchronous calls inside this scope can use it.
// Each operation has private caches and a transient WAL. Nothing escapes.
scoped_tls::scoped_thread_local!(static OUTER: Connection);
struct Pages;

fn sql<T>(f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> turso_core::Result<T> {
    if !OUTER.is_set() {
        return Err(LimboError::InternalError("outside vector page scope".into()));
    }
    OUTER
        .with(f)
        .map_err(|e| LimboError::InternalError(format!("collection vector page: {e}")))
}

impl File for Pages {
    // The outer transaction owns locking and durability. Turso opens only a private DB.
    fn lock_file(&self, _: bool) -> turso_core::Result<()> {
        Ok(())
    }
    fn unlock_file(&self) -> turso_core::Result<()> {
        Ok(())
    }
    fn sync(&self, c: Completion, _: FileSyncType) -> turso_core::Result<Completion> {
        c.complete(0);
        Ok(c)
    }

    fn size(&self) -> turso_core::Result<u64> {
        let n = sql(|db| {
            db.query_row(
                "SELECT pos + length(data) FROM turso_pages ORDER BY pos DESC LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(Option::unwrap_or_default)
        })?;
        u64::try_from(n).map_err(|_| LimboError::IntegerOverflow)
    }

    fn pread(&self, pos: u64, c: Completion) -> turso_core::Result<Completion> {
        let dst = c.as_read().buf().as_mut_slice();
        let n = sql(|db| {
            db.prepare_cached("SELECT data FROM turso_pages WHERE pos=?1")?
                .query_row([pos as i64], |r| {
                    let bytes = r.get_ref(0)?.as_blob()?;
                    let size = bytes.len().min(dst.len());
                    dst[..size].copy_from_slice(&bytes[..size]);
                    Ok(size)
                })
                .optional()
        })?;
        if n.is_none() && (pos != 0 || self.size()? != 0) || n.is_some_and(|n| n != dst.len()) {
            return Err(LimboError::Corrupt(format!(
                "missing or truncated Turso page at {pos}"
            )));
        }
        c.complete(n.unwrap_or_default() as i32);
        Ok(c)
    }

    fn pwrite(&self, pos: u64, buf: Arc<Buffer>, c: Completion) -> turso_core::Result<Completion> {
        sql(|db| {
            db.prepare_cached("INSERT OR REPLACE INTO turso_pages(pos,data) VALUES(?1,?2)")?
                .execute((pos as i64, buf.as_slice()))
        })?;
        c.complete(buf.len() as i32);
        Ok(c)
    }

    fn truncate(&self, len: u64, c: Completion) -> turso_core::Result<Completion> {
        sql(|db| db.execute("DELETE FROM turso_pages WHERE pos>=?1", [len as i64]))?;
        c.complete(0);
        Ok(c)
    }
}

fn open(flags: OpenFlags) -> Result<Arc<Turso>> {
    let options = OpenOptions::new(Arc::new(SqliteDialect))
        .storage(Arc::new(DatabaseFile::new(Arc::new(Pages))))
        .flags(flags);
    let db = Database::open(Arc::new(MemoryIO::new()), ":memory:", options)?;
    let conn = db.connect()?;
    // Keep the streaming reader's page cache bounded even with large pages.
    conn.execute("PRAGMA cache_size=256")?;
    Ok(conn)
}

pub(crate) fn read<T>(outer: &Connection, f: impl FnOnce(&Arc<Turso>) -> Result<T>) -> Result<T> {
    let _snapshot = outer
        .is_autocommit()
        .then(|| outer.unchecked_transaction())
        .transpose()?;
    OUTER.set(outer, || f(&open(OpenFlags::ReadOnly)?))
}

pub(crate) fn write<T>(outer: &Connection, f: impl FnOnce(&Arc<Turso>) -> Result<T>) -> Result<T> {
    ensure!(
        !outer.is_autocommit(),
        "vector write requires collection transaction"
    );
    OUTER.set(outer, || {
        let fresh = Pages.size()? == 0;
        if fresh && !crate::schema::is_legacy(outer)? {
            ensure!(
                !crate::vector::any_stored(outer),
                "missing Turso pages for existing vectors"
            );
        }
        let db = open(OpenFlags::Create)?;
        if fresh {
            // A 4 KiB leaf fits only three 1024-dimensional Float8 rows.
            // Pack about 30 in a page to amortize the outer B-tree seek.
            db.reset_page_size(32_768)?;
            db.execute("CREATE TABLE embeddings(id INTEGER PRIMARY KEY, embedding BLOB NOT NULL)")?;
        }
        db.execute("BEGIN")?;
        let result = f(&db)?;
        db.execute("COMMIT")?;
        let checkpoint = db.checkpoint(CheckpointMode::Truncate {
            upper_bound_inclusive: None,
        })?;
        ensure!(
            checkpoint.wal_max_frame == checkpoint.wal_total_backfilled,
            "incomplete Turso checkpoint"
        );
        Ok(result)
    })
}

pub(crate) fn insert(db: &Arc<Turso>, items: impl IntoIterator<Item = Result<(i64, Vec<u8>)>>) -> Result<()> {
    let mut stmt = db.prepare("INSERT OR REPLACE INTO embeddings(id, embedding) VALUES(?1, ?2)")?;
    for item in items {
        let (id, blob) = item?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
        stmt.bind_at(2.try_into()?, turso_core::Value::from_blob(blob))?;
        stmt.run_ignore_rows()?;
        stmt.reset()?;
    }
    Ok(())
}

fn blob(row: &turso_core::Row) -> turso_core::Result<&[u8]> {
    match row.get_value(1) {
        turso_core::Value::Blob(bytes) => Ok(bytes),
        _ => Err(LimboError::Corrupt("invalid Turso vector column".into())),
    }
}

pub(crate) fn get(outer: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    read(outer, |db| {
        let mut result = None;
        let mut stmt = db.prepare("SELECT id,embedding FROM embeddings WHERE id=?1")?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
        stmt.run_with_row_callback(|row| {
            result = Some(blob(row)?.to_vec());
            Ok(())
        })?;
        Ok(result)
    })
}

pub(crate) fn delete(outer: &Connection, id: i64) -> Result<()> {
    write(outer, |db| {
        let mut stmt = db.prepare("DELETE FROM embeddings WHERE id=?1")?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
        Ok(stmt.run_ignore_rows()?)
    })
}

/// Stream the Turso B-tree in key order. Selective filters seek straight to
/// their keys. Broad filters merge sorted IDs before scoring, never after k.
pub(crate) fn nearest(
    outer: &Connection,
    encoded: Vec<u8>,
    dims: usize,
    quant: &str,
    k: usize,
    eligible: Option<&[i64]>,
) -> Result<crate::vector::Neighbors> {
    let query = turso_core::vector::vector_types::Vector::from_vec(encoded)?;
    let mut heap = BinaryHeap::new();
    let mut first_invalid = None;
    let mut score = |row: &turso_core::Row| -> turso_core::Result<()> {
        let id = row.get::<i64>(0)?;
        let Ok(d) = crate::turso_codec::distance(blob(row)?, &query, dims, quant) else {
            // One malformed payload does not invalidate its healthy neighbors.
            // Structural page and database errors still abort the vector arm.
            first_invalid.get_or_insert(id);
            return Ok(());
        };
        // Nonnegative finite float bit patterns sort in numerical order.
        let item = (d.max(0.).to_bits(), id);
        if heap.len() < k {
            heap.push(item);
        } else if heap.peek().is_some_and(|worst| item < *worst) {
            heap.pop();
            heap.push(item);
        }
        Ok(())
    };
    read(outer, |db| {
        if let Some(ids) = eligible.filter(|ids| ids.len() <= 512) {
            let mut point = db.prepare("SELECT id,embedding FROM embeddings WHERE id=?1")?;
            for &id in ids {
                point.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
                point.run_with_row_callback(&mut score)?;
                point.reset()?;
            }
        } else {
            let mut scan = db.prepare("SELECT id,embedding FROM embeddings ORDER BY id")?;
            let mut remaining = eligible;
            scan.run_with_row_callback(|row| {
                if let Some(ref mut ids) = remaining {
                    let id = row.get::<i64>(0)?;
                    while ids.first().is_some_and(|&v| v < id) {
                        *ids = &ids[1..];
                    }
                    if ids.first() != Some(&id) {
                        return Ok(());
                    }
                }
                score(row)
            })?;
        }
        Ok(())
    })?;
    let rows = heap
        .into_sorted_vec()
        .into_iter()
        .map(|(d, id)| (id, f32::from_bits(d)))
        .collect();
    Ok(crate::vector::Neighbors { rows, first_invalid })
}

pub(crate) fn verify_batch(
    outer: &Connection,
    dims: usize,
    quant: &str,
    rows: &[(i64, Vec<u8>)],
) -> Result<()> {
    read(outer, |db| {
        let mut stmt =
            db.prepare("SELECT id,embedding FROM embeddings WHERE id BETWEEN ?1 AND ?2 ORDER BY id")?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(rows[0].0))?;
        stmt.bind_at(2.try_into()?, turso_core::Value::from_i64(rows[rows.len() - 1].0))?;
        let mut expected = rows.iter();
        stmt.run_with_row_callback(|r| {
            let id = r.get::<i64>(0)?;
            if let (Some((key, raw)), turso_core::Value::Blob(blob)) = (expected.next(), r.get_value(1)) {
                if *key == id && crate::turso_codec::unpack(blob, dims, quant).is_ok_and(|v| v == *raw) {
                    return Ok(());
                }
            }
            Err(LimboError::Corrupt(format!("vector {id} did not round trip")))
        })?;
        ensure!(expected.next().is_none(), "missing vectors after import");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_pages_reopen_and_rollback_with_the_parent() -> anyhow::Result<()> {
        let mut outer = rusqlite::Connection::open_in_memory()?;
        outer.pragma_update(None, "application_id", crate::schema::APPLICATION_ID)?;
        outer.execute_batch("CREATE TABLE vec(rowid INTEGER PRIMARY KEY); CREATE TABLE turso_pages(pos INTEGER PRIMARY KEY,data BLOB NOT NULL)")?;
        let tx = outer.transaction()?;
        write(&tx, |db| {
            db.execute("INSERT INTO embeddings(id,embedding) VALUES(7,vector32('[1,0]'))")?;
            Ok(())
        })?;
        tx.commit()?;
        assert_eq!(
            outer.query_row("SELECT length(data) FROM turso_pages WHERE pos=0", [], |r| r
                .get::<_, i64>(0))?,
            32_768
        );
        let tx = outer.transaction()?;
        write(&tx, |db| {
            db.execute("DELETE FROM embeddings")?;
            Ok(())
        })?;
        tx.rollback()?;
        outer.execute_batch("PRAGMA query_only=on")?;
        let mut seen = false;
        read(&outer, |db| {
            db.prepare("SELECT vector_distance_cos(embedding,vector32('[0,1]')) FROM embeddings WHERE id=7")?
                .run_with_row_callback(|r| {
                    assert_eq!(r.get::<f64>(0)?, 1.0);
                    seen = true;
                    Ok(())
                })?;
            Ok(())
        })?;
        assert!(seen);
        Ok(())
    }

    #[test]
    fn failed_page_write_cannot_publish_membership() -> Result<()> {
        let p = std::env::temp_dir().join(format!("keen-page-error-{}.sqlite", std::process::id()));
        let conn = crate::schema::open_rw(&p, 8, "int8")?;
        let v = crate::vector::f32_blob(&[1.; 8]);
        crate::vector::put(&conn, 1, &v, 8, "int8")?;
        let saved = crate::vector::read_blob(&conn, 1)?;
        conn.execute_batch(
            "CREATE TRIGGER reject_page BEFORE INSERT ON turso_pages
            BEGIN SELECT RAISE(ABORT,'checkpoint rejected'); END;",
        )?;
        assert!(crate::vector::put(&conn, 2, &v, 8, "int8").is_err());
        assert_eq!(crate::vector::count_vectors(&conn)?, 1);
        assert_eq!(crate::vector::read_blob(&conn, 1)?, saved);
        assert_eq!(get(&conn, 2)?, None);
        drop(conn);
        std::fs::remove_file(p)?;
        Ok(())
    }
}
