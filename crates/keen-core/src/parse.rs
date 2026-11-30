//! Markdown parsing: frontmatter, title, and body.
//!
//! The frontmatter reader is deliberately forgiving. The vault mixes
//! hand-written notes, generated sidecars and transcripts; a strict YAML
//! parser would drop an entire document because one line lacks a closing
//! quote. We therefore read `key: value` and `key: [a, b]` / `- item` forms
//! and ignore anything we cannot parse, recording it under `extra` so
//! `keen_metadata` can still surface it.

use crate::model::{Doc, Frontmatter};
use sha2::{Digest, Sha256};

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Strip a UTF-8 BOM if present.
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Parse a markdown document.
///
/// `path` must be the vault-relative path using forward slashes.
pub fn parse_document(path: &str, raw: &str, mtime: i64, size: i64) -> Doc {
    let raw = strip_bom(raw);
    let doc_hash = sha256_hex(raw.as_bytes());

    let (front, body) = split_frontmatter(raw);
    let frontmatter = parse_frontmatter(front);
    let title = first_heading(body).or_else(|| {
        frontmatter
            .get("title")
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
    });

    Doc {
        path: path.to_string(),
        title,
        body: body.to_string(),
        frontmatter,
        mtime,
        size,
        doc_hash,
    }
}

/// Split `---\n...\n---\n` from the body. Returns `("", whole)` when the
/// document does not start with a frontmatter fence.
fn split_frontmatter(raw: &str) -> (&str, &str) {
    let trimmed = raw.strip_prefix("---\n");
    let Some(rest) = trimmed else {
        // Also accept CRLF fences, which occur in transcripts written on
        // Windows-family tools.
        let crlf = raw.strip_prefix("---\r\n");
        let Some(rest) = crlf else {
            return ("", raw);
        };
        return match find_fence(rest, "\r\n") {
            Some(end) => (&rest[..end], &rest[end + 2..]),
            None => ("", raw),
        };
    };
    match find_fence(rest, "\n") {
        Some(end) => (&rest[..end], &rest[end + 1..]),
        None => ("", raw),
    }
}

fn find_fence(rest: &str, sep: &str) -> Option<usize> {
    let needle = format!("{sep}---");
    let mut idx = 0usize;
    for line_start in std::iter::once(0).chain(rest.match_indices(sep).map(|(i, s)| i + s.len())) {
        if line_start < idx {
            continue;
        }
        idx = line_start;
        if rest[idx..].starts_with("---") {
            let after = &rest[idx + 3..];
            if after.is_empty()
                || after.starts_with('\n')
                || after.starts_with("\r\n")
                || after.starts_with(' ')
            {
                return Some(idx);
            }
        }
        let _ = &needle;
    }
    None
}

fn first_heading(body: &str) -> Option<String> {
    for line in body.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            let rest = rest.trim_start_matches('#').trim_start();
            if !rest.is_empty() {
                return Some(rest.trim().to_string());
            }
        }
    }
    None
}

fn parse_frontmatter(front: &str) -> Frontmatter {
    let mut fm = Frontmatter::default();
    let mut current_list: Option<String> = None;

    for line in front.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        // `- item` continues the previous key as a list.
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            if let Some(key) = &current_list {
                let val = unquote(item.trim());
                match key.as_str() {
                    "tags" => fm.tags.push(val),
                    other => fm.extra.push((other.to_string(), val)),
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_string();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        current_list = None;

        match key.as_str() {
            "tags" => {
                fm.tags = parse_list_or_scalar(value);
                if fm.tags.is_empty() && value.is_empty() {
                    current_list = Some(key);
                }
            }
            "status" => fm.status = non_empty(unquote(value)),
            "confidence" => fm.confidence = non_empty(unquote(value)),
            "source_type" => fm.source_type = non_empty(unquote(value)),
            "date" => fm.date = non_empty(unquote(value)),
            "updated" => fm.updated = non_empty(unquote(value)),
            "valid_from" => fm.valid_from = non_empty(unquote(value)),
            "valid_until" => fm.valid_until = non_empty(unquote(value)),
            "type" | "title" | "created" | "stage" | "scope" | "summary" => {
                fm.extra.push((key, unquote(value)));
            }
            other => {
                if value.is_empty() {
                    current_list = Some(other.to_string());
                } else {
                    fm.extra.push((other.to_string(), unquote(value)));
                }
            }
        }
    }
    fm
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim().to_string();
    if t.is_empty() || t == "null" || t == "~" {
        None
    } else {
        Some(t)
    }
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
        .unwrap_or(t);
    t.to_string()
}

/// `[a, b, c]`, `a, b`, or a single scalar.
fn parse_list_or_scalar(value: &str) -> Vec<String> {
    let v = value.trim();
    if v.is_empty() {
        return Vec::new();
    }
    let inner = v
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(v);
    inner
        .split(',')
        .map(|p| unquote(p.trim()))
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flat_frontmatter() {
        let raw = "---\ntype: note\nstatus: stable\nconfidence: high\ntags: [a, b]\n---\n# Title\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.title.as_deref(), Some("Title"));
        assert_eq!(d.frontmatter.status.as_deref(), Some("stable"));
        assert_eq!(d.frontmatter.confidence.as_deref(), Some("high"));
        assert_eq!(d.frontmatter.tags, vec!["a", "b"]);
        assert!(d.body.contains("body"));
    }

    #[test]
    fn reads_block_list_tags() {
        let raw = "---\ntags:\n  - alpha\n  - beta\nstatus: active\n---\nx\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.tags, vec!["alpha", "beta"]);
        assert_eq!(d.frontmatter.status.as_deref(), Some("active"));
    }

    #[test]
    fn tolerates_missing_frontmatter() {
        let d = parse_document("x.md", "# H\nbody", 0, 0);
        assert_eq!(d.title.as_deref(), Some("H"));
        assert!(d.frontmatter.tags.is_empty());
        assert!(d.body.starts_with("# H"));
    }

    #[test]
    fn keeps_unknown_keys_for_filtering() {
        let raw = "---\ntype: session\nagent: codex\n---\nb\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.get("agent"), Some("codex"));
    }

    #[test]
    fn crlf_frontmatter_is_supported() {
        let raw = "---\r\nstatus: stale\r\n---\r\n# T\r\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.status.as_deref(), Some("stale"));
    }

    #[test]
    fn hash_is_stable_and_content_addressed() {
        let a = parse_document("x.md", "same", 1, 1);
        let b = parse_document("y.md", "same", 2, 2);
        assert_eq!(a.doc_hash, b.doc_hash);
    }
}
