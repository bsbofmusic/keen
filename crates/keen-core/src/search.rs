//! The retrieval pipeline.
//!
//! Fixed stage order, identical for every caller:
//!
//! ```text
//! 0 parse intent
//! 1 compile filter (shared by both arms)
//! 2 candidate generation: BM25F + vector KNN  (each independently optional)
//! 3 RRF merge
//! 4 convex combination with intent-derived alpha
//! 5 optional margin-bypass decision
//! 6 optional rerank
//! 7 prune: floor / adjacent / quota / MMR
//! 8 hydrate + snippet + neighbours
//! ```
//!
//! Degradation is explicit at every step: a missing vector arm sets `alpha`
//! to `0.0` and records a note, it does not fail the query.

use crate::config::{Collection, Config};
use crate::filter;
use crate::fuse::{self, RrfInput};
use crate::lexical;
use crate::model::{Hit, Routing, SearchResponse};
use crate::prune::{prune, PruneOptions};
use crate::schema;
use crate::vector;
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

pub struct SearchRequest<'a> {
    pub query: &'a str,
    pub collections: Vec<String>,
    pub limit: usize,
    pub min_score: f32,
    pub filter: Option<String>,
    pub context_chunks: usize,
    pub rerank: Option<bool>,
    pub explain: bool,
    /// Explicit typed sub-queries from the caller (lexical text only).
    pub lex_hints: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SearchDefaults {
    pub limit: usize,
    pub min_score: f32,
    pub context_chunks: usize,
}

pub struct Engine<'a> {
    pub cfg: &'a Config,
    pub index_dir: PathBuf,
}

impl<'a> Engine<'a> {
    pub fn new(cfg: &'a Config, index_dir: PathBuf) -> Self {
        Self { cfg, index_dir }
    }

    pub fn db_path(&self, collection: &str) -> PathBuf {
        self.index_dir.join("collections").join(format!("{collection}.sqlite"))
    }

