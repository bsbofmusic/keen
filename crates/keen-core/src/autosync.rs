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
use crate::diaglog::{self, LogEvent};
use crate::provider::Embedder;
use crate::scan::ScanOptions;
use crate::schema::{check_profile, get_meta, open_ro, profile_hash};
use crate::switches::Switches;
use crate::writer::{
    file_mtime_size, index_collection_with_prescan_opts, load_failed_docs, load_pending_embed,
    EmbedPass, IndexPlan, Prescan, ScannedMeta, FORMAT_REV,
};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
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

#[derive(Debug, Clone, Default)]
pub(crate) struct AutoSyncReport {
    pub notes: Vec<String>,
    pub elapsed_ms: u64,
    #[allow(dead_code)]
    pub had_anomaly: bool,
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
    sync_collections_detailed(cfg, index_dir, names, sw, embedder).notes
}

pub(crate) fn sync_collections_detailed(
    cfg: &Config,
    index_dir: &Path,
    names: &[String],
    sw: &Switches,
    embedder: Option<&Embedder>,
) -> AutoSyncReport {
    let mut out = AutoSyncReport::default();
    if !sw.auto_sync || names.is_empty() {
        return out;
    }

    let sync_started = Instant::now();
    let budget_ms = cfg.search.auto_sync_budget_ms;
    let deadline = sync_started + Duration::from_millis(budget_ms);
    let cooldown_ms = u128::from(cfg.search.auto_sync_cooldown_secs).saturating_mul(1000);
    let mut lags: Vec<LagInfo> = Vec::new();

    for name in names {
        let Some(collection) = cfg.collection(name) else {
            continue;
        };
        let coll_started = Instant::now();
        let outcome = sync_one(
            cfg,
            index_dir,
            collection,
            sw,
            embedder,
            cooldown_ms,
            budget_ms,
            deadline,
        );
        let coll_elapsed_ms = coll_started.elapsed().as_millis() as u64;

        match outcome {
            Ok(Outcome::Skipped | Outcome::Cooldown | Outcome::Clean) => {}
            Ok(Outcome::BackedOff { phase }) => {
                out.notes.push(format!("auto_sync:partial:{name}"));
                lags.push(LagInfo {
                    name: name.clone(),
                    kind: "partial",
                    phase: Some(phase),
                    remaining_est: None,
                    deferred_large_docs: 0,
                    need_reindex: true,
                });
            }
            Ok(Outcome::Locked) => {
                out.notes.push(format!("auto_sync:locked:{name}"));
                diaglog::record(
                    index_dir,
                    LogEvent::new("warn", "auto_sync_locked")
                        .with_collection(name)
                        .with_elapsed_ms(coll_elapsed_ms)
                        .with_budget_ms(budget_ms)
                        .with_detail("sync lock held by concurrent writer"),
                );
                lags.push(LagInfo {
                    name: name.clone(),
                    kind: "locked",
                    phase: None,
                    remaining_est: None,
                    deferred_large_docs: 0,
                    need_reindex: false,
                });
            }
            Ok(Outcome::BudgetDeferred) => {
                out.notes.push(format!("auto_sync:partial:{name}"));
                diaglog::record(
                    index_dir,
                    LogEvent::new("warn", "auto_sync_partial")
                        .with_collection(name)
                        .with_phase("budget_exhausted")
                        .with_elapsed_ms(coll_elapsed_ms)
                        .with_budget_ms(budget_ms)
                        .with_detail("shared auto_sync budget exhausted before collection check"),
                );
                lags.push(LagInfo {
                    name: name.clone(),
                    kind: "partial",
                    phase: Some("budget_exhausted".to_string()),
                    remaining_est: None,
                    deferred_large_docs: 0,
                    need_reindex: true,
                });
            }
            Ok(Outcome::Synced(s)) => {
                push_summary_notes(&mut out.notes, name, &s, false);
                if s.errors > 0 {
                    let detail = s
                        .first_error
                        .clone()
                        .unwrap_or_else(|| format!("{} error(s)", s.errors));
                    diaglog::record(
                        index_dir,
                        LogEvent::new("error", "auto_sync_error")
                            .with_collection(name)
                            .with_elapsed_ms(coll_elapsed_ms)
                            .with_budget_ms(budget_ms)
                            .with_detail(detail),
                    );
                    lags.push(LagInfo {
                        name: name.clone(),
                        kind: "error",
                        phase: None,
                        remaining_est: None,
                        deferred_large_docs: 0,
                        need_reindex: true,
                    });
                }
            }
            Ok(Outcome::Partial(p)) => {
                push_summary_notes(&mut out.notes, name, &p.summary, true);
                let mut ev = LogEvent::new("warn", "auto_sync_partial")
                    .with_collection(name)
                    .with_elapsed_ms(coll_elapsed_ms)
                    .with_budget_ms(budget_ms);
                if let Some(phase) = &p.phase {
                    ev = ev.with_phase(phase);
                }
                if let Some(rem) = p.remaining_est {
                    ev = ev.with_remaining_est(rem);
                }
                if p.deferred_large_docs > 0 {
                    ev = ev.with_detail(format!("deferred_large_docs={}", p.deferred_large_docs));
                }
                diaglog::record(index_dir, ev);
                if p.summary.errors > 0 {
                    let detail = p
                        .summary
                        .first_error
                        .clone()
                        .unwrap_or_else(|| format!("{} error(s)", p.summary.errors));
                    diaglog::record(
                        index_dir,
                        LogEvent::new("error", "auto_sync_error")
                            .with_collection(name)
                            .with_elapsed_ms(coll_elapsed_ms)
                            .with_budget_ms(budget_ms)
                            .with_detail(detail),
                    );
                }
                lags.push(LagInfo {
                    name: name.clone(),
                    kind: "partial",
                    phase: p.phase,
                    remaining_est: p.remaining_est,
                    deferred_large_docs: p.deferred_large_docs,
                    need_reindex: true,
                });
            }
            Err(err) => {
                let detail = format!("{err:#}");
                out.notes.push(format!("auto_sync_unavailable:{name}: {detail}"));
                diaglog::record(
                    index_dir,
                    LogEvent::new("error", "auto_sync_error")
                        .with_collection(name)
                        .with_elapsed_ms(coll_elapsed_ms)
                        .with_budget_ms(budget_ms)
                        .with_detail(detail),
                );
                lags.push(LagInfo {
                    name: name.clone(),
                    kind: "unavailable",
                    phase: None,
                    remaining_est: None,
                    deferred_large_docs: 0,
                    need_reindex: true,
                });
            }
        }
    }

    if !lags.is_empty() {
        out.had_anomaly = true;
        out.notes.push(format_reminder(&lags));
    }
    out.elapsed_ms = sync_started.elapsed().as_millis() as u64;
    out
}

