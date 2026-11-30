//! Vault scanning: which files count as documents.

use std::path::{Path, PathBuf};
use walkdir::WalkDir;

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

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Only descend into these vault-relative prefixes (empty = all).
    pub include_prefixes: Vec<String>,
    /// Vault-relative prefixes to drop.
    pub exclude_prefixes: Vec<String>,
    /// Keep only the highest semantic version under any `releases/` directory.
    pub latest_release_only: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_prefixes: Vec::new(),
            exclude_prefixes: Vec::new(),
            latest_release_only: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub abs: PathBuf,
    pub rel: String,
}

/// Walk `root` and return markdown files as `(absolute, vault-relative)` pairs.
pub fn scan(root: &Path, opts: &ScanOptions) -> Vec<ScannedFile> {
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
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !opts.include_prefixes.is_empty()
            && !opts.include_prefixes.iter().any(|p| rel.starts_with(p))
        {
            continue;
        }
        if opts.exclude_prefixes.iter().any(|p| rel.starts_with(p)) {
            continue;
        }
        out.push(ScannedFile {
            abs: path.to_path_buf(),
            rel,
        });
    }

    if opts.latest_release_only {
        out = keep_latest_releases(out);
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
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

    #[test]
    fn version_key_orders_semantically() {
        assert!(version_key("v2.0.10") > version_key("v2.0.2"));
        assert!(version_key("v10") > version_key("v9"));
        assert!(version_key("2.0.2") > version_key("2.0.1"));
    }
}
