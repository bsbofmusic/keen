//! Index writing: the only module allowed to modify a collection database.
//!
//! Two invariants:
//!   1. Slow work (reading files, hashing, HTTP embedding) happens *outside*
//!      any transaction. `BEGIN IMMEDIATE` around a network call makes every
//!      sibling writer fail after the busy timeout.
//!   2. Vectors are keyed by content, not by chunk id. Re-flowing a note must
//!      not invalidate the embeddings of paragraphs that did not change.

use crate::chunk::{breadcrumb, chunk_body_with_links, ChunkOptions};
use crate::model::{Chunk, Doc, Frontmatter};
use crate::parse::{doc_hash_of, parse_header, sha256_hex};
use crate::scan::ScanOptions;
use crate::schema::{get_meta, open_rw, open_ro, profile_hash, upsert_meta};
use crate::tokenize::index_text;
use crate::vector::MissingVectors;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct IndexReport {
    pub scanned: usize,
    pub indexed: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub chunks_written: usize,
    pub chunks_reused: usize,
    pub embedded: usize,
    pub mtime_refreshed: usize,
    pub errors: usize,
    /// First failure message, surfaced by the CLI so a silent skip is visible.
    pub first_error: Option<String>,
    /// Every document that could not be indexed, with the reason. A file that
    /// is not UTF-8, unreadable, or over the size cap lands here instead of
    /// only bumping `errors`, so a caller can see *which* notes are missing
    /// from the index rather than just how many failures happened.
    pub failed_paths: Vec<(String, String)>,
    /// Markdown files excluded by ignore rules. Only a manual full index
    /// enumerates them. Background refreshes still apply the same rules.
    pub ignored_by_ignore_files: Vec<String>,
    /// Chunks eligible for embedding that still have no stored vector. Failed
    /// documents stay readable but wait for a successful retry first.
    pub pending_chunks: usize,
    /// Edges resolved from `[[wikilinks]]` and frontmatter `sources` into the
    /// `links` table, which feeds the bounded in-degree boost.
    pub links_resolved: usize,
    /// Why the embedding pass did not run (or halted early): either waiting
    /// chunks exceeded [`EmbedPass::max_pending`] or the consecutive-failure
    /// circuit breaker tripped.
    pub embed_skipped: Option<String>,
    /// `true` when a [`IndexMode::Background`] run found the collection's sync
    /// lock held by another refresh and skipped it without touching anything.
    pub skipped: bool,
    /// Documents whose frontmatter could not be read as YAML. Their body is
    /// still indexed with empty frontmatter, so the note is findable; the count
    /// and the first message say the metadata is missing.
    pub frontmatter_warnings: usize,
    pub first_frontmatter_warning: Option<String>,
    /// Problems met while scanning the vault (unreadable directories, malformed
    /// ignore-file lines, invalid `exclude_globs`). Returned as structured data
    /// so callers decide how to surface or log them without writing to stderr.
    pub scan_warnings: Vec<String>,
}

/// How a full [`index_collection`] run coordinates with the rest of the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMode {
    /// A foreground `keen index`: wait for the sync lock and checkpoint the WAL
    /// with `TRUNCATE`.
    Manual,
    /// A detached `keen index --background`: never wait for anything, never
    /// block a concurrent reader.
    Background,
}

/// Everything the writer needs that is not derived from the vault.
pub struct IndexPlan<'a> {
    pub vault_root: &'a Path,
    pub db_path: &'a Path,
    pub collection: &'a str,
    pub scan: ScanOptions,
    pub chunk: ChunkOptions,
    pub dims: usize,
    pub quant: &'a str,
    /// `disabled` means a lexical-only collection. Its configured model still
    /// identifies the profile for a new index, but never replaces an old one.
    pub provider_id: &'a str,
    pub model_id: &'a str,
    /// When set, missing embeddings are computed after the structural pass.
    pub embed: Option<EmbedPass<'a>>,
}

/// Embedding work, deliberately executed outside any transaction.
pub struct EmbedPass<'a> {
    pub embedder: &'a crate::provider::Embedder,
    /// Number of batches in flight at once.
    pub concurrency: usize,
    /// Spend guard: when more chunks than this are waiting for a vector, the
    /// pass is skipped and reported (`IndexReport::embed_skipped`) instead of
    /// starting an unbounded run against a paid API. `0` means no limit. A
    /// normal edit leaves a handful pending; a first build, a re-chunk or an
    /// interrupted backlog leaves thousands and has to be confirmed.
    pub max_pending: usize,
}

/// Version of the *derived* chunk/vector semantics.
///
/// Bump this whenever a change alters what a stored chunk row means — chunk
/// boundaries, the text a chunk contains, or the line numbers it reports — but
/// not when only the reader changes. The incremental pass trusts
/// `(mtime, size)` to skip a file, and `doc_hash` to skip a rewrite, and both are
/// blind to "the indexer now produces different rows for the same bytes": after
/// a parser fix every document is byte-identical to what was indexed before, so
/// without a format revision the stale rows survive forever and the fix appears
/// to do nothing.
///
/// Vectors are keyed on chunk text hash, so a revision re-reads and re-chunks
/// every document while re-embedding only the chunks whose text actually
/// changed. That keeps a correctness fix from turning into a full re-embed.
///
/// Revision 3: headings come from a CommonMark parse. `# comment` lines in code
/// blocks, `#tag` lines and indented `#` stop counting, setext headings start
/// counting. Chunk text, boundaries and lines are unchanged, so only
/// `chunks.heading` and the FTS rows are rewritten and no vector is re-embedded.
pub const FORMAT_REV: &str = "3";

/// `meta` key recording the chunking strategy the whole collection was last
/// fully cut with. Absent means "built before strategies existed", i.e. the
/// historical default `Window`.
pub const CHUNK_STRATEGY_META: &str = "chunk_strategy";

/// Tokenizer stream revision for contentless `fts` rows.
///
/// Separate from `FORMAT_REV` so a tokenizer improvement refreshes only the
/// affected FTS rows in place from stored `chunks` + `docs`, without
/// re-chunking files or touching any vector.
///
/// Revision 2: uppercase abbreviation splits (`HTTPServer`) and supplementary
/// CJK planes (Ext B–I, G, H).
pub const FTS_REV: &str = "2";
pub const FTS_META: &str = "fts_rev";

/// Largest Markdown file the indexer reads. A note this size is an export or a
/// log, not a note; reading it whole (plus per-character offsets for chunking)
/// would cost several times its size in memory. Skipped files are counted in
/// `errors` and named in `first_error`, never dropped silently.
pub const MAX_DOC_BYTES: u64 = 64 * 1024 * 1024;

/// `meta` key holding the documents that failed last run, one JSON array.
///
/// A failed document must be retried even though its `(mtime, size)` and
/// `doc_hash` make it look unchanged: without this, one unreadable or non-UTF-8
/// file both blocks the format revision (because the pass "had errors") and then
/// hides behind the unchanged shortcut forever.
pub(crate) const FAILED_DOCS_META: &str = "failed_docs";
const STAT_DOCS_META: &str = "stat_docs";
const STAT_CHUNKS_META: &str = "stat_chunks";
const STAT_VECTORS_META: &str = "stat_vectors";

/// Stop the embedding pass after this many consecutive provider batch failures.
///
/// With `[index].embed_limit` defaulting to `0` (no hard cap), per-run `vhash`
/// idempotency plus this consecutive-failure breaker are what prevent a bug or
/// outage from burning requests in a loop.
pub const MAX_CONSECUTIVE_EMBED_FAILURES: usize = 3;

const MTIME_BATCH_SIZE: usize = 64;

/// `meta` key holding how many seconds the last complete run took. The next
/// background run publishes it as the `running:<start>:<est>` estimate.
pub(crate) const SYNC_LAST_SECS_META: &str = "sync_last_secs";

#[derive(Debug, Clone)]
pub(crate) struct ScannedMeta {
    pub abs: PathBuf,
    pub rel: String,
    pub size: i64,
    existing: bool,
}

pub(crate) struct Prescan {
    pub scanned: usize,
    pub known: HashMap<String, (String, FileStamp)>,
    pub remaining_retry: HashSet<String>,
    pub priority_docs: Vec<ScannedMeta>,
    pub mtime_only_docs: Vec<ScannedMeta>,
    pub vanished: Vec<String>,
    pub superseded: HashSet<String>,
    pub stat_errors: Vec<(String, String)>,
    pub ignored: Vec<String>,
    pub scan_warnings: Vec<String>,
    pub unchanged: usize,
    format: IndexFormat,
}

struct IndexFormat {
    changed: bool,
    vector_prefix: String,
    // Pausing model requests still permits local copies in the stored encoding.
    reuse: Option<(usize, String)>,
}

/// A file's size and mtime. Missing nanoseconds require a content check.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct FileStamp {
    mtime: i64,
    size: i64,
    subsec_ns: Option<u32>,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        Self {
            mtime: mtime.map_or(0, |d| d.as_secs() as i64),
            size: meta.len() as i64,
            subsec_ns: mtime.map(|d| d.subsec_nanos()),
        }
    }

    fn matches(self, known: Self) -> bool {
        self.subsec_ns.is_some() && self == known
    }
}

/// Read the `failed_docs` retry list from `meta`.
pub(crate) fn load_failed_docs(conn: &Connection) -> HashSet<String> {
    get_meta(conn, FAILED_DOCS_META)
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn open_doc(path: &Path) -> Result<(File, std::fs::Metadata)> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A replaced path must neither follow a new leaf symlink nor block
        // on a FIFO before we can check the type of the open descriptor.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).context("read")?;
    let meta = file.metadata().context("read")?;
    if !meta.is_file() {
        anyhow::bail!("not a regular file");
    }
    Ok((file, meta))
}

/// Read a regular document and its metadata from the same file descriptor.
/// The size cap also applies if the file grows after the metadata check.
pub fn read_doc_bounded(path: &Path, max_bytes: u64) -> Result<(String, FileStamp)> {
    use std::io::Read;
    let (file, meta) = open_doc(path)?;
    let mut stamp = FileStamp::from_metadata(&meta);
    if meta.len() > max_bytes {
        anyhow::bail!("{} bytes exceeds the {} byte limit; not indexed", meta.len(), max_bytes);
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf).context("read")?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!("{} bytes exceeds the {} byte limit; not indexed", buf.len(), max_bytes);
    }
    let buf_len = buf.len() as i64;
    let raw = String::from_utf8(buf).context("read: stream did not contain valid UTF-8")?;
    stamp.size = buf_len;
    Ok((raw, stamp))
}

/// Open a collection DB read-write and resolve the format under its sync lock.
fn prepare_db(plan: &IndexPlan<'_>) -> Result<(Connection, IndexFormat)> {
    let conn = open_rw(plan.db_path, plan.dims, plan.quant)?;
    let stored_strategy = get_meta(&conn, CHUNK_STRATEGY_META);
    let format_changed = get_meta(&conn, "format_rev").as_deref() != Some(FORMAT_REV)
        || stored_strategy.as_deref().unwrap_or(crate::chunk::Strategy::Window.as_str())
            != plan.chunk.strategy.as_str();

    let format = prepare_profile(&conn, plan, format_changed)?;
    // Old rows keep their epoch seconds for recency and acquire the subsecond
    // stamp on the first content check. Only the writer reads the new column.
    if !conn.column_exists(Some("main"), "docs", "mtime_subsec_ns")? {
        conn.execute("ALTER TABLE docs ADD COLUMN mtime_subsec_ns INTEGER", [])?;
    }
    // An empty index has no legacy targets to extract. Mark it before the
    // first document commit so even an interrupted build only needs resolution.
    conn.execute(
        "INSERT INTO meta(k, v) SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM docs)
         ON CONFLICT(k) DO NOTHING",
        [crate::backlink::LINKS_META, crate::backlink::LINKS_DIRTY],
    )?;
    // Documents commit independently. Invalidate the old format before the
    // first recut, even for --path, so reverting the strategy cannot hide a
    // partly migrated collection behind unchanged file stamps.
    if format_changed {
        conn.execute("DELETE FROM meta WHERE k = 'format_rev'", [])?;
    }
    Ok((conn, format))
}

fn prepare_profile(conn: &Connection, plan: &IndexPlan<'_>, changed: bool) -> Result<IndexFormat> {
    let format = |provider: &str, model: &str, dims, quant: &str| IndexFormat {
        changed,
        vector_prefix: vector_prefix(provider, model, dims),
        reuse: (provider != "none" && !model.is_empty()).then(|| (dims, quant.to_owned())),
    };
    let existing = get_meta(conn, "profile_hash");
    if plan.provider_id == "disabled" {
        anyhow::ensure!(plan.embed.is_none(), "embedding disabled for collection `{}`", plan.collection);
        // Keep the original vector space even if the global provider changed.
        // New lexical chunks must use that same key when embedding resumes.
        if existing.is_some() {
            let read = |key| get_meta(conn, key).with_context(|| format!("missing profile field {key}"));
            return Ok(format(&read("provider")?, &read("model")?, read("dims")?.parse()?, &read("quant")?));
        }
    }
    let provider = plan.profile_provider();
    let want_profile = profile_hash(provider, plan.model_id, plan.dims, plan.quant);
    if let Some(existing) = existing {
        if existing != want_profile {
            anyhow::bail!(
                "collection `{}` was built with profile {} but this run wants {}. \
                 Delete {} and re-index, or restore the previous provider settings.",
                plan.collection,
                existing.get(..12).unwrap_or(&existing),
                &want_profile[..12],
                plan.db_path.display()
            );
        }
    }
    let dims_str = plan.dims.to_string();
    let pairs = [
        ("profile_hash", want_profile.as_str()),
        ("collection", plan.collection),
        ("provider", provider),
        ("model", plan.model_id),
        ("dims", dims_str.as_str()),
        ("quant", plan.quant),
    ];
    let tx = conn.unchecked_transaction()?;
    for (k, v) in pairs {
        upsert_meta(&tx, k, v)?;
    }
    tx.commit()?;
    Ok(format(provider, plan.model_id, plan.dims, plan.quant))
}

fn publish_format(conn: &Connection, chunk: ChunkOptions) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    upsert_meta(&tx, CHUNK_STRATEGY_META, chunk.strategy.as_str())?;
    upsert_meta(&tx, FTS_META, FTS_REV)?;
    upsert_meta(&tx, "format_rev", FORMAT_REV)?;
    Ok(tx.commit()?)
}

/// Resolve and validate one vault-relative target path for `keen index --path`.
///
/// Rejects blank paths, absolute paths, `..` traversal components, symlinks
/// escaping the collection root, missing files, and directories. Returns the
/// canonical `/` vault-relative key (matching `docs.path`) and the canonical
/// absolute path.
pub fn resolve_target_path(
    vault_root: &Path,
    raw: &str,
    collection: &str,
) -> Result<(String, PathBuf)> {
    if raw.trim().is_empty() {
        anyhow::bail!("--path must not be blank");
    }
    let rel_input = Path::new(raw);
    if rel_input.is_absolute() {
        anyhow::bail!(
            "path `{raw}` must be relative to collection `{collection}`, not absolute"
        );
    }
    for comp in rel_input.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            anyhow::bail!(
                "path traversal is not allowed in `{raw}` (collection `{collection}`)"
            );
        }
    }
    let root_canon = vault_root
        .canonicalize()
        .with_context(|| format!("collection `{collection}` root {}", vault_root.display()))?;
    let candidate = root_canon.join(rel_input);
    let file_canon = candidate.canonicalize().with_context(|| {
        format!("path `{raw}` does not exist inside collection `{collection}`")
    })?;
    if !file_canon.starts_with(&root_canon) {
        anyhow::bail!(
            "path `{raw}` escapes collection `{collection}` root {}",
            vault_root.display()
        );
    }
    if !file_canon.is_file() {
        anyhow::bail!("path `{raw}` is not a regular file in collection `{collection}`");
    }
    let rel = file_canon.strip_prefix(&root_canon).context("strip vault root")?;
    Ok((crate::scan::rel_path_string(rel), file_canon))
}

/// Open the per-collection advisory sync lock (`<db>.sync`), creating it when
/// the collection has never been indexed.
fn open_sync_lock(db_path: &Path) -> Result<File> {
    let lpath = crate::autosync::sync_lock_path(db_path);
    if let Some(parent) = lpath.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    crate::autosync::open_lock_file(&lpath, true)
        .with_context(|| format!("open index lock {}", lpath.display()))
}

/// A foreground run waits for the lock: `keen index` is an explicit request,
/// and skipping it silently would look like a successful build. Report whether
/// another writer held the lock so callers can discard stale path checks.
fn lock_blocking(db_path: &Path) -> Result<(File, bool)> {
    let file = open_sync_lock(db_path)?;
    let waited = match crate::autosync::try_lock(&file) {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => crate::autosync::lock(&file).map(|()| true),
        Err(TryLockError::Error(e)) => Err(e),
    }.with_context(|| format!("acquire index lock {}", crate::autosync::sync_lock_path(db_path).display()))?;
    Ok((file, waited))
}

/// A detached run never waits for a real refresh: another refresh already owns
/// the collection, so it is skipped without an error and without touching its
/// stamp.
///
/// The one exception is the hand-off window. A parent that just decided to
/// spawn still holds the lock for a moment to publish `spawning:`, and a child
/// that lands inside it would skip a refresh nobody else is going to do. That
/// window is milliseconds long, so a bounded retry turns a lost refresh back
/// into a normal one; anything other than `spawning:` returns at once.
fn lock_background(db_path: &Path) -> Result<Option<File>> {
    const HANDOFF_TRIES: u32 = 20;
    const HANDOFF_WAIT: std::time::Duration = std::time::Duration::from_millis(25);
    let path = crate::autosync::sync_lock_path(db_path);
    for _ in 0..HANDOFF_TRIES {
        let file = open_sync_lock(db_path)?;
        match crate::autosync::try_lock(&file) {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {
                // Only `running:` proves another refresh owns the collection.
                // Anything else while the lock is held is transient: a parent
                // publishing `spawning:`, a manual run that has not stamped yet,
                // or a stamp caught mid-write (which reads as no stamp at all).
                let owned = matches!(
                    crate::autosync::stamp_on_disk(&path),
                    Some(crate::autosync::SyncStamp::Running { .. })
                );
                if owned {
                    return Ok(None);
                }
                std::thread::sleep(HANDOFF_WAIT);
            }
            Err(TryLockError::Error(e)) => {
                return Err(anyhow::Error::from(e)).with_context(|| format!("lock {}", path.display()))
            }
        }
    }
    Ok(None)
}

