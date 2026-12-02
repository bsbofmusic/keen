//! Throttled pre-query incremental sync (`auto_sync`).
//!
//! Keeps already-built collection indexes fresh on every search without a
//! background daemon, external timer, or spawned child process:
//!
//! 1. **Cooldown gate**: a small sidecar file (`<collection>.sqlite.sync`)
//!    records the Unix millisecond timestamp of the last completed sync. Inside
//!    `auto_sync_cooldown_secs`, searches skip scanning entirely in a few
//!    microseconds.
//! 2. **Non-blocking lock**: when cooldown expires, we attempt an exclusive
//!    non-blocking advisory lock (`File::try_lock`) on the sidecar file. If
//!    another search or sync holds it, we skip immediately rather than stalling
//!    the query.
//! 3. **Read-only fast path**: before opening SQLite read-write, we check
//!    `open_ro`, `profile_hash`, `(mtime, size)` against `ignore` scan results,
//!    format/link revisions, and pending vectors. When nothing changed, zero
//!    SQLite writes occur.
//! 4. **Bounded budget**: when deltas exist, `writer::index_collection_budgeted`
//!    runs in-process up to `auto_sync_budget_ms`. If the budget expires, it
//!    commits what it finished, leaves the cooldown unstamped so the next query
//!    continues chewing through the remainder, and emits `auto_sync:partial:<c>`.
//!
//! Two hard invariants:
//! - Strictly read-only on user vault files (only `.sqlite` and `.sqlite.sync`
//!   under `index_dir` are ever written).
//! - Never writes to `stdout` (or `stderr`) and never spawns a child process,
//!   keeping the MCP `stdio` JSON-RPC channel completely clean.

use crate::chunk::ChunkOptions;
use crate::config::{Collection, Config};
use crate::provider::Embedder;
use crate::scan::ScanOptions;
use crate::schema::{check_profile, get_meta, open_ro, profile_hash};
use crate::switches::Switches;
use crate::writer::{
    file_mtime_size, index_collection_budgeted, load_failed_docs, EmbedPass, IndexPlan, FORMAT_REV,
};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PLACEHOLDER_DIMS: usize = 8;

/// Sidecar lock + cooldown timestamp path for a collection database file.
pub(crate) fn sync_lock_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".sync");
    PathBuf::from(os)
}

/// Path of the per-collection sync lock + cooldown timestamp sidecar.
pub fn lock_path(index_dir: &Path, collection: &str) -> PathBuf {
    sync_lock_path(&index_dir.join("collections").join(format!("{collection}.sqlite")))
}

/// Run throttled pre-query incremental sync across `names` within a single
/// shared `cfg.search.auto_sync_budget_ms` wall-clock budget.
///
/// Never fails the caller's search: any per-collection I/O problem becomes a
/// diagnostic note.
pub fn sync_collections(
    cfg: &Config,
    index_dir: &Path,
    names: &[String],
    sw: &Switches,
    embedder: Option<&Embedder>,
) -> Vec<String> {
    let mut notes = Vec::new();
    if !sw.auto_sync || names.is_empty() {
        return notes;
    }

    let deadline = Instant::now() + Duration::from_millis(cfg.search.auto_sync_budget_ms);
    let cooldown_ms = u128::from(cfg.search.auto_sync_cooldown_secs).saturating_mul(1000);

    for name in names {
        let Some(collection) = cfg.collection(name) else {
            continue;
        };
        match sync_one(cfg, index_dir, collection, sw, embedder, cooldown_ms, deadline) {
            Ok(Outcome::Skipped | Outcome::Cooldown | Outcome::Clean) => {}
            Ok(Outcome::Locked) => {
                notes.push(format!("auto_sync:locked:{name}"));
            }
            Ok(Outcome::Synced(s)) => push_summary_notes(&mut notes, name, &s, false),
            Ok(Outcome::Partial(s)) => push_summary_notes(&mut notes, name, &s, true),
            Err(err) => {
                notes.push(format!("auto_sync_unavailable:{name}: {err:#}"));
            }
        }
    }
    notes
}

fn push_summary_notes(notes: &mut Vec<String>, name: &str, s: &SyncSummary, partial: bool) {
    if s.indexed + s.updated + s.removed + s.embedded > 0 {
        notes.push(format!(
            "auto_sync:{name}:+{}/~{}/-{}/e{}",
            s.indexed, s.updated, s.removed, s.embedded
        ));
    }
    if partial {
        notes.push(format!("auto_sync:partial:{name}"));
    }
    if s.errors > 0 {
        let detail = s
            .first_error
            .clone()
            .unwrap_or_else(|| format!("{} error(s)", s.errors));
        notes.push(format!("auto_sync_error:{name}: {detail}"));
    }
    if let Some(reason) = &s.embed_skipped {
        notes.push(format!("auto_sync_embed_skipped:{name}: {reason}"));
    }
}

