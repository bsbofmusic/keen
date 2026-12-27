//! Detached background index refresh (`auto_sync`).
//!
//! v0.4.0 replaced the in-process, time-budgeted `auto_sync` with an O(1)
//! foreground gate plus a fully detached child process:
//!
//! 1. **O(1) gate.** A search never walks the vault and never opens a
//!    collection database. Per target collection it stats two paths and takes a
//!    non-blocking advisory lock on the `<collection>.sqlite.sync` sidecar, so
//!    the cost is a handful of syscalls whatever the vault size.
//! 2. **Stamp protocol.** The sidecar holds one line: `<unix_ms>` (the last
//!    refresh finished with nothing left to do), `backoff:<unix_ms>:<reason>`,
//!    `running:<start_ms>:<est_secs>` or `spawning:<start_ms>:<pid>`. A lock we
//!    can take proves nobody is refreshing, so a `running:` stamp left behind by
//!    a crashed or OOM-killed process is never trusted and refreshes at once.
//!    Every time difference self-heals a future timestamp (`ts > now` counts as
//!    expired).
//! 3. **One merged child.** Every eligible collection goes to a single
//!    `keen index --background --collections a,b,c`, detached with platform APIs and
//!    disconnected stdio, so the MCP JSON-RPC channel and the caller's stdout stay
//!    untouched and the query never waits for indexing.
//!
//! Two hard invariants:
//! - Strictly read-only on user vault files (only `.sqlite` and `.sqlite.sync`
//!   under `index_dir` are ever written, and only by the detached child).
//! - Never writes to `stdout` (or `stderr`) and never blocks the query.

use crate::config::Config;
use crate::diaglog::{self, LogEvent};
use crate::switches::Switches;
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
use std::process::Command;
#[cfg(not(windows))]
use std::process::{Child as RefreshChild, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How long a `spawning:` stamp stays authoritative. It only has to cover the
/// gap between the parent releasing the lock and the child taking it.
const SPAWNING_WINDOW_MS: u128 = 2_000;

/// Sidecar lock + stamp path for a collection database file.
pub(crate) fn sync_lock_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".sync");
    PathBuf::from(os)
}

/// Path of the per-collection sync lock + stamp sidecar.
pub fn lock_path(index_dir: &Path, collection: &str) -> PathBuf {
    sync_lock_path(&index_dir.join("collections").join(format!("{collection}.sqlite")))
}

/// On Unix, refuse symlinks at the sidecar path before writing a stamp.
pub(crate) fn open_lock_file(path: &Path, create: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// One line of `<collection>.sqlite.sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStamp {
    /// `<unix_ms>`: the last refresh completed with nothing left to do.
    Clean(u128),
    /// `backoff:<unix_ms>:<reason>`: the last refresh stopped early.
    Backoff { ts_ms: u128, phase: String },
    /// `running:<start_ms>:<est_secs>`: a refresh is believed to be running.
    Running { start_ms: u128, est_secs: u64 },
    /// `spawning:<start_ms>:<pid>`: a parent released the lock and is handing
    /// the collection to a child.
    Spawning { start_ms: u128, pid: u32 },
}

/// Parse one stamp line. Anything unrecognised is `None`, which every caller
/// reads as "no usable history, refresh".
pub fn parse_stamp(text: &str) -> Option<SyncStamp> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("backoff:") {
        let (ts, phase) = rest.split_once(':')?;
        return Some(SyncStamp::Backoff { ts_ms: ts.parse().ok()?, phase: phase.to_string() });
    }
    if let Some(rest) = trimmed.strip_prefix("running:") {
        let (start, est) = rest.split_once(':')?;
        return Some(SyncStamp::Running { start_ms: start.parse().ok()?, est_secs: est.parse().ok()? });
    }
    if let Some(rest) = trimmed.strip_prefix("spawning:") {
        let (ts, pid) = rest.split_once(':')?;
        return Some(SyncStamp::Spawning { start_ms: ts.parse().ok()?, pid: pid.parse().ok()? });
    }
    trimmed.parse::<u128>().ok().map(SyncStamp::Clean)
}

pub(crate) fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(crate) fn stamp_clean(ts_ms: u128) -> String {
    ts_ms.to_string()
}

pub(crate) fn stamp_backoff(ts_ms: u128, phase: &str) -> String {
    format!("backoff:{ts_ms}:{phase}")
}

pub(crate) fn stamp_running(start_ms: u128, est_secs: u64) -> String {
    format!("running:{start_ms}:{est_secs}")
}

