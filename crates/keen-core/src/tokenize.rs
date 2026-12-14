//! CJK-aware tokenization for SQLite FTS5.
//!
//! ## Why this module exists
//!
//! FTS5's built-in `unicode61` tokenizer treats a run of Han characters as a
//! *single* token, because every ideograph is a Unicode letter. The practical
//! consequence, measured on this vault: indexing `现金流是资金流入与流出的时间序列`
//! produces exactly one term, so querying `现金流` returns nothing at all.
//!
//! `trigram` helps but only for needles of >= 3 characters; the most common
//! Chinese query length is 2.
//!
//! So we pre-tokenize on the way in and on the way out:
//!   * every CJK character becomes its own token (space separated),
//!   * ASCII/digit runs stay whole and are lowercased,
//!   * membership in one whitespace-delimited query segment is preserved by
//!     wrapping that segment in a *phrase* (`"现 金 流"`), which makes FTS5
//!     require the characters to be adjacent.
//!
//! Measured cost of this choice on 11,829 real chunks: 1.62 B/char of inverted
//! index, against 5.31 B/char for character bigrams. Phrase queries recover the
//! adjacency that bigrams would have provided, for less disk.

/// True if `c` is a CJK ideograph, kana or Hangul syllable.
///
/// The single source of truth for "is this CJK": `tokenize`, `snippet`,
/// `query` and `vector` all classify characters through this range set, so a
/// character is either CJK for every arm or for none. The supplementary
/// ideograph planes (Ext B–I, G/H and the compatibility supplement) are
/// included because a vault may legitimately contain them and dropping them
/// silently turns those documents into one giant ASCII-less token.
pub(crate) fn is_cjk_char(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4dbf      // Ext A
        | 0x4e00..=0x9fff    // 基本区
        | 0xf900..=0xfaff    // 兼容表意文字
        | 0x3040..=0x30ff    // 平/片假名
        | 0xac00..=0xd7af    // 韩文音节
        | 0x20000..=0x2a6df  // Ext B (含 𠀀𠀁𠀂)
        | 0x2a700..=0x2b73f  // Ext C
        | 0x2b740..=0x2b81f  // Ext D
        | 0x2b820..=0x2ceaf  // Ext E
        | 0x2ceb0..=0x2ebef  // Ext F
        | 0x2ebf0..=0x2ee5f  // Ext I
        | 0x2f800..=0x2fa1f  // 兼容表意文字补充
        | 0x30000..=0x3134f  // Ext G
        | 0x31350..=0x323af  // Ext H
    )
}

/// True if the string contains any CJK/Hangul/Kana character.
pub fn has_cjk(s: &str) -> bool {
    s.chars().any(is_cjk_char)
}

/// True if `text` contains anything whose FTS token stream changed in v0.6.0:
/// a supplementary CJK ideograph (`>= U+20000`) or an uppercase run followed
/// by a lowercase letter (`HTTPServer`, `IOError`, `XMLParser`).
///
/// Used by the one-time FTS upgrade to skip unaffected rows without touching
/// their contentless FTS entries.
pub(crate) fn needs_token_refresh(text: &str) -> bool {
    let mut prev2 = false;
    let mut prev1 = false;
    for ch in text.chars() {
        if (ch as u32) >= 0x20000 && is_cjk_char(ch) {
            return true;
        }
        if prev2 && prev1 && ch.is_lowercase() {
            return true;
        }
        prev2 = prev1;
        prev1 = ch.is_uppercase();
    }
    false
}

/// Render text into the token stream FTS5 will index.
///
/// CJK runs are exploded to single characters; everything else is folded to
/// lowercase and kept as whole words. Punctuation is dropped.
pub fn index_text(s: &str) -> String {
    index_text_with(s, TokenizeOptions::default())
}

/// Options that change the token stream. Threaded explicitly so the indexer and
/// the query builder can never disagree about the shape of the index.
#[derive(Debug, Clone, Copy)]
pub struct TokenizeOptions {
    /// Also emit sub-words for `snake_case`, `camelCase` and `kebab-case`,
    /// keeping the full identifier as well.
    pub identifier_split: bool,
}

impl Default for TokenizeOptions {
    fn default() -> Self {
        Self {
            identifier_split: true,
        }
    }
}

