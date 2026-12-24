//! Vault scanning: which files count as documents.
//!
//! Ignore semantics are deliberately local to the collection root. Only the
//! `.gitignore`, `.ignore` and `.keenignore` files found *inside* the root are
//! honoured; parent directories, the global gitignore and `.git/info/exclude`
//! are not consulted. A parent `.gitignore` might list `/archive/`, a derived
//! directory that must stay indexed, and a collection is a plain folder rather
//! than a git checkout.

use anyhow::{bail, Context, Result};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::mpsc;
use std::sync::Arc;

use crate::config::Collection;

/// Directories never descended into.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".obsidian",
    ".iwe",
    ".iwe-workspaces",
    ".runtime",
    ".venv",
    "node_modules",
    "target",
];

/// Keen-specific ignore file, same syntax as `.gitignore`. It outranks `.ignore`
/// and `.gitignore` in the same directory, so it can re-include a path they hide.
pub const KEENIGNORE: &str = ".keenignore";

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Only descend into these vault-relative prefixes (empty = all).
    pub include_prefixes: Vec<String>,
    /// Vault-relative prefixes to drop.
    pub exclude_prefixes: Vec<String>,
    /// Keep only the highest semantic version under any `releases/` directory.
    pub latest_release_only: bool,
    /// Honour `.gitignore`, `.ignore` and `.keenignore` files inside the root.
    pub respect_ignore: bool,
    /// Gitignore-style globs, relative to the root, that are never indexed.
    /// Applied even when `respect_ignore` is false.
    pub exclude_globs: Vec<String>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_prefixes: Vec::new(),
            exclude_prefixes: Vec::new(),
            latest_release_only: true,
            respect_ignore: true,
            exclude_globs: Vec::new(),
        }
    }
}

