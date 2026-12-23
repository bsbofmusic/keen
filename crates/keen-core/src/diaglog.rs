//! Bounded, non-blocking JSONL diagnostic log (`<index_dir>/keen.log`).
//!
//! Records structured operational anomalies (`index_refresh_requested`,
//! `index_refresh_running`, `index_refresh_error`, `slow_search`) and full-build
//! completions (`index_complete`) without ever blocking searches or printing to
//! stdout/stderr.
//!
//! Disk footprint is strictly capped by single-backup rotation:
//! - Active log: `keen.log` up to [`MAX_LOG_BYTES`] (1 MiB)
//! - Backup log: `keen.log.1` up to [`MAX_LOG_BYTES`] (1 MiB)
//! - Total ceiling: 2 MiB; per-line ceiling: [`MAX_LINE_BYTES`] (4 KiB)

use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const LOG_FILE: &str = "keen.log";
pub const BACKUP_FILE: &str = "keen.log.1";
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 4096;
pub const TAIL_READ_BYTES: u64 = MAX_LOG_BYTES;
pub const LARGE_WAL_BYTES: u64 = 32 * 1024 * 1024;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RECENT_EVENT_LIMIT: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogEvent {
    pub ts: String,
    pub ts_ms: u64,
    pub level: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl LogEvent {
    pub fn new(level: impl Into<String>, event: impl Into<String>) -> Self {
        let now = chrono::Utc::now();
        let ts = now.to_rfc3339_opts(SecondsFormat::Secs, true);
        let ts_ms = now.timestamp_millis().max(0) as u64;
        Self {
            ts,
            ts_ms,
            level: level.into(),
            event: event.into(),
            collection: None,
            elapsed_ms: None,
            detail: None,
        }
    }

    pub fn with_collection(mut self, collection: impl Into<String>) -> Self {
        self.collection = Some(collection.into());
        self
    }

    pub fn with_elapsed_ms(mut self, elapsed_ms: u64) -> Self {
        self.elapsed_ms = Some(elapsed_ms);
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Counts24h {
    pub index_refresh_requested: usize,
    pub index_refresh_running: usize,
    pub index_refresh_error: usize,
    pub slow_search: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaggingCollection {
    pub name: String,
    pub event: String,
    pub ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LargeWal {
    pub collection: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiagSummary {
    pub log_path: String,
    pub log_bytes: u64,
    pub counts_24h: Counts24h,
    pub lagging_collections: Vec<LaggingCollection>,
    pub large_wals: Vec<LargeWal>,
    pub recent_events: Vec<LogEvent>,
    /// Total bytes actually read from the tail of `keen.log` + `keen.log.1`
    /// (`active_read + backup_read`), never more than [`TAIL_READ_BYTES`].
    #[serde(default)]
    pub tail_bytes_scanned: u64,
    /// True when `log_bytes > tail_bytes_scanned`, i.e. the combined log is
    /// larger than the tail window, so `counts_24h` is only a lower bound.
    #[serde(default)]
    pub counts_24h_truncated: bool,
}

/// Append one structured event to `<index_dir>/keen.log`, rotating to
/// `keen.log.1` when the file exceeds [`MAX_LOG_BYTES`].
///
/// Best-effort: never panics, never returns an error, never writes to stdout or
/// stderr, and never waits for another writer's lock.
pub fn record(index_dir: &Path, event: LogEvent) {
    record_with_cap(index_dir, event, MAX_LOG_BYTES);
}

/// Same as [`record`], with an explicit rotation size cap (used by tests).
pub fn record_with_cap(index_dir: &Path, event: LogEvent, max_bytes: u64) {
    let _ = record_inner(index_dir, event, max_bytes);
}

fn record_inner(index_dir: &Path, event: LogEvent, max_bytes: u64) -> std::io::Result<()> {
    let line = encode_event_line(event)?;
    fs::create_dir_all(index_dir)?;
    let log_path = index_dir.join(LOG_FILE);
    let backup_path = index_dir.join(BACKUP_FILE);

    let line_len = line.len() as u64;
    if line_len > max_bytes {
        return Ok(());
    }
    // Lock before measuring, including on the fresh file. Reopen once if we
    // rotated the log or another writer already moved our handle to the backup.
    for can_rotate in [true, false] {
        let mut file = open_log_append(&log_path)?;
        if file.try_lock().is_err() {
            return Ok(());
        }
        let meta = file.metadata()?;
        if !same_file_identity(&meta, &log_path) {
            continue;
        }
        if meta.len() <= max_bytes - line_len {
            return file.write_all(line.as_bytes());
        }
        if !can_rotate || backup_path.is_symlink() {
            return Ok(());
        }
        fs::rename(&log_path, &backup_path)?;
    }
    Ok(())
}

fn open_log_append(path: &Path) -> std::io::Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to open symlinked log path",
            ));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    // Windows refuses to lock an append-only handle.
    #[cfg(windows)]
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "log path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

#[cfg(unix)]
fn same_file_identity(fmeta: &fs::Metadata, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Ok(pmeta) => {
            !pmeta.file_type().is_symlink()
                && pmeta.dev() == fmeta.dev()
                && pmeta.ino() == fmeta.ino()
        }
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn same_file_identity(_fmeta: &fs::Metadata, path: &Path) -> bool {
    path.exists()
}

fn encode_event_line(mut event: LogEvent) -> std::io::Result<String> {
    let mut s = serde_json::to_string(&event)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if s.len() < MAX_LINE_BYTES {
        s.push('\n');
        return Ok(s);
    }

    if let Some(detail) = event.detail.take() {
        let mut end = detail.len();
        // Leave headroom for JSON escapes and "..." suffix, then refine cleanly
        // at UTF-8 char boundaries.
        while end > 0 {
            let truncated = format!("{}...", floor_char_slice(&detail, end));
            event.detail = Some(truncated);
            s = serde_json::to_string(&event)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if s.len() < MAX_LINE_BYTES {
                s.push('\n');
                return Ok(s);
            }
            let excess = (s.len() + 1).saturating_sub(MAX_LINE_BYTES);
            let next_end = if excess >= end { end / 2 } else { end.saturating_sub(excess.max(1)) };
            if next_end >= end {
                end = end.saturating_sub(1);
            } else {
                end = next_end;
            }
        }
        event.detail = None;
        s = serde_json::to_string(&event)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    }

    if s.len() + 1 > MAX_LINE_BYTES {
        event.collection = event.collection.map(|c| floor_char_slice(&c, 64).to_string());
        s = serde_json::to_string(&event)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    }
    if s.len() + 1 > MAX_LINE_BYTES {
        event.event = floor_char_slice(&event.event, 64).to_string();
        event.level = floor_char_slice(&event.level, 16).to_string();
        event.ts = floor_char_slice(&event.ts, 32).to_string();
        s = serde_json::to_string(&event)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    }
    if s.len() + 1 > MAX_LINE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "diagnostic event exceeds MAX_LINE_BYTES",
        ));
    }
    s.push('\n');
    debug_assert!(s.len() <= MAX_LINE_BYTES);
    Ok(s)
}

fn floor_char_slice(s: &str, max_bytes: usize) -> &str {
    if max_bytes >= s.len() {
        return s;
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

/// Read at most [`TAIL_READ_BYTES`] across `keen.log` and `keen.log.1` and
/// summarize diagnostics for `doctor`.
pub fn summarize(index_dir: &Path, collections: &[String]) -> DiagSummary {
    let log_path = index_dir.join(LOG_FILE);
    let backup_path = index_dir.join(BACKUP_FILE);

    let active_len = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    let backup_len = fs::metadata(&backup_path).map(|m| m.len()).unwrap_or(0);
    let log_bytes = active_len.saturating_add(backup_len);

    let active_read = active_len.min(TAIL_READ_BYTES);
    let backup_budget = TAIL_READ_BYTES.saturating_sub(active_read);
    let backup_read = backup_len.min(backup_budget);
    let tail_bytes_scanned = active_read.saturating_add(backup_read);

    let mut events = Vec::new();
    if backup_budget > 0 && backup_len > 0 {
        events.extend(read_tail_events(&backup_path, backup_budget));
    }
    if active_read > 0 {
        events.extend(read_tail_events(&log_path, active_read));
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let cutoff_ms = now_ms.saturating_sub(DAY_MS);

    let mut counts_24h = Counts24h::default();
    let mut recent_non_complete = Vec::new();
    for ev in &events {
        if ev.ts_ms >= cutoff_ms {
            match ev.event.as_str() {
                "index_refresh_requested" => counts_24h.index_refresh_requested += 1,
                "index_refresh_running" => counts_24h.index_refresh_running += 1,
                "index_refresh_error" => counts_24h.index_refresh_error += 1,
                "slow_search" => counts_24h.slow_search += 1,
                _ => {}
            }
        }
        if ev.event != "index_complete" {
            recent_non_complete.push(ev.clone());
        }
    }
    let recent_start = recent_non_complete.len().saturating_sub(RECENT_EVENT_LIMIT);
    let recent_events = recent_non_complete.split_off(recent_start);

    let mut lagging_collections = Vec::new();
    let mut large_wals = Vec::new();

    for c in collections {
        let mut last_issue: Option<(usize, &LogEvent)> = None;
        let mut last_complete: Option<(usize, &LogEvent)> = None;
        for (idx, ev) in events.iter().enumerate() {
            let mine = ev.collection.as_deref() == Some(c.as_str());
            // A detached child that died before it named a collection still
            // failed every collection it was sent for.
            let applies = mine
                || (ev.event == "index_refresh_error"
                    && (ev.collection.is_none() || ev.collection.as_deref() == Some("all")));
            if !applies {
                continue;
            }
            match ev.event.as_str() {
                "index_refresh_error" => last_issue = Some((idx, ev)),
                "index_complete" if mine => last_complete = Some((idx, ev)),
                _ => {}
            }
        }
        if let Some((issue_idx, issue)) = last_issue {
            let resolved_by_index = last_complete.is_some_and(|(comp_idx, _)| comp_idx > issue_idx);
            let sync_stamp_path = crate::autosync::lock_path(index_dir, c);
            // Only a clean stamp resolves the lag: `running:`, `spawning:` and
            // `backoff:` all say the collection is still not caught up.
            let resolved_by_sync = matches!(
                crate::autosync::stamp_on_disk(&sync_stamp_path),
                Some(crate::autosync::SyncStamp::Clean(ts)) if ts > u128::from(issue.ts_ms)
            );
            if !resolved_by_index && !resolved_by_sync {
                lagging_collections.push(LaggingCollection {
                    name: c.clone(),
                    event: issue.event.clone(),
                    ts: issue.ts.clone(),
                    detail: issue.detail.clone(),
                });
            }
        }

        let wal_path = index_dir
            .join("collections")
            .join(format!("{c}.sqlite-wal"));
        if let Ok(meta) = fs::metadata(&wal_path) {
            if meta.len() > LARGE_WAL_BYTES {
                large_wals.push(LargeWal {
                    collection: c.clone(),
                    bytes: meta.len(),
                });
            }
        }
    }

    // With no collection configured there is nothing to attribute the failure
    // to, so an unresolved anonymous error is reported as `all`.
    if collections.is_empty() {
        let mut last_issue: Option<(usize, &LogEvent)> = None;
        let mut last_complete: Option<usize> = None;
        for (idx, ev) in events.iter().enumerate() {
            match ev.event.as_str() {
                "index_refresh_error" if ev.collection.is_none() => last_issue = Some((idx, ev)),
                "index_complete" => last_complete = Some(idx),
                _ => {}
            }
        }
        if let Some((issue_idx, issue)) = last_issue {
            if !last_complete.is_some_and(|idx| idx > issue_idx) {
                lagging_collections.push(LaggingCollection {
                    name: "all".into(),
                    event: issue.event.clone(),
                    ts: issue.ts.clone(),
                    detail: issue.detail.clone(),
                });
            }
        }
    }

    DiagSummary {
        log_path: log_path.display().to_string(),
        log_bytes,
        counts_24h,
        lagging_collections,
        large_wals,
        recent_events,
        tail_bytes_scanned,
        counts_24h_truncated: log_bytes > tail_bytes_scanned,
    }
}

fn read_tail_events(path: &Path, max_bytes: u64) -> Vec<LogEvent> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    if len == 0 || max_bytes == 0 {
        return Vec::new();
    }
    let offset = len.saturating_sub(max_bytes);
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.take(max_bytes).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let slice = if offset > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &[],
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<LogEvent>(trimmed) {
            out.push(ev);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "keen-diaglog-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn collection_less_error_flags_collections_until_resolved() {
        let dir = tmpdir("collectionless");
        // A detached child that died before it named a collection: one event,
        // no `collection` field at all.
        record(&dir, LogEvent::new("error", "index_refresh_error").with_detail("boom"));
        let names = vec!["wiki".to_string(), "brain".to_string()];

        let named: Vec<String> = summarize(&dir, &names)
            .lagging_collections
            .iter()
            .map(|l| l.name.clone())
            .collect();
        assert_eq!(named, vec!["wiki", "brain"]);

        // With nothing configured there is nothing to attribute it to.
        let all = summarize(&dir, &[]);
        assert_eq!(all.lagging_collections.len(), 1);
        assert_eq!(all.lagging_collections[0].name, "all");

        // A later `index_complete` resolves the collection it names, and only
        // that one.
        record(&dir, LogEvent::new("info", "index_complete").with_collection("wiki").with_detail("ok"));
        let named: Vec<String> = summarize(&dir, &names)
            .lagging_collections
            .iter()
            .map(|l| l.name.clone())
            .collect();
        assert_eq!(named, vec!["brain"]);
        assert!(summarize(&dir, &[]).lagging_collections.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_and_summarize_roundtrip_and_utf8_truncation() {
        let dir = tmpdir("roundtrip");
        let long_detail = "中文长错误".repeat(1500);
        record(
            &dir,
            LogEvent::new("error", "index_refresh_error")
                .with_collection("wiki")
                .with_elapsed_ms(2400)
                .with_detail(long_detail),
        );
        record(
            &dir,
            LogEvent::new("warn", "index_refresh_running").with_collection("notes"),
        );

        let raw = fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        let first_line = raw.lines().next().unwrap();
        assert!(first_line.len() < MAX_LINE_BYTES);
        let parsed: LogEvent = serde_json::from_str(first_line).unwrap();
        assert!(parsed.detail.as_deref().unwrap().ends_with("..."));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(LOG_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let summary = summarize(&dir, &["wiki".into(), "notes".into()]);
        assert_eq!(summary.counts_24h.index_refresh_error, 1);
        assert_eq!(summary.counts_24h.index_refresh_running, 1);
        assert_eq!(summary.lagging_collections.len(), 1);
        assert_eq!(summary.lagging_collections[0].name, "wiki");
        assert_eq!(summary.recent_events.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_caps_total_bytes_and_summarize_reads_backup_plus_active() {
        let dir = tmpdir("rotate");
        let cap = 1024u64;
        for i in 0..30 {
            record_with_cap(
                &dir,
                LogEvent::new("error", "index_refresh_error")
                    .with_collection("wiki")
                    .with_detail(format!("entry-{i:02}-{}", "x".repeat(60))),
                cap,
            );
        }
        assert!(dir.join(LOG_FILE).is_file());
        assert!(dir.join(BACKUP_FILE).is_file());
        let active_len = fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let backup_len = fs::metadata(dir.join(BACKUP_FILE)).unwrap().len();
        assert!(active_len <= cap, "active={active_len} cap={cap}");
        assert!(backup_len <= cap, "backup={backup_len} cap={cap}");

        let summary = summarize(&dir, &["wiki".into()]);
        assert_eq!(summary.log_bytes, active_len + backup_len);
        assert!(summary.counts_24h.index_refresh_error > 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_ignores_malformed_and_partial_head_lines() {
        let dir = tmpdir("malformed");
        let mut content = String::new();
        // Fill past the tail budget so summarize must drop a partial line.
        let filler = serde_json::to_string(
            &LogEvent::new("warn", "slow_search").with_detail("a".repeat(300)),
        )
        .unwrap();
        while content.len() < (TAIL_READ_BYTES as usize) + 2048 {
            content.push_str(&filler);
            content.push('\n');
        }
        content.push_str("{broken json line\n");
        content.push_str(
            &serde_json::to_string(
                &LogEvent::new("error", "index_refresh_error")
                    .with_collection("wiki")
                    .with_detail("bad utf8"),
            )
            .unwrap(),
        );
        content.push('\n');
        fs::write(dir.join(LOG_FILE), content).unwrap();

        let summary = summarize(&dir, &["wiki".into()]);
        assert_eq!(summary.lagging_collections.len(), 1);
        assert_eq!(summary.lagging_collections[0].event, "index_refresh_error");
        assert!(summary.counts_24h.slow_search > 0);
        assert!(summary.recent_events.len() <= RECENT_EVENT_LIMIT);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_132_kib_log_counts_every_event() {
        let dir = tmpdir("tail-132k");
        let event = serde_json::to_string(&LogEvent::new("warn", "slow_search")).unwrap();
        let content = format!("{event:1023}\n").repeat(132);
        assert_eq!(content.len(), 132 * 1024);
        fs::write(dir.join(LOG_FILE), content).unwrap();
        let summary = summarize(&dir, &[]);
        assert_eq!(summary.tail_bytes_scanned, 132 * 1024);
        assert_eq!(summary.counts_24h.slow_search, 132);
        assert!(!summary.counts_24h_truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_log_reports_full_tail_coverage_and_no_truncation() {
        let dir = tmpdir("tail-small");
        record(&dir, LogEvent::new("warn", "slow_search").with_detail("small"));
        record(
            &dir,
            LogEvent::new("error", "index_refresh_error").with_collection("wiki"),
        );

        let summary = summarize(&dir, &["wiki".into()]);
        assert!(summary.log_bytes < TAIL_READ_BYTES, "{summary:?}");
        assert_eq!(summary.tail_bytes_scanned, summary.log_bytes, "{summary:?}");
        assert!(!summary.counts_24h_truncated, "{summary:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_log_reports_tail_cap_and_truncation_lower_bound() {
        let dir = tmpdir("tail-large");
        // A rotation backup with more valid events than the tail budget allows.
        let mut backup = String::new();
        let filler = serde_json::to_string(
            &LogEvent::new("error", "index_refresh_error").with_detail("b".repeat(300)),
        )
        .unwrap();
        while backup.len() < (TAIL_READ_BYTES as usize) + 4096 {
            backup.push_str(&filler);
            backup.push('\n');
        }
        fs::write(dir.join(BACKUP_FILE), &backup).unwrap();

        // An active log with one complete tail event.
        let mut active = serde_json::to_string(
            &LogEvent::new("warn", "slow_search")
                .with_collection("wiki")
                .with_detail("tail-event"),
        )
        .unwrap();
        active.push('\n');
        fs::write(dir.join(LOG_FILE), &active).unwrap();

        let active_len = fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let backup_len = fs::metadata(dir.join(BACKUP_FILE)).unwrap().len();

        let summary = summarize(&dir, &["wiki".into()]);
        assert_eq!(summary.log_bytes, active_len + backup_len, "{summary:?}");
        assert_eq!(summary.tail_bytes_scanned, TAIL_READ_BYTES, "{summary:?}");
        assert!(summary.counts_24h_truncated, "{summary:?}");
        // The complete tail event must be counted even though the head of the
        // active slice was a partial line.
        assert_eq!(summary.counts_24h.slow_search, 1, "{summary:?}");
        assert!(summary.counts_24h.index_refresh_error > 0, "{summary:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lag_resolves_via_index_complete_or_sync_stamp() {
        let dir = tmpdir("resolve");
        fs::create_dir_all(dir.join("collections")).unwrap();

        let mut issue_a = LogEvent::new("error", "index_refresh_error").with_collection("a");
        issue_a.ts_ms = 1_000_000;
        record(&dir, issue_a);

        let mut issue_b = LogEvent::new("error", "index_refresh_error").with_collection("b");
        issue_b.ts_ms = 2_000_000;
        record(&dir, issue_b);

        let mut issue_c = LogEvent::new("error", "index_refresh_error").with_collection("c");
        issue_c.ts_ms = 3_000_000;
        record(&dir, issue_c);

        // Resolve `a` via index_complete event.
        let mut complete_a = LogEvent::new("info", "index_complete").with_collection("a");
        complete_a.ts_ms = 1_000_000;
        record(&dir, complete_a);

        // Resolve `b` via `.sqlite.sync` timestamp.
        fs::write(dir.join("collections/b.sqlite.sync"), "2000001").unwrap();

        // `c` has an older `.sync` stamp -> still lagging!
        fs::write(dir.join("collections/c.sqlite.sync"), "2999999").unwrap();

        let summary = summarize(&dir, &["a".into(), "b".into(), "c".into()]);
        assert_eq!(summary.lagging_collections.len(), 1);
        assert_eq!(summary.lagging_collections[0].name, "c");
        // `index_complete` must be excluded from `recent_events`.
        assert!(summary.recent_events.iter().all(|e| e.event != "index_complete"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_wal_is_detected_above_threshold() {
        let dir = tmpdir("wal");
        fs::create_dir_all(dir.join("collections")).unwrap();
        let small = File::create(dir.join("collections/small.sqlite-wal")).unwrap();
        small.set_len(1024).unwrap();
        let big = File::create(dir.join("collections/big.sqlite-wal")).unwrap();
        big.set_len(LARGE_WAL_BYTES + 1).unwrap();

        let summary = summarize(&dir, &["small".into(), "big".into()]);
        assert_eq!(summary.large_wals.len(), 1);
        assert_eq!(summary.large_wals[0].collection, "big");
        assert_eq!(summary.large_wals[0].bytes, LARGE_WAL_BYTES + 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_and_rotations_stay_within_both_caps() {
        let dir = tmpdir("concurrent");
        let cap = 1024;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        record_with_cap(&dir, LogEvent::new("info", "index_complete"), cap);
                    }
                });
            }
        });
        for name in [LOG_FILE, BACKUP_FILE] {
            let text = fs::read_to_string(dir.join(name)).unwrap();
            assert!(text.len() as u64 <= cap, "{name} exceeded {cap} bytes");
            for line in text.lines() {
                serde_json::from_str::<LogEvent>(line).unwrap();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn contended_rotation_drops_event_symlinks_refused_and_perms_tightened() {
        let dir = tmpdir("hardening");
        let log_path = dir.join(LOG_FILE);
        let cap = 512u64;

        // Fill log near cap, then hold exclusive lock to simulate contention.
        for i in 0..2 {
            record_with_cap(
                &dir,
                LogEvent::new("error", "index_refresh_error")
                    .with_collection("wiki")
                    .with_detail(format!("seed-{i}-{}", "x".repeat(60))),
                cap,
            );
        }
        let pre_len = fs::metadata(&log_path).unwrap().len();
        assert!(pre_len <= cap, "pre_len={pre_len} cap={cap}");
        assert!(!dir.join(BACKUP_FILE).exists());

        let holder = OpenOptions::new().read(true).write(true).open(&log_path).unwrap();
        holder.try_lock().unwrap();
        record(&dir, LogEvent::new("info", "index_complete"));
        assert_eq!(fs::metadata(&log_path).unwrap().len(), pre_len, "contended ordinary append");
        for i in 0..5 {
            record_with_cap(
                &dir,
                LogEvent::new("error", "index_refresh_error")
                    .with_collection("wiki")
                    .with_detail(format!("contended-{i}-{}", "y".repeat(80))),
                cap,
            );
        }
        let post_len = fs::metadata(&log_path).unwrap().len();
        assert!(post_len <= cap, "contended write exceeded cap: {post_len} > {cap}");
        assert!(!dir.join(BACKUP_FILE).exists(), "contended writer must not rotate");
        drop(holder);

        // Symlink keen.log must be refused (never followed).
        let _ = fs::remove_file(&log_path);
        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&victim, &log_path).unwrap();
            record(&dir, LogEvent::new("warn", "slow_search").with_collection("wiki"));
            assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
            let _ = fs::remove_file(&log_path);

            // Pre-existing 0644 file is tightened to 0600 on append.
            use std::os::unix::fs::PermissionsExt;
            fs::write(&log_path, "").unwrap();
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();
            record(&dir, LogEvent::new("warn", "slow_search").with_collection("wiki"));
            let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_event_line_caps_oversized_event_and_collection_fields() {
        let mut ev = LogEvent::new("warn".repeat(2000), "index_refresh_error".repeat(500))
            .with_collection("c".repeat(8192))
            .with_detail("d".repeat(8192));
        ev.ts = "2026-01-01T00:00:00Z".repeat(400);
        let line = encode_event_line(ev).unwrap();
        assert!(line.len() <= MAX_LINE_BYTES, "len={}", line.len());
        let parsed: LogEvent = serde_json::from_str(line.trim()).unwrap();
        assert!(parsed.event.len() <= 64);
        assert!(parsed.collection.unwrap().len() <= 64);
    }

    #[test]
    fn causal_lag_resolution_ignores_clock_skew_and_backoff_stamps() {
        let dir = tmpdir("skew");
        fs::create_dir_all(dir.join("collections")).unwrap();

        // 1. Earlier index_complete with ahead clock (+60s) must NOT clear later issue.
        let mut early_complete = LogEvent::new("info", "index_complete").with_collection("ahead");
        early_complete.ts_ms = 5_000_000;
        record(&dir, early_complete);
        let mut later_issue = LogEvent::new("error", "index_refresh_error").with_collection("ahead");
        later_issue.ts_ms = 4_000_000;
        record(&dir, later_issue);

        // 2. Later index_complete with rolled-back clock (-60s) DOES clear earlier issue.
        let mut early_issue = LogEvent::new("error", "index_refresh_error").with_collection("rollback");
        early_issue.ts_ms = 5_000_000;
        record(&dir, early_issue);
        let mut later_complete = LogEvent::new("info", "index_complete").with_collection("rollback");
        later_complete.ts_ms = 4_000_000;
        record(&dir, later_complete);

        // 3. Only a clean stamp clears lag: backoff, running and spawning all
        // mean the collection is still not caught up.
        for (name, stamp) in [
            ("backoff", "backoff:9999999999999:scan"),
            ("running", "running:9999999999999:30"),
            ("spawning", "spawning:9999999999999:4242"),
        ] {
            let mut issue = LogEvent::new("error", "index_refresh_error").with_collection(name);
            issue.ts_ms = 1_000_000;
            record(&dir, issue);
            fs::write(dir.join(format!("collections/{name}.sqlite.sync")), stamp).unwrap();
        }

        let summary = summarize(
            &dir,
            &["ahead".into(), "rollback".into(), "backoff".into(), "running".into(), "spawning".into()],
        );
        let names: Vec<&str> = summary.lagging_collections.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["ahead", "backoff", "running", "spawning"], "{summary:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
