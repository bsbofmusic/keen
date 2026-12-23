//! Score fusion: RRF for candidate merging, convex combination for the final
//! score.
//!
//! Two layers on purpose. RRF is rank-only and therefore immune to the scale
//! difference between a BM25 score (unbounded negative) and a cosine similarity
//! (`[0, 1]`); the convex combination then restores the *magnitude* signal that
//! pure RRF throws away, and gives `min_score` something meaningful to compare
//! against.
//!
//! There is exactly one definition of each formula in the program. The previous
//! implementation had two competing RRF implementations, which is how score
//! bugs become unarguable.

use crate::model::{Intent, ScoreBreakdown};

pub const RRF_K: f32 = 60.0;
/// Bonus for a list's #1 hit, expressed in units of `1/(k+1)` rather than as a
/// naked constant, so that changing `RRF_K` does not silently change the bonus.
pub const TOP1_BONUS_UNITS: f32 = 0.5;
/// Same, for positions 2..=3.
pub const TOP2_BONUS_UNITS: f32 = 0.2;

/// Weight of each retrieval arm in the RRF layer.
pub const W_KEYWORD: f32 = 1.0;
pub const W_VECTOR: f32 = 1.0;

pub const MAX_BONUS: f32 = 0.25;

#[derive(Debug, Clone, Default)]
pub struct RrfInput {
    /// `(chunk_id, rank)` from the BM25 arm, rank starting at 1.
    pub keyword: Vec<(String, usize)>,
    /// `(chunk_id, rank)` from the vector arm.
    pub vector: Vec<(String, usize)>,
}

#[derive(Debug, Clone)]
pub struct FusedCandidate {
    pub chunk_id: String,
    pub rrf: f32,
    pub keyword_rank: Option<usize>,
    pub vector_rank: Option<usize>,
}

/// RRF input keyed by whatever identifies a candidate. [`crate::search`] uses
/// `(collection, chunk_id)`, because the same chunk id exists in two collections
/// whenever two vaults hold the same file.
#[derive(Debug, Clone, Default)]
pub(crate) struct KeyedRrfInput<K> {
    pub keyword: Vec<(K, usize)>,
    pub vector: Vec<(K, usize)>,
}

#[derive(Debug, Clone)]
pub(crate) struct KeyedFusedCandidate<K> {
    pub key: K,
    pub rrf: f32,
    pub keyword_rank: Option<usize>,
    pub vector_rank: Option<usize>,
}