/// How long the last complete run took, republished as this run's ETA.
fn last_sync_secs(db_path: &Path) -> u64 {
    open_ro(db_path)
        .ok()
        .and_then(|conn| get_meta(&conn, SYNC_LAST_SECS_META))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Index (or with `force = true`, clear and rebuild) only the explicitly named
/// vault-relative path(s) in one collection, leaving every other document,
/// chunk, vector, and edge in the collection untouched.
///
/// Vault files remain strictly read-only.
pub fn index_paths(
    plan: &IndexPlan<'_>,
    raw_paths: &[String],
    force: bool,
) -> Result<IndexReport> {
    if raw_paths.is_empty() {
        anyhow::bail!("at least one --path is required");
    }
    let validate_targets = || -> Result<_> {
        let root_canon = plan.vault_root.canonicalize()
            .with_context(|| format!("collection `{}` root {}", plan.collection, plan.vault_root.display()))?;
        let mut targets = Vec::new();
        let mut seen_rel = HashSet::new();
        let mut validator = crate::scan::TargetValidator::new(&root_canon, &plan.scan, plan.collection)?;
        for raw in raw_paths {
            let (rel, abs) = resolve_target_path(&root_canon, raw, plan.collection)?;
            validator.validate(&abs, &rel)?;
            if seen_rel.insert(rel.clone()) {
                targets.push((rel, abs));
            }
        }
        Ok((root_canon, targets, seen_rel))
    };

    // Reject invalid paths before creating a new index's lock. Reuse that check
    // only if we got the lock immediately and nobody created the DB meanwhile.
    let preflight = if plan.db_path.try_exists()? { None } else { Some(validate_targets()?) };
    let (_sync_lock, waited) = lock_blocking(plan.db_path)?;
    let (root_canon, targets, mut seen_rel) = match preflight {
        Some(checked) if !waited && !plan.db_path.try_exists()? => checked,
        _ => validate_targets()?,
    };
    let mut report = IndexReport::default();
    let (conn, format) = prepare_db(plan)?;
    let fresh_db = format.changed
        && conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM docs)", [], |r| r.get::<_, bool>(0))?;
    let mut failed_set = load_failed_docs(&conn);
    let mut unchecked = Vec::new();

    // Copy moved vectors before a redirect at the old path removes them.
    // Keep caller order within each group and for forced rebuilds.
    let mut ordered = Vec::with_capacity(targets.len());
    {
        let mut stmt = conn.prepare(
            "SELECT doc_hash, mtime, size, mtime_subsec_ns FROM docs WHERE path = ?1 AND active = 1",
        )?;
        for (rel, abs) in targets {
            let known: Option<(String, FileStamp)> = stmt.query_row([rel.as_str()], |r| {
                Ok((r.get(0)?, FileStamp { mtime: r.get(1)?, size: r.get(2)?, subsec_ns: r.get(3)? }))
            }).optional()?;
            ordered.push((rel, abs, known));
        }
    }
    if !force && format.reuse.is_some() {
        ordered.sort_by_key(|(_, _, known)| known.is_some());
    }
    for (rel, abs, known) in &ordered {
        report.scanned += 1;

        let meta = match std::fs::metadata(abs) {
            Ok(m) => m,
            Err(e) => {
                report.errors += 1;
                let why = format!("stat: {e}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
                continue;
            }
        };
        let stamp = FileStamp::from_metadata(&meta);

        let must_retry = failed_set.contains(rel);

        if !force && !must_retry {
            if let Some((_, known_stamp)) = known {
                if stamp.matches(*known_stamp) && !format.changed {
                    if plan.embed.is_some() {
                        unchecked.push(rel);
                    }
                    report.unchanged += 1;
                    continue;
                }
            }
        }
        let (raw, stamp) = match read_doc_bounded(abs, MAX_DOC_BYTES) {
            Ok(v) => v,
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
                continue;
            }
        };
        let doc_hash = doc_hash_of(&raw);

        if let Some((hash, _)) = known {
            if !force && *hash == doc_hash && !format.changed && !must_retry {
                if let Err(e) = conn.execute(
                    UPDATE_STAMP_SQL,
                    params![rel, stamp.mtime, stamp.size, stamp.subsec_ns],
                ) {
                    report.errors += 1;
                    report.first_error.get_or_insert(format!("{rel}: refresh mtime: {e}"));
                    report.failed_paths.push((rel.clone(), format!("refresh mtime: {e}")));
                    failed_set.insert(rel.clone());
                } else {
                    failed_set.remove(rel);
                }
                report.unchanged += 1;
                continue;
            }
            report.updated += 1;
        } else {
            report.indexed += 1;
        }
        let doc = parse_header(rel, &raw, stamp.mtime, stamp.size, doc_hash);
        match write_document(&conn, doc, stamp.subsec_ns, &mut report, plan, &format, force) {
            Ok((written, reused)) => {
                report.chunks_written += written;
                report.chunks_reused += reused;
                failed_set.remove(rel);
            }
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{rel}: {why}"));
                report.failed_paths.push((rel.clone(), why));
                failed_set.insert(rel.clone());
            }
        }
    }

    if !unchecked.is_empty() {
        let paths = serde_json::to_string(&unchecked)?;
        for rel in MissingVectors::only(&paths).pending_paths(&conn)? {
            if !pending_readable(&root_canon, &rel, &mut report) {
                failed_set.insert(rel);
            }
        }
    }
    let failed_json = serde_json::to_string(&failed_set)?;
    upsert_meta(&conn, FAILED_DOCS_META, &failed_json)?;

    // Embed ONLY chunks belonging to the targeted path(s), so a targeted
    // refresh never touches unrelated pending backlogs in the collection.
    if let Some(pass) = &plan.embed {
        seen_rel.retain(|path| !failed_set.contains(path));
        let targets_json = serde_json::to_string(&seen_rel)?;
        let missing = MissingVectors::only(&targets_json);
        let waiting = missing.count(&conn)?;
        if pass.max_pending > 0 && waiting > pass.max_pending {
            report.embed_skipped = Some(format!(
                "{waiting} chunk(s) in the targeted path(s) are waiting for a vector, above the limit of {}; \
                 nothing was sent to the provider.",
                pass.max_pending
            ));
        } else if waiting > 0 {
            report.embedded = embed_missing(
                &conn,
                pass,
                plan.dims,
                plan.quant,
                &missing,
                !force,
                &mut report,
            )?;
        }
    }
    if plan.embed_enabled() {
        report.pending_chunks = pending_chunks(&conn, &failed_json)?;
    }

    if report.indexed + report.updated + report.embedded > 0 || get_meta(&conn, "built_at").is_none()
    {
        upsert_meta(&conn, "built_at", &now_iso())?;
    }

    finalize_links(&conn, &mut report, Some(plan.vault_root))?;
    if fresh_db {
        publish_format(&conn, plan.chunk)?;
    }
    refresh_cached_stats(&conn)?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(report)
}

/// Index (or refresh) one whole collection and leave `<db>.sync` describing
/// what happened, so the next search can decide in O(1) whether a detached
/// refresh is worth launching.
///
/// [`IndexMode::Manual`] waits for the lock and checkpoints with `TRUNCATE`.
/// [`IndexMode::Background`] never waits: a
/// collection another refresh already owns is skipped silently
/// (`IndexReport::skipped`), the WAL is only checkpointed with `PASSIVE` so
/// concurrent readers are never blocked. In both modes, scan problems are
/// returned in [`IndexReport::scan_warnings`] with no stderr side effects.
pub fn index_collection(plan: &IndexPlan<'_>, mode: IndexMode) -> Result<IndexReport> {
    let lock = match mode {
        IndexMode::Manual => Some(lock_blocking(plan.db_path)?.0),
        IndexMode::Background => lock_background(plan.db_path)?,
    };
    match lock {
        Some(mut file) => index_collection_locked(plan, mode, &mut file),
        None => Ok(IndexReport { skipped: true, ..Default::default() }),
    }
}

/// Hold the normal collection lock while checking index ownership and
/// publishing its config as part of `keen init`.
pub struct ManualIndexLock<'a> {
    db_path: &'a Path,
    file: File,
}

impl<'a> ManualIndexLock<'a> {
    pub fn acquire(db_path: &'a Path) -> Result<Self> {
        Ok(Self { db_path, file: lock_blocking(db_path)?.0 })
    }

    pub fn index(&mut self, plan: &IndexPlan<'_>) -> Result<IndexReport> {
        anyhow::ensure!(plan.db_path == self.db_path, "collection lock does not match index path");
        index_collection_locked(plan, IndexMode::Manual, &mut self.file)
    }
}

/// A collection's sync lock, already taken for a detached batch that will
/// index it later, so a slow earlier collection cannot leave it unlocked past
/// the spawning window.
pub struct BackgroundLock {
    file: File,
}

/// Take one collection's lock for a detached batch and publish `running:` at
/// once. `Ok(None)` means another refresh already owns it.
pub fn try_acquire_background_lock(db_path: &Path) -> Result<Option<BackgroundLock>> {
    use crate::autosync::{now_millis, stamp_running, write_stamp};
    let Some(mut file) = lock_background(db_path)? else {
        return Ok(None);
    };
    write_stamp(&mut file, &stamp_running(now_millis(), last_sync_secs(db_path)))?;
    Ok(Some(BackgroundLock { file }))
}

/// Index a collection whose lock [`try_acquire_background_lock`] already took.
pub fn index_collection_with_lock(plan: &IndexPlan<'_>, mut lock: BackgroundLock) -> Result<IndexReport> {
    index_collection_locked(plan, IndexMode::Background, &mut lock.file)
}

fn index_collection_locked(
    plan: &IndexPlan<'_>,
    mode: IndexMode,
    lock: &mut File,
) -> Result<IndexReport> {
    use crate::autosync::{now_millis, stamp_backoff, stamp_clean, stamp_running, write_stamp};

    let started = Instant::now();
    // Stamped again here, so a pre-locked collection restarts its own ETA when
    // its turn begins.
    write_stamp(lock, &stamp_running(now_millis(), last_sync_secs(plan.db_path)))?;

    let outcome = run_full_index(plan, mode);
    let stamp = match &outcome {
        Ok((report, conn)) => {
            let text = match backoff_reason(plan, report) {
                Some(reason) => stamp_backoff(now_millis(), reason),
                None => {
                    // Statistics can also make selective vector plans slower.
                    // Opt in per manual batch, after all document commits.
                    if mode == IndexMode::Manual && report.indexed + report.updated >= 2
                        && std::env::var_os("KEEN_OPTIMIZE").as_deref() == Some(std::ffi::OsStr::new("1"))
                    {
                        let _ = conn.execute_batch("PRAGMA optimize");
                    }
                    upsert_meta(conn, SYNC_LAST_SECS_META, &started.elapsed().as_secs().to_string())?;
                    stamp_clean(now_millis())
                }
            };
            checkpoint(conn, mode);
            text
        }
        Err(_) => stamp_backoff(now_millis(), "error"),
    };
    write_stamp(lock, &stamp)?;
    outcome.map(|(report, _)| report)
}

/// The reason a completed run leaves a `backoff:` stamp, or `None` when the
/// index is clean and the next search may sit out the cooldown.
fn backoff_reason(plan: &IndexPlan<'_>, report: &IndexReport) -> Option<&'static str> {
    if report.errors > 0 {
        // The consecutive-failure breaker also bumps `errors`, so a provider
        // outage lands here rather than in the spend-guard branch below.
        Some("error")
    } else if report.embed_skipped.is_some() {
        // The spend guard declined the pass: re-running it on every query would
        // be exactly the runaway it exists to prevent.
        Some("embed_limit")
    } else if plan.embed.is_none() && plan.embed_enabled() && report.pending_chunks > 0 {
        // `--no-embed` on a collection that wants vectors. A lexical search
        // respects the cooldown; a hybrid one may bypass this single backoff
        // and pay for the backlog.
        Some("embed_deferred")
    } else {
        None
    }
}

fn checkpoint(conn: &Connection, mode: IndexMode) {
    // TRUNCATE resets the WAL, which is right for a foreground run nobody is
    // reading from; PASSIVE never blocks the readers a background refresh runs
    // alongside.
    let pragma = match mode {
        IndexMode::Manual => "PRAGMA wal_checkpoint(TRUNCATE);",
        IndexMode::Background => "PRAGMA wal_checkpoint(PASSIVE);",
    };
    let _ = conn.execute_batch(pragma);
}

/// Scan, diff and write one collection. Returns the report together with the
/// open connection so the caller can record `sync_last_secs` and checkpoint
/// before the stamp is published.
fn run_full_index(plan: &IndexPlan<'_>, mode: IndexMode) -> Result<(IndexReport, Connection)> {
    let scan_report = crate::scan::scan_report_in(plan.vault_root, &plan.scan, None, mode == IndexMode::Manual);
    if let Some(err) = &scan_report.walk_error {
        anyhow::bail!("incomplete vault scan: {err}");
    }
    let (conn, format) = prepare_db(plan)?;

    if !format.changed {
        refresh_fts_if_needed(&conn)?;
    }
    let remaining_retry = load_failed_docs(&conn);
    let mut known = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT path, doc_hash, mtime, size, mtime_subsec_ns FROM docs WHERE active = 1",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                FileStamp { mtime: r.get(2)?, size: r.get(3)?, subsec_ns: r.get(4)? },
            ))
        })?;
        for row in rows {
            let (path, hash, stamp) = row?;
            known.insert(path, (hash, stamp));
        }
    }

    let files = scan_report.files;
    let total_files = files.len();
    let mut seen: HashSet<String> = HashSet::with_capacity(total_files);
    let mut priority_docs: Vec<ScannedMeta> = Vec::new();
    let mut mtime_only_docs: Vec<ScannedMeta> = Vec::new();
    let mut stat_errors: Vec<(String, String)> = Vec::new();
    let mut unchanged = 0usize;

    for f in files {
        seen.insert(f.rel.clone());
        let meta = match std::fs::metadata(&f.abs) {
            Ok(m) => m,
            Err(e) => {
                stat_errors.push((f.rel, format!("stat: {e}")));
                continue;
            }
        };
        let stamp = FileStamp::from_metadata(&meta);
        let must_retry = remaining_retry.contains(&f.rel);
        let known_stat = known.get(&f.rel).map(|(_, known_stamp)| *known_stamp);
        let scanned = ScannedMeta { abs: f.abs, rel: f.rel, size: stamp.size, existing: known_stat.is_some() };
        match known_stat {
            // Same bytes and same stamp: nothing to read. A changed mtime with
            // an unchanged size is the mtime-storm case, verified after the
            // real work so a storm can never delay a new note.
            Some(known_stamp) if !must_retry && !format.changed => {
                if stamp.matches(known_stamp) {
                    unchanged += 1;
                } else if known_stamp.size == stamp.size {
                    mtime_only_docs.push(scanned);
                } else {
                    priority_docs.push(scanned);
                }
            }
            _ => priority_docs.push(scanned),
        }
    }
    // A short redirect must not discard the source vector before its new path can copy it.
    let key = |f: &ScannedMeta| (format.reuse.is_some() && f.existing, f.size);
    priority_docs.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.rel.cmp(&b.rel)));

    let mut vanished: Vec<String> = known
        .keys()
        .filter(|p| !seen.contains(*p))
        .cloned()
        .collect();
    vanished.sort();

    let prescan = Prescan {
        scanned: total_files,
        known,
        remaining_retry,
        priority_docs,
        mtime_only_docs,
        vanished,
        superseded: scan_report.superseded,
        stat_errors,
        ignored: scan_report.ignored,
        scan_warnings: scan_report.warnings,
        unchanged,
        format,
    };
    let report = run_prescan_plan(&conn, plan, prescan)?;
    Ok((report, conn))
}

const UPDATE_STAMP_SQL: &str = "UPDATE docs SET mtime=?2, size=?3, mtime_subsec_ns=?4 WHERE path=?1";

fn flush_mtime_batch(
    conn: &Connection,
    batch: &mut Vec<(String, FileStamp)>,
    mtime_refreshed: &mut usize,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(UPDATE_STAMP_SQL)?;
        for (rel, stamp) in batch.iter() {
            stmt.execute(params![rel, stamp.mtime, stamp.size, stamp.subsec_ns])?;
        }
    }
    tx.commit()?;
    *mtime_refreshed += batch.len();
    batch.clear();
    Ok(())
}

fn run_prescan_plan(
    conn: &Connection,
    plan: &IndexPlan<'_>,
    mut prescan: Prescan,
) -> Result<IndexReport> {
    let mut report = IndexReport {
        scanned: prescan.scanned,
        unchanged: prescan.unchanged,
        ignored_by_ignore_files: std::mem::take(&mut prescan.ignored),
        scan_warnings: std::mem::take(&mut prescan.scan_warnings),
        ..Default::default()
    };

    for (rel, why) in &prescan.stat_errors {
        prescan.known.remove(rel);
        report.errors += 1;
        report.first_error.get_or_insert(format!("{rel}: {why}"));
        report.failed_paths.push((rel.clone(), why.clone()));
    }

    let mut mtime_batch = Vec::new();

    // Verify same-size mtime changes last so a stamp storm cannot delay edits.
    for f in prescan.priority_docs.iter().chain(&prescan.mtime_only_docs) {
        // Leave only stamp-skipped documents in the map for the embedding check.
        let known_entry = prescan.known.remove(&f.rel);
        if f.size as u64 > MAX_DOC_BYTES {
            report.errors += 1;
            let why = format!("{} bytes exceeds the {} byte limit; not indexed", f.size, MAX_DOC_BYTES);
            report.first_error.get_or_insert(format!("{}: {why}", f.rel));
            report.failed_paths.push((f.rel.clone(), why));
            continue;
        }
        let must_retry = prescan.remaining_retry.contains(&f.rel);
        let (raw, stamp) = match read_doc_bounded(&f.abs, MAX_DOC_BYTES) {
            Ok(v) => v,
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                report.failed_paths.push((f.rel.clone(), why));
                continue;
            }
        };

        let doc_hash = doc_hash_of(&raw);
        if let Some((known_hash, _)) = &known_entry {
            if !must_retry && !prescan.format.changed && *known_hash == doc_hash {
                mtime_batch.push((f.rel.clone(), stamp));
                report.unchanged += 1;
                if mtime_batch.len() >= MTIME_BATCH_SIZE {
                    flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
                }
                continue;
            }
        }

        flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;
        let doc = parse_header(&f.rel, &raw, stamp.mtime, stamp.size, doc_hash);
        let is_update = known_entry.is_some();
        match write_document(conn, doc, stamp.subsec_ns, &mut report, plan, &prescan.format, false) {
            Ok((written, reused)) => {
                if is_update {
                    report.updated += 1;
                } else {
                    report.indexed += 1;
                }
                report.chunks_written += written;
                report.chunks_reused += reused;
            }
            Err(e) => {
                report.errors += 1;
                let why = format!("{e:#}");
                report.first_error.get_or_insert(format!("{}: {why}", f.rel));
                report.failed_paths.push((f.rel.clone(), why));
            }
        }
    }

    flush_mtime_batch(conn, &mut mtime_batch, &mut report.mtime_refreshed)?;

    // A stamp-skipped release can still fail this check. Find out before retiring its predecessor.
    let estimate = if plan.embed.is_some() { pending_estimate(conn)? } else { 0 };
    let check_limit = plan.embed.as_ref().is_some_and(|pass| pass.max_pending > 0)
        && (estimate > 0 || !report.failed_paths.is_empty());
    if prescan.unchanged > 0 && (estimate > 0 || check_limit) {
        for rel in MissingVectors::excluding("[]").pending_paths(conn)? {
            if prescan.known.contains_key(&rel) && prescan.vanished.binary_search(&rel).is_err() {
                pending_readable(plan.vault_root, &rel, &mut report);
            }
        }
    }

    // Only eligible predecessors of a failed release stay searchable.
    let mut failed_releases: HashMap<&str, &str> = HashMap::new();
    if !prescan.superseded.is_empty() && !prescan.vanished.is_empty() {
        failed_releases.extend(report.failed_paths.iter().filter_map(|(p, _)| crate::scan::release_parts(p)));
    }
    let mut retained = Vec::new();
    for path in &prescan.vanished {
        let shadowed = !failed_releases.is_empty() && crate::scan::release_parts(path).is_some_and(|(base, version)| {
            failed_releases.get(base).is_some_and(|failed| crate::scan::compare_versions(failed, version).is_gt())
        });
        if shadowed && prescan.superseded.contains(path) {
            retained.push(path);
            continue;
        }
        delete_document(conn, path)?;
        report.removed += 1;
    }

    // Remember which documents failed, so the next pass retries them instead of
    // trusting their `(mtime, size)` / `doc_hash` shortcuts.
    let mut excluded: Vec<_> = report.failed_paths.iter().map(|(p, _)| p).collect();
    let mut excluded_json = serde_json::to_string(&excluded)?;
    upsert_meta(conn, FAILED_DOCS_META, &excluded_json)?;
    // Retained releases were not scanned. Never send their cached text or
    // count it against the budget, and only report actual failures to doctor.
    if !retained.is_empty() {
        excluded.extend(retained);
        excluded_json = serde_json::to_string(&excluded)?;
    }

    if let Some(pass) = &plan.embed {
        let missing = MissingVectors::excluding(&excluded_json);
        let (waiting, chars) = if check_limit {
            missing.totals(conn)?
        } else {
            (estimate, 0)
        };
        if pass.max_pending > 0 && waiting > pass.max_pending {
            report.pending_chunks = waiting;
            report.embed_skipped = Some(format!(
                "{waiting} chunks are waiting for a vector (about {chars} characters), above the limit of {}; \
                 nothing was sent to the provider. Re-run with the embed limit raised or removed to confirm.",
                pass.max_pending
            ));
        } else if waiting > 0 {
            report.embedded = embed_missing(
                conn,
                pass,
                plan.dims,
                plan.quant,
                &missing,
                true,
                &mut report,
            )?;
            report.pending_chunks = pending_chunks(conn, &excluded_json)?;
        }
    } else if plan.embed_enabled() {
        report.pending_chunks = pending_chunks(conn, &excluded_json)?;
    }

    // `built_at` is the time the index content last changed, not the time a
    // new file last appeared.
    if report.indexed + report.updated + report.removed + report.embedded > 0
        || get_meta(conn, "built_at").is_none()
    {
        upsert_meta(conn, "built_at", &now_iso())?;
    }

    finalize_links(conn, &mut report, Some(plan.vault_root))?;
    publish_format(conn, plan.chunk)?;
    if report.indexed + report.updated + report.removed + report.embedded > 0
        || read_cached_stats(conn).is_none()
    {
        refresh_cached_stats(conn)?;
    }

    Ok(report)
}

/// Commit the need to resolve edges with each document change. Missing and
/// older revisions must still trigger a full target backfill.
fn mark_links_dirty(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    use crate::backlink::{LINKS_DIRTY, LINKS_META, LINKS_REV};
    tx.prepare_cached("UPDATE meta SET v = ?1 WHERE k = ?2 AND v = ?3")?
        .execute([LINKS_DIRTY, LINKS_META, LINKS_REV])?;
    Ok(())
}

/// Resolve the backlink edge table once per run when anything changed or the
/// index predates `links_rev`. Idle runs keep their existing edges in O(1).
///
/// On a `links_rev` upgrade the source documents are still on disk, so backfill
/// re-reads their real wikilinks (code fences excluded) rather than trusting the
/// reconstructed chunk text — without touching a single vector.
fn finalize_links(conn: &Connection, report: &mut IndexReport, vault_root: Option<&Path>) -> Result<()> {
    let links_meta = get_meta(conn, crate::backlink::LINKS_META);
    let needs_links = report.indexed + report.updated + report.removed > 0
        || links_meta.as_deref() != Some(crate::backlink::LINKS_REV);
    if !needs_links {
        report.links_resolved = crate::backlink::count_links(conn);
        return Ok(());
    }
    let res = crate::backlink::backfill_targets_if_needed_from_vault(conn, vault_root).and_then(|_| {
        upsert_meta(conn, crate::backlink::LINKS_META, crate::backlink::LINKS_DIRTY)?;
        crate::backlink::rebuild_links(conn)
    });
    match res {
        Ok(n) => report.links_resolved = n,
        Err(e) => {
            report.errors += 1;
            report.first_error.get_or_insert(format!("links: {e:#}"));
        }
    }
    Ok(())
}