struct LagInfo {
    name: String,
    kind: &'static str,
    phase: Option<String>,
    remaining_est: Option<usize>,
    deferred_large_docs: usize,
    need_reindex: bool,
}

fn format_reminder(lags: &[LagInfo]) -> String {
    let mut parts = Vec::with_capacity(lags.len());
    let mut reindex_names: Vec<&str> = Vec::new();
    for l in lags {
        let mut details = Vec::new();
        if let Some(phase) = &l.phase {
            details.push(format!("phase={phase}"));
        }
        if let Some(rem) = l.remaining_est {
            details.push(format!("remaining~{rem}"));
        }
        if l.deferred_large_docs > 0 {
            details.push(format!("deferred_large={}", l.deferred_large_docs));
        }
        if details.is_empty() {
            parts.push(format!("{} ({})", l.name, l.kind));
        } else {
            parts.push(format!("{} ({}: {})", l.name, l.kind, details.join(", ")));
        }
        if l.need_reindex && !reindex_names.contains(&l.name.as_str()) {
            reindex_names.push(&l.name);
        }
    }
    let action = if reindex_names.len() == 1 {
        format!("run: keen index --collection {}", reindex_names[0])
    } else if reindex_names.len() > 1 {
        format!("run: keen index --collections {}", reindex_names.join(","))
    } else {
        "retry search once active index completes".to_string()
    };
    format!(
        "auto_sync_reminder: search results returned immediately from current index; lagging: {}; {}",
        parts.join("; "),
        action
    )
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

#[derive(Default)]
struct PartialInfo {
    summary: SyncSummary,
    phase: Option<String>,
    remaining_est: Option<usize>,
    deferred_large_docs: usize,
}

enum Outcome {
    /// Unbuilt DB, missing vault root, corrupt DB, or profile mismatch: let
    /// `Engine::search` report the standard diagnostic without touching disk.
    Skipped,
    /// Within `auto_sync_cooldown_secs` of the last completed sync.
    Cooldown,
    /// Within cooldown backoff after a zero-progress partial stop.
    BackedOff { phase: String },
    /// Another sync currently holds the non-blocking lock.
    Locked,
    /// Shared budget expired before opening DB or locking.
    BudgetDeferred,
    /// Scanned read-only and confirmed zero pending changes.
    Clean,
    /// Synced changes and completed within budget.
    Synced(SyncSummary),
    /// Hit `auto_sync_budget_ms` or deferred large docs before finishing all
    /// deltas; cooldown left unstamped so the next query or `keen index`
    /// handles the remainder.
    Partial(PartialInfo),
}

enum SyncStamp {
    Clean(u128),
    Backoff { ts_ms: u128, phase: String },
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn parse_stamp(text: &str) -> Option<SyncStamp> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("backoff:") {
        let (ts_str, phase) = rest.split_once(':')?;
        let ts_ms = ts_str.parse::<u128>().ok()?;
        return Some(SyncStamp::Backoff {
            ts_ms,
            phase: phase.to_string(),
        });
    }
    trimmed.parse::<u128>().ok().map(SyncStamp::Clean)
}

fn read_sync_stamp_from_path(path: &Path) -> Option<SyncStamp> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_stamp(&text)
}