impl ScanOptions {
    /// Every scan-related setting of a configured collection.
    pub fn for_collection(c: &Collection) -> Self {
        Self {
            include_prefixes: c.include_prefixes.clone(),
            exclude_prefixes: c.exclude_prefixes.clone(),
            latest_release_only: c.latest_release_only,
            respect_ignore: c.respect_ignore,
            exclude_globs: c.exclude_globs.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub abs: PathBuf,
    pub rel: String,
}

/// Result of a scan, with the problems the walk met along the way.
#[derive(Debug, Default)]
pub struct ScanReport {
    pub files: Vec<ScannedFile>,
    /// Files that passed every scan rule except `latest_release_only`.
    pub(crate) superseded: HashSet<String>,
    /// Unreadable directories, malformed ignore-file lines and the like. The
    /// affected paths are missing from `files`, so callers should surface them.
    pub warnings: Vec<String>,
    /// A walk error makes absence inconclusive. Keep ignore-rule parse warnings
    /// separate because the walk still visits every reachable directory.
    pub(crate) walk_error: Option<String>,
    /// Markdown files that an ignore file inside the root excluded.
    ///
    /// Only populated when the root actually holds a `.gitignore`, `.ignore` or
    /// `.keenignore`: honouring ignore rules is new in v0.2.0, and a stale
    /// `scratch/` line would otherwise make a whole subtree vanish from a
    /// collection with no trace. The writer reports the count and the first few
    /// paths, so "my notes disappeared" has an answer.
    pub ignored: Vec<String>,
}

/// Compile `exclude_globs` into a matcher that treats every entry as an
/// exclusion (a `!` is prepended; users do not write one).
pub fn exclude_matcher(root: &Path, globs: &[String]) -> Result<Override> {
    if globs.is_empty() {
        return Ok(Override::empty());
    }
    let mut b = OverrideBuilder::new(root);
    for g in globs {
        if g.trim().is_empty() || g.starts_with('!') {
            bail!("exclude glob `{g}` must be non-empty and must not start with `!`");
        }
        b.add(&format!("!{g}"))
            .with_context(|| format!("invalid exclude glob `{g}`"))?;
    }
    b.build().context("compiling exclude globs")
}

fn is_skip_dir_name(name: &std::ffi::OsStr) -> bool {
    SKIP_DIRS.contains(&name.to_string_lossy().as_ref())
}

/// Whether `path` is a Markdown file, matching the extension case-insensitively
/// so `CAPS.MD` indexes the same as `notes.md`. Shared by the walk (`accept`)
/// and single-path validation so the two can never disagree.
fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Walk `root` and return markdown files as `(absolute, vault-relative)` pairs.
///
/// Silent convenience wrapper over [`scan_report`]; call [`scan_report`]
/// directly when you also want scan warnings and ignored paths as data.
pub fn scan(root: &Path, opts: &ScanOptions) -> Vec<ScannedFile> {
    scan_report_in(root, opts, None, false).files
}

/// Walk `root` and return markdown files together with structured warnings and
/// ignored paths (no stderr side effects).
///
/// Files come back sorted by `rel` (byte order) regardless of traversal order.
///
/// The walk is never truncated: a refresh that reports "nothing changed" must
/// have seen the whole vault, otherwise a missing file would look like a
/// deletion.
pub fn scan_report(root: &Path, opts: &ScanOptions) -> ScanReport {
    scan_report_in(root, opts, None, true)
}

fn base_walk(root: &Path, respect_ignore: bool, excludes: Override) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .follow_links(false)
        .hidden(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .ignore(respect_ignore)
        .git_ignore(respect_ignore)
        .overrides(excludes);
    if respect_ignore {
        builder.add_custom_ignore_filename(KEENIGNORE);
    }
    builder
}

/// Listing ignored paths costs a second walk. The first walk always applies
/// the configured rules and records warnings and incomplete traversal.
pub(crate) fn scan_report_in(
    root: &Path,
    opts: &ScanOptions,
    subtree: Option<PathBuf>,
    list_ignored: bool,
) -> ScanReport {
    let mut report = ScanReport::default();
    if root.file_name().is_some_and(is_skip_dir_name) {
        return report;
    }

    let excludes = exclude_matcher(root, &opts.exclude_globs).unwrap_or_else(|e| {
        // An empty scan on a bad glob would look like a mass deletion.
        report.warnings.push(format!("exclude_globs ignored: {e:#}"));
        Override::empty()
    });
    let mut builder = base_walk(root, opts.respect_ignore, excludes.clone());
    // Set when the root or any traversed non-skipped directory carries an
    // ignore file. `WalkBuilder::filter_entry` does not run on depth-0 `root`,
    // so seed the flag from `root` and set it for nested directories during
    // traversal.
    let track_ignored = list_ignored && opts.respect_ignore;
    let saw_ignore_file = Arc::new(AtomicBool::new(track_ignored && has_ignore_file(root)));
    let flag = Arc::clone(&saw_ignore_file);
    builder.filter_entry(move |e| {
        let path = e.path();
        let is_dir = e.file_type().is_some_and(|t| t.is_dir());
        let allowed = (!is_dir || !is_skip_dir_name(e.file_name()))
            && subtree.as_ref().is_none_or(|base| {
                path.starts_with(base) || (is_dir && base.starts_with(path))
            });
        if track_ignored && allowed && is_dir && !flag.load(Atomic::Relaxed) && has_ignore_file(path) {
            flag.store(true, Atomic::Relaxed);
        }
        allowed
    });

    enum Found {
        File(ScannedFile),
        Warning(String),
        WalkError(String),
    }
    let (tx, rx) = mpsc::channel();
    builder.build_parallel().run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            let found = match entry {
                // A directory entry carries the problems met while reading the
                // ignore files in that directory.
                Ok(e) => [
                    e.error().map(|w| Found::Warning(w.to_string())),
                    accept(root, opts, &e).map(Found::File),
                ],
                Err(e) => [Some(Found::WalkError(e.to_string())), None],
            };
            for f in found.into_iter().flatten() {
                if tx.send(f).is_err() {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });
    drop(tx);

    for found in rx {
        match found {
            Found::File(f) => report.files.push(f),
            Found::Warning(w) => report.warnings.push(w),
            Found::WalkError(w) => {
                report.walk_error.get_or_insert_with(|| w.clone());
                report.warnings.push(w);
            }
        }
    }

    if saw_ignore_file.load(Atomic::Relaxed) {
        report.ignored = ignored_markdown(root, opts, excludes, &report.files);
    }
    if opts.latest_release_only {
        (report.files, report.superseded) = keep_latest_releases(report.files);
    }
    report.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    report.ignored.sort();
    report.warnings.sort();
    report
}

/// Whether a directory carries an ignore file whose rules are honoured here
/// (`.gitignore`, `.ignore` or `.keenignore`). Consulted per directory by the
/// walk, not just at the root.
fn has_ignore_file(dir: &Path) -> bool {
    [".gitignore", ".ignore", KEENIGNORE].iter().any(|n| dir.join(n).is_file())
}

/// Markdown files the ignore rules hide, found by walking again with them
/// switched off and subtracting. Bounded by the collection size and only run
/// when an ignore file is actually present.
fn ignored_markdown(root: &Path, opts: &ScanOptions, excludes: Override, kept: &[ScannedFile]) -> Vec<String> {
    let mut loose = base_walk(root, false, excludes);
    loose.filter_entry(|e| {
        !e.file_type().is_some_and(|t| t.is_dir()) || !is_skip_dir_name(e.file_name())
    });
    let seen: HashSet<&str> = kept.iter().map(|f| f.rel.as_str()).collect();
    let mut out = Vec::new();
    for entry in loose.build().flatten() {
        if let Some(f) = accept(root, opts, &entry) {
            if !seen.contains(f.rel.as_str()) {
                out.push(f.rel);
            }
        }
    }
    out
}

/// Validate that a single canonical file inside `root` obeys the collection's
/// [`ScanOptions`] (`.md` extension, `SKIP_DIRS`, `include_prefixes`,
/// `exclude_prefixes`, `exclude_globs`, `.gitignore`/`.ignore`/`.keenignore`,
/// and `latest_release_only`).
///
/// `writer::index_paths` shares the same validator across a batch before touching SQLite.
pub fn validate_target_file(
    root: &Path,
    abs: &Path,
    rel: &str,
    opts: &ScanOptions,
    collection: &str,
) -> Result<()> {
    TargetValidator::new(root, opts, collection)?.validate(abs, rel)
}

/// One batch shares directory matchers and release selections. The next reloads both.
pub(crate) struct TargetValidator<'a> {
    root: &'a Path,
    opts: &'a ScanOptions,
    collection: &'a str,
    excludes: Override,
    matcher: ignore::IncrementalIgnore,
    best_releases: HashMap<String, Option<String>>,
}

impl<'a> TargetValidator<'a> {
    pub(crate) fn new(root: &'a Path, opts: &'a ScanOptions, collection: &'a str) -> Result<Self> {
        let excludes = exclude_matcher(root, &opts.exclude_globs)?;
        let matcher = base_walk(root, opts.respect_ignore, excludes.clone()).build_matchers().remove(0);
        Ok(Self { root, opts, collection, excludes, matcher, best_releases: HashMap::new() })
    }