/// Write one document: replace its chunks, reuse vectors whose `vhash` already
/// exists anywhere in this collection database.
///
/// The rewrite is a *diff by `chunk_id`*, not a delete-and-reinsert. A chunk id
/// is `hash(path, seq, text)`, so an id that survives has identical text: its
/// row, its `vec` row and its `vectors` row stay exactly where they are and only
/// the fields that can legitimately differ (line numbers, heading, frontmatter
/// metadata, and the FTS row built from them) are refreshed. A header-only edit
/// of a 2,000-note collection therefore touches no vector at all. Only ids that
/// vanished are deleted, and only ids that are new are inserted.
///
/// A format change forces the FTS refresh for surviving chunks even when none of
/// its inputs changed: a format revision may change how those inputs are
/// tokenized.
fn write_document(
    conn: &Connection,
    mut doc: Doc,
    mtime_subsec_ns: Option<u32>,
    report: &mut IndexReport,
    plan: &IndexPlan<'_>,
    format: &IndexFormat,
    force: bool,
) -> Result<(usize, usize)> {
    if let Some(w) = &doc.frontmatter_warning {
        report.frontmatter_warnings += 1;
        report.first_frontmatter_warning.get_or_insert_with(|| format!("{}: {w}", doc.path));
    }
    let (mut chunks, wikilinks, heading) = chunk_body_with_links(&doc.path, &doc.body, plan.chunk);
    doc.title = heading.or(doc.title);
    // Chunk offsets are body-relative; shift them into file coordinates so a
    // reported `line_start` can actually be opened at that line.
    let shift = doc.body_first_line.saturating_sub(1);
    if shift > 0 {
        for c in &mut chunks {
            c.line_start += shift;
            c.line_end += shift;
        }
    }

    // What this document currently holds: id, stored line range / heading /
    // metadata, and whether the chunk has its vector.
    struct Old {
        id: i64,
        line_start: i64,
        line_end: i64,
        heading: Option<String>,
        meta_json: String,
        has_vector: bool,
    }
    let mut old: HashMap<String, Old> = HashMap::new();
    let mut removed_cids: Vec<(String, i64)> = Vec::new();
    if !force {
        let mut stmt = conn.prepare(&format!(
            "SELECT c.chunk_id, c.id, c.line_start, c.line_end, c.heading, c.meta_json, {}
               FROM chunks c LEFT JOIN vectors v ON v.chunk_id=c.chunk_id WHERE c.path = ?1",
            crate::vector::has_vector_sql("v.rowid")
        ))?;
        let rows = stmt.query_map([doc.path.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Old {
                    id: r.get(1)?,
                    line_start: r.get(2)?,
                    line_end: r.get(3)?,
                    heading: r.get(4)?,
                    meta_json: r.get(5)?,
                    has_vector: r.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (cid, o) = row?;
            old.insert(cid, o);
        }
        let keep: HashSet<&str> = chunks.iter().map(|c| c.chunk_id.as_str()).collect();
        for (cid, o) in &old {
            if !keep.contains(cid.as_str()) {
                removed_cids.push((cid.clone(), o.id));
            }
        }
    }

    let mut reused = 0usize;
    let mut written = 0usize;

    let tx = conn.unchecked_transaction()?;

    // The previous title is an input of every FTS row of this document.
    let old_title: Option<Option<String>> = tx
        .query_row("SELECT title FROM docs WHERE path = ?1", [doc.path.as_str()], |r| r.get(0))
        .optional()
        .context("read the previous title")?;
    let title_changed = old_title.as_ref().map(|t| t != &doc.title).unwrap_or(true);

    // Upsert the document row first: the incremental pass keys off it, and a
    // document with zero chunks still has to be recorded or it will be
    // re-read on every run.
    tx.execute(
        "INSERT INTO docs(path, title, doc_hash, mtime, size, active, indexed_at, mtime_subsec_ns)
         VALUES(?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)
         ON CONFLICT(path) DO UPDATE SET
            title = excluded.title,
            doc_hash = excluded.doc_hash,
            mtime = excluded.mtime,
            size = excluded.size,
            active = 1,
             indexed_at = excluded.indexed_at,
             mtime_subsec_ns = excluded.mtime_subsec_ns",
        params![
            doc.path,
            doc.title,
            doc.doc_hash,
            doc.mtime,
            doc.size,
            now_iso(),
            mtime_subsec_ns,
        ],
    )?;

    let mut own_vectors: HashMap<String, Vec<u8>> = HashMap::new();
    if force {
        // Forced single-document rebuild: clear ONLY this document's own chunks,
        // FTS rows, vector map rows, and stored vector rows; never touch vectors
        // belonging to other documents.
        delete_chunk_rows(&tx, &doc.path)?;
    } else {
        // Stash the vectors of the chunks about to be deleted so moved chunks
        // keep their embeddings without re-calling the provider.
        if let Some((dims, quant)) = &format.reuse {
            for (cid, _) in &removed_cids {
                if let Some((h, blob)) = crate::vector::stored_for_chunk(&tx, cid, *dims, quant)? {
                    own_vectors.insert(h, blob);
                }
            }
        }
        for (cid, rowid) in &removed_cids {
            delete_chunk(&tx, *rowid, cid)?;
        }
    }

    let fields = FtsFields { path: &doc.path, title: doc.title.as_deref(), metadata: &doc.frontmatter,
        tags: doc.frontmatter.tags.join(" ") };
    // Go through Value to keep the stored key order stable on old indexes.
    let meta_json = serde_json::to_value(&doc.frontmatter)?.to_string();

    for chunk in chunks.iter() {
        written += 1;
        if let Some(o) = old.get(&chunk.chunk_id) {
            // Same id, same text. Split the old coarse `unchanged` into the two
            // inputs that can actually differ, because they must not be treated
            // alike:
            //
            // * `lines_changed` — a pure line-number shift (e.g. blank lines
            //   added above the body) changes only `line_start`/`line_end`.
            // * `fts_fields_changed` — a change to the heading or to the
            //   frontmatter metadata that feeds the FTS breadcrumb.
            //
            // The FTS row stores no line numbers: its columns are
            // path/title/heading/breadcrumb(path,heading,date,meta_summary)+text/
            // tags, and a surviving `chunk_id` means path, seq and text are
            // byte-identical (`chunk_id = hash(path, seq, text_hash)`). So a pure
            // line shift leaves the FTS row's inputs untouched and must skip the
            // DELETE+insert entirely; otherwise every shift plants a useless
            // `contentless_delete` tombstone that a later `optimize` would have to
            // reap. `meta_json` fully covers tags/status/confidence/source_type/
            // date/updated/valid_from/valid_until/extra, so `fts_fields_changed`
            // stays a strict superset test for the metadata-derived FTS content.
            let lines_changed = o.line_start != chunk.line_start as i64
                || o.line_end != chunk.line_end as i64;
            let fts_fields_changed = o.heading != chunk.heading || o.meta_json != meta_json;
            if lines_changed || fts_fields_changed {
                tx.execute(
                    "UPDATE chunks SET line_start = ?2, line_end = ?3, heading = ?4, meta_json = ?5
                      WHERE id = ?1",
                    params![o.id, chunk.line_start as i64, chunk.line_end as i64, chunk.heading, meta_json],
                )
                .with_context(|| format!("refresh chunk {}", chunk.chunk_id))?;
            }
            // FTS is rebuilt from title/heading/metadata only. A pure line shift
            // never reaches this branch, so the tombstone count says at zero.
            // Never call FTS5 `optimize`/`merge` here: the whole point of the
            // subtraction above is that no compaction is needed at all.
            if format.changed || title_changed || fts_fields_changed {
                tx.execute("DELETE FROM fts WHERE rowid = ?1", [o.id])
                    .with_context(|| format!("delete fts row of {}", chunk.chunk_id))?;
                fields.insert(&tx, o.id, &chunk.chunk_id, chunk.heading.as_deref(), &chunk.text)?;
            }
            if o.has_vector {
                reused += 1;
            }
            continue;
        }

        let vhash = hash_with_prefix(&format.vector_prefix, &chunk.text_hash);
        let rowid = insert_chunk(&tx, &doc, chunk, &meta_json)?;
        fields.insert(&tx, rowid, &chunk.chunk_id, chunk.heading.as_deref(), &chunk.text)?;
        // Older indexes can map a chunk to a different vector rowid. Never
        // displace one of those rows when a new chunk gets that numeric id.
        let rowid = tx.query_row(
            "INSERT INTO vectors(rowid, chunk_id, vhash)
             VALUES((SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM vectors WHERE rowid=?1)), ?2, ?3)
             RETURNING rowid",
            params![rowid, chunk.chunk_id, vhash],
            |r| r.get::<_,i64>(0),
        )?;

        if let Some((dims, quant)) = format.reuse.as_ref().filter(|_| !force) {
            // Look up identical content by hash, then check the stash of this
            // document's removed chunks. Without either, leave the map pending.
            let existing = crate::vector::find_reusable(&tx, &vhash, *dims, quant)
                .context("look up a reusable vector")?;
            if let Some(blob) = existing.as_ref().or_else(|| own_vectors.get(&vhash)) {
                crate::vector::store_blob(&tx, rowid, blob, quant)
                    .with_context(|| format!("copy vector for chunk {}", chunk.chunk_id))?;
                reused += 1;
            }
        }
    }

    // Link edges are derived from the source body the chunker already parsed, so
    // recording them costs no provider call and invalidates no vector. Only the
    // raw targets are stored here; resolving them needs the full document set
    // and happens once per index run (`rebuild_links`).
    crate::backlink::write_document_targets_with_wikilinks(&tx, &doc.path, &wikilinks, &meta_json)?;
    mark_links_dirty(&tx)?;
    clear_cached_stats(&tx)?;
    tx.commit()?;
    Ok((written, reused))
}

impl IndexPlan<'_> {
    fn embed_enabled(&self) -> bool {
        !matches!(self.provider_id, "none" | "disabled") && !self.model_id.is_empty()
    }

    fn profile_provider(&self) -> &str {
        match self.provider_id {
            "disabled" if self.model_id.is_empty() => "none",
            "disabled" => "openai-compatible",
            provider => provider,
        }
    }
}

/// Permission changes do not affect (mtime, size). Before budgeting a deferred
/// embedding, check that we can still open its source without reading it again.
fn pending_readable(root: &Path, rel: &str, report: &mut IndexReport) -> bool {
    if let Err(err) = open_doc(&root.join(rel)) {
        let why = format!("{err:#}");
        report.first_error.get_or_insert(format!("{rel}: {why}"));
        report.failed_paths.push((rel.to_owned(), why));
        report.errors += 1;
        report.unchanged -= 1;
        return false;
    }
    true
}

/// Cheap backlog estimate. Orphaned `vec` rows can hide missing embeddings,
/// so a positive spend limit must be checked against the dispatch query.
fn pending_estimate(conn: &Connection) -> Result<usize> {
    let chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let vectors = crate::vector::count_vectors(conn)?;
    Ok((chunks - vectors).max(0) as usize)
}

fn pending_chunks(conn: &Connection, failed: &str) -> Result<usize> {
    if failed == "[]" {
        pending_estimate(conn)
    } else {
        MissingVectors::excluding(failed).count(conn)
    }
}

/// Compute embeddings for chunks that do not have a vector row yet.
///
/// Reads happen first, the HTTP batch happens outside any transaction, and only
/// the finished vectors are written — so a network failure leaves the index in a
/// valid state with fewer vectors, never with half-written rows.
///
/// Two built-in anti-runaway guards protect paid endpoints even when
/// `max_pending == 0`:
/// 1. **Per-run `vhash` idempotency**: a content hash is never sent to the
///    provider twice in the same run; duplicate chunks in the same batch or
///    later rounds copy the vector locally instead.
/// 2. **Consecutive-failure circuit breaker**: after
///    [`MAX_CONSECUTIVE_EMBED_FAILURES`] consecutive batch failures, the pass
///    aborts immediately and records the reason in `report.embed_skipped`.
fn embed_missing(
    conn: &Connection,
    pass: &EmbedPass<'_>,
    dims: usize,
    quant: &str,
    missing: &MissingVectors<'_>,
    allow_cross_doc_reuse: bool,
    report: &mut IndexReport,
) -> Result<usize> {
    let concurrency = pass.concurrency.clamp(1, 16);
    let batch = pass.embedder.batch_size();
    let mut total = 0usize;
    // Keyset cursor: chunks that could not be embedded this run are skipped, not
    // retried in a loop, and picked up by the next run.
    let mut after = 0i64;
    // Maps each `vhash` dispatched in this run to `Some(written_rowid)` once
    // persisted, or `None` while in-flight / if its batch failed.
    let mut seen_vhashes: HashMap<String, Option<i64>> = HashMap::new();
    let mut consecutive_failures = 0usize;
    let mut stats_cleared = false;

    struct UniqueItem {
        vhash: String,
        text: String,
        rowids: Vec<i64>,
    }

    loop {
        // Pull a round's worth of work, then embed it in parallel. Reading and
        // writing stay on this thread; only the HTTP calls are concurrent, so
        // there is no database threading to reason about.
        let want = batch * concurrency;
        let pending = missing.for_embedding(conn, &mut after, want)?;
        if pending.is_empty() { break; }

        let mut unique: Vec<UniqueItem> = Vec::new();
        let mut round_idx: HashMap<String, usize> = HashMap::new();
        for (rowid, cid, text, vhash) in pending {
            if let Some(&idx) = round_idx.get(&vhash) {
                unique[idx].rowids.push(rowid);
                continue;
            }
            if let Some(in_run_src) = seen_vhashes.get(&vhash) {
                // Already dispatched earlier in this run: never call the
                // provider a second time. Copy ONLY from the row written in
                // this run (so `--force` never copies another doc's old vector,
                // and a failed earlier batch stays pending).
                if let Some(src) = *in_run_src {
                    if let Some(blob) = crate::vector::read_blob(conn, src)? {
                        if !stats_cleared {
                            clear_cached_stats(conn)?;
                            stats_cleared = true;
                        }
                        crate::vector::store_blob(conn, rowid, &blob, quant)
                            .with_context(|| format!("reuse in-run vector for chunk {cid}"))?;
                        report.chunks_reused += 1;
                    }
                }
                continue;
            }
            if allow_cross_doc_reuse {
                if let Some(blob) = crate::vector::find_reusable(conn, &vhash, dims, quant)? {
                    if !stats_cleared {
                        clear_cached_stats(conn)?;
                        stats_cleared = true;
                    }
                    crate::vector::store_blob(conn, rowid, &blob, quant)
                        .with_context(|| format!("reuse stored vector for chunk {cid}"))?;
                    seen_vhashes.insert(vhash, Some(rowid));
                    report.chunks_reused += 1;
                    continue;
                }
            }
            seen_vhashes.insert(vhash.clone(), None);
            round_idx.insert(vhash.clone(), unique.len());
            unique.push(UniqueItem { vhash, text, rowids: vec![rowid] });
        }
        if unique.is_empty() {
            continue;
        }

        let groups: Vec<&[UniqueItem]> = unique.chunks(batch).collect();
        let results: Vec<Result<Vec<Vec<f32>>>> = if groups.len() == 1 || concurrency == 1 {
            groups
                .iter()
                .map(|group| {
                    let texts: Vec<String> = group.iter().map(|u| u.text.clone()).collect();
                    pass.embedder.embed_documents(&texts)
                })
                .collect()
        } else {
            std::thread::scope(|sc| {
                let mut handles = Vec::with_capacity(groups.len());
                for group in &groups {
                    let embedder = pass.embedder;
                    let texts: Vec<String> = group.iter().map(|u| u.text.clone()).collect();
                    handles.push(sc.spawn(move || embedder.embed_documents(&texts)));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("embedding worker panicked"))))
                    .collect()
            })
        };

        let mut tripped = false;
        for (group, result) in groups.iter().zip(results) {
            // Encode before writing. A valid prefix can still quantize to
            // zero. Only that batch stays pending, even after the breaker trips.
            let result = result.and_then(|vectors| {
                vectors.into_iter().enumerate().map(|(index, mut v)| {
                    // Preserve the document-side normalization of the legacy
                    // writer, including its rounding at int8 bin boundaries.
                    v.truncate(dims);
                    crate::vector::normalize(&mut v);
                    crate::turso_codec::encode(&v, dims, quant)
                        .with_context(|| format!("document embedding at index {index}"))
                }).collect::<Result<Vec<_>>>()
            });
            match result {
                Ok(vectors) => {
                    // Always persist already-paid vectors returned by sibling
                    // workers in this round, even if another worker tripped the
                    // breaker.
                    consecutive_failures = 0;
                    if !stats_cleared {
                        clear_cached_stats(conn)?;
                        stats_cleared = true;
                    }
                    let rows = group.iter().zip(vectors).flat_map(|(item, bytes)| {
                        item.rowids.iter().map(move |&id| Ok((id, bytes.clone())))
                    });
                    crate::vector::persist(conn, dims, quant, rows)?;
                    for item in *group {
                        if let Some(&first_rowid) = item.rowids.first() {
                            seen_vhashes.insert(item.vhash.clone(), Some(first_rowid));
                            report.chunks_reused += item.rowids.len() - 1;
                        }
                    }
                    total += group.len();
                }
                Err(err) => {
                    if tripped {
                        continue;
                    }
                    consecutive_failures += 1;
                    report.first_error.get_or_insert(format!("embedding: {err:#}"));
                    report.errors += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_EMBED_FAILURES {
                        report.embed_skipped = Some(format!(
                            "embedding aborted after {consecutive_failures} consecutive provider failures: {err:#}"
                        ));
                        tripped = true;
                    }
                }
            }
        }
        if tripped {
            break;
        }
    }
    Ok(total)
}

pub fn vector_hash(plan: &IndexPlan<'_>, text_hash: &str) -> String {
    hash_with_prefix(&vector_prefix(plan.profile_provider(), plan.model_id, plan.dims), text_hash)
}

fn vector_prefix(provider: &str, model: &str, dims: usize) -> String {
    format!("{provider}|{model}|{dims}|")
}

fn hash_with_prefix(prefix: &str, text_hash: &str) -> String {
    sha256_hex(format!("{prefix}{text_hash}").as_bytes())
}

fn insert_chunk(
    conn: &Connection,
    doc: &Doc,
    chunk: &Chunk,
    meta_json: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            chunk.chunk_id,
            doc.path,
            chunk.seq as i64,
            chunk.line_start as i64,
            chunk.line_end as i64,
            chunk.heading,
            meta_json,
            chunk.text,
            chunk.text_hash
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// All inputs to an FTS row are also available in `docs` and `chunks`.
/// Normal writes and token upgrades must use the same breadcrumb and fields.
struct FtsFields<'a> {
    path: &'a str,
    title: Option<&'a str>,
    metadata: &'a Frontmatter,
    tags: String,
}

impl FtsFields<'_> {
    fn insert(&self, conn: &Connection, id: i64, chunk_id: &str, heading: Option<&str>, text: &str) -> Result<()> {
        let mut body = breadcrumb(self.path, heading, self.metadata.get("date"), &meta_summary(self.metadata));
        body.push_str(text);
        conn.prepare_cached(
            "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?.execute(params![
            id, chunk_id, index_text(self.path), index_text(self.title.unwrap_or_default()),
            index_text(heading.unwrap_or_default()), index_text(&body), index_text(&self.tags),
        ])?;
        Ok(())
    }
}

/// Unlike `format_rev`, a tokenizer revision must never force re-chunking.
/// A single transaction publishes the affected rows and the revision together.
fn refresh_fts_if_needed(conn: &Connection) -> Result<usize> {
    match get_meta(conn, FTS_META).as_deref() {
        Some(FTS_REV) => return Ok(0),
        None | Some("1") => {}
        Some(rev) => anyhow::bail!("unsupported FTS revision {rev}"),
    }
    let tx = conn.unchecked_transaction()?;
    let mut updated = 0;
    {
        let mut stmt = tx.prepare(
            "SELECT c.id, c.chunk_id, c.path, d.title, c.heading, c.text, c.meta_json
             FROM chunks c JOIN docs d ON d.path = c.path
             WHERE d.active = 1",
        )?;
        let mut rows = stmt.query([])?;
        let mut delete = tx.prepare("DELETE FROM fts WHERE rowid = ?1")?;
        while let Some(row) = rows.next()? {
            // Skip unchanged rows before allocating any strings or parsing JSON.
            let mut affected = false;
            for field in 2..=6 {
                if let rusqlite::types::ValueRef::Text(s) = row.get_ref(field)? {
                    if crate::tokenize::needs_token_refresh(std::str::from_utf8(s)?) {
                        affected = true;
                        break;
                    }
                }
            }
            if !affected { continue; }
            let id = row.get::<_, i64>(0)?;
            let meta: Frontmatter = serde_json::from_str(row.get_ref(6)?.as_str()?)
                .with_context(|| format!("parse meta_json for chunk row {id}"))?;
            let title: Option<String> = row.get(3)?;
            let heading: Option<String> = row.get(4)?;
            let fields = FtsFields {
                path: row.get_ref(2)?.as_str()?, title: title.as_deref(), metadata: &meta,
                tags: meta.tags.join(" "),
            };
            delete.execute([id])?;
            fields.insert(&tx, id, row.get_ref(1)?.as_str()?, heading.as_deref(), row.get_ref(5)?.as_str()?)?;
            updated += 1;
        }
    }
    upsert_meta(&tx, FTS_META, FTS_REV)?;
    tx.commit()?;
    Ok(updated)
}

fn meta_summary(fm: &crate::model::Frontmatter) -> String {
    let mut parts = Vec::new();
    if let Some(t) = fm.get("type") {
        parts.push(format!("type={t}"));
    }
    if let Some(s) = &fm.status {
        parts.push(format!("status={s}"));
    }
    if let Some(c) = &fm.confidence {
        parts.push(format!("confidence={c}"));
    }
    if let Some(s) = &fm.source_type {
        parts.push(format!("source_type={s}"));
    }
    parts.join(" · ")
}

