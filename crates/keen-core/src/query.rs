//! Query operators: `"exact phrase"` and `-exclusion`.
//!
//! Two pieces of syntax, both optional, both off with one switch:
//!
//! * `"现金流 定义"` — the quoted text must appear as written. On a CJK corpus
//!   this is the difference between "both words occur somewhere in this 200 KiB
//!   transcript" and "this sentence exists", and BM25F cannot express the second
//!   one because it scores terms, not spans.
//! * `-噪音` — never return a chunk containing this. The usual reason is a term
//!   that is polysemous in the corpus (a person's name that is also a place, a
//!   product that shares a word with an unrelated project): the keyword arm
//!   over-fetches those and one exclusion removes the whole cluster.
//!
//! FTS narrows the lexical candidates, then both arms verify quotes against the
//! stored fields. Punctuation and identifier boundaries cannot be recovered
//! from the normalized FTS tokens.
//!
//! Parsing is total: every input either produces [`Operators`] or an error naming
//! the byte offset. An unterminated quote is an error rather than a silent
//! literal quote, because the user's intent was a phrase and returning bare-term
//! results while pretending otherwise is the failure mode this whole project
//! keeps removing.

use anyhow::Result;

/// Upper bound on exclusion clauses accepted in one query.
///
/// Enforced at parse time so both the lexical and vector arms apply the exact
/// same constraint rather than one silently dropping extras.
pub const MAX_EXCLUSIONS: usize = 16;

/// A query split into its base text and its operator clauses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Operators {
    /// Everything that is neither a phrase nor an exclusion. This is what the
    /// BM25F tiers, the embedding and the snippet term list are built from.
    pub text: String,
    /// Verbatim phrases, in query order, de-duplicated.
    pub phrases: Vec<String>,
    /// Terms a hit must not contain, lowercased for comparison.
    pub excluded: Vec<String>,
    /// Quoted exclusions require the same raw match as positive phrases.
    pub excluded_phrases: Vec<String>,
    /// `true` when the input used operator syntax that could not be applied
    /// because nothing would remain to rank on (a query that is only `-terms`).
    /// The whole input is then literal text, and the caller can say so.
    pub operator_fallback: bool,
}

impl Operators {
    /// Parse `"phrases"` and `-exclusions` out of a query.
    pub fn parse(query: &str) -> Result<Self> {
        let mut text = String::new();
        let mut phrases: Vec<String> = Vec::new();
        let mut excluded: Vec<String> = Vec::new();
        let mut excluded_phrases: Vec<String> = Vec::new();

        let mut i = 0;
        let mut at_token_start = true;
        while i < query.len() {
            let ch = query[i..].chars().next().unwrap();
            match ch {
                '"' => {
                    let start = i;
                    i += ch.len_utf8();
                    let mut phrase = String::new();
                    let mut closed = false;
                    while i < query.len() {
                        let inner = query[i..].chars().next().unwrap();
                        i += inner.len_utf8();
                        if inner == '"' {
                            closed = true;
                            break;
                        }
                        phrase.push(inner);
                    }
                    if !closed {
                        anyhow::bail!(
                            "unterminated quote at byte {start}: add a closing `\"` or remove it"
                        );
                    }
                    let phrase = phrase.trim();
                    if phrase.is_empty() {
                        anyhow::bail!("empty phrase `\"\"` at byte {start}");
                    }
                    if !phrases.iter().any(|p| p == phrase) {
                        phrases.push(phrase.to_string());
                    }
                    at_token_start = false;
                }
                '-' if at_token_start => {
                    // An exclusion swallows the rest of its whitespace-delimited
                    // token (ASCII or Unicode, e.g. CJK full-width space):
                    // `-foo bar` excludes `foo` and keeps `bar`.
                    i += ch.len_utf8();
                    let mut term = String::new();
                    let mut quoted = false;
                    while i < query.len() {
                        let inner = query[i..].chars().next().unwrap();
                        if inner.is_whitespace() {
                            break;
                        }
                        if inner == '"' {
                            // `-"exact phrase"`: exclude a whole phrase.
                            quoted = true;
                            let start = i;
                            i += inner.len_utf8();
                            let mut p = String::new();
                            let mut closed = false;
                            while i < query.len() {
                                let qch = query[i..].chars().next().unwrap();
                                i += qch.len_utf8();
                                if qch == '"' {
                                    closed = true;
                                    break;
                                }
                                p.push(qch);
                            }
                            if !closed {
                                anyhow::bail!("unterminated quote at byte {start} after `-`");
                            }
                            let p = p.trim();
                            if p.is_empty() {
                                anyhow::bail!("empty phrase `\"\"` at byte {start} after `-`");
                            }
                            term.push_str(p);
                        } else {
                            term.push(inner);
                            i += inner.len_utf8();
                        }
                    }
                    let term = term.trim();
                    if term.is_empty() {
                        // A lone `-` is punctuation, not an operator: a query
                        // like `COVID-19` must not become "exclude 19".
                        text.push('-');
                        at_token_start = false;
                        continue;
                    }
                    if quoted {
                        let folded = fold_quote(term);
                        if !excluded_phrases.iter().any(|p| fold_quote(p) == folded) {
                            excluded_phrases.push(term.to_string());
                        }
                    } else {
                        let lower = term.to_lowercase();
                        if !excluded.contains(&lower) {
                            excluded.push(lower);
                        }
                    }
                    at_token_start = true;
                }
                _ => {
                    text.push(ch);
                    i += ch.len_utf8();
                    at_token_start = ch.is_whitespace();
                }
            }
        }

        let exclusions = excluded.len() + excluded_phrases.len();
        if exclusions > MAX_EXCLUSIONS {
            anyhow::bail!(
                "at most {MAX_EXCLUSIONS} exclusions are allowed, got {exclusions}",
            );
        }

        let text = collapse_spaces(&text);
        if text.is_empty() && phrases.is_empty() {
            if exclusions == 0 {
                anyhow::bail!("query is empty");
            }
            // A query that is *only* exclusions (`-draft`) has nothing to rank
            // on. Two answers are wrong: ranking the whole corpus returns an
            // arbitrary page, and erroring rejects a string a caller can
            // legitimately mean literally (a note about "draft" is searched for
            // as `draft`, but `-draft` as a token also exists). So the whole
            // input becomes literal text — the pre-operator behaviour — and the
            // keyword arm decides. `operator_fallback` records that the syntax
            // was seen and deliberately not applied.
            return Ok(Operators {
                text: collapse_spaces(query),
                operator_fallback: true,
                ..Self::default()
            });
        }
        Ok(Operators { text, phrases, excluded, excluded_phrases, operator_fallback: false })
    }

