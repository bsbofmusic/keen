//! Embedded Turso owns the vector B-tree. Its durable pages participate in
//! the collection's existing transaction, together with the FTS and ID maps.

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BinaryHeap;
use std::sync::Arc;
use turso_core::{
    io::FileSyncType, storage::database::DatabaseFile, Buffer, CheckpointMode, Completion, ConnectOpts,
    Connection as Turso, Database, File, LimboError, MemoryIO, OpenFlags, OpenOptions, SessionRole,
};
use turso_sqlite::SqliteDialect;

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
                .insert((pos as i64, buf.as_slice()))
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
    let conn = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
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

/// Compare the stored offsets with Turso's own page count before modifying a
/// collection. Ordinary queries only check the pages they actually read.
pub(crate) fn check_pages(outer: &Connection) -> Result<()> {
    if !outer.prepare("SELECT 1 FROM turso_pages LIMIT 1")?.exists([])? {
        return Ok(());
    }
    read(outer, |db| {
        let size = db.get_page_size().get();
        // pos is unique. Aligned offsets in this range must cover every page.
        let (count, contiguous): (i64, bool) = outer.query_row(
            "SELECT count(*), min(pos)=0 AND max(pos)=(count(*)-1)*?1
                    AND min(pos%?1=0 AND typeof(data)='blob' AND length(data)=?1)
             FROM turso_pages",
            [size],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            contiguous && db.pragma_query("page_count")? == [[turso_core::Value::from_i64(count)]],
            "missing or truncated Turso pages"
        );
        Ok(())
    })
}