fn read_sync_stamp_from_file(file: &mut File) -> Option<SyncStamp> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    parse_stamp(&text)
}

#[cfg(test)]
fn read_stamp_from_path(path: &Path) -> Option<u128> {
    match read_sync_stamp_from_path(path) {
        Some(SyncStamp::Clean(ts)) => Some(ts),
        _ => None,
    }
}

fn write_stamp(file: &mut File, ts_ms: u128) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    write!(file, "{ts_ms}")?;
    file.flush()?;
    Ok(())
}

fn write_backoff_stamp(file: &mut File, ts_ms: u128, phase: &str) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    write!(file, "backoff:{ts_ms}:{phase}")?;
    file.flush()?;
    Ok(())
}

pub(crate) fn clear_backoff_stamp(file: &mut File, clear_embed_deferred: bool) {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return;
    }
    if let Some(SyncStamp::Backoff { phase, .. }) = parse_stamp(&text) {
        if clear_embed_deferred || phase != "embed_deferred" {
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.set_len(0);
            let _ = file.flush();
        }
    }
}

fn in_cooldown(last_ms: Option<u128>, now_ms: u128, cooldown_ms: u128) -> bool {
    cooldown_ms > 0 && last_ms.is_some_and(|t| t <= now_ms && (now_ms - t) < cooldown_ms)
}

fn sync_one(
    cfg: &Config,
    index_dir: &Path,
    c: &Collection,
    sw: &Switches,
    embedder: Option<&Embedder>,
    cooldown_ms: u128,
    budget_ms: u64,
    deadline: Instant,
) -> Result<Outcome> {
    let db = index_dir.join("collections").join(format!("{}.sqlite", c.name));
    let vault = Path::new(&c.path);
    // 1. Only catch up already-built collections whose vault root is mounted.
    if !db.exists() || !vault.is_dir() {
        return Ok(Outcome::Skipped);
    }

    let want_embed = sw.vectors && c.embed && embedder.is_some();

    // 2. Check cooldown before taking any lock or touching SQLite.
    let lpath = lock_path(index_dir, &c.name);
    let now = now_millis();
    match read_sync_stamp_from_path(&lpath) {
        Some(SyncStamp::Clean(ts)) if in_cooldown(Some(ts), now, cooldown_ms) => {
            return Ok(Outcome::Cooldown);
        }
        Some(SyncStamp::Backoff { ts_ms, phase })
            if in_cooldown(Some(ts_ms), now, cooldown_ms)
                && !(want_embed && phase == "embed_deferred") =>
        {
            return Ok(Outcome::BackedOff { phase });
        }
        _ => {}
    }

    // 3. Check shared budget before opening DB, locking, or walking.
    if Instant::now() >= deadline {
        return Ok(Outcome::BudgetDeferred);
    }

    let mut lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lpath)
        .with_context(|| format!("open sync lock {}", lpath.display()))?;

    // 4. Non-blocking advisory lock.
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Outcome::Locked),
        Err(TryLockError::Error(e)) => {
            return Err(anyhow::Error::from(e))
                .with_context(|| format!("lock {}", lpath.display()));
        }
    }

    // 5. Re-check cooldown after acquiring the lock in case a sibling caller
    // just finished syncing while we raced.
    let now = now_millis();
    match read_sync_stamp_from_file(&mut lock_file) {
        Some(SyncStamp::Clean(ts)) if in_cooldown(Some(ts), now, cooldown_ms) => {
            return Ok(Outcome::Cooldown);
        }
        Some(SyncStamp::Backoff { ts_ms, phase })
            if in_cooldown(Some(ts_ms), now, cooldown_ms)
                && !(want_embed && phase == "embed_deferred") =>
        {
            return Ok(Outcome::BackedOff { phase });
        }
        _ => {}
    }

    // 6. Re-check budget after acquiring the lock.
    if Instant::now() >= deadline {
        return Ok(Outcome::BudgetDeferred);
    }

    let (provider_id, model_id) = if cfg.vectors_enabled() {
        ("openai-compatible", cfg.provider.model.as_str())
    } else {
        ("none", "")
    };

    // 7. Single-pass read-only prescan + diff.
    let (dims, prescan) = {
        let Ok(ro) = open_ro(&db) else {
            return Ok(Outcome::Skipped);
        };
        match prescan_collection(cfg, c, &ro, vault, provider_id, model_id, want_embed, deadline)? {
            PrescanOutcome::Skipped => return Ok(Outcome::Skipped),
            PrescanOutcome::Clean => {
                write_stamp(&mut lock_file, now_millis())?;
                return Ok(Outcome::Clean);
            }
            PrescanOutcome::BudgetExpired { phase, remaining_est } => {
                if budget_ms > 0 && cooldown_ms > 0 {
                    let _ = write_backoff_stamp(&mut lock_file, now_millis(), phase);
                }
                return Ok(Outcome::Partial(PartialInfo {
                    summary: SyncSummary::default(),
                    phase: Some(phase.to_string()),
                    remaining_est,
                    deferred_large_docs: 0,
                }));
            }
            PrescanOutcome::EmbedDeferred { count } => {
                if budget_ms > 0 && cooldown_ms > 0 {
                    let _ = write_backoff_stamp(&mut lock_file, now_millis(), "embed_deferred");
                }
                return Ok(Outcome::Partial(PartialInfo {
                    summary: SyncSummary::default(),
                    phase: Some("embed_deferred".to_string()),
                    remaining_est: Some(count),
                    deferred_large_docs: 0,
                }));
            }
            PrescanOutcome::Ready { dims, prescan } => (dims, prescan),
        }
    };

    if Instant::now() >= deadline {
        let rem = prescan.pending_work_count();
        if budget_ms > 0 && cooldown_ms > 0 {
            let _ = write_backoff_stamp(&mut lock_file, now_millis(), "diff");
        }
        return Ok(Outcome::Partial(PartialInfo {
            summary: SyncSummary::default(),
            phase: Some("diff".to_string()),
            remaining_est: Some(rem),
            deferred_large_docs: 0,
        }));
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

    let report = index_collection_with_prescan_opts(
        &plan,
        prescan,
        Some(deadline),
        cfg.vectors_enabled() && c.embed,
    )?;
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
        if budget_ms > 0
            && cooldown_ms > 0
            && report.indexed == 0
            && report.updated == 0
            && report.removed == 0
            && report.embedded == 0
            && report.mtime_refreshed == 0
        {
            if let Some(phase) = report.stop_phase.as_deref() {
                if matches!(
                    phase,
                    "scan" | "diff" | "large_doc" | "embed_deferred" | "open_rw" | "prepare"
                ) {
                    let _ = write_backoff_stamp(&mut lock_file, now_millis(), phase);
                }
            }
        }
        Ok(Outcome::Partial(PartialInfo {
            summary,
            phase: report.stop_phase,
            remaining_est: Some(report.remaining_est),
            deferred_large_docs: report.deferred_large_docs,
        }))
    } else {
        write_stamp(&mut lock_file, now_millis())?;
        Ok(Outcome::Synced(summary))
    }
}