/// Remove every chunk of `path` together with its FTS row, vector map row and
/// stored vector, inside the caller's transaction.
///
/// FTS is contentless, so it must be deleted explicitly and *before* the chunk
/// rows. Each delete propagates its error: these used to be `.ok()`, so a
/// failed `vec` delete left an orphan vector the transaction then committed.
fn delete_chunk_rows(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare("SELECT id, chunk_id FROM chunks WHERE path = ?1")?;
        let it = stmt.query_map([path], |r| Ok((r.get(0)?, r.get(1)?)))?;
        it.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (rowid, cid) in rows {
        delete_chunk(tx, rowid, &cid)?;
    }
    Ok(())
}

/// One chunk and everything derived from it: FTS row, stored vector, vector
/// map row, then the chunk itself. Each step propagates its error.
fn delete_chunk(tx: &rusqlite::Transaction<'_>, rowid: i64, cid: &str) -> Result<()> {
    tx.execute("DELETE FROM fts WHERE rowid = ?1", [rowid])
        .with_context(|| format!("delete fts row of {cid}"))?;
    crate::vector::delete_for_chunk(tx, cid).with_context(|| format!("delete vector of {cid}"))?;
    tx.execute("DELETE FROM vectors WHERE chunk_id = ?1", [cid])
        .with_context(|| format!("delete vector map row of {cid}"))?;
    tx.execute("DELETE FROM chunks WHERE id = ?1", [rowid])
        .with_context(|| format!("delete chunk {cid}"))?;
    Ok(())
}

fn delete_document(conn: &Connection, path: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    delete_chunk_rows(&tx, path)?;
    tx.execute("UPDATE docs SET active = 0 WHERE path = ?1", [path])?;
    // A retired note must not keep emitting edges: its outbound links were
    // evidence about the corpus, and the note is no longer part of it. The
    // `link_targets` table already exists (created by `init_schema`), so the
    // delete can no longer fail with a missing table.
    tx.execute("DELETE FROM link_targets WHERE src_path = ?1", [path])
        .with_context(|| format!("delete link targets of {path}"))?;
    mark_links_dirty(&tx)?;
    clear_cached_stats(&tx)?;
    tx.commit()?;
    Ok(())
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn clear_cached_stats(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE k IN ('stat_docs', 'stat_chunks', 'stat_vectors')",
        [],
    )?;
    Ok(())
}

fn read_cached_stats(conn: &Connection) -> Option<(i64, i64, i64)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT k, v FROM meta WHERE k IN ('stat_docs', 'stat_chunks', 'stat_vectors')",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .ok()?;
    let mut docs = None;
    let mut chunks = None;
    let mut vectors = None;
    for row in rows {
        let (k, v) = row.ok()?;
        let parsed = v.parse::<i64>().ok().filter(|&n| n >= 0)?;
        match k.as_str() {
            STAT_DOCS_META => docs = Some(parsed),
            STAT_CHUNKS_META => chunks = Some(parsed),
            STAT_VECTORS_META => vectors = Some(parsed),
            _ => {}
        }
    }
    Some((docs?, chunks?, vectors?))
}

fn refresh_cached_stats(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let docs: i64 = tx.query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))?;
    let chunks: i64 = tx.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let vectors = crate::vector::count_vectors(&tx)?;
    upsert_meta(&tx, STAT_DOCS_META, &docs.to_string())?;
    upsert_meta(&tx, STAT_CHUNKS_META, &chunks.to_string())?;
    upsert_meta(&tx, STAT_VECTORS_META, &vectors.to_string())?;
    tx.commit()?;
    Ok(())
}

/// Counts for `keen status`.
pub fn collection_stats(conn: &Connection, name: &str) -> Result<crate::model::CollectionStats> {
    let (docs, chunks, vectors) = match read_cached_stats(conn) {
        Some(triple) => triple,
        None => (
            conn.query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |r| r.get(0))?,
            conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?,
            crate::vector::count_vectors(conn)?,
        ),
    };
    let profile = get_meta(conn, "profile_hash").unwrap_or_default();
    let built_at = get_meta(conn, "built_at").unwrap_or_default();
    Ok(crate::model::CollectionStats {
        name: name.to_string(),
        docs,
        chunks,
        vectors,
        vector_backend: if crate::schema::is_legacy(conn)? { "sqlite-vec" } else { "turso" },
        profile_hash: profile,
        profile_mismatch: false,
        failed_documents: load_failed_docs(conn).len(),
        built_at,
        stale: false,
        error: None,
    })
}

pub fn open_existing(path: &Path) -> Result<Connection> {
    crate::schema::open_ro(path).with_context(|| format!("open {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::open_rw;
    use std::fs;

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-w-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn index_then_reindex_is_incremental() {
        let root = tmpdir("incr");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "---\nstatus: stable\n---\n# A\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n第二大脑的检索底座切换记录。\n").unwrap();
        let db = root.join("wiki.sqlite");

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
        let r1 = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r1.errors, 0, "{:?}", r1.first_error);
        assert_eq!(r1.indexed, 2, "report={:?}", r1);
        assert_eq!(r1.scanned, 2);
        assert_eq!(r1.indexed, 2);
        assert!(r1.chunks_written >= 2);
        assert_eq!(r1.embedded, 0, "provider=none must not embed");

        let r2 = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r2.unchanged, 2);
        assert_eq!(r2.indexed, 0);

        fs::remove_file(vault.join("b.md")).unwrap();
        let r3 = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r3.removed, 1);

        let conn = crate::schema::open_ro(&db).unwrap();
        let docs: i64 = conn.query_row("SELECT COUNT(*) FROM docs WHERE active=1", [], |r| r.get(0)).unwrap();
        assert_eq!(docs, 1);
    }

    #[test]
    fn two_files_with_identical_text_are_both_indexed() {
        let root = tmpdir("dup");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = "# 同文\n\n这一段正文在两个文件里完全一样。\n";
        fs::write(vault.join("a.md"), body).unwrap();
        fs::write(vault.join("b.md"), body).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.indexed, 2);
        let conn = crate::schema::open_ro(&db).unwrap();
        let docs: i64 = conn
            .query_row("SELECT COUNT(*) FROM docs WHERE active = 1", [], |x| x.get(0))
            .unwrap();
        assert_eq!(docs, 2, "both files must survive");
    }

    #[test]
    fn profile_mismatch_refuses_to_mix_spaces() {
        let root = tmpdir("profile");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\nhello\n").unwrap();
        let db = root.join("c.sqlite");

        let mk = |model: &'static str| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "test",
            model_id: model,
            embed: None,
        };
        index_collection(&mk("model-a"), IndexMode::Manual).unwrap();
        let err = index_collection(&mk("model-b"), IndexMode::Manual).unwrap_err();
        assert!(format!("{err:#}").contains("profile"), "{err:#}");
    }

    #[test]
    fn changing_one_chunk_keeps_every_other_vector() {
        // Content-addressed vectors exist so that editing one paragraph does not
        // invalidate the vectors of the paragraphs that did not change. The
        // failure this guards against is the opposite of a stale vector: the
        // reuse branch used to swallow its own write error, so a chunk was
        // reported as `reused` while its `vec` row silently never appeared and
        // the vector arm could never return it.
        let root = tmpdir("reuse");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = |last: &str| {
            format!(
                "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
                 ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
                 ## 三\n\n{last}\n"
            )
        };
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填成本。")).unwrap();
        let db = root.join("c.sqlite");

        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 60,
                overlap_chars: 0,
                min_chars: 10,
                ..ChunkOptions::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: "test",
            model_id: "fake-embed",
            embed: None, // structural pass only; the vectors are seeded below
        };
        let first = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(first.errors, 0, "{}", first.first_error.clone().unwrap_or_default());
        let total = first.chunks_written;
        assert!(total >= 2, "the fixture must split into several chunks, got {total}");

        // Seed one vector per chunk exactly the way the embed pass would, then
        // assert the table really holds them so a dropped write cannot hide
        // behind a passing assertion later.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            let mut stmt = conn
                .prepare("SELECT id, chunk_id, text_hash FROM chunks WHERE path = 'a.md' ORDER BY id")
                .unwrap();
            let rows: Vec<(i64, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            drop(stmt);
            for (rowid, chunk_id, text_hash) in rows {
                let vhash = vector_hash(&plan, &text_hash);
                conn.execute(
                    "INSERT OR REPLACE INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, ?3)",
                    params![rowid, chunk_id, vhash],
                )
                .unwrap();
                let v: Vec<f32> = (0..8).map(|i| ((rowid + i as i64) as f32).sin()).collect();
                crate::vector::put(&conn, rowid, &crate::vector::f32_blob(&v), 8, "int8").unwrap();
            }
        }
        let vec_before: i64 = {
            let conn = crate::schema::open_ro(&db).unwrap();
            conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(vec_before, total as i64, "every chunk must start with a vector");

        // Rewrite the last section only, at the same length so the chunker
        // cannot legitimately move a boundary: the test is about vector reuse,
        // not about chunk-layout stability.
        // Use a distinct timestamp even on filesystems with coarse mtimes.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填开销。")).unwrap();

        let second = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(second.errors, 0, "{}", second.first_error.clone().unwrap_or_default());
        assert_eq!(second.updated, 1);
        assert_eq!(second.chunks_written, total, "the chunk layout must not drift");
        assert_eq!(
            second.chunks_reused,
            total - 1,
            "only the rewritten chunk may need a new embedding: {second:?}"
        );

        let conn = crate::schema::open_ro(&db).unwrap();
        let vec_after: i64 = conn.query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0)).unwrap();
        assert_eq!(
            vec_after,
            vec_before - 1,
            "reuse must keep every untouched vector; only the rewritten chunk loses one"
        );
        let orphan_vectors: i64 = conn
            .query_row("SELECT COUNT(*) FROM vec WHERE rowid NOT IN (SELECT id FROM chunks)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphan_vectors, 0, "a vector row may never outlive its chunk");
    }
}

/// Regressions for chunk-strategy awareness in the derived-format decision, and
/// for the single-pass title + wikilink extraction with source-document backfill.
#[cfg(test)]
mod strategy_and_links_tests {
    use super::*;
    use crate::schema::open_rw;
    use crate::testutil::start_stub;
    use std::fs;

    fn root(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keen-w-strat-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// A document with many real headings and paragraphs, so `Window` and
    /// `Markdown` cut it into genuinely different chunk sequences.
    fn multichapter(title: &str) -> String {
        let mut s = format!("# {title}\n\n开篇段落说明这份多章节文档的用途与背景。\n\n");
        for i in 0..12 {
            s.push_str(&format!(
                "## 章节{i}\n\n第{i}节的正文内容，讨论现金流、沉没成本与检索底座的分层设计，\
                 口径和账期要一起看，不能只看余额。\n\n\
                 - 第{i}项要点甲\n- 第{i}项要点乙\n\n"
            ));
        }
        s
    }

    fn snap(db: &Path) -> Vec<(i64, i64, i64, String, String)> {
        let conn = crate::schema::open_ro(db).unwrap();
        let mut st = conn
            .prepare("SELECT seq, line_start, line_end, chunk_id, text FROM chunks ORDER BY path, seq")
            .unwrap();
        let rows = st
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    fn vec_blob_of(db: &Path, chunk_id: &str) -> Vec<u8> {
        let conn = crate::schema::open_ro(db).unwrap();
        let rowid: i64 = conn
            .query_row("SELECT id FROM chunks WHERE chunk_id = ?1", [chunk_id], |r| r.get(0))
            .unwrap();
        crate::vector::read_blob(&conn, rowid).unwrap().unwrap()
    }

    #[test]
    fn switching_chunk_strategy_rechunks_to_match_fresh_db_and_reuses_vectors() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 16\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();

        let base = root("switch");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = multichapter("多章节");
        fs::write(vault.join("alpha.md"), &body).unwrap();
        // A short note chunks identically under both strategies, so switching
        // must reuse its vector blob verbatim without sending it again.
        fs::write(vault.join("short.md"), "# 短文\n\n短文内容在两种分块策略下完全一致。\n").unwrap();

        let run = |db: &Path, strategy: crate::chunk::Strategy| {
            let plan = IndexPlan {
                vault_root: &vault,
                db_path: db,
                collection: "c",
                scan: ScanOptions::default(),
                chunk: ChunkOptions { strategy, ..ChunkOptions::default() },
                dims: 8,
                quant: "int8",
                provider_id: embedder.provider_id(),
                model_id: embedder.model_id(),
                embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
            };
            index_collection(&plan, IndexMode::Manual).unwrap()
        };

        // 1. Build the collection under `Window` (embedding every chunk).
        let db_w = base.join("w.sqlite");
        let r = run(&db_w, crate::chunk::Strategy::Window);
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        let sent_window = log.lock().unwrap().len();
        let window_snap = snap(&db_w);
        let window_blobs: HashMap<String, Vec<u8>> = window_snap
            .iter()
            .map(|(_, _, _, cid, _)| (cid.clone(), vec_blob_of(&db_w, cid)))
            .collect();

        // 2. Switch the SAME db to `Markdown`: a full rescan re-chunks everything,
        //    and unchanged chunk text reuses its vector blob verbatim.
        log.lock().unwrap().clear();
        let r = run(&db_w, crate::chunk::Strategy::Markdown);
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        let switched = snap(&db_w);

        // 3. A brand-new db built directly under `Markdown`.
        let db_m = base.join("m.sqlite");
        let r_fresh = run(&db_m, crate::chunk::Strategy::Markdown);
        assert_eq!(r_fresh.errors, 0, "{:?}", r_fresh.first_error);
        let fresh = snap(&db_m);

        // Every `(seq, line_start, line_end, chunk_id, text)` must match exactly.
        assert_eq!(switched, fresh, "a strategy switch must reproduce a fresh Markdown index");
        assert_ne!(switched, window_snap, "Window and Markdown must produce different chunks for multichapter");
        assert!(!switched.is_empty());

        // The short note kept its exact chunk_id and text, so its vector blob
        // must be reused verbatim and never re-sent to the embedding provider.
        let mut reused_checked = 0usize;
        for (_, _, _, cid, _) in &switched {
            if let Some(before) = window_blobs.get(cid) {
                assert_eq!(
                    vec_blob_of(&db_w, cid),
                    *before,
                    "chunk {cid} kept its text, so its vector blob must be unchanged"
                );
                reused_checked += 1;
            }
        }
        assert!(reused_checked >= 1, "at least short.md must reuse its vector verbatim");
        assert!(r.chunks_reused >= reused_checked, "report must count reused chunks: {r:?}");
        assert!(
            r.embedded < switched.len(),
            "reused chunks must not be re-embedded: embedded={} total={}",
            r.embedded,
            switched.len()
        );
        assert!(sent_window > 0, "the initial Window build must have embedded something");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_db_without_chunk_strategy_defaults_to_window_and_stays_unchanged() {
        let base = root("legacy");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), multichapter("旧库")).unwrap();
        let db = base.join("c.sqlite");
        let mk = |strategy: crate::chunk::Strategy| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { strategy, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        // Build; then simulate a legacy index: keep `format_rev` correct (so only
        // the missing `chunk_strategy` key is under test) and DELETE that key.
        index_collection(&mk(crate::chunk::Strategy::Window), IndexMode::Manual).unwrap();
        let before = snap(&db);
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("DELETE FROM meta WHERE k = ?1", [CHUNK_STRATEGY_META]).unwrap();
            assert!(get_meta(&conn, CHUNK_STRATEGY_META).is_none());
        }

        // Default `Window` on a legacy (strategy-less) db must be a no-op: no
        // re-chunk, no re-embed, zero bytes re-read.
        let r = index_collection(&mk(crate::chunk::Strategy::Window), IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.unchanged, 1, "legacy default-Window db must be recognised as unchanged: {r:?}");
        assert_eq!(r.indexed + r.updated, 0, "{r:?}");
        assert_eq!(snap(&db), before, "no chunk may move on a zero-diff legacy run");

        // Switching that same legacy db to `Markdown` now forces the rescan.
        let r = index_collection(&mk(crate::chunk::Strategy::Markdown), IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert!(r.updated >= 1, "a real strategy change must rebuild: {r:?}");
        let conn = crate::schema::open_ro(&db).unwrap();
        assert_eq!(
            get_meta(&conn, CHUNK_STRATEGY_META).as_deref(),
            Some(crate::chunk::Strategy::Markdown.as_str())
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn index_paths_single_file_refresh_never_pins_chunk_strategy() {
        let base = root("paths");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), multichapter("单文件A")).unwrap();
        fs::write(vault.join("b.md"), multichapter("单文件B")).unwrap();
        let db = base.join("c.sqlite");
        let mk = |strategy: crate::chunk::Strategy| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { strategy, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        // Fresh db via `--path`: it MUST stamp both keys so repeat calls are incremental.
        index_paths(&mk(crate::chunk::Strategy::Window), &["a.md".into()], false).unwrap();
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, "format_rev").as_deref(), Some(FORMAT_REV));
            assert_eq!(
                get_meta(&conn, CHUNK_STRATEGY_META).as_deref(),
                Some(crate::chunk::Strategy::Window.as_str()),
                "a fresh db still records its strategy"
            );
        }

        // Now simulate a legacy collection: drop the strategy key but keep the
        // (correct) format_rev, and do a NON-fresh single-file refresh of b.md.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("DELETE FROM meta WHERE k = ?1", [CHUNK_STRATEGY_META]).unwrap();
        }
        index_paths(&mk(crate::chunk::Strategy::Window), &["b.md".into()], false).unwrap();
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert!(
                get_meta(&conn, CHUNK_STRATEGY_META).is_none(),
                "a non-fresh single-file refresh must NOT decide the whole collection's strategy"
            );
        }

        // Only a complete scan (`index_collection`) may confirm the strategy.
        index_collection(&mk(crate::chunk::Strategy::Window), IndexMode::Manual).unwrap();
        let conn = crate::schema::open_ro(&db).unwrap();
        assert_eq!(
            get_meta(&conn, CHUNK_STRATEGY_META).as_deref(),
            Some(crate::chunk::Strategy::Window.as_str()),
            "a full prescan must write the strategy back"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn switching_back_after_a_targeted_or_interrupted_recut_restores_every_chunk() {
        use crate::chunk::Strategy;
        let base = root("switch-back");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for path in ["a.md", "b.md"] {
            fs::write(vault.join(path), multichapter(path)).unwrap();
        }
        let db = base.join("c.sqlite");
        let mut plan = IndexPlan {
            vault_root: &vault, db_path: &db, collection: "c", scan: ScanOptions::default(),
            chunk: ChunkOptions::default(), dims: 8, quant: "int8", provider_id: "none",
            model_id: "", embed: None,
        };
        index_collection(&plan, IndexMode::Manual).unwrap();
        let original = snap(&db);
        for targeted in [true, false] {
            plan.chunk.strategy = Strategy::Markdown;
            if targeted {
                index_paths(&plan, &["a.md".into()], false).unwrap();
            } else {
                // Fail after the document commits, before the new strategy is published.
                let conn = open_rw(&db, 8, "int8").unwrap();
                conn.execute_batch("CREATE TRIGGER interrupt BEFORE UPDATE ON meta
                    WHEN NEW.k='chunk_strategy' BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
                let err = index_collection(&plan, IndexMode::Background).unwrap_err();
                assert!(err.to_string().contains("interrupted"), "{err:#}");
                conn.execute_batch("DROP TRIGGER interrupt").unwrap();
            }
            assert_ne!(snap(&db), original);
            plan.chunk.strategy = Strategy::Window;
            let restored = index_collection(&plan, IndexMode::Manual).unwrap();
            assert_eq!(restored.updated, 2, "targeted={targeted}: {restored:?}");
            assert_eq!(snap(&db), original);
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().unchanged, 2);
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn failed_document_is_recorded_and_a_readable_retry_completes_after_strategy_switch() {
        let base = root("fail");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("ok.md"), multichapter("正常")).unwrap();
        fs::write(vault.join("bad.md"), [0xffu8, 0xfe]).unwrap();
        let db = base.join("c.sqlite");
        let mk = |strategy: crate::chunk::Strategy| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { strategy, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        index_collection(&mk(crate::chunk::Strategy::Window), IndexMode::Manual).unwrap();
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("DELETE FROM meta WHERE k = ?1", [CHUNK_STRATEGY_META]).unwrap();
        }

        // Strategy switch rescans; the unreadable file fails and lands in `failed_docs`.
        let r = index_collection(&mk(crate::chunk::Strategy::Markdown), IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 1, "{r:?}");
        let conn = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&conn, FAILED_DOCS_META).as_deref(), Some("[\"bad.md\"]"));
        drop(conn);

        // Fix the file; the retry list forces a re-read even though the strategy is unchanged.
        fs::write(vault.join("bad.md"), multichapter("修好")).unwrap();
        let r = index_collection(&mk(crate::chunk::Strategy::Markdown), IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{r:?}");
        assert!(r.indexed + r.updated >= 1, "the fixed document must be picked up: {r:?}");
        let conn = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&conn, FAILED_DOCS_META).as_deref(), Some("[]"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn code_fence_wikilinks_do_not_create_backlinks_and_delete_cleans_targets() {
        let base = root("links");
        let vault = base.join("vault");
        fs::create_dir_all(&vault).unwrap();
        // `tgt.md` is a real document, so a genuine link to it would resolve.
        let title = format!("目标 ![img](data:image/png;base64,{})", "A".repeat(80));
        let target = format!("\u{feff}---\ntitle: fallback\n---\n# {title}\n\n真实存在的目标文档。\n");
        fs::write(vault.join("tgt.md"), &target).unwrap();
        let src = "\
# 源文档\n\n\
正文里真实的双链：[[tgt]]。\n\n\
```\n\
围栏里的假双链不应生边：[[tgt]]\n\
```\n\n\
行内代码里的假双链 `[[fake_inline]]` 也不应生边。\n";
        fs::write(vault.join("src.md"), src).unwrap();
        let db = base.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);

        let conn = crate::schema::open_ro(&db).unwrap();
        let (stored_title, hash, text): (String, String, String) = conn.query_row(
            "SELECT title, doc_hash, text FROM docs JOIN chunks USING(path) WHERE path = 'tgt.md'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(stored_title, title, "the title must retain the original image payload");
        assert_eq!(hash, sha256_hex(target.trim_start_matches('\u{feff}').as_bytes()));
        assert!(text.contains("base64,[omitted]"));
        // Exactly one raw target for src.md: the real `[[tgt]]`, not the fenced or
        // inline-code impostors.
        let targets: Vec<String> = {
            let mut st = conn
                .prepare("SELECT target FROM link_targets WHERE src_path = 'src.md'")
                .unwrap();
            let rows = st.query_map([], |x| x.get::<_, String>(0)).unwrap();
            rows.map(|x| x.unwrap()).collect()
        };
        assert_eq!(targets, vec!["tgt".to_string()], "only the real [[tgt]] may be recorded: {targets:?}");
        assert_eq!(crate::backlink::count_links(&conn), 1, "exactly one resolved edge src.md -> tgt.md");
        drop(conn);

        // Delete src.md: its outbound targets must disappear, so a rebuild is empty.
        fs::remove_file(vault.join("src.md")).unwrap();
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.removed, 1, "{r:?}");
        let conn = crate::schema::open_ro(&db).unwrap();
        let leftovers: i64 = conn
            .query_row("SELECT COUNT(*) FROM link_targets WHERE src_path = 'src.md'", [], |x| x.get(0))
            .unwrap();
        assert_eq!(leftovers, 0, "delete_document must clean link_targets directly");
        assert_eq!(crate::backlink::count_links(&conn), 0, "no edges may survive the delete");
        drop(conn);
        let rw = open_rw(&db, 8, "int8").unwrap();
        assert_eq!(crate::backlink::rebuild_links(&rw).unwrap(), 0, "rebuilding after delete stays empty");
        let _ = fs::remove_dir_all(&base);
    }
}