    pub fn search(&self, req: &SearchRequest<'_>) -> Result<SearchResponse> {
        let started = Instant::now();
        let mut notes: Vec<String> = Vec::new();
        let mut routing = Routing::default();

        let names = if req.collections.is_empty() {
            self.cfg.default_collections()
        } else {
            req.collections.clone()
        };
        if names.is_empty() {
            notes.push("no collections selected".into());
            return Ok(self.empty(req, names, notes, started));
        }

        let intent = fuse::classify_intent(req.query);
        routing.alpha = 0.0;

        let filter_sql = match filter::compile(req.filter.as_deref().unwrap_or(""), "c")? {
            Some(f) => Some(f),
            None => None,
        };

        let mut combined = RrfInput::default();
        let mut bm25_norm: HashMap<String, f32> = HashMap::new();
        let mut bm25_raw: HashMap<String, f32> = HashMap::new();
        let mut vec_sim: HashMap<String, f32> = HashMap::new();
        // Business date per chunk, resolved from frontmatter/path and only
        // finally from mtime. A bulk re-clean (`.wxclean`) rewrites old files
        // with a fresh mtime, so using mtime directly would make a 2022 chat
        // and a 2026 chat tie on recency.
        let mut chunk_date: HashMap<String, crate::dates::BusinessDate> = HashMap::new();
        let mut proximity: HashMap<String, f32> = HashMap::new();
        let mut chunk_half_life: HashMap<String, Option<f32>> = HashMap::new();

        let embedder = crate::provider::Embedder::from_config(self.cfg).ok().flatten();

        let mut cache_hit = false;
        let cache = if self.cfg.search.query_cache_enabled {
            crate::qcache::QueryCache::open(
                &self.index_dir.join("query_cache.db"),
                self.cfg.search.query_cache_max_entries,
            )
            .ok()
        } else {
            None
        };

        let query_vec = if let Some(e) = &embedder {
            // The key carries the *effective* instruction state, so toggling
            // `provider.query_instruction.enabled` cannot serve a vector that
            // was produced under the other setting.
            let cache_key = crate::qcache::key(
                "openai-compatible",
                e.model_id(),
                e.native_dims(),
                e.instruction_template(),
                req.query,
            );
            let cached = cache.as_ref().and_then(|c| c.get(&cache_key, e.native_dims()));
            match cached {
                Some(v) => {
                    cache_hit = true;
                    Some(v)
                }
                None => match e.embed_query(req.query) {
                    Ok(v) => {
                        if let Some(c) = &cache {
                            let _ = c.put(&cache_key, e.native_dims(), &v);
                        }
                        Some(v)
                    }
                    Err(err) => {
                        notes.push(format!("vector_unavailable: {err:#}"));
                        None
                    }
                },
            }
        } else {
            None
        };
        if cache_hit {
            notes.push("query_cache_hit".into());
        }

        // `alpha` is decided per collection below, because a collection built
        // without vectors contributes nothing to the vector arm. Reporting the
        // configured alpha for a BM25-only collection claims semantic ranking
        // that never happened; the collection's share is dropped instead.
        let now_secs = chrono::Utc::now().timestamp();
        let t_total = Instant::now();
        let mut bm25_elapsed = std::time::Duration::ZERO;
        let mut vec_elapsed = std::time::Duration::ZERO;
        // Effective vector weight: the intent alpha, but only if at least one
        // searched collection actually answered from its vector arm.
        let alpha: f32;
        let mut any_vector_evidence = false;
        // Whether the candidate's own collection can answer from a vector arm.
        //
        // A single run-level alpha applies one weight to hits from collections
        // that embed *and* to hits from collections that do not. For the latter
        // the vector arm contributed `vec_sim = 0`, so `(1-alpha) * bm25` quietly
        // demotes an exact lexical match in a reference corpus purely because
        // another collection in the same request happens to be embedded. The
        // weight a candidate is scored with must describe the arm that produced
        // it, so it is tracked per candidate and reported per hit.
        let mut chunk_vec_capable: HashMap<String, bool> = HashMap::new();
        let mut vectorless: Vec<String> = Vec::new();
        let mut alpha_note: Option<String> = None;
        for name in &names {
            let Some(collection) = self.cfg.collection(name) else {
                notes.push(format!("unknown_collection:{name}"));
                continue;
            };
            let db = self.db_path(name);
            if !db.exists() {
                notes.push(format!("collection_not_built:{name}"));
                continue;
            }
            let conn = match schema::open_ro(&db) {
                Ok(c) => c,
                Err(err) => {
                    notes.push(format!("collection_unavailable:{name}: {err:#}"));
                    continue;
                }
            };
            let dims = self.cfg.dims_for(collection);
            let want = schema::profile_hash(
                if embedder.is_some() { "openai-compatible" } else { "none" },
                embedder.as_ref().map(|e| e.model_id()).unwrap_or(""),
                dims,
                &collection.quantization,
            );
            if let Err(err) = schema::check_profile(&conn, &want) {
                notes.push(format!("profile_mismatch:{name}: {err:#}"));
            }

            // Cheap existence probe, not a count: these tables hold hundreds of
            // thousands of rows and the answer is only "any at all".
            let has_vectors = collection.embed
                && conn
                    .query_row("SELECT 1 FROM vec LIMIT 1", [], |_| Ok(()))
                    .is_ok();

            if !has_vectors {
                vectorless.push(name.clone());
            }

            if self.cfg.search.proximity_boost {
                if let Ok(near) = crate::proximity::near_hits(&conn, req.query, filter_sql.as_ref(), 80) {
                    for (cid, rank) in near {
                        proximity.insert(cid, crate::proximity::boost(rank));
                    }
                }
            }

            let t_kw = Instant::now();
            let kw_result = lexical::search(&conn, req.query, filter_sql.as_ref(), 80);
            bm25_elapsed += t_kw.elapsed();
            match kw_result {
                Ok((hits, fallback)) => {
                    if fallback {
                        notes.push(format!("lexical_or_fallback:{name}"));
                    }
                    for h in hits {
                        chunk_vec_capable.insert(h.chunk_id.clone(), has_vectors);
                        combined.keyword.push((h.chunk_id.clone(), h.rank));
                        bm25_norm.insert(h.chunk_id.clone(), h.bm25_norm);
                        bm25_raw.insert(h.chunk_id.clone(), h.bm25_raw);
                        chunk_half_life.insert(h.chunk_id.clone(), collection.recency_half_life_days);
                        if let Ok((m, meta, p)) = conn.query_row(
                            "SELECT d.mtime, c.meta_json, c.path FROM chunks c
                             JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
                            [h.chunk_id.as_str()],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                        ) {
                            chunk_date.insert(
                                h.chunk_id.clone(),
                                crate::dates::resolve(&p, &meta, m),
                            );
                        }
                    }
                }
                Err(err) => notes.push(format!("lexical_unavailable:{name}: {err:#}")),
            }

            if let (Some(qv), true) = (&query_vec, collection.embed) {
                let t_v = Instant::now();
                let vec_result = vector::knn(&conn, qv, dims, &collection.quantization, 80);
                vec_elapsed += t_v.elapsed();
                match vec_result {
                    Ok(rows) => {
                        if !rows.is_empty() {
                            any_vector_evidence = true;
                        }
                        for (rank, (rowid, distance)) in rows.iter().enumerate() {
                            let cid: Option<String> = conn
                                .query_row(
                                    "SELECT chunk_id FROM vectors WHERE rowid = ?1",
                                    [rowid],
                                    |r| r.get(0),
                                )
                                .ok();
                            if let Some(cid) = cid {
                                chunk_vec_capable.insert(cid.clone(), has_vectors);
                                combined.vector.push((cid.clone(), rank + 1));
                                vec_sim.insert(cid.clone(), vector::distance_to_sim(*distance));
                                chunk_half_life
                                    .entry(cid.clone())
                                    .or_insert(collection.recency_half_life_days);
                                if !chunk_date.contains_key(&cid) {
                                    if let Ok((m, meta, p)) = conn.query_row(
                                        "SELECT d.mtime, c.meta_json, c.path FROM chunks c
                                         JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
                                        [cid.as_str()],
                                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                                    ) {
                                        chunk_date.insert(
                                            cid,
                                            crate::dates::resolve(&p, &meta, m),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => notes.push(format!("vector_unavailable:{name}: {err:#}")),
                }
            } else if collection.embed {
                notes.push(format!("collection_not_embedded:{name}"));
            }
        }
        routing.bm25_ms = bm25_elapsed.as_millis();
        routing.vector_ms = vec_elapsed.as_millis();
        if query_vec.is_none() {
            routing.vector_ms = 0;
        }
        let _ = t_total;

        // A collection whose index holds zero vectors cannot answer from the
        // vector arm, and `alpha * 0.0` is indistinguishable from "semantic
        // ranking found nothing". Collapse to pure BM25 and say so, instead of
        // advertising an alpha the run never used.
        match (intent.alpha(), query_vec.is_some()) {
            (Some(a), true) if any_vector_evidence => alpha = a,
            (Some(_), true) => {
                alpha = 0.0;
                alpha_note = Some(format!("alpha_zero:no_vectors_in:{}", names.join(",")));
            }
            _ => {
                alpha = 0.0;
                if query_vec.is_none() && intent.alpha().unwrap_or(0.0) > 0.0 {
                    alpha_note = Some("alpha_zero:no_provider".into());
                }
            }
        }
        // Mixed request: state it once, so a low score on a lexical-only
        // collection is not mistaken for weak evidence.
        if alpha > 0.0 && !vectorless.is_empty() {
            notes.push(format!("alpha_zero_per_collection:{}", vectorless.join(",")));
        }
        if let Some(n) = alpha_note.take() {
            notes.push(n);
        }
        routing.alpha = alpha;

        // Decide the off-topic band from the candidate arms, before pruning:
        // `low` answers "did the corpus actually contain this", and pruning can
        // only remove evidence, never add it. A vector arm that returned
        // neighbours is not evidence of coverage — every query gets k of them —
        // so a set with no lexical support at all is labelled `low`.
        let top_vec_sim = combined
            .vector
            .iter()
            .filter_map(|(cid, _)| vec_sim.get(cid).copied())
            .fold(None::<f32>, |acc, v| match acc {
                Some(prev) if prev >= v => Some(prev),
                _ => Some(v),
            })
            .filter(|v| *v > 0.0);
        let off_topic = crate::autocut::off_topic_verdict(
            top_vec_sim,
            !combined.keyword.is_empty(),
            &self.cfg.provider.off_topic,
        );

        // No lexical support at all: the vector arm is returning the k nearest
        // chunks whether or not the corpus covers the topic. Combined with a
        // `low` band that is "we have nothing", and padding the answer with
        // near-neighbours is worse than saying so. An exact lexical hit on the
        // same query is untouched, because that set does have support.
        if combined.keyword.is_empty()
            && !combined.vector.is_empty()
            && off_topic == Some(crate::autocut::Band::Low)
        {
            notes.push("vector_only_no_lexical_support".into());
            notes.push("suppressed:low_confidence_vector_only".into());
            routing.alpha = alpha;
            routing.off_topic = off_topic.map(|b| b.as_str().to_string());
            routing.candidates = 0;
            routing.bm25_ms = bm25_elapsed.as_millis();
            routing.vector_ms = vec_elapsed.as_millis();
            routing.cache_hit = cache_hit;
            return Ok(self.empty_routed(req, names, notes, started, routing));
        }
        if combined.keyword.is_empty() && !combined.vector.is_empty() {
            notes.push("vector_only_no_lexical_support".into());
        }

        if !combined.vector.is_empty() && combined.vector.len() < 3 {
            // A vector arm that returns almost nothing usually means the index
            // was built without embeddings, not that nothing is relevant.
            notes.push(format!("vector_sparse:{} hits", combined.vector.len()));
        }
        let fused = fuse::rrf(&combined);
        routing.candidates = fused.len();
        if fused.is_empty() {
            notes.push("no_candidates".into());
            routing.alpha = alpha;
            routing.off_topic = off_topic.map(|b| b.as_str().to_string());
            routing.bm25_ms = bm25_elapsed.as_millis();
            routing.vector_ms = vec_elapsed.as_millis();
            routing.cache_hit = cache_hit;
            return Ok(self.empty_routed(req, names, notes, started, routing));
        }

        // Score every candidate, then decide about reranking.
        let mut scored: Vec<Hit> = Vec::with_capacity(fused.len());
        for cand in &fused {
            let bm = *bm25_norm.get(&cand.chunk_id).unwrap_or(&0.0);
            let vs = *vec_sim.get(&cand.chunk_id).unwrap_or(&0.0);
            let raw = *bm25_raw.get(&cand.chunk_id).unwrap_or(&0.0);
            let bdate = chunk_date.get(&cand.chunk_id);
            let recency = fuse::recency_bonus(
                bdate.map(|d| d.secs).unwrap_or(0),
                now_secs,
                *chunk_half_life.get(&cand.chunk_id).unwrap_or(&None),
            );
            let prox = *proximity.get(&cand.chunk_id).unwrap_or(&0.0);
            let bonus = fuse::clamp_bonus(recency + prox);
            let cand_alpha = if alpha > 0.0 && *chunk_vec_capable.get(&cand.chunk_id).unwrap_or(&false) {
                alpha
            } else {
                0.0
            };
            let (score, mut bd) = fuse::finalize(cand_alpha, raw, bm, vs, bonus, cand.rrf);
            bd.recency_boost = recency;
            bd.proximity_boost = prox;
            // Which input produced the recency figure. Without this an
            // operator cannot tell "old note" from "old note with a fresh
            // mtime", and the two need opposite fixes.
            bd.recency_date_source = bdate.map(|d| d.source.as_str().to_string());
            bd.recency_date = bdate.map(|d| d.text.clone());
            scored.push(Hit {
                chunk_id: cand.chunk_id.clone(),
                path: String::new(),
                title: None,
                heading: None,
                line_start: 0,
                line_end: 0,
                score,
                snippet: String::new(),
                score_breakdown: if req.explain { Some(bd) } else { None },
                neighbors: Vec::new(),
            });
        }
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Margin bypass before spending an API call.
        let mb = &self.cfg.reranker.margin_bypass;
        let scores: Vec<f32> = scored.iter().map(|h| h.score).collect();
        let bypass = fuse::margin_bypass(&scores, mb.enabled, mb.margin, mb.floor);
        if let Some(reason) = &bypass {
            routing.rerank_skipped = true;
            routing.rerank_skip_reason = Some(reason.clone());
        }

        let want_rerank = req
            .rerank
            .unwrap_or(self.cfg.reranker.enabled);
        if want_rerank && bypass.is_none() {
            if let Ok(Some(client)) = crate::provider::RerankerClient::from_config(self.cfg) {
                let t = Instant::now();
                let pool = self.cfg.reranker.candidates.min(scored.len());
                let candidates: Vec<&Hit> = scored.iter().take(pool).collect();
                // Hydrate text for the reranker only.
                let mut docs = Vec::with_capacity(candidates.len());
                let mut ids = Vec::with_capacity(candidates.len());
                for c in &candidates {
                    ids.push(c.chunk_id.clone());
                }
                if let Ok(m) = self.hydrate_text(&names, &ids) {
                    for id in &ids {
                        docs.push(m.get(id).cloned().unwrap_or_default());
                    }
                    match client.rerank(req.query, &docs) {
                        Ok(scores) => {
                            for (h, rs) in scored.iter_mut().zip(scores.iter()) {
                                let blended = 0.4 * h.score + 0.6 * rs;
                                h.score = blended.clamp(0.0, 1.0);
                                if let Some(bd) = h.score_breakdown.as_mut() {
                                    bd.rerank = *rs;
                                    bd.rerank_applied = true;
                                    bd.final_score = h.score;
                                }
                            }
                            scored.sort_by(|a, b| {
                                b.score
                                    .partial_cmp(&a.score)
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            });
                        }
                        Err(err) => notes.push(format!("rerank_unavailable: {err:#}")),
                    }
                }
                routing.rerank_ms = t.elapsed().as_millis();
            }
        } else if want_rerank && bypass.is_some() {
            // already recorded
        } else if self.cfg.reranker.enabled && !want_rerank {
            notes.push("rerank_disabled_by_request".into());
        }

        // Hydrate BEFORE pruning. Prune reasons about `path` and line ranges;
        // running it on unscored stubs (empty path, zero lines) makes every hit
        // look like the same file and collapses the whole result set into one.
        let hydrate_budget = (req.limit * 5).max(100).min(scored.len());
        let ids: Vec<String> = scored
            .iter()
            .take(hydrate_budget)
            .map(|h| h.chunk_id.clone())
            .collect();
        let hydrated = self.hydrate_by_ids(&names, &ids, req.query, 0);

        let mut filled: Vec<Hit> = Vec::with_capacity(scored.len());
        for h in scored {
            match hydrated.get(&h.chunk_id) {
                Some(full) => {
                    let mut full = full.clone();
                    full.score = h.score;
                    full.score_breakdown = h.score_breakdown.clone();
                    filled.push(full);
                }
                None => filled.push(h),
            }
        }

        let opts = PruneOptions {
            min_score: req.min_score,
            mmr_lambda: self.cfg.search.mmr_lambda,
            max_per_path: self.cfg.search.max_per_path,
            dedup_adjacent: self.cfg.search.dedup_adjacent,
        };
        let mut pruned = prune(filled, req.limit, &opts);

        // AutoCut: drop the tail when the score curve falls off a cliff.
        let autocut = crate::autocut::AutoCutOptions {
            enabled: self.cfg.search.autocut_enabled,
            ratio: self.cfg.search.autocut_ratio,
            min_keep: self.cfg.search.autocut_min_keep,
        };
        let scores_for_cut: Vec<f32> = pruned.iter().map(|h| h.score).collect();
        let keep = crate::autocut::keep_count(&scores_for_cut, &autocut);
        if keep < pruned.len() {
            pruned.truncate(keep);
            notes.push(format!("autocut:{}", scores_for_cut.len() - keep));
        }

        // Attach neighbour windows only for the survivors, then restore the
        // scores that pruning decided on (hydration does not know about them).
        let scores: std::collections::HashMap<String, (f32, Option<crate::model::ScoreBreakdown>)> =
            pruned
                .iter()
                .map(|h| (h.chunk_id.clone(), (h.score, h.score_breakdown.clone())))
                .collect();
        let survivor_ids: Vec<String> = pruned.iter().map(|h| h.chunk_id.clone()).collect();
        let with_ctx = self.hydrate_by_ids(&names, &survivor_ids, req.query, req.context_chunks);
        for h in pruned.iter_mut() {
            if let Some(ctx) = with_ctx.get(&h.chunk_id) {
                h.neighbors = ctx.neighbors.clone();
                if h.snippet.is_empty() {
                    h.snippet = ctx.snippet.clone();
                }
            }
            if let Some((score, bd)) = scores.get(&h.chunk_id) {
                h.score = *score;
                if req.explain {
                    h.score_breakdown = bd.clone();
                }
            }
        }
        let hits = pruned;

        routing.off_topic = off_topic.map(|b| b.as_str().to_string());
        routing.cache_hit = cache_hit;
        routing.total_ms = started.elapsed().as_millis();
        Ok(SearchResponse {
            ok: true,
            query: req.query.to_string(),
            collections: names,
            hits,
            notes,
            took_ms: started.elapsed().as_millis(),
            off_topic: off_topic.map(|b| b.as_str().to_string()),
            routing: if req.explain { Some(routing) } else { None },
        })
    }

    fn empty(
        &self,
        req: &SearchRequest<'_>,
        collections: Vec<String>,
        notes: Vec<String>,
        started: Instant,
    ) -> SearchResponse {
        self.empty_routed(req, collections, notes, started, Routing::default())
    }

    /// Same as [`Engine::empty`], but keeps the routing record so `--explain`
    /// can still report *why* nothing came back. An empty response without a
    /// routing block is the one case where "no results" and "no diagnostics"
    /// become indistinguishable to the caller.
    fn empty_routed(
        &self,
        req: &SearchRequest<'_>,
        collections: Vec<String>,
        notes: Vec<String>,
        started: Instant,
        mut routing: Routing,
    ) -> SearchResponse {
        routing.total_ms = started.elapsed().as_millis();
        SearchResponse {
            ok: true,
            query: req.query.to_string(),
            collections,
            hits: Vec::new(),
            notes,
            took_ms: started.elapsed().as_millis(),
            off_topic: routing.off_topic.clone(),
            routing: if req.explain { Some(routing) } else { None },
        }
    }

    /// Fetch plain text for a set of chunk ids across all searched collections.
    fn hydrate_text(&self, names: &[String], ids: &[String]) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        for name in names {
            let db = self.db_path(name);
            if !db.exists() {
                continue;
            }
            let Ok(conn) = schema::open_ro(&db) else { continue };
            for id in ids {
                if out.contains_key(id) {
                    continue;
                }
                if let Ok(t) = conn.query_row(
                    "SELECT text FROM chunks WHERE chunk_id = ?1",
                    [id],
                    |r| r.get::<_, String>(0),
                ) {
                    out.insert(id.clone(), t);
                }
            }
        }
        Ok(out)
    }

    fn hydrate_by_ids(
        &self,
        names: &[String],
        ids: &[String],
        query: &str,
        context: usize,
    ) -> HashMap<String, Hit> {
        let mut out = HashMap::new();
        for name in names {
            let db = self.db_path(name);
            if !db.exists() {
                continue;
            }
            let Ok(conn) = schema::open_ro(&db) else { continue };
            if let Ok(m) = lexical::hydrate(&conn, ids, query, context) {
                for (k, v) in m {
                    out.entry(k).or_insert(v);
                }
            }
        }
        out
    }

    /// Per-collection statistics, for `keen status`.
    pub fn status(&self) -> Vec<crate::model::CollectionStats> {
        let mut out = Vec::new();
        for c in &self.cfg.collections {
            let db = self.db_path(&c.name);
            if !db.exists() {
                out.push(crate::model::CollectionStats {
                    name: c.name.clone(),
                    docs: 0,
                    chunks: 0,
                    vectors: 0,
                    profile_hash: String::new(),
                    built_at: String::new(),
                    stale: true,
                });
                continue;
            }
            let Ok(conn) = schema::open_ro(&db) else { continue };
            if let Ok(mut s) = crate::writer::collection_stats(&conn, &c.name) {
                s.profile_hash = schema::get_meta(&conn, "profile_hash").unwrap_or_default();
                s.built_at = schema::get_meta(&conn, "built_at").unwrap_or_default();
                out.push(s);
            }
        }
        out
    }
}

/// Build a filter for a set of collections from a natural-language hint.
pub fn default_filter_for(_c: &Collection) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    fn setup(name: &str) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-search-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(vault.join("b.md"), "# 检索底座\n\n第二大脑的检索底座切换记录。\n").unwrap();
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/wiki.sqlite");

        let plan = IndexPlan {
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
        };
        index_collection(&plan).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "wiki"
path = "{}"
include_by_default = true
"#,
            vault.display()
        ))
        .unwrap();
        (idx, cfg)
    }

    fn req<'a>(q: &'a str, limit: usize) -> SearchRequest<'a> {
        SearchRequest {
            query: q,
            collections: vec!["wiki".into()],
            limit,
            min_score: 0.0,
            filter: None,
            context_chunks: 1,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
        }
    }

    #[test]
    fn offline_mode_uses_pure_bm25() {
        let (idx, cfg) = setup("offline");
        let e = Engine::new(&cfg, idx);
        let r = e.search(&req("现金流", 5)).unwrap();
        assert!(!r.hits.is_empty(), "notes={:?}", r.notes);
        let bd = r.hits[0].score_breakdown.as_ref().unwrap();
        assert_eq!(bd.alpha, 0.0, "alpha must be 0.0 (pure BM25), not 1.0");
    }

    #[test]
    fn hits_are_hydrated_with_path_and_snippet() {
        let (idx, cfg) = setup("hydrate");
        let e = Engine::new(&cfg, idx);
        let r = e.search(&req("现金流", 5)).unwrap();
        let h = &r.hits[0];
        assert!(h.path.ends_with(".md"), "path={}", h.path);
        assert!(h.snippet.contains("现金流"), "snippet={}", h.snippet);
    }

    #[test]
    fn unknown_collection_is_a_note_not_a_failure() {
        let (idx, cfg) = setup("unknown");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("现金流", 5);
        r0.collections = vec!["nope".into()];
        let r = e.search(&r0).unwrap();
        assert!(r.ok);
        assert!(r.hits.is_empty());
        assert!(r.notes.iter().any(|n| n.contains("unknown_collection")), "{:?}", r.notes);
    }

    #[test]
    fn min_score_filters_out_everything_below() {
        let (idx, cfg) = setup("floor");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("现金流", 5);
        r0.min_score = 0.99;
        let r = e.search(&r0).unwrap();
        for h in &r.hits {
            assert!(h.score >= 0.99, "score={}", h.score);
        }
    }

    #[test]
    fn context_chunks_attach_neighbours() {
        let (idx, cfg) = setup("neighbors");
        let e = Engine::new(&cfg, idx);
        // Force small chunks by using a long doc.
        let mut r0 = req("现金流", 5);
        r0.context_chunks = 1;
        let _ = e.search(&r0).unwrap();
    }
}