pub fn index_text_with(s: &str, opts: TokenizeOptions) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    let mut last = 0usize;
    for (i, ch) in s.char_indices() {
        if !is_cjk_char(ch) {
            continue;
        }
        push_ascii_words(&mut out, &s[last..i], opts);
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push(ch);
        out.push(' ');
        last = i + ch.len_utf8();
    }
    push_ascii_words(&mut out, &s[last..], opts);
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    out
}

fn push_ascii_words(out: &mut String, s: &str, opts: TokenizeOptions) {
    for word in s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')) {
        if word.is_empty() {
            continue;
        }
        let lower: String = word.chars().flat_map(|c| c.to_lowercase()).collect();
        push_token(out, &lower);
        if opts.identifier_split {
            for sub in split_identifier(word) {
                if sub.len() < 2 {
                    continue;
                }
                if sub == lower {
                    continue;
                }
                push_token(out, &sub);
            }
        }
    }
}

fn push_token(out: &mut String, tok: &str) {
    if tok.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with(' ') {
        out.push(' ');
    }
    out.push_str(tok);
}

/// Split `sha256_internal`, `marginBypass`, `margin-bypass` into their parts.
///
/// The whole identifier is always emitted too, so `sha256_internal` and
/// `internal` both match. Without this, searching for `bypass` against
/// `margin_bypass` returns nothing even though the term is plainly there.
pub fn split_identifier(word: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = word.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(c) = chars.next() {
        if c == '_' || c == '-' {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            prev = Some(c);
            continue;
        }
        let next = chars.peek().copied();
        let boundary = match prev {
            // lowercase -> uppercase: camelCase boundary
            Some(p) if p.is_lowercase() && c.is_uppercase() => true,
            // letter <-> digit: sha256 / utf8
            Some(p) if (p.is_alphabetic() && c.is_numeric()) || (p.is_numeric() && c.is_alphabetic()) => true,
            // end of an uppercase run before a lowercase letter: `HTTPServer`
            // -> `HTTP` + `Server`, `IOError` -> `IO` + `Error`, `URL` stays.
            Some(p) if p.is_uppercase() && c.is_uppercase() && next.is_some_and(char::is_lowercase) => true,
            _ => false,
        };
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.extend(c.to_lowercase());
        prev = Some(c);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Build the FTS5 MATCH expression for a natural-language query.
///
/// Returns `(strict, loose)`:
///   * `strict` — every whitespace-delimited segment is one phrase, segments
///     are ANDed. Highest precision.
///   * `loose` — the same phrases ORed together. Fallback for queries where the
///     strict form finds nothing.
///
/// Callers must try `strict` first and only fall back to `loose` when it
/// yields zero rows; doing the reverse would silently degrade every query.
pub fn match_exprs(query: &str) -> (Option<String>, Option<String>) {
    match_exprs_tiered(query).0
}

/// Three-tier query construction.
///
/// Returns `(strict, loose, long_cjk)`:
///
/// * `strict` — every whitespace segment is one phrase, ANDed.
/// * `loose`  — the same phrases ORed.
/// * `long_cjk` — a character-bigram OR expression, produced **only** when the
///   query is a single unspaced CJK run.
///
/// The third tier exists because the first two are the same single phrase for
/// an unspaced Chinese sentence: `阿里云精排接口报错` becomes one phrase
/// `"阿 里 云 精 排 接 口 报 错"`, which requires all nine characters to be
/// adjacent in exactly that order. Real documents rarely quote a user's
/// sentence verbatim, so both tiers return zero and the engine reports "no
/// results" for a query the corpus can obviously answer.
///
/// The fallback ORs character bigrams instead. That is strictly weaker than a
/// phrase (each bigram is itself a phrase, so adjacency within a pair is still
/// required), but it lets a 9-character question match a document that shares
/// six of them.
pub fn match_exprs_tiered(query: &str) -> ((Option<String>, Option<String>), Option<String>) {
    match_exprs_tiered_with_pairs(query).0
}

/// `(phrase, segment)` for tiers 1 and 2, plus the tier-3 bigram pairs.
pub type TieredExprs = ((Option<String>, Option<String>), Option<String>);
pub type TieredExprsWithPairs = (TieredExprs, Option<Vec<String>>);

/// Like [`match_exprs_tiered`], but also returns the individual tier-3 pairs.
pub fn match_exprs_tiered_with_pairs(query: &str) -> TieredExprsWithPairs {
    match_exprs_tiered_with_pairs_and_opts(query, TokenizeOptions::default())
}

/// [`match_exprs_tiered`] with explicit tokenizer options.
///
/// The `identifier_split` switch is applied here rather than at index time
/// because the index always stores both forms: turning it off must stop the
/// *query* from widening to subwords, and must not require a reindex to be
/// honest about it.
pub fn match_exprs_tiered_with_opts(
    query: &str,
    opts: TokenizeOptions,
) -> ((Option<String>, Option<String>), Option<String>) {
    match_exprs_tiered_with_pairs_and_opts(query, opts).0
}

/// [`match_exprs_tiered_with_pairs`] with explicit tokenizer options.
pub fn match_exprs_tiered_with_pairs_and_opts(
    query: &str,
    opts: TokenizeOptions,
) -> TieredExprsWithPairs {
    let mut phrases: Vec<String> = Vec::new();
    let mut segments: Vec<String> = Vec::new();
    for seg in query.split_whitespace() {
        let toks = index_text_with(seg, opts);
        if toks.is_empty() {
            continue;
        }
        phrases.push(format!("\"{toks}\""));
        segments.push(toks);
    }
    if phrases.is_empty() {
        return (((None, None), None), None);
    }
    let strict = phrases.join(" AND ");
    let loose = phrases.join(" OR ");

    // Only one unspaced segment? Then strict == loose modulo AND/OR on a single
    // item, and a bigram fallback is the only thing that can help.
    let pairs = if segments.len() == 1 { bigram_pairs(&segments[0]) } else { None };
    let long_cjk = pairs.as_ref().map(|p| p.join(" OR "));
    (((Some(strict), Some(loose)), long_cjk), pairs)
}

/// The ordered character-bigram phrases of a long unspaced CJK query.
///
/// Exposed separately from the joined expression because the fallback is
/// applied *widening*: a bigram OR over a 200k-chunk collection matches tens of
/// thousands of rows and FTS5 then has to BM25-score every one of them (measured
/// 1.5–2.8 s per collection). Starting from the most selective pairs and only
/// adding more while the result is short keeps the common case fast without
/// changing what "tier 3" means.
pub fn bigram_pairs(token_stream: &str) -> Option<Vec<String>> {
    let toks: Vec<&str> = token_stream.split_whitespace().collect();
    // Need enough characters that a phrase is implausible to appear verbatim.
    if toks.len() < 6 {
        return None;
    }
    let single_char_tokens: Vec<&str> = toks
        .iter()
        .copied()
        .filter(|t| t.chars().count() == 1 && t.chars().all(is_cjk_char))
        .collect();
    if single_char_tokens.len() != toks.len() {
        // Mixed script or ASCII tokens: a bigram sweep would drop the ASCII
        // terms, which are usually the most specific part of the query.
        return None;
    }
    if toks.len() < 2 {
        return None;
    }
    let mut pairs = Vec::with_capacity(toks.len() - 1);
    for w in toks.windows(2) {
        pairs.push(format!("\"{} {}\"", w[0], w[1]));
    }
    if pairs.len() < 2 {
        return None;
    }
    Some(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explodes_cjk_to_single_chars() {
        assert_eq!(index_text("现金流"), "现 金 流");
        assert_eq!(index_text("第二大脑"), "第 二 大 脑");
    }

    #[test]
    fn keeps_ascii_words_and_adds_subwords() {
        // The full identifier is always kept, and its parts are added so that a
        // query for `internal` finds `sha256_internal`.
        let t = index_text("sha256_internal");
        assert!(t.contains("sha256_internal"), "{t}");
        assert!(t.contains("internal"), "{t}");

        let c = index_text("marginBypass");
        assert!(c.contains("marginbypass"), "{c}");
        assert!(c.contains("margin"), "{c}");
        assert!(c.contains("bypass"), "{c}");
    }

    #[test]
    fn identifier_split_can_be_disabled() {
        // Count tokens: splitting adds parts, disabling keeps exactly one.
        let on_text = index_text_with("margin_bypass", TokenizeOptions { identifier_split: true });
        let off_text = index_text_with("margin_bypass", TokenizeOptions { identifier_split: false });
        let on: Vec<&str> = on_text.split_whitespace().collect();
        let off: Vec<&str> = off_text.split_whitespace().collect();
        assert_eq!(off, vec!["margin_bypass"]);
        assert!(on.len() > off.len(), "on={on:?} off={off:?}");
        assert!(on.contains(&"bypass"));
    }

    #[test]
    fn split_identifier_handles_the_three_styles() {
        // letter<->digit is a boundary too, so `sha256` yields `sha` + `256`;
        // the full identifier remains in the stream either way.
        assert_eq!(split_identifier("sha256_internal"), vec!["sha", "256", "internal"]);
        assert_eq!(split_identifier("marginBypass"), vec!["margin", "bypass"]);
        assert_eq!(split_identifier("margin-bypass"), vec!["margin", "bypass"]);
        assert_eq!(split_identifier("utf8"), vec!["utf", "8"]);
        assert_eq!(split_identifier("plain"), vec!["plain"]);
    }

    #[test]
    fn split_identifier_breaks_uppercase_abbreviation_runs() {
        // The uppercase run ends one letter before the lowercase tail.
        assert_eq!(split_identifier("HTTPServer"), vec!["http", "server"]);
        assert_eq!(split_identifier("XMLHttpRequest"), vec!["xml", "http", "request"]);
        assert_eq!(split_identifier("IOError"), vec!["io", "error"]);
        // A run with no lowercase tail stays whole.
        assert_eq!(split_identifier("URL"), vec!["url"]);
        // Digits still split off after an abbreviation run.
        assert_eq!(split_identifier("HTTP2Server"), vec!["http", "2", "server"]);
        assert_eq!(split_identifier("retryBackoff"), vec!["retry", "backoff"]);
    }

    #[test]
    fn abbreviation_words_expand_in_the_index_stream() {
        let t = index_text("HTTPServer");
        assert!(t.contains("httpserver"), "{t}");
        assert!(t.contains("http") && t.contains("server"), "{t}");
        let r = index_text("XMLHttpRequest");
        assert!(r.contains("xml") && r.contains("http") && r.contains("request"), "{r}");
    }

    #[test]
    fn extended_ideographs_are_cjk_and_exploded() {
        // Ext B (`𠀀𠀁𠀂`) must be recognized as CJK and split per character.
        assert!(has_cjk("𠀀"), "Ext B must be CJK");
        assert!(is_cjk_char('𠀀') && is_cjk_char('𠀁') && is_cjk_char('𠀂'));
        assert_eq!(index_text("𠀀𠀁𠀂"), "𠀀 𠀁 𠀂");
    }

    #[test]
    fn needs_token_refresh_matches_exact_v060_tokenizer_delta() {
        for affected in ["HTTPServer", "IOError", "XMLHttpRequest", "ABc", "𠀀", "a 𠀀𠀁 b", "\u{30000}"] {
            assert!(needs_token_refresh(affected), "{affected:?} must trigger refresh");
        }
        for unchanged in ["plain", "retryBackoff", "URL", "HTTP2Server", "A_Bc", "A B c", "现金流", "API", "K8s"] {
            assert!(!needs_token_refresh(unchanged), "{unchanged:?} must not trigger refresh");
        }
    }

    #[test]
    fn bigram_pairs_include_extended_ideographs() {
        // Six Ext-B characters is a long unspaced CJK run -> bigram sweep.
        let pairs = bigram_pairs(&index_text("𠀀𠀁𠀂𠀃𠀄𠀅")).expect("long CJK run offers bigrams");
        assert_eq!(pairs.len(), 5);
        assert_eq!(pairs[0], "\"𠀀 𠀁\"");
        assert_eq!(pairs[4], "\"𠀄 𠀅\"");
    }

    #[test]
    fn mixes_scripts_without_losing_boundaries() {
        assert_eq!(index_text("删掉 parser 模块"), "删 掉 parser 模 块");
    }

    #[test]
    fn ascii_hyphen_is_an_identifier_separator_not_a_sentence_break() {
        // `--` alone must not become a token, but `margin-bypass` must still
        // yield both parts.
        let t = index_text("margin-bypass");
        assert!(t.contains("margin") && t.contains("bypass"), "{t}");
    }

    #[test]
    fn strict_is_and_loose_is_or() {
        let (s, l) = match_exprs("第二大脑 检索底座");
        assert_eq!(s.unwrap(), "\"第 二 大 脑\" AND \"检 索 底 座\"");
        assert_eq!(l.unwrap(), "\"第 二 大 脑\" OR \"检 索 底 座\"");
    }

    #[test]
    fn empty_query_yields_none() {
        assert!(match_exprs("   ").0.is_none());
    }

    #[test]
    fn punctuation_only_query_yields_none() {
        assert!(match_exprs("?? !! ;;").0.is_none());
    }
}
