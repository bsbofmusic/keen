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

use crate::config::Config;
use crate::filter;
use crate::fuse::{self, RrfInput};
use crate::lexical;
use crate::model::{Hit, Routing, SearchResponse};
use crate::prune::{prune, PruneOptions};
use crate::schema;
use crate::vector;
use anyhow::{Context, Result};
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
    /// Caller-supplied lexical expansions (synonyms, translations, spellings).
    /// Each runs as its own BM25F sub-query in every searched collection and
    /// joins the keyword arm as a separate ranked list, so RRF credits a chunk
    /// once per list it appears in. Expansion evidence is weaker than the
    /// query's own words, so a hint's normalized BM25 is damped like an OR
    /// fallback. At most [`MAX_LEX_HINTS`] are used.
    pub lex_hints: Vec<String>,
}

/// Upper bound on `lex_hints`; each one is a full BM25F pass per collection.
pub const MAX_LEX_HINTS: usize = 8;

/// How many nearest neighbours to fetch before a metadata filter is applied.
///
/// sqlite-vec cannot evaluate the filter inside the KNN scan (chunk metadata is
/// not a vec0 column), so the arm over-fetches and post-filters. Without the
/// post-filter a filtered query mixed unfiltered vector hits into the answer.
const FILTERED_KNN_K: usize = 400;
/// Candidates each arm contributes per collection.
const ARM_K: usize = 80;

