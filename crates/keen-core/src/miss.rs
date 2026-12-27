//! Miss analysis: explain why `search` does or does not return one file.
//!
//! Check index presence and metadata before spending a model request. The
//! configured search then reports the target's progress at each decision. Only
//! an exclusion can need a second local recall, using the same query vector.

use crate::config::Config;
use crate::filter::{self, CompiledFilter};
use crate::model::Hit;
use crate::query::Operators;
use crate::schema;
use crate::search::{extract_tags, operator_fields, Engine, SearchRequest};
use crate::tokenize::TokenizeOptions;
use anyhow::{Context, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct StageReport {
    pub stage: String,
    pub survived: bool,
    /// Score at this stage, when the stage assigns one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    /// Rank among the candidates that reached this stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MissReport {
    pub ok: bool,
    pub query: String,
    pub target: String,
    pub found: bool,
    /// The first stage where the target disappeared.
    pub dropped_at: Option<String>,
    pub stages: Vec<StageReport>,
    pub notes: Vec<String>,
}

pub struct MissRequest<'a> {
    pub query: &'a str,
    pub target_path: &'a str,
    pub collections: Vec<String>,
    pub filter: Option<String>,
}

/// Run the trace. A miss is an answer, not an error; errors are reserved for
/// requests search itself would reject (unknown collection, invalid filter)
/// and for a filter that fails to evaluate.
pub fn analyze(cfg: &Config, index_dir: &Path, req: &MissRequest<'_>) -> Result<MissReport> {
    let engine = Engine::new(cfg, index_dir.to_path_buf());
    let names = engine.resolve_collections(&req.collections)?;
    let compiled = filter::compile(req.filter.as_deref().unwrap_or(""), "c")?;
    let real_sw = crate::switches::Switches::resolve(cfg, None, crate::switches::Mode::Hybrid);
    // Diagnose and validate operators only when the real search interprets them.
    let ops = real_sw.query_operators.then(|| Operators::parse(req.query)).transpose()?;
    if let Some(ops) = &ops {
        ops.ensure_quote_anchor()?;
    }
    let mut t = Trace::new(req);
    let target = req.target_path;

    // Index presence. A collection that cannot be read is named in the notes
    // and skipped, as search skips it; it does not abort the analysis.
    let (mut indexed, mut matching) = (0_i64, 0_i64);
    for name in &names {
        let db = engine.db_path(name);
        if !db.exists() {
            t.notes.push(format!("collection_not_built:{name}"));
            continue;
        }
        let opened = schema::open_ro(&db).and_then(|conn| {
            conn.execute_batch("BEGIN DEFERRED")?;
            let n = conn.query_row("SELECT COUNT(*) FROM chunks WHERE path = ?1", [target], |r| r.get::<_, i64>(0))?;
            Ok((conn, n))
        });
        let (conn, n) = match opened {
            Ok(pair) => pair,
            Err(err) => {
                t.notes.push(format!("collection_unavailable:{name}: {err:#}"));
                continue;
            }
        };
        if n == 0 { continue; }
        indexed += n;
        t.homes.push(name.clone());
        if let (Some(f), Some(expr)) = (&compiled, req.filter.as_deref()) {
            matching += count_filter_matches(&conn, target, f)
                .with_context(|| format!("evaluate filter `{expr}` in collection `{name}`"))?;
        }
    }
    if t.homes.is_empty() {
        let searched = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
        t.drop_at("index_presence", None, format!(
            "`{target}` has no chunks in the searched collections ({searched}). Check the vault-relative \
             path and the collection's include and exclude prefixes."
        ));
        return Ok(t.finish());
    }
    t.push(
        "index_presence",
        true,
        None,
        None,
        format!("`{target}` is indexed as {indexed} chunk(s) in {}.", t.homes.join(", ")),
    );

    // Metadata filter, evaluated with the same compiled fragment both arms use.
    if let (Some(_), Some(expr)) = (&compiled, req.filter.as_deref()) {
        if matching == 0 {
            t.drop_at("metadata_filter", None, format!(
                "None of the file's {indexed} indexed chunk(s) match filter `{expr}`, so both candidate arms skip it."
            ));
            return Ok(t.finish());
        }
        t.push(
            "metadata_filter",
            true,
            None,
            None,
            format!("{matching} of the file's {indexed} indexed chunk(s) match filter `{expr}`."),
        );
    } else {
        t.push(
            "metadata_filter",
            true,
            None,
            None,
            "No filter was given, so every indexed chunk is eligible.".into(),
        );
    }
    let request = SearchRequest {
        query: req.query,
        collections: names,
        limit: cfg.search.limit,
        min_score: cfg.search.min_score,
        filter: req.filter.clone(),
        context_chunks: 0,
        rerank: None,
        explain: false,
        lex_hints: Vec::new(),
        mode: crate::switches::Mode::Hybrid,
        mode_explicit: false,
        view: crate::model::SearchView::Hits,
        full_blood: None,
    };
    let result = engine.search_for_miss(&request, ops.as_ref(), &mut t)?;
    for note in result.notes {
        if !t.notes.contains(&note) {
            t.notes.push(note);
        }
    }
    if let Some((rank, score)) = t.locate(&result.hits) {
        t.dropped_at = None;
        t.push("final", true, Some(score), Some(rank), format!(
            "Search returns the file at #{rank} of {} with score {score:?}.", result.hits.len()
        ));
    } else if t.dropped_at.is_none() {
        t.drop_at("rrf_fusion", None, "Neither arm returned a chunk of this file.".into());
    }
    Ok(t.finish())
}