    /// Treat the whole input as literal text: no operator interpretation.
    ///
    /// Used for strings that are already known-good (a caller's `lex` hint, a
    /// synonym group member) and for internal callers that must not fail on
    /// user-ish text.
    pub fn literal(query: &str) -> Self {
        Operators {
            text: collapse_spaces(query),
            ..Self::default()
        }
    }

    /// True when the query carries no operator at all, so callers can take the
    /// cheap path.
    pub fn is_plain(&self) -> bool {
        !self.has_quotes() && self.excluded.is_empty()
    }

    pub(crate) fn has_quotes(&self) -> bool {
        !self.phrases.is_empty() || !self.excluded_phrases.is_empty()
    }

    pub(crate) fn ensure_quote_anchor(&self) -> Result<()> {
        if self.has_quotes()
            && !std::iter::once(&self.text).chain(&self.phrases).any(|s| has_indexable_text(s))
        {
            anyhow::bail!("quoted search needs an indexed word or character; add a search term or use a literal text search");
        }
        Ok(())
    }

    /// Everything the arms should match on, for snippet term selection.
    pub fn snippet_query(&self) -> String {
        let mut s = self.text.clone();
        for p in &self.phrases {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(p);
        }
        s
    }

    /// Would `text` satisfy this query's operator clauses?
    ///
    /// Unquoted exclusions keep their existing token matching.
    pub fn accepts(&self, text: &str) -> bool {
        self.accepts_fields(&[text], crate::tokenize::TokenizeOptions::default())
    }

    /// Would a chunk whose indexed columns are `fields` (`path`, `title`,
    /// `heading`, `text`, `tags`) satisfy this query's operator clauses?
    ///
    /// Checking column by column mirrors FTS5 column boundaries (a quoted phrase
    /// cannot accidentally span the end of one column and the start of the next).
    pub fn accepts_fields(
        &self,
        fields: &[&str],
        opts: crate::tokenize::TokenizeOptions,
    ) -> bool {
        QuotedClauses::new(self).accepts_fields(fields) && self.accepts_bare(fields, opts)
    }