/// The reuse invariant through the real embedding client, against a local
/// OpenAI-compatible stub that records every text it is asked to embed.
#[cfg(test)]
mod mock_embedding_tests {
    use super::*;
    use crate::schema::open_rw;
    use crate::testutil::start_stub;
    use std::fs;

    fn count(db: &Path, sql: &str) -> i64 {
        let conn = crate::schema::open_ro(db).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn editing_one_chunk_re_embeds_exactly_that_chunk() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();

        let root = std::env::temp_dir().join(format!("keen-w-mock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = |last: &str| {
            format!(
                "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
                 ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
                 ## 三\n\n{last}\n"
            )
        };
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填成本。")).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 2, max_pending: 0 }),
        };
        let orphans = "SELECT COUNT(*) FROM vec WHERE rowid NOT IN (SELECT id FROM chunks)";
        let unembedded = "SELECT COUNT(*) FROM chunks c WHERE NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = c.id)";

        // 1. Cold build: every chunk is embedded once, through the stub.
        let first = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(first.errors, 0, "{:?}", first.first_error);
        let total = first.chunks_written;
        assert!(total >= 2, "fixture must split into several chunks, got {total}");
        assert_eq!(first.embedded, total);
        assert_eq!(log.lock().unwrap().len(), total, "one request input per chunk");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64);
        assert_eq!(count(&db, unembedded), 0);