/// Only miss analysis constructs a trace. Keep the target's evidence, never a
/// second copy of the candidate set. A file survives if any of its chunks does.
#[derive(Clone)]
pub(crate) struct Trace {
    query: String,
    pub target: String,
    pub homes: Vec<String>,
    stages: Vec<StageReport>,
    notes: Vec<String>,
    pub dropped_at: Option<&'static str>,
}

impl Trace {
    pub(crate) fn new(req: &MissRequest<'_>) -> Self {
        Self {
            query: req.query.to_string(),
            target: req.target_path.to_string(),
            homes: Vec::new(),
            stages: Vec::new(),
            notes: Vec::new(),
            dropped_at: None,
        }
    }

    fn push(&mut self, stage: &str, survived: bool, score: Option<f32>, rank: Option<usize>, detail: String) {
        self.stages.push(StageReport { stage: stage.into(), survived, score, rank, detail });
    }

    fn finish(self) -> MissReport {
        MissReport {
            ok: true,
            query: self.query,
            target: self.target,
            found: self.dropped_at.is_none(),
            dropped_at: self.dropped_at.map(String::from),
            stages: self.stages,
            notes: self.notes,
        }
    }

    fn locate(&self, hits: &[Hit]) -> Option<(usize, f32)> {
        hits.iter().enumerate().find(|(_, h)| h.path == self.target).map(|(i, h)| (i + 1, h.score))
    }

    fn drop_at(&mut self, stage: &'static str, score: Option<f32>, detail: String) {
        self.push(stage, false, score, None, detail);
        self.dropped_at = Some(stage);
    }

    pub fn excluded(&mut self, syntax: String) {
        self.drop_at("query_exclusion", None, format!(
            "Exclusion `{syntax}` matches a chunk of this file recalled with exclusions removed."
        ));
    }