#[derive(Default)]
struct SyncSummary {
    indexed: usize,
    updated: usize,
    removed: usize,
    embedded: usize,
    errors: usize,
    first_error: Option<String>,
    embed_skipped: Option<String>,
}

enum Outcome {
    /// Unbuilt DB, missing vault root, corrupt DB, or profile mismatch: let
    /// `Engine::search` report the standard diagnostic without touching disk.
    Skipped,
    /// Within `auto_sync_cooldown_secs` of the last completed sync.
    Cooldown,
    /// Another sync currently holds the non-blocking lock.
    Locked,
    /// Scanned read-only and confirmed zero pending changes.
    Clean,
    /// Synced changes and completed within budget.
    Synced(SyncSummary),
    /// Hit `auto_sync_budget_ms` before finishing all deltas; cooldown left
    /// unstamped so the next query continues where this one stopped.
    Partial(SyncSummary),
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn read_stamp_from_path(path: &Path) -> Option<u128> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<u128>().ok()
}

fn read_stamp_from_file(file: &mut File) -> Option<u128> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    text.trim().parse::<u128>().ok()
}

fn write_stamp(file: &mut File, ts_ms: u128) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    write!(file, "{ts_ms}")?;
    file.flush()?;
    Ok(())
}

fn in_cooldown(last_ms: Option<u128>, now_ms: u128, cooldown_ms: u128) -> bool {
    cooldown_ms > 0 && last_ms.is_some_and(|t| now_ms.saturating_sub(t) < cooldown_ms)
}

fn sync_one(
    cfg: &Config,
    index_dir: &Path,
    c: &Collection,
    sw: &Switches,
    embedder: Option<&Embedder>,
    cooldown_ms: u128,
    deadline: Instant,
) -> Result<Outcome> {
    let db = index_dir.join("collections").join(format!("{}.sqlite", c.name));
    let vault = Path::new(&c.path);
    // Only catch up already-built collections whose vault root is mounted.
    if !db.exists() || !vault.is_dir() {
        return Ok(Outcome::Skipped);
    }

    let lpath = lock_path(index_dir, &c.name);
    let now = now_millis();
    if in_cooldown(read_stamp_from_path(&lpath), now, cooldown_ms) {
        return Ok(Outcome::Cooldown);
    }

    let mut lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lpath)
        .with_context(|| format!("open sync lock {}", lpath.display()))?;

    match lock_file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Outcome::Locked),
        Err(TryLockError::Error(e)) => {
            return Err(anyhow::Error::from(e))
                .with_context(|| format!("lock {}", lpath.display()));
        }
    }

    // Re-check cooldown after acquiring the lock in case a sibling caller just
    // finished syncing while we raced.
    let now = now_millis();
    if in_cooldown(read_stamp_from_file(&mut lock_file), now, cooldown_ms) {
        return Ok(Outcome::Cooldown);
    }

    let (provider_id, model_id) = if cfg.vectors_enabled() {
        ("openai-compatible", cfg.provider.model.as_str())
    } else {
        ("none", "")
    };
    let want_embed = sw.vectors && c.embed && embedder.is_some();

    // Fast read-only pre-check: avoid opening SQLite read-write when the vault
    // has no deltas, or when the collection is unreadable / profile-mismatched.
    let (dims, needs_write) = {
        let Ok(ro) = open_ro(&db) else {
            return Ok(Outcome::Skipped);
        };
        let dims = resolve_dims(cfg, c, &ro);
        let Some(dims) = dims else {
            return Ok(Outcome::Skipped);
        };
        let want_profile = profile_hash(provider_id, model_id, dims, &c.quantization);
        if check_profile(&ro, &want_profile).is_err() {
            return Ok(Outcome::Skipped);
        }
        let needs = collection_needs_write(&ro, vault, c)?;
        (dims, needs)
    };

    if !needs_write {
        write_stamp(&mut lock_file, now_millis())?;
        return Ok(Outcome::Clean);
    }

    // Deltas exist; if the shared budget is already spent, stop immediately
    // without stamping cooldown so the next search picks them up.
    if Instant::now() >= deadline {
        return Ok(Outcome::Partial(SyncSummary::default()));
    }

    let embed_pass = if want_embed {
        embedder.map(|e| EmbedPass {
            embedder: e,
            dims,
            quant: &c.quantization,
            concurrency: 1,
            max_pending: cfg.index.embed_limit,
        })
    } else {
        None
    };

    let plan = IndexPlan {
        vault_root: vault,
        db_path: &db,
        collection: &c.name,
        scan: ScanOptions::for_collection(c),
        chunk: ChunkOptions::for_collection(c),
        dims,
        quant: &c.quantization,
        provider_id,
        model_id,
        embed: embed_pass,
    };

    let report = index_collection_budgeted(&plan, Some(deadline))?;
    let summary = SyncSummary {
        indexed: report.indexed,
        updated: report.updated,
        removed: report.removed,
        embedded: report.embedded,
        errors: report.errors,
        first_error: report.first_error,
        embed_skipped: report.embed_skipped,
    };
    if report.partial {
        Ok(Outcome::Partial(summary))
    } else {
        write_stamp(&mut lock_file, now_millis())?;
        Ok(Outcome::Synced(summary))
    }
}

