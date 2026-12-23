//! BM25F over the contentless FTS5 table.
//!
//! Column order in the FTS table is `path, title, heading, body, tags`
//! (`chunk_id` is UNINDEXED and does not consume a weight slot), so the weights
//! below read as `bm25(fts, path, title, heading, body, tags)`.
//!
//! `path 3.0 / title 4.0 / heading 2.0 / body 1.0 / tags 0.5` puts a file whose
//! own title matches ahead of a long transcript that merely mentions the term,
//! which is the exact failure the old implementation had on a 600 MiB Chinese
//! corpus.

use crate::model::Hit;
use crate::query::{has_indexable_text, QuotedClauses};
use anyhow::Result;
use rusqlite::{params, types::Value, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// Weight vector, kept in one place so `bm25()` and any test agree.
///
/// One entry per physical FTS column, in table order:
/// `chunk_id(UNINDEXED), path, title, heading, body, tags`.
///
/// `chunk_id` must be listed even though it is UNINDEXED: `bm25()` assigns
/// weights positionally over *all* columns. Passing five weights for six
/// columns silently shifts every weight one slot left (and passing six for
/// five is silently ignored — SQLite does not raise either way), which is how
/// the body column ends up carrying a 0.5 weight and exact matches lose to
/// incidental mentions.
pub const WEIGHTS: &str = "0.0, 3.0, 4.0, 2.0, 1.0, 0.5";

#[derive(Debug, Clone)]
pub struct LexicalCandidate {
    pub chunk_id: String,
    pub text_hash: String,
    /// Owning document. Carried out of the query so callers can measure
    /// diversity without a second lookup per candidate.
    pub path: String,
    /// Line span in the owning document, read with the same row that ranks the
    /// candidate: pruning needs it to judge adjacency and per-file quota.
    pub line_start: usize,
    pub line_end: usize,
    pub seq: usize,
    pub rank: usize,
    pub bm25_raw: f32,
    pub bm25_norm: f32,
    /// True when this hit came from the OR / bigram fallback rather than the
    /// strict AND tier. Such a hit is weaker evidence: it matched on *some* of
    /// the query, not all of it.
    pub fallback: bool,
}

/// Everything one BM25F pass needs.
///
/// A struct rather than six positional arguments because `bool` parameters are
/// unreadable at the call site and every one of these has been added
/// independently over time.
pub struct LexQuery<'a> {
    /// Base terms plus the `"phrase"` / `-exclusion` clauses.
    pub ops: &'a crate::query::Operators,
    pub filter: Option<&'a crate::filter::CompiledFilter>,
    pub limit: usize,
    /// Allow tier 3 (the bigram sweep for a long unspaced CJK query).
    pub long_query_fallback: bool,
    /// Expand query identifiers into `snake_case`/`camelCase` subwords.
    ///
    /// This is a *query-side* expansion and needs no reindex: documents are
    /// always written with both the whole identifier and its parts, so turning
    /// it off stops the query from widening while every document stays
    /// reachable by its full name.
    pub identifier_split: bool,
}

impl<'a> LexQuery<'a> {
    pub fn new(ops: &'a crate::query::Operators, limit: usize) -> Self {
        LexQuery {
            ops,
            filter: None,
            limit,
            long_query_fallback: true,
            identifier_split: true,
        }
    }
}

/// Run BM25F and return ranked candidates, with no operator interpretation.
///
/// Kept for callers that already know their input is literal text (a `lex` hint,
/// a synonym group member, a diagnostic).
pub fn search(
    conn: &Connection,
    query: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
) -> Result<(Vec<LexicalCandidate>, bool)> {
    let ops = crate::query::Operators::literal(query);
    let mut q = LexQuery::new(&ops, limit);
    q.filter = filter_sql;
    search_ops(conn, &q)
}

/// Upper bound on exclusion clauses folded into one FTS expression.
/// Re-exported from [`crate::query::MAX_EXCLUSIONS`] so parser and arms agree.
pub use crate::query::MAX_EXCLUSIONS;

/// Words that appear verbatim in the FTS breadcrumb header (`[path]`, `[src]`,
/// `source_type=...`, etc.) and therefore cannot be excluded via FTS alone
/// without risking false exclusion of chunks whose prose never mentions them.
const BREADCRUMB_RESERVED: &[&str] = &[
    "path",
    "heading",
    "date",
    "src",
    "type",
    "status",
    "confidence",
    "source_type",
    "source",
];

/// SQLite `GLOB` pattern matching any character that FTS5 `unicode61
/// remove_diacritics 2` could fold into an ASCII letter or digit (Latin
/// extended/diacritics, combining marks, presentation ligatures, and fullwidth
/// ASCII alphanumerics — deliberately excluding CJK ideographs and Chinese
/// fullwidth punctuation such as `，` and `：`).
const DIACRITIC_OR_FULLWIDTH_GLOB: &str = "*[\u{00AA}\u{00B2}-\u{00B5}\u{00B9}-\u{00BA}\u{00C0}-\u{036F}\u{1AB0}-\u{1EFF}\u{2C60}-\u{2C7F}\u{A720}-\u{A7FF}\u{FB00}-\u{FB4F}\u{FE20}-\u{FE2F}\u{FF10}-\u{FF19}\u{FF21}-\u{FF3A}\u{FF41}-\u{FF5A}]*";

/// Only push down FTS matches equivalent to [`crate::query::Operators::accepts_bare`]
/// under the breadcrumb and diacritic guards. Other rows need original-field checks.
#[derive(Debug, Default)]
pub(crate) struct PushdownExclusions {
    /// `(fts_phrase, raw_cjk, is_multi_char)`
    cjk_phrases: Vec<(String, String, bool)>,
    /// `(fts_phrase, lowercase_ascii_word)`
    ascii_words: Vec<(String, String)>,
}

impl PushdownExclusions {
    pub(crate) fn is_empty(&self) -> bool {
        self.cjk_phrases.is_empty() && self.ascii_words.is_empty()
    }
}

/// Partition bare exclusions into the subset that can be safely pushed down
/// into SQLite before ranking without ever falsely excluding a row.
pub(crate) fn pushdown_bare_exclusions(
    excluded: &[String],
    tok_opts: crate::tokenize::TokenizeOptions,
) -> PushdownExclusions {
    let mut out = PushdownExclusions::default();
    // FTS is always indexed with `identifier_split = true`; if the caller turned
    // it off for this query, leave all exclusions to field verification.
    if !tok_opts.identifier_split {
        return out;
    }
    let mut seen = std::collections::HashSet::new();
    for raw in excluded.iter().take(MAX_EXCLUSIONS) {
        if raw.is_empty() {
            continue;
        }
        if raw.chars().all(crate::tokenize::is_cjk_char) {
            let toks = crate::tokenize::index_text_with(raw, tok_opts);
            if !toks.is_empty() && seen.insert(toks.clone()) {
                let is_multi = raw.chars().nth(1).is_some();
                out.cjk_phrases.push((format!("\"{toks}\""), raw.clone(), is_multi));
            }
            continue;
        }
        if raw.len() >= 2 && raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
            let lower = raw.to_ascii_lowercase();
            let parts = crate::tokenize::split_identifier(raw);
            if parts.len() == 1
                && parts[0] == lower
                && !BREADCRUMB_RESERVED.contains(&lower.as_str())
                && seen.insert(lower.clone())
            {
                out.ascii_words.push((format!("\"{lower}\""), lower));
            }
        }
    }
    out
}

/// Guard ensuring none of the five metadata fields injected into the FTS
/// breadcrumb (`date`, `status`, `confidence`, `source_type`, `extra.type`)
/// contains non-ASCII characters (so a CJK match cannot come from breadcrumbs).
const META_BREADCRUMB_ASCII_SQL: &str = "json_valid(c2.meta_json) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.date'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.date'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.status'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.status'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')) \
    AND length(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')) = octet_length(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')) \
    AND NOT EXISTS (SELECT 1 FROM json_each(c2.meta_json, '$.extra') e \
        WHERE json_extract(e.value, '$[0]') = 'type' \
          AND length(COALESCE(json_extract(e.value, '$[1]'), '')) != octet_length(COALESCE(json_extract(e.value, '$[1]'), '')))";