fn resolve_dims(cfg: &Config, c: &Collection, ro: &rusqlite::Connection) -> Option<usize> {
    if !c.embed {
        return get_meta(ro, "dims")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&d| d > 0)
            .or_else(|| {
                let configured = cfg.dims_for(c);
                (configured > 0).then_some(configured)
            })
            .or(Some(PLACEHOLDER_DIMS));
    }
    let configured = cfg.dims_for(c);
    if configured > 0 {
        return Some(configured);
    }
    if cfg.vectors_enabled() {
        return None;
    }
    get_meta(ro, "dims")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&d| d > 0)
        .or(Some(PLACEHOLDER_DIMS))
}

enum PrescanOutcome {
    Skipped,
    Clean,
    BudgetExpired {
        phase: &'static str,
        remaining_est: Option<usize>,
    },
    EmbedDeferred {
        count: usize,
    },
    Ready {
        dims: usize,
        prescan: Prescan,
    },
}

/// Single-pass read-only scan, stat, and diff against `docs`.
///
/// Deliberately does *not* fire solely for a pre-existing `--no-embed` vector
/// backlog when no file changed: a collection explicitly built without vectors
/// must not trigger surprise provider spend on idle searches.
fn prescan_collection(
    cfg: &Config,
    c: &Collection,
    ro: &rusqlite::Connection,
    vault: &Path,
    provider_id: &str,
    model_id: &str,
    want_embed: bool,
    deadline: Instant,
) -> Result<PrescanOutcome> {
    let Some(dims) = resolve_dims(cfg, c, ro) else {
        return Ok(PrescanOutcome::Skipped);
    };
    let want_profile = profile_hash(provider_id, model_id, dims, &c.quantization);
    if check_profile(ro, &want_profile).is_err() {
        return Ok(PrescanOutcome::Skipped);
    }

    let format_changed = get_meta(ro, "format_rev").as_deref() != Some(FORMAT_REV);
    let links_stale =
        get_meta(ro, crate::backlink::LINKS_META).as_deref() != Some(crate::backlink::LINKS_REV);
    let remaining_retry = load_failed_docs(ro);
    let raw_pending_embed = load_pending_embed(ro);

    let mut known: HashMap<String, (String, i64, i64)> = HashMap::new();
    {
        let mut stmt =
            ro.prepare("SELECT path, doc_hash, mtime, size FROM docs WHERE active = 1")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for (row_idx, row) in rows.enumerate() {
            if row_idx % 256 == 0 && Instant::now() >= deadline {
                return Ok(PrescanOutcome::BudgetExpired {
                    phase: "diff",
                    remaining_est: None,
                });
            }
            let (p, h, m, s) = row?;
            known.insert(p, (h, m, s));
        }
    }

    if Instant::now() >= deadline {
        return Ok(PrescanOutcome::BudgetExpired {
            phase: "diff",
            remaining_est: None,
        });
    }

    // Use `scan_report_budgeted` rather than `scan` so scan warnings never
    // print to stderr during a query or MCP stdio session, and so large trees
    // stop cleanly on budget expiry without treating truncation as deletions.
    let scan_rep =
        crate::scan::scan_report_budgeted(vault, &ScanOptions::for_collection(c), Some(deadline));
    if scan_rep.truncated {
        return Ok(PrescanOutcome::BudgetExpired {
            phase: "scan",
            remaining_est: None,
        });
    }

    let total_files = scan_rep.files.len();
    let mut seen: HashSet<String> = HashSet::with_capacity(total_files);
    let mut priority_docs: Vec<ScannedMeta> = Vec::new();
    let mut mtime_only_docs: Vec<ScannedMeta> = Vec::new();
    let mut stat_errors: Vec<(String, String)> = Vec::new();
    let mut unchanged = 0usize;

    for (idx, f) in scan_rep.files.into_iter().enumerate() {
        if idx % 64 == 0 && Instant::now() >= deadline {
            return Ok(PrescanOutcome::BudgetExpired {
                phase: "diff",
                remaining_est: Some(total_files.saturating_sub(idx)),
            });
        }
        seen.insert(f.rel.clone());
        let meta = match std::fs::metadata(&f.abs) {
            Ok(m) => m,
            Err(e) => {
                stat_errors.push((f.rel, format!("stat: {e}")));
                continue;
            }
        };
        let (mtime, size) = file_mtime_size(&meta);
        let must_retry = remaining_retry.contains(&f.rel);
        if let Some((_, kmtime, ksize)) = known.get(&f.rel) {
            if !must_retry && !format_changed {
                if *kmtime == mtime && *ksize == size {
                    unchanged += 1;
                } else if *ksize == size {
                    mtime_only_docs.push(ScannedMeta {
                        abs: f.abs,
                        rel: f.rel,
                        mtime,
                        size,
                    });
                } else {
                    priority_docs.push(ScannedMeta {
                        abs: f.abs,
                        rel: f.rel,
                        mtime,
                        size,
                    });
                }
            } else {
                priority_docs.push(ScannedMeta {
                    abs: f.abs,
                    rel: f.rel,
                    mtime,
                    size,
                });
            }
        } else {
            priority_docs.push(ScannedMeta {
                abs: f.abs,
                rel: f.rel,
                mtime,
                size,
            });
        }
    }
    priority_docs.sort_by(|a, b| a.size.cmp(&b.size).then_with(|| a.rel.cmp(&b.rel)));

    let mut vanished: Vec<String> = known
        .keys()
        .filter(|p| !seen.contains(*p))
        .cloned()
        .collect();
    vanished.sort();

    let mut pending_seen = HashSet::new();
    let pending_embed: Vec<String> = raw_pending_embed
        .into_iter()
        .filter(|p| seen.contains(p) && pending_seen.insert(p.clone()))
        .collect();

    if priority_docs.is_empty()
        && mtime_only_docs.is_empty()
        && vanished.is_empty()
        && stat_errors.is_empty()
        && remaining_retry.is_empty()
        && !format_changed
        && !links_stale
    {
        if pending_embed.is_empty() {
            return Ok(PrescanOutcome::Clean);
        }
        if !want_embed {
            return Ok(PrescanOutcome::EmbedDeferred {
                count: pending_embed.len(),
            });
        }
    }

    Ok(PrescanOutcome::Ready {
        dims,
        prescan: Prescan {
            scanned: total_files,
            known,
            remaining_retry,
            seen,
            priority_docs,
            mtime_only_docs,
            vanished,
            stat_errors,
            ignored: Vec::new(),
            pending_embed,
            unchanged,
            format_changed,
        },
    })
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

    #[test]
    fn auto_sync_multi_collection_budget_timeout_emits_reminder_and_diaglog() {
        let root = std::env::temp_dir().join(format!("keen-autosync-multi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let va = root.join("va");
        let vb = root.join("vb");
        fs::create_dir_all(&va).unwrap();
        fs::create_dir_all(&vb).unwrap();
        fs::write(va.join("a.md"), "# Alpha\n\ncommon term here\n").unwrap();
        fs::write(vb.join("b.md"), "# Beta\n\ncommon term here\n").unwrap();
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();

        for (name, vault) in [("a", &va), ("b", &vb)] {
            index_collection(&IndexPlan {
                vault_root: vault,
                db_path: &idx.join("collections").join(format!("{name}.sqlite")),
                collection: name,
                scan: ScanOptions::default(),
                chunk: ChunkOptions::default(),
                dims: 8,
                quant: "int8",
                provider_id: "none",
                model_id: "",
                embed: None,
            })
            .unwrap();
        }
        fs::write(va.join("a2.md"), "# Alpha Two\n\nnew alpha\n").unwrap();
        fs::write(vb.join("b2.md"), "# Beta Two\n\nnew beta\n").unwrap();

        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"none\"\n[search]\nauto_sync_budget_ms = 0\n\
             [[collections]]\nname = \"a\"\npath = \"{}\"\ninclude_by_default = true\n\
             [[collections]]\nname = \"b\"\npath = \"{}\"\ninclude_by_default = true\n",
            va.display(),
            vb.display()
        ))
        .unwrap();

        let resp = Engine::new(&cfg, idx.clone())
            .search(&SearchRequest {
                collections: vec!["a".into(), "b".into()],
                ..ask("common")
            })
            .unwrap();
        assert_eq!(resp.hits.len(), 2);
        assert!(resp.notes.iter().any(|n| n == "auto_sync:partial:a"), "{:?}", resp.notes);
        assert!(resp.notes.iter().any(|n| n == "auto_sync:partial:b"), "{:?}", resp.notes);
        let reminders: Vec<&String> = resp
            .notes
            .iter()
            .filter(|n| n.starts_with("auto_sync_reminder:"))
            .collect();
        assert_eq!(reminders.len(), 1, "expected one consolidated reminder: {:?}", resp.notes);
        assert!(reminders[0].contains("keen index --collections a,b"), "{}", reminders[0]);
        assert!(!lock_path(&idx, "a").exists() || fs::read_to_string(lock_path(&idx, "a")).unwrap_or_default().is_empty());

        let summary = crate::diaglog::summarize(&idx, &["a".into(), "b".into()]);
        assert_eq!(summary.counts_24h.auto_sync_partial, 2);
        assert_eq!(summary.lagging_collections.len(), 2);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_mtime_storm_and_large_doc_deferral_end_to_end() {
        let (root, vault, idx, cfg) = setup("storm-e2e", "auto_sync_cooldown_secs = 60\n");
        // Seed 110 notes + 1 large note (>512 offline chunks under default ChunkOptions).
        for i in 0..110 {
            fs::write(vault.join(format!("notes/s{i:03}.md")), format!("# S{i}\n\nsteady line {i:03}\n")).unwrap();
        }
        let para_pad = "word ".repeat(65);
        let big_body: String = (0..550)
            .map(|i| format!("## Sec {i}\n\nparagraph {i} {para_pad}\n\n"))
            .collect();
        fs::write(vault.join("notes/big.md"), big_body).unwrap();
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

        // Trigger mtime storm on all 110 notes, same-size edit on s000, new small note, and big note edit.
        {
            let conn = crate::schema::open_rw(&db, 8, "int8").unwrap();
            conn.execute("UPDATE docs SET mtime = mtime - 50", []).unwrap();
        }
        fs::write(vault.join("notes/s000.md"), "# S0\n\nEDITED line 000\n").unwrap();
        fs::write(vault.join("notes/tiny_new.md"), "# Tiny\n\nspecial zircon token\n").unwrap();
        fs::write(
            vault.join("notes/big.md"),
            (0..550)
                .map(|i| format!("## NewSec {i}\n\nupdated {i} {para_pad}\n\n"))
                .collect::<String>(),
        )
        .unwrap();

        let resp = Engine::new(&cfg, idx.clone()).search(&ask("zircon")).unwrap();
        assert_eq!(resp.hits.first().map(|h| h.path.as_str()), Some("notes/tiny_new.md"), "{resp:#?}");
        assert!(resp.notes.iter().any(|n| n == "auto_sync:partial:wiki"), "{:?}", resp.notes);
        assert!(
            resp.notes
                .iter()
                .any(|n| n.starts_with("auto_sync_reminder:") && n.contains("deferred_large=1")),
            "{:?}",
            resp.notes
        );
        // .sync must NOT be stamped on partial deferral.
        assert!(read_stamp_from_path(&lock_path(&idx, "wiki")).is_none());

        let summary = crate::diaglog::summarize(&idx, &["wiki".into()]);
        assert_eq!(summary.lagging_collections.len(), 1);
        assert_eq!(summary.lagging_collections[0].phase.as_deref(), Some("large_doc"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_resumes_partial_embed_backlog_across_searches() {
        use std::io::BufRead;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let fail_after_first = Arc::new(AtomicBool::new(false));
        let ok_count = Arc::new(AtomicUsize::new(0));

        let seen = log.clone();
        let fail_flag = fail_after_first.clone();
        let ok_ctr = ok_count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.trim().to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let texts: Vec<String> = req["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t.as_str().unwrap().to_string())
                    .collect();
                if fail_flag.load(Ordering::SeqCst) && ok_ctr.fetch_add(1, Ordering::SeqCst) >= 1 {
                    let msg = "simulated upstream 500";
                    let _ = write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        msg.len(),
                        msg
                    );
                    continue;
                }
                seen.lock().unwrap().extend(texts.iter().cloned());
                let data: Vec<serde_json::Value> = texts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        serde_json::json!({ "index": i, "embedding": crate::testutil::fake_vector(t) })
                    })
                    .collect();
                let out = serde_json::json!({ "data": data }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    out.len(),
                    out
                );
            }
        });

        let root = std::env::temp_dir().join(format!("keen-autosync-f1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("seed.md"),
            "# Seed\n\nInitial seed note with enough text to form a real chunk cleanly.\n",
        )
        .unwrap();
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();

        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"stub-m\"\nnative_dims = 8\nbatch_size = 1\n\
             [search]\nauto_sync_cooldown_secs = 60\nauto_sync_budget_ms = 5000\n\
             [[collections]]\nname = \"wiki\"\npath = \"{}\"\ninclude_by_default = true\n",
            vault.display()
        ))
        .unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let db = idx.join("collections/wiki.sqlite");
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                dims: 8,
                quant: "int8",
                concurrency: 1,
                max_pending: 0,
            }),
        })
        .unwrap();

        for i in 1..=4 {
            fs::write(
                vault.join(format!("p{i}.md")),
                format!(
                    "# Pending {i}\n\nUnique pending document number {i} with plenty of searchable content for chunking.\n"
                ),
            )
            .unwrap();
        }

        // First search: p1 embeds, then 3 consecutive 500s trip the circuit breaker.
        log.lock().unwrap().clear();
        ok_count.store(0, Ordering::SeqCst);
        fail_after_first.store(true, Ordering::SeqCst);
        let _ = Engine::new(&cfg, idx.clone()).search(&ask("Seed")).unwrap();

        assert!(
            read_stamp_from_path(&lock_path(&idx, "wiki")).is_none(),
            ".sync must NOT be stamped clean when embed backlog remains"
        );
        let pending = {
            let ro = open_ro(&db).unwrap();
            load_pending_embed(&ro)
        };
        assert_eq!(pending, vec!["p2.md", "p3.md", "p4.md"], "{pending:?}");

        // Second search with healthy server: embeds ONLY p2, p3, p4 (never re-embeds p1 or seed).
        fail_after_first.store(false, Ordering::SeqCst);
        log.lock().unwrap().clear();
        let resumed = Engine::new(&cfg, idx.clone()).search(&ask("Unique pending document number 4")).unwrap();
        assert_eq!(
            resumed.hits.first().map(|h| h.path.as_str()),
            Some("p4.md"),
            "{resumed:#?}"
        );
        let sent = log.lock().unwrap().clone();
        assert!(sent.iter().any(|t| t.contains("number 2")), "{sent:?}");
        assert!(sent.iter().any(|t| t.contains("number 3")), "{sent:?}");
        assert!(sent.iter().any(|t| t.contains("number 4")), "{sent:?}");
        assert!(
            !sent.iter().any(|t| t.contains("number 1") || t.contains("Initial seed")),
            "already-embedded docs must not be re-embedded: {sent:?}"
        );
        assert!(
            read_stamp_from_path(&lock_path(&idx, "wiki")).is_some(),
            ".sync must be stamped clean once backlog finishes"
        );
        let ro = open_ro(&db).unwrap();
        assert!(load_pending_embed(&ro).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_lexical_mode_defers_embedding_and_resumes_on_hybrid() {
        let (url, log) = crate::testutil::start_stub();
        let root = std::env::temp_dir().join(format!("keen-autosync-f2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("seed.md"),
            "# Seed\n\nInitial seed note with enough text to form a real chunk cleanly.\n",
        )
        .unwrap();
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();

        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"stub-m\"\nnative_dims = 8\nbatch_size = 4\n\
             [search]\nauto_sync_cooldown_secs = 60\nauto_sync_budget_ms = 5000\n\
             [[collections]]\nname = \"wiki\"\npath = \"{}\"\ninclude_by_default = true\n",
            vault.display()
        ))
        .unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let db = idx.join("collections/wiki.sqlite");
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                dims: 8,
                quant: "int8",
                concurrency: 1,
                max_pending: 0,
            }),
        })
        .unwrap();

        fs::write(
            vault.join("fresh_lex.md"),
            "# Lexical\n\nSpecial quartz keyword inserted while user searches in lexical mode.\n",
        )
        .unwrap();
        log.lock().unwrap().clear();

        let mut lex_req = ask("quartz");
        lex_req.mode = crate::switches::Mode::Lexical;
        let lex_resp = Engine::new(&cfg, idx.clone()).search(&lex_req).unwrap();
        assert_eq!(
            lex_resp.hits.first().map(|h| h.path.as_str()),
            Some("fresh_lex.md"),
            "{lex_resp:#?}"
        );
        assert!(log.lock().unwrap().is_empty(), "lexical mode must send 0 HTTP requests");
        assert!(read_stamp_from_path(&lock_path(&idx, "wiki")).is_none());
        {
            let ro = open_ro(&db).unwrap();
            assert_eq!(load_pending_embed(&ro), vec!["fresh_lex.md"]);
        }

        // Second lexical search records an embed_deferred backoff stamp while keeping 0 HTTP calls.
        let lex_resp2 = Engine::new(&cfg, idx.clone()).search(&lex_req).unwrap();
        assert!(lex_resp2.notes.iter().any(|n| n == "auto_sync:partial:wiki"), "{:?}", lex_resp2.notes);
        assert!(log.lock().unwrap().is_empty(), "second lexical mode must send 0 HTTP requests");
        let stamp_after_lex2 = fs::read_to_string(lock_path(&idx, "wiki")).unwrap_or_default();
        assert!(
            stamp_after_lex2.contains(":embed_deferred"),
            "expected embed_deferred backoff stamp, got {stamp_after_lex2:?}"
        );

        // Next hybrid search bypasses embed_deferred backoff, embeds fresh_lex.md, and stamps .sync clean.
        let hyb_resp = Engine::new(&cfg, idx.clone()).search(&ask("quartz")).unwrap();
        assert_eq!(
            hyb_resp.hits.first().map(|h| h.path.as_str()),
            Some("fresh_lex.md"),
            "{hyb_resp:#?}"
        );
        let sent = log.lock().unwrap().clone();
        assert!(sent.iter().any(|t| t.contains("Special quartz keyword")), "{sent:?}");
        assert!(read_stamp_from_path(&lock_path(&idx, "wiki")).is_some());
        let ro = open_ro(&db).unwrap();
        assert!(load_pending_embed(&ro).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_zero_progress_partial_sets_backoff_and_manual_index_clears_it() {
        let (root, vault, idx, cfg) = setup("backoff-f5", "auto_sync_cooldown_secs = 60\nauto_sync_budget_ms = 3000\n");
        let para_pad = "word ".repeat(65);
        let big_body: String = (0..550)
            .map(|i| format!("## Sec {i}\n\nparagraph {i} {para_pad}\n\n"))
            .collect();
        fs::write(vault.join("notes/big.md"), &big_body).unwrap();
        let db = idx.join("collections/wiki.sqlite");
        let plan = IndexPlan {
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
        };
        index_collection(&plan).unwrap();

        // Only big.md changes (by size), yielding a zero-progress large_doc partial stop.
        fs::write(vault.join("notes/big.md"), format!("{big_body}\n## Tail\n\nextra line\n")).unwrap();
        let first = Engine::new(&cfg, idx.clone()).search(&ask("复利")).unwrap();
        assert!(first.notes.iter().any(|n| n == "auto_sync:partial:wiki"), "{:?}", first.notes);
        assert!(
            first.notes.iter().any(|n| n.starts_with("auto_sync_reminder:")),
            "{:?}",
            first.notes
        );
        let stamp_text = fs::read_to_string(lock_path(&idx, "wiki")).unwrap();
        assert!(stamp_text.starts_with("backoff:"), "expected backoff stamp, got {stamp_text:?}");
        assert!(read_stamp_from_path(&lock_path(&idx, "wiki")).is_none());

        // Inside cooldown, adding a small note does NOT trigger a rescan, yet partial + reminder still emit without extra diaglog spam.
        fs::write(vault.join("notes/inside_backoff.md"), "# Backoff\n\nplatinum token\n").unwrap();
        let second = Engine::new(&cfg, idx.clone()).search(&ask("platinum")).unwrap();
        assert!(second.hits.is_empty(), "backoff must skip rescan during cooldown: {second:#?}");
        assert!(second.notes.iter().any(|n| n == "auto_sync:partial:wiki"), "{:?}", second.notes);
        assert!(
            second.notes.iter().any(|n| n.starts_with("auto_sync_reminder:")),
            "{:?}",
            second.notes
        );
        let summary = crate::diaglog::summarize(&idx, &["wiki".into()]);
        assert_eq!(summary.counts_24h.auto_sync_partial, 1);
        assert_eq!(summary.lagging_collections.len(), 1);

        // Manual full index clears the backoff stamp cleanly.
        index_collection(&plan).unwrap();
        let after_manual = fs::read_to_string(lock_path(&idx, "wiki")).unwrap_or_default();
        assert!(!after_manual.starts_with("backoff:"), "{after_manual:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_sync_ignores_future_dated_sync_timestamp() {
        let (root, vault, idx, cfg) = setup("future-skew", "auto_sync_cooldown_secs = 60\n");
        let future = now_millis() + 3_600_000;
        fs::write(lock_path(&idx, "wiki"), future.to_string()).unwrap();
        fs::write(vault.join("notes/skew.md"), "# Skew\n\ncobalt resonance note\n").unwrap();

        let resp = Engine::new(&cfg, idx.clone()).search(&ask("cobalt")).unwrap();
        assert_eq!(
            resp.hits.first().map(|h| h.path.as_str()),
            Some("notes/skew.md"),
            "{resp:#?}"
        );
        let stamped = read_stamp_from_path(&lock_path(&idx, "wiki")).unwrap();
        assert!(stamped <= now_millis() + 10_000, "expected current stamp, got {stamped}");
        let _ = fs::remove_dir_all(root);
    }
}