    pub fn candidates(
        &mut self,
        keyword: Option<(usize, f32)>,
        vector: Option<(usize, f32)>,
        any_keyword: bool,
        any_vector: bool,
        vectors_enabled: bool,
    ) {
        for (stage, arm, best, any) in [
            ("bm25_candidates", "BM25F", keyword, any_keyword),
            ("vector_candidates", "Vector", vector, any_vector),
        ] {
            let detail = match best {
                Some((rank, score)) => format!("{arm} recalled the file at rank {rank} with score {score:?}."),
                None if any => format!("{arm} returned candidates, but none from this file."),
                None if stage == "vector_candidates" && !vectors_enabled => "Vector search is off for this query.".into(),
                None => format!("{arm} returned no candidates for this query."),
            };
            self.push(stage, best.is_some(), best.map(|(_, s)| s), best.map(|(r, _)| r), detail);
        }
        if keyword.is_none() && vector.is_none() {
            self.drop_at("rrf_fusion", None, "Neither arm returned a chunk of this file.".into());
        }
    }

    pub fn fused(&mut self, hits: &[Hit]) {
        if let Some((rank, score)) = self.locate(hits) {
            self.push("rrf_fusion", true, Some(score), Some(rank), format!(
                "The file's best chunk ranked #{rank} of {} before reranking, with score {score:?}.", hits.len()
            ));
        }
    }

    pub fn suppressed(&mut self, score: Option<f32>, reason: String) {
        self.drop_at("off_topic_suppression", score, reason);
    }

    pub fn ungrounded(&mut self, best: Option<f32>, floor: f32, rerank_enabled: bool) {
        let reason = match best {
            Some(s) => format!("The top rerank score {s:?} was below {floor:?}."),
            None if !rerank_enabled => "Reranking is off or unavailable. Enable a reranker to verify matches, \
                or set off_topic_lexical_grounding=false in [search] to accept unverified matches \
                at the risk of false positives.".into(),
            None => "Rerank verification failed or was skipped. See the search notes.".into(),
        };
        self.suppressed(best, format!("No keyword matches. Search suppressed all vector candidates. {reason}"));
    }

    pub fn best_rerank(&self, hits: &[Hit]) -> Option<f32> {
        hits.iter().filter(|h| h.path == self.target)
            .filter_map(|h| h.score_breakdown.as_ref())
            .filter(|bd| bd.rerank_applied)
            .map(|bd| bd.rerank)
            .reduce(f32::max)
    }

    pub fn scored(&mut self, hits: &[Hit], floor: f32, judged: Option<f32>, vector_floor: f32) {
        if let Some((rank, score)) = self.locate(hits) {
            let passed = score >= floor;
            let verdict = if passed { "clears" } else { "is below" };
            self.push("relevance_floor", passed, Some(score), Some(rank), format!(
                "Its best eligible score {score:?} {verdict} min_score {floor:?}."
            ));
            if !passed { self.dropped_at = Some("relevance_floor"); }
        } else if let Some(score) = judged {
            self.drop_at("vector_verification", Some(score), format!(
                "The vector-only batch passed, but this file's best rerank score {score:?} was below {vector_floor:?}."
            ));
        } else {
            self.drop_at("rerank_window", None,
                "No chunk of this file entered the rerank window. Search kept only reranked passages.".into());
        }
    }

    pub fn filtered(&mut self, hits: &[Hit]) {
        if self.locate(hits).is_none() {
            self.drop_at("prune_or_limit", None,
                "No chunk of this file remained after duplicate filtering and per-document quotas.".into());
        }
    }

    pub fn selected(&mut self, hits: &[Hit], limit: usize) {
        if let Some((rank, score)) = self.locate(hits) {
            self.push("prune_or_limit", true, Some(score), Some(rank),
                format!("Search kept the file at #{rank} of {} before AutoCut.", hits.len()));
        } else {
            self.drop_at("prune_or_limit", None, format!(
                "The file survived filtering but was not selected among the top {limit} results."
            ));
        }
    }

    pub fn autocut(&mut self, hits: &[Hit], dropped: usize) {
        if self.locate(hits).is_none() {
            let score = self.stages.last().and_then(|s| s.score);
            self.drop_at("autocut", score, format!(
                "AutoCut removed {dropped} hit(s) below the score cliff, including this file."
            ));
        }
    }
}