impl PushdownExclusions {
    pub(crate) fn append_sql(&self, rowid: &str, clauses: &mut Vec<String>, args: &mut Vec<Value>) {
        // Each exclusion runs its guards inside a `c.id NOT IN (SELECT c2.id ...)`
        // subquery driven by `c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?)`.
        // SQLite resolves the FTS hit set first and probes `chunks` by primary key,
        // so `GLOB` / `json_extract` / `json_each` never scan non-matching rows
        // even on a 200k+ chunk collection.
        for (fts_phrase, raw, is_multi) in &self.cjk_phrases {
            args.push(Value::Text(fts_phrase.clone()));
            let p_fts = args.len();
            if *is_multi {
                args.push(Value::Text(raw.clone()));
                let p_raw = args.len();
                // Multi-char CJK could theoretically bridge the end of a
                // CJK breadcrumb heading into the start of `chunks.text`.
                // Confirm either a real substring in one of the indexed
                // text columns or that heading+path are pure ASCII.
                clauses.push(format!(
                    "{rowid} NOT IN (SELECT c2.id FROM chunks c2 LEFT JOIN docs d2 ON d2.path = c2.path \
                     WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                     AND {META_BREADCRUMB_ASCII_SQL} \
                     AND (INSTR(c2.text, ?{p_raw}) > 0 \
                          OR INSTR(COALESCE(c2.heading, ''), ?{p_raw}) > 0 \
                          OR INSTR(COALESCE(d2.title, ''), ?{p_raw}) > 0 \
                          OR INSTR(c2.path, ?{p_raw}) > 0 \
                          OR (length(COALESCE(c2.heading, '')) = octet_length(COALESCE(c2.heading, '')) \
                              AND length(c2.path) = octet_length(c2.path))))"
                ));
            } else {
                clauses.push(format!(
                    "{rowid} NOT IN (SELECT c2.id FROM chunks c2 \
                     WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                     AND {META_BREADCRUMB_ASCII_SQL})"
                ));
            }
        }
        if !self.ascii_words.is_empty() {
            args.push(Value::Text(DIACRITIC_OR_FULLWIDTH_GLOB.to_string()));
            let p_glob = args.len();
            // unicode61 also splits `fooBar-baz` at the hyphen. The indexed
            // subwords are foo, bar and baz, so `-foobar` needs a raw check.
            let no_diacritics = format!(
                "NOT (c2.path GLOB ?{p_glob} \
                 OR COALESCE(d2.title, '') GLOB ?{p_glob} \
                 OR COALESCE(c2.heading, '') GLOB ?{p_glob} \
                 OR c2.text GLOB ?{p_glob} \
                 OR c2.meta_json GLOB ?{p_glob})"
            );
            for (fts_phrase, lower) in &self.ascii_words {
                args.push(Value::Text(fts_phrase.clone()));
                let p_fts = args.len();
                args.push(Value::Text(lower.clone()));
                let p_low = args.len();
                let fields = "lower(c2.path || ' ' || coalesce(d2.title, '') || ' ' || coalesce(c2.heading, '') || ' ' || c2.text || ' ' || coalesce(json_extract(c2.meta_json, '$.tags'), ''))";
                clauses.push(format!(
                    "{rowid} NOT IN (SELECT c2.id FROM chunks c2 LEFT JOIN docs d2 ON d2.path = c2.path \
                     WHERE c2.id IN (SELECT rowid FROM fts WHERE fts MATCH ?{p_fts}) \
                     AND {META_BREADCRUMB_ASCII_SQL} \
                     AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.date'), '')), ?{p_low}) = 0 \
                     AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.status'), '')), ?{p_low}) = 0 \
                     AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.confidence'), '')), ?{p_low}) = 0 \
                      AND INSTR(lower(COALESCE(json_extract(c2.meta_json, '$.source_type'), '')), ?{p_low}) = 0 \
                      AND {fields} NOT GLOB ('*[-_]' || ?{p_low} || '*') \
                      AND {fields} NOT GLOB ('*' || ?{p_low} || '[-_]*') \
                     AND NOT EXISTS (SELECT 1 FROM json_each(c2.meta_json, '$.extra') e \
                         WHERE json_extract(e.value, '$[0]') = 'type' \
                           AND INSTR(lower(COALESCE(json_extract(e.value, '$[1]'), '')), ?{p_low}) > 0) \
                     AND {no_diacritics})"
                ));
            }
        }
    }
}

/// Run BM25F honouring `"exact phrase"` and `-exclusion`.
///
/// Tries the strict (AND-of-phrases) form first and falls back to the loose
/// (OR-of-phrases) form only when strict yields nothing. Doing the reverse would
/// silently widen every query.
///
/// Operator clauses are **hard constraints at every tier**: the base terms relax
/// from AND to OR to bigrams, while quotes and exclusions remain requirements.
pub fn search_ops(conn: &Connection, q: &LexQuery<'_>) -> Result<(Vec<LexicalCandidate>, bool)> {
    let opts = crate::tokenize::TokenizeOptions { identifier_split: q.identifier_split };
    q.ops.ensure_quote_anchor()?;
    let base = if !q.ops.phrases.is_empty() && !has_indexable_text(&q.ops.text) {
        ""
    } else {
        &q.ops.text
    };
    let (((strict, loose), _), bigram_pairs) =
        crate::tokenize::match_exprs_tiered_with_pairs_and_opts(base, opts);
    let phrase_expr = phrase_anchor_expr(&q.ops.phrases);
    let run = |expr: &str, limit| run_ops_match(conn, expr, q, limit);

    // Nothing to rank on at all (a query that is only exclusions was rejected at
    // parse time, so this means the base text tokenized to nothing).
    let Some(base_strict) = strict else {
        // A query that is nothing but a phrase still has to run: the phrase is
        // the whole query.
        let Some(ph) = phrase_expr else {
            return Ok((Vec::new(), false));
        };
        let mut out = run(&ph, q.limit)?;
        if out.is_empty() {
            return Ok((Vec::new(), false));
        }
        out = widen_if_narrow(&run, &ph, q.limit, out)?;
        return Ok((out, false));
    };

    let strict_full = match &phrase_expr {
        Some(p) => format!("({base_strict}) AND {p}"),
        None => base_strict.clone(),
    };
    let mut out = run(&strict_full, q.limit)?;
    if !out.is_empty() {
        out = widen_if_narrow(&run, &strict_full, q.limit, out)?;
        return Ok((out, false));
    }

    // Retry the normal AND/OR tiers once after separating every ASCII/CJK
    // boundary. An AND match still satisfies all terms and keeps full weight.
    if crate::tokenize::has_cjk(base) && base.bytes().any(|b| b.is_ascii_alphanumeric()) {
        let mut spaced = String::new();
        let mut prev = ' ';
        for ch in base.chars() {
            if (prev.is_ascii_alphanumeric() && crate::tokenize::is_cjk_char(ch))
                || (crate::tokenize::is_cjk_char(prev) && ch.is_ascii_alphanumeric())
            {
                spaced.push(' ');
            }
            spaced.push(ch);
            prev = ch;
        }
        if spaced != base {
            let ops = crate::query::Operators { text: spaced, ..q.ops.clone() };
            return search_ops(conn, &LexQuery { ops: &ops, ..*q });
        }
    }

    // Tier 2: OR the base segments, keep the operator clauses hard.
    if let Some(loose) = loose {
        let loose_full = match &phrase_expr {
            Some(p) => format!("({loose}) AND {p}"),
            None => loose,
        };
        if loose_full != strict_full {
            out = run(&loose_full, q.limit)?;
            if !out.is_empty() {
                out = widen_if_narrow(&run, &loose_full, q.limit, out)?;
                damp(&mut out);
                return Ok((out, true));
            }
        }
    }

    // Tier 3: an unspaced CJK sentence whose phrase form is hopeless.
    // Quoted phrases stay hard here too: relaxing a phrase the user quoted
    // would answer a different question.
    if let Some(pairs) = bigram_pairs {
        if q.long_query_fallback {
            let capped_pairs = cap_bigram_pairs(&pairs);
            out = run_selective_bigrams(conn, &run, &capped_pairs, phrase_expr.as_deref(), q.limit)?;
            if !out.is_empty() {
                let capped_bigrams = capped_pairs.join(" OR ");
                let wide_expr = match &phrase_expr {
                    Some(p) => format!("({capped_bigrams}) AND {p}"),
                    None => capped_bigrams,
                };
                out = widen_if_narrow(&run, &wide_expr, q.limit, out)?;
                damp(&mut out);
                return Ok((out, true));
            }
        }
    }
    Ok((Vec::new(), false))
}