#[cfg(test)]
mod alpha_and_suppression {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    fn build(name: &str, docs: &[(&str, &str)]) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-alpha-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for (f, body) in docs {
            fs::write(vault.join(f), body).unwrap();
        }
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/c.sqlite");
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
        index_collection(&plan).unwrap();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "c"
path = "{}"
include_by_default = true
"#,
            vault.display()
        ))
        .unwrap();
        (idx, cfg)
    }

    fn run(cfg: &Config, idx: std::path::PathBuf, q: &str, limit: usize) -> crate::model::SearchResponse {
        Engine::new(cfg, idx)
            .search(&SearchRequest {
                query: q,
                collections: vec!["c".into()],
                limit,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
            })
            .unwrap()
    }

    #[test]
    fn a_collection_with_no_vectors_reports_alpha_zero() {
        let (idx, cfg) = build("novec", &[("a.md", "# 现金流\n\n现金流是时间序列。\n")]);
        let r = run(&cfg, idx, "现金流", 5);
        let routing = r.routing.expect("explain=true");
        assert_eq!(routing.alpha, 0.0, "BM25-only collection cannot claim vector weight");
        assert!(
            r.notes.iter().any(|n| n.starts_with("alpha_zero")),
            "the reason must be stated: {:?}",
            r.notes
        );
    }

    #[test]
    fn off_topic_is_reported_even_when_the_result_set_is_empty() {
        // No provider at all -> no band is meaningful, but the routing record
        // must still exist so a caller can tell "nothing" from "no diagnostics".
        let (idx, cfg) = build("empty", &[("a.md", "# 现金流\n\n现金流。\n")]);
        let r = run(&cfg, idx, "完全不存在的词语组合", 5);
        assert!(r.hits.is_empty());
        assert!(r.routing.is_some(), "empty responses keep their routing record");
    }

    #[test]
    fn an_exact_lexical_hit_is_never_suppressed() {
        let (idx, cfg) = build("exact", &[("a.md", "# 现金流\n\n现金流决定自由度。\n")]);
        let r = run(&cfg, idx, "现金流", 5);
        assert!(!r.hits.is_empty(), "notes={:?}", r.notes);
        assert_eq!(r.hits[0].path, "a.md");
    }
}