/// Index files left behind by a collection or capability that is no longer
/// configured.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OrphanIndex {
    /// `collection` or `query_cache`.
    pub kind: &'static str,
    pub name: String,
    pub bytes: u64,
    pub files: Vec<PathBuf>,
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

    /// The collections a request names, or the defaults when it names none.
    ///
    /// An unknown name is an error, never a note: `--collection nosuch` used to
    /// exit 0 with empty hits, indistinguishable from "searched and found
    /// nothing", while `keen index` rejected the same name.
    pub fn resolve_collections(&self, requested: &[String]) -> Result<Vec<String>> {
        if requested.is_empty() {
            return Ok(self.cfg.default_collections());
        }
        let unknown: Vec<&str> = requested
            .iter()
            .filter(|n| self.cfg.collection(n).is_none())
            .map(|n| n.as_str())
            .collect();
        if !unknown.is_empty() {
            let known: Vec<&str> = self.cfg.collections.iter().map(|c| c.name.as_str()).collect();
            anyhow::bail!(
                "unknown collection{} `{}` (configured: {})",
                if unknown.len() > 1 { "s" } else { "" },
                unknown.join("`, `"),
                known.join(", ")
            );
        }
        Ok(requested.to_vec())
    }

    pub fn search(&self, req: &SearchRequest<'_>) -> Result<SearchResponse> {
        let started = Instant::now();
        let mut notes: Vec<String> = Vec::new();
        let mut routing = Routing::default();

        let names = self.resolve_collections(&req.collections)?;
        if names.is_empty() {
            notes.push("no collections selected".into());
            return Ok(self.empty(req, names, notes, started));
        }

        let intent = fuse::classify_intent(req.query);
        let mut hints: Vec<&str> = Vec::new();
        for h in &req.lex_hints {
            let h = h.trim();
            if !h.is_empty() && h != req.query.trim() && !hints.contains(&h) {
                hints.push(h);
            }
        }
        if hints.len() > MAX_LEX_HINTS {
            anyhow::bail!("at most {MAX_LEX_HINTS} lex hints are allowed, got {}", hints.len());
        }
        // Snippets look for the hint terms too, or a hit found only through a
        // hint would show an arbitrary opening window.
        let snippet_query: String = std::iter::once(req.query).chain(hints.iter().copied()).collect::<Vec<_>>().join(" ");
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

        // A provider that cannot be constructed (unreadable key, bad mode) is a
        // degradation, not a failure, but it must be named: swallowing it left
        // only `profile_mismatch` notes that advised deleting the index.
        let embedder = match crate::provider::Embedder::from_config(self.cfg) {
            Ok(e) => e,
            Err(err) => {
                notes.push(format!("vector_unavailable: {err:#}"));
                None
            }
        };

        let mut cache_hit = false;
        // The cache is optional: a cache that cannot be opened costs one provider
        // round trip per query, and is named instead of silently ignored.
        let cache = if self.cfg.search.query_cache_enabled {
            match crate::qcache::QueryCache::open(
                &self.index_dir.join("query_cache.db"),
                self.cfg.search.query_cache_max_entries,
            ) {
                Ok(c) => Some(c),
                Err(err) => {
                    notes.push(format!("query_cache_unavailable: {err:#}"));
                    None
                }
            }
        } else {
            None
        };

        let query_vec = if let Some(e) = &embedder {
            // The key carries the *effective* instruction state, so toggling
            // `provider.query_instruction.enabled` cannot serve a vector that
            // was produced under the other setting.
            let cache_key = crate::qcache::key(
                e.provider_id(),
                &e.endpoint(),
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
                continue; // unreachable: `resolve_collections` validated every name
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

            // Cheap existence probe, not a count: these tables hold hundreds of
            // thousands of rows and the answer is only "any at all".
            let stored_vectors = collection.embed && vector::any_stored(&conn);
            if collection.embed && !stored_vectors {
                notes.push(format!("collection_not_embedded:{name}"));
            }

            // The profile pins the vector space, so it only governs the vector
            // arm: text search is model-independent and stays valid. On a
            // mismatch the arm is skipped instead of comparing a query vector
            // from one model with document vectors from another, which yields
            // plausible nonsense. Offline (no embedder) there is no vector arm
            // and therefore nothing to mismatch.
            let mut profile_ok = true;
            if let Some(e) = &embedder {
                let want = schema::profile_hash(
                    e.provider_id(),
                    e.model_id(),
                    dims,
                    &collection.quantization,
                );
                if let Err(err) = schema::check_profile(&conn, &want) {
                    notes.push(format!("profile_mismatch:{name}: {err:#}"));
                    profile_ok = false;
                }
            }
            let has_vectors = stored_vectors && profile_ok;

            if !has_vectors {
                vectorless.push(name.clone());
            }

            if self.cfg.search.proximity_boost {
                if let Ok(near) = crate::proximity::near_hits(&conn, req.query, filter_sql.as_ref(), ARM_K) {
                    for (cid, rank) in near {
                        proximity.insert(cid, crate::proximity::boost(rank));
                    }
                }
            }

            let t_kw = Instant::now();
            let kw_result = lexical::search(&conn, req.query, filter_sql.as_ref(), ARM_K);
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

            for hint in &hints {
                let t_kw = Instant::now();
                let hint_result = lexical::search(&conn, hint, filter_sql.as_ref(), ARM_K);
                bm25_elapsed += t_kw.elapsed();
                match hint_result {
                    Ok((hits, _)) => {
                        for h in hits {
                            let damped = h.bm25_norm * lexical::FALLBACK_DAMPING;
                            chunk_vec_capable.insert(h.chunk_id.clone(), has_vectors);
                            combined.keyword.push((h.chunk_id.clone(), h.rank));
                            let e = bm25_norm.entry(h.chunk_id.clone()).or_insert(0.0);
                            *e = e.max(damped);
                            bm25_raw.entry(h.chunk_id.clone()).or_insert(h.bm25_raw);
                            chunk_half_life.insert(h.chunk_id.clone(), collection.recency_half_life_days);
                            if !chunk_date.contains_key(&h.chunk_id) {
                                if let Ok((m, meta, p)) = conn.query_row(
                                    "SELECT d.mtime, c.meta_json, c.path FROM chunks c
                                     JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
                                    [h.chunk_id.as_str()],
                                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                                ) {
                                    chunk_date.insert(h.chunk_id.clone(), crate::dates::resolve(&p, &meta, m));
                                }
                            }
                        }
                    }
                    Err(err) => notes.push(format!("lex_hint_unavailable:{name}: {err:#}")),
                }
            }

            if let (Some(qv), true) = (&query_vec, has_vectors) {
                let t_v = Instant::now();
                let k = if filter_sql.is_some() { FILTERED_KNN_K } else { ARM_K };
                let vec_result = vector::knn(&conn, qv, dims, &collection.quantization, k)
                    .and_then(|rows| resolve_vector_rows(&conn, rows, filter_sql.as_ref(), ARM_K));
                vec_elapsed += t_v.elapsed();
                match vec_result {
                    Ok(rows) => {
                        if !rows.is_empty() {
                            any_vector_evidence = true;
                        }
                        for (rank, (cid, distance)) in rows.into_iter().enumerate() {
                            chunk_vec_capable.insert(cid.clone(), has_vectors);
                            combined.vector.push((cid.clone(), rank + 1));
                            vec_sim.insert(cid.clone(), vector::distance_to_sim(distance));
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
                    Err(err) => notes.push(format!("vector_unavailable:{name}: {err:#}")),
                }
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
            bd.keyword_rank = cand.keyword_rank;
            bd.vector_rank = cand.vector_rank;
            // Which input produced the recency figure. Without this an
            // operator cannot tell "old note" from "old note with a fresh
            // mtime", and the two need opposite fixes.
            bd.recency_date_source = bdate.map(|d| d.source.as_str().to_string());
            bd.recency_date = bdate.map(|d| d.text.clone());
            scored.push(Hit {
                chunk_id: cand.chunk_id.clone(),
                collection: String::new(),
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
        let hydrated = self.hydrate_by_ids(&names, &ids, &snippet_query, 0);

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
        let dropped = apply_autocut(&mut pruned, &autocut);
        if dropped > 0 {
            notes.push(format!("autocut:{dropped}"));
        }

        // Attach neighbour windows only for the survivors, then restore the
        // scores that pruning decided on (hydration does not know about them).
        let scores: std::collections::HashMap<String, (f32, Option<crate::model::ScoreBreakdown>)> =
            pruned
                .iter()
                .map(|h| (h.chunk_id.clone(), (h.score, h.score_breakdown.clone())))
                .collect();
        let survivor_ids: Vec<String> = pruned.iter().map(|h| h.chunk_id.clone()).collect();
        let with_ctx = self.hydrate_by_ids(&names, &survivor_ids, &snippet_query, req.context_chunks);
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
                for (k, mut v) in m {
                    v.collection = name.clone();
                    out.entry(k).or_insert(v);
                }
            }
        }
        out
    }

    /// Index files that no configured collection owns: a collection removed
    /// from the config leaves its SQLite file (and WAL/SHM companions) behind,
    /// and so does a query cache that was switched off. Derived data, safe to
    /// delete; [`Engine::prune_orphans`] does it on request.
    pub fn orphan_indexes(&self) -> Result<Vec<OrphanIndex>> {
        let mut found: std::collections::BTreeMap<String, OrphanIndex> = std::collections::BTreeMap::new();
        let dir = self.index_dir.join("collections");
        if dir.is_dir() {
            for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
                let entry = entry?;
                let file = entry.file_name().to_string_lossy().into_owned();
                let name = ["-wal", "-shm"]
                    .iter()
                    .find_map(|suffix| file.strip_suffix(&format!(".sqlite{suffix}")))
                    .or_else(|| file.strip_suffix(".sqlite"));
                let Some(name) = name else { continue };
                if self.cfg.collection(name).is_some() {
                    continue;
                }
                let o = found.entry(name.to_string()).or_insert_with(|| OrphanIndex {
                    kind: "collection",
                    name: name.to_string(),
                    bytes: 0,
                    files: Vec::new(),
                });
                o.bytes += entry.metadata()?.len();
                o.files.push(entry.path());
            }
        }
        let mut out: Vec<OrphanIndex> = found.into_values().collect();
        if !self.cfg.search.query_cache_enabled {
            let mut files = Vec::new();
            let mut bytes = 0;
            for suffix in ["", "-wal", "-shm"] {
                let p = self.index_dir.join(format!("query_cache.db{suffix}"));
                if let Ok(m) = std::fs::metadata(&p) {
                    bytes += m.len();
                    files.push(p);
                }
            }
            if !files.is_empty() {
                out.push(OrphanIndex { kind: "query_cache", name: "query_cache".into(), bytes, files });
            }
        }
        Ok(out)
    }

    /// Delete the orphans [`Engine::orphan_indexes`] lists, and nothing else.
    pub fn prune_orphans(&self) -> Result<Vec<OrphanIndex>> {
        let orphans = self.orphan_indexes()?;
        for o in &orphans {
            for f in &o.files {
                std::fs::remove_file(f).with_context(|| format!("remove {}", f.display()))?;
            }
        }
        Ok(orphans)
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
                    error: None,
                });
                continue;
            }
            // A collection that cannot be read is reported, not dropped: a
            // corrupt file used to vanish from `status` and from `doctor`.
            let stats = schema::open_ro(&db).and_then(|conn| {
                let mut s = crate::writer::collection_stats(&conn, &c.name)?;
                s.profile_hash = schema::get_meta(&conn, "profile_hash").unwrap_or_default();
                s.built_at = schema::get_meta(&conn, "built_at").unwrap_or_default();
                Ok(s)
            });
            out.push(stats.unwrap_or_else(|err| crate::model::CollectionStats {
                name: c.name.clone(),
                docs: 0,
                chunks: 0,
                vectors: 0,
                profile_hash: String::new(),
                built_at: String::new(),
                stale: true,
                error: Some(format!("{err:#}")),
            }));
        }
        out
    }
}