fn stamp_spawning(start_ms: u128, pid: u32) -> String {
    format!("spawning:{start_ms}:{pid}")
}

/// Replace the whole stamp. The caller must hold the sidecar lock.
pub(crate) fn write_stamp(file: &mut File, text: &str) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(())
}

fn read_stamp(file: &mut File) -> Option<SyncStamp> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    parse_stamp(&text)
}

#[cfg(not(windows))]
pub(crate) fn lock(file: &File) -> std::io::Result<()> {
    file.lock()
}

#[cfg(windows)]
pub(crate) fn lock(file: &File) -> std::io::Result<()> {
    lock_windows(file, 0)
}

pub(crate) fn try_lock(file: &File) -> Result<(), TryLockError> {
    #[cfg(not(windows))]
    {
        file.try_lock()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::LOCKFILE_FAIL_IMMEDIATELY;

        lock_windows(file, LOCKFILE_FAIL_IMMEDIATELY).map_err(|err| {
            if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                TryLockError::WouldBlock
            } else {
                TryLockError::Error(err)
            }
        })
    }
}

#[cfg(windows)]
fn lock_windows(file: &File, flags: u32) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // Windows byte locks are mandatory. Lock at 4 GiB so even a buffered
    // read of the short stamp cannot overlap the locked byte.
    let mut offset = OVERLAPPED::default();
    offset.Anonymous.Anonymous.OffsetHigh = 1;
    // SAFETY: the handle is valid for this call and was opened synchronously.
    // Closing the file releases the lock.
    let ok = unsafe {
        LockFileEx(file.as_raw_handle(), flags | LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &mut offset)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The stamp as it is on disk right now, without taking the lock. Only good
/// enough to tell a hand-off window from a real refresh in progress.
pub(crate) fn stamp_on_disk(path: &Path) -> Option<SyncStamp> {
    parse_stamp(&std::fs::read_to_string(path).ok()?)
}

/// `KEEN_NO_BG_SPAWN` is the kill switch: any non-empty value other than `0`
/// disables detaching a child (the gate then only reports).
fn spawn_disabled_by_env(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

fn bg_spawn_disabled() -> bool {
    spawn_disabled_by_env(std::env::var("KEEN_NO_BG_SPAWN").ok().as_deref())
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` delivers no signal; it only reports whether the
    // process exists (0), or exists under another user (EPERM), or is gone
    // (ESRCH). It touches no memory owned by this process.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

    if pid == 0 {
        return false;
    }
    // SAFETY: only request wait access and close the handle after the probe.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        let alive = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
        CloseHandle(process);
        alive
    }
}

#[cfg(not(any(unix, windows)))]
fn pid_alive(_pid: u32) -> bool {
    false
}

fn in_cooldown(ts_ms: u128, now_ms: u128, cooldown_ms: u128) -> bool {
    cooldown_ms > 0 && ts_ms <= now_ms && (now_ms - ts_ms) < cooldown_ms
}

/// Remaining seconds a `running:` stamp still promises, if it promises any.
fn running_eta(stamp: Option<SyncStamp>, now_ms: u128) -> Option<u64> {
    match stamp {
        Some(SyncStamp::Running { start_ms, est_secs }) if est_secs > 0 && start_ms <= now_ms => {
            let elapsed_secs = ((now_ms - start_ms) / 1000) as u64;
            let remaining = est_secs.saturating_sub(elapsed_secs);
            (remaining > 0).then_some(remaining)
        }
        _ => None,
    }
}

/// A `spawning:` stamp is only believed while it is recent and its process is
/// alive; a dead pid is a crashed parent and heals itself immediately.
fn spawning_is_live(stamp: Option<&SyncStamp>, now_ms: u128) -> bool {
    match stamp {
        Some(SyncStamp::Spawning { start_ms, pid }) => {
            *start_ms <= now_ms && now_ms - *start_ms < SPAWNING_WINDOW_MS && pid_alive(*pid)
        }
        _ => false,
    }
}

/// A detached refresh this process launched and has not reaped yet.
struct TrackedChild {
    child: RefreshChild,
    collections: Vec<String>,
}

#[cfg(windows)]
struct RefreshChild {
    pid: u32,
    handle: OwnedHandle,
}

#[cfg(windows)]
impl RefreshChild {
    fn id(&self) -> u32 {
        self.pid
    }
}

static TRACKED: Mutex<Vec<TrackedChild>> = Mutex::new(Vec::new());

fn tracked() -> std::sync::MutexGuard<'static, Vec<TrackedChild>> {
    TRACKED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reap every finished child, so a long-lived `keen mcp` never accumulates
/// zombies, and so a dead child stops protecting its collections.
fn reap_tracked() {
    tracked().retain_mut(|t| child_still_running(&mut t.child));
}

/// Whether a tracked child is still running. `ECHILD` means someone else
/// already reaped it, which is as finished as it gets; any other error is
/// transient, so the entry is kept and retried instead of leaking a zombie.
#[cfg(not(windows))]
fn child_still_running(child: &mut RefreshChild) -> bool {
    match child.try_wait() {
        Ok(None) => true,
        Ok(Some(_)) => false,
        #[cfg(unix)]
        Err(e) => e.raw_os_error() != Some(libc::ECHILD),
        #[cfg(not(unix))]
        Err(_) => true,
    }
}

#[cfg(windows)]
fn child_still_running(child: &mut RefreshChild) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: the owned process handle is live, and a zero timeout never waits.
    (unsafe { WaitForSingleObject(child.handle.as_raw_handle(), 0) }) != WAIT_OBJECT_0
}

/// A detached child that died before it ever took a collection's lock leaves a
/// `spawning:` stamp behind. Turn that ghost into the backoff it really is, so
/// the next search refreshes instead of waiting and `keen doctor` sees the lag.
/// The sidecar is never created here: a collection with no history stays
/// untouched.
pub fn mark_background_error(index_dir: &Path, name: &str) {
    let Ok(mut file) = open_lock_file(&lock_path(index_dir, name), false) else {
        return;
    };
    // A child can fail while the parent still has the lock to publish its pid.
    // Retry across that hand-off and update only our own spawn marker.
    for attempt in 0..40 {
        if try_lock(&file).is_ok() {
            if matches!(read_stamp(&mut file), Some(SyncStamp::Spawning { pid, .. }) if pid == std::process::id()) {
                let _ = write_stamp(&mut file, &stamp_backoff(now_millis(), "error"));
            }
            return;
        }
        if attempt < 39 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn tracked_child_covers(name: &str) -> bool {
    tracked().iter().any(|t| t.collections.iter().any(|c| c == name))
}

/// What the gate decided for one collection.
enum Decision {
    /// Nothing to say, nothing to do.
    Silent,
    /// One status note, no refresh.
    Note(String),
    /// A refresh is already in flight, with an ETA when one is known.
    Running(Option<u64>),
    /// Refresh this collection now.
    Request(File),
}

fn skipped(name: &str, reason: &str) -> Decision {
    Decision::Note(format!("index_refresh:{name}:skipped:{reason}"))
}

fn decide(
    cfg: &Config,
    index_dir: &Path,
    name: &str,
    sw: &Switches,
    now_ms: u128,
    cooldown_ms: u128,
) -> Decision {
    // Switched off on purpose: stay silent. A note per collection on every
    // cross-collection search is noise the caller explicitly asked not to get.
    if !sw.auto_sync || bg_spawn_disabled() {
        return Decision::Silent;
    }
    if !cfg!(any(unix, windows)) {
        return skipped(name, "unsupported_platform");
    }
    let Some(c) = cfg.collection(name) else {
        return Decision::Silent;
    };
    let db = index_dir.join("collections").join(format!("{name}.sqlite"));
    if !db.exists() {
        return skipped(name, "not_built");
    }
    if !Path::new(&c.path).is_dir() {
        return skipped(name, "vault_missing");
    }

    let lpath = lock_path(index_dir, name);
    let mut file = match open_lock_file(&lpath, true) {
        Ok(f) => f,
        Err(_) => return skipped(name, "lock_error"),
    };
    match try_lock(&file) {
        Err(TryLockError::WouldBlock) => Decision::Running(running_eta(read_stamp(&mut file), now_ms)),
        Err(TryLockError::Error(_)) => skipped(name, "lock_error"),
        Ok(()) => {
            let stamp = read_stamp(&mut file);
            if tracked_child_covers(name) || spawning_is_live(stamp.as_ref(), now_ms) {
                return Decision::Running(running_eta(stamp, now_ms));
            }
            // A lock we hold proves nobody is refreshing, so `running:` is a
            // crash remnant and `backoff:`/`clean` are the only brakes left.
            let want_embed = sw.vectors && c.embed;
            match stamp {
                Some(SyncStamp::Clean(ts)) if in_cooldown(ts, now_ms, cooldown_ms) => Decision::Silent,
                Some(SyncStamp::Backoff { ts_ms, phase })
                    if in_cooldown(ts_ms, now_ms, cooldown_ms)
                        && !(want_embed && phase == "embed_deferred") =>
                {
                    skipped(name, "backoff")
                }
                _ => {
                    // A read-only legacy collection can be searched straight away,
                    // but only an explicit migration may change its storage.
                    if crate::schema::open_ro(&db).and_then(|c| crate::schema::is_legacy(&c)).unwrap_or(false) {
                        return skipped(name, "migration_required");
                    }
                    // Clear any stale `running:` stamp before the child can
                    // observe it. Keep the lock until its pid is published.
                    if write_stamp(&mut file, &stamp_spawning(now_ms, std::process::id())).is_err() {
                        return skipped(name, "lock_error");
                    }
                    Decision::Request(file)
                }
            }
        }
    }
}

/// One consolidated reminder, emitted only when a refresh is running or was
/// just triggered.
fn reminder(active: &[(String, Option<u64>)]) -> Option<String> {
    if active.is_empty() {
        return None;
    }
    let names: Vec<&str> = active.iter().map(|(n, _)| n.as_str()).collect();
    let eta = active.iter().filter_map(|(_, e)| *e).max();
    let eta_note = eta.map(|s| format!(" (eta~{s}s)")).unwrap_or_default();
    Some(format!(
        "index_refresh_reminder: results come from the current index; a detached background refresh \
         is already running or was just triggered for {}{eta_note}, so the newest edits may not be \
         included yet — retry the search shortly",
        names.join(",")
    ))
}

/// Decide, then detach at most one child for every collection that needs it.
///
/// The returned notes are the whole contract with the caller: they go into
/// `SearchResponse.notes` and nowhere else.
pub fn request_background_refresh(
    cfg: &Config,
    index_dir: &Path,
    names: &[String],
    sw: &Switches,
    config_path: Option<&Path>,
) -> Vec<String> {
    reap_tracked();
    let now_ms = now_millis();
    let cooldown_ms = u128::from(cfg.search.auto_sync_cooldown_secs).saturating_mul(1000);

    let mut notes: Vec<String> = Vec::new();
    let mut requested = Vec::new();
    let mut active: Vec<(String, Option<u64>)> = Vec::new();

    for name in names {
        match decide(cfg, index_dir, name, sw, now_ms, cooldown_ms) {
            Decision::Silent => {}
            Decision::Note(note) => notes.push(note),
            Decision::Running(eta) => {
                let note = match eta {
                    Some(rem) => format!("index_refresh:{name}:running:eta~{rem}s"),
                    None => format!("index_refresh:{name}:running"),
                };
                diaglog::record(
                    index_dir,
                    LogEvent::new("warn", "index_refresh_running")
                        .with_collection(name)
                        .with_detail("a background refresh already holds the sync lock"),
                );
                notes.push(note);
                active.push((name.clone(), eta));
            }
            Decision::Request(file) => requested.push((name.clone(), file)),
        }
    }

    if !requested.is_empty() {
        match spawn_refresh(&requested, index_dir, config_path, sw.vectors) {
            Ok(child) => {
                if let Some(child) = child {
                    let stamp = stamp_spawning(now_millis(), child.id());
                    for (_, file) in &mut requested {
                        let _ = write_stamp(file, &stamp);
                    }
                    let collections = requested.iter().map(|(name, _)| name.clone()).collect();
                    tracked().push(TrackedChild { child, collections });
                }
                for name in release_requests(requested) {
                    diaglog::record(
                        index_dir,
                        LogEvent::new("info", "index_refresh_requested").with_collection(&name),
                    );
                    notes.push(format!("index_refresh:{name}:requested"));
                    active.push((name, None));
                }
            }
            Err(err) => record_spawn_failure(requested, index_dir, format!("{err:#}"), &mut notes),
        }
    }

    reap_tracked();
    notes.extend(reminder(&active));
    notes
}

fn release_requests(requested: Vec<(String, File)>) -> Vec<String> {
    requested.into_iter().map(|(name, _)| name).collect()
}

/// The child never started: hand every collection back to the gate as a
/// `backoff:` instead of leaving a `spawning:` stamp that a search inside the
/// 2 s window would read as "a refresh is running".
fn record_spawn_failure(
    mut requested: Vec<(String, File)>,
    index_dir: &Path,
    detail: String,
    notes: &mut Vec<String>,
) {
    let stamp = stamp_backoff(now_millis(), "spawn_failed");
    for (_, file) in &mut requested {
        let _ = write_stamp(file, &stamp);
    }
    for name in release_requests(requested) {
        diaglog::record(
            index_dir,
            LogEvent::new("error", "index_refresh_error")
                .with_collection(&name)
                .with_detail(detail.clone()),
        );
        notes.push(format!("index_refresh:{name}:skipped:spawn_failed"));
    }
}

/// Launch one detached `keen index --background` for every requested collection.
fn spawn_refresh(
    requested: &[(String, File)],
    index_dir: &Path,
    config_path: Option<&Path>,
    want_embed: bool,
) -> Result<Option<RefreshChild>> {
    // A unit-test harness is not `keen`: re-executing it would fork-bomb the
    // test run. The gate itself stays fully exercised; the real child is
    // covered end to end by the `keen-cli` black-box tests.
    if cfg!(test) {
        return Ok(None);
    }
    let exe = std::env::current_exe().context("resolve the keen executable")?;
    let mut cmd = Command::new(exe);
    let collections: Vec<_> = requested.iter().map(|(name, _)| name.as_str()).collect();
    cmd.arg("index")
        .arg("--background")
        .arg("--collections")
        .arg(collections.join(","));
    if let Some(path) = config_path {
        cmd.arg("--config").arg(path);
    }
    cmd.arg("--index-dir").arg(index_dir);
    // Lexical mode must never spend provider calls, not even in the background.
    if !want_embed {
        cmd.arg("--no-embed");
    }
    #[cfg(not(windows))]
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `pre_exec` runs in the forked child between `fork` and
        // `exec`, where only async-signal-safe work is allowed. `setsid` is
        // POSIX async-signal-safe; it detaches the new session and touches no
        // parent state, failing only via `errno` returned as `io::Error`.
        //
        // `setpriority` is not on the POSIX async-signal-safe list; it is used
        // here on the implementation-level ground that the glibc and musl
        // wrappers are thin syscall stubs (no heap allocation, no locks; error
        // paths only write static-TLS `errno`, which is safe post-`fork`).
        // `PRIO_PROCESS` with `who = 0` addresses the forked child itself;
        // raising nice to `+10` needs no privilege unless the parent already
        // runs at `nice > 10` (in which case `EACCES` is harmlessly ignored by
        // `let _ =`). It stays advisory so a refusing kernel never aborts the
        // spawn, while keeping the background sweep from starving foreground
        // searches of CPU.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
    }
    #[cfg(not(windows))]
    let child = cmd.spawn();
    #[cfg(windows)]
    let child = spawn_detached_windows(&cmd);
    child.map(Some).context("spawn the background refresh")
}

#[cfg(windows)]
fn spawn_detached_windows(cmd: &Command) -> std::io::Result<RefreshChild> {
    use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
    use std::ptr::null;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, BELOW_NORMAL_PRIORITY_CLASS, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let mut exe: Vec<_> = cmd.get_program().encode_wide().collect();
    let mut command_line = Vec::new();
    append_windows_arg(&mut command_line, exe.iter().copied());
    for arg in cmd.get_args() {
        command_line.push(b' ' as u16);
        append_windows_arg(&mut command_line, arg.encode_wide());
    }
    if command_line.contains(&0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in refresh command"));
    }
    exe.push(0);
    command_line.push(0);

    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut process = PROCESS_INFORMATION::default();
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | BELOW_NORMAL_PRIORITY_CLASS;
    // std::process::Command inherits all inheritable Windows handles even when
    // stdio is set to NUL. Disable inheritance so the worker cannot keep a
    // caller's pipes open. Without STARTF_USESTDHANDLES the detached worker
    // has no console stdio.
    // SAFETY: both UTF-16 buffers are NUL-terminated, the command line is mutable,
    // and the initialized structures remain valid for the duration of the call.
    let started = unsafe {
        CreateProcessW(
            exe.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            0, // bInheritHandles
            flags,
            null(),
            null(),
            &startup,
            &mut process,
        )
    };
    if started == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: CreateProcessW returned both handles to this process on success.
    let handle = unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        OwnedHandle::from_raw_handle(process.hProcess)
    };
    Ok(RefreshChild { pid: process.dwProcessId, handle })
}

#[cfg(any(windows, test))]
fn append_windows_arg(line: &mut Vec<u16>, arg: impl IntoIterator<Item = u16>) {
    // The CRT collapses backslash pairs before a quote. Escape literal quotes
    // and double any trailing backslashes before the closing quote.
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    line.push(QUOTE);
    let mut backslashes = 0;
    for ch in arg {
        if ch == BACKSLASH {
            backslashes += 1;
            continue;
        }
        let escaped = if ch == QUOTE { 2 * backslashes + 1 } else { backslashes };
        line.extend(std::iter::repeat_n(BACKSLASH, escaped));
        line.push(ch);
        backslashes = 0;
    }
    line.extend(std::iter::repeat_n(BACKSLASH, 2 * backslashes));
    line.push(QUOTE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switches::Mode;
    use std::fs;

    #[test]
    fn windows_arguments_keep_spaces_quotes_and_trailing_backslashes() {
        for (arg, want) in [
            ("", "\"\""),
            ("中文 脚本", r#""中文 脚本""#),
            (r"C:\vault space\", r#""C:\vault space\\""#),
            (r#"note"quote"#, r#""note\"quote""#),
            (r#"note\"quote"#, r#""note\\\"quote""#),
        ] {
            let mut line = Vec::new();
            append_windows_arg(&mut line, arg.encode_utf16());
            assert_eq!(String::from_utf16(&line).unwrap(), want);
        }
    }

    struct Fixture {
        root: PathBuf,
        index_dir: PathBuf,
        cfg: Config,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn fixture(tag: &str, build_db: bool) -> Fixture {
        let root = std::env::temp_dir().join(format!("keen-bg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nalpha note\n").unwrap();
        let index_dir = root.join("index");
        fs::create_dir_all(index_dir.join("collections")).unwrap();
        if build_db {
            fs::write(index_dir.join("collections/wiki.sqlite"), b"not-a-real-db").unwrap();
        }
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"none\"\n[search]\nauto_sync_cooldown_secs = 60\n\
             [[collections]]\nname = \"wiki\"\npath = '{}'\ninclude_by_default = true\n",
            vault.display()
        ))
        .unwrap();
        Fixture { root, index_dir, cfg }
    }

    fn switches(cfg: &Config) -> Switches {
        Switches::resolve(cfg, None, Mode::Hybrid)
    }

    fn notes(f: &Fixture, sw: &Switches) -> Vec<String> {
        request_background_refresh(&f.cfg, &f.index_dir, &["wiki".to_string()], sw, None)
    }

    fn write(f: &Fixture, text: &str) {
        fs::write(lock_path(&f.index_dir, "wiki"), text).unwrap();
    }

    fn stamp_of(f: &Fixture) -> Option<SyncStamp> {
        parse_stamp(&fs::read_to_string(lock_path(&f.index_dir, "wiki")).unwrap())
    }

    fn decide_now(f: &Fixture, sw: &Switches) -> Decision {
        decide(&f.cfg, &f.index_dir, "wiki", sw, now_millis(), 60_000)
    }

    #[test]
    fn every_stamp_form_round_trips_and_garbage_is_rejected() {
        let cases = [
            ("1700000000000", SyncStamp::Clean(1_700_000_000_000)),
            (
                "backoff:1700000000000:embed_deferred",
                SyncStamp::Backoff { ts_ms: 1_700_000_000_000, phase: "embed_deferred".into() },
            ),
            (
                "running:1700000000000:42",
                SyncStamp::Running { start_ms: 1_700_000_000_000, est_secs: 42 },
            ),
            (
                "spawning:1700000000000:4242",
                SyncStamp::Spawning { start_ms: 1_700_000_000_000, pid: 4242 },
            ),
        ];
        for (text, want) in cases {
            assert_eq!(parse_stamp(text), Some(want.clone()), "{text}");
            assert_eq!(parse_stamp(&format!("  {text}\n")), Some(want), "{text}");
        }
        for bad in ["", "nonsense", "backoff:1", "running:x:1", "spawning:1:x", "-5"] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
        assert_eq!(parse_stamp(&stamp_clean(7)), Some(SyncStamp::Clean(7)));
        assert_eq!(
            parse_stamp(&stamp_backoff(7, "error")),
            Some(SyncStamp::Backoff { ts_ms: 7, phase: "error".into() })
        );
        assert_eq!(parse_stamp(&stamp_running(7, 3)), Some(SyncStamp::Running { start_ms: 7, est_secs: 3 }));
    }

    #[test]
    fn cooldown_self_heals_a_future_timestamp() {
        assert!(in_cooldown(1_000, 1_500, 1_000));
        assert!(!in_cooldown(1_000, 2_500, 1_000));
        assert!(!in_cooldown(9_000, 1_500, 1_000), "a future stamp is expired, never a brake");
        assert!(!in_cooldown(1_000, 1_500, 0), "cooldown 0 means check on every search");
    }

    #[test]
    fn the_kill_switch_reads_every_spelling() {
        assert!(spawn_disabled_by_env(Some("1")));
        assert!(spawn_disabled_by_env(Some("true")));
        assert!(!spawn_disabled_by_env(Some("0")));
        assert!(!spawn_disabled_by_env(Some("")));
        assert!(!spawn_disabled_by_env(None));
    }

    #[test]
    fn an_unbuilt_collection_or_missing_vault_is_reported_without_touching_disk() {
        let f = fixture("notbuilt", false);
        let sw = switches(&f.cfg);
        assert!(matches!(decide_now(&f, &sw), Decision::Note(n) if n == "index_refresh:wiki:skipped:not_built"));
        assert!(!lock_path(&f.index_dir, "wiki").exists(), "no lock file may be created");

        let f = fixture("novault", true);
        fs::remove_dir_all(f.root.join("vault")).unwrap();
        let sw = switches(&f.cfg);
        assert!(matches!(decide_now(&f, &sw), Decision::Note(n) if n == "index_refresh:wiki:skipped:vault_missing"));
    }

    #[test]
    fn a_disabled_switch_is_silent_and_never_opens_the_lock() {
        let f = fixture("disabled", true);
        let mut cfg = f.cfg.clone();
        cfg.search.full_blood = false;
        cfg.search.auto_sync = false;
        let sw = switches(&cfg);
        assert!(matches!(decide_now(&f, &sw), Decision::Silent));
        assert!(notes(&f, &sw).is_empty(), "a switched-off gate says nothing at all");
        assert!(!lock_path(&f.index_dir, "wiki").exists());
    }

    #[cfg(unix)]
    #[test]
    fn background_stamp_writers_reject_symlinked_locks() {
        let f = fixture("lock-link", true);
        let target = f.root.join("vault/a.md");
        let stamp = stamp_spawning(now_millis(), std::process::id());
        fs::write(&target, &stamp).unwrap();
        std::os::unix::fs::symlink(&target, lock_path(&f.index_dir, "wiki")).unwrap();
        assert!(matches!(decide_now(&f, &switches(&f.cfg)), Decision::Note(n) if n.ends_with(":lock_error")));
        mark_background_error(&f.index_dir, "wiki");
        assert_eq!(fs::read_to_string(target).unwrap(), stamp);
    }

    #[test]
    fn a_failed_spawn_leaves_a_backoff_stamp_not_a_running_ghost() {
        let f = fixture("spawnfail", true);
        let sw = switches(&f.cfg);
        // The gate stamps `spawning:` before it lets go of the lock.
        let Decision::Request(file) = decide_now(&f, &sw) else {
            panic!("refresh was not requested");
        };

        let mut notes = Vec::new();
        record_spawn_failure(vec![("wiki".into(), file)], &f.index_dir, "boom".into(), &mut notes);
        assert_eq!(notes, vec!["index_refresh:wiki:skipped:spawn_failed".to_string()]);
        assert!(
            matches!(stamp_of(&f), Some(SyncStamp::Backoff { phase, .. }) if phase == "spawn_failed"),
            "{:?}",
            stamp_of(&f)
        );
    }

    #[test]
    fn a_fresh_clean_stamp_is_silent_and_a_backoff_stamp_skips() {
        let f = fixture("cooldown", true);
        let sw = switches(&f.cfg);
        write(&f, &now_millis().to_string());
        assert!(matches!(decide_now(&f, &sw), Decision::Silent));

        write(&f, &stamp_backoff(now_millis(), "embed_limit"));
        assert!(matches!(decide_now(&f, &sw), Decision::Note(n) if n == "index_refresh:wiki:skipped:backoff"));

        // `embed_deferred` is the one backoff a hybrid search may bypass.
        write(&f, &stamp_backoff(now_millis(), "embed_deferred"));
        let mut cfg = f.cfg.clone();
        cfg.provider.kind = "openai-compatible".into();
        cfg.provider.model = "stub".into();
        cfg.provider.native_dims = 8;
        let hybrid = switches(&cfg);
        assert!(matches!(decide_now(&f, &hybrid), Decision::Request(_)));
        // The hybrid gate just stamped `spawning:`; an offline search must read
        // the same backoff again rather than that stamp.
        write(&f, &stamp_backoff(now_millis(), "embed_deferred"));
        let offline = switches(&f.cfg);
        assert!(matches!(decide_now(&f, &offline), Decision::Note(n) if n.ends_with(":skipped:backoff")));
    }

    #[test]
    fn a_crashed_running_stamp_is_never_trusted_when_the_lock_is_free() {
        let f = fixture("crashed", true);
        let sw = switches(&f.cfg);
        // No process holds the lock: the stamp is a crash remnant, so refresh.
        write(&f, &stamp_running(now_millis(), 900));
        assert!(matches!(decide_now(&f, &sw), Decision::Request(_)));
        assert!(
            matches!(parse_stamp(&fs::read_to_string(lock_path(&f.index_dir, "wiki")).unwrap()),
                Some(SyncStamp::Spawning { .. })),
            "the gate must close the spawn window before releasing the lock"
        );
    }

    #[test]
    fn a_held_lock_reports_running_with_a_usable_eta() {
        let f = fixture("held", true);
        let sw = switches(&f.cfg);
        let mut holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&f.index_dir, "wiki"))
            .unwrap();
        try_lock(&holder).unwrap();
        write_stamp(&mut holder, &stamp_running(now_millis(), 30)).unwrap();
        assert!(matches!(decide_now(&f, &sw), Decision::Running(Some(rem)) if rem > 0 && rem <= 30));

        // An expired or unknown estimate degrades to a plain `running`.
        write_stamp(&mut holder, &stamp_running(now_millis() - 60_000, 30)).unwrap();
        assert!(matches!(decide_now(&f, &sw), Decision::Running(None)));
        write_stamp(&mut holder, &stamp_running(now_millis(), 0)).unwrap();
        assert!(matches!(decide_now(&f, &sw), Decision::Running(None)));
        drop(holder);
    }

    #[test]
    fn a_live_spawning_stamp_blocks_and_a_dead_one_heals_itself() {
        let f = fixture("spawning", true);
        let sw = switches(&f.cfg);
        write(&f, &stamp_spawning(now_millis(), std::process::id()));
        assert!(matches!(decide_now(&f, &sw), Decision::Running(_)));

        // This process is alive, so a stale timestamp must still heal.
        write(&f, &stamp_spawning(now_millis() - 10_000, std::process::id()));
        assert!(matches!(decide_now(&f, &sw), Decision::Request(_)));

        // A pid that cannot exist is dead.
        write(&f, &stamp_spawning(now_millis(), u32::MAX - 1));
        assert!(matches!(decide_now(&f, &sw), Decision::Request(_)));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_pid_values_that_do_not_name_one_process() {
        for pid in [0, i32::MAX as u32 + 1, u32::MAX] {
            assert!(!pid_alive(pid), "invalid pid {pid}");
        }
        assert!(pid_alive(std::process::id()));
    }

    #[cfg(windows)]
    #[test]
    fn a_terminated_windows_process_is_not_live_even_with_an_open_handle() {
        // 259 is a valid exit code as well as the Win32 STILL_ACTIVE sentinel.
        let mut child = Command::new("cmd.exe").args(["/C", "exit", "259"]).spawn().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(259));
        assert!(!pid_alive(child.id()));
    }

    #[test]
    fn a_requested_refresh_reports_itself_and_adds_one_reminder() {
        let f = fixture("requested", true);
        let sw = switches(&f.cfg);
        let got = notes(&f, &sw);
        assert!(got.contains(&"index_refresh:wiki:requested".to_string()), "{got:?}");
        assert_eq!(got.iter().filter(|n| n.starts_with("index_refresh_reminder:")).count(), 1, "{got:?}");
        assert!(got.iter().any(|n| n.contains("retry the search shortly")), "{got:?}");
    }

    #[test]
    fn a_clean_collection_neither_spawns_nor_reminds() {
        let f = fixture("clean", true);
        let sw = switches(&f.cfg);
        write(&f, &now_millis().to_string());
        assert!(notes(&f, &sw).is_empty(), "inside cooldown the gate is silent");
    }

    #[test]
    fn mark_background_error_retries_across_transient_lock_contention() {
        let f = fixture("err-retry", true);
        let p = lock_path(&f.index_dir, "wiki");
        write(&f, &stamp_spawning(now_millis(), std::process::id()));
        let holder = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        try_lock(&holder).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(holder);
        });
        mark_background_error(&f.index_dir, "wiki");
        releaser.join().unwrap();
        assert!(
            matches!(stamp_of(&f), Some(SyncStamp::Backoff { ref phase, .. }) if phase == "error"),
            "transient parent lock must not leave a dead spawning stamp: {:?}",
            stamp_of(&f)
        );
    }

    #[test]
    fn an_old_child_cannot_overwrite_a_new_spawn() {
        let f = fixture("err-stale", true);
        write(&f, &stamp_spawning(now_millis(), 0));

        mark_background_error(&f.index_dir, "wiki");

        assert!(matches!(stamp_of(&f), Some(SyncStamp::Spawning { pid: 0, .. })));
    }
}