    pub(crate) fn validate(&mut self, abs: &Path, rel: &str) -> Result<()> {
        let (root, opts, collection) = (self.root, self.opts, self.collection);
        if !is_markdown_path(abs) {
            bail!("path `{rel}` is not a Markdown (.md) file in collection `{collection}`");
        }
        if root.file_name().is_some_and(is_skip_dir_name) {
            bail!("collection `{collection}` root is a skipped directory");
        }
        if let Some(parent) = Path::new(rel).parent() {
            for comp in parent.components() {
                if let std::path::Component::Normal(name) = comp {
                    if is_skip_dir_name(name) {
                        bail!(
                            "path `{rel}` is inside skipped directory `{}` in collection `{collection}`",
                            name.to_string_lossy()
                        );
                    }
                }
            }
        }
        if !opts.include_prefixes.is_empty() && !opts.include_prefixes.iter().any(|p| rel.starts_with(p))
        {
            bail!("path `{rel}` does not match include_prefixes of collection `{collection}`");
        }
        if opts.exclude_prefixes.iter().any(|p| rel.starts_with(p)) {
            bail!("path `{rel}` is excluded by exclude_prefixes of collection `{collection}`");
        }
        // As in a full walk, malformed ignore lines don't cancel valid rules.
        let (matched, _warnings) = self.matcher.matched_with_errors(abs.strip_prefix(root)?, false);
        if matched.is_ignore() {
            // IncrementalMatch omits the reason. Only diagnose rejected paths.
            let rule = if !self.excludes.is_empty() && abs.ancestors().take_while(|p| *p != root)
                .any(|p| self.excludes.matched(p, p != abs).is_ignore())
            {
                "exclude_globs"
            } else {
                "ignore rules (.gitignore/.ignore/.keenignore)"
            };
            bail!("path `{rel}` is excluded by {rule} in collection `{collection}`");
        }
        if opts.latest_release_only {
            if let Some((base, version)) = release_parts(rel) {
                if !self.best_releases.contains_key(base) {
                    // Keep ancestor ignore rules. The scoped walk already filters to the latest version.
                    let releases_dir = root.join(base).join("releases");
                    let report = scan_report_in(root, opts, Some(releases_dir), false);
                    if let Some(err) = report.walk_error {
                        bail!("incomplete release scan: {err}");
                    }
                    let best = report.files.iter().find_map(|f| release_parts(&f.rel))
                        .map(|(_, v)| v.to_owned());
                    self.best_releases.insert(base.to_owned(), best);
                }
                if let Some(best) = &self.best_releases[base] {
                    if compare_versions(version, best) != Ordering::Equal {
                        bail!(
                            "path `{rel}` is in older release `{version}` (latest_release_only keeps `{best}`)"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

/// Store `/` separators without changing literal backslashes in Unix filenames.
pub(crate) fn rel_path_string(rel: &Path) -> String {
    #[cfg(windows)]
    { rel.to_string_lossy().replace('\\', "/") }
    #[cfg(not(windows))]
    { rel.to_string_lossy().into_owned() }
}

/// The per-file rules: a regular `.md` file whose root-relative path passes the
/// include and exclude prefixes.
fn accept(root: &Path, opts: &ScanOptions, entry: &ignore::DirEntry) -> Option<ScannedFile> {
    if !entry.file_type().is_some_and(|t| t.is_file()) {
        return None;
    }
    let path = entry.path();
    if !is_markdown_path(path) {
        return None;
    }
    let rel = rel_path_string(path.strip_prefix(root).ok()?);
    if !opts.include_prefixes.is_empty() && !opts.include_prefixes.iter().any(|p| rel.starts_with(p))
    {
        return None;
    }
    if opts.exclude_prefixes.iter().any(|p| rel.starts_with(p)) {
        return None;
    }
    Some(ScannedFile {
        abs: path.to_path_buf(),
        rel,
    })
}

/// The release area may be at the collection root or inside a library.
pub(crate) fn release_parts(rel: &str) -> Option<(&str, &str)> {
    let (base, rest) = rel.strip_prefix("releases/")
        .map(|rest| ("", rest))
        .or_else(|| rel.split_once("/releases/"))?;
    let (version, _) = rest.split_once('/')?;
    Some((base, version))
}

/// Under any `.../releases/<version>/...`, keep only the highest version.
///
/// The three book libraries stage every released version side by side
/// (v1.0.0 .. v2.0.2 of the same manuscript, byte-identical). Indexing all of
/// them triples the library corpus and returns the same passage four times.
fn keep_latest_releases(files: Vec<ScannedFile>) -> (Vec<ScannedFile>, HashSet<String>) {
    let mut by_root: HashMap<String, Vec<(String, ScannedFile)>> = HashMap::new();
    let mut passthrough = Vec::new();
    let mut superseded = HashSet::new();

    for f in files {
        let Some((base, version)) = release_parts(&f.rel) else {
            passthrough.push(f);
            continue;
        };
        by_root.entry(base.to_string()).or_default().push((version.to_string(), f));
    }

    for (_, mut entries) in by_root {
        let best = entries
            .iter()
            .map(|(v, _)| v.clone())
            .max_by(|a, b| compare_versions(a, b));
        let Some(best) = best else { continue };
        for (v, f) in entries.drain(..) {
            if compare_versions(&v, &best) == Ordering::Equal {
                passthrough.push(f);
            } else {
                superseded.insert(f.rel);
            }
        }
    }
    (passthrough, superseded)
}

/// SemVer-aware comparison of two release directory names.
///
/// Handles `v1.2.3`, `1.2`, `v10`, prereleases (`1.2.3-rc.1`) and build metadata
/// (`1.2.3+build.5`), and orders plain non-version text (`archive`, `latest`)
/// after any directory that starts with a digit. The rules, in order:
///
/// * An optional leading `v`/`V` is dropped and `+build` metadata is stripped;
///   build metadata never decides precedence (SemVer 2.0). It only breaks a
///   total tie via the raw-string fallback below, which keeps the result
///   deterministic.
/// * A leading run of 1..=3 dot-separated numeric segments is the `major`/
///   `minor`/`patch` tuple (missing parts count as 0). A directory with such a
///   numeric prefix outranks a pure-text one, so non-version directories are
///   never silently dropped — they simply sort last.
/// * The numeric tuple is compared by value (`1.0.10 > 1.0.9`, `v10 > v9`).
/// * On equal tuples, a release (no prerelease) outranks a prerelease
///   (`1.2.3 > 1.2.3-rc.1`).
/// * Two prereleases compare identifier by identifier per SemVer 2.0: numeric
///   identifiers compared as numbers, a numeric identifier ranks below a
///   non-numeric one, non-numeric identifiers compared by ASCII order, and a
///   shorter sequence ranks first when it is a prefix of the longer.
/// * Any remaining tie falls back to `a.cmp(b)` on the raw strings.
pub(crate) fn compare_versions(a: &str, b: &str) -> Ordering {
    compare_versions_inner(a, b).then_with(|| a.cmp(b))
}

fn compare_versions_inner(a: &str, b: &str) -> Ordering {
    let (a_nums, a_pre) = parse_version(a);
    let (b_nums, b_pre) = parse_version(b);
    // A numeric version outranks a pure-text directory.
    let a_is_version = !a_nums.is_empty();
    let b_is_version = !b_nums.is_empty();
    match (a_is_version, b_is_version) {
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => return Ordering::Equal,
        (true, true) => {}
    }
    // Compare the major/minor/patch tuple, zero-padding the shorter one.
    let len = a_nums.len().max(b_nums.len());
    for i in 0..len {
        let x = a_nums.get(i).copied().unwrap_or(0);
        let y = b_nums.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    match (a_pre.is_empty(), b_pre.is_empty()) {
        // A release (no prerelease) outranks any prerelease.
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (true, true) => Ordering::Equal,
        (false, false) => compare_prerelease(&a_pre, &b_pre),
    }
}

/// Split a version string into its numeric tuple and its prerelease string.
fn parse_version(v: &str) -> (Vec<u64>, String) {
    let core = v.strip_prefix('v').or_else(|| v.strip_prefix('V')).unwrap_or(v);
    // Build metadata is ignored for precedence; drop it entirely.
    let core = match core.split_once('+') {
        Some((before, _)) => before,
        None => core,
    };
    let (main, pre) = match core.split_once('-') {
        Some((main, pre)) => (main, pre.to_string()),
        None => (core, String::new()),
    };
    let nums = main
        .split('.')
        .take_while(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    (nums, pre)
}

/// SemVer 2.0 prerelease comparison: `.`-separated identifiers, numeric vs text.
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let a_ids: Vec<&str> = a.split('.').collect();
    let b_ids: Vec<&str> = b.split('.').collect();
    for (x, y) in a_ids.iter().zip(b_ids.iter()) {
        match compare_identifier(x, y) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    // A shorter identifier list is a prefix of the longer and ranks first.
    a_ids.len().cmp(&b_ids.len())
}

fn compare_identifier(a: &str, b: &str) -> Ordering {
    let a_num = !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit());
    let b_num = !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        // Two numbers compare by value; parse ignores leading zeros.
        (true, true) => {
            let x = a.parse::<u128>().unwrap_or(u128::MAX);
            let y = b.parse::<u128>().unwrap_or(u128::MAX);
            x.cmp(&y)
        }
        // Numeric identifiers always rank below alphanumeric ones.
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        // Two alphanumeric identifiers compare in ASCII order.
        (false, false) => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A fresh tree under the temp dir: `files` are `(relative path, content)`.
    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("keen-scan-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for (rel, body) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        root
    }

    fn rels(files: &[ScannedFile]) -> Vec<&str> {
        files.iter().map(|f| f.rel.as_str()).collect()
    }

    fn scan_rels(root: &Path, opts: &ScanOptions) -> Vec<String> {
        scan(root, opts).into_iter().map(|f| f.rel).collect()
    }

    #[test]
    fn compare_versions_orders_semantically() {
        // Numeric tuple by value, not string.
        assert!(compare_versions("v2.0.10", "v2.0.2") == Ordering::Greater);
        assert!(compare_versions("v1.0.10", "v1.0.9") == Ordering::Greater);
        assert!(compare_versions("v10", "v9") == Ordering::Greater);
        assert!(compare_versions("2.0.2", "2.0.1") == Ordering::Greater);
        assert!(compare_versions("v1.2.3", "v1.2.3") == Ordering::Equal);
    }

    #[test]
    fn a_release_outranks_its_prerelease() {
        assert!(compare_versions("v1.2.3", "v1.2.3-rc.1") == Ordering::Greater);
        assert!(compare_versions("1.2.3-rc.1", "1.2.3") == Ordering::Less);
    }

    #[test]
    fn prerelease_identifiers_follow_semver() {
        // alpha.1 < alpha.2 < alpha.beta < beta < rc.1 < release.
        let chain = ["1.0.0-alpha.1", "1.0.0-alpha.2", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-rc.1", "1.0.0"];
        for w in chain.windows(2) {
            assert_eq!(compare_versions(w[0], w[1]), Ordering::Less, "{} < {}", w[0], w[1]);
            assert_eq!(compare_versions(w[1], w[0]), Ordering::Greater, "{} > {}", w[1], w[0]);
        }
    }

    #[test]
    fn build_metadata_is_ignored_for_precedence() {
        // Same core is equal regardless of build metadata; the raw-string
        // fallback only makes it deterministic.
        assert_eq!(compare_versions_inner("1.2.3+build.5", "1.2.3+build.6"), Ordering::Equal);
        assert_eq!(compare_versions_inner("v1.2.3", "1.2.3"), Ordering::Equal);
        // Sorting is still total and antisymmetric via the raw fallback.
        assert_eq!(compare_versions("1.2.3+a", "1.2.3+b"), Ordering::Less);
        assert_eq!(compare_versions("1.2.3+b", "1.2.3+a"), Ordering::Greater);
    }

    #[test]
    fn non_version_directories_sort_last_but_are_not_dropped() {
        // A numeric version outranks pure text.
        assert_eq!(compare_versions("archive", "v1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("v1.0.0", "latest"), Ordering::Greater);
        // Two pure-text names fall back to raw order.
        assert_eq!(compare_versions("archive", "latest"), Ordering::Less);
        // The numeric version supersedes the archive under the same base.
        let files = vec![
            ScannedFile { abs: PathBuf::from("/r/releases/v1.0.0/b.md"), rel: "releases/v1.0.0/b.md".into() },
            ScannedFile { abs: PathBuf::from("/r/releases/archive/b.md"), rel: "releases/archive/b.md".into() },
        ];
        let (kept, superseded) = keep_latest_releases(files);
        assert_eq!(rels(&kept), ["releases/v1.0.0/b.md"]);
        assert_eq!(superseded, HashSet::from(["releases/archive/b.md".to_owned()]));
    }

    #[test]
    fn keeps_markdown_dotfiles_and_sorts_by_rel() {
        let root = tree(
            "basic",
            &[
                ("b.md", ""),
                ("a/z.md", ""),
                ("a/y.txt", ""),
                ("a/Upper.MD", ""),
                (".hidden/n.md", ""),
                (".top.md", ""),
                ("c/.d.md", ""),
            ],
        );
        let files = scan(&root, &ScanOptions::default());
        // `.MD` is Markdown too (case-insensitive), and byte order puts `Upper`
        // before `z`.
        assert_eq!(
            rels(&files),
            [".hidden/n.md", ".top.md", "a/Upper.MD", "a/z.md", "b.md", "c/.d.md"]
        );
        assert_eq!(files[2].abs, root.join("a/Upper.MD"));
    }

    #[test]
    fn skip_dirs_are_never_descended_into() {
        let mut files = vec![("keep.md", "")];
        let skipped: Vec<String> = SKIP_DIRS.iter().map(|d| format!("{d}/x.md")).collect();
        let nested: Vec<String> = SKIP_DIRS.iter().map(|d| format!("a/b/{d}/y.md")).collect();
        files.extend(skipped.iter().chain(&nested).map(|p| (p.as_str(), "")));
        let root = tree("skipdirs", &files);
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["keep.md"]);
    }

    #[test]
    fn a_root_named_like_a_skip_dir_yields_nothing() {
        let parent = tree("rootskip", &[("target/a.md", "")]);
        assert!(scan(&parent.join("target"), &ScanOptions::default()).is_empty());
        assert_eq!(scan_rels(&parent, &ScanOptions::default()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let root = tree("symlinks", &[("real/a.md", ""), ("f.md", "")]);
        let outside = tree("symlinks-outside", &[("o.md", "")]);
        std::os::unix::fs::symlink(&outside, root.join("dir-link")).unwrap();
        std::os::unix::fs::symlink(root.join("f.md"), root.join("file-link.md")).unwrap();
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["f.md", "real/a.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_is_walked() {
        let real = tree("rootlink-real", &[("a.md", ""), ("sub/b.md", "")]);
        let link = std::env::temp_dir().join(format!("keen-scan-rootlink-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let files = scan(&link, &ScanOptions::default());
        assert_eq!(rels(&files), ["a.md", "sub/b.md"]);
        assert_eq!(files[0].abs, link.join("a.md"));
    }

    #[test]
    fn include_and_exclude_prefixes_apply() {
        let root = tree(
            "prefixes",
            &[("wiki/a.md", ""), ("wiki/old/b.md", ""), ("brain/c.md", "")],
        );
        let opts = ScanOptions {
            include_prefixes: vec!["wiki/".into()],
            exclude_prefixes: vec!["wiki/old".into()],
            ..ScanOptions::default()
        };
        assert_eq!(scan_rels(&root, &opts), ["wiki/a.md"]);
    }

    #[test]
    fn latest_release_only_keeps_the_highest_version() {
        let root = tree(
            "releases",
            &[
                ("lib/releases/v1.0.0/book.md", ""),
                ("lib/releases/v2.0.2/book.md", ""),
                ("lib/releases/v2.0.10/book.md", ""),
                ("lib/readme.md", ""),
                ("releases/v1.0.1/book.md", ""),
                ("releases/v1.0.10/book.md", ""),
                ("releases/readme.md", ""),
            ],
        );
        let opts = ScanOptions::default();
        assert_eq!(
            scan_rels(&root, &opts),
            ["lib/readme.md", "lib/releases/v2.0.10/book.md", "releases/readme.md", "releases/v1.0.10/book.md"]
        );
        let old = "releases/v1.0.1/book.md";
        let err = validate_target_file(&root, &root.join(old), old, &opts, "wiki").unwrap_err();
        assert!(err.to_string().contains("older release `v1.0.1`"), "{err}");
        let current = "releases/v1.0.10/book.md";
        validate_target_file(&root, &root.join(current), current, &opts, "wiki").unwrap();
        let all = ScanOptions { latest_release_only: false, ..ScanOptions::default() };
        assert_eq!(scan_rels(&root, &all).len(), 7);
    }

    #[test]
    fn targeted_release_selection_is_shared_only_within_one_batch() {
        let a = "lib/releases/1.0/a.md";
        let b = "lib/releases/1.0/b.md";
        let root = tree("release-batch", &[(a, ""), (b, "")]);
        let opts = ScanOptions::default();
        let mut batch = TargetValidator::new(&root, &opts, "wiki").unwrap();
        batch.validate(&root.join(a), a).unwrap();
        fs::create_dir_all(root.join("lib/releases/2.0")).unwrap();
        fs::write(root.join("lib/releases/2.0/a.md"), "").unwrap();
        batch.validate(&root.join(b), b).unwrap();
        let err = validate_target_file(&root, &root.join(b), b, &opts, "wiki").unwrap_err();
        assert!(err.to_string().contains("older release"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn targeted_release_selection_respects_collection_filters() {
        let old = "releases/v1.2.0/book.md";
        let new = "releases/v1.10.0/book.md";
        let root = tree("scoped-release", &[(old, ""), (new, "")]);
        let cases = [
            ScanOptions { include_prefixes: vec!["releases/v1.2.0/".into()], ..Default::default() },
            ScanOptions { exclude_globs: vec!["releases/v1.10.0/".into()], ..Default::default() },
        ];
        for opts in cases {
            assert_eq!(scan_rels(&root, &opts), [old]);
            validate_target_file(&root, &root.join(old), old, &opts, "wiki").unwrap();
        }

        fs::write(root.join(".keenignore"), "releases/v1.10.0/\n").unwrap();
        let opts = ScanOptions::default();
        assert_eq!(scan_rels(&root, &opts), [old]);
        validate_target_file(&root, &root.join(old), old, &opts, "wiki").unwrap();
    }

    #[test]
    fn a_gitignore_inside_the_root_excludes() {
        let root = tree(
            "gitignore",
            &[
                (".gitignore", "secret.md\nbuild/\n/only-top.md\n"),
                ("secret.md", ""),
                ("sub/secret.md", ""),
                ("build/x.md", ""),
                ("only-top.md", ""),
                ("sub/only-top.md", ""),
                ("keep.md", ""),
            ],
        );
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["keep.md", "sub/only-top.md"]);
    }

    #[test]
    fn a_dot_ignore_file_excludes() {
        let root = tree("dotignore", &[(".ignore", "scratch/\n"), ("scratch/a.md", ""), ("b.md", "")]);
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["b.md"]);
    }

    #[test]
    fn a_keenignore_excludes() {
        let root = tree(
            "keenignore",
            &[(".keenignore", "private/\n*.draft.md\n"), ("private/a.md", ""), ("n.draft.md", ""), ("n.md", "")],
        );
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["n.md"]);
    }

    #[test]
    fn keenignore_outranks_gitignore() {
        let root = tree(
            "precedence",
            &[(".gitignore", "*.md\n"), (".keenignore", "!keep.md\n"), ("keep.md", ""), ("drop.md", "")],
        );
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["keep.md"]);
    }

    #[test]
    fn a_nested_ignore_file_only_covers_its_own_directory() {
        let root = tree(
            "nested",
            &[("sub/.gitignore", "/x.md\n"), ("sub/x.md", ""), ("sub/deep/x.md", ""), ("x.md", "")],
        );
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["sub/deep/x.md", "x.md"]);
    }

    #[test]
    fn respect_ignore_false_includes_everything_again() {
        let root = tree(
            "norespect",
            &[
                (".gitignore", "a.md\n"),
                (".ignore", "b.md\n"),
                (".keenignore", "c.md\n"),
                ("a.md", ""),
                ("b.md", ""),
                ("c.md", ""),
                ("node_modules/n.md", ""),
            ],
        );
        let opts = ScanOptions { respect_ignore: false, ..ScanOptions::default() };
        assert_eq!(scan_rels(&root, &opts), ["a.md", "b.md", "c.md"]);
    }

    #[test]
    fn exclude_globs_exclude_relative_to_the_root() {
        let root = tree(
            "globs",
            &[
                ("drafts/a.md", ""),
                ("drafts/deep/b.md", ""),
                ("sub/drafts/c.md", ""),
                ("x.tmp.md", ""),
                ("sub/y.tmp.md", ""),
                ("keep.md", ""),
            ],
        );
        let opts = ScanOptions {
            exclude_globs: vec!["drafts/**".into(), "*.tmp.md".into()],
            ..ScanOptions::default()
        };
        // `drafts/**` is anchored at the root (it has a slash); `*.tmp.md` is not.
        assert_eq!(scan_rels(&root, &opts), ["keep.md", "sub/drafts/c.md"]);
        // They still apply when ignore files are switched off.
        let opts = ScanOptions { respect_ignore: false, ..opts };
        assert_eq!(scan_rels(&root, &opts), ["keep.md", "sub/drafts/c.md"]);

        // A directory-only glob prunes the parent before a walk sees the file.
        let rel = "drafts/deep/b.md";
        for respect_ignore in [false, true] {
            let opts = ScanOptions {
                respect_ignore,
                exclude_globs: vec!["/drafts/".into()],
                ..Default::default()
            };
            let error = validate_target_file(&root, &root.join(rel), rel, &opts, "wiki").unwrap_err();
            assert!(error.to_string().contains("exclude_globs"), "{error}");
        }
    }

    #[test]
    fn targeted_ignore_rules_match_the_full_walk() {
        let root = tree("target-ignore", &[
            (".gitignore", "/vault/\n"),
            ("vault/.gitignore", "git.md\n/reopen.md\n/closed/\n"),
            ("vault/.ignore", "{bad\nignore.md\n!reopen.md\nrestore.md\n"),
            ("vault/.keenignore", "keen.md\n!restore.md\n!closed/x.md\n!omit.tmp.md\n"),
            ("vault/sub/.gitignore", "/child.md\n"),
            ("vault/sub/.keenignore", "!git.md\n"),
        ]).join("vault");
        // Expected membership with local ignore files enabled, then disabled.
        let cases = [
            ("git.md", false, true), ("closed/x.md", false, true), ("ignore.md", false, true),
            ("keen.md", false, true), ("reopen.md", true, true), ("restore.md", true, true),
            ("sub/git.md", true, true), ("sub/child.md", false, true), ("sub/deep/child.md", true, true),
            (".hidden/.note.MD", true, true), ("omit.tmp.md", false, false),
            ("private/deep/a.md", false, false), ("sub/private/a.md", true, true),
            ("releases/v1/book.md", false, false), ("releases/v2/book.md", true, true),
        ];
        for (rel, _, _) in cases {
            let abs = root.join(rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(abs, "doc").unwrap();
        }
        for respect_ignore in [true, false] {
            let opts = ScanOptions {
                respect_ignore,
                exclude_globs: vec!["/private/".into(), "*.tmp.md".into()],
                ..Default::default()
            };
            let files = scan(&root, &opts);
            let mut batch = TargetValidator::new(&root, &opts, "wiki").unwrap();
            for (rel, enabled, disabled) in cases {
                let expected = if respect_ignore { enabled } else { disabled };
                assert_eq!(files.iter().any(|f| f.rel == rel), expected, "walk: {rel}");
                let result = validate_target_file(&root, &root.join(rel), rel, &opts, "wiki");
                assert_eq!(result.is_ok(), expected, "target: {rel} {result:?}");
                let result = batch.validate(&root.join(rel), rel);
                assert_eq!(result.is_ok(), expected, "batch: {rel} {result:?}");
            }
        }
    }

    #[test]
    fn exclude_globs_can_not_resurrect_a_gitignored_file() {
        let root = tree("globs-ignored", &[(".gitignore", "a.md\n"), ("a.md", ""), ("b.md", "")]);
        let opts = ScanOptions { exclude_globs: vec!["b.md".into()], ..ScanOptions::default() };
        let report = scan_report(&root, &opts);
        assert!(report.files.is_empty());
        assert_eq!(report.ignored, ["a.md"], "exclude_globs must not be attributed to .gitignore");
    }

    #[test]
    fn a_parent_directory_gitignore_does_not_hide_the_root() {
        // Typical vault scenario: `<vault>/.gitignore` lists `/archive/`, which is a
        // collection of its own and must stay indexed.
        let parent = tree(
            "parent",
            &[
                (".gitignore", "/inner/\n"),
                (".ignore", "/inner/\n"),
                (".keenignore", "/inner/\n"),
                ("inner/a.md", ""),
                ("inner/sub/b.md", ""),
                ("other.md", ""),
            ],
        );
        assert_eq!(scan_rels(&parent.join("inner"), &ScanOptions::default()), ["a.md", "sub/b.md"]);
    }

    #[test]
    fn skip_dirs_win_over_a_negating_ignore_file() {
        let root = tree(
            "skipwin",
            &[(".keenignore", "!node_modules/\n!.git/\n"), ("node_modules/n.md", ""), (".git/g.md", ""), ("k.md", "")],
        );
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["k.md"]);
    }

    #[test]
    fn a_malformed_ignore_line_is_reported_and_the_rest_still_applies() {
        let root = tree("badignore", &[(".gitignore", "{a\nb.md\n"), ("b.md", ""), ("c.md", "")]);
        let report = scan_report(&root, &ScanOptions::default());
        assert_eq!(rels(&report.files), ["c.md"]);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains(".gitignore"), "{:?}", report.warnings);
    }

    #[test]
    fn an_invalid_exclude_glob_warns_and_does_not_empty_the_scan() {
        let root = tree("badglob", &[("a.md", ""), ("b.md", "")]);
        let opts = ScanOptions { exclude_globs: vec!["[a".into()], ..ScanOptions::default() };
        let report = scan_report(&root, &opts);
        assert_eq!(rels(&report.files), ["a.md", "b.md"]);
        assert!(report.warnings[0].starts_with("exclude_globs ignored"), "{:?}", report.warnings);
    }

    #[test]
    fn exclude_matcher_rejects_what_config_validation_must_reject() {
        let root = Path::new("/");
        for bad in ["", "  ", "!x.md", "[a"] {
            assert!(exclude_matcher(root, &[bad.to_string()]).is_err(), "`{bad}`");
        }
        assert!(exclude_matcher(root, &["drafts/**".into(), "*.tmp.md".into()]).is_ok());
    }

    #[test]
    fn a_missing_root_yields_nothing() {
        let missing = std::env::temp_dir().join(format!("keen-scan-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&missing);
        assert!(scan_report(&missing, &ScanOptions::default()).files.is_empty());
    }

    /// Honouring ignore files is new in v0.2.0, so a rule that hides notes must
    /// be reported rather than silently shrinking a collection.
    #[test]
    fn files_hidden_by_an_ignore_file_are_reported() {
        let root = std::env::temp_dir().join(format!("keen-scan-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("scratch")).unwrap();
        std::fs::write(root.join("keep.md"), "# k\n").unwrap();
        std::fs::write(root.join("scratch/hidden.md"), "# h\n").unwrap();
        // Without an ignore file nothing is hidden and nothing is reported.
        let plain = scan_report(&root, &ScanOptions::default());
        assert_eq!(rels(&plain.files), vec!["keep.md", "scratch/hidden.md"]);
        assert!(plain.ignored.is_empty());

        std::fs::write(root.join(".gitignore"), "scratch/\n").unwrap();
        let hidden = scan_report(&root, &ScanOptions::default());
        assert_eq!(rels(&hidden.files), vec!["keep.md"]);
        assert_eq!(hidden.ignored, vec!["scratch/hidden.md"], "the loss must be visible");

        // Switching the rule off brings the file back and reports nothing.
        let opts = ScanOptions { respect_ignore: false, ..Default::default() };
        let loose = scan_report(&root, &opts);
        assert_eq!(rels(&loose.files), vec!["keep.md", "scratch/hidden.md"]);
        assert!(loose.ignored.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A nested `.keenignore` (one directory down) must still fill
    /// `report.ignored`; the old root-only probe left it empty for libraries.
    #[test]
    fn a_nested_ignore_file_fills_the_ignored_report() {
        let root = tree(
            "nested-ignored",
            &[
                ("lib/.keenignore", "secret.md\n"),
                ("lib/secret.md", "# hidden\n"),
                ("lib/keep.md", "# kept\n"),
                ("top.md", "# top\n"),
            ],
        );
        let report = scan_report(&root, &ScanOptions::default());
        assert_eq!(rels(&report.files), ["lib/keep.md", "top.md"]);
        assert_eq!(report.ignored, ["lib/secret.md"], "nested rules must be visible");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `CAPS.MD` is Markdown for both the whole scan and a single --path.
    #[test]
    fn uppercase_md_is_markdown_for_scan_and_validate() {
        let root = tree("caps", &[("CAPS.MD", "# c\n"), ("lower.md", "# l\n")]);
        let opts = ScanOptions::default();
        assert_eq!(rels(&scan(&root, &opts)), ["CAPS.MD", "lower.md"]);
        validate_target_file(&root, &root.join("CAPS.MD"), "CAPS.MD", &opts, "wiki").unwrap();
        assert!(is_markdown_path(Path::new("a/b/CAPS.MD")));
        assert!(is_markdown_path(Path::new("a/b/plain.md")));
        assert!(!is_markdown_path(Path::new("a/b/notes.markdown")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn for_collection_copies_every_scan_setting() {
        let c = Collection {
            include_prefixes: vec!["a/".into()],
            exclude_prefixes: vec!["a/old".into()],
            latest_release_only: false,
            respect_ignore: false,
            exclude_globs: vec!["*.tmp.md".into()],
            ..Collection::default()
        };
        let o = ScanOptions::for_collection(&c);
        assert_eq!(o.include_prefixes, ["a/"]);
        assert_eq!(o.exclude_prefixes, ["a/old"]);
        assert!(!o.latest_release_only);
        assert!(!o.respect_ignore);
        assert_eq!(o.exclude_globs, ["*.tmp.md"]);
        let d = ScanOptions::for_collection(&Collection::default());
        assert!(d.latest_release_only && d.respect_ignore && d.exclude_globs.is_empty());
    }

    #[test]
    fn the_parallel_walk_is_deterministic() {
        let mut files = Vec::new();
        let names: Vec<String> =
            (0..30).flat_map(|d| (0..15).map(move |f| format!("d{d:02}/s{}/f{f:02}.md", d % 4))).collect();
        files.extend(names.iter().map(|n| (n.as_str(), "")));
        let root = tree("determinism", &files);
        let first = scan_rels(&root, &ScanOptions::default());
        assert_eq!(first.len(), 450);
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(first, sorted);
        for _ in 0..5 {
            assert_eq!(scan_rels(&root, &ScanOptions::default()), first);
        }
    }
}