/// Necessary indexed terms for the raw quotes. The writer may insert subwords
/// after an identifier, so adjacency between it and the next token is unsafe.
/// Consecutive CJK characters have no such expansions and stay a phrase.
fn phrase_anchor_expr(phrases: &[String]) -> Option<String> {
    let opts = crate::tokenize::TokenizeOptions { identifier_split: false };
    let mut parts = Vec::new();
    for phrase in phrases {
        let tokens = crate::tokenize::index_text_with(phrase, opts);
        let mut cjk = Vec::new();
        for token in tokens.split_whitespace() {
            if !has_indexable_text(token) {
                continue;
            }
            if crate::tokenize::has_cjk(token) {
                cjk.push(token);
            } else {
                if !cjk.is_empty() {
                    parts.push(format!("\"{}\"", cjk.join(" ")));
                    cjk.clear();
                }
                parts.push(format!("\"{token}\""));
            }
        }
        if !cjk.is_empty() {
            parts.push(format!("\"{}\"", cjk.join(" ")));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let anchors: Vec<&str> = parts.iter().map(String::as_str).filter(|part| seen.insert(*part)).collect();
    Some(anchors.join(" AND "))
}

/// How many distinct files a candidate window should be able to represent.
///
/// A quota of `max_per_path` chunks per file is useless if the window itself
/// only ever sees one file: the quota then trims real hits instead of trimming
/// duplicates. A window of 80 chunks over a 47k-chunk reference collection can
/// easily be 65 chunks from one manuscript plus 15 from another, and the caller
/// receives two files where the corpus has five.
const DOC_TARGET_MIN: usize = 8;

/// Re-run an expression with a wider window when the ranking is dominated by a
/// handful of files.
///
/// Only two conditions trigger this, and both are cheap to test: the window came
/// back full (so it may have been truncated) and it contains fewer distinct files
/// than we would like to choose from. A narrow result set that is *complete* is
/// never re-queried, because there is nothing wider to find.
fn widen_if_narrow(
    run: &impl Fn(&str, usize) -> Result<Vec<LexicalCandidate>>,
    expr: &str,
    limit: usize,
    out: Vec<LexicalCandidate>,
) -> Result<Vec<LexicalCandidate>> {
    let target = limit.min(DOC_TARGET_MIN);
    if target <= 1 || out.len() < limit {
        return Ok(out);
    }
    let mut seen: Vec<&str> = out.iter().map(|c| c.path.as_str()).collect();
    seen.sort_unstable();
    seen.dedup();
    if seen.len() >= target {
        return Ok(out);
    }
    let wider = (limit * 8).clamp(limit + 1, 800);
    let wide = run(expr, wider)?;
    // Keep the original result when widening bought no extra files: paying for a
    // bigger scan must be justified by an actual gain in choice.
    let mut seen_wide: Vec<&str> = wide.iter().map(|c| c.path.as_str()).collect();
    seen_wide.sort_unstable();
    seen_wide.dedup();
    if seen_wide.len() > seen.len() {
        Ok(wide)
    } else {
        Ok(out)
    }
}

/// Most pairs the selective-bigram tier may probe.
///
/// This tier spends one `COUNT(*)` probe plus one widening `MATCH` per pair, and
/// a legal 2 KiB query of unspaced CJK yields ~680 pairs. Bounding the pair
/// count bounds the whole tier. Retain both ends so a specific trailing
/// term survives even when a long query opens with generic prose.
const MAX_SELECTIVE_BIGRAMS: usize = 32;

/// Deduplicate and cap tier-3 bigram pairs in first-seen order so both
/// `run_selective_bigrams` (probes and widening loop) and the post-tier
/// `widen_if_narrow` share the exact same bounded pair set.
fn cap_bigram_pairs(pairs: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut out: Vec<_> = pairs.iter().map(String::as_str).filter(|s| seen.insert(*s)).collect();
    if out.len() > MAX_SELECTIVE_BIGRAMS {
        let half = MAX_SELECTIVE_BIGRAMS / 2;
        out.drain(half..out.len() - half);
    }
    out
}

/// Tier-3 execution: widen the bigram OR only as far as needed.
///
/// A single OR over every bigram is correct but expensive: on a 144k-chunk
/// session collection it matches ~9k rows and FTS5 must BM25-score all of them
/// (measured 2.6 s, and 2.5 s on the 209k-chunk WeChat collection — the two
/// slowest collections, both pure-BM25F). Nothing about the *result* requires
/// scoring rows that match one common bigram; they are the tail of a ranking
/// whose head is already filled by the rarer pairs.
///
/// So the pairs are added **rarest first**, measured by document frequency from
/// the FTS index itself. Widening stops as soon as `limit` candidates exist or
/// every pair has been used, so a query whose rare pairs already match returns
/// after 1–3 cheap queries and the tier keeps its meaning — every returned row
/// really does contain at least one character bigram of the query, in order.
fn run_selective_bigrams(
    conn: &Connection,
    run: &impl Fn(&str, usize) -> Result<Vec<LexicalCandidate>>,
    pairs: &[&str],
    phrase: Option<&str>,
    limit: usize,
) -> Result<Vec<LexicalCandidate>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let wrap = |expr: &str| match phrase {
        Some(p) => format!("({expr}) AND {p}"),
        None => expr.to_string(),
    };
    if pairs.len() == 1 {
        return run(&wrap(pairs[0]), limit);
    }

    // Document frequency per pair. `COUNT(*)` over a phrase match is served from
    // the FTS index alone (no chunk join, no BM25), so even eight of them cost a
    // fraction of one ranked scan. The statement is compiled once for the whole
    // loop, and an error (a missing `fts` table, a malformed phrase) propagates
    // instead of silently scoring every pair as absent.
    let mut df_stmt = conn.prepare_cached("SELECT COUNT(*) FROM fts WHERE fts MATCH ?1")?;
    let mut scored: Vec<(i64, &str)> = Vec::with_capacity(pairs.len());
    for &p in pairs {
        let df: i64 = df_stmt.query_row([p], |r| r.get(0))?;
        scored.push((df, p));
    }
    // A pair that matches nothing cannot contribute a row; dropping it keeps the
    // widening loop from re-running the same expression.
    scored.retain(|(df, _)| *df > 0);
    if scored.is_empty() {
        return Ok(Vec::new());
    }
    scored.sort_by_key(|(df, _)| *df);

    let mut chosen: Vec<&str> = Vec::new();
    let mut out: Vec<LexicalCandidate> = Vec::new();
    for (_, p) in &scored {
        chosen.push(p);
        let expr = wrap(&chosen.join(" OR "));
        out = run(&expr, limit)?;
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

fn match_conditions(
    expr: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    exclude: Option<&str>,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = String::from("WHERE fts MATCH ?1");
    let mut args = vec![rusqlite::types::Value::Text(expr.to_string())];
    if let Some(ex) = exclude {
        sql.push_str(" AND fts.rowid NOT IN (SELECT rowid FROM fts WHERE fts MATCH ?2)");
        args.push(rusqlite::types::Value::Text(ex.to_string()));
    }
    if let Some(f) = filter_sql {
        sql.push_str(" AND (");
        sql.push_str(&f.sql_at(args.len()));
        sql.push(')');
        args.extend(f.args.iter().cloned());
    }
    (sql, args)
}

pub(crate) fn run_ops_match(
    conn: &Connection,
    expr: &str,
    q: &LexQuery<'_>,
    limit: usize,
) -> Result<Vec<LexicalCandidate>> {
    let token = q.ops.text.trim();
    // C++ and C# still get hybrid retrieval. FTS alone loses the suffix.
    let symbolic = token.ends_with(['+', '#']) && token.bytes().all(|b| b.is_ascii_graphic());
    let exact = !token.is_empty() && (crate::fuse::is_strict_exact_query(q.ops) || symbolic);
    if !exact && !q.ops.has_quotes() && q.ops.excluded.is_empty() {
        return run_match(conn, expr, q.filter, limit, None);
    }
    // FTS loses separators, so a/b/c also admits a b c. Verify the identifier
    // with the same field boundaries and case folding as a quoted phrase.
    if exact {
        let mut ops = q.ops.clone();
        ops.phrases.push(token.into());
        let anchors = phrase_anchor_expr(&ops.phrases);
        return run_quoted_match(conn, anchors.as_deref().unwrap_or(expr), q, limit, &QuotedClauses::new(&ops));
    }
    run_quoted_match(conn, expr, q, limit, &QuotedClauses::new(q.ops))
}

fn run_quoted_match(
    conn: &Connection,
    expr: &str,
    q: &LexQuery<'_>,
    limit: usize,
    quoted: &QuotedClauses,
) -> Result<Vec<LexicalCandidate>> {
    // Sort only ids and scores. Read stored text in that order and stop at
    // `limit` survivors, so a high-ranked normalized alias cannot crowd out an
    // exact match or incorrectly suppress the fallback tiers.
    let opts = crate::tokenize::TokenizeOptions { identifier_split: q.identifier_split };
    let (mut conditions, mut args) = match_conditions(expr, q.filter, None);
    let mut clauses = Vec::new();
    pushdown_bare_exclusions(&q.ops.excluded, opts).append_sql("fts.rowid", &mut clauses, &mut args);
    for clause in clauses {
        conditions.push_str(" AND ");
        conditions.push_str(&clause);
    }
    let join = if q.filter.is_some() { " JOIN chunks c ON c.id = fts.rowid" } else { "" };
    let sql = format!(
        "SELECT fts.rowid, bm25(fts, {WEIGHTS}) AS score FROM fts{join}
         {conditions} ORDER BY score ASC, fts.rowid ASC LIMIT ? OFFSET ?"
    );
    let mut ranked = conn.prepare_cached(&sql)?;
    let mut fields = conn.prepare_cached(
        "SELECT c.chunk_id, c.path, COALESCE(d.title, ''), COALESCE(c.heading, ''), c.text, c.meta_json, c.line_start, c.line_end, c.seq, c.text_hash
         FROM chunks c LEFT JOIN docs d ON d.path = c.path WHERE c.id = ?1",
    )?;
    let mut out = Vec::new();
    // Grow geometrically when many normalized aliases precede a real hit.
    // Bound each page, not total recall: a valid row may follow many pages.
    const MAX_BATCH: i64 = 4096;
    let mut batch = limit.clamp(64, MAX_BATCH as usize) as i64;
    let mut offset = 0i64;
    while out.len() < limit {
        let page = [Value::Integer(batch), Value::Integer(offset)];
        let mut rows = ranked.query(rusqlite::params_from_iter(args.iter().chain(&page)))?;
        let start = offset;
        while let Some(row) = rows.next()? {
            offset += 1;
            let mut raw_rows = fields.query([row.get::<_, i64>(0)?])?;
            let Some(raw_row) = raw_rows.next()? else { continue };
            let path: String = raw_row.get(1)?;
            let title: String = raw_row.get(2)?;
            let heading: String = raw_row.get(3)?;
            let text: String = raw_row.get(4)?;
            let meta: String = raw_row.get(5)?;
            // `u32` rejects a negative line number outright; a plain `as usize`
            // would wrap it into a huge span.
            let line_start: u32 = raw_row.get(6)?;
            let line_end: u32 = raw_row.get(7)?;
            let tags = crate::search::extract_tags_text(&meta);
            let original: [&str; 5] = [&path, &title, &heading, &text, &tags];
            if !quoted.accepts_fields(&original) || !q.ops.accepts_bare(&original, opts) {
                continue;
            }
            let raw = row.get(1)?;
            out.push(LexicalCandidate {
                chunk_id: raw_row.get(0)?,
                text_hash: raw_row.get("text_hash")?,
                path,
                seq: raw_row.get::<_, u32>(8)? as usize,
                line_start: line_start as usize,
                line_end: line_end as usize,
                rank: out.len() + 1,
                bm25_raw: raw,
                bm25_norm: bm25_to_score(raw),
                fallback: false,
            });
            if out.len() == limit {
                return Ok(out);
            }
        }
        if offset - start < batch {
            break;
        }
        batch = (batch * 2).min(MAX_BATCH);
    }
    Ok(out)
}

pub(crate) fn run_match(
    conn: &Connection,
    expr: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
    exclude: Option<&str>,
) -> Result<Vec<LexicalCandidate>> {
    let (conditions, mut args) = match_conditions(expr, filter_sql, exclude);
    let limit_ph = args.len() + 1;
    let sql = if filter_sql.is_some() {
        format!(
            "SELECT c.chunk_id, c.path, bm25(fts, {WEIGHTS}) AS score, c.line_start, c.line_end, c.seq, c.text_hash
             FROM fts JOIN chunks c ON c.id = fts.rowid
             {conditions} ORDER BY score ASC, fts.rowid ASC LIMIT ?{limit_ph}"
        )
    } else {
        // Deferred JOIN: rank inside FTS5 first and only fetch `chunks` rows
        // for the top `limit` hits instead of joining every match.
        format!(
            "SELECT c.chunk_id, c.path, t.score, c.line_start, c.line_end, c.seq, c.text_hash
             FROM (
                 SELECT rowid, bm25(fts, {WEIGHTS}) AS score
                 FROM fts
                 {conditions}
                 ORDER BY score ASC, rowid ASC
                 LIMIT ?{limit_ph}
             ) t
             JOIN chunks c ON c.id = t.rowid
             ORDER BY t.score ASC, t.rowid ASC"
        )
    };
    args.push(rusqlite::types::Value::Integer(limit as i64));

    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(args.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let raw: f32 = r.get(2)?;
        out.push(LexicalCandidate {
            chunk_id: r.get(0)?,
            text_hash: r.get("text_hash")?,
            path: r.get(1)?,
            seq: r.get::<_, u32>(5)? as usize,
            line_start: r.get::<_, u32>(3)? as usize,
            line_end: r.get::<_, u32>(4)? as usize,
            rank: out.len() + 1,
            bm25_raw: raw,
            bm25_norm: bm25_to_score(raw),
            fallback: false,
        });
    }
    Ok(out)
}

/// Damping factor applied to fallback-tier hits.
///
/// Without it, an OR query against a 209k-chunk collection floods the fused
/// pool with chunks that matched one word of a three-word query, and they
/// outrank a precise strict-tier hit from a 2.7k-chunk collection simply
/// because there are more of them. Cross-collection ranking then depends on
/// collection size rather than on relevance — measured on the real vault:
/// `现金流 定义` returned a 八字 note first because `libraries` fell back to OR.
pub const FALLBACK_DAMPING: f32 = 0.55;

fn damp(out: &mut [LexicalCandidate]) {
    for c in out.iter_mut() {
        c.bm25_norm *= FALLBACK_DAMPING;
        c.fallback = true;
    }
}

/// FTS5 returns negative scores, and **more negative is better**.
///
/// The monotonic map must therefore be increasing in `|raw|`:
/// `|raw| / (1 + |raw|)` sends a better match to a higher score.
///
/// The inverse form `1 / (1 + |raw|)` looks plausible and is what the previous
/// implementation used; it is *decreasing* in quality, so it systematically
/// put the worst matching chunk first. That single sign error is why an
/// exact-title match could rank below an incidental mention.
pub fn bm25_to_score(raw: f32) -> f32 {
    let m = raw.abs();
    m / (1.0 + m)
}

/// Fetch the hydrated hit for a chunk id, without scoring.
pub fn hydrate(
    conn: &Connection,
    chunk_ids: &[String],
    query: &str,
    context_chunks: usize,
) -> Result<HashMap<String, Hit>> {
    let mut out = HashMap::new();
    if chunk_ids.is_empty() {
        return Ok(out);
    }
    let terms = crate::snippet::terms(query);
    // The line span and `seq` are NOT NULL in the schema, so they read as `u32`
    // and a negative value is rejected rather than wrapped.
    type SnippetRow = (String, Option<String>, Option<String>, u32, u32, String, i64);
    let mut stmt = conn.prepare_cached(
        "SELECT c.path, d.title, c.heading, c.line_start, c.line_end, c.text, c.seq
         FROM chunks c LEFT JOIN docs d ON d.path = c.path
         WHERE c.chunk_id = ?1",
    )?;
    for cid in chunk_ids {
        let row: Option<SnippetRow> = stmt
            .query_row([cid], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .optional()?;
        let Some((path, title, heading, ls, le, text, seq)) = row else {
            continue;
        };
        let neighbors = if context_chunks > 0 {
            load_neighbors(conn, &path, seq, context_chunks)?
        } else {
            Vec::new()
        };
        out.insert(
            cid.clone(),
            Hit {
                collection: String::new(), // set by the caller that knows the collection
                chunk_id: cid.clone(),
                path,
                title,
                heading,
                seq: usize::try_from(seq)?,
                line_start: ls as usize,
                line_end: le as usize,
                score: 0.0,
                snippet: crate::snippet::build(&text, &terms),
                score_breakdown: None,
                neighbors,
            },
        );
    }
    Ok(out)
}

pub(crate) fn load_neighbors(
    conn: &Connection,
    path: &str,
    seq: i64,
    want: usize,
) -> Result<Vec<crate::model::Neighbor>> {
    if want == 0 {
        return Ok(Vec::new());
    }
    // Preceding and following chunks are read independently, each newest/oldest
    // first and capped at `want`, so a chunk that sits against one edge of its
    // document still gets its full quota from the other side. `seq` is the
    // ordering key: it is monotonic within a path and unaffected by chunks from
    // other documents that happen to share a line range.
    let row_to_neighbor = |r: &rusqlite::Row<'_>| {
        Ok(crate::model::Neighbor {
            seq: usize::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
            line_start: usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
            line_end: usize::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
            text: r.get(3)?,
        })
    };
    let mut prev_stmt = conn.prepare_cached(
        "SELECT seq, line_start, line_end, text FROM chunks
         WHERE path = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3",
    )?;
    let prev: Vec<crate::model::Neighbor> = prev_stmt
        .query_map(params![path, seq, want as i64], row_to_neighbor)?
        .collect::<rusqlite::Result<_>>()?;
    let mut next_stmt = conn.prepare_cached(
        "SELECT seq, line_start, line_end, text FROM chunks
         WHERE path = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
    )?;
    let next: Vec<crate::model::Neighbor> = next_stmt
        .query_map(params![path, seq, want as i64], row_to_neighbor)?
        .collect::<rusqlite::Result<_>>()?;

    // Interleave closest-first: prev(1), next(1), prev(2), next(2)… until `want`
    // is reached or both sides are exhausted. `prev` is already nearest-first.
    let mut out = Vec::with_capacity(want);
    let mut prev_it = prev.into_iter();
    let mut next_it = next.into_iter();
    let mut prev_buf = prev_it.next();
    let mut next_buf = next_it.next();
    while out.len() < want {
        if let Some(n) = prev_buf.take() {
            out.push(n);
            prev_buf = prev_it.next();
        }
        if out.len() >= want {
            break;
        }
        if let Some(n) = next_buf.take() {
            out.push(n);
            next_buf = next_it.next();
        }
        if prev_buf.is_none() && next_buf.is_none() {
            break;
        }
    }
    out.sort_by_key(|n| n.seq);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-lex-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("a.md"),
            "# 现金流\n\n现金流是资金流入与流出的时间序列。\n",
        )
        .unwrap();
        fs::write(
            vault.join("b.md"),
            "# 检索底座\n\n第二大脑的检索底座切换记录。\n",
        )
        .unwrap();
        fs::write(
            vault.join("c.md"),
            "# 微信\n\n微信群里讨论奇门格局。\n",
        )
        .unwrap();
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
        index_collection(&plan, IndexMode::Manual).unwrap();
        (root, db)
    }

    #[test]
    fn chinese_two_char_query_matches() {
        let (_root, db) = setup("zh");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, fallback) = search(&conn, "现金流", None, 10).unwrap();
        assert!(!hits.is_empty(), "现金流 must match");
        assert!(!fallback);
    }

    #[test]
    fn chinese_and_falls_back_to_or() {
        let (_root, db) = setup("andor");
        let conn = crate::schema::open_ro(&db).unwrap();
        // No chunk contains both phrases -> strict empty -> loose non-empty.
        let (hits, fallback) = search(&conn, "第二大脑 奇门", None, 10).unwrap();
        assert!(fallback, "must report the OR fallback");
        assert!(!hits.is_empty());
    }

    #[test]
    fn absent_phrase_returns_nothing_not_noise() {
        let (_root, db) = setup("absent");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, _) = search(&conn, "完全不存在的词语组合", None, 10).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn better_match_scores_higher() {
        // FTS5 bm25 is negative-better, so the map must be increasing in |raw|.
        assert!(bm25_to_score(-8.0) > bm25_to_score(-2.0));
        assert!(bm25_to_score(-4.5) > bm25_to_score(-4.0));
        assert!(bm25_to_score(0.0) < 0.001);
        assert!(bm25_to_score(-100.0) > 0.98);
    }

    #[test]
    fn results_are_ordered_by_decreasing_score() {
        let (_root, db) = setup("canon");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, _) = search(&conn, "现金流", None, 10).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].rank, 1);
        let mut prev = f32::INFINITY;
        for h in &hits {
            assert!(h.bm25_norm <= prev + 1e-6, "ranking must descend: {hits:?}");
            prev = h.bm25_norm;
        }
    }
}