pub(crate) fn write<T>(outer: &Connection, f: impl FnOnce(&Arc<Turso>) -> Result<T>) -> Result<T> {
    ensure!(
        !outer.is_autocommit(),
        "vector write requires collection transaction"
    );
    OUTER.set(outer, || {
        let fresh = Pages.size()? == 0;
        if fresh {
            ensure!(
                !crate::vector::any_stored(outer),
                "missing Turso pages for existing vectors"
            );
        }
        let db = open(OpenFlags::Create)?;
        // A failed automatic checkpoint could be retried after the parent rolled back.
        db.wal_auto_actions_disable();
        if fresh {
            // A 4 KiB leaf fits only three 1024-dimensional Float8 rows.
            // Pack about 30 in a page to amortize the outer B-tree seek.
            db.reset_page_size(turso_core::MAIN_DB_ID, 32_768)?;
            db.execute("CREATE TABLE embeddings(id INTEGER PRIMARY KEY, embedding BLOB NOT NULL)")?;
        }
        db.execute("BEGIN")?;
        let result = f(&db)?;
        db.execute("COMMIT")?;
        // Truncate returns Busy if Turso cannot backfill all frames.
        db.checkpoint(CheckpointMode::Truncate {
            upper_bound_inclusive: None,
        })?;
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

fn blob(row: &turso_core::Row) -> Result<&[u8]> {
    row.get_value(1).to_blob().context("invalid Turso vector column")
}

pub(crate) fn get(outer: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    read(outer, |db| {
        let mut stmt = db.prepare("SELECT id,embedding FROM embeddings WHERE id=?1")?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
        let row = stmt.run_one_step_blocking(|| Ok(()), || Ok(()))?;
        Ok(row.map(blob).transpose()?.map(<[u8]>::to_vec))
    })
}

pub(crate) fn delete(outer: &Connection, id: i64) -> Result<()> {
    write(outer, |db| {
        let mut stmt = db.prepare("DELETE FROM embeddings WHERE id=?1")?;
        stmt.bind_at(1.try_into()?, turso_core::Value::from_i64(id))?;
        Ok(stmt.run_ignore_rows()?)
    })
}

/// Let Turso seek sparse matches by primary key in a single statement.
/// Skip counting for short lists. For larger lists, a scan usually wins
/// above roughly 10% coverage. Both plans filter before scoring.
pub(crate) fn nearest(
    outer: &Connection,
    encoded: Vec<u8>,
    dims: usize,
    quant: &str,
    k: usize,
    eligible: Option<&[i64]>,
) -> Result<crate::vector::Neighbors> {
    let distance = crate::turso_codec::scorer(&encoded, dims, quant)?;
    let mut heap = BinaryHeap::new();
    let mut first_invalid = None;
    read(outer, |db| {
        let (mut stmt, mut filter) = match eligible {
            Some(ids)
                if ids.len() <= 512 || ids.len() <= crate::vector::count_vectors(outer)? as usize / 10 =>
            {
                let mut stmt = db.prepare(
                    "SELECT e.id,e.embedding FROM json_each(?1) j CROSS JOIN embeddings e ON e.id=j.value",
                )?;
                let keys = serde_json::to_string(ids)?;
                stmt.bind_at(1.try_into()?, turso_core::Value::build_text(keys))?;
                (stmt, None)
            }
            _ => (
                db.prepare("SELECT id,embedding FROM embeddings ORDER BY id")?,
                eligible.map(|ids| ids.iter().copied().peekable()),
            ),
        };
        stmt.run_with_row_callback(|row| {
            let id = row.get::<i64>(0)?;
            if let Some(ids) = &mut filter {
                // An absent row must not hide later matches.
                while ids.next_if(|&next| next < id).is_some() {}
                if ids.next_if_eq(&id).is_none() {
                    return Ok(());
                }
            }
            let Ok(d) = blob(row).and_then(&distance) else {
                first_invalid.get_or_insert(id);
                return Ok(());
            };
            // Nonnegative finite float bit patterns sort in numerical order.
            let item = (d.max(0.).to_bits(), id);
            if heap.len() < k {
                heap.push(item);
            } else if let Some(mut worst) = heap.peek_mut() {
                if item < *worst {
                    *worst = item;
                }
            }
            Ok(())
        })?;
        Ok(())
    })?;
    let rows = heap
        .into_sorted_vec()
        .into_iter()
        .map(|(d, id)| (id, f32::from_bits(d)))
        .collect();
    Ok(crate::vector::Neighbors { rows, first_invalid })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collection() -> Result<Connection> {
        let outer = Connection::open_in_memory()?;
        outer.pragma_update(None, "application_id", crate::schema::APPLICATION_ID)?;
        outer.execute_batch("CREATE TABLE vec(rowid INTEGER PRIMARY KEY); CREATE TABLE turso_pages(pos INTEGER PRIMARY KEY,data BLOB NOT NULL)")?;
        Ok(outer)
    }

    #[test]
    fn filters_preserve_large_ids_ties_and_bad_row_reporting() -> Result<()> {
        let mut outer = collection()?;
        let tx = outer.transaction()?;
        let query = crate::vector::f32_blob(&[1., 0.]);
        let large = (1_i64 << 53) + 1;
        write(&tx, |db| {
            db.execute("INSERT INTO embeddings VALUES(3, 'invalid')")?;
            let rows = [1, 4, large - 1, large, large + 1, i64::MAX]
                .map(|id| Ok((id, if id == 4 { vec![0; 8] } else { query.clone() })));
            insert(db, rows)
        })?;
        assert!(nearest(&tx, vec![0; 8], 2, "f32", 1, None).is_err());
        let last = nearest(&tx, query.clone(), 2, "f32", 1, Some(&[i64::MAX]))?;
        assert_eq!(last.rows, [(i64::MAX, 0.)]);
        // Adding pending IDs should not change which stored embeddings qualify.
        for end in [4, 600] {
            let ids: Vec<_> = (2..=end).chain([large, large + 1, i64::MAX]).collect();
            let result = nearest(&tx, query.clone(), 2, "f32", 2, Some(&ids))?;
            assert_eq!(result.rows, [(large, 0.), (large + 1, 0.)]);
            assert_eq!(result.first_invalid, Some(3));
        }
        Ok(())
    }

    #[test]
    fn database_pages_reopen_and_rollback_with_the_parent() -> anyhow::Result<()> {
        let mut outer = collection()?;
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
    fn failed_automatic_checkpoint_cannot_write_outside_parent_transaction() -> Result<()> {
        let mut outer = collection()?;
        let first = outer.transaction()?;
        write(&first, |db| insert(db, [Ok((1, vec![1; 8]))]))?;
        first.commit()?;
        let pages =
            |db: &Connection| db.query_row("SELECT count(*) FROM turso_pages", [], |r| r.get::<_, i64>(0));
        let before = pages(&outer)?;
        let tx = outer.transaction()?;
        // A rollback removes the trigger too. A retry would leak pages into autocommit.
        tx.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON turso_pages BEGIN SELECT RAISE(ROLLBACK, 'full'); END",
        )?;
        let result = write(&tx, |db| {
            // Exceed Turso's default 1000-frame threshold.
            let vector = crate::vector::f32_blob(&[0.5; 8192]);
            insert(db, (2..=1031).map(|id| Ok((id, vector.clone()))))
        });
        assert!(result.is_err());
        assert!(tx.is_autocommit());
        assert_eq!(pages(&tx)?, before);
        Ok(())
    }

    #[test]
    fn failed_page_write_cannot_publish_membership() -> Result<()> {
        let p = std::env::temp_dir().join(format!("keen-page-error-{}.sqlite", std::process::id()));
        let conn = crate::schema::test_vector_db(&p, 8, "int8")?;
        let v = crate::vector::f32_blob(&[1.; 8]);
        crate::vector::put(&conn, 1, &v, 8, "int8")?;
        let saved = crate::vector::read_blob(&conn, 1)?;
        for (table, reason) in [
            ("turso_pages", "IGNORE"),
            ("turso_pages", "ABORT, 'rejected'"),
            ("vec", "IGNORE"),
        ] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER reject_page BEFORE INSERT ON {table} BEGIN SELECT RAISE({reason}); END;"
            ))?;
            assert!(crate::vector::put(&conn, 2, &v, 8, "int8").is_err());
            assert_eq!(crate::vector::count_vectors(&conn)?, 1);
            assert_eq!(crate::vector::read_blob(&conn, 1)?, saved);
            assert_eq!(get(&conn, 2)?, None);
            conn.execute_batch("DROP TRIGGER reject_page")?;
        }
        drop(conn);
        std::fs::remove_file(p)?;
        Ok(())
    }
}