/// Both recall arms verify exclusions on the same original fields.
pub(crate) fn matching_exclusion(
    conn: &Connection,
    chunk_id: &str,
    ops: &Operators,
    tok_opts: TokenizeOptions,
) -> Result<Option<String>> {
    let fields = conn.query_row(
        "SELECT c.path, COALESCE(d.title, ''), COALESCE(c.heading, ''), c.text, c.meta_json
         FROM chunks c LEFT JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
        [chunk_id],
        |r| Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]),
    ).optional()?;
    let Some([path, title, heading, text, meta_json]) = fields else { return Ok(None) };
    let tags = extract_tags(&meta_json);
    let fields = operator_fields([&path, &title, &heading, &text], &tags);
    for term in &ops.excluded {
        let only = Operators { excluded: vec![term.clone()], ..Operators::default() };
        if !only.accepts_fields(&fields, tok_opts) {
            return Ok(Some(format!("-{term}")));
        }
    }
    for phrase in &ops.excluded_phrases {
        let only = Operators { excluded_phrases: vec![phrase.clone()], ..Operators::default() };
        if !only.accepts_fields(&fields, tok_opts) {
            return Ok(Some(format!("-\"{phrase}\"")));
        }
    }
    Ok(None)
}

/// Chunks of `path` the filter admits. The statement binds the path as `?1`,
/// so the fragment's placeholders are shifted past it.
fn count_filter_matches(conn: &Connection, path: &str, f: &CompiledFilter) -> Result<i64> {
    let sql = format!("SELECT COUNT(*) FROM chunks c WHERE c.path = ?1 AND ({})", f.sql_at(1));
    let mut args: Vec<Value> = vec![Value::Text(path.to_string())];
    args.extend(f.args.iter().cloned());
    let n = conn.query_row(&sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;
    use std::path::PathBuf;

    const QUERY: &str = "现金流";
    const MATCHING: &[&str] = &["a.md", "m1.md", "m2.md", "m3.md", "m4.md"];

    /// A vault where five notes contain the query term and `b.md` does not,
    /// indexed offline as collection `wiki`. Returns (root, index_dir, vault).
    fn build(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-miss-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("a.md"),
            "---\nstatus: stable\ntags: [internal-draft, café]\n---\n# 现金流\n\n现金流是资金流入与流出的时间序列。\n",
        )
        .unwrap();
        fs::write(vault.join("b.md"), "# 检索底座\n\n第二大脑的检索底座切换记录。\n").unwrap();
        for i in 1..=4 {
            fs::write(
                vault.join(format!("m{i}.md")),
                format!("# 月度记录 {i}\n\n第{i}个月的现金流记录，包含收入与支出。\n"),
            )
            .unwrap();
        }
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/wiki.sqlite");
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        }, IndexMode::Manual)
        .unwrap();
        (root, idx, vault)
    }

    fn config(vault: &std::path::Path, extra: &str) -> Config {
        toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "wiki"
path = {}
include_by_default = true
{extra}
"#,
            serde_json::json!(vault)
        ))
        .unwrap()
    }

    fn miss(cfg: &Config, idx: &Path, path: &str, filter: Option<&str>) -> Result<MissReport> {
        analyze(
            cfg,
            idx,
            &MissRequest {
                query: QUERY,
                target_path: path,
                collections: Vec::new(),
                filter: filter.map(String::from),
            },
        )
    }

    /// What a plain configured search returns, independently of `analyze`.
    fn search_returns(cfg: &Config, idx: &Path, path: &str, filter: Option<&str>) -> bool {
        let r = Engine::new(cfg, idx.to_path_buf())
            .search(&SearchRequest {
                query: QUERY,
                collections: Vec::new(),
                limit: cfg.search.limit,
                min_score: cfg.search.min_score,
                filter: filter.map(String::from),
                context_chunks: cfg.search.context_chunks,
                rerank: None,
                explain: false,
                lex_hints: Vec::new(),
                mode: Default::default(),
                mode_explicit: false,
                view: crate::model::SearchView::Hits,
                full_blood: None,
            })
            .unwrap();
        r.hits.iter().any(|h| h.path == path)
    }

    fn stage<'r>(r: &'r MissReport, name: &str) -> &'r StageReport {
        r.stages
            .iter()
            .find(|s| s.stage == name)
            .unwrap_or_else(|| panic!("no `{name}` stage in {r:#?}"))
    }

    #[test]
    fn found_agrees_with_search_for_every_file() {
        let (_root, idx, vault) = build("agree");
        let cfg = config(&vault, "");
        let r = miss(&cfg, &idx, "a.md", None).unwrap();
        assert!(r.found, "{r:#?}");
        assert_eq!(r.dropped_at, None);
        assert_eq!(r.stages.last().map(|s| s.stage.as_str()), Some("final"));
        assert!(stage(&r, "bm25_candidates").survived);
        assert!(!stage(&r, "vector_candidates").survived, "offline: no vector arm");

        for path in ["a.md", "b.md", "m1.md", "m2.md", "m3.md", "m4.md", "nope.md"] {
            let r = miss(&cfg, &idx, path, None).unwrap();
            assert_eq!(r.found, search_returns(&cfg, &idx, path, None), "{path}: {r:#?}");
            assert_eq!(r.found, r.dropped_at.is_none(), "{path}: {r:#?}");
        }

        let json = serde_json::to_value(&r).unwrap();
        for key in ["ok", "query", "target", "found", "dropped_at", "stages", "notes"] {
            assert!(json.get(key).is_some(), "missing `{key}` in {json}");
        }
    }

    #[test]
    fn unindexed_path_is_dropped_at_index_presence() {
        let (_root, idx, vault) = build("absent");
        let cfg = config(&vault, "");
        let r = miss(&cfg, &idx, "nope.md", None).unwrap();
        assert!(!r.found);
        assert_eq!(r.dropped_at.as_deref(), Some("index_presence"));
        assert_eq!(r.stages.len(), 1);
    }

    #[test]
    fn filter_verdicts_use_the_real_filter() {
        let (_root, idx, vault) = build("filter");
        let cfg = config(&vault, "");

        // A frontmatter filter used to read its argument from `?1` (the path)
        // and fail; an excluded note is a verdict, not an error.
        let r = miss(&cfg, &idx, "a.md", Some("status == 'draft'")).unwrap();
        assert_eq!(r.dropped_at.as_deref(), Some("metadata_filter"), "{r:#?}");
        assert!(!search_returns(&cfg, &idx, "a.md", Some("status == 'draft'")));

        let r = miss(&cfg, &idx, "a.md", Some("status == 'stable'")).unwrap();
        assert!(stage(&r, "metadata_filter").survived, "{r:#?}");
        assert!(r.found, "{r:#?}");
        assert!(search_returns(&cfg, &idx, "a.md", Some("status == 'stable'")));

        let r = miss(&cfg, &idx, "m1.md", Some("path startswith 'a'")).unwrap();
        assert_eq!(r.dropped_at.as_deref(), Some("metadata_filter"), "{r:#?}");

        assert!(miss(&cfg, &idx, "a.md", Some("(status == 'x'")).is_err(), "invalid filter must fail");
    }

    #[test]
    fn note_without_the_term_is_dropped_before_fusion() {
        let (_root, idx, vault) = build("noterm");
        let cfg = config(&vault, "");
        let r = miss(&cfg, &idx, "b.md", None).unwrap();
        assert!(!r.found);
        assert_eq!(r.dropped_at.as_deref(), Some("rrf_fusion"), "{r:#?}");
        assert!(!stage(&r, "bm25_candidates").survived);
        assert!(!stage(&r, "rrf_fusion").survived);
    }

    #[test]
    fn unknown_collection_is_an_error() {
        let (_root, idx, vault) = build("unknown");
        let cfg = config(&vault, "");
        let err = analyze(
            &cfg,
            &idx,
            &MissRequest {
                query: QUERY,
                target_path: "a.md",
                collections: vec!["nosuch".into()],
                filter: None,
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("nosuch"), "{err:#}");
    }

    #[test]
    fn exclusion_trace_replays_the_positive_query_and_names_the_blocking_term() {
        let (root, idx, vault) = build("exclusion");
        let mut cfg = config(&vault, "");
        let ask = |cfg: &Config, query: &str, path: &str| {
            analyze(cfg, &idx, &MissRequest {
                query, target_path: path, collections: vec![], filter: None,
            }).unwrap()
        };
        for (query, term) in [
            ("现金流 -irrelevant -draft", "-draft"),
            ("现金流 -café", "-café"),
            (r#"现金流 -"café""#, "-\"café\""),
            (r#""现金流"-时间序列 -"资金流入 与 流出""#, "-\"资金流入 与 流出\""),
        ] {
            let r = ask(&cfg, query, "a.md");
            assert!(!r.found, "{r:#?}");
            assert_eq!(r.dropped_at.as_deref(), Some("query_exclusion"), "{r:#?}");
            let exclusion = stage(&r, "query_exclusion");
            assert!(!exclusion.survived && exclusion.detail.contains(term), "{r:#?}");
            assert!(!exclusion.detail.contains("irrelevant"), "{r:#?}");
        }
        for query in ["现金流 -cafe", r#"现金流 -"cafe""#] {
            let accent = ask(&cfg, query, "a.md");
            assert!(accent.found, "{accent:#?}");
        }
        let r = ask(&cfg, r#""不存在的短语" -draft"#, "a.md");
        assert_eq!(r.dropped_at.as_deref(), Some("rrf_fusion"), "{r:#?}");

        cfg.search.full_blood = false;
        cfg.search.query_operators = false;
        let r = ask(&cfg, "现金流 -draft", "a.md");
        assert!(r.stages.iter().all(|s| s.stage != "query_exclusion"), "{r:#?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn notes_beyond_the_limit_are_never_found() {
        let (_root, idx, vault) = build("limit");
        let mut cfg = config(&vault, "");
        cfg.search.limit = 1;
        let mut returned = 0;
        for path in MATCHING {
            let r = miss(&cfg, &idx, path, None).unwrap();
            assert_eq!(r.found, search_returns(&cfg, &idx, path, None), "{path}: {r:#?}");
            assert!(stage(&r, "rrf_fusion").survived, "{path} is a candidate: {r:#?}");
            if r.found {
                returned += 1;
            } else {
                assert!(
                    matches!(r.dropped_at.as_deref(), Some("prune_or_limit" | "autocut")),
                    "{path}: {r:#?}"
                );
            }
        }
        assert_eq!(returned, 1, "limit 1 returns exactly one note");
    }

    #[test]
    fn verification_explains_the_unrounded_score_below_the_cutoff() {
        let mut trace = Trace::new(&MissRequest {
            query: QUERY, target_path: "a.md", collections: vec![], filter: None,
        });
        trace.scored(&[], 0.0, Some(0.3499), 0.35);
        let report = trace.finish();
        let detail = &stage(&report, "vector_verification").detail;
        assert!(detail.contains("0.3499 was below 0.35"), "{detail}");
    }

    #[test]
    fn min_score_above_the_target_is_the_relevance_floor() {
        let (_root, idx, vault) = build("floor");
        let mut cfg = config(&vault, "");
        cfg.search.min_score = 1.0001;
        let r = miss(&cfg, &idx, "a.md", None).unwrap();
        assert_eq!(r.dropped_at.as_deref(), Some("relevance_floor"), "{r:#?}");
        assert!(stage(&r, "relevance_floor").detail.contains("1.0001"), "{r:#?}");
        assert!(!search_returns(&cfg, &idx, "a.md", None));
    }

    #[test]
    fn miss_uses_the_reranked_score_for_a_single_direct_hit_with_a_floor() {
        let (root, idx, vault) = build("single-floor");
        let (url, calls) = rerank_stub();
        let mut cfg = config(&vault, &format!(
            "[search]\nmin_score = 0.2\n[reranker]\nenabled = true\nbase_url = '{url}'\nmodel = 'mock'"
        ));
        let r = miss(&cfg, &idx, "a.md", Some("status == 'stable'")).unwrap();
        assert!(r.found && stage(&r, "relevance_floor").survived, "{r:#?}");
        assert_eq!(stage(&r, "relevance_floor").score, stage(&r, "final").score);
        cfg.search.min_score = 0.0;
        let skipped = miss(&cfg, &idx, "a.md", Some("status == 'stable'")).unwrap();
        assert!(skipped.notes.iter().any(|n| n == "rerank_skipped:single_candidate"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unbuilt_and_unreadable_collections_are_named_not_fatal() {
        let (root, idx, vault) = build("degraded");
        fs::write(idx.join("collections/broken.sqlite"), b"not a database").unwrap();
        let extra = format!(
            r#"
[[collections]]
name = "ghost"
path = {v}
include_by_default = true

[[collections]]
name = "broken"
path = {v}
include_by_default = true
"#,
            v = serde_json::json!(vault)
        );
        let cfg = config(&vault, &extra);
        let r = miss(&cfg, &idx, "a.md", None).unwrap();
        assert!(r.found, "{r:#?}");
        assert!(r.notes.iter().any(|n| n == "collection_not_built:ghost"), "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("collection_unavailable:broken:")), "{:?}", r.notes);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn malformed_query_operators_fail_even_when_target_is_absent() {
        let (root, idx, vault) = build("bad-ops");
        let cfg = config(&vault, "");
        let err = analyze(
            &cfg,
            &idx,
            &MissRequest {
                query: "现金流 \"unterminated",
                target_path: "does-not-exist.md",
                collections: vec!["wiki".into()],
                filter: None,
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("unterminated quote"), "{err:#}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn analyze_agrees_with_search_on_found_exclusions_and_rerank() {
        let (rerank_url, _calls) = rerank_stub();
        let (root, idx, vault) = build("agree-rerank");
        let cfg = config(
            &vault,
            &format!("[reranker]\nenabled = true\nbase_url = \"{rerank_url}\"\nmodel = \"mock-rerank\"\n"),
        );

        // `found` agrees with a plain configured search for every file.
        for path in ["a.md", "b.md", "m1.md", "m2.md", "m3.md", "m4.md", "nope.md"] {
            let r = miss_with_query(&cfg, &idx, QUERY, path, None);
            assert_eq!(r.found, search_returns(&cfg, &idx, path, None), "{path}: {r:#?}");
            assert_eq!(r.found, r.dropped_at.is_none(), "{path}: {r:#?}");
        }

        // The exclusion verdict is unchanged with a reranker in play.
        let r = miss_with_query(&cfg, &idx, "现金流 -draft", "a.md", None);
        assert_eq!(r.dropped_at.as_deref(), Some("query_exclusion"), "{r:#?}");

        let _ = fs::remove_dir_all(root);
    }

    /// `analyze` with an explicit query, mirroring the [`miss`] helper.
    fn miss_with_query(cfg: &Config, idx: &Path, query: &str, path: &str, filter: Option<&str>) -> MissReport {
        analyze(
            cfg,
            idx,
            &MissRequest {
                query,
                target_path: path,
                collections: Vec::new(),
                filter: filter.map(String::from),
            },
        )
        .unwrap()
    }

    /// A minimal reranker stub that scores every document 0.9.
    fn rerank_stub() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let url = crate::testutil::start_stub_response(move |req| {
            seen.fetch_add(1, Ordering::SeqCst);
            let results: Vec<_> = (0..req["documents"].as_array().unwrap().len())
                .map(|i| serde_json::json!({ "index": i, "relevance_score": 0.9 })).collect();
            serde_json::json!({"results": results}).to_string()
        });
        (url, calls)
    }
}
