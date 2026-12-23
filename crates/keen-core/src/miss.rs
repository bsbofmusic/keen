//! Miss analysis: explain why `search` does or does not return one file.
//!
//! "Why didn't it find my note?" has many possible answers, and guessing
//! wastes hours. Every verdict here is read off [`Engine::search`] itself, so
//! the report cannot disagree with what a search returns: this module has no
//! candidate generation or scoring of its own. SQL checks index presence and
//! metadata filters and reads the indexed fields used to name a matching exclusion.
//!
//! Three searches answer the rest, in pipeline order:
//!
//! - the *pool* run switches off everything after scoring (adjacent dedup,
//!   per-path quota, MMR, AutoCut, the relevance floor) and asks for every
//!   fused candidate in a single pass (`search_pool_no_sync`, which keeps all
//!   fused hits regardless of the request limit). Scoring and reranking are
//!   untouched, so it shows whether either arm produced the file and the exact
//!   score the real run gave it before pruning;
//! - the *real* run is the configured search and alone decides `found`;
//! - the *uncut* run is the real one with AutoCut off, run only when the file
//!   cleared the floor but was not returned, to tell AutoCut apart from
//!   pruning and the limit.
//!
//! If exclusions are present and the file is missing from the pool, repeat the
//! pool run with just those clauses removed.