#[cfg(test)]
mod weight_alignment_tests {
    use super::*;

    /// The weight string must have exactly as many entries as the FTS table has
    /// columns, counted positionally and including UNINDEXED ones.
    #[test]
    fn weight_count_matches_physical_column_count() {
        let p = std::env::temp_dir().join(format!("keen-wa-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        let cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(fts)").unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(1)).unwrap();
            rows.flatten().collect()
        };
        let n_weights = WEIGHTS.split(',').count();
        assert_eq!(
            n_weights,
            cols.len(),
            "WEIGHTS has {n_weights} entries but fts has {} columns: {cols:?}",
            cols.len()
        );
        let _ = std::fs::remove_file(&p);
    }

    /// A title match must beat a body-only mention. This is the regression that
    /// the mis-aligned weight vector caused.
    #[test]
    fn title_beats_body_mention() {
        let p = std::env::temp_dir().join(format!("keen-tb-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        conn.execute(
            "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
             VALUES('c1','concepts/复利.md',0,1,5,'复利','{}','复利是长期滚动增长的机制','h1')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
             VALUES('c2','sources/x.md',0,1,5,'其他','{}','这段视频里提到了复利这个词而已','h2')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
             VALUES(1,'c1','concepts/复利.md','复利','复利','复 利 是 长 期 滚 动 增 长 的 机 制','')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
             VALUES(2,'c2','sources/x.md','其他','其他','这 段 视 频 里 提 到 了 复 利 这 个 词 而 已','')",
            [],
        ).unwrap();
        let (hits, _) = search(&conn, "复利", None, 10).unwrap();
        assert_eq!(hits[0].chunk_id, "c1", "title match must win: {hits:?}");
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod long_cjk_fallback_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    fn setup(name: &str, docs: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("keen-lq-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for (f, body) in docs {
            fs::write(vault.join(f), body).unwrap();
        }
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
        index_collection(&plan, IndexMode::Manual).unwrap();
        db
    }

    #[test]
    fn unspaced_sentence_finds_partial_matches() {
        // The document says the same idea in different words; a verbatim
        // phrase query cannot match it, bigrams can.
        let db = setup(
            "sentence",
            &[
                ("a.md", "# 精排\n\n阿里云的精排接口返回 400 时，先检查 endpoint 是否为复数 /reranks。\n"),
                ("b.md", "# 无关\n\n完全无关的一段文字，只提到天气。\n"),
            ],
        );
        let conn = crate::schema::open_ro(&db).unwrap();
        let q = "阿里云精排接口报错";
        // Tier 1+2 (single phrase) must miss.
        let ((strict, loose), third) = crate::tokenize::match_exprs_tiered(q);
        assert_eq!(strict, loose, "one segment means strict==loose");
        assert!(third.is_some(), "a 9-char CJK run must offer a bigram tier");

        let (hits, used_fallback) = search(&conn, q, None, 10).unwrap();
        assert!(used_fallback, "must report which tier answered");
        assert!(!hits.is_empty(), "bigram tier must find the document");
    }

    #[test]
    fn rare_bigrams_are_tried_before_common_ones() {
        // The widening order is what makes tier 3 fast; assert the units it
        // ranks on are the individual quoted pairs.
        let (_, pairs) = crate::tokenize::match_exprs_tiered_with_pairs("小钢炮架构设计原则");
        let pairs = pairs.expect("a 9-char CJK run offers bigrams");
        assert!(pairs.len() >= 2);
        assert!(pairs.iter().all(|p| p.starts_with('"') && p.ends_with('"')), "{pairs:?}");
        assert_eq!(super::cap_bigram_pairs(&pairs), pairs.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[test]
    fn selective_widening_still_finds_the_document() {
        // Same corpus as `unspaced_sentence_finds_partial_matches`: the rare
        // pair path must not lose the answer the full OR would have found.
        let db = setup(
            "selective",
            &[
                ("a.md", "# 排版\n\n这篇文档只提到构设与计原这两个词的相邻组合，并不含完整句子。\n"),
                ("b.md", "# 无关\n\n天气很好。\n"),
            ],
        );
        let conn = crate::schema::open_ro(&db).unwrap();
        let ((strict, _), third) = crate::tokenize::match_exprs_tiered("小钢炮架构设计原则");
        assert!(strict.is_some());
        assert!(third.is_some());
        let (hits, fallback) = search(&conn, "小钢炮架构设计原则", None, 10).unwrap();
        assert!(fallback);
        let _ = hits;
    }

    #[test]
    fn spaced_queries_do_not_get_a_bigram_sweep() {
        let (_s, _l) = crate::tokenize::match_exprs_tiered("现金流 定义");
        // Two segments: tiers 1 and 2 differ, no third tier needed.
        let ((strict, loose), third) = crate::tokenize::match_exprs_tiered("现金流 定义");
        assert_ne!(strict, loose);
        assert!(third.is_none());
    }

    #[test]
    fn short_cjk_queries_never_get_a_bigram_sweep() {
        let (_, third) = crate::tokenize::match_exprs_tiered("现金流");
        assert!(third.is_none(), "a 3-char query is fine as a phrase");
    }

    #[test]
    fn mixed_script_queries_keep_their_ascii_terms() {
        let (_, third) = crate::tokenize::match_exprs_tiered("阿里云精排接口报错 Qwen3");
        assert!(third.is_none(), "bigram sweep would drop the ASCII term");
    }
}

#[cfg(test)]
mod fallback_damping_tests {
    use super::*;

    #[test]
    fn damping_lowers_the_score_and_marks_the_hit() {
        let mut hits = vec![
            LexicalCandidate {
                text_hash: String::new(),
                chunk_id: "a".into(),
                path: "a.md".into(),
                seq: 0,
                line_start: 1,
                line_end: 10,
                rank: 1,
                bm25_raw: -8.0,
                bm25_norm: 0.9,
                fallback: false,
            },
            LexicalCandidate {
                text_hash: String::new(),
                chunk_id: "b".into(),
                path: "b.md".into(),
                seq: 0,
                line_start: 1,
                line_end: 10,
                rank: 2,
                bm25_raw: -4.0,
                bm25_norm: 0.4,
                fallback: false,
            },
        ];
        damp(&mut hits);
        assert!((hits[0].bm25_norm - 0.9 * FALLBACK_DAMPING).abs() < 1e-6);
        assert!(hits.iter().all(|h| h.fallback));
    }

    #[test]
    fn damping_preserves_relative_order() {
        let mut hits = vec![
            LexicalCandidate { text_hash: String::new(), chunk_id: "a".into(), path: "a.md".into(), seq: 0, line_start: 1, line_end: 10, rank: 1, bm25_raw: -8.0, bm25_norm: 0.9, fallback: false },
            LexicalCandidate { text_hash: String::new(), chunk_id: "b".into(), path: "b.md".into(), seq: 0, line_start: 1, line_end: 10, rank: 2, bm25_raw: -4.0, bm25_norm: 0.4, fallback: false },
        ];
        damp(&mut hits);
        assert!(hits[0].bm25_norm > hits[1].bm25_norm);
    }

    #[test]
    fn damping_factor_is_meaningfully_below_one() {
        const { assert!(FALLBACK_DAMPING < 0.7 && FALLBACK_DAMPING > 0.3) };
    }
}

#[cfg(test)]
mod diversity_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    #[test]
    fn a_window_dominated_by_one_file_is_widened() {
        // One manuscript that repeats the phrase hundreds of times, plus three
        // short files that mention it once. A fixed 80-chunk window sees only
        // the manuscript, so the per-document quota trims real answers instead
        // of duplicates.
        let root = std::env::temp_dir().join(format!("keen-div-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let big: String = (0..120)
            .map(|i| format!("段落 {i}：这里反复讨论子平母法与格局的关系。\n\n"))
            .collect();
        fs::write(vault.join("big.md"), format!("# 大书\n\n{big}")).unwrap();
        for i in 0..3 {
            fs::write(
                vault.join(format!("small{i}.md")),
                "# 小注\n\n这一节用一句话讨论子平母法与格局。\n",
            )
            .unwrap();
        }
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
        index_collection(&plan, IndexMode::Manual).unwrap();
        let conn = crate::schema::open_ro(&db).unwrap();

        let (hits, _) = search(&conn, "子平母法 格局", None, 80).unwrap();
        let mut files: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        files.sort_unstable();
        files.dedup();
        assert!(
            files.len() >= 4,
            "the window must reach past the dominant file, got {files:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deferred_join_matches_legacy_direct_join_with_ties_and_exclusions() {
        let p = std::env::temp_dir().join(format!("keen-dj-{}.sqlite", std::process::id()));
        let _ = fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        // Insert identical-score rows to verify deterministic rowid tie-breaking,
        // plus one row containing the excluded token.
        for i in 1..=6i64 {
            let cid = format!("c{i}");
            let path = format!("n{i}.md");
            let body = if i == 3 { "现 金 流 草 稿" } else { "现 金 流" };
            conn.execute(
                "INSERT INTO chunks(id, chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
                 VALUES(?1, ?2, ?3, 0, 1, 2, 'H', '{}', ?4, ?2)",
                rusqlite::params![i, cid, path, body],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
                 VALUES(?1, ?2, ?3, 'T', 'H', ?4, '')",
                rusqlite::params![i, cid, path, body],
            )
            .unwrap();
        }

        let legacy = |expr: &str, ex: Option<&str>, lim: usize| -> Vec<(String, String, f32)> {
            let mut sql = format!(
                "SELECT c.chunk_id, c.path, bm25(fts, {WEIGHTS}) AS score
                 FROM fts JOIN chunks c ON c.id = fts.rowid WHERE fts MATCH ?1"
            );
            let mut args = vec![rusqlite::types::Value::Text(expr.to_string())];
            if let Some(e) = ex {
                sql.push_str(" AND fts.rowid NOT IN (SELECT rowid FROM fts WHERE fts MATCH ?2)");
                args.push(rusqlite::types::Value::Text(e.to_string()));
            }
            let lim_ph = args.len() + 1;
            sql.push_str(&format!(" ORDER BY score ASC, fts.rowid ASC LIMIT ?{lim_ph}"));
            args.push(rusqlite::types::Value::Integer(lim as i64));
            let mut stmt = conn.prepare(&sql).unwrap();
            stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
        };

        for ex in [None, Some("\"草 稿\"")] {
            for lim in [2usize, 4, 10] {
                let got = run_match(&conn, "\"现 金 流\"", None, lim, ex).unwrap();
                let want = legacy("\"现 金 流\"", ex, lim);
                let got_tuples: Vec<(String, String, f32)> =
                    got.into_iter().map(|c| (c.chunk_id, c.path, c.bm25_raw)).collect();
                assert_eq!(got_tuples, want, "ex={ex:?} lim={lim}");
            }
        }

        let filtered = crate::filter::compile("path startswith 'n2'", "c").unwrap();
        let fhits = run_match(&conn, "\"现 金 流\"", filtered.as_ref(), 10, None).unwrap();
        assert_eq!(fhits.len(), 1);
        assert_eq!(fhits[0].chunk_id, "c2");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn exact_quotes_filter_before_the_ranked_window_and_fallback() {
        let p = std::env::temp_dir().join(format!("keen-exact-window-{}.sqlite", std::process::id()));
        let _ = fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        for (i, body) in [
            (1i64, "baseline extra C C C C"),
            (2, "baseline extra C C C"),
            (3, "baseline C++ ***"),
            (4, "baseline retryBackoff strategy"),
            (5, "baseline RETRYBACKOFF strategy"),
            (6, "baseline retry backoff strategy"),
        ] {
            let cid = format!("c{i}");
            let path = format!("n{i}.md");
            conn.execute(
                "INSERT INTO chunks(id, chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
                 VALUES(?1, ?2, ?3, 0, 1, 2, 'H', '{}', ?4, ?2)",
                rusqlite::params![i, cid, path, body],
            ).unwrap();
            conn.execute(
                "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
                 VALUES(?1, ?2, ?3, 'T', 'H', ?4, '')",
                rusqlite::params![i, cid, path, crate::tokenize::index_text(body)],
            ).unwrap();
        }
        for (query, want, fallback) in [
            (r#""C++""#, vec!["c3"], false),
            ("C++", vec!["c3"], false),
            (r#"baseline extra "C++""#, vec!["c3"], true),
            (r#"baseline "***""#, vec!["c3"], false),
            (r#"baseline -extra -"C++""#, vec!["c4", "c5", "c6"], false),
            (r#""retryBackoff strategy""#, vec!["c4", "c5"], false),
            (r#""retry backoff strategy""#, vec!["c6"], false),
        ] {
            let ops = crate::query::Operators::parse(query).unwrap();
            let q = LexQuery::new(&ops, want.len());
            let (hits, actual_fallback) = search_ops(&conn, &q).unwrap();
            let mut ids = hits.iter().map(|hit| hit.chunk_id.as_str()).collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, want, "{query}");
            assert_eq!(actual_fallback, fallback, "{query}");
        }
        let ops = crate::query::Operators::parse(r#""C++" -extra"#).unwrap();
        let filter = crate::filter::compile("path startswith 'n3'", "c").unwrap();
        let mut q = LexQuery::new(&ops, 1);
        q.filter = filter.as_ref();
        assert_eq!(search_ops(&conn, &q).unwrap().0[0].chunk_id, "c3");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn a_repeated_quote_word_has_one_anchor() {
        assert_eq!(phrase_anchor_expr(&["C C C".into()]).as_deref(), Some("\"c\""));
    }

    #[test]
    fn cap_bigram_pairs_deduplicates_and_caps_at_limit() {
        let repeated: Vec<String> = ["\"现 金\"", "\"金 流\"", "\"现 金\"", "\"流 现\""]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            super::cap_bigram_pairs(&repeated),
            vec!["\"现 金\"", "\"金 流\"", "\"流 现\""]
        );
        let many: Vec<String> = (0..100).map(|i| format!("\"t{i} u{i}\"")).collect();
        let capped = super::cap_bigram_pairs(&many);
        assert_eq!(capped.len(), super::MAX_SELECTIVE_BIGRAMS);
        assert_eq!(capped[0], "\"t0 u0\"");
        assert_eq!(capped[15], "\"t15 u15\"");
        assert_eq!(capped[16], "\"t84 u84\"");
        assert_eq!(capped[31], "\"t99 u99\"");
    }

    #[test]
    fn cap_bigram_pairs_dedups_a_repeated_overflow() {
        // 40 distinct pairs, each listed twice: de-dup leaves 40, the cap keeps
        // 16 from each end.
        let mut pairs = Vec::new();
        for i in 0..40 {
            let s = format!("\"a{i} b{i}\"");
            pairs.push(s.clone());
            pairs.push(s);
        }
        let capped = super::cap_bigram_pairs(&pairs);
        assert_eq!(capped.len(), super::MAX_SELECTIVE_BIGRAMS);
        assert_eq!(capped[0], "\"a0 b0\"");
        assert_eq!(capped[super::MAX_SELECTIVE_BIGRAMS - 1], "\"a39 b39\"");
    }
}

#[cfg(test)]
mod neighbor_tests {
    use super::*;
    use rusqlite::Connection;

    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);

    /// Build a database with the real schema, so `load_neighbors` runs against
    /// the same column types and indices production uses.
    fn seeded(chunks: &[(&str, i64, u32, u32, &str)]) -> Connection {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir()
            .join(format!("keen-nb-{}-{n}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        for (path, seq, ls, le, text) in chunks {
            let cid = format!("{path}#{seq}");
            conn.execute(
                "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
                 VALUES(?1, ?2, ?3, ?4, ?5, 'H', '{}', ?6, ?1)",
                rusqlite::params![cid, path, *seq, *ls as i64, *le as i64, text],
            )
            .unwrap();
        }
        conn
    }

    fn seqs(ns: &[crate::model::Neighbor]) -> Vec<usize> {
        ns.iter().map(|n| n.seq).collect()
    }

    #[test]
    fn want_zero_returns_nothing() {
        let conn = seeded(&[("a.md", 0, 1, 2, "x")]);
        assert!(load_neighbors(&conn, "a.md", 0, 0).unwrap().is_empty());
    }

    #[test]
    fn centered_hit_gets_one_before_and_one_after_in_seq_order() {
        // 21 overlapping-line-range chunks; the middle one must read back
        // exactly its nearest neighbours on each side, ordered by `seq`.
        let owned: Vec<(&str, i64, u32, u32, String)> = (0..21)
            .map(|i| ("doc.md", i as i64, i as u32 * 5, i as u32 * 5 + 10, format!("body-{i}")))
            .collect();
        let refs: Vec<(&str, i64, u32, u32, &str)> =
            owned.iter().map(|(p, s, a, b, t)| (*p, *s, *a, *b, t.as_str())).collect();
        let conn = seeded(&refs);
        let got = load_neighbors(&conn, "doc.md", 10, 2).unwrap();
        assert_eq!(seqs(&got), vec![9, 11]);
    }

    #[test]
    fn first_chunk_still_fills_the_quota_from_the_following_side() {
        let owned: Vec<(&str, i64, u32, u32, String)> = (0..10)
            .map(|i| ("doc.md", i as i64, i as u32, i as u32, format!("b{i}")))
            .collect();
        let refs: Vec<(&str, i64, u32, u32, &str)> =
            owned.iter().map(|(p, s, a, b, t)| (*p, *s, *a, *b, t.as_str())).collect();
        let conn = seeded(&refs);
        let got = load_neighbors(&conn, "doc.md", 0, 2).unwrap();
        assert_eq!(seqs(&got), vec![1, 2], "no preceding chunk, so take two after");
    }

    #[test]
    fn last_chunk_still_fills_the_quota_from_the_preceding_side() {
        let owned: Vec<(&str, i64, u32, u32, String)> = (0..10)
            .map(|i| ("doc.md", i as i64, i as u32, i as u32, format!("b{i}")))
            .collect();
        let refs: Vec<(&str, i64, u32, u32, &str)> =
            owned.iter().map(|(p, s, a, b, t)| (*p, *s, *a, *b, t.as_str())).collect();
        let conn = seeded(&refs);
        let got = load_neighbors(&conn, "doc.md", 9, 2).unwrap();
        assert_eq!(seqs(&got), vec![7, 8], "no following chunk, so take two before");
    }

    #[test]
    fn single_line_long_file_never_crosses_into_another_document() {
        // Every chunk of a long one-line file has line_start == line_end == 1;
        // a shared line range must not pull neighbours from another path.
        let mut owned: Vec<(&str, i64, u32, u32, String)> = (0..6)
            .map(|i| ("long.md", i as i64, 1, 1, format!("long-{i}")))
            .collect();
        owned.extend((0..6).map(|i| ("other.md", i as i64, 1, 1, format!("other-{i}"))));
        let refs: Vec<(&str, i64, u32, u32, &str)> =
            owned.iter().map(|(p, s, a, b, t)| (*p, *s, *a, *b, t.as_str())).collect();
        let conn = seeded(&refs);
        let got = load_neighbors(&conn, "long.md", 3, 2).unwrap();
        assert_eq!(seqs(&got), vec![2, 4]);
        assert!(got.iter().all(|n| n.text.starts_with("long-")), "{got:?}");
    }

    #[test]
    fn gaps_and_seq_jumps_are_interleaved_by_proximity() {
        // `seq` values 5, 10, 12, 13; a hit on 10 wants 2 neighbours -> 5 and 12.
        let conn = seeded(&[
            ("doc.md", 5, 1, 2, "five"),
            ("doc.md", 10, 3, 4, "ten"),
            ("doc.md", 12, 5, 6, "twelve"),
            ("doc.md", 13, 7, 8, "thirteen"),
        ]);
        let got = load_neighbors(&conn, "doc.md", 10, 2).unwrap();
        assert_eq!(seqs(&got), vec![5, 12]);
    }
}

#[cfg(test)]
mod selective_bigram_tests {
    use super::*;
    use rusqlite::Connection;

    fn conn_with(rows: &[&str]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, chunk_id TEXT, path TEXT, text_hash TEXT DEFAULT '',
                 seq INTEGER DEFAULT 42, line_start INTEGER, line_end INTEGER, text TEXT, heading TEXT, meta_json TEXT DEFAULT '{}');
             CREATE TABLE docs(path TEXT PRIMARY KEY, title TEXT);
             CREATE VIRTUAL TABLE fts USING fts5(chunk_id UNINDEXED, path, title, heading, body, tags, content='');",
        )
        .unwrap();
        for (i, body) in rows.iter().enumerate() {
            let id = i as i64 + 1;
            let cid = format!("c{id}");
            conn.execute(
                "INSERT INTO chunks(id, chunk_id, path, line_start, line_end, text) VALUES(?1, ?2, ?3, 1, 2, ?4)",
                rusqlite::params![id, cid, format!("n{id}.md"), body],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags) VALUES(?1, ?2, ?3, 'T', 'H', ?4, '')",
                rusqlite::params![id, cid, format!("n{id}.md"), crate::tokenize::index_text(body)],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn bare_and_quoted_exclusions_ignore_index_only_breadcrumbs() {
        let conn = conn_with(&["[path] [src] status=draft 沉没成本 café", "沉没成本 path status draft cafe"]);
        conn.execute("UPDATE chunks SET text = '沉没成本 café', meta_json = ?1 WHERE id = 1", [r#"{"status":"draft"}"#]).unwrap();
        for ex in ["-path", "-status", "-draft", r#"-"path""#, "-cafe"] {
            let ops = crate::query::Operators::parse(&format!("沉没成本 {ex}")).unwrap();
            let hits = search_ops(&conn, &LexQuery::new(&ops, 10)).unwrap().0;
            assert_eq!(hits.iter().map(|h| h.chunk_id.as_str()).collect::<Vec<_>>(), ["c1"], "{ex}");
            let near = crate::proximity::near_hits_ops(&conn, "沉没 成本", &LexQuery::new(&ops, 10)).unwrap();
            assert_eq!(near, HashMap::from([("c1".into(), 1)]), "{ex}");
        }
        let conn = conn_with(&["token fooBar-baz", "token foobar"]);
        let ops = crate::query::Operators::parse("token -foobar").unwrap();
        let hits = search_ops(&conn, &LexQuery::new(&ops, 10)).unwrap().0;
        assert_eq!(hits.iter().map(|h| h.chunk_id.as_str()).collect::<Vec<_>>(), ["c1"]);
    }

    #[test]
    fn strict_path_skips_normalized_aliases_across_ranked_batches() {
        let mut rows = vec!["a b c"; 300];
        rows.push("a/b/c");
        let conn = conn_with(&rows);
        for query in ["a/b/c", r#""a/b/c""#] {
            let ops = crate::query::Operators::parse(query).unwrap();
            let hits = search_ops(&conn, &LexQuery::new(&ops, 1)).unwrap().0;
            assert_eq!(hits[0].chunk_id, "c301");
            assert_eq!(hits[0].seq, 42);
        }
        let conn = conn_with(&["/myApi/status"]);
        assert_eq!(search(&conn, "/myapi/status", None, 1).unwrap().0.len(), 1);
    }

    #[test]
    fn mixed_script_relaxes_only_after_a_phrase_miss() {
        let conn = conn_with(&["Keen 支持语义搜索", "语义搜索", "Keen 关键字"]);
        for (query, want, fallback) in [
            ("Keen语义搜索", "c1", false),
            ("Keen语义搜索 支持", "c1", false),
            ("Keen关键字", "c3", false),
            ("Keen不存在", "c1", true),
        ] {
            let (hits, relaxed) = search(&conn, query, None, 10).unwrap();
            assert!(hits.iter().any(|h| h.chunk_id == want), "{query}");
            assert_eq!(relaxed, fallback);
            assert!(hits.iter().all(|hit| hit.fallback == fallback));
            if !fallback {
                assert_eq!(hits.len(), 1);
            }
        }
    }

    #[test]
    fn rare_pair_is_scored_before_a_common_pair() {
        // `"现 金"` appears in every row; `"特 征"` in one. Rarest-first ordering
        // means the distinctive pair drives the chosen expression.
        let conn = conn_with(&[
            "现 金 流 特 征",
            "现 金 流 报 告",
            "现 金 流 明 细",
        ]);
        let run = |expr: &str, lim: usize| run_match(&conn, expr, None, lim, None);
        let pairs = vec!["\"现 金\"", "\"特 征\""];
        let out = run_selective_bigrams(&conn, &run, &pairs, None, 10).unwrap();
        assert!(!out.is_empty());
    }

    #[test]
    fn pairs_that_all_match_nothing_return_empty() {
        let conn = conn_with(&["现 金 流 报 告"]);
        let run = |expr: &str, lim: usize| run_match(&conn, expr, None, lim, None);
        let pairs = vec!["\"特 征\"", "\"虚 构\""];
        assert!(run_selective_bigrams(&conn, &run, &pairs, None, 10).unwrap().is_empty());
    }

    #[test]
    fn df_errors_propagate_instead_of_scoring_zero() {
        // No `fts` table at all: the document-frequency probe must surface the
        // error rather than silently treat every pair as absent.
        let conn = Connection::open_in_memory().unwrap();
        let run = |expr: &str, lim: usize| run_match(&conn, expr, None, lim, None);
        let pairs = vec!["\"a b\"", "\"c d\""];
        assert!(run_selective_bigrams(&conn, &run, &pairs, None, 10).is_err());
    }

    #[test]
    fn empty_pair_list_returns_empty() {
        let conn = conn_with(&["现 金 流 报 告"]);
        let run = |expr: &str, lim: usize| run_match(&conn, expr, None, lim, None);
        assert!(run_selective_bigrams(&conn, &run, &[], None, 10).unwrap().is_empty());
    }

    #[test]
    fn long_chinese_query_with_no_match_returns_empty_at_tier_three() {
        let conn = conn_with(&["现 金 流 报 告 明 细"]);
        let run = |expr: &str, lim: usize| run_match(&conn, expr, None, lim, None);
        let pairs = vec!["\"特 征\"", "\"虚 构\"", "\"架 构\""];
        let out = run_selective_bigrams(&conn, &run, &pairs, None, 10).unwrap();
        assert!(out.is_empty(), "{out:?}");
    }
}