    pub(crate) fn accepts_bare(&self, fields: &[&str], opts: crate::tokenize::TokenizeOptions) -> bool {
        if self.excluded.is_empty() {
            return true;
        }
        let hay_cols: Vec<String> = fields
            .iter()
            .filter_map(|f| {
                let toks = crate::tokenize::index_text_with(f, opts);
                if toks.is_empty() {
                    None
                } else {
                    Some(format!(" {toks} "))
                }
            })
            .collect();
        for e in &self.excluded {
            let needle = crate::tokenize::index_text_with(e, opts);
            if needle.is_empty() {
                continue;
            }
            let pat = format!(" {needle} ");
            if hay_cols.iter().any(|h| h.contains(&pat)) {
                return false;
            }
        }
        true
    }
}

pub(crate) fn has_indexable_text(s: &str) -> bool {
    if s.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return true;
    }
    // FTS5 unicode61 indexes letters and numbers in Keen's token stream.
    // Rust's is_alphanumeric also includes some standalone combining marks.
    static INDEXABLE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    !s.is_ascii()
        && INDEXABLE.get_or_init(|| regex::Regex::new(r"[\p{L}\p{N}]").unwrap()).is_match(s)
}

/// Reuses the normalized quote strings across candidates. The stored fields
/// are checked separately so phrases cannot bridge two columns.
pub(crate) struct QuotedClauses {
    required: Vec<String>,
    forbidden: Vec<String>,
}

impl QuotedClauses {
    pub(crate) fn new(ops: &Operators) -> Self {
        Self {
            required: ops.phrases.iter().map(|p| fold_quote(p)).collect(),
            forbidden: ops.excluded_phrases.iter().map(|p| fold_quote(p)).collect(),
        }
    }

    pub(crate) fn accepts_fields(&self, fields: &[&str]) -> bool {
        if self.required.is_empty() && self.forbidden.is_empty() {
            return true;
        }
        let fields: Vec<_> = fields.iter().map(|f| fold_quote(f)).collect();
        let contains = |p: &String| fields.iter().any(|f| contains_quote(f, p));
        !self.forbidden.iter().any(contains) && self.required.iter().all(contains)
    }
}

fn cjk_char(ch: char) -> bool {
    crate::tokenize::is_cjk_char(ch)
}

/// Keep punctuation, fold case, and allow whitespace runs to wrap. Whitespace
/// between CJK characters is optional, matching the existing CJK convention.
fn fold_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev = ' ';
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space && !(cjk_char(prev) && cjk_char(ch)) {
            out.push(' ');
        }
        out.extend(ch.to_lowercase());
        prev = ch;
        space = false;
    }
    out
}

