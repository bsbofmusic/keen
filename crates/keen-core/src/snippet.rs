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
    // One pass builds the lowercase haystack *and* the tables that map a byte
    // offset in it back to an original char index. `to_lowercase` can expand one
    // char into several (`İ` -> `i` + combining dot), so the two indices diverge
    // and only an explicit mapping keeps the slice boundaries exact.
    let mut orig_starts: Vec<usize> = Vec::with_capacity(text.len());
    let mut lower = String::with_capacity(text.len());
    let mut lower_to_orig: Vec<usize> = Vec::with_capacity(text.len());
    for (ci, (byte, ch)) in text.char_indices().enumerate() {
        orig_starts.push(byte);
        for lc in ch.to_lowercase() {
            lower.push(lc);
            lower_to_orig.resize(lower.len(), ci);
        }
    }
    orig_starts.push(text.len()); // sentinel: start of the end == one past the last char
    let total = orig_starts.len() - 1;

    let mut windows: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        let t = term.to_lowercase();
        if t.is_empty() {
            continue;
        }
        if let Some(pos) = lower.find(&t) {
            let match_start = lower_to_orig[pos];
            let match_end = lower_to_orig[pos + t.len() - 1] + 1;
            let start = match_start.saturating_sub(CONTEXT_BEFORE);
            let end = (match_end + CONTEXT_AFTER).min(total);
            windows.push((start, end));
        }
    }

    if windows.is_empty() {
        let end = FALLBACK_CHARS.min(total);
        return clean(&text[..orig_starts[end]]);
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
        .map(|(s, e)| clean(&text[orig_starts[s]..orig_starts[e]]))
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
            if crate::tokenize::is_cjk_char(ch) {
                out.push(ch.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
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
        let t = terms("现金流 keen");
        assert!(t.contains(&"现金流".to_string()));
        assert!(t.contains(&"现".to_string()));
        assert!(t.contains(&"keen".to_string()));
    }

    #[test]
    fn expanding_lowercase_does_not_break_byte_slicing() {
        // `İ` lowercases to two chars (`i` + U+0307), so a naive char/byte
        // conversion lands inside a character and the slice panics. The window
        // must still be found and must be valid UTF-8.
        let text = format!("{}{}{}", "İ".repeat(80), " markerunicode ", "x".repeat(100));
        let s = build(&text, &terms("markerunicode"));
        assert!(s.contains("markerunicode"), "snippet lost the match: {s}");
    }

    #[test]
    fn repeated_expansion_and_combining_marks_do_not_panic() {
        // Multiple expanding chars plus a combining sequence; matching either
        // the whole run or a character inside it must stay on char boundaries.
        let text = format!("{}{}{}", "İ".repeat(200), "e\u{0301}x".repeat(50), "tail");
        let _ = build(&text, &terms("İİİİ"));
        let s = build(&text, &terms("x"));
        assert!(s.contains('x'), "{s}");
        // Match the expanded character itself: search term `i` hits `İ`.
        let text2 = format!("{}needle{}", "İ".repeat(90), "y".repeat(20));
        let s2 = build(&text2, &terms("i"));
        assert!(!s2.is_empty(), "an expanded `İ` must yield a window, not empty");
    }

    #[test]
    fn pure_chinese_and_extended_ideographs_round_trip() {
        let text = format!("{}{}{}", "前文".repeat(40), "现金流", "后文".repeat(40));
        let s = build(&text, &terms("现金流"));
        assert!(s.contains("现金流"), "{s}");

        // Supplementary-plane ideographs are valid chars, not a byte hazard.
        let ext = format!("{}{}{}", "字".repeat(50), "𠀀𠀁𠀂", "文".repeat(50));
        let s = build(&ext, &terms("𠀀"));
        assert!(s.contains('𠀀'), "{s}");
    }
}