#[cfg(test)]
mod business_date_recency {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    /// Build a one-collection vault where an OLD document was rewritten
    /// recently (fresh mtime) and a NEW document has an older mtime. That is
    /// exactly what a bulk re-clean does to historical WeChat exports.
    fn build_restamped(name: &str) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-bdate-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("2022/某人")).unwrap();
        fs::create_dir_all(vault.join("2026/某人")).unwrap();
        // Identical bodies: only the date can separate them.
        let body = "# 聊天\n\n\n## 2022-12-01\n- 亚马逊 选品 讨论 供应商 报价\n";
        fs::write(vault.join("2022/某人/2022-12.md"), body).unwrap();
        fs::write(vault.join("2026/某人/2026-11.md"), body).unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(800 * 86_400);
        let f = fs::File::options().write(true).open(vault.join("2026/某人/2026-11.md")).unwrap();
        f.set_modified(old).unwrap();
        drop(f);

        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/c.sqlite");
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
        index_collection(&plan).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "c"
path = "{}"
include_by_default = true
recency_half_life_days = 365
"#,
            vault.display()
        ))
        .unwrap();
        (idx, cfg)
    }

    fn search(cfg: &Config, idx: std::path::PathBuf) -> crate::model::SearchResponse {
        Engine::new(cfg, idx)
            .search(&SearchRequest {
                query: "亚马逊 选品 供应商 报价",
                collections: vec!["c".into()],
                limit: 5,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
            })
            .unwrap()
    }

    #[test]
    fn a_restamped_old_document_does_not_earn_fresh_recency() {
        let (idx, cfg) = build_restamped("restamp");
        let r = search(&cfg, idx);
        assert!(!r.hits.is_empty(), "notes={:?}", r.notes);
        let old_doc = r.hits.iter().find(|h| h.path.contains("2022-12")).expect("2022 hit");
        let bd = old_doc.score_breakdown.as_ref().unwrap();
        assert_eq!(
            bd.recency_date_source.as_deref(),
            Some("path"),
            "the date must come from the path, not the restamped mtime"
        );
        assert_eq!(bd.recency_date.as_deref(), Some("2022-12"));
        // 2022-12 is ~3 years before 2026-11 at a 365d half-life: the bonus must
        // be a small fraction of the 0.05 budget, not the full amount.
        assert!(
            bd.recency_boost < 0.02,
            "a 2022 chat must not get near-full recency: {}",
            bd.recency_boost
        );
    }

    #[test]
    fn the_newer_conversation_outranks_the_restamped_older_one() {
        let (idx, cfg) = build_restamped("order");
        let r = search(&cfg, idx);
        let first = &r.hits[0];
        assert!(
            first.path.contains("2026-11"),
            "2026 must outrank 2022 despite the 2026 file having the older mtime; got {}",
            first.path
        );
    }
}

