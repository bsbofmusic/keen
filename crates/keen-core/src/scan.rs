//! Vault scanning: which files count as documents.
//!
//! Ignore semantics are deliberately local to the collection root. Only the
//! `.gitignore`, `.ignore` and `.keenignore` files found *inside* the root are
//! honoured; parent directories, the global gitignore and `.git/info/exclude`
//! are not consulted. The vault's parent `.gitignore` lists `/会话/`, a derived
//! directory that must stay indexed, and a collection is a plain folder rather
//! than a git checkout.

use anyhow::{bail, Context, Result};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use crate::config::Collection;

/// Directories never descended into.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".obsidian",
    ".orderk",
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
    /// Unreadable directories, malformed ignore-file lines and the like. The
    /// affected paths are missing from `files`, so callers should surface them.
    pub warnings: Vec<String>,
    /// Markdown files that an ignore file inside the root excluded.
    ///
    /// Only populated when the root actually holds a `.gitignore`, `.ignore` or
    /// `.keenignore`: honouring ignore rules is new in v0.2.0, and a stale
    /// `scratch/` line would otherwise make a whole subtree vanish from a
    /// collection with no trace. The writer reports the count and the first few
    /// paths, so "my notes disappeared" has an answer.
    pub ignored: Vec<String>,
    /// `true` when [`scan_report_budgeted`] stopped walking early due to
    /// `deadline` expiring; `files` is incomplete and callers must not delete
    /// vanished documents based on it.
    pub truncated: bool,
}

