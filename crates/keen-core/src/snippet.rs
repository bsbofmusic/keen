//! Snippet extraction from `chunks.text`.
//!
//! Must be computed here, not by FTS5: the `fts` table is `content=''`, so
//! `snippet()`/`highlight()` return NULL. Doing it in Rust also means the
//! snippet reflects the reader's view of the text rather than FTS5's tokenizer
//! view, which matters for CJK where every character is a token.

const CONTEXT_BEFORE: usize = 30;
const CONTEXT_AFTER: usize = 60;
const MAX_WINDOWS: usize = 3;
const FALLBACK_CHARS: usize = 180;

/// Build a snippet around the query terms found in `text`.
///
/// Terms are matched case-insensitively on the raw text; for CJK the terms are
/// individual characters of the query segment, which is what a reader would
/// consider the relevant span anyway.
pub fn build(text: &str, terms: &[String]) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lower = text.to_lowercase();
    let total = lower.chars().count();

    let mut windows: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        let t = term.to_lowercase();
        if t.is_empty() {
            continue;
        }
        if let Some(pos) = lower.find(&t) {
            let char_pos = lower[..pos].chars().count();
            let start = char_pos.saturating_sub(CONTEXT_BEFORE);
            let end = (char_pos + t.chars().count() + CONTEXT_AFTER).min(total);
            windows.push((start, end));
        }
    }

    if windows.is_empty() {
        return clean(&text.chars().take(FALLBACK_CHARS).collect::<String>());
    }

    windows.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in windows {
        if let Some((_, prev_end)) = merged.last_mut() {
            if start <= prev_end.saturating_add(12) {
                *prev_end = (*prev_end).max(end);
                continue;
            }
        }
        merged.push((start, end));
    }

    merged
        .into_iter()
        .take(MAX_WINDOWS)
        .map(|(s, e)| clean(&text.chars().skip(s).take(e.saturating_sub(s)).collect::<String>()))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" … ")
}

fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The terms a snippet should look for, derived from the query.
pub fn terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in query.split_whitespace() {
        if seg.is_empty() {
            continue;
        }
        out.push(seg.to_string());
        // For CJK segments also look for individual characters so that a
        // partially-matching chunk still produces a useful window.
        for ch in seg.chars() {
            if is_cjk(ch) {
                out.push(ch.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff
        | 0x3040..=0x30ff | 0xac00..=0xd7af)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_on_the_match() {
        let text = "前文一些内容 ".repeat(6) + "现金流是资金流入与流出的时间序列。" + &"后文".repeat(40);
        let s = build(&text, &terms("现金流"));
        assert!(s.contains("现金流"), "{s}");
    }

    #[test]
    fn falls_back_to_head_when_nothing_matches() {
        let text = "abcdefghij".repeat(40);
        let s = build(&text, &terms("zzzz"));
        assert_eq!(s.chars().count(), 180);
    }

    #[test]
    fn merges_overlapping_windows() {
        let text = "现金流 现金流 现金流 现金流".to_string();
        let s = build(&text, &terms("现金流"));
        assert_eq!(s.matches(" … ").count(), 0, "{s}");
    }

    #[test]
    fn terms_include_cjk_characters() {
        let t = terms("现金流 orderk");
        assert!(t.contains(&"现金流".to_string()));
        assert!(t.contains(&"现".to_string()));
        assert!(t.contains(&"orderk".to_string()));
    }
}