use crate::config::Config;
use crate::filter::{self, CompiledFilter};
use crate::model::{Hit, SearchResponse};
use crate::query::Operators;
use crate::schema;
use crate::search::{extract_tags_text, Engine, SearchRequest};
use crate::tokenize::TokenizeOptions;
use anyhow::{Context, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

/// The note `Engine::search` emits when it returns nothing because only the
/// vector arm answered and its best match fell in the `low` off-topic band.
const SUPPRESSED_NOTE: &str = "suppressed:low_confidence_vector_only";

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
    let mut holders: Vec<(String, Connection, usize)> = Vec::new();
    let mut target_ids: HashSet<String> = HashSet::new();
    for name in &names {
        let db = engine.db_path(name);
        if !db.exists() {
            t.notes.push(format!("collection_not_built:{name}"));
            continue;
        }
        let opened = schema::open_ro(&db).and_then(|conn| {
            let ids = chunk_ids_for_path(&conn, target)?;
            Ok((conn, ids))
        });
        match opened {
            Ok((conn, ids)) => {
                if !ids.is_empty() {
                    holders.push((name.clone(), conn, ids.len()));
                    target_ids.extend(ids);
                }
            }
            Err(err) => t.notes.push(format!("collection_unavailable:{name}: {err:#}")),
        }
    }
    let indexed: usize = holders.iter().map(|(_, _, n)| n).sum();
    if holders.is_empty() {
        let searched = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
        t.push(
            "index_presence",
            false,
            None,
            None,
            format!(
                "`{target}` has no chunks in the searched collections ({searched}); check that the \
                 path is vault-relative and that the collection's include and exclude prefixes cover it."
            ),
        );
        return Ok(t.finish(Some("index_presence")));
    }
    let homes: Vec<&str> = holders.iter().map(|(n, _, _)| n.as_str()).collect();
    t.push(
        "index_presence",
        true,
        None,
        None,
        format!("`{target}` is indexed as {indexed} chunk(s) in {}.", homes.join(", ")),
    );

    // Metadata filter, evaluated with the same compiled fragment both arms use.
    if let (Some(f), Some(expr)) = (&compiled, req.filter.as_deref()) {
        let mut matching: i64 = 0;
        for (name, conn, _) in &holders {
            matching += count_filter_matches(conn, target, f)
                .with_context(|| format!("evaluate filter `{expr}` in collection `{name}`"))?;
        }
        if matching == 0 {
            t.push(
                "metadata_filter",
                false,
                None,
                None,
                format!(
                    "None of the file's {indexed} indexed chunk(s) match filter `{expr}`, so both \
                     candidate arms skip it."
                ),
            );
            return Ok(t.finish(Some("metadata_filter")));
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
    // Pool run: real scoring, nothing pruned, no limit in effect.
    // Materialize the real effective switches first and drop `full_blood`, so
    // turning pruning/autocut off here actually takes effect while every other
    // scoring mechanism (backlink, synonyms, operators, rerank) stays identical
    // to the real run.
    let mut pool_cfg = materialize_switches(cfg, &real_sw);
    pool_cfg.search.autocut_enabled = false;
    pool_cfg.search.per_document_quota = false;
    pool_cfg.search.max_per_path = 0;
    pool_cfg.search.dedup_adjacent = false;
    pool_cfg.search.mmr = false;
    pool_cfg.search.mmr_lambda = 1.0;
    let pool_engine = Engine::new(&pool_cfg, index_dir.to_path_buf());
    let search_pool = |ops: Option<&Operators>| {
        // One pool search keeps every fused candidate (`search_pool_no_sync`),
        // so a large candidate count is answered in a single pass instead of a
        // second run with a raised limit.
        let request = search_request(req, &names, cfg.search.limit, 0.0);
        pool_engine.search_pool_no_sync(&request, ops)
    };
    let pool = search_pool(ops.as_ref())?;

    // Real run: the answer a caller gets.
    let real = engine.search_no_sync(&search_request(req, &names, cfg.search.limit, cfg.search.min_score), ops.as_ref())?;
    // Search names unreadable collections with the same notes as the presence
    // check above; keep one copy.
    for note in &real.notes {
        if !t.notes.contains(note) {
            t.notes.push(note.clone());
        }
    }
    let returned = locate(&real, target, &target_ids);
    let real_len = real.hits.len();

    let in_pool: Vec<(usize, &Hit)> = pool
        .hits
        .iter()
        .enumerate()
        .filter(|(_, h)| is_target(h, target, &target_ids))
        .map(|(i, h)| (i + 1, h))
        .collect();

    if let Some(ops) = ops.as_ref().filter(|ops| {
        in_pool.is_empty() && returned.is_none()
            && !(ops.excluded.is_empty() && ops.excluded_phrases.is_empty())
    }) {
        // Preserve the parsed text and phrases exactly. Reassembling the
        // string could turn a literal hyphen adjoining a quote into an exclusion.
        let mut positive = ops.clone();
        positive.excluded.clear();
        positive.excluded_phrases.clear();
        let replay = search_pool(Some(&positive))?;
        let tok_opts = TokenizeOptions { identifier_split: real_sw.identifier_split };
        for hit in replay.hits.iter().filter(|h| is_target(h, target, &target_ids)) {
            let Some((_, conn, _)) = holders.iter().find(|(name, _, _)| *name == hit.collection) else {
                continue;
            };
            if let Some((term, quoted)) = matching_exclusion(conn, hit, ops, tok_opts)? {
                let syntax = if quoted { format!("-\"{term}\"") } else { format!("-{term}") };
                t.push("query_exclusion", false, None, None, format!(
                    "A chunk of the file reached the candidate pool with exclusions removed. Exclusion `{syntax}` matches that chunk."
                ));
                return Ok(t.conclude(Some("query_exclusion"), returned, real_len));
            }
        }
    }
    drop(holders);

    let keyword_best = in_pool
        .iter()
        .filter_map(|(_, h)| {
            let bd = h.score_breakdown.as_ref()?;
            Some((bd.keyword_rank?, bd.bm25_norm))
        })
        .min_by_key(|(rank, _)| *rank);
    let vector_best = in_pool
        .iter()
        .filter_map(|(_, h)| {
            let bd = h.score_breakdown.as_ref()?;
            Some((bd.vector_rank?, bd.vec_sim))
        })
        .min_by_key(|(rank, _)| *rank);
    let any_keyword = pool
        .hits
        .iter()
        .any(|h| h.score_breakdown.as_ref().is_some_and(|bd| bd.keyword_rank.is_some()));
    let any_vector = pool
        .hits
        .iter()
        .any(|h| h.score_breakdown.as_ref().is_some_and(|bd| bd.vector_rank.is_some()));
    let suppressed = pool.notes.iter().any(|n| n == SUPPRESSED_NOTE);

    // A fallback-only pool may still have keyword candidates.
    match keyword_best {
        Some((rank, norm)) => t.push(
            "bm25_candidates",
            true,
            Some(norm),
            Some(rank),
            format!(
                "A chunk of the file entered the BM25F candidate list at rank {rank} with normalized BM25 {}.",
                num(norm)
            ),
        ),
        None if any_keyword => t.push(
            "bm25_candidates",
            false,
            None,
            None,
            "BM25F returned candidates, but no chunk of this file was among them; its text may lack \
             the query terms or rank below the per-collection cutoff."
                .into(),
        ),
        None => t.push(
            "bm25_candidates",
            false,
            None,
            None,
            "BM25F returned no candidates for this query in any searched collection.".into(),
        ),
    }

    if pool.notes.iter().any(|n| n == "suppressed:low_confidence_fallback") {
        t.push("off_topic_suppression", false, None, None,
            "Only weak lexical matches were found and reranking rejected the pool.".into());
        return Ok(t.conclude(Some("off_topic_suppression"), returned, real_len));
    }
    if suppressed {
        let count = pool.routing.as_ref().map_or(0, |r| r.candidates);
        let reason = if pool.notes.iter().any(|n| n == "vector_only_low_cosine") {
            "the best raw cosine was in the low band"
        } else {
            "raw cosine was medium or high, but there was no lexical support and reranking did not verify relevance"
        };
        t.push(
            "off_topic_suppression",
            false,
            None,
            None,
            format!("Only the vector arm answered ({count} candidates). Search suppressed them because {reason}."),
        );
        return Ok(t.conclude(Some("off_topic_suppression"), returned, real_len));
    }

    match vector_best {
        Some((rank, sim)) => t.push(
            "vector_candidates",
            true,
            Some(sim),
            Some(rank),
            format!(
                "A chunk of the file entered the vector candidate list at rank {rank} with similarity {}.",
                num(sim)
            ),
        ),
        None if !cfg.vectors_enabled() => t.push(
            "vector_candidates",
            false,
            None,
            None,
            "The vector arm is off because no embedding provider is configured, so it cannot contribute.".into(),
        ),
        None if any_vector => t.push(
            "vector_candidates",
            false,
            None,
            None,
            "The vector arm returned candidates, but no chunk of this file was among its nearest neighbours.".into(),
        ),
        None => t.push(
            "vector_candidates",
            false,
            None,
            None,
            "The vector arm returned no candidates for this query; the notes name any provider or index problem."
                .into(),
        ),
    }

    let Some(&(pool_rank, best)) = in_pool.first() else {
        t.push(
            "rrf_fusion",
            false,
            None,
            None,
            if pool.hits.is_empty() {
                "Neither arm returned any candidate for this query, so there was nothing to fuse.".into()
            } else {
                "No chunk of this file came out of either candidate arm, so fusion could not rank it.".into()
            },
        );
        return Ok(t.conclude(Some("rrf_fusion"), returned, real_len));
    };
    let reranked = best.score_breakdown.as_ref().is_some_and(|bd| bd.rerank_applied);
    t.push(
        "rrf_fusion",
        true,
        Some(best.score),
        Some(pool_rank),
        format!(
            "The file's best chunk is #{pool_rank} of {} scored candidates with score {}{}.",
            pool.hits.len(),
            num(best.score),
            if reranked { " after reranking" } else { "" }
        ),
    );

    let floor = cfg.search.min_score;
    if best.score < floor {
        t.push(
            "relevance_floor",
            false,
            Some(best.score),
            None,
            format!(
                "Its best score {} is below min_score {}, so the floor drops every chunk of the file.",
                num(best.score),
                num(floor)
            ),
        );
        return Ok(t.conclude(Some("relevance_floor"), returned, real_len));
    }
    t.push(
        "relevance_floor",
        true,
        Some(best.score),
        None,
        format!("Its best score {} clears min_score {}.", num(best.score), num(floor)),
    );
    if returned.is_some() {
        return Ok(t.conclude(None, returned, real_len));
    }

    // Above the floor but not returned: AutoCut, or pruning and the limit.
    let uncut_run;
    let uncut: &SearchResponse = if real_sw.autocut {
        let mut uncut_cfg = materialize_switches(cfg, &real_sw);
        uncut_cfg.search.autocut_enabled = false;
        uncut_run = Engine::new(&uncut_cfg, index_dir.to_path_buf())
            .search_no_sync(&search_request(req, &names, cfg.search.limit, floor), ops.as_ref())?;
        &uncut_run
    } else {
        &real
    };
    if let Some((rank, hit)) = locate(uncut, target, &target_ids) {
        t.push(
            "prune_or_limit",
            true,
            Some(hit.score),
            Some(rank),
            format!(
                "With AutoCut off the file is kept at #{rank} of {}, so pruning and the limit alone would return it.",
                uncut.hits.len()
            ),
        );
        let detail = match real.notes.iter().find_map(|n| n.strip_prefix("autocut:")) {
            Some(n) => format!("AutoCut removed {n} trailing hit(s) below a score cliff, and this file was one of them."),
            None => "AutoCut removed the trailing hits below a score cliff, and this file was one of them.".into(),
        };
        t.push("autocut", false, Some(hit.score), None, detail);
        return Ok(t.conclude(Some("autocut"), None, real_len));
    }
    let s = &cfg.search;
    let eff_max_per_path = if real_sw.per_document_quota { s.max_per_path } else { 0 };
    let eff_dedup = real_sw.dedup_adjacent;
    let eff_mmr = if real_sw.mmr { s.mmr_lambda } else { 1.0 };
    t.push(
        "prune_or_limit",
        false,
        Some(best.score),
        Some(pool_rank),
        format!(
            "Its best chunk is #{pool_rank} of {} candidates, but after pruning (max_per_path {}, \
             dedup_adjacent {}, mmr_lambda {}) the limit of {} was filled by {} hit(s) ranked ahead of it.",
            pool.hits.len(),
            eff_max_per_path,
            eff_dedup,
            eff_mmr,
            s.limit,
            uncut.hits.len()
        ),
    );
    Ok(t.conclude(Some("prune_or_limit"), None, real_len))
}

/// The report under construction.
struct Trace {
    query: String,
    target: String,
    stages: Vec<StageReport>,
    notes: Vec<String>,
}

impl Trace {
    fn new(req: &MissRequest<'_>) -> Self {
        Self {
            query: req.query.to_string(),
            target: req.target_path.to_string(),
            stages: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn push(&mut self, stage: &str, survived: bool, score: Option<f32>, rank: Option<usize>, detail: String) {
        self.stages.push(StageReport { stage: stage.into(), survived, score, rank, detail });
    }

    fn finish(self, dropped_at: Option<&str>) -> MissReport {
        MissReport {
            ok: true,
            query: self.query,
            target: self.target,
            found: dropped_at.is_none(),
            dropped_at: dropped_at.map(String::from),
            stages: self.stages,
            notes: self.notes,
        }
    }

    /// Close the trace against the real run, which has the last word.
    ///
    /// The diagnostic runs repeat the real one, so they can only disagree when
    /// the provider answers differently between calls (query cache off, a
    /// nondeterministic embedder or reranker). That case is named, never
    /// reported as a miss.
    fn conclude(mut self, dropped_at: Option<&str>, returned: Option<(usize, &Hit)>, total: usize) -> MissReport {
        let Some((rank, hit)) = returned else {
            return self.finish(dropped_at);
        };
        if let Some(stage) = dropped_at {
            self.notes.push(format!(
                "diagnostic_runs_disagree: the diagnostic runs dropped the file at `{stage}`, but the real search returned it"
            ));
        }
        self.push(
            "final",
            true,
            Some(hit.score),
            Some(rank),
            format!("Search returns the file at #{rank} of {total} with score {}.", num(hit.score)),
        );
        self.finish(None)
    }
}

/// A score for a sentence: three decimals, or scientific notation when that
/// would print a nonzero score as `0.000` (BM25 on a tiny corpus).
fn num(x: f32) -> String {
    if x != 0.0 && x.abs() < 0.0005 {
        format!("{x:.2e}")
    } else {
        format!("{x:.3}")
    }
}

/// Copy `cfg` with `full_blood = false` and every individual switch pinned to
/// its effective value in `sw`, so diagnostic runs can disable *one* stage
/// (pruning or AutoCut) without `full_blood` silently turning it back on.
fn materialize_switches(cfg: &Config, sw: &crate::switches::Switches) -> Config {
    let mut out = cfg.clone();
    out.search.full_blood = false;
    out.reranker.enabled = sw.rerank;
    out.reranker.margin_bypass.enabled = sw.margin_bypass;
    out.search.query_cache_enabled = sw.query_cache;
    out.search.proximity_boost = sw.proximity_boost;
    out.search.autocut_enabled = sw.autocut;
    out.search.per_document_quota = sw.per_document_quota;
    out.search.mmr = sw.mmr;
    out.search.dedup_adjacent = sw.dedup_adjacent;
    out.search.identifier_split = sw.identifier_split;
    out.search.cjk_long_query_fallback = sw.cjk_long_query_fallback;
    out.search.off_topic_signal = sw.off_topic_signal;
    out.search.off_topic_lexical_grounding = sw.off_topic_lexical_grounding;
    out.provider.off_topic.enabled = sw.off_topic_signal;
    out.search.neighbour_readback = sw.neighbour_readback;
    out.search.backlink_boost = sw.backlink_boost;
    out.search.query_operators = sw.query_operators;
    out.search.auto_sync = false;
    out.synonyms.enabled = sw.synonyms;
    out
}

fn search_request<'q>(req: &MissRequest<'q>, names: &[String], limit: usize, min_score: f32) -> SearchRequest<'q> {
    SearchRequest {
        query: req.query,
        collections: names.to_vec(),
        limit,
        min_score,
        filter: req.filter.clone(),
        context_chunks: 0,
        // The configured default, so the scores match the real run's.
        rerank: None,
        explain: true,
        lex_hints: Vec::new(),
        // Miss analysis replays the real search, so it inherits the real mode and
        // master switch: a diagnostic that ran a different pipeline would report
        // on a run that never happens.
        mode: crate::switches::Mode::Hybrid,
        mode_explicit: false,
        view: crate::model::SearchView::Hits,
        full_blood: None,
    }
}

/// Chunk ids are derived from the path, so either test identifies the file;
/// the id also covers a hit search left unhydrated (empty path).
fn is_target(hit: &Hit, path: &str, ids: &HashSet<String>) -> bool {
    hit.path == path || ids.contains(&hit.chunk_id)
}

/// 1-based position and hit of the file's first chunk in a response.
fn locate<'h>(resp: &'h SearchResponse, path: &str, ids: &HashSet<String>) -> Option<(usize, &'h Hit)> {
    resp.hits
        .iter()
        .enumerate()
        .find(|(_, h)| is_target(h, path, ids))
        .map(|(i, h)| (i + 1, h))
}

fn chunk_ids_for_path(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT chunk_id FROM chunks WHERE path = ?1")?;
    let ids = stmt
        .query_map([path], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

/// Use the same field matching as each arm that recalled this chunk. FTS5
/// also folds diacritics, so the vector post-filter alone cannot explain every
/// lexical exclusion.
fn matching_exclusion<'a>(
    conn: &Connection,
    hit: &Hit,
    ops: &'a Operators,
    tok_opts: TokenizeOptions,
) -> Result<Option<(&'a str, bool)>> {
    let Some(scores) = &hit.score_breakdown else { return Ok(None) };
    let fields = conn.query_row(
        "SELECT c.id, c.path, COALESCE(d.title, ''), COALESCE(c.heading, ''), c.text, c.meta_json
         FROM chunks c LEFT JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
        [&hit.chunk_id],
        |r| Ok((r.get::<_, i64>(0)?, [r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?])),
    ).optional()?;
    let Some((rowid, [path, title, heading, text, meta_json])) = fields else { return Ok(None) };
    let tags = extract_tags_text(&meta_json);
    let fields = [path.as_str(), &title, &heading, &text, &tags];
    for term in &ops.excluded {
        if scores.vector_rank.is_some() {
            let only = Operators { excluded: vec![term.clone()], ..Operators::default() };
            if !only.accepts_fields(&fields, tok_opts) {
                return Ok(Some((term, false)));
            }
        }
        if scores.keyword_rank.is_some() {
            if let Some(expr) = crate::lexical::exclusion_expr(std::slice::from_ref(term), tok_opts) {
                let matched = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM fts WHERE rowid = ?1 AND fts MATCH ?2)",
                    (rowid, expr), |r| r.get::<_, bool>(0),
                )?;
                if matched {
                    return Ok(Some((term, false)));
                }
            }
        }
    }
    for phrase in &ops.excluded_phrases {
        let only = Operators { excluded_phrases: vec![phrase.clone()], ..Operators::default() };
        if !only.accepts_fields(&fields, tok_opts) {
            return Ok(Some((phrase, true)));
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
            ("现金流 -cafe", "-cafe"),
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
        let accent = ask(&cfg, r#"现金流 -"cafe""#, "a.md");
        assert!(accent.found, "{accent:#?}");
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
    fn min_score_above_the_target_is_the_relevance_floor() {
        let (_root, idx, vault) = build("floor");
        let mut cfg = config(&vault, "");
        cfg.search.min_score = 1.01;
        let r = miss(&cfg, &idx, "a.md", None).unwrap();
        assert_eq!(r.dropped_at.as_deref(), Some("relevance_floor"), "{r:#?}");
        assert!(!search_returns(&cfg, &idx, "a.md", None));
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
        // A reranker is configured and enabled, so both the real run and the pool
        // run must see the same reranked order; `search_pool_no_sync` keeps every
        // fused candidate rather than truncating to the request limit.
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

        // The pool run returns every fused candidate in one pass, well past the
        // limit of 1 the miss request carries.
        let names = Engine::new(&cfg, idx.clone())
            .resolve_collections(&[])
            .unwrap();
        let mut pool_cfg = materialize_switches(&cfg, &crate::switches::Switches::resolve(&cfg, None, crate::switches::Mode::Hybrid));
        pool_cfg.search.autocut_enabled = false;
        pool_cfg.search.per_document_quota = false;
        pool_cfg.search.max_per_path = 0;
        pool_cfg.search.dedup_adjacent = false;
        pool_cfg.search.mmr = false;
        let pool = Engine::new(&pool_cfg, idx.clone())
            .search_pool_no_sync(&search_request(
                &MissRequest { query: QUERY, target_path: "a.md", collections: Vec::new(), filter: None },
                &names,
                1,
                0.0,
            ), None)
            .unwrap();
        assert!(
            pool.hits.len() > 1,
            "the pool keeps every fused candidate, not just req.limit=1: {}",
            pool.hits.len()
        );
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
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.trim().to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let n = req["documents"].as_array().map(|a| a.len()).unwrap_or(0);
                let results: Vec<serde_json::Value> = (0..n)
                    .map(|i| serde_json::json!({ "index": i, "relevance_score": 0.9 }))
                    .collect();
                let out = serde_json::json!({ "results": results }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    out.len(),
                    out
                );
            }
        });
        (url, calls)
    }
}