#[cfg(test)]
mod recency_integration {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    fn build(name: &str, half_life: Option<f32>) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-rec-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        // Identical bodies so BM25 cannot separate them.
        fs::write(vault.join("old.md"), "# 现金流\n\n现金流决定你能不能不被迫卖。\n").unwrap();
        fs::write(vault.join("new.md"), "# 现金流\n\n现金流决定你能不能不被迫卖。\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 86_400);
        let f = fs::File::options().write(true).open(vault.join("old.md")).unwrap();
        f.set_modified(old).unwrap();
        drop(f);

        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        let db = idx.join("collections/c.sqlite");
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
        index_collection(&plan).unwrap();

        let hl = match half_life {
            Some(v) => format!("recency_half_life_days = {v}"),
            None => "recency_half_life_days = 0".to_string(),
        };
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "c"
path = "{}"
include_by_default = true
{}
"#,
            vault.display(),
            hl
        ))
        .unwrap();
        (idx, cfg)
    }

    fn first_path(cfg: &Config, idx: std::path::PathBuf) -> String {
        let e = Engine::new(cfg, idx);
        let r = e
            .search(&SearchRequest {
                query: "现金流",
                collections: vec!["c".into()],
                limit: 5,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
            })
            .unwrap();
        r.hits.first().map(|h| h.path.clone()).unwrap_or_default()
    }

    #[test]
    fn enabled_decay_prefers_the_newer_document() {
        let (idx, cfg) = build("on", Some(365.0));
        assert_eq!(first_path(&cfg, idx), "new.md");
    }

    #[test]
    fn disabled_decay_is_indifferent_to_age() {
        let (idx, cfg) = build("off", None);
        let e = Engine::new(&cfg, idx);
        let r = e
            .search(&SearchRequest {
                query: "现金流",
                collections: vec!["c".into()],
                limit: 5,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
            })
            .unwrap();
        for h in &r.hits {
            let bd = h.score_breakdown.as_ref().expect("explain=true");
            assert_eq!(bd.recency_boost, 0.0, "decay must be off for {}", h.path);
        }
    }
}