        // 2. Edit one chunk (same length, so no boundary can move): exactly
        //    that text goes to the provider, and the table stays the same size.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(vault.join("a.md"), body("检索底座的向量分层决定回填开销。")).unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.chunks_written, total, "layout must not drift");
        assert_eq!(second.chunks_reused, total - 1);
        assert_eq!(second.embedded, 1, "only the edited chunk is re-embedded");
        let sent = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "provider saw {sent:?}");
        assert!(sent[0].contains("回填开销"), "{sent:?}");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64, "vec row count is unchanged");
        assert_eq!(count(&db, orphans), 0);
        assert_eq!(count(&db, unembedded), 0);

        // 3. Idle run: nothing is sent.
        log.lock().unwrap().clear();
        let idle = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((idle.unchanged, idle.embedded), (1, 0));
        assert!(log.lock().unwrap().is_empty());

        // 4. Move the file away: its vectors go with it, and a second run does
        //    not report the same removal again.
        fs::rename(vault.join("a.md"), root.join("a.md.away")).unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().removed, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 0);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().removed, 0, "a removal is reported once");

        // 5. Move it back unchanged (same bytes, same mtime): it is indexed
        //    again instead of matching the soft-deleted row's shortcuts.
        fs::rename(root.join("a.md.away"), vault.join("a.md")).unwrap();
        let back = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(back.indexed, 1, "{back:?}");
        assert_eq!(back.chunks_written, total);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), total as i64);
        assert_eq!(count(&db, orphans), 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// The reuse lookup must stay a point lookup. Spelled with
    /// `rowid IN (SELECT rowid FROM vec)` SQLite materialises every vector rowid
    /// of the collection for each chunk (132 ms per chunk at 197k vectors, ~300
    /// chunks a minute); the plan is the deterministic thing to pin, not a
    /// timing.
    #[test]
    fn the_reuse_lookup_never_materialises_the_vec_table() {
        let root = std::env::temp_dir().join(format!("keen-w-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::schema::open_rw(&root.join("c.sqlite"), 8, "int8").unwrap();
        let plans = |sql: &str| -> String {
            let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows = st.query_map(rusqlite::params!["x"], |r| r.get::<_, String>(3)).unwrap();
            rows.map(|r| r.unwrap()).collect::<Vec<_>>().join(" | ")
        };
        let reuse = plans(crate::vector::REUSABLE_VECTOR_SQL);
        assert!(!reuse.contains("LIST SUBQUERY") && !reuse.contains("SCAN vec"), "{reuse}");
        let pending = {
            let mut st = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {}", crate::vector::MISSING_VECTORS_SQL))
                .unwrap();
            let rows = st.query_map(rusqlite::params![0i64, 10i64], |r| r.get::<_, String>(3)).unwrap();
            rows.map(|r| r.unwrap()).collect::<Vec<_>>().join(" | ")
        };
        assert!(!pending.contains("LIST SUBQUERY"), "{pending}");
        let _ = fs::remove_dir_all(&root);
    }

    /// One document that can never be indexed must not freeze the format
    /// revision: gated on "no errors at all", it would keep `format_changed`
    /// true forever and make every later run re-read and rewrite the whole
    /// collection. It is named in `failed_paths` and retried next run.
    #[test]
    fn a_document_that_can_never_be_indexed_does_not_freeze_the_revision() {
        let root = std::env::temp_dir().join(format!("keen-w-poison-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("ok.md"), "# 正常\n\n这一段可以正常索引。\n").unwrap();
        // Not valid UTF-8: `read_to_string` has no way to index it.
        fs::write(vault.join("bad.md"), [0x23, 0x20, 0xff, 0xfe, b'\n']).unwrap();
        let db = root.join("c.sqlite");
        let plan = || IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let first = index_collection(&plan(), IndexMode::Manual).unwrap();
        assert_eq!(first.errors, 1, "{first:?}");
        assert_eq!(first.failed_paths.len(), 1);
        assert_eq!(first.failed_paths[0].0, "bad.md");
        assert!(first.failed_paths[0].1.contains("read"), "{:?}", first.failed_paths);
        assert_eq!(first.indexed, 1);
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, "format_rev").as_deref(), Some(FORMAT_REV),
                "the pass completed; one unindexable note must not block the revision");
        }

        // Second run: the healthy note is untouched (not `updated`), the broken
        // one is retried (it is in `failed_docs`), and the revision holds.
        let second = index_collection(&plan(), IndexMode::Manual).unwrap();
        assert_eq!((second.unchanged, second.updated), (1, 0), "{second:?}");
        assert_eq!(second.errors, 1);
        assert_eq!(second.failed_paths[0].0, "bad.md");

        // Fixing the document clears the retry entry.
        fs::write(vault.join("bad.md"), "# 修好了\n\n现在这一份也是合法 UTF-8。\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let third = index_collection(&plan(), IndexMode::Manual).unwrap();
        assert_eq!(third.errors, 0, "{third:?}");
        assert!(third.failed_paths.is_empty());
        assert_eq!(third.indexed, 1, "the retried document is indexed");
        {
            let conn = crate::schema::open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, FAILED_DOCS_META).as_deref(), Some("[]"));
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// The spend guard: a backlog above `max_pending` is reported and nothing
    /// is sent; raising the limit lets the same pass run.
    #[test]
    fn a_backlog_above_the_limit_is_reported_not_sent() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 0..4 {
            fs::write(vault.join(format!("n{i}.md")), format!("# 笔记{i}\n\n第{i}篇独有的内容，用来产生互不相同的文本。\n")).unwrap();
        }
        let db = root.join("c.sqlite");
        let mk = |max_pending: usize| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending }),
        };
        let guarded = index_collection(&mk(2), IndexMode::Manual).unwrap();
        assert_eq!(guarded.errors, 0);
        assert_eq!((guarded.embedded, guarded.pending_chunks), (0, 4));
        let why = guarded.embed_skipped.expect("the guard must say why it did nothing");
        assert!(why.contains("4 chunks") && why.contains("limit of 2"), "{why}");
        assert!(log.lock().unwrap().is_empty(), "nothing may reach the provider");

        let confirmed = index_collection(&mk(0), IndexMode::Manual).unwrap();
        assert_eq!((confirmed.embedded, confirmed.pending_chunks), (4, 0), "{confirmed:?}");
        assert!(confirmed.embed_skipped.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// A chunk whose text already exists in another document reuses that
    /// document's vector through the copy path. The copy used to be a single
    /// `INSERT ... SELECT vec_int8(embedding) FROM vec`, which sqlite-vec
    /// rejects every time, so the second document was not indexed at all.
    #[test]
    fn identical_text_in_another_document_copies_its_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let shared = "资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。";
        fs::write(vault.join("a.md"), format!("# 共用\n\n{shared}\n")).unwrap();
        let db = root.join("c.sqlite");
        let mk = || IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 200, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
        };
        let first = index_collection(&mk(), IndexMode::Manual).unwrap();
        assert_eq!((first.errors, first.embedded), (0, 1), "{:?}", first.first_error);

        // Later a second document repeats the paragraph verbatim.
        fs::write(vault.join("b.md"), format!("# 共用\n\n{shared}\n")).unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&mk(), IndexMode::Manual).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.indexed, 1);
        assert_eq!(second.chunks_reused, 1, "the repeated paragraph reuses a stored vector");
        assert_eq!(second.embedded, 0);
        assert!(log.lock().unwrap().is_empty(), "provider saw {:?}", log.lock().unwrap());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 2);
        let conn = crate::schema::open_ro(&db).unwrap();
        let ids = conn.prepare("SELECT rowid FROM vec").unwrap()
            .query_map([], |r| r.get::<_,i64>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let bytes = |id| crate::vector::read_blob(&conn, id).unwrap().unwrap();
        assert_eq!(bytes(ids[0]), bytes(ids[1]), "both rows hold the same vector bytes");
        drop(conn);
        let _ = fs::remove_dir_all(&root);
    }

    /// A frontmatter-only edit (the shape of an OKF header migration) must not
    /// touch a single vector: same chunk rows, same `vec` rowids, nothing sent
    /// to the provider, but the new metadata is searchable and line numbers
    /// follow the longer header.
    #[test]
    fn a_header_only_edit_touches_no_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-header-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = "# 笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n";
        fs::write(vault.join("a.md"), format!("---\ntype: note\n---\n{body}")).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
        };
        let first = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(first.errors, 0, "{:?}", first.first_error);
        let ids = |db: &Path| -> Vec<(i64, String, i64)> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn.prepare("SELECT id, chunk_id, line_start FROM chunks ORDER BY id").unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let vec_rowids = |db: &Path| -> Vec<i64> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn.prepare("SELECT rowid FROM vec ORDER BY rowid").unwrap();
            let rows = st.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let before_chunks = ids(&db);
        let before_vec = vec_rowids(&db);
        assert!(before_chunks.len() >= 2);

        // Grow the header: new fields, 3 more lines, identical body.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(
            vault.join("a.md"),
            format!("---\ntype: note\ntags: [okf0two]\nsources: [x]\ngenerated:\n  by: tool\n---\n{body}"),
        )
        .unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.updated, 1);
        assert_eq!(second.embedded, 0, "no text changed, so nothing is embedded");
        assert!(log.lock().unwrap().is_empty(), "provider saw {:?}", log.lock().unwrap());
        assert_eq!(second.chunks_reused, second.chunks_written, "{second:?}");

        let after_chunks = ids(&db);
        assert_eq!(after_chunks.len(), before_chunks.len());
        for (b, a) in before_chunks.iter().zip(&after_chunks) {
            assert_eq!((b.0, &b.1), (a.0, &a.1), "chunk rows must be kept, not re-created");
            assert!(a.2 > b.2, "line numbers follow the longer header: {b:?} -> {a:?}");
        }
        assert_eq!(vec_rowids(&db), before_vec, "not one vector row may be touched");
        // The new metadata is searchable.
        let hits = {
            let conn = crate::schema::open_ro(&db).unwrap();
            crate::lexical::search(&conn, "okf0two", None, 10).unwrap().0.len()
        };
        assert!(hits > 0, "the refreshed FTS rows must carry the new tag");
        let _ = fs::remove_dir_all(&root);
    }

    /// Same-run `vhash` idempotency: when two newly-added documents share an
    /// identical paragraph (both within one batch and across separate rounds),
    /// the provider is only called once for that `vhash` and every duplicate
    /// chunk receives the vector locally.
    #[test]
    fn same_run_vhash_idempotency_never_sends_duplicate_text_twice() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-idem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let dup = "# 共享\n\n同一段正文在多篇新笔记里重复出现，单轮内绝不能向嵌入接口发两次。\n";
        let mid = "# 独立\n\n中间放一篇完全不同的笔记，保证重复内容跨过不同 batch 轮次。\n";
        // Round 1 (batch_size=2): a.md + b.md -> intra-round vhash dedup.
        // Round 2 (batch_size=2): c.md + d.md -> cross-round vhash dedup against a.md.
        fs::write(vault.join("a.md"), dup).unwrap();
        fs::write(vault.join("b.md"), dup).unwrap();
        fs::write(vault.join("c.md"), mid).unwrap();
        fs::write(vault.join("d.md"), dup).unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 200, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
        };
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert_eq!(r.pending_chunks, 0, "every chunk must end up with a stored vector: {r:?}");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 4);
        let sent = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "duplicate vhash must never be sent twice in one run: {sent:?}");
        assert_eq!(r.embedded, 2, "{r:?}");
        assert_eq!(r.chunks_reused, 2, "{r:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Consecutive-failure circuit breaker: when the embedding provider fails
    /// `MAX_CONSECUTIVE_EMBED_FAILURES` batches in a row, the pass stops
    /// immediately instead of hammering through the remaining backlog, and
    /// records the reason in `embed_skipped`. A succeeding batch resets the
    /// failure streak so a single transient error does not trip the breaker.
    #[test]
    fn consecutive_provider_failures_trip_circuit_breaker() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn start_flaky_stub(fail_predicate: impl Fn(usize) -> bool + Send + 'static) -> (String, Arc<AtomicUsize>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_bg = Arc::clone(&hits);
            let url = crate::testutil::start_stub_with_status(move |req| {
                assert!(req["input"][0].as_str().unwrap().contains("end of breaker probe"));
                let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                if fail_predicate(n) {
                    ("500 Internal Server Error", "fail".into())
                } else {
                    let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}]}"#;
                    ("200 OK", body.into())
                }
            });
            (url, hits)
        }

        // Case 1: always 500 on 6 distinct files (batch_size=1, concurrency=1).
        // Each batch tries 3 times inside `embed_documents`, and after 3
        // consecutive failed batches the breaker stops — batches 4..6 are never sent.
        let (url, calls) = start_flaky_stub(|_| true);
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\ntimeout_secs = 2\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-breaker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        // Force a request larger than a single 4 KiB read, even on loopback.
        let padding = "x".repeat(5000);
        for i in 0..6 {
            fs::write(vault.join(format!("n{i}.md")), format!("# Note {i}\n\n{padding} end of breaker probe\n")).unwrap();
        }
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 8192, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
        };
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, MAX_CONSECUTIVE_EMBED_FAILURES, "{r:?}");
        assert_eq!(r.embedded, 0);
        assert_eq!(r.pending_chunks, 6);
        let why = r.embed_skipped.as_deref().expect("circuit breaker must explain abort");
        assert!(why.contains("consecutive provider failures"), "{why}");
        // 3 batches * 3 internal retries = 9 HTTP calls (not 6 * 3 = 18).
        assert_eq!(calls.load(Ordering::SeqCst), MAX_CONSECUTIVE_EMBED_FAILURES * 3);

        // Case 2: fail only the first batch (HTTP calls 1..=3), then succeed on
        // the rest -> streak resets on batch 2 and the remaining 5 chunks embed.
        let (url2, calls2) = start_flaky_stub(|n| n <= 3);
        let cfg2: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url2}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\ntimeout_secs = 2\n"
        ))
        .unwrap();
        let embedder2 = crate::provider::Embedder::from_config(&cfg2).unwrap().unwrap();
        let plan2 = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: plan.chunk,
            dims: 8,
            quant: "int8",
            provider_id: embedder2.provider_id(),
            model_id: embedder2.model_id(),
            embed: Some(EmbedPass { embedder: &embedder2, concurrency: 1, max_pending: 0 }),
        };
        let r2 = index_collection(&plan2, IndexMode::Manual).unwrap();
        assert_eq!(r2.errors, 1, "{r2:?}");
        assert_eq!(r2.embedded, 5, "transient 1-batch error must not abort remaining batches: {r2:?}");
        assert!(r2.embed_skipped.is_none(), "{r2:?}");
        assert_eq!(r2.pending_chunks, 1);
        assert_eq!(calls2.load(Ordering::SeqCst), 3 + 5);
        let _ = fs::remove_dir_all(&root);
    }

    /// Targeted `index_paths` with `force = true` must clear and rebuild ONLY
    /// the named path's own chunks/vectors/links, preserve every other
    /// document's rows (including another document holding identical text/vhash),
    /// reject traversal/missing paths, and never embed unrelated pending docs.
    #[test]
    fn index_paths_rebuilds_only_target_and_preserves_shared_vectors_of_other_docs() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let shared = "跨文档共享的同一段正文，用来验证局部强制重算绝不误伤其他文档的向量行。";
        fs::write(vault.join("a.md"), format!("# 共享\n\n{shared}\n\n参见 [[b]]。\n")).unwrap();
        fs::write(vault.join("b.md"), format!("# 共享\n\n{shared}\n\n参见 [[b]]。\n")).unwrap();
        fs::write(vault.join("c.md"), "# 丙\n\n完全独立的第三篇笔记。\n").unwrap();
        let db = root.join("c.sqlite");
        let mk = |with_embed: bool| IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 300, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: with_embed.then_some(EmbedPass {
                embedder: &embedder,
                concurrency: 1,
                max_pending: 0,
            }),
        };

        let init = index_collection(&mk(true), IndexMode::Manual).unwrap();
        assert_eq!(init.errors, 0, "{:?}", init.first_error);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 3);

        let doc_row = |path: &str| -> (i64, Vec<u8>) {
            let conn = crate::schema::open_ro(&db).unwrap();
            let id: i64 = conn
                .query_row("SELECT id FROM chunks WHERE path = ?1", [path], |r| r.get(0))
                .unwrap();
            let blob = crate::vector::read_blob(&conn, id).unwrap().expect("vector present");
            (id, blob)
        };
        let b_before = doc_row("b.md");
        let c_before = doc_row("c.md");

        // Invalid / traversal / missing paths fail explicitly before touching DB.
        for bad in ["", "  ", "../outside.md", "/etc/passwd", "no-such-file.md", " a.md"] {
            assert!(
                index_paths(&mk(true), &[bad.to_string()], true).is_err(),
                "expected error for `{bad}`"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&db, vault.join(" a.md")).unwrap();
            assert!(resolve_target_path(&vault, " a.md", "c").unwrap_err().to_string().contains("escapes"));
        }

        // Incremental `--path a.md` without `--force` skips unchanged file.
        log.lock().unwrap().clear();
        let inc = index_paths(&mk(true), &["a.md".into()], false).unwrap();
        assert_eq!((inc.scanned, inc.unchanged, inc.updated, inc.embedded), (1, 1, 0, 0), "{inc:?}");
        assert!(log.lock().unwrap().is_empty());

        // Forced `--path a.md --force` clears ONLY a.md's own rows and re-embeds
        // a.md through the provider, while b.md (same text/vhash!) and c.md keep
        // their exact rowids and vector bytes untouched.
        log.lock().unwrap().clear();
        let forced = index_paths(&mk(true), &["./a.md".into()], true).unwrap();
        assert_eq!(forced.errors, 0, "{:?}", forced.first_error);
        assert_eq!((forced.scanned, forced.updated, forced.chunks_reused, forced.embedded), (1, 1, 0, 1), "{forced:?}");
        assert_eq!(log.lock().unwrap().len(), 1, "provider must embed only a.md");
        assert_eq!(doc_row("b.md"), b_before, "shared-text sibling b.md must be untouched");
        assert_eq!(doc_row("c.md"), c_before, "unrelated sibling c.md must be untouched");
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vec"), 3);
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(crate::backlink::count_links(&ro), 1, "a.md -> b.md link preserved");

        // Adding a fourth unembedded note (d.md via --no-embed) must NOT be
        // embedded when targeting only a.md.
        fs::write(vault.join("d.md"), "# 丁\n\n尚未嵌入的第四篇笔记。\n").unwrap();
        let d_only = index_paths(&mk(false), &["d.md".into()], false).unwrap();
        assert_eq!((d_only.indexed, d_only.embedded), (1, 0));
        log.lock().unwrap().clear();
        let re_a = index_paths(&mk(true), &["a.md".into()], true).unwrap();
        assert_eq!(re_a.embedded, 1, "only a.md embedded, never unrelated pending d.md: {re_a:?}");
        assert_eq!(re_a.pending_chunks, 1, "d.md stays pending");
        assert_eq!(log.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// `index_paths` enforces the collection's `ScanOptions` (`.md`, `SKIP_DIRS`,
    /// `include_prefixes`, `exclude_prefixes`, `exclude_globs`, `.keenignore`)
    /// and stamps `format_rev` on a freshly-created DB so repeated `--path` calls
    /// hit the incremental `(mtime, size)` shortcut.
    #[test]
    fn index_paths_enforces_scan_rules_and_sets_format_rev_on_fresh_db() {
        let root = std::env::temp_dir().join(format!("keen-w-path-rules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("notes/drafts")).unwrap();
        fs::create_dir_all(vault.join("notes/ignored")).unwrap();
        fs::create_dir_all(vault.join("notes/.git")).unwrap();
        fs::create_dir_all(vault.join("other")).unwrap();
        fs::write(vault.join(".keenignore"), "notes/ignored/\n").unwrap();
        fs::write(vault.join("notes/ok.md"), "# 合法笔记\n\n符合扫描规则。\n").unwrap();
        fs::write(vault.join("notes/secret.env"), "TOKEN=nope\n").unwrap();
        fs::write(vault.join("notes/.git/config.md"), "# 跳过目录\n").unwrap();
        fs::write(vault.join("notes/drafts/wip.md"), "# 草稿\n").unwrap();
        fs::write(vault.join("notes/ignored/hide.md"), "# 被忽略\n").unwrap();
        fs::write(vault.join("notes/skip.tmp.md"), "# 排除通配\n").unwrap();
        fs::write(vault.join("other/out.md"), "# 不在前缀内\n").unwrap();

        let db = root.join("fresh.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions {
                include_prefixes: vec!["notes/".into()],
                exclude_prefixes: vec!["notes/drafts/".into()],
                exclude_globs: vec!["**/*.tmp.md".into()],
                respect_ignore: true,
                latest_release_only: true,
            },
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };

        for (bad, why) in [
            ("notes/secret.env", "Markdown"),
            ("notes/.git/config.md", "skipped directory"),
            ("notes/drafts/wip.md", "exclude_prefixes"),
            ("notes/ignored/hide.md", "ignore rules"),
            ("notes/skip.tmp.md", "exclude_globs"),
            ("other/out.md", "include_prefixes"),
        ] {
            let err = index_paths(&plan, &[bad.to_string()], false)
                .expect_err(&format!("expected rejection for `{bad}`"));
            assert!(
                err.to_string().contains(why),
                "rejection for `{bad}` should mention `{why}`, got: {err:#}"
            );
        }
        assert!(!db.exists(), "rejected --path calls must fail before creating DB");
        assert!(!crate::autosync::sync_lock_path(&db).exists());

        fs::write(vault.join("notes/.ignore"), "*.draft.md\n!keep.draft.md\n").unwrap();
        fs::write(vault.join("notes/keep.draft.md"), "Reopened draft").unwrap();
        // Fresh DB created via `--path` records FORMAT_REV so the second
        // incremental call hits `(mtime, size)` and reports `unchanged = 1`.
        let paths = ["notes/ok.md".into(), "notes/keep.draft.md".into()];
        let r1 = index_paths(&plan, &paths, false).unwrap();
        assert_eq!((r1.scanned, r1.indexed, r1.unchanged), (2, 2, 0), "{r1:?}");
        let r2 = index_paths(&plan, &["notes/ok.md".into()], false).unwrap();
        assert_eq!((r2.scanned, r2.indexed, r2.updated, r2.unchanged), (1, 0, 0, 1), "{r2:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Under `--force` (`allow_cross_doc_reuse = false`), if a document has two
    /// chunks with the same `vhash` across separate `embed_missing` rounds while
    /// a sibling document already holds an older vector for that `vhash`, Round 2
    /// must copy this run's newly embedded vector — never the sibling's stale one.
    #[test]
    fn force_cross_round_duplicate_vhash_never_copies_sibling_old_vector() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 1\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-force-xround-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        let para = "重复段落内容用于测试跨轮次强制重算时绝不回退复制兄弟文档的旧向量。";
        let mid = "中间隔离段落，保证前后两个相同内容的分块落入不同的嵌入批次轮次。";
        fs::write(vault.join("b.md"), format!("{para}\n")).unwrap();
        fs::write(vault.join("a.md"), format!("{para}\n\n{mid}\n\n{para}\n")).unwrap();

        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions {
                target_chars: 45,
                overlap_chars: 0,
                min_chars: 10,
                ..ChunkOptions::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                concurrency: 1,
                max_pending: 0,
            }),
        };
        index_collection(&plan, IndexMode::Manual).unwrap();

        // Replace b.md's stored vector with a distinct sentinel vector so any
        // accidental copy from b.md is immediately detectable.
        let sentinel = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let b_sentinel_blob = {
            let conn = open_rw(&db, 8, "int8").unwrap();
            let b_id: i64 = conn
                .query_row("SELECT id FROM chunks WHERE path = 'b.md'", [], |r| r.get(0))
                .unwrap();
            crate::vector::put(&conn, b_id, &crate::vector::f32_blob(&sentinel), 8, "int8").unwrap();
            crate::vector::read_blob(&conn, b_id).unwrap().unwrap()
        };

        log.lock().unwrap().clear();
        let forced = index_paths(&plan, &["a.md".into()], true).unwrap();
        assert_eq!(forced.errors, 0, "{:?}", forced.first_error);
        assert_eq!(forced.pending_chunks, 0, "{forced:?}");
        // a.md has 3 chunks (para, mid, para): para embedded once, mid once, 2nd para reused in-run.
        assert_eq!(forced.embedded, 2, "{forced:?}");
        assert_eq!(forced.chunks_reused, 1, "{forced:?}");
        assert_eq!(log.lock().unwrap().len(), 2);

        let conn = crate::schema::open_ro(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM chunks WHERE path = 'a.md' ORDER BY seq ASC")
            .unwrap();
        let a_ids: Vec<i64> = stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(a_ids.len(), 3, "a.md must split into 3 chunks");
        let b0 = crate::vector::read_blob(&conn, a_ids[0]).unwrap().unwrap();
        let b2 = crate::vector::read_blob(&conn, a_ids[2]).unwrap().unwrap();
        assert_eq!(b0, b2, "a.md's duplicate chunks must share this run's fresh vector");
        assert_ne!(b2, b_sentinel_blob, "Round 2 must never copy b.md's stale vector under --force");
        let b_id: i64 = conn
            .query_row("SELECT id FROM chunks WHERE path = 'b.md'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            crate::vector::read_blob(&conn, b_id).unwrap().unwrap(),
            b_sentinel_blob,
            "b.md's own vector must stay untouched"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod format_revision_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::schema::open_rw;
    use std::fs;

    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-fmt-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "---\nx: 1\n---\n# T\n\nbody line\n").unwrap();
        let db = root.join("c.sqlite");
        (vault, db)
    }

    fn index(vault: &std::path::Path, db: &std::path::Path) -> IndexReport {
        let plan = IndexPlan {
            vault_root: vault,
            db_path: db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_collection(&plan, IndexMode::Manual).unwrap()
    }

    #[test]
    fn a_second_run_skips_unchanged_documents() {
        let (vault, db) = setup("stable");
        let first = index(&vault, &db);
        assert_eq!(first.indexed, 1);
        let second = index(&vault, &db);
        assert_eq!(second.unchanged, 1, "nothing changed, so nothing is rewritten");
        assert_eq!(second.updated, 0);
        let _ = fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn upgrade_refreshes_legacy_tokens_without_rechunking() {
        let (vault, db) = setup("legacy-tokens");
        fs::write(vault.join("a.md"), "---\ntags: [XMLParser]\n---\n# Client\n\nHTTPServer 𠀀𠀁𠀂\n").unwrap();
        fs::write(vault.join("plain.md"), "# 笔记\n\n现金流 retryBackoff URL\n").unwrap();
        assert_eq!(index(&vault, &db).indexed, 2);
        let conn = open_rw(&db, 8, "int8").unwrap();
        let vec_before: Vec<(i64, String, String)> = {
            let mut s = conn.prepare("SELECT rowid, chunk_id, vhash FROM vectors ORDER BY rowid").unwrap();
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        // Simulate the v0.5.1 FTS token stream. The file and the stored
        // chunks have not changed, so the incremental scan skips this note.
        conn.execute_batch(
            "DELETE FROM meta WHERE k = 'fts_rev';
             DELETE FROM fts WHERE rowid IN (SELECT id FROM chunks WHERE path = 'a.md');
             INSERT INTO fts(rowid,chunk_id,path,title,heading,body,tags)
             SELECT id,chunk_id,path,'client','client','httpserver 𠀀𠀁𠀂','xmlparser'
             FROM chunks WHERE path = 'a.md';",
        ).unwrap();
        let matches = |term: &str| crate::lexical::search(&conn, term, None, 10).unwrap().0.len();
        assert_eq!(matches("server"), 0);
        assert_eq!(matches("HTTPServer"), 0);
        assert_eq!(matches("现金流"), 1);
        let report = index(&vault, &db);
        assert_eq!((report.unchanged, report.chunks_written, report.embedded), (2, 0, 0));
        assert_eq!(get_meta(&conn, FTS_META).as_deref(), Some(FTS_REV));
        for term in ["HTTPServer", "HTTP", "server", "𠀀𠀁𠀂", "𠀀𠀁", "parser", "现金流", "retryBackoff"] {
            assert_eq!(matches(term), 1, "missing {term}");
        }
        let vec_after: Vec<(i64, String, String)> = {
            let mut s = conn.prepare("SELECT rowid, chunk_id, vhash FROM vectors ORDER BY rowid").unwrap();
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(vec_after, vec_before, "FTS upgrade must not touch vectors");
        assert_eq!(refresh_fts_if_needed(&conn).unwrap(), 0);
        drop(conn);
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn index_paths_stamps_fts_rev_only_on_fresh_db() {
        let (vault, db) = setup("fts-rev-paths");
        fs::write(vault.join("a.md"), "# A\n\nHTTPServer\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n\nIOError\n").unwrap();
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_paths(&plan, &["a.md".into()], false).unwrap();
        {
            let conn = open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, FTS_META).as_deref(), Some(FTS_REV));
        }
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("DELETE FROM meta WHERE k = ?1", [FTS_META]).unwrap();
        }
        index_paths(&plan, &["b.md".into()], false).unwrap();
        {
            let conn = open_ro(&db).unwrap();
            assert_eq!(get_meta(&conn, FTS_META), None, "legacy DB must stay un-stamped until full index");
        }
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_format_revision_forces_a_rechunk_even_when_bytes_are_identical() {
        // This is the failure that hid the frontmatter line-number fix: the file
        // is byte-identical, mtime is identical, doc_hash is identical, so every
        // incremental shortcut says "unchanged" and the stale rows survive.
        let (vault, db) = setup("rev");
        let first = index(&vault, &db);
        assert_eq!(first.indexed, 1);

        // Simulate an index built by an older revision.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            upsert_meta(&conn, "format_rev", "1").unwrap();
        }
        let second = index(&vault, &db);
        assert_eq!(second.unchanged, 0, "a revision bump must re-read every document");
        assert!(second.updated >= 1, "the document must be rebuilt, got {second:?}");
        let conn = open_rw(&db, 8, "int8").unwrap();
        assert_eq!(get_meta(&conn, "format_rev").as_deref(), Some(FORMAT_REV));
        let _ = fs::remove_dir_all(vault.parent().unwrap());
    }
}

#[cfg(test)]
mod background_refresh_tests {
    use super::*;
    use crate::autosync::{parse_stamp, sync_lock_path, SyncStamp};
    use crate::chunk::ChunkOptions;
    use crate::provider::Embedder;
    use crate::scan::ScanOptions;
    use crate::schema::open_rw;
    use crate::testutil::start_stub;
    use std::fs;
    use std::fs::OpenOptions;

    fn plan_for<'a>(vault: &'a Path, db: &'a Path) -> IndexPlan<'a> {
        IndexPlan {
            vault_root: vault,
            db_path: db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        }
    }

    fn stamp(db: &Path) -> Option<SyncStamp> {
        parse_stamp(&fs::read_to_string(sync_lock_path(db)).unwrap())
    }

    fn links_fixture(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-w-links-{name}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "---\nsources: b\n---\n").unwrap();
        fs::write(vault.join("b.md"), "target").unwrap();
        fs::write(vault.join("c.md"), "---\nsources: b\n---\nbody").unwrap();
        (vault, root.join("c.sqlite"))
    }

    #[test]
    fn fresh_links_keep_frontmatter_sources_even_without_chunks() {
        let (vault, db) = links_fixture("full");
        fs::write(vault.join("a.md"), "---\nsources: [{resource: b, kind: msg}]\n---\n").unwrap();
        fs::write(vault.join("msg.md"), "not a source").unwrap();
        let plan = plan_for(&vault, &db);
        let first = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((first.chunks_written, first.links_resolved), (3, 2));
        assert_eq!(crate::backlink::indegrees(&open_existing(&db).unwrap()).get("b.md"), Some(&2));
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().links_resolved, 2);
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn fresh_links_from_targeted_index_skip_backfill() {
        let (vault, db) = links_fixture("paths");
        // A schema-only DB is empty too. Fail if an upgrade pass tries to
        // discard and re-extract the targets just written by the path indexer.
        open_rw(&db, 8, "int8").unwrap().execute_batch(
            "CREATE TRIGGER reject_backfill BEFORE DELETE ON link_targets
             BEGIN SELECT RAISE(ABORT, 'unexpected backfill'); END;",
        ).unwrap();
        let plan = plan_for(&vault, &db);
        let paths = ["a.md".into(), "b.md".into(), "c.md".into()];
        let first = index_paths(&plan, &paths, false).unwrap();
        assert_eq!((first.errors, first.links_resolved), (0, 2), "{first:?}");
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn legacy_links_backfill_preserves_chunkless_targets_and_retries_resolution() {
        use crate::backlink::{LINKS_DIRTY, LINKS_META, LINKS_REV};
        let (vault, db) = links_fixture("legacy");
        let plan = plan_for(&vault, &db);
        index_collection(&plan, IndexMode::Manual).unwrap();
        let conn = open_rw(&db, 8, "int8").unwrap();
        conn.execute_batch(
            "DELETE FROM meta WHERE k = 'links_rev';
             DELETE FROM links;
             DELETE FROM link_targets;
             INSERT INTO link_targets VALUES ('a.md', 'b'), ('c.md', 'a');
             CREATE TRIGGER fail_resolution BEFORE INSERT ON links
             BEGIN SELECT RAISE(ABORT, 'resolution failed'); END;",
        ).unwrap();
        // A document commit must not turn a missing revision into a finished backfill.
        fs::write(vault.join("b.md"), "edited target").unwrap();
        let failed = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((failed.errors, failed.updated), (1, 1));
        assert_eq!(get_meta(&conn, LINKS_META).as_deref(), Some(LINKS_DIRTY));
        conn.execute_batch(
            "DROP TRIGGER fail_resolution;
             CREATE TRIGGER reject_backfill BEFORE DELETE ON link_targets
             BEGIN SELECT RAISE(ABORT, 'unexpected second backfill'); END;",
        ).unwrap();
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.errors, retry.chunks_written, retry.links_resolved), (0, 0, 2));
        assert_eq!(crate::backlink::indegrees(&conn).get("b.md"), Some(&2));
        assert_eq!(get_meta(&conn, LINKS_META).as_deref(), Some(LINKS_REV));
        drop(conn);
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn idle_index_resolves_links_after_an_interrupted_edit_or_deletion() {
        let (vault, db) = links_fixture("interrupted");
        let plan = plan_for(&vault, &db);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().links_resolved, 2);
        let conn = open_rw(&db, 8, "int8").unwrap();
        // Stop after the document commit but before finalize_links.
        conn.execute_batch(
            "CREATE TRIGGER interrupt BEFORE INSERT ON meta WHEN NEW.k = 'built_at'
             BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
        ).unwrap();
        fs::write(vault.join("a.md"), "no link").unwrap();
        assert!(index_paths(&plan, &["a.md".into()], false).unwrap_err().to_string().contains("interrupted"));
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.unchanged, retry.links_resolved), (3, 1));
        fs::remove_file(vault.join("b.md")).unwrap();
        assert!(index_collection(&plan, IndexMode::Manual).unwrap_err().to_string().contains("interrupted"));
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.unchanged, retry.links_resolved), (2, 0));
        drop(conn);
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn forced_path_repairs_lost_links_without_reembedding_other_notes() {
        let (vault, db) = links_fixture("force");
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\n"
        )).unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let mut plan = IndexPlan {
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 1, max_pending: 0 }),
            ..plan_for(&vault, &db)
        };
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 2);
        let conn = open_rw(&db, 8, "int8").unwrap();
        conn.execute_batch(
            "DELETE FROM link_targets WHERE src_path = 'a.md';
             DELETE FROM links WHERE src_path = 'a.md';",
        ).unwrap();
        plan.embed = None;
        let target = ["a.md".into()];
        assert_eq!(index_paths(&plan, &target, false).unwrap().links_resolved, 1);
        let restored = index_paths(&plan, &target, true).unwrap();
        assert_eq!((restored.updated, restored.chunks_written, restored.links_resolved), (1, 0, 2));
        // A leading space distinguishes this source from its embedded neighbour.
        fs::write(vault.join(" b.md"), "---\nsources: b\n---\n").unwrap();
        let spaced = index_paths(&plan, &[" b.md".into()], true).unwrap();
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 2);
        assert_eq!((spaced.indexed, spaced.links_resolved), (1, 3));
        assert_eq!(log.lock().unwrap().len(), 2);
        drop(conn);
        fs::remove_dir_all(vault.parent().unwrap()).unwrap();
    }

    #[test]
    fn refresh_detects_same_size_edits_within_the_same_second() {
        let root = std::env::temp_dir().join(format!("keen-w-subsec-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let plan = plan_for(&vault, &db);
        let path = vault.join("a.md");
        let set_note = |text: &str, nanos| {
            fs::write(&path, text).unwrap();
            OpenOptions::new().write(true).open(&path).unwrap().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, nanos),
            ).unwrap();
        };
        set_note("# A\n\nfirst note\n", 100_000_000);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().indexed, 1);

        let stored_doc = |conn: &Connection| {
            conn.query_row("SELECT doc_hash, mtime, size, indexed_at FROM docs", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
            }).unwrap()
        };
        let original = {
            let conn = open_rw(&db, 8, "int8").unwrap();
            let original = stored_doc(&conn);
            conn.execute("ALTER TABLE docs DROP COLUMN mtime_subsec_ns", []).unwrap();
            original
        };
        let legacy = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((legacy.unchanged, legacy.mtime_refreshed, legacy.chunks_written), (1, 1, 0));
        assert_eq!(stored_doc(&open_ro(&db).unwrap()), original);
        assert_eq!(original.1, 1_700_000_000);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().mtime_refreshed, 0);

        set_note("# A\n\nother note\n", 200_000_000);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().updated, 1);
        set_note("# A\n\nthird note\n", 900_000_000);
        assert_eq!(index_paths(&plan, &["a.md".into()], false).unwrap().updated, 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_mtime_storm_never_delays_a_new_note_and_batches_verified_mtimes() {
        let root = std::env::temp_dir().join(format!("keen-w-storm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 0..105 {
            fs::write(vault.join(format!("n{i:03}.md")), format!("# Note {i}\n\nbody {i:03}\n")).unwrap();
        }
        let db = root.join("c.sqlite");
        let plan = plan_for(&vault, &db);
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().indexed, 105);

        // An mtime storm: every stored mtime is older than the files, one note
        // is edited with the exact same byte length, and one note is new.
        {
            let conn = open_rw(&db, 8, "int8").unwrap();
            conn.execute("UPDATE docs SET mtime = mtime - 100", []).unwrap();
        }
        fs::write(vault.join("n000.md"), "# Note 0\n\nEDIT 000\n").unwrap();
        fs::write(vault.join("brand_new.md"), "# Brand New\nfresh token zeta\n").unwrap();

        let full = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(full.indexed, 1, "brand_new.md indexed");
        assert_eq!(full.updated, 1, "a same-size edit must never be skipped");
        assert_eq!(full.unchanged, 104, "the storm is verified, not re-written");
        assert_eq!(full.mtime_refreshed, 104, "verified mtimes are batch-refreshed");

        let idle = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(idle.unchanged, 106);
        assert_eq!(idle.indexed + idle.updated, 0, "the persisted mtimes are authoritative");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_manual_run_stamps_clean_and_publishes_its_duration() {
        let root = std::env::temp_dir().join(format!("keen-w-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nfirst note\n").unwrap();
        let db = root.join("c.sqlite");
        let plan = plan_for(&vault, &db);

        let report = index_collection(&plan, IndexMode::Manual).unwrap();
        assert!(!report.skipped);
        assert!(matches!(stamp(&db), Some(SyncStamp::Clean(_))), "{:?}", stamp(&db));
        let ro = crate::schema::open_ro(&db).unwrap();
        assert!(get_meta(&ro, SYNC_LAST_SECS_META).is_some(), "the next run needs an ETA source");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_sync_lock_cannot_overwrite_its_target() {
        let root = std::env::temp_dir().join(format!("keen-w-lock-link-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("c.sqlite");
        let target = root.join("note.md");
        fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, sync_lock_path(&db)).unwrap();
        assert!(index_collection(&plan_for(&root, &db), IndexMode::Manual).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
        assert!(!db.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_background_run_skips_a_collection_another_refresh_owns() {
        let root = std::env::temp_dir().join(format!("keen-w-busy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nfirst note\n").unwrap();
        let db = root.join("c.sqlite");
        let plan = plan_for(&vault, &db);
        index_collection(&plan, IndexMode::Manual).unwrap();

        // A sibling refresh holds the sidecar: the detached run must skip
        // without an error, without a stamp, and without touching the index.
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(sync_lock_path(&db))
            .unwrap();
        crate::autosync::try_lock(&holder).unwrap();
        let before = stamp(&db);
        let report = index_collection(&plan, IndexMode::Background).unwrap();
        assert!(report.skipped, "{report:?}");
        assert_eq!(report.indexed + report.updated + report.removed, 0);
        assert_eq!(stamp(&db), before, "a skipped collection keeps its stamp");
        drop(holder);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_document_leaves_a_backoff_stamp() {
        let root = std::env::temp_dir().join(format!("keen-w-error-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("ok.md"), "# Ok\n\nhealthy note\n").unwrap();
        fs::write(vault.join("bad.md"), [0xffu8, 0xfe]).unwrap();
        let db = root.join("c.sqlite");
        let plan = plan_for(&vault, &db);

        let report = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(report.errors, 1);
        assert!(
            matches!(stamp(&db), Some(SyncStamp::Backoff { phase, .. }) if phase == "error"),
            "{:?}",
            stamp(&db)
        );

        // The failed document is remembered, and the next run retries it.
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, FAILED_DOCS_META).as_deref(), Some("[\"bad.md\"]"));
        drop(ro);
        fs::write(vault.join("bad.md"), "# Bad\n\nnow readable\n").unwrap();
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(retry.indexed + retry.updated, 1, "{retry:?}");
        assert_eq!(retry.errors, 0, "{retry:?}");
        assert!(matches!(stamp(&db), Some(SyncStamp::Clean(_))));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vector_backlog_is_deferred_or_guarded_by_the_stamp() {
        let root = std::env::temp_dir().join(format!("keen-w-backlog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nfirst note\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n\nsecond note\n").unwrap();
        let db = root.join("c.sqlite");

        // A collection that wants vectors but was indexed with `--no-embed`.
        let mut plan = plan_for(&vault, &db);
        plan.provider_id = "openai-compatible";
        plan.model_id = "mock-embed";
        index_collection(&plan, IndexMode::Manual).unwrap();
        assert!(
            matches!(stamp(&db), Some(SyncStamp::Backoff { phase, .. }) if phase == "embed_deferred"),
            "{:?}",
            stamp(&db)
        );

        // The spend guard: the backlog is reported, never sent, and the stamp
        // keeps the next search from re-triggering it on every query.
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\nbatch_size = 32\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let guarded = IndexPlan {
            embed: Some(EmbedPass {
                embedder: &embedder,
                concurrency: 1,
                max_pending: 1, // two chunks wait, one may not be sent
            }),
            ..plan
        };
        let report = index_collection(&guarded, IndexMode::Manual).unwrap();
        assert!(report.embed_skipped.is_some(), "{report:?}");
        assert_eq!(report.errors, 0);
        assert!(
            matches!(stamp(&db), Some(SyncStamp::Backoff { phase, .. }) if phase == "embed_limit"),
            "{:?}",
            stamp(&db)
        );
        assert!(log.lock().unwrap().is_empty());

        // An old queue misses b.md and names a vanished file. A targeted run
        // may embed only a.md, then the full run must still discover b.md.
        let conn = open_rw(&db, 8, "int8").unwrap();
        let legacy = r#"["a.md","gone.md"]"#;
        upsert_meta(&conn, "auto_sync_pending_embed", legacy).unwrap();
        let one = index_paths(&guarded, &["a.md".into()], false).unwrap();
        assert_eq!((one.unchanged, one.embedded, one.pending_chunks), (1, 1, 1));
        assert!(log.lock().unwrap()[0].contains("first note"));
        assert_eq!(get_meta(&conn, "auto_sync_pending_embed").as_deref(), Some(legacy));
        let rest = index_collection(&guarded, IndexMode::Background).unwrap();
        assert_eq!((rest.unchanged, rest.embedded, rest.pending_chunks), (2, 1, 0));
        assert!(log.lock().unwrap()[1].contains("second note"));
        assert!(matches!(stamp(&db), Some(SyncStamp::Clean(_))));
        assert_eq!(get_meta(&conn, "auto_sync_pending_embed").as_deref(), Some(legacy));
        drop(conn);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn indexing_rejects_degenerate_mrl_prefix_and_retries_pending_chunk() {
        exercise_failed_embedding_batch(4, "f32");
    }

    #[test]
    fn all_zero_quantization_keeps_successful_sibling_batches() {
        exercise_failed_embedding_batch(8192, "int8");
    }

    fn exercise_failed_embedding_batch(dims: usize, quant: &str) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!("keen-w-zero-prefix-{dims}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nbad prefix witness\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n\ngood sibling vector\n").unwrap();
        let db = root.join("c.sqlite");

        let fail = Arc::new(AtomicBool::new(true));
        let bad_prefix = fail.clone();
        let native = dims.max(8);
        let url = crate::testutil::start_stub_response(move |req| {
            let text = req["input"][0].as_str().unwrap();
            let mut vector = vec![0.0f32; native];
            if text.contains("bad prefix witness") && bad_prefix.load(Ordering::Relaxed) {
                if dims < native { vector[dims] = 1.; } else { vector.fill(1.); }
            } else {
                vector[0] = 1.;
            }
            serde_json::json!({"data": [{"index": 0, "embedding": vector}]}).to_string()
        });
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = {native}\nbatch_size = 1\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let plan = IndexPlan {
            dims,
            quant,
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder: &embedder,
                concurrency: 2,
                max_pending: 0,
            }),
            ..plan_for(&vault, &db)
        };

        let report = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((report.embedded, report.errors, report.pending_chunks), (1, 1, 1), "{report:?}");
        let conn = crate::schema::open_ro(&db).unwrap();
        assert_eq!(crate::vector::count_missing_for_paths(&conn, &["a.md".into()]).unwrap(), 1);
        assert_eq!(get_meta(&conn, "auto_sync_pending_embed"), None);
        drop(conn);

        fail.store(false, Ordering::Relaxed);
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.embedded, retry.errors, retry.pending_chunks), (1, 0, 0), "{retry:?}");
        let _ = fs::remove_dir_all(&root);
    }

    fn legacy_blob_plan<'a>(vault: &'a Path, db: &'a Path, embedder: &'a Embedder) -> IndexPlan<'a> {
        IndexPlan {
            dims: 4,
            quant: "f32",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass {
                embedder,
                concurrency: 1,
                max_pending: 0,
            }),
            ..plan_for(vault, db)
        }
    }

    fn mock_embedder(url: &str) -> Embedder {
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\nbatch_size = 1\n"
        )).unwrap();
        Embedder::from_config(&cfg).unwrap().unwrap()
    }

    fn check_move_before_redirect(mode: Option<IndexMode>) {
        let root = std::env::temp_dir().join(format!("keen-w-move-{mode:?}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let plan = legacy_blob_plan(&vault, &db, &embedder);
        let stored = |path: &str| -> Vec<u8> {
            let conn = open_ro(&db).unwrap();
            let id = conn.query_row("SELECT id FROM chunks WHERE path=?1", [path], |r| r.get(0)).unwrap();
            crate::vector::read_blob(&conn, id).unwrap().unwrap()
        };
        let old = vault.join("a.md");
        fs::write(&old, "The original note is longer than the redirect left behind.").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 1);
        let original = stored("a.md");
        log.lock().unwrap().clear();

        fs::rename(&old, vault.join("z.md")).unwrap();
        let redirect = "Moved to [[z]]";
        fs::write(&old, redirect).unwrap();
        let r = match mode {
            Some(mode) => index_collection(&plan, mode),
            None => index_paths(&plan, &["a.md".into(), "z.md".into()], false),
        }.unwrap();
        assert_eq!(*log.lock().unwrap(), [redirect], "{r:?}");
        assert_eq!((r.indexed, r.updated, r.chunks_reused, r.embedded, r.pending_chunks, r.errors), (1, 1, 1, 1, 0, 0));
        assert_eq!(stored("z.md"), original);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn move_before_redirect_full() {
        check_move_before_redirect(Some(IndexMode::Manual));
    }

    #[test]
    fn move_before_redirect_background() {
        check_move_before_redirect(Some(IndexMode::Background));
    }

    #[test]
    fn move_before_redirect_targeted() {
        check_move_before_redirect(None);
    }

    fn failed_backlog(mode: Option<IndexMode>, limit: usize) {
        let root = std::env::temp_dir().join(format!("keen-w-failed-{mode:?}-{limit}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let mut pass = plan.embed.take().unwrap();
        fs::write(vault.join("bad.md"), "old text").unwrap();
        fs::write(vault.join("ok.md"), "healthy text").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().pending_chunks, 2);
        fs::write(vault.join("bad.md"), [0xff]).unwrap();
        pass.max_pending = limit;
        plan.embed = Some(pass);
        let r = match mode {
            Some(mode) => index_collection(&plan, mode),
            None => index_paths(&plan, &["bad.md".into(), "ok.md".into()], false),
        }.unwrap();
        assert_eq!(r.errors, 1, "{r:?}");
        assert_eq!(*log.lock().unwrap(), ["healthy text"], "{r:?}");
        assert_eq!((r.embedded, r.pending_chunks), (1, 0), "{r:?}");
        let conn = open_ro(&db).unwrap();
        assert!(load_failed_docs(&conn).contains("bad.md"));
        let old: String = conn.query_row("SELECT text FROM chunks WHERE path='bad.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(old, "old text");
        fs::write(vault.join("bad.md"), "recovered text").unwrap();
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.errors, retry.embedded, retry.pending_chunks), (0, 1, 0));
        assert_eq!(*log.lock().unwrap(), ["healthy text", "recovered text"]);
        assert!(load_failed_docs(&conn).is_empty());
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn index_paths_honours_ignore_rules_added_while_waiting_for_the_lock() {
        let root = std::env::temp_dir().join(format!("keen-w-path-lock-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let plan = legacy_blob_plan(&vault, &db, &embedder);
        index_collection(&plan, IndexMode::Manual).unwrap();
        fs::write(vault.join("private.md"), "private text").unwrap();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let holder = ManualIndexLock::acquire(&db).unwrap();
            let worker = scope.spawn(|| {
                ready.wait();
                index_paths(&plan, &["private.md".into()], false)
            });
            ready.wait();
            std::thread::sleep(std::time::Duration::from_millis(50));
            fs::write(vault.join(".keenignore"), "private.md\n").unwrap();
            drop(holder);
            let err = worker.join().unwrap().unwrap_err();
            assert!(err.to_string().contains("ignore rules"), "{err}");
        });
        assert!(log.lock().unwrap().is_empty());
        let docs: i64 = open_ro(&db).unwrap().query_row("SELECT count(*) FROM docs", [], |r| r.get(0)).unwrap();
        assert_eq!(docs, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_release_keeps_the_previous_book_searchable_until_recovery() {
        let root = std::env::temp_dir().join(format!("keen-w-release-{}", std::process::id()));
        let vault = root.join("vault");
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let old = "releases/1.0/book.md";
        let new = "releases/2.0/book.md";
        fs::create_dir_all(vault.join("releases/1.0")).unwrap();
        fs::write(vault.join(old), "original manuscript").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 1);

        // A deferred sibling must not be sent after its release leaves the scan.
        let pass = plan.embed.take();
        fs::write(vault.join("releases/1.0/appendix.md"), "old appendix").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().pending_chunks, 1);
        plan.embed = pass;
        fs::create_dir_all(vault.join("releases/2.0")).unwrap();
        fs::write(vault.join(new), [0xff]).unwrap();
        let failed = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((failed.errors, failed.removed, failed.embedded, failed.pending_chunks), (1, 0, 0, 0), "{failed:?}");
        assert_eq!(failed.failed_paths[0].0, new);
        let conn = open_ro(&db).unwrap();
        assert_eq!(load_failed_docs(&conn), HashSet::from([new.to_string()]));
        assert_eq!(crate::lexical::search(&conn, "original", None, 1).unwrap().0[0].path, old);
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 1);
        assert_eq!(*log.lock().unwrap(), ["original manuscript"]);

        fs::remove_file(vault.join("releases/1.0/appendix.md")).unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().removed, 1);
        fs::write(vault.join(new), "revised manuscript").unwrap();
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.errors, retry.removed, retry.indexed, retry.embedded), (0, 1, 1, 1), "{retry:?}");
        assert!(load_failed_docs(&conn).is_empty());
        assert!(crate::lexical::search(&conn, "original", None, 1).unwrap().0.is_empty());
        assert_eq!(crate::lexical::search(&conn, "revised", None, 1).unwrap().0[0].path, new);
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 1);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_release_does_not_keep_excluded_predecessors() {
        let root = std::env::temp_dir().join(format!("keen-w-excluded-release-{}", std::process::id()));
        let vault = root.join("vault");
        let db = root.join("c.sqlite");
        let mut plan = plan_for(&vault, &db);
        let old = vault.join("releases/1.0");
        fs::create_dir_all(&old).unwrap();
        let excluded = [
            "old-ignored.md", "old-glob.md", "old-prefix.md", "outside.md",
            #[cfg(unix)]
            "old-link.md",
        ];
        for name in excluded {
            fs::write(old.join(name), "restricted").unwrap();
        }
        fs::write(old.join("old.md"), "allowed").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().indexed, excluded.len() + 1);
        fs::write(vault.join(".keenignore"), "old-ignored.md\n").unwrap();
        plan.scan.exclude_globs = vec!["*-glob.md".into()];
        plan.scan.exclude_prefixes = vec!["releases/1.0/old-prefix".into()];
        plan.scan.include_prefixes = vec!["releases/1.0/old".into(), "releases/2.0/".into()];
        #[cfg(unix)]
        {
            fs::remove_file(old.join("old-link.md")).unwrap();
            std::os::unix::fs::symlink("outside.md", old.join("old-link.md")).unwrap();
        }
        fs::create_dir_all(vault.join("releases/2.0")).unwrap();
        fs::write(vault.join("releases/2.0/new.md"), [0xff]).unwrap();
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((r.errors, r.removed), (1, excluded.len()), "{r:?}");
        let active: String = open_ro(&db).unwrap()
            .query_row("SELECT path FROM docs WHERE active=1", [], |r| r.get(0)).unwrap();
        assert_eq!(active, "releases/1.0/old.md");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_pending_release_keeps_its_predecessor() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("keen-w-pending-release-{}", std::process::id()));
        let vault = root.join("vault");
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let pass = plan.embed.take();
        plan.scan.latest_release_only = false;
        let old = "releases/1.0/old.md";
        let new = "releases/2.0/new.md";
        fs::create_dir_all(vault.join("releases/1.0")).unwrap();
        fs::create_dir_all(vault.join("releases/2.0")).unwrap();
        fs::write(vault.join(old), "original manuscript").unwrap();
        fs::write(vault.join(new), "revised manuscript").unwrap();
        fs::write(vault.join("gone.md"), "gone").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().pending_chunks, 3);

        plan.scan.latest_release_only = true;
        plan.embed = pass;
        fs::remove_file(vault.join("gone.md")).unwrap();
        fs::set_permissions(vault.join(new), fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(vault.join(new)).is_err() { // Root can bypass permission bits.
            let r = index_collection(&plan, IndexMode::Manual).unwrap();
            assert_eq!((r.errors, r.removed, r.embedded, r.pending_chunks), (1, 1, 0, 0), "{r:?}");
            assert_eq!(r.failed_paths[0].0, new);
            assert!(log.lock().unwrap().is_empty());
            let hits = crate::lexical::search(&open_ro(&db).unwrap(), "original", None, 1).unwrap().0;
            assert_eq!(hits[0].path, old);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_backlog_is_not_dispatched_by_full_index() {
        failed_backlog(Some(IndexMode::Manual), 0);
    }

    #[test]
    fn failed_backlog_does_not_consume_background_budget() {
        failed_backlog(Some(IndexMode::Background), 1);
    }

    #[test]
    fn failed_backlog_is_excluded_from_targeted_dispatch_and_budget() {
        failed_backlog(None, 1);
        failed_backlog(None, 0);
    }

    #[cfg(unix)]
    fn check_literal_backslash_backfill(targeted: bool) {
        let root = std::env::temp_dir().join(format!("keen-w-backslash-{targeted}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let rel = r"2026\meeting.md";
        fs::write(vault.join(rel), "quorum minutes").unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let index = |plan: &IndexPlan<'_>| if targeted {
            index_paths(plan, &[rel.into()], false)
        } else {
            index_collection(plan, IndexMode::Manual)
        }.unwrap();
        let pass = plan.embed.take();
        let first = index(&plan);
        assert_eq!((first.errors, first.embedded, first.pending_chunks), (0, 0, 1), "{first:?}");
        plan.embed = pass;
        let next = index(&plan);
        assert_eq!((next.errors, next.embedded, next.pending_chunks), (0, 1, 0), "{next:?}");
        assert_eq!(*log.lock().unwrap(), ["quorum minutes"]);
        let (hits, _) = crate::lexical::search(&open_ro(&db).unwrap(), "quorum", None, 1).unwrap();
        assert_eq!(hits[0].path, rel);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslash_backfill_full() {
        check_literal_backslash_backfill(false);
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslash_backfill_targeted() {
        check_literal_backslash_backfill(true);
    }

    #[cfg(unix)]
    fn check_unreadable_backlog(mode: Option<IndexMode>, limit: usize) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("keen-w-chmod-{mode:?}-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let mut pass = plan.embed.take().unwrap();
        let bad = vault.join("bad.md");
        fs::write(&bad, "private text").unwrap();
        fs::write(vault.join("ok.md"), "healthy text").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().pending_chunks, 2);
        let perms = fs::metadata(&bad).unwrap().permissions();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&bad).is_ok() { // Root can bypass permission bits.
            fs::remove_dir_all(root).unwrap();
            return;
        }
        pass.max_pending = limit;
        plan.embed = Some(pass);
        let r = match mode {
            Some(mode) => index_collection(&plan, mode),
            None => index_paths(&plan, &["bad.md".into(), "ok.md".into()], false),
        }.unwrap();
        fs::set_permissions(&bad, perms).unwrap();
        assert_eq!(*log.lock().unwrap(), ["healthy text"], "{r:?}");
        assert_eq!((r.errors, r.unchanged, r.embedded, r.pending_chunks), (1, 1, 1, 0), "{r:?}");
        assert!(load_failed_docs(&open_ro(&db).unwrap()).contains("bad.md"));
        let retry = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((retry.errors, retry.embedded), (0, 1));
        assert_eq!(*log.lock().unwrap(), ["healthy text", "private text"]);
        assert!(load_failed_docs(&open_ro(&db).unwrap()).is_empty());

        // Once embedded, an unchanged note needs no file open on idle refreshes.
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
        let idle = index_collection(&plan, IndexMode::Background).unwrap();
        assert_eq!((idle.errors, idle.unchanged, idle.embedded), (0, 2, 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_backlog_full() {
        check_unreadable_backlog(Some(IndexMode::Manual), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_backlog_targeted() {
        check_unreadable_backlog(None, 0);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_backlog_background_with_limit() {
        check_unreadable_backlog(Some(IndexMode::Background), 1);
    }

    #[test]
    fn disabled_embedding_preserves_the_historical_model_and_its_hashes() {
        let root = std::env::temp_dir().join(format!("keen-w-disabled-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        let pass = plan.embed.take();
        fs::write(vault.join("a.md"), "shared text").unwrap();
        index_collection(&plan, IndexMode::Manual).unwrap();
        let lexical = IndexPlan { provider_id: "disabled", model_id: "other-model", ..plan_for(&vault, &db) };
        let conn = open_ro(&db).unwrap();
        let profile = get_meta(&conn, "profile_hash").unwrap();
        let r = index_collection(&lexical, IndexMode::Manual).unwrap();
        assert_eq!((r.pending_chunks, r.unchanged), (0, 1));
        plan.embed = pass;
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 1);
        fs::write(vault.join("b.md"), "shared text").unwrap();
        let r = index_paths(&lexical, &["b.md".into()], false).unwrap();
        assert_eq!((r.indexed, r.embedded, r.pending_chunks), (1, 0, 0));
        assert_eq!(get_meta(&conn, "profile_hash"), Some(profile));
        assert_eq!(get_meta(&conn, "model").as_deref(), Some("mock-embed"));
        assert_eq!(get_meta(&conn, "dims").as_deref(), Some("4"));
        assert_eq!(get_meta(&conn, "quant").as_deref(), Some("f32"));
        let mut other = legacy_blob_plan(&vault, &db, &embedder);
        other.model_id = "another-model";
        assert!(index_collection(&other, IndexMode::Manual).is_err());
        let restored = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(restored.embedded, 0, "{restored:?}");
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 2);
        assert_eq!(log.lock().unwrap().len(), 1);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disabled_embedding_can_be_enabled_without_rechunking_or_duplicate_requests() {
        let root = std::env::temp_dir().join(format!("keen-w-enable-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let embedder = mock_embedder(&url);
        let plan = legacy_blob_plan(&vault, &db, &embedder);
        let lexical = IndexPlan {
            provider_id: "disabled", model_id: embedder.model_id(), dims: 4, quant: "f32",
            ..plan_for(&vault, &db)
        };
        fs::write(vault.join("a.md"), "shared text").unwrap();
        index_collection(&lexical, IndexMode::Manual).unwrap();
        fs::write(vault.join("b.md"), "shared text").unwrap();
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((r.unchanged, r.indexed, r.embedded), (1, 1, 1), "{r:?}");
        assert_eq!(log.lock().unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embed_limit_counts_a_missing_mapping_before_sending() {
        let root = std::env::temp_dir().join(format!("keen-w-map-limit-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\n"
        )).unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        plan.embed.as_mut().unwrap().max_pending = 1;
        fs::write(vault.join("a.md"), "first note").unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 1);
        log.lock().unwrap().clear();
        let idle = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((idle.unchanged, idle.embedded, idle.pending_chunks), (1, 0, 0));
        assert!(idle.embed_skipped.is_none() && log.lock().unwrap().is_empty());

        let conn = open_rw(&db, 4, "f32").unwrap();
        conn.execute("DELETE FROM vectors", []).unwrap(); // The stored vec row survives.
        fs::write(vault.join("b.md"), "second note").unwrap();
        let result = index_collection(&plan, IndexMode::Manual);
        assert_eq!(log.lock().unwrap().len(), 0, "{result:?}");
        let report = result.unwrap();
        assert_eq!((report.errors, report.embedded, report.pending_chunks), (0, 0, 2));
        assert!(report.embed_skipped.unwrap().contains("2 chunks"));
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 1);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embed_limit_blocks_the_first_batch_when_orphans_hide_later_batches() {
        let root = std::env::temp_dir().join(format!("keen-w-orphan-limit-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 1..=3 {
            fs::write(vault.join(format!("{i}.md")), format!("note {i}")).unwrap();
        }
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\nbatch_size = 1\n"
        )).unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        plan.embed.as_mut().unwrap().max_pending = 1;
        let conn = open_rw(&db, 4, "f32").unwrap();
        for orphan in [101, 102] {
            crate::vector::store_blob(&conn, orphan, &crate::vector::f32_blob(&[1.0; 4]), "f32").unwrap();
        }
        let report = index_collection(&plan, IndexMode::Background).unwrap();
        assert_eq!(log.lock().unwrap().len(), 0, "{report:?}");
        assert_eq!((report.errors, report.embedded, report.pending_chunks), (0, 0, 3));
        assert!(report.embed_skipped.unwrap().contains("3 chunks"));
        assert!(matches!(stamp(&db), Some(SyncStamp::Backoff { phase, .. }) if phase == "embed_limit"));
        assert_eq!(crate::vector::count_vectors(&conn).unwrap(), 2);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    fn seed_legacy_blob(conn: &Connection, path: &str, seq: i64) -> Vec<u8> {
        let rowid: i64 = conn
            .query_row("SELECT id FROM chunks WHERE path = ?1 AND seq = ?2", params![path, seq], |r| r.get(0))
            .unwrap();
        let blob = crate::vector::f32_blob(&[f32::NAN; 4]);
        let tx = conn.unchecked_transaction().unwrap();
        crate::turso_store::write(&tx, |db| {
            crate::turso_store::insert(db, [Ok((rowid, blob.clone()))])
        }).unwrap();
        tx.commit().unwrap();
        blob
    }

    #[test]
    fn cross_document_reuse_skips_legacy_blob_and_embeds_pending_copies() {
        let root = std::env::temp_dir().join(format!("keen-w-legacy-copy-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let plan = legacy_blob_plan(&vault, &db, &embedder);
        let deferred = IndexPlan { embed: None, ..legacy_blob_plan(&vault, &db, &embedder) };
        let poisoned = "# A\n\noriginal note content\n";
        let clean = "# Clean\n\na separate valid note\n";
        fs::write(vault.join("a.md"), poisoned).unwrap();
        fs::write(vault.join("clean.md"), clean).unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 2);
        let conn = open_rw(&db, 4, "f32").unwrap();
        let bad_blob = seed_legacy_blob(&conn, "a.md", 0);
        let neighbors = crate::vector::knn_with_filter(&conn, &[1.; 4], 4, "f32", 10, None, None).unwrap();
        let bad_id = neighbors.first_invalid.expect("damaged vector should be reported");
        assert!(crate::vector::location(&conn, bad_id).contains("a.md"));
        assert_eq!(neighbors.rows.len(), 1, "healthy row must remain searchable");
        assert_ne!(neighbors.rows[0].0, bad_id);
        drop(conn);

        fs::write(vault.join("b.md"), poisoned).unwrap();
        fs::write(vault.join("clean-copy.md"), clean).unwrap();
        let deferred_report = index_paths(&deferred, &["b.md".into(), "clean-copy.md".into()], false).unwrap();
        assert_eq!((deferred_report.chunks_reused, deferred_report.pending_chunks), (1, 1), "{deferred_report:?}");

        log.lock().unwrap().clear();
        let filled = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!((filled.embedded, filled.pending_chunks, filled.errors), (1, 0, 0), "{filled:?}");
        assert_eq!(log.lock().unwrap().len(), 1);
        let conn = open_ro(&db).unwrap();
        let stored = |path: &str| -> Vec<u8> {
            let id = conn.query_row("SELECT id FROM chunks WHERE path=?1", [path], |r| r.get(0)).unwrap();
            crate::vector::read_blob(&conn, id).unwrap().unwrap()
        };
        assert_eq!(stored("a.md"), bad_blob);
        assert!(crate::provider::valid_embedding(&crate::vector::blob_to_f32(&stored("b.md"))));
        assert_eq!(stored("clean-copy.md"), stored("clean.md"));
        drop(conn);

        fs::write(vault.join("c.md"), poisoned).unwrap();
        let copied = index_paths(&plan, &["c.md".into()], false).unwrap();
        assert_eq!((copied.embedded, copied.chunks_reused, copied.pending_chunks), (0, 1, 0), "{copied:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn moved_chunk_reuse_skips_legacy_blob() {
        let root = std::env::temp_dir().join(format!("keen-w-legacy-move-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = root.join("c.sqlite");
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'mock-embed'\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let mut plan = legacy_blob_plan(&vault, &db, &embedder);
        plan.chunk = ChunkOptions { target_chars: 45, overlap_chars: 0, min_chars: 10, ..plan.chunk };
        let first = "重复段落内容用于测试跨轮次强制重算时绝不回退复制兄弟文档的旧向量。";
        let second = "中间隔离段落，保证前后两个相同内容的分块落入不同的嵌入批次轮次。";
        let path = vault.join("a.md");
        fs::write(&path, format!("{first}\n\n{second}\n")).unwrap();
        assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().embedded, 2);
        let conn = open_rw(&db, 4, "f32").unwrap();
        seed_legacy_blob(&conn, "a.md", 0);
        drop(conn);

        log.lock().unwrap().clear();
        fs::write(&path, format!("{second}\n\n{first}\n")).unwrap();
        let moved = index_paths(&plan, &["a.md".into()], false).unwrap();
        assert_eq!((moved.embedded, moved.chunks_reused, moved.pending_chunks), (1, 1, 0), "{moved:?}");
        assert_eq!(log.lock().unwrap().as_slice(), [first]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_doc_bounded_rejects_oversized_file() {
        let p = std::env::temp_dir().join(format!("keen-w-bounded-{}.md", std::process::id()));
        fs::write(&p, "x".repeat(200)).unwrap();
        let err = read_doc_bounded(&p, 100).unwrap_err();
        assert!(format!("{err:#}").contains("exceeds the 100 byte limit"), "{err:#}");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn collection_stats_uses_cached_meta_and_falls_back_cleanly() {
        let root = std::env::temp_dir().join(format!("keen-w-stats-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# A\n\nfirst note\n").unwrap();
        fs::write(vault.join("b.md"), "# B\n\nsecond note\n").unwrap();
        let db = root.join("wiki.sqlite");
        let plan = plan_for(&vault, &db);
        index_collection(&plan, IndexMode::Manual).unwrap();

        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("2"));
        assert_eq!(get_meta(&ro, "stat_chunks").as_deref(), Some("2"));
        assert_eq!(get_meta(&ro, "stat_vectors").as_deref(), Some("0"));
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (2, 2, 0));
        drop(ro);

        // index_paths keeps cached stats in sync.
        fs::write(vault.join("c.md"), "# C\n\nthird note\n").unwrap();
        index_paths(&plan, &["c.md".to_string()], false).unwrap();
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("3"));
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);

        // Deleting or poisoning cached stats falls back cleanly to exact live COUNT(*).
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            upsert_meta(&rw, "stat_docs", "not-a-number").unwrap();
        }
        let ro = crate::schema::open_ro(&db).unwrap();
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            clear_cached_stats(&rw).unwrap();
        }
        let ro = crate::schema::open_ro(&db).unwrap();
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (3, 3, 0));
        drop(ro);

        // A run that changes nothing leaves the cache alone; one that changes
        // something refreshes it in the same transaction.
        {
            let rw = open_rw(&db, 8, "int8").unwrap();
            refresh_cached_stats(&rw).unwrap();
        }
        let idle = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(idle.indexed + idle.updated + idle.removed, 0);
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("3"));

        fs::write(vault.join("d.md"), "# D\n\nfourth note\n").unwrap();
        index_collection(&plan, IndexMode::Manual).unwrap();
        let ro = crate::schema::open_ro(&db).unwrap();
        assert_eq!(get_meta(&ro, "stat_docs").as_deref(), Some("4"));
        let s = collection_stats(&ro, "wiki").unwrap();
        assert_eq!((s.docs, s.chunks, s.vectors), (4, 4, 0));

        let _ = fs::remove_dir_all(&root);
    }

    /// Front-edge additions (blank lines, or extra frontmatter keys) shift
    /// `body_first_line`, so every chunk's `line_start`/`line_end` moves by the
    /// same `+N` while `path`, `seq`, `text`, `chunk_id`, `heading`, `title`
    /// and `meta_json` stay byte-identical. The FTS row stores no line numbers,
    /// so the incremental pass must not touch it: no DELETE, no insert, and
    /// therefore no `contentless_delete` tombstone. This pins the exact
    /// `fts_data` bytes across the shift, checks the vectors are reused, and
    /// checks the result equals a fresh cold full index of the same file.
    #[test]
    fn a_pure_line_number_shift_touches_no_fts_row() {
        let (url, log) = start_stub();
        let cfg: crate::config::Config = toml::from_str(&format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
        ))
        .unwrap();
        let embedder = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let root = std::env::temp_dir().join(format!("keen-w-line-shift-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let body = "\
# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看。\n\n\
## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n";
        // Five blank lines inside the frontmatter shift body_first_line by 5
        // without changing a single frontmatter value or body byte.
        let with_blank_header =
            format!("---\n\n\n\n\n\ntype: note\nstatus: stable\ndate: 2026-01-01\n---\n{body}");
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() },
            dims: 8,
            quant: "int8",
            provider_id: embedder.provider_id(),
            model_id: embedder.model_id(),
            embed: Some(EmbedPass { embedder: &embedder, concurrency: 2, max_pending: 0 }),
        };

        let line_rows = |db: &Path| -> Vec<(i64, i64, i64, String)> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn
                .prepare("SELECT id, line_start, line_end, chunk_id FROM chunks ORDER BY id")
                .unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let fts_snapshot = |db: &Path| -> Vec<(i64, String)> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn.prepare("SELECT id, quote(block) FROM fts_data ORDER BY id").unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let fts_tokens = |db: &Path| -> i64 {
            let conn = crate::schema::open_ro(db).unwrap();
            conn.query_row("SELECT COUNT(*) FROM fts_data", [], |r| r.get(0)).unwrap()
        };

        // 1. Cold build with a *smaller* header (no blank lines): line 1 body.
        fs::write(vault.join("a.md"), format!("---\ntype: note\nstatus: stable\ndate: 2026-01-01\n---\n{body}")).unwrap();
        let first = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(first.errors, 0, "{:?}", first.first_error);
        assert!(first.chunks_written >= 2, "fixture must split into several chunks: {first:?}");
        let before_chunks = line_rows(&db);
        let before_fts = fts_snapshot(&db);
        assert!(!before_fts.is_empty(), "cold build must populate FTS shadow rows");

        // 2. Same file + 5 blank lines inside the frontmatter: incremental pass.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(vault.join("a.md"), &with_blank_header).unwrap();
        log.lock().unwrap().clear();
        let second = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(second.errors, 0, "{:?}", second.first_error);
        assert_eq!(second.embedded, 0, "no text changed, so nothing is embedded");
        assert!(log.lock().unwrap().is_empty(), "provider must not be called: {:?}", log.lock().unwrap());
        assert_eq!(second.chunks_reused, second.chunks_written, "every chunk reuses its row/vector: {second:?}");

        let after_chunks = line_rows(&db);
        assert_eq!(after_chunks.len(), before_chunks.len(), "chunk count must not drift");
        for ((bid, bls, ble, bcid), (aid, als, ale, acid)) in before_chunks.iter().zip(&after_chunks) {
            assert_eq!((bid, bcid), (aid, acid), "same chunk row and chunk_id: {before_chunks:?} -> {after_chunks:?}");
            assert_eq!(*als, bls + 5, "line_start must shift by exactly +5 for {acid}");
            assert_eq!(*ale, ble + 5, "line_end must shift by exactly +5 for {acid}");
        }

        let after_fts = fts_snapshot(&db);
        assert_eq!(after_fts, before_fts, "a pure line shift must leave every (id, block) in fts_data byte-identical");
        assert_eq!(fts_tokens(&db), before_fts.len() as i64, "no tombstone may be planted");
        // No vector rows were re-embedded: every chunk still has its vector.
        let vector_debt: i64 = {
            let conn = crate::schema::open_ro(&db).unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM chunks c WHERE NOT EXISTS (SELECT 1 FROM vec e WHERE e.rowid = c.id)",
                [],
                |r| r.get(0),
            ).unwrap()
        };
        assert_eq!(vector_debt, 0, "no chunk may lose its vector across a pure line shift");

        // 3. Lexical search returns exactly one hit, and it reports the *new*
        // (shifted) line — the same line the chunk row now stores.
        let hits_at = |q: &str| -> Vec<usize> {
            let conn = crate::schema::open_ro(&db).unwrap();
            crate::lexical::search(&conn, q, None, 10).unwrap().0.iter().map(|c| c.line_start).collect()
        };
        let stored_line: i64 = {
            let conn = crate::schema::open_ro(&db).unwrap();
            conn.query_row(
                "SELECT line_start FROM chunks WHERE text LIKE '%沉没成本%' LIMIT 1",
                [],
                |r| r.get(0),
            ).unwrap()
        };
        let shifted_hits = hits_at("沉没成本");
        assert_eq!(shifted_hits.len(), 1, "the body must stay searchable after the shift");
        assert_eq!(shifted_hits[0] as i64, stored_line, "the hit must report the shifted chunk line");

        // 4. Equivalence with a fresh cold index of the *same* shifted file.
        let fresh_db = root.join("fresh.sqlite");
        let fresh_plan = IndexPlan { db_path: &fresh_db, ..plan };
        let fresh = index_collection(&fresh_plan, IndexMode::Manual).unwrap();
        assert_eq!(fresh.errors, 0, "{:?}", fresh.first_error);
        // Rows differ only by autoincrement row ids, so compare the semantic
        // payload: (chunk_id, line_start, line_end, text_hash) sets.
        let semantic = |db: &Path| -> Vec<(String, i64, i64, String)> {
            let conn = crate::schema::open_ro(db).unwrap();
            let mut st = conn
                .prepare("SELECT chunk_id, line_start, line_end, text_hash FROM chunks ORDER BY chunk_id")
                .unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(semantic(&db), semantic(&fresh_db), "incremental result must equal a fresh full index");
        // And the FTS token payload is identical to the fresh index (same text).
        assert_eq!(fts_tokens(&db), fts_tokens(&fresh_db), "FTS content matches a fresh index");

        let _ = fs::remove_dir_all(&root);
    }

    /// The subtraction is safe only because *every* FTS input still refreshes.
    /// Counterexamples: a changed title (H1), a changed heading (H2) and changed
    /// frontmatter metadata (tags/status, i.e. `meta_json`) must each rewrite the
    /// FTS row, so the new word becomes searchable and the old one stops
    /// matching.
    #[test]
    fn fts_field_changes_still_refresh_the_fts_row() {
        let root = std::env::temp_dir().join(format!("keen-w-fts-fields-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let hits = |db: &Path, q: &str| -> usize {
            let conn = crate::schema::open_ro(db).unwrap();
            crate::lexical::search(&conn, q, None, 10).unwrap().0.len()
        };
        let chunk_opts = ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, ..ChunkOptions::default() };

        // (a) Title change: the `title` column is copied into every chunk's FTS
        // row, so a retitled H1 must drop the old word and expose the new one.
        {
            let vault = root.join("title-vault");
            fs::create_dir_all(&vault).unwrap();
            let db = root.join("title.sqlite");
            let plan = IndexPlan {
                vault_root: &vault, db_path: &db, collection: "c", scan: ScanOptions::default(),
                chunk: chunk_opts, dims: 8, quant: "int8", provider_id: "none", model_id: "", embed: None,
            };
            fs::write(vault.join("a.md"), "# 现金流笔记\n\n资金流入与流出的时间序列要按周对齐。\n").unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "笔记") > 0, "cold build must index the H1 title");
            std::thread::sleep(std::time::Duration::from_millis(1100));
            fs::write(vault.join("a.md"), "# 现金流账簿\n\n资金流入与流出的时间序列要按周对齐。\n").unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "账簿") > 0, "new H1 word must be searchable");
            assert_eq!(hits(&db, "笔记"), 0, "old H1 word must no longer match");
        }

        // (b) Heading change (H2): the heading feeds both `chunks.heading` and
        // the FTS `heading`+breadcrumb columns. Whatever path the change takes
        // (reused chunk or a fresh chunk id), the FTS row must end up carrying
        // only the new heading word and drop the old one.
        {
            let vault = root.join("heading-vault");
            fs::create_dir_all(&vault).unwrap();
            let db = root.join("heading.sqlite");
            let plan = IndexPlan {
                vault_root: &vault, db_path: &db, collection: "c", scan: ScanOptions::default(),
                chunk: chunk_opts, dims: 8, quant: "int8", provider_id: "none", model_id: "", embed: None,
            };
            let doc = |h2: &str| format!("# 现金流笔记\n\n## {h2}\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看。\n");
            fs::write(vault.join("a.md"), doc("甲组")).unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "甲组") > 0, "cold build must index the H2 heading");
            std::thread::sleep(std::time::Duration::from_millis(1100));
            fs::write(vault.join("a.md"), doc("乙组")).unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "乙组") > 0, "new H2 word must be searchable");
            assert_eq!(hits(&db, "甲组"), 0, "old H2 word must no longer match");
        }

        // (c) Frontmatter metadata change: `tags` and `status` live in
        // `meta_json`, which feeds the FTS breadcrumb. The old tag/status must
        // drop out and the new one must match.
        {
            let vault = root.join("meta-vault");
            fs::create_dir_all(&vault).unwrap();
            let db = root.join("meta.sqlite");
            let plan = IndexPlan {
                vault_root: &vault, db_path: &db, collection: "c", scan: ScanOptions::default(),
                chunk: chunk_opts, dims: 8, quant: "int8", provider_id: "none", model_id: "", embed: None,
            };
            let body = "# 现金流笔记\n\n资金流入与流出的时间序列要按周对齐。\n";
            fs::write(vault.join("a.md"), format!("---\ntags: [alpha]\nstatus: draft\n---\n{body}")).unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "alpha") > 0, "cold build must index the tag");
            assert!(hits(&db, "draft") > 0, "cold build must index the status");
            std::thread::sleep(std::time::Duration::from_millis(1100));
            fs::write(vault.join("a.md"), format!("---\ntags: [beta]\nstatus: stable\n---\n{body}")).unwrap();
            assert_eq!(index_collection(&plan, IndexMode::Manual).unwrap().errors, 0);
            assert!(hits(&db, "beta") > 0, "the new tag must be searchable");
            assert!(hits(&db, "stable") > 0, "the new status must be searchable");
            assert_eq!(hits(&db, "alpha"), 0, "the old tag must no longer match");
            assert_eq!(hits(&db, "draft"), 0, "the old status must no longer match");
        }

        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn scan_warnings_are_returned_in_index_report() {
        let root = std::env::temp_dir().join(format!(
            "keen-scan-warn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let vault = root.join("vault");
        let db = root.join("wiki.sqlite");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join(".gitignore"), "{bad-glob\nignored.md\n").unwrap();
        fs::write(vault.join("ignored.md"), "# Ignored\n\nskip me\n").unwrap();
        fs::write(vault.join("keep.md"), "# Keep\n\nhello world\n").unwrap();

        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "none",
            embed: None,
        };
        let report = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(report.indexed, 1);
        assert_eq!(report.ignored_by_ignore_files, ["ignored.md"]);
        assert_eq!(report.scan_warnings.len(), 1, "{:?}", report.scan_warnings);
        assert!(
            report.scan_warnings[0].contains(".gitignore"),
            "{:?}",
            report.scan_warnings
        );
        let bg = index_collection(&plan, IndexMode::Background).unwrap();
        assert_eq!((bg.scanned, bg.unchanged, bg.removed), (1, 1, 0));
        assert_eq!(bg.scan_warnings, report.scan_warnings);
        assert!(bg.ignored_by_ignore_files.is_empty());

        // If the next walk cannot even open the root, absence is not a deletion.
        fs::rename(&vault, root.join("away")).unwrap();
        let err = index_collection(&plan, IndexMode::Background).unwrap_err();
        assert!(err.to_string().contains("incomplete vault scan"));
        let conn = open_ro(&db).unwrap();
        let kept: String = conn.query_row("SELECT path FROM docs WHERE active = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, "keep.md");
        drop(conn);
        let _ = fs::remove_dir_all(&root);
    }
}