fn resolve_dims(cfg: &Config, c: &Collection, ro: &rusqlite::Connection) -> Option<usize> {
    let configured = cfg.dims_for(c);
    if configured > 0 {
        return Some(configured);
    }
    if cfg.vectors_enabled() && c.embed {
        return None;
    }
    get_meta(ro, "dims")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&d| d > 0)
        .or(Some(PLACEHOLDER_DIMS))
}

/// Pure read-only check: does this collection have any vault file delta or
/// pending revision/links work?
///
/// Deliberately does *not* fire solely for a pre-existing `--no-embed` vector
/// backlog when no file changed: a collection explicitly built without vectors
/// must not trigger surprise provider spend on idle searches.
fn collection_needs_write(
    ro: &rusqlite::Connection,
    vault: &Path,
    c: &Collection,
) -> Result<bool> {
    if get_meta(ro, "format_rev").as_deref() != Some(FORMAT_REV) {
        return Ok(true);
    }
    if get_meta(ro, crate::backlink::LINKS_META).as_deref() != Some(crate::backlink::LINKS_REV) {
        return Ok(true);
    }
    if !load_failed_docs(ro).is_empty() {
        return Ok(true);
    }

    // Use `scan_report` rather than `scan` so scan warnings never print to
    // stderr during a query or MCP stdio session.
    let files = crate::scan::scan_report(vault, &ScanOptions::for_collection(c)).files;
    let mut known: HashMap<String, (i64, i64)> = HashMap::new();
    {
        let mut stmt = ro.prepare("SELECT path, mtime, size FROM docs WHERE active = 1")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (p, m, s) = row?;
            known.insert(p, (m, s));
        }
    }

    if files.len() != known.len() {
        return Ok(true);
    }
    for f in &files {
        let Some(&(kmtime, ksize)) = known.get(&f.rel) else {
            return Ok(true);
        };
        let Ok(meta) = std::fs::metadata(&f.abs) else {
            return Ok(true);
        };
        let (mtime, size) = file_mtime_size(&meta);
        if mtime != kmtime || size != ksize {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{Engine, SearchRequest};
    use crate::writer::index_collection;
    use std::fs;

    fn setup(name: &str, extra_search: &str) -> (PathBuf, PathBuf, PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-autosync-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("concepts/hub.md"),
            "# 复利\n\n复利是长期积累的核心机制。\n",
        )
        .unwrap();
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/wiki.sqlite");
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        })
        .unwrap();
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"none\"\n[search]\n{extra_search}\n[[collections]]\nname = \"wiki\"\npath = \"{}\"\ninclude_by_default = true\n",
            vault.display()
        ))
        .unwrap();
        (root, vault, idx, cfg)
    }

    fn ask<'a>(q: &'a str) -> SearchRequest<'a> {
        SearchRequest {
            query: q,
            collections: vec!["wiki".into()],
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
            mode: crate::switches::Mode::Hybrid,
            full_blood: None,
        }
    }

    #[test]
    fn auto_sync_discovers_new_note_and_backlinks_without_manual_index() {
        let (root, vault, idx, cfg) = setup("discover", "");
        // Drop a brand-new note with a wikilink after the initial index build.
        fs::write(
            vault.join("notes/fresh.md"),
            "# 量子护城河\n\n量子护城河笔记直接指向 [[concepts/hub]]。\n",
        )
        .unwrap();

        // Without running `keen index`, search catches up in-process and hits it.
        let engine = Engine::new(&cfg, idx.clone());
        let resp = engine.search(&ask("量子护城河")).unwrap();
        assert_eq!(resp.hits.first().map(|h| h.path.as_str()), Some("notes/fresh.md"), "{resp:#?}");
        assert!(
            resp.notes.iter().any(|n| n.starts_with("auto_sync:wiki:+1/")),
            "expected sync note: {:?}",
            resp.notes
        );

        // Verify the backlink edge was resolved in the same auto_sync pass.
        let ro = open_ro(&idx.join("collections/wiki.sqlite")).unwrap();
        assert_eq!(crate::backlink::count_links(&ro), 1);
        let indeg = crate::backlink::indegrees_for(&ro, ["concepts/hub.md"]);
        assert_eq!(indeg.get("concepts/hub.md"), Some(&1));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_skips_rescan_during_cooldown_window() {
        let (root, vault, idx, mut cfg) = setup("cooldown", "auto_sync_cooldown_secs = 60\n");
        let engine = Engine::new(&cfg, idx.clone());
        // First search runs auto_sync and stamps the cooldown file.
        let first = engine.search(&ask("复利")).unwrap();
        assert!(!first.hits.is_empty());

        // Add a new note while inside the 60s cooldown window.
        fs::write(
            vault.join("notes/later.md"),
            "# 冷却窗口词条\n\n这条笔记在冷却窗口内新增。\n",
        )
        .unwrap();

        // Second search must NOT re-scan during cooldown.
        let during = engine.search(&ask("冷却窗口词条")).unwrap();
        assert!(during.hits.is_empty(), "cooldown must skip rescan: {during:#?}");
        assert!(!during.notes.iter().any(|n| n.starts_with("auto_sync:")), "{:?}", during.notes);

        // Once cooldown is lifted (0s), the very next search picks it up.
        cfg.search.auto_sync_cooldown_secs = 0;
        let after = Engine::new(&cfg, idx).search(&ask("冷却窗口词条")).unwrap();
        assert_eq!(after.hits.first().map(|h| h.path.as_str()), Some("notes/later.md"), "{after:#?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_respects_time_budget_and_emits_partial() {
        let (root, vault, idx, mut cfg) = setup("budget", "auto_sync_budget_ms = 0\nauto_sync_cooldown_secs = 60\n");
        fs::write(vault.join("notes/n1.md"), "# 预算测试一\n\n第一条新增笔记。\n").unwrap();
        fs::write(vault.join("notes/n2.md"), "# 预算测试二\n\n第二条新增笔记。\n").unwrap();

        // 0ms budget stops cleanly, lets the search proceed, and flags partial.
        let partial = Engine::new(&cfg, idx.clone()).search(&ask("复利")).unwrap();
        assert!(!partial.hits.is_empty(), "search itself still succeeds");
        assert!(
            partial.notes.iter().any(|n| n == "auto_sync:partial:wiki"),
            "expected auto_sync:partial note: {:?}",
            partial.notes
        );

        // Cooldown was NOT stamped on partial, so raising the budget lets the
        // very next search immediately finish the backlog.
        cfg.search.auto_sync_budget_ms = 3000;
        let resumed = Engine::new(&cfg, idx).search(&ask("预算测试二")).unwrap();
        assert_eq!(resumed.hits.first().map(|h| h.path.as_str()), Some("notes/n2.md"), "{resumed:#?}");
        assert!(!resumed.notes.iter().any(|n| n.starts_with("auto_sync:partial")), "{:?}", resumed.notes);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_skips_without_blocking_when_lock_is_held() {
        let (root, vault, idx, cfg) = setup("locked", "");
        fs::write(vault.join("notes/blocked.md"), "# 锁跳过词条\n\n锁占用期间新增。\n").unwrap();

        let lpath = lock_path(&idx, "wiki");
        let holder = OpenOptions::new().read(true).write(true).create(true).open(&lpath).unwrap();
        holder.try_lock().unwrap();

        let resp = Engine::new(&cfg, idx).search(&ask("锁跳过词条")).unwrap();
        assert!(
            resp.notes.iter().any(|n| n == "auto_sync:locked:wiki"),
            "held lock must skip without blocking: {:?}",
            resp.notes
        );
        assert!(resp.hits.is_empty(), "skipped sync leaves index untouched");
        drop(holder);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_off_does_not_touch_index() {
        let (root, vault, idx, cfg) = setup("off", "full_blood = false\nauto_sync = false\n");
        let _ = fs::remove_file(lock_path(&idx, "wiki"));
        fs::write(vault.join("notes/unseen.md"), "# 关闭同步词条\n\n关闭时不应入库。\n").unwrap();

        let resp = Engine::new(&cfg, idx.clone()).search(&ask("关闭同步词条")).unwrap();
        assert!(resp.hits.is_empty());
        assert!(!lock_path(&idx, "wiki").exists(), "auto_sync=false must not even create lock file");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_surfaces_document_errors_in_notes() {
        let (root, vault, idx, cfg) = setup("errors", "auto_sync_cooldown_secs = 60\n");
        // Write an invalid UTF-8 markdown file so indexing fails on it while
        // the rest of the collection stays searchable.
        fs::write(vault.join("notes/broken.md"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();

        let resp = Engine::new(&cfg, idx).search(&ask("复利")).unwrap();
        assert!(!resp.hits.is_empty(), "healthy notes remain searchable");
        assert!(
            resp.notes.iter().any(|n| n.starts_with("auto_sync_error:wiki:")),
            "auto_sync must surface document errors instead of swallowing them: {:?}",
            resp.notes
        );
        let _ = fs::remove_dir_all(root);
    }
}