/// Merge two ranked lists into one RRF-ordered candidate pool.
///
/// This is *the* definition of the formula; [`rrf`] is a thin adapter so the
/// pre-existing `String`-keyed API keeps working without a second copy of it.
pub(crate) fn rrf_keyed<K: Eq + std::hash::Hash + Ord + Clone>(
    input: &KeyedRrfInput<K>,
) -> Vec<KeyedFusedCandidate<K>> {
    use std::collections::HashMap;

    let top_bonus = TOP1_BONUS_UNITS / (RRF_K + 1.0);
    let near_bonus = TOP2_BONUS_UNITS / (RRF_K + 1.0);
    let mut acc: HashMap<K, KeyedFusedCandidate<K>> = HashMap::new();
    for (list, weight) in [(&input.keyword, W_KEYWORD), (&input.vector, W_VECTOR)] {
        let is_keyword = std::ptr::eq(list, &input.keyword);
        for (key, rank) in list {
            let bonus = match rank {
                1 => top_bonus,
                2 | 3 => near_bonus,
                _ => 0.0,
            };
            let e = acc.entry(key.clone()).or_insert_with(|| KeyedFusedCandidate {
                key: key.clone(),
                rrf: 0.0,
                keyword_rank: None,
                vector_rank: None,
            });
            e.rrf += weight / (RRF_K + *rank as f32) + bonus;
            if is_keyword {
                // A chunk can appear in several keyword lists (query + lex
                // hints); report its best rank.
                e.keyword_rank = Some(e.keyword_rank.map_or(*rank, |r: usize| r.min(*rank)));
            } else {
                e.vector_rank = Some(e.vector_rank.map_or(*rank, |r: usize| r.min(*rank)));
            }
        }
    }

    let mut out: Vec<KeyedFusedCandidate<K>> = acc.into_values().collect();
    out.sort_by(|a, b| {
        b.rrf
            .partial_cmp(&a.rrf)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

/// Merge two `chunk_id`-keyed ranked lists into one RRF-ordered pool.
pub fn rrf(input: &RrfInput) -> Vec<FusedCandidate> {
    rrf_keyed(&KeyedRrfInput {
        keyword: input.keyword.clone(),
        vector: input.vector.clone(),
    })
    .into_iter()
    .map(|c| FusedCandidate {
        chunk_id: c.key,
        rrf: c.rrf,
        keyword_rank: c.keyword_rank,
        vector_rank: c.vector_rank,
    })
    .collect()
}

/// Decide the intent class from the raw query shape.
///
/// Only uses surface features, no model: quoted phrases, path separators,
/// all-caps identifiers and the presence of ASCII tokens with digits are the
/// hallmarks of an exact lookup; length separates short from descriptive.
pub fn classify_intent(query: &str) -> Intent {
    let q = query.trim();
    if q.is_empty() {
        return Intent::General;
    }
    if q.starts_with('"') && q.ends_with('"') && q.len() > 2 {
        return Intent::Exact;
    }
    if q.contains("::") || q.contains('/') || q.contains(".md") || q.contains('#') {
        return Intent::Exact;
    }
    let has_exactish_token = q.split_whitespace().any(|t| {
        let ascii = t.chars().all(|c| c.is_ascii_graphic());
        ascii && (t.chars().any(|c| c.is_ascii_digit())
            || (t.len() >= 3 && t.chars().all(|c| c.is_ascii_uppercase())))
    });
    if has_exactish_token {
        return Intent::Exact;
    }
    let tokens = q.split_whitespace().count();
    let chars = q.chars().count();
    if tokens <= 1 && chars <= 12 {
        return Intent::Short;
    }
    if tokens > 20 || chars > 120 || q.contains('?') || q.contains('？') {
        return Intent::Descriptive;
    }
    Intent::General
}

/// Is this query a *strict* exact lookup that may skip semantic retrieval?
///
/// The bar is deliberately far higher than [`classify_intent`]'s `Exact`: that
/// one only chooses a scoring weight, while a `true` here lets the caller answer
/// from the lexical arm alone. So the function accepts only shapes where a
/// literal match is the only reasonable answer, and refuses everything that has
/// a semantic reading:
///
/// * A quoted phrase (optionally with `-exclusions`) is exact by construction:
///   `"C++"` keeps the `++` that FTS5 `unicode61` would strip from a bare `C++`,
///   turning it into the single letter `c`.
/// * Mixing a phrase with free words (`"C++" 内存管理`) is *not* exact: the free
///   words carry the intent and need the full engine.
/// * Free text must be a single ASCII-graphic token. Multi-word questions and
///   anything holding CJK (`2025年报`, `现金流`) are semantics, not identifiers.
/// * That token must be one of the four identifier shapes below — a module
///   path, a path/protocol id, a filename or dotted version, an underscore
///   identifier — or a strict error/hex code. Bare acronyms (`API`, `SQL`,
///   `RAG`), branding (`K8s`, `Qwen3`, `GPT4`), short unit pairs (`P0`, `L2`,
///   `B2B`) and unquoted `C++` fall through to the normal engine on purpose.
///
/// Nothing here changes [`classify_intent`]; the two answer different questions.
pub fn is_strict_exact_query(ops: &crate::query::Operators) -> bool {
    // 1. Pure quoted phrase(s): exact by construction. Exclusions only narrow
    //    the set, so they do not weaken the claim.
    if ops.text.trim().is_empty() && !ops.phrases.is_empty() {
        return true;
    }
    // 2. A phrase next to free words is a mixed request.
    if !ops.phrases.is_empty() {
        return false;
    }
    // 3. Free-text path: exactly one ASCII-graphic token, or nothing at all.
    let mut tokens = ops.text.split_whitespace();
    let Some(token) = tokens.next() else {
        return false;
    };
    if tokens.next().is_some() {
        return false;
    }
    if !token.is_ascii() || !token.chars().all(|c| c.is_ascii_graphic()) {
        return false;
    }
    is_strict_exact_token(token)
}

/// The identifier half of [`is_strict_exact_query`]: one ASCII-graphic token.
fn is_strict_exact_token(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    // Hex literal: `0x1f`, `0XDEADBEEF`.
    if let Some(hex) = token.strip_prefix("0x").or_else(|| token.strip_prefix("0X")) {
        return hex.len() >= 2 && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    // Module path: both sides of `::` non-empty and alphanumeric-bearing.
    if token.contains("::") {
        let segs: Vec<&str> = token.split("::").collect();
        return segs.len() >= 2
            && segs
                .iter()
                .all(|s| !s.is_empty() && s.chars().any(|c| c.is_ascii_alphanumeric()));
    }
    // Path or protocol id. A bare two-word slash pair (`CI/CD`, `UI/UX`,
    // `TCP/IP`, `client/server`, `pros/cons`, `read/write`) is ordinary English
    // shorthand, not an identifier, and must stay on the semantic path. What
    // makes a token an identifier here is a rooted route, a Windows separator,
    // three or more segments, or a segment carrying a digit, dot or underscore —
    // `policy\2026\a.md`, `crates/keen-core/src/search.rs`, `HTTP/2`,
    // `src/search.rs`, `v1/api_key`. That also keeps the one-letter
    // abbreviation pairs `A/B` and `I/O` out.
    if token.contains('/') || token.contains('\\') {
        let segs: Vec<&str> = token
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        return segs.len() >= 2
            && segs.iter().all(|s| s.chars().any(|c| c.is_ascii_alphanumeric()))
            && (token.starts_with('/')
                || token.contains('\\')
                || segs.len() >= 3
                || segs
                    .iter()
                    .any(|s| s.chars().any(|c| c.is_ascii_digit() || c == '.' || c == '_')));
    }
    // Filename or dotted version: `search.rs`, `config.toml`, `v0.6.0`.
    if token.contains('.') {
        let segs: Vec<&str> = token.split('.').collect();
        let Some(last) = segs.last() else {
            return false;
        };
        let tail_ok = (1..=6).contains(&last.len())
            && last.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        return tail_ok
            && segs.len() >= 2
            && segs
                .iter()
                .all(|s| !s.is_empty() && s.chars().any(|c| c.is_ascii_alphanumeric()));
    }
    // Underscore identifier: `atomic_write_json`, `SQLITE_BUSY`.
    if token.contains('_') {
        let segs: Vec<&str> = token.split('_').collect();
        return segs.len() >= 2
            && segs.iter().all(|s| {
                !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric())
            });
    }
    // Error and tracking codes: `E0425`, `ORA-00942`, `CVE-2026-1234`.
    is_strict_error_code(token)
}

/// `E0425`, `TS2322`, `ORA-00942`, `ERR-503`, `CVE-2026-1234`, `HTTP-502`.
///
/// One or more uppercase letters, an optional `-`, then at least three digits —
/// followed by nothing but further `-digits` groups. The three-digit floor is
/// what separates a code from a product generation: `P0`, `L2`, `B2B`.
fn is_strict_error_code(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_uppercase() {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i - digits_start < 3 {
        return false;
    }
    // `-digits` suffixes: CVE-2026-1234.
    while i < bytes.len() {
        if bytes[i] != b'-' {
            return false;
        }
        i += 1;
        let suffix_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == suffix_start {
            return false;
        }
    }
    true
}

/// The convex combination.
///
/// `alpha` is the vector weight. `alpha = 0.0` means pure BM25, which is what
/// offline mode must produce — note that this is `0.0`, not `1.0`: the formula
/// is `alpha * vector + (1 - alpha) * bm25`, so `1.0` would mean *pure vector*
/// and would be exactly backwards.
pub fn convex(alpha: f32, bm25_norm: f32, vec_sim: f32) -> f32 {
    let a = alpha.clamp(0.0, 1.0);
    a * vec_sim + (1.0 - a) * bm25_norm
}

/// Clamp the sum of metadata/environmental boosts.
pub fn clamp_bonus(total: f32) -> f32 {
    total.clamp(-0.08, MAX_BONUS)
}

/// Assemble the final score and its breakdown. `bonus` must already be clamped.
pub fn finalize(
    alpha: f32,
    bm25_raw: f32,
    bm25_norm: f32,
    vec_sim: f32,
    bonus: f32,
    rrf: f32,
) -> (f32, ScoreBreakdown) {
    let fused = convex(alpha, bm25_norm, vec_sim);
    let final_score = (fused + bonus).clamp(0.0, 1.0);
    (
        final_score,
        ScoreBreakdown {
            bm25_raw,
            bm25_norm,
            vec_sim,
            rrf,
            alpha,
            fused,
            final_score,
            ..Default::default()
        },
    )
}

/// Should the reranker be skipped because the top hit is already decisive?
pub fn margin_bypass(scores: &[f32], enabled: bool, margin: f32, floor: f32) -> Option<String> {
    if !enabled || scores.len() < 2 {
        return None;
    }
    let top = scores[0];
    let second = scores[1];
    if top >= floor && (top - second) >= margin {
        return Some(format!(
            "top1={top:.3} leads top2={second:.3} by {:.3} (>= {margin:.2}) and clears floor {floor:.2}",
            top - second
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rrf_in(kw: &[(&str, usize)], vec: &[(&str, usize)]) -> RrfInput {
        RrfInput {
            keyword: kw.iter().map(|(a, b)| (a.to_string(), *b)).collect(),
            vector: vec.iter().map(|(a, b)| (a.to_string(), *b)).collect(),
        }
    }

    #[test]
    fn cross_source_confirmation_beats_single_source_rank() {
        let out = rrf(&rrf_in(&[("a", 1), ("b", 3)], &[("b", 1)]));
        // `b` appears in both lists; `a` is only a keyword #1.
        assert_eq!(out[0].chunk_id, "b", "{out:?}");
    }

    #[test]
    fn ranks_are_recorded_per_arm() {
        let out = rrf(&rrf_in(&[("a", 1)], &[("a", 2)]));
        let a = &out[0];
        assert_eq!(a.keyword_rank, Some(1));
        assert_eq!(a.vector_rank, Some(2));
    }

    #[test]
    fn the_string_api_is_the_keyed_api() {
        let input = rrf_in(&[("a", 1), ("b", 3)], &[("b", 1), ("c", 2)]);
        let keyed = rrf_keyed(&KeyedRrfInput {
            keyword: input.keyword.clone(),
            vector: input.vector.clone(),
        });
        let plain = rrf(&input);
        assert_eq!(keyed.len(), plain.len());
        for (k, p) in keyed.iter().zip(&plain) {
            assert_eq!(k.key, p.chunk_id);
            assert!((k.rrf - p.rrf).abs() < 1e-7);
            assert_eq!(k.keyword_rank, p.keyword_rank);
            assert_eq!(k.vector_rank, p.vector_rank);
        }
    }

    /// `(collection, chunk_id)` keys: the same chunk id in two collections is two
    /// candidates, and a total tie is broken by the key, never by hash order.
    #[test]
    fn keyed_ties_break_on_the_key() {
        let key = |c: &str| (c.to_string(), "ck_same".to_string());
        let out = rrf_keyed(&KeyedRrfInput {
            keyword: vec![(key("b"), 1), (key("a"), 1)],
            vector: Vec::new(),
        });
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].key.0, "a");
        assert_eq!(out[1].key.0, "b");
        assert!((out[0].rrf - out[1].rrf).abs() < 1e-7, "identical ranks must tie");
    }

    #[test]
    fn convex_zero_alpha_is_pure_bm25() {
        let s = convex(0.0, 0.9, 0.1);
        assert!((s - 0.9).abs() < 1e-6, "alpha=0 must be 100% BM25, got {s}");
    }

    #[test]
    fn convex_one_alpha_is_pure_vector() {
        let s = convex(1.0, 0.9, 0.1);
        assert!((s - 0.1).abs() < 1e-6);
    }

    #[test]
    fn intent_classification() {
        assert_eq!(classify_intent("\"exact phrase\""), Intent::Exact);
        assert_eq!(classify_intent("wiki/concepts/现金流.md"), Intent::Exact);
        assert_eq!(classify_intent("ABC123"), Intent::Exact);
        assert_eq!(classify_intent("现金流"), Intent::Short);
        assert_eq!(classify_intent("第二大脑 检索底座 切换"), Intent::General);
        assert_eq!(
            classify_intent("我想知道为什么第二大脑的检索底座要从向量检索切换回纯词法检索，当时的决策依据是什么？"),
            Intent::Descriptive
        );
    }

    #[test]
    fn margin_bypass_requires_floor_and_gap() {
        assert!(margin_bypass(&[0.9, 0.5], true, 0.15, 0.6).is_some());
        assert!(margin_bypass(&[0.9, 0.85], true, 0.15, 0.6).is_none());
        assert!(margin_bypass(&[0.4, 0.1], true, 0.15, 0.6).is_none());
        assert!(margin_bypass(&[0.9, 0.1], false, 0.15, 0.6).is_none());
        assert!(margin_bypass(&[0.9], true, 0.15, 0.6).is_none());
    }

    #[test]
    fn bonus_is_capped() {
        assert_eq!(clamp_bonus(10.0), MAX_BONUS);
        assert_eq!(clamp_bonus(-10.0), -0.08);
    }

    #[test]
    fn finalize_stays_in_unit_interval() {
        let (s, b) = finalize(0.55, -9.0, 0.9, 0.9, 0.25, 0.03);
        assert!((0.0..=1.0).contains(&s), "{s}");
        assert_eq!(b.final_score, s);
    }

    fn ops(query: &str) -> crate::query::Operators {
        crate::query::Operators::parse(query)
            .unwrap_or_else(|e| panic!("parse {query:?}: {e}"))
    }

    /// Like [`ops`], but falls back to literal text for inputs that are not
    /// valid operator syntax (an empty query), so the negative cases can be
    /// expressed alongside the positive ones.
    fn strict_or_literal(query: &str) -> bool {
        match crate::query::Operators::parse(query) {
            Ok(o) => is_strict_exact_query(&o),
            Err(_) => is_strict_exact_query(&crate::query::Operators::literal(query)),
        }
    }

    fn strict(query: &str) -> bool {
        is_strict_exact_query(&ops(query))
    }

    /// Rule 1: a quoted phrase (with or without exclusions) is exact by
    /// construction — the `+` in `"C++"` survives only because of the quotes.
    #[test]
    fn a_quoted_phrase_is_strictly_exact() {
        for q in [
            r#""C++""#,
            r#""HTTP/2""#,
            r#""atomic_write_json""#,
            r#""exact phrase""#,
            r#""现金流 定义""#,
            r#""HTTP/2" -draft"#,
        ] {
            assert!(strict(q), "{q} must be a strict exact query");
        }
    }

    /// Rule 2: a phrase plus free words is a mixed request — the free words
    /// still need the semantic arm.
    #[test]
    fn a_phrase_mixed_with_free_words_is_not_strict() {
        for q in [r#""C++" 内存管理"#, r#""HTTP/2" server config"#, r#""exact phrase" and more"#] {
            assert!(!strict(q), "{q} must not skip semantic retrieval");
        }
    }

    /// Rule 3: free text must be exactly one ASCII-graphic token. Multi-word
    /// questions and anything with CJK are semantics.
    #[test]
    fn multi_word_and_cjk_queries_are_not_strict() {
        for q in [
            "Rust E0425 为什么在宏里才报错",
            "2025 现金流 复盘",
            "how does margin_bypass work",
            "2025年报",
            "现金流",
            "第二大脑",
            "",
            "   ",
        ] {
            assert!(!strict_or_literal(q), "{q:?} must not skip semantic retrieval");
        }
    }

    /// Rule 4a: module paths.
    #[test]
    fn module_paths_are_strictly_exact() {
        for q in ["keen_core::search::Engine", "std::io::Error", "a::b"] {
            assert!(strict(q), "{q} must be exact");
        }
        for q in ["::", "::foo", "foo::", "a::", "keen_core:: search"] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
    }

    /// Rule 4b: paths and protocol ids, excluding one-letter abbreviation pairs.
    #[test]
    fn paths_and_protocol_ids_are_strictly_exact() {
        for q in [
            "src/search.rs",
            "crates/keen-core/src/search.rs",
            "docs/a.md",
            "HTTP/2",
            "a/b.md",
            "/mcp/keen",
            "/v1/reranks",
            r"policy\2026\a.md",
        ] {
            assert!(strict(q), "{q} must be exact");
        }
        for q in ["A/B", "I/O", "a/", "/a", "//"] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
        // Ordinary two-word shorthand is prose, not an identifier.
        for q in [
            "CI/CD", "UI/UX", "TCP/IP", "client/server", "pros/cons", "read/write",
            "and/or", "input/output",
        ] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
        // Identifiers that do carry a digit, a dot, an underscore or three
        // segments stay exact.
        for q in ["v1/api_key", "HTTP/2", "a/b.md", "src/search.rs"] {
            assert!(strict(q), "{q} must be exact");
        }
    }

    /// Rule 4c: filenames and dotted versions.
    #[test]
    fn filenames_and_dotted_versions_are_strictly_exact() {
        for q in ["search.rs", "config.toml", "README.md", "v0.6.0", "1.90.0", "a.b"] {
            assert!(strict(q), "{q} must be exact");
        }
        for q in ["Hello.", "...", ".gitignore", "a..b", "a.", "search.RS", "x.toolongext"] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
    }

    /// Rule 4d: underscore identifiers and constants.
    #[test]
    fn underscore_identifiers_are_strictly_exact() {
        for q in [
            "atomic_write_json",
            "SQLITE_BUSY",
            "ERR_CONNECTION_REFUSED",
            "margin_bypass",
            "sha256_internal",
        ] {
            assert!(strict(q), "{q} must be exact");
        }
        // A leading/trailing/doubled underscore leaves no usable identifier.
        for q in ["_", "__", "_a", "a_", "a__b", "a_b-c"] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
    }

    /// Rule 4e: error, tracking and hex codes.
    #[test]
    fn error_and_hex_codes_are_strictly_exact() {
        for q in [
            "E0425",
            "E0382",
            "TS2322",
            "CS0103",
            "ORA-00942",
            "ERR-503",
            "CVE-2026-1234",
            "HTTP-502",
            "0x1f",
            "0Xdeadbeef",
        ] {
            assert!(strict(q), "{q} must be exact");
        }
        for q in ["0x", "0x1", "0xg1f", "E04", "ABC", "P0", "L2", "B2B", "ERR-", "E0425-"] {
            assert!(!strict(q), "{q:?} must not be exact");
        }
    }

    /// The red line the whole fast path exists for: shapes where FTS5 would
    /// silently match something else. A bare `C++` tokenizes to the letter `c`;
    /// acronyms and product names are real words with semantic neighbours.
    #[test]
    fn acronyms_brandings_and_bare_cpp_stay_on_the_semantic_path() {
        for q in [
            "K8s", "Qwen3", "GPT4", "P0", "L2", "B2B", "API", "SQL", "RAG", "C++",
            "Kubernetes", "margin", "E", "42",
        ] {
            assert!(!strict(q), "{q:?} must not skip semantic retrieval");
        }
        // ...while the quoted spelling is exact and keeps the `++`.
        assert!(strict(r#""C++""#));
        assert_eq!(ops(r#""C++""#).phrases, vec!["C++".to_string()]);
    }

    /// A query made only of exclusions is literal text after operator fallback,
    /// so it takes the same free-text path as any other token.
    #[test]
    fn exclusion_only_queries_follow_the_free_text_rules() {
        assert!(!strict("-draft"));
        assert!(strict("-search.rs"), "operator fallback text is one path token");
        assert!(!strict("-margin_bypass work"));
    }
}

/// Recency bonus, in `[0, 0.05]`.
///
/// `half_life_days <= 0` disables decay entirely and returns `0.0`. That is the
/// correct setting for book libraries and reference notes, where a 2026 edit
/// says nothing about relevance and applying decay would bury the canonical
/// text under whatever was touched last.
///
/// The curve is `1 / (1 + age/half_life)`, scaled to the 0.05 budget. It is
/// deliberately gentle: recency is a tiebreaker among near-equal passages, not
/// a ranking force of its own — hence the hard cap well below the metadata
/// bonus budget.
pub fn recency_bonus(mtime_secs: i64, now_secs: i64, half_life_days: Option<f32>) -> f32 {
    let Some(half_life) = half_life_days else {
        return 0.0;
    };
    if half_life <= 0.0 {
        return 0.0;
    }
    let age_days = ((now_secs - mtime_secs) as f32 / 86_400.0).max(0.0);
    (1.0 / (1.0 + age_days / half_life)) * 0.05
}

#[cfg(test)]
mod recency_tests {
    use super::*;

    const DAY: i64 = 86_400;

    #[test]
    fn disabled_when_half_life_is_none_or_zero() {
        let now = 1_800_000_000;
        assert_eq!(recency_bonus(now - DAY, now, None), 0.0);
        assert_eq!(recency_bonus(now - DAY, now, Some(0.0)), 0.0);
        assert_eq!(recency_bonus(now - DAY, now, Some(-5.0)), 0.0);
    }

    #[test]
    fn fresh_documents_earn_more_than_stale_ones() {
        let now = 1_800_000_000;
        let fresh = recency_bonus(now - DAY, now, Some(365.0));
        let old = recency_bonus(now - 3 * 365 * DAY, now, Some(365.0));
        assert!(fresh > old, "fresh={fresh} old={old}");
        assert!(fresh <= 0.05, "budget is 0.05, got {fresh}");
        assert!(old >= 0.0);
    }

    #[test]
    fn half_life_controls_the_knee() {
        let now = 1_800_000_000;
        let age = 90 * DAY;
        let short = recency_bonus(now - age, now, Some(30.0));
        let long = recency_bonus(now - age, now, Some(3650.0));
        assert!(short < long, "short-half-life must decay faster: {short} vs {long}");
    }

    #[test]
    fn future_mtime_does_not_produce_negative_age_bonus() {
        let now = 1_800_000_000;
        let b = recency_bonus(now + 10 * DAY, now, Some(365.0));
        assert!((b - 0.05).abs() < 1e-6, "clamped to the max, got {b}");
    }

    /// The whole point of the switch: same inputs, different ordering.
    #[test]
    fn enabling_decay_changes_ranking_of_equal_relevance() {
        let now = 1_800_000_000;
        let new_doc_mtime = now - DAY;
        let old_doc_mtime = now - 2000 * DAY;
        let half = Some(365.0f32);

        // Two passages with identical fused relevance.
        let base = 0.60f32;
        let a_on = base + clamp_bonus(recency_bonus(new_doc_mtime, now, half));
        let b_on = base + clamp_bonus(recency_bonus(old_doc_mtime, now, half));
        let a_off = base + clamp_bonus(recency_bonus(new_doc_mtime, now, None));
        let b_off = base + clamp_bonus(recency_bonus(old_doc_mtime, now, None));

        assert!((a_off - b_off).abs() < 1e-6, "disabled must be a tie");
        assert!(a_on > b_on, "enabled must favour the newer document");
    }
}