fn contains_quote(field: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let word_char = |ch: char| ch == '_' || (ch.is_alphanumeric() && !cjk_char(ch));
    let left = phrase.chars().next().is_some_and(word_char);
    let right = phrase.chars().next_back().is_some_and(word_char);
    let mut from = 0;
    while let Some(offset) = field[from..].find(phrase) {
        let start = from + offset;
        let end = start + phrase.len();
        if !(left && field[..start].chars().next_back().is_some_and(word_char))
            && !(right && field[end..].chars().next().is_some_and(word_char))
        {
            return true;
        }
        // The next match may overlap a rejected hit, e.g. `"foo foo"` in
        // `xfoo foo foo`.
        from = start + field[start..].chars().next().unwrap().len_utf8();
    }
    false
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_query_has_no_operators() {
        let o = Operators::parse("现金流 定义").unwrap();
        assert_eq!(o.text, "现金流 定义");
        assert!(o.is_plain());
        assert!(o.accepts("anything at all"));
    }

    #[test]
    fn a_quoted_phrase_is_removed_from_the_base_text() {
        let o = Operators::parse(r#"现金流 "资金流入与流出" 定义"#).unwrap();
        assert_eq!(o.text, "现金流 定义");
        assert_eq!(o.phrases, ["资金流入与流出"]);
        assert!(o.accepts("这张表里资金流入与流出的时间序列"));
        assert!(!o.accepts("资金流出与流入"), "order matters in a phrase");
    }

    #[test]
    fn an_exclusion_is_parsed_and_must_not_appear() {
        let o = Operators::parse("苹果 -水果").unwrap();
        assert_eq!(o.text, "苹果");
        assert_eq!(o.excluded, ["水果"]);
        assert!(o.accepts("苹果发布会"));
        assert!(!o.accepts("这里的水果摊有苹果"));
    }

    #[test]
    fn exclusions_are_case_insensitive_and_deduplicated() {
        let o = Operators::parse("-Noise -noise 信号").unwrap();
        assert_eq!(o.excluded, ["noise"]);
        assert!(!o.accepts("NOISE floor"));
    }

    #[test]
    fn a_hyphen_inside_a_word_is_not_an_operator() {
        // `COVID-19` and `margin-bypass` must keep their hyphen; only a hyphen
        // at a token boundary starts an exclusion.
        let o = Operators::parse("COVID-19 margin-bypass").unwrap();
        assert_eq!(o.text, "COVID-19 margin-bypass");
        assert!(o.excluded.is_empty(), "{:?}", o.excluded);
    }

    #[test]
    fn a_leading_hyphen_that_is_alone_is_literal_text() {
        let o = Operators::parse("-").unwrap();
        assert_eq!(o.text, "-");
        assert!(o.is_plain());
    }

    #[test]
    fn an_unterminated_quote_is_an_error_not_a_literal_quote() {
        let err = Operators::parse(r#"现金流 "资金流入"#).unwrap_err().to_string();
        assert!(err.contains("unterminated quote"), "{err}");
        assert!(err.contains("byte "), "the offset tells the user where: {err}");
    }

    #[test]
    fn a_phrase_and_an_exclusion_combine() {
        let o = Operators::parse(r#""检索底座" 切换 -旧版"#).unwrap();
        assert_eq!(o.phrases, ["检索底座"]);
        assert_eq!(o.excluded, ["旧版"]);
        assert_eq!(o.text, "切换");
        assert!(o.accepts("检索底座 切换记录"));
        assert!(!o.accepts("检索底座 旧版 切换"), "the exclusion wins");
        // `accepts` judges the operator clauses only: the base text `切换` is
        // FTS5's job, not this predicate's.
        assert!(o.accepts("检索底座 换了"), "phrase present, nothing excluded");
    }

    #[test]
    fn excluding_a_quoted_phrase_works() {
        let o = Operators::parse(r#"部署 -"production only""#).unwrap();
        assert_eq!(o.excluded_phrases, ["production only"]);
        assert!(!o.accepts("部署 production only 指南"));
        assert!(o.accepts("部署 staging 指南"));
    }

    #[test]
    fn only_exclusions_falls_back_to_literal_text_instead_of_erroring() {
        // Ranking the whole corpus would be arbitrary, but so is refusing a
        // string a caller may have meant literally. Fall back and say so.
        let o = Operators::parse("-draft").unwrap();
        assert_eq!(o.text, "-draft");
        assert!(o.excluded.is_empty());
        assert!(o.is_plain());
        assert!(o.operator_fallback, "the caller can report that syntax was not applied");
    }

    #[test]
    fn an_empty_phrase_is_rejected() {
        let err = Operators::parse(r#"a "" b"#).unwrap_err().to_string();
        assert!(err.contains("empty phrase"), "{err}");
    }

    #[test]
    fn an_empty_query_is_an_error() {
        assert!(Operators::parse("   ").is_err());
        assert!(Operators::parse("").is_err());
    }

    #[test]
    fn literal_never_errors_and_keeps_the_hyphen() {
        let o = Operators::literal("  Kubernetes API  ");
        assert_eq!(o.text, "Kubernetes API");
        assert!(o.is_plain());
        let o = Operators::literal("-not-an-operator");
        assert_eq!(o.text, "-not-an-operator");
    }

    #[test]
    fn unicode_whitespace_delimiters_and_empty_excluded_phrase() {
        // CJK full-width space `\u{3000}` must delimit exclusions just like ASCII space.
        let o = Operators::parse("现金流\u{3000}-噪音").unwrap();
        assert_eq!(o.text, "现金流");
        assert_eq!(o.excluded, ["噪音"]);
        let o = Operators::parse("-噪音\u{3000}现金流").unwrap();
        assert_eq!(o.text, "现金流");
        assert_eq!(o.excluded, ["噪音"]);
        // `-" "` / `-""` is rejected just like `""`.
        let err = Operators::parse("a -\"\"").unwrap_err().to_string();
        assert!(err.contains("empty phrase"), "{err}");
    }

    #[test]
    fn accepts_matches_fts5_token_boundaries_and_whitespace() {
        let o = Operators::parse("rust -go").unwrap();
        assert!(o.accepts("a good rust guide"), "-go must not reject `good`");
        assert!(!o.accepts("rust vs go"), "whole-token `go` must still be excluded");

        let o = Operators::parse(r#""cash flow""#).unwrap();
        assert!(o.accepts("cash\nflow statement"), "wrapped Markdown lines still match");
        assert!(
            !o.accepts_fields(
                &["cash", "flow"],
                crate::tokenize::TokenizeOptions::default()
            ),
            "phrases do not cross column boundaries"
        );
    }

    #[test]
    fn exact_quotes_preserve_punctuation_and_identifier_boundaries() {
        for (query, text, accepted) in [
            (r#""retry backoff strategy""#, "Retry BACKOFF\nstrategy", true),
            (r#""retry backoff strategy""#, "retryBackoff strategy", false),
            (r#""retry backoff strategy""#, "retry-backoff strategy", false),
            (r#""C++""#, "C", false),
            (r#""C++""#, "a c++ guide", true),
            (r#""C++""#, "abc++ guide", false),
            (r#""foo foo""#, "xfoo foo foo", true),
            (r#"baseline -"C++""#, "baseline C", true),
            (r#"baseline -"C++""#, "baseline c++", false),
            (r#"baseline "***""#, "baseline", false),
            (r#"baseline "***""#, "baseline ***", true),
            (r#"baseline -"***""#, "baseline ***", false),
            (r#""资金流入 与 流出""#, "这里统计资金流入与流出的金额", true),
        ] {
            assert_eq!(Operators::parse(query).unwrap().accepts(text), accepted, "{query:?} on {text:?}");
        }
    }

    #[test]
    fn too_many_exclusions_is_rejected_uniformly() {
        let q = format!(
            "base {}",
            (0..=MAX_EXCLUSIONS).map(|i| format!("-x{i}")).collect::<Vec<_>>().join(" ")
        );
        let err = Operators::parse(&q).unwrap_err().to_string();
        assert!(err.contains("at most"), "{err}");
    }

    #[test]
    fn multibyte_text_is_never_split_mid_character() {
        // The parser copies by character length; a byte-wise copy would panic on
        // a slice boundary here.
        let o = Operators::parse("日本 語 の 検索").unwrap();
        assert_eq!(o.text, "日本 語 の 検索");
        let o = Operators::parse(r#""中文短语""#).unwrap();
        assert_eq!(o.phrases, ["中文短语"]);
    }

    #[test]
    fn snippet_query_keeps_the_phrase_terms() {
        let o = Operators::parse(r#"a "b c" d"#).unwrap();
        assert_eq!(o.snippet_query(), "a d b c");
    }

    #[test]
    fn abbreviation_words_respect_operator_boundaries() {
        // A whole-token exclusion must reject `HTTPServer` only as a token, not
        // as a substring of a larger identifier.
        let o = Operators::parse("-HTTPServer 日志").unwrap();
        assert_eq!(o.text, "日志");
        assert_eq!(o.excluded, ["httpserver"]);
        assert!(!o.accepts("这里是 HTTPServer 的错误"));
        assert!(o.accepts("这里是 http server 的错误"));

        // A quoted phrase must anchor on the identifier boundary.
        let o = Operators::parse(r#""HTTPServer" 配置"#).unwrap();
        assert_eq!(o.phrases, ["HTTPServer"]);
        assert!(o.accepts("把 HTTPServer 配置好"));
        assert!(!o.accepts("把 MyHTTPServerX 配置好"));

        // Excluding a quoted abbreviation phrase works the same way.
        let o = Operators::parse(r#"部署 -"HTTPServer""#).unwrap();
        assert_eq!(o.excluded_phrases, ["HTTPServer"]);
        assert!(!o.accepts("部署 HTTPServer 指南"));
        assert!(o.accepts("部署 http server 指南"));
    }

    #[test]
    fn extended_ideographs_word_boundaries_and_exclusions() {
        // Supplementary-plane ideographs are CJK-like: they are not word
        // characters, so a whole-token exclusion still recognizes them and a
        // quoted phrase matches them as part of the normalized stream.
        let o = Operators::parse("-𠀀 正文").unwrap();
        assert_eq!(o.text, "正文");
        assert_eq!(o.excluded, ["𠀀"]);
        assert!(!o.accepts("正文里出现了 𠀀 这个字"));
        assert!(o.accepts("正文里没有那个字"));

        // A quoted phrase over the supplementary plane must be present as-is.
        let o = Operators::parse(r#""𠀀𠀁" 文本"#).unwrap();
        assert_eq!(o.phrases, ["𠀀𠀁"]);
        assert!(o.accepts("这段文本含𠀀𠀁相连"));
        assert!(!o.accepts("这段文本只有𠀀单独出现"));
    }

    #[test]
    fn every_prefix_of_a_query_parses_without_panicking() {
        // Fuzz the boundary conditions: any prefix, plus quotes and hyphens
        // sprinkled in.
        for q in [r#"a "b c" -d"#, "现金流 -苹果 \"引号", "a-b -c \"d\" -\"e\""] {
            for i in 0..=q.len() {
                if !q.is_char_boundary(i) {
                    continue;
                }
                let _ = Operators::parse(&q[..i]);
            }
        }
    }
}