/// Compile `exclude_globs` into a matcher that treats every entry as an
/// exclusion (a `!` is prepended; users do not write one).
pub fn exclude_matcher(root: &Path, globs: &[String]) -> Result<Override> {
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

/// Walk `root` and return markdown files as `(absolute, vault-relative)` pairs.
///
/// Problems met on the way are printed to stderr; use [`scan_report`] to get
/// them as data.
pub fn scan(root: &Path, opts: &ScanOptions) -> Vec<ScannedFile> {
    let report = scan_report(root, opts);
    for w in &report.warnings {
        eprintln!("keen: scan {}: {w}", root.display());
    }
    report.files
}

/// [`scan`] without the stderr side effect.
///
/// Files come back sorted by `rel` (byte order). The previous `walkdir`
/// implementation sorted by `rel` as its last step as well, so the order is
/// unchanged, and nothing downstream depends on traversal order: the parallel
/// walk visits directories in whatever order the worker threads reach them.
pub fn scan_report(root: &Path, opts: &ScanOptions) -> ScanReport {
    scan_report_budgeted(root, opts, None)
}

/// Time-budgeted [`scan_report`] used by pre-query `auto_sync`.
///
/// When `deadline` expires before or during the directory walk, `truncated` is
/// set to `true` and post-walk passes (`ignored_markdown`, `keep_latest_releases`,
/// sorting) are skipped so callers never treat an incomplete scan as deletions.
pub fn scan_report_budgeted(
    root: &Path,
    opts: &ScanOptions,
    deadline: Option<Instant>,
) -> ScanReport {
    let mut report = ScanReport::default();
    if deadline.is_some_and(|d| Instant::now() >= d) {
        report.truncated = true;
        return report;
    }
    // The old walker applied the SKIP_DIRS test to the root too, so a root that
    // is itself named e.g. `target` yielded nothing. Kept as is.
    if root.file_name().is_some_and(is_skip_dir_name) {
        return report;
    }

    let mut builder = WalkBuilder::new(root);
    builder
        .follow_links(false)
        // The old scanner indexed dot-files and dot-directories (bar SKIP_DIRS).
        .hidden(false)
        // Only ignore files inside the root count (see module doc).
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .ignore(opts.respect_ignore)
        .git_ignore(opts.respect_ignore)
        .filter_entry(|e| {
            !e.file_type().is_some_and(|t| t.is_dir()) || !is_skip_dir_name(e.file_name())
        });
    if opts.respect_ignore {
        builder.add_custom_ignore_filename(KEENIGNORE);
    }
    if !opts.exclude_globs.is_empty() {
        match exclude_matcher(root, &opts.exclude_globs) {
            Ok(globs) => {
                builder.overrides(globs);
            }
            // `Config::validate` rejects these at load time. Index the files
            // rather than return an empty scan, which the writer would read as
            // "every document was deleted".
            Err(e) => report
                .warnings
                .push(format!("exclude_globs ignored: {e:#}")),
        }
    }

    enum Found {
        File(ScannedFile),
        Warning(String),
    }
    let (tx, rx) = mpsc::channel();
    let timed_out = Arc::new(AtomicBool::new(false));
    builder.build_parallel().run(|| {
        let tx = tx.clone();
        let timed_out = Arc::clone(&timed_out);
        let mut seen_entries = 0usize;
        Box::new(move |entry| {
            if timed_out.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            seen_entries += 1;
            if let Some(d) = deadline {
                if seen_entries % 16 == 0 && Instant::now() >= d {
                    timed_out.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }
            let found = match entry {
                // A directory entry carries the problems met while reading the
                // ignore files in that directory.
                Ok(e) => [
                    e.error().map(|w| Found::Warning(w.to_string())),
                    accept(root, opts, &e).map(Found::File),
                ],
                Err(e) => [Some(Found::Warning(e.to_string())), None],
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

    if timed_out.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
        report.truncated = true;
        return report;
    }

    for found in rx {
        match found {
            Found::File(f) => report.files.push(f),
            Found::Warning(w) => report.warnings.push(w),
        }
    }

    if deadline.is_none() && opts.respect_ignore && has_ignore_file(root) {
        report.ignored = ignored_markdown(root, opts, &report.files);
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        report.truncated = true;
        return report;
    }
    if opts.latest_release_only {
        report.files = keep_latest_releases(report.files);
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        report.truncated = true;
        return report;
    }
    report.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    report.ignored.sort();
    report.warnings.sort();
    report
}

/// Whether the root itself carries an ignore file (the only kind honoured).
fn has_ignore_file(root: &Path) -> bool {
    [".gitignore", ".ignore", KEENIGNORE].iter().any(|n| root.join(n).is_file())
}

/// Markdown files the ignore rules hide, found by walking again with them
/// switched off and subtracting. Bounded by the collection size and only run
/// when an ignore file is actually present.
fn ignored_markdown(root: &Path, opts: &ScanOptions, kept: &[ScannedFile]) -> Vec<String> {
    let mut loose = WalkBuilder::new(root);
    loose
        .follow_links(false)
        .hidden(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .ignore(false)
        .git_ignore(false)
        .filter_entry(|e| {
            !e.file_type().is_some_and(|t| t.is_dir()) || !is_skip_dir_name(e.file_name())
        });
    let seen: std::collections::HashSet<&str> = kept.iter().map(|f| f.rel.as_str()).collect();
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
/// Called by `writer::index_paths` before touching SQLite so `--path` can never
/// index a non-Markdown or excluded file that the next full scan would soft-delete.
pub fn validate_target_file(
    root: &Path,
    abs: &Path,
    rel: &str,
    opts: &ScanOptions,
    collection: &str,
) -> Result<()> {
    if abs.extension().and_then(|e| e.to_str()) != Some("md") {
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
    if !opts.exclude_globs.is_empty() {
        let globs = exclude_matcher(root, &opts.exclude_globs)?;
        if globs.matched(abs, false).is_ignore() {
            bail!("path `{rel}` is excluded by exclude_globs of collection `{collection}`");
        }
    }
    if opts.respect_ignore {
        let target_abs = abs.to_path_buf();
        let root_buf = root.to_path_buf();
        let mut builder = WalkBuilder::new(root);
        builder
            .follow_links(false)
            .hidden(false)
            .parents(false)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .ignore(true)
            .git_ignore(true)
            .add_custom_ignore_filename(KEENIGNORE)
            .filter_entry(move |e| {
                let p = e.path();
                p == root_buf
                    || p == target_abs
                    || (e.file_type().is_some_and(|t| t.is_dir())
                        && target_abs.starts_with(p)
                        && !is_skip_dir_name(e.file_name()))
            });
        let found = builder
            .build()
            .flatten()
            .any(|e| e.path() == abs && e.file_type().is_some_and(|t| t.is_file()));
        if !found {
            bail!(
                "path `{rel}` is excluded by ignore rules (.gitignore/.ignore/.keenignore) in collection `{collection}`"
            );
        }
    }
    if opts.latest_release_only {
        if let Some(idx) = rel.find("/releases/") {
            let base = &rel[..idx];
            let tail = &rel[idx + "/releases/".len()..];
            let version = tail.split('/').next().unwrap_or("");
            let releases_dir = root.join(base).join("releases");
            let mut sub_opts = opts.clone();
            sub_opts.include_prefixes.clear();
            sub_opts.exclude_prefixes.clear();
            sub_opts.exclude_globs.clear();
            sub_opts.latest_release_only = false;
            let best = scan_report(&releases_dir, &sub_opts)
                .files
                .into_iter()
                .filter_map(|f| f.rel.split('/').next().map(|s| s.to_string()))
                .max_by(|a, b| version_key(a).cmp(&version_key(b)));
            if let Some(best) = best {
                if version != best {
                    bail!(
                        "path `{rel}` is in older release `{version}` (latest_release_only keeps `{best}`)"
                    );
                }
            }
        }
    }
    Ok(())
}

/// The per-file rules: a regular `.md` file whose root-relative path passes the
/// include and exclude prefixes.
fn accept(root: &Path, opts: &ScanOptions, entry: &ignore::DirEntry) -> Option<ScannedFile> {
    if !entry.file_type().is_some_and(|t| t.is_file()) {
        return None;
    }
    let path = entry.path();
    if path.extension().and_then(|e| e.to_str()) != Some("md") {
        return None;
    }
    let rel = path.strip_prefix(root).ok()?;
    let rel = rel.to_string_lossy().replace('\\', "/");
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

/// Under any `.../releases/<version>/...`, keep only the highest version.
///
/// The three book libraries stage every released version side by side
/// (v1.0.0 .. v2.0.2 of the same manuscript, byte-identical). Indexing all of
/// them triples the library corpus and returns the same passage four times.
fn keep_latest_releases(files: Vec<ScannedFile>) -> Vec<ScannedFile> {
    use std::collections::HashMap;

    let mut by_root: HashMap<String, Vec<(String, ScannedFile)>> = HashMap::new();
    let mut passthrough = Vec::new();

    for f in files {
        let rel = f.rel.clone();
        let Some(idx) = rel.find("/releases/") else {
            passthrough.push(f);
            continue;
        };
        let base = rel[..idx].to_string();
        let tail = &rel[idx + "/releases/".len()..];
        let version = tail.split('/').next().unwrap_or("").to_string();
        by_root.entry(base).or_default().push((version, f));
    }

    for (_, mut entries) in by_root {
        let best = entries
            .iter()
            .map(|(v, _)| v.clone())
            .max_by(|a, b| version_key(a).cmp(&version_key(b)));
        let Some(best) = best else { continue };
        for (v, f) in entries.drain(..) {
            if v == best {
                passthrough.push(f);
            }
        }
    }
    passthrough
}

fn version_key(v: &str) -> Vec<i64> {
    let mut key: Vec<i64> = v
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i64>().ok())
        .collect();
    if key.is_empty() {
        key.push(-1);
    }
    key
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
    fn version_key_orders_semantically() {
        assert!(version_key("v2.0.10") > version_key("v2.0.2"));
        assert!(version_key("v10") > version_key("v9"));
        assert!(version_key("2.0.2") > version_key("2.0.1"));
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
        assert_eq!(rels(&files), [".hidden/n.md", ".top.md", "a/z.md", "b.md", "c/.d.md"]);
        assert_eq!(files[2].abs, root.join("a/z.md"));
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
        // Legacy behaviour of the walkdir scanner, kept for parity.
        let parent = tree("rootskip", &[("target/a.md", "")]);
        assert!(scan(&parent.join("target"), &ScanOptions::default()).is_empty());
        assert_eq!(scan_rels(&parent, &ScanOptions::default()), Vec::<String>::new());
    }

    #[test]
    fn symlinks_are_not_followed() {
        let root = tree("symlinks", &[("real/a.md", ""), ("f.md", "")]);
        let outside = tree("symlinks-outside", &[("o.md", "")]);
        std::os::unix::fs::symlink(&outside, root.join("dir-link")).unwrap();
        std::os::unix::fs::symlink(root.join("f.md"), root.join("file-link.md")).unwrap();
        assert_eq!(scan_rels(&root, &ScanOptions::default()), ["f.md", "real/a.md"]);
    }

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
            ],
        );
        assert_eq!(
            scan_rels(&root, &ScanOptions::default()),
            ["lib/readme.md", "lib/releases/v2.0.10/book.md"]
        );
        let all = ScanOptions { latest_release_only: false, ..ScanOptions::default() };
        assert_eq!(scan_rels(&root, &all).len(), 4);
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
    }

    #[test]
    fn exclude_globs_can_not_resurrect_a_gitignored_file() {
        let root = tree("globs-ignored", &[(".gitignore", "a.md\n"), ("a.md", ""), ("b.md", "")]);
        let opts = ScanOptions { exclude_globs: vec!["b.md".into()], ..ScanOptions::default() };
        assert!(scan_rels(&root, &opts).is_empty());
    }

    #[test]
    fn a_parent_directory_gitignore_does_not_hide_the_root() {
        // The vault scenario: `<vault>/.gitignore` lists `/会话/`, which is a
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

    /// The previous implementation, verbatim, as a reference for parity checks.
    fn scan_walkdir_reference(root: &Path, opts: &ScanOptions) -> Vec<ScannedFile> {
        use walkdir::WalkDir;
        let mut out = Vec::new();
        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.file_type().is_dir() {
                    let name = e.file_name().to_string_lossy();
                    return !SKIP_DIRS.contains(&name.as_ref());
                }
                true
            })
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()).map(|e| e != "md").unwrap_or(true) {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !opts.include_prefixes.is_empty()
                && !opts.include_prefixes.iter().any(|p| rel.starts_with(p))
            {
                continue;
            }
            if opts.exclude_prefixes.iter().any(|p| rel.starts_with(p)) {
                continue;
            }
            out.push(ScannedFile { abs: path.to_path_buf(), rel });
        }
        if opts.latest_release_only {
            out = keep_latest_releases(out);
        }
        out.sort_by(|a, b| a.rel.cmp(&b.rel));
        out
    }

    fn same_files(a: &[ScannedFile], b: &[ScannedFile]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.rel == y.rel && x.abs == y.abs)
    }

    #[test]
    fn matches_the_walkdir_reference_on_a_tree_without_ignore_files() {
        let root = tree(
            "parity",
            &[
                ("a.md", ""),
                (".dot.md", ""),
                (".hid/x.md", ""),
                ("n/node_modules/y.md", ""),
                ("n/t.txt", ""),
                ("p/q/r.md", ""),
                ("lib/releases/v1.0.0/b.md", ""),
                ("lib/releases/v1.1.0/b.md", ""),
                ("sp ace/ü.md", ""),
                ("中文/笔记.md", ""),
            ],
        );
        let outside = tree("parity-outside", &[("o.md", "")]);
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        for opts in [
            ScanOptions::default(),
            ScanOptions { latest_release_only: false, ..ScanOptions::default() },
            ScanOptions { include_prefixes: vec!["p/".into(), "中文".into()], ..ScanOptions::default() },
            ScanOptions { exclude_prefixes: vec!["lib".into()], ..ScanOptions::default() },
        ] {
            let old = scan_walkdir_reference(&root, &opts);
            assert!(!old.is_empty());
            assert!(same_files(&old, &scan(&root, &opts)), "{opts:?}");
        }
    }

    /// Run with `cargo test -p keen-core -- --ignored --nocapture real_vault_scan_parity`.
    /// Read-only: loads the user's config and walks the collections it names.
    #[test]
    #[ignore = "reads the real vault"]
    fn real_vault_scan_parity() {
        use std::time::Instant;
        let cfg = crate::config::Config::load(Path::new("/home/agent/.config/keen/config.toml")).unwrap();
        for c in &cfg.collections {
            let root = Path::new(&c.path);
            let opts = ScanOptions::for_collection(c);
            // Alternate old/new three times: the first pass pays for a cold page
            // cache, so report the best (warm) time of each.
            let (mut t_old, mut t_new) = (std::time::Duration::MAX, std::time::Duration::MAX);
            let (mut old, mut new) = (Vec::new(), Vec::new());
            for _ in 0..3 {
                let t = Instant::now();
                old = scan_walkdir_reference(root, &opts);
                t_old = t_old.min(t.elapsed());
                let t = Instant::now();
                new = scan(root, &opts);
                t_new = t_new.min(t.elapsed());
            }
            let identical = same_files(&old, &new);
            println!(
                "scan-parity {:<10} old={:<6} new={:<6} identical={} best-of-3 old={:?} new={:?}",
                c.name,
                old.len(),
                new.len(),
                identical,
                t_old,
                t_new
            );
            assert!(identical, "collection {} differs", c.name);
        }
    }

    #[test]
    fn scan_report_budgeted_expired_deadline_sets_truncated_and_skips_ignored() {
        let root = tree(
            "budget-trunc",
            &[
                (".gitignore", "ignored.md\n"),
                ("ignored.md", "# Ignored\n"),
                ("kept.md", "# Kept\n"),
            ],
        );
        let past = Instant::now() - std::time::Duration::from_millis(1);
        let truncated = scan_report_budgeted(&root, &ScanOptions::default(), Some(past));
        assert!(truncated.truncated);
        assert!(truncated.files.is_empty());
        assert!(truncated.ignored.is_empty());

        let future = Instant::now() + std::time::Duration::from_secs(5);
        let bounded = scan_report_budgeted(&root, &ScanOptions::default(), Some(future));
        assert!(!bounded.truncated);
        assert_eq!(rels(&bounded.files), ["kept.md"]);
        // Budgeted auto_sync walk skips the second ignored_markdown pass.
        assert!(bounded.ignored.is_empty());
    }
}