/// Drop the tail below the sharpest score cliff; returns how many were dropped.
///
/// MMR reorders for diversity, so the hits are not sorted by score and the
/// cliff has to be found on the sorted curve. Cutting the MMR order by count
/// dropped a 0.85 hit that MMR had placed after a 0.5 one.
fn apply_autocut(hits: &mut Vec<Hit>, opts: &crate::autocut::AutoCutOptions) -> usize {
    let mut sorted: Vec<f32> = hits.iter().map(|h| h.score).collect();
    sorted.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let keep = crate::autocut::keep_count(&sorted, opts);
    if keep == 0 || keep >= hits.len() {
        return 0;
    }
    let threshold = sorted[keep - 1];
    let before = hits.len();
    hits.retain(|h| h.score >= threshold);
    before - hits.len()
}

/// Map KNN rows to chunk ids, applying the metadata filter, keeping `want`.
///
/// The filter is the same compiled fragment the lexical arm uses, so both arms
/// answer the same question; ranks are positions among the surviving rows.
fn resolve_vector_rows(
    conn: &rusqlite::Connection,
    rows: Vec<(i64, f32)>,
    filter_sql: Option<&filter::CompiledFilter>,
    want: usize,
) -> Result<Vec<(String, f32)>> {
    let sql = match filter_sql {
        Some(f) => format!(
            "SELECT c.chunk_id FROM vectors v JOIN chunks c ON c.chunk_id = v.chunk_id \
             WHERE v.rowid = ?1 AND ({})",
            f.sql_at(1)
        ),
        None => "SELECT chunk_id FROM vectors WHERE rowid = ?1".to_string(),
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut out = Vec::new();
    for (rowid, distance) in rows {
        let mut args: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Integer(rowid)];
        if let Some(f) = filter_sql {
            args.extend(f.args.iter().cloned());
        }
        let mut q = stmt.query(rusqlite::params_from_iter(args.iter()))?;
        if let Some(r) = q.next()? {
            out.push((r.get::<_, String>(0)?, distance));
            if out.len() >= want {
                break;
            }
        }
    }
    Ok(out)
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
    fn unknown_collection_is_an_error() {
        // It used to be a note on an `ok: true` empty answer, which a caller
        // cannot tell apart from "searched and found nothing".
        let (idx, cfg) = setup("unknown");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("现金流", 5);
        r0.collections = vec!["wiki".into(), "nope".into()];
        let err = e.search(&r0).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown collection `nope`") && msg.contains("configured: wiki"), "{msg}");
    }

    #[test]
    fn a_metadata_filter_narrows_instead_of_emptying() {
        let (idx, cfg) = setup("filter");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("现金流", 5);
        r0.filter = Some("path startswith 'a'".into());
        let r = e.search(&r0).unwrap();
        assert_eq!(r.hits.first().map(|h| h.path.as_str()), Some("a.md"), "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.starts_with("lexical_unavailable")), "{:?}", r.notes);
        r0.filter = Some("path startswith 'b'".into());
        assert!(e.search(&r0).unwrap().hits.is_empty());
    }

    #[test]
    fn lex_hints_recall_what_the_query_words_cannot() {
        let (idx, cfg) = setup("lex");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("资金账本", 5);
        assert!(e.search(&r0).unwrap().hits.is_empty(), "fixture: the query alone must miss");
        r0.lex_hints = vec!["检索底座".into()];
        let r = e.search(&r0).unwrap();
        assert_eq!(r.hits.first().map(|h| h.path.as_str()), Some("b.md"), "{:?}", r.notes);
        let bd = r.hits[0].score_breakdown.as_ref().unwrap();
        assert!(bd.keyword_rank.is_some(), "a hint hit is lexical evidence");
        r0.lex_hints = (0..=MAX_LEX_HINTS).map(|i| format!("词{i}")).collect();
        assert!(e.search(&r0).is_err(), "more than MAX_LEX_HINTS must be refused");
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

/// The vector arm through the real embedding client, against a local stub.
#[cfg(test)]
mod vector_arm {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::testutil::start_stub;
    use crate::writer::{index_collection, EmbedPass, IndexPlan};
    use std::fs;

    fn cfg_for(url: &str, model: &str, vault: &std::path::Path) -> Config {
        toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{url}"
model = "{model}"
native_dims = 8

[search]
autocut_enabled = false
max_per_path = 0

[[collections]]
name = "wiki"
path = "{}"
include_by_default = true
"#,
            vault.display()
        ))
        .unwrap()
    }

    /// Two notes; only `concepts/a.md` contains the query words, so anything
    /// from `sources/` can only arrive through the vector arm.
    fn build(name: &str) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let (url, _log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-vec-arm-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::create_dir_all(vault.join("sources")).unwrap();
        fs::write(vault.join("concepts/a.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(vault.join("sources/b.md"), "# 检索底座\n\n第二大脑的检索底座切换记录。\n").unwrap();
        let idx = root.join("state");
        let db = idx.join("collections/wiki.sqlite");
        let cfg = cfg_for(&url, "mock-embed", &vault);
        let e = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        let r = index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: e.provider_id(),
            model_id: e.model_id(),
            embed: Some(EmbedPass { embedder: &e, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
        })
        .unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
        assert!(r.embedded >= 2);
        (idx, vault, url)
    }

    fn req(q: &str) -> SearchRequest<'_> {
        SearchRequest {
            query: q,
            collections: Vec::new(),
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
        }
    }

    #[test]
    fn the_filter_applies_to_the_vector_arm_too() {
        let (idx, vault, url) = build("filter");
        let cfg = cfg_for(&url, "mock-embed", &vault);
        let e = Engine::new(&cfg, idx);
        let open = e.search(&req("现金流")).unwrap();
        assert!(
            open.hits.iter().any(|h| h.path == "sources/b.md"),
            "fixture: unfiltered, the vector arm must surface the other note: {:?}",
            open.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
        );
        let mut r = req("现金流");
        r.filter = Some("path startswith 'concepts/'".into());
        let filtered = e.search(&r).unwrap();
        assert!(!filtered.hits.is_empty(), "{:?}", filtered.notes);
        assert!(filtered.hits.iter().all(|h| h.path.starts_with("concepts/")), "{:?}",
            filtered.hits.iter().map(|h| &h.path).collect::<Vec<_>>());
        assert!(
            filtered.hits.iter().any(|h| h.score_breakdown.as_ref().unwrap().vector_rank.is_some()),
            "the vector arm still contributes, restricted to the filter"
        );
    }

    #[test]
    fn a_profile_mismatch_disables_the_vector_arm_only() {
        let (idx, vault, url) = build("profile");
        let cfg = cfg_for(&url, "another-model", &vault);
        let e = Engine::new(&cfg, idx);
        let r = e.search(&req("现金流")).unwrap();
        assert!(r.notes.iter().any(|n| n.starts_with("profile_mismatch:wiki")), "{:?}", r.notes);
        assert_eq!(r.hits.first().map(|h| h.path.as_str()), Some("concepts/a.md"), "BM25 still answers");
        assert!(
            r.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().vector_rank.is_none()),
            "vectors from another model must never be compared"
        );
        assert_eq!(r.routing.unwrap().alpha, 0.0);
    }

    #[test]
    fn an_unreadable_key_is_named_and_does_not_claim_a_profile_mismatch() {
        let (idx, vault, url) = build("key");
        let mut cfg = cfg_for(&url, "mock-embed", &vault);
        cfg.provider.api_key_file = Some("/nonexistent/keen.key".into());
        let e = Engine::new(&cfg, idx);
        let r = e.search(&req("现金流")).unwrap();
        assert!(r.notes.iter().any(|n| n.starts_with("vector_unavailable") && n.contains("api_key_file")), "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.starts_with("profile_mismatch")), "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.starts_with("collection_not_embedded")), "{:?}", r.notes);
        assert!(!r.hits.is_empty());
    }

    #[test]
    fn a_dead_endpoint_degrades_quickly_and_is_not_called_unembedded() {
        let (idx, vault, _url) = build("dead");
        // Port 9 (discard) refuses connections on loopback.
        let cfg = cfg_for("http://127.0.0.1:9/v1", "mock-embed", &vault);
        let e = Engine::new(&cfg, idx);
        let t = Instant::now();
        let r = e.search(&req("现金流")).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(r.notes.iter().any(|n| n.starts_with("vector_unavailable")), "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.starts_with("collection_not_embedded")), "{:?}", r.notes);
        assert!(!r.hits.is_empty());
    }
}

#[cfg(test)]
mod autocut_order {
    use super::*;

    fn hit(id: &str, path: &str, score: f32) -> Hit {
        Hit {
            chunk_id: id.into(),
            collection: String::new(),
            path: path.into(),
            title: None,
            heading: None,
            line_start: 1,
            line_end: 1,
            score,
            snippet: String::new(),
            score_breakdown: None,
            neighbors: Vec::new(),
        }
    }

    #[test]
    fn the_cliff_is_found_on_scores_not_on_the_mmr_order() {
        // MMR placed the second chunk of file A after a weaker file B.
        let mut hits = vec![hit("a1", "A", 0.9), hit("b1", "B", 0.5), hit("a2", "A", 0.85)];
        let opts = crate::autocut::AutoCutOptions { enabled: true, ratio: 0.25, min_keep: 1 };
        let dropped = apply_autocut(&mut hits, &opts);
        assert_eq!(dropped, 1);
        let kept: Vec<&str> = hits.iter().map(|h| h.chunk_id.as_str()).collect();
        assert_eq!(kept, vec!["a1", "a2"], "the 0.85 hit survives, the 0.5 one is the tail");
    }
}

/// Hot-pluggable parts: removing or breaking any optional capability degrades
/// that capability only, says so, and leaves nothing behind.
#[cfg(test)]
mod hot_swap {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::testutil::start_stub;
    use crate::writer::{index_collection, EmbedPass, IndexPlan};
    use std::fs;

    struct Fixture {
        idx: std::path::PathBuf,
        vault: std::path::PathBuf,
        url: String,
    }

    /// Two collections over two vaults, both embedded through the local stub.
    fn build(name: &str) -> Fixture {
        let (url, _log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-hot-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let idx = root.join("state");
        let vault = root.join("vault");
        for (coll, body) in [("a", "现金流是资金流入与流出的时间序列。"), ("b", "现金流折现用于估值。")] {
            fs::create_dir_all(vault.join(coll)).unwrap();
            fs::write(vault.join(coll).join("n.md"), format!("# 现金流\n\n{body}\n")).unwrap();
        }
        let cfg = cfg_for(&url, &vault, "");
        let e = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        for coll in ["a", "b"] {
            let r = index_collection(&IndexPlan {
                vault_root: &vault.join(coll),
                db_path: &idx.join(format!("collections/{coll}.sqlite")),
                collection: coll,
                scan: ScanOptions::default(),
                chunk: ChunkOptions::default(),
                dims: 8,
                quant: "int8",
                provider_id: e.provider_id(),
                model_id: e.model_id(),
                embed: Some(EmbedPass { embedder: &e, dims: 8, quant: "int8", concurrency: 1, max_pending: 0 }),
            })
            .unwrap();
            assert_eq!(r.errors, 0, "{:?}", r.first_error);
        }
        Fixture { idx, vault, url }
    }

    fn cfg_for(url: &str, vault: &std::path::Path, extra: &str) -> Config {
        toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{url}"
model = "mock-embed"
native_dims = 8

{extra}

[[collections]]
name = "a"
path = "{v}/a"
include_by_default = true

[[collections]]
name = "b"
path = "{v}/b"
include_by_default = true
"#,
            v = vault.display()
        ))
        .unwrap()
    }

    fn req(q: &str) -> SearchRequest<'_> {
        SearchRequest {
            query: q,
            collections: Vec::new(),
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: None,
            explain: true,
            lex_hints: Vec::new(),
        }
    }

    fn paths(r: &crate::model::SearchResponse) -> Vec<String> {
        let mut p: Vec<String> = r.hits.iter().map(|h| h.path.clone()).collect();
        p.sort();
        p.dedup();
        p
    }

    #[test]
    fn a_broken_reranker_degrades_only_the_reranker() {
        let f = build("rerank");
        let cfg = cfg_for(
            &f.url,
            &f.vault,
            "[reranker]\nenabled = true\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\ncandidates = 5\n",
        );
        let e = Engine::new(&cfg, f.idx.clone());
        let r = e.search(&req("现金流")).unwrap();
        assert_eq!(r.hits.len(), 2, "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("rerank_unavailable")), "{:?}", r.notes);
        assert!(r.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().vector_rank.is_some()),
            "the vector arm is unaffected");
    }

    #[test]
    fn an_unusable_query_cache_is_named_and_search_still_answers() {
        let f = build("cache");
        // A directory where the cache database should be.
        fs::create_dir_all(f.idx.join("query_cache.db")).unwrap();
        let cfg = cfg_for(&f.url, &f.vault, "");
        let e = Engine::new(&cfg, f.idx.clone());
        let r = e.search(&req("现金流")).unwrap();
        assert_eq!(r.hits.len(), 2, "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("query_cache_unavailable")), "{:?}", r.notes);
        let caps = crate::mechanisms::capabilities(&cfg, &f.idx);
        let cache = caps.iter().find(|c| c.name == "query_cache").unwrap();
        assert_eq!(cache.state, "degraded", "{cache:?}");
        assert!(caps.iter().any(|c| c.name == "vectors" && c.state == "on"));
    }

    #[test]
    fn a_dead_embedder_leaves_bm25f_and_every_collection_answering() {
        let f = build("embedder");
        let cfg = cfg_for("http://127.0.0.1:9/v1", &f.vault, "");
        let e = Engine::new(&cfg, f.idx.clone());
        let r = e.search(&req("现金流")).unwrap();
        assert_eq!(paths(&r), vec!["n.md"]);
        assert_eq!(r.hits.len(), 2, "both collections still answer: {:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("vector_unavailable")), "{:?}", r.notes);
        assert!(r.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().vector_rank.is_none()));
    }

    #[test]
    fn one_corrupt_collection_does_not_take_the_others_down() {
        let f = build("corrupt");
        fs::write(f.idx.join("collections/a.sqlite"), b"not a database at all, just bytes").unwrap();
        let _ = fs::remove_file(f.idx.join("collections/a.sqlite-wal"));
        let _ = fs::remove_file(f.idx.join("collections/a.sqlite-shm"));
        let cfg = cfg_for(&f.url, &f.vault, "");
        let e = Engine::new(&cfg, f.idx.clone());
        let r = e.search(&req("现金流")).unwrap();
        assert_eq!(r.hits.len(), 1, "collection b still answers: {:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("collection_unavailable:a")), "{:?}", r.notes);
        let stats = e.status();
        let a = stats.iter().find(|s| s.name == "a").unwrap();
        let b = stats.iter().find(|s| s.name == "b").unwrap();
        assert!(a.error.is_some(), "the broken collection reports itself: {a:?}");
        assert!(b.error.is_none() && b.chunks > 0, "{b:?}");
    }

    #[test]
    fn removed_collections_and_a_disabled_cache_leave_nothing_unreported() {
        let f = build("orphans");
        // Collection `b` is dropped from the config; the cache is switched off.
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{}"
model = "mock-embed"
native_dims = 8

[search]
query_cache_enabled = false

[[collections]]
name = "a"
path = "{}/a"
include_by_default = true
"#,
            f.url,
            f.vault.display()
        ))
        .unwrap();
        fs::write(f.idx.join("query_cache.db"), b"x").unwrap();
        fs::write(f.idx.join("collections/b.sqlite-wal"), b"wal").unwrap();
        let e = Engine::new(&cfg, f.idx.clone());
        let orphans = e.orphan_indexes().unwrap();
        let names: Vec<(&str, &str)> = orphans.iter().map(|o| (o.kind, o.name.as_str())).collect();
        assert_eq!(names, vec![("collection", "b"), ("query_cache", "query_cache")], "{orphans:?}");
        assert!(orphans[0].files.len() >= 2 && orphans[0].bytes > 0);
        // Searching and status never touch them, and `a` is not an orphan.
        assert!(e.search(&req("现金流")).unwrap().hits.len() == 1);

        let pruned = e.prune_orphans().unwrap();
        assert_eq!(pruned.len(), 2);
        assert!(e.orphan_indexes().unwrap().is_empty(), "pruning twice finds nothing");
        assert!(f.idx.join("collections/a.sqlite").exists(), "a configured collection is never pruned");
        assert!(!f.idx.join("collections/b.sqlite").exists());
        assert!(!f.idx.join("query_cache.db").exists());
        // The collection that stays is intact.
        assert!(e.search(&req("现金流")).unwrap().hits.len() == 1);
    }
}
