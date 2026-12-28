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
use crate::fuse;
use crate::lexical;
use crate::model::{Hit, Routing, SearchResponse};
use crate::prune::{self, PruneOptions};
use crate::schema;
use crate::vector;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static ACTIVE_SEARCH_WORKERS: AtomicUsize = AtomicUsize::new(0);

// The worker budget below only limits helpers. Each CLI or MCP caller can
// still scan every collection on its own thread. Hold one of four slots
// across the search, sharing the empty lock files with other processes.
// A read-only installation still has the in-process limit.
fn search_slot(dir: &std::path::Path) -> (Option<std::fs::File>, std::sync::MutexGuard<'static, ()>) {
    static SLOTS: [Mutex<()>; 4] = [const { Mutex::new(()) }; 4];
    loop {
        let mut fallback = None;
        let mut busy = false;
        for (i, slot) in SLOTS.iter().enumerate() {
            let path = dir.join(format!(".search-{i}.lock"));
            let file = crate::autosync::open_lock_file(&path, true);
            let guard = match slot.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => { busy |= file.is_ok(); continue; }
            };
            if let Ok(file) = file {
                match crate::autosync::try_lock(&file) {
                    Ok(()) => return (Some(file), guard),
                    Err(std::fs::TryLockError::WouldBlock) => { busy = true; continue; }
                    Err(std::fs::TryLockError::Error(_)) => {}
                }
            }
            fallback = Some(guard);
        }
        if !busy {
            if let Some(guard) = fallback { return (None, guard); }
        }
        drop(fallback);
        // Blocking on a particular file could leave the other three slots idle.
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn available_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

// A snapshot belongs to one collection connection. End it while waiting on
// HTTP so a writer can reclaim its WAL. Compare data_version only on that
// same handle, inside the old and new snapshots, never across connections.
fn pause_read(conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
    let version = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    conn.execute_batch("COMMIT")?;
    Ok(version)
}

fn resume_read(conn: &rusqlite::Connection, version: i64) -> rusqlite::Result<bool> {
    conn.execute_batch("BEGIN DEFERRED")?;
    conn.query_row("PRAGMA data_version", [], |r| Ok(r.get::<_, i64>(0)? == version))
}

struct WorkerBudgetGuard<'a> {
    counter: &'a AtomicUsize,
    reserved: usize,
}

impl Drop for WorkerBudgetGuard<'_> {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.counter.fetch_sub(self.reserved, Ordering::AcqRel);
        }
    }
}

fn acquire_worker_budget(want_helpers: usize) -> (WorkerBudgetGuard<'static>, usize) {
    acquire_worker_budget_on(&ACTIVE_SEARCH_WORKERS, want_helpers)
}

fn acquire_worker_budget_on(
    counter: &AtomicUsize,
    want_helpers: usize,
) -> (WorkerBudgetGuard<'_>, usize) {
    let global_cap = available_cpus().min(4);
    if global_cap <= 1 {
        return (WorkerBudgetGuard { counter, reserved: 0 }, 0);
    }
    loop {
        let cur = counter.load(Ordering::Acquire);
        if cur >= global_cap {
            return (WorkerBudgetGuard { counter, reserved: 0 }, 0);
        }
        let avail = global_cap - cur;
        let helpers = want_helpers.min(avail.saturating_sub(1));
        let reserve = 1 + helpers;
        if counter
            .compare_exchange_weak(cur, cur + reserve, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return (WorkerBudgetGuard { counter, reserved: reserve }, helpers);
        }
    }
}

fn run_work_stealing<F>(work_order: &[usize], granted_helpers: usize, f: F)
where
    F: Fn(usize) + Sync,
{
    if granted_helpers == 0 || work_order.len() <= 1 {
        for &idx in work_order {
            f(idx);
        }
        return;
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..granted_helpers {
            sc.spawn(|| {
                while let Some(&idx) = work_order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    f(idx);
                }
            });
        }
        while let Some(&idx) = work_order.get(next.fetch_add(1, Ordering::Relaxed)) {
            f(idx);
        }
    });
}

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
    /// Per-call retrieval mode. `Lexical` skips the query embedding and the
    /// reranker: a caller asking for BM25F wants the work not done, not merely
    /// a different blend.
    pub mode: crate::switches::Mode,
    /// `true` when the caller explicitly requested `mode` (e.g. `--mode hybrid`).
    /// Explicit `Mode::Hybrid` opts out of the automatic strict-exact lexical
    /// fast path; omitted default mode (`false`) lets unambiguous exact queries
    /// short-circuit before provider construction.
    pub mode_explicit: bool,
    /// Result projection: `Hits` (default) or `Files` (deduplicated per-file
    /// list skipping snippet and neighbour hydration).
    pub view: crate::model::SearchView,
    /// Per-call override of `[search].full_blood`. `None` uses the config.
    pub full_blood: Option<bool>,
}

/// Largest `limit` a search may ask for.
pub const MAX_LIMIT: usize = 50;
/// Largest `context_chunks` a search may ask for.
pub const MAX_CONTEXT_CHUNKS: usize = 3;
/// Upper bound on `lex_hints`; each one is a full BM25F pass per collection.
pub const MAX_LEX_HINTS: usize = 8;

/// Largest query, in bytes, a search accepts.
///
/// An unbounded query is a denial-of-service lever, not a feature: 9 KiB of
/// unspaced CJK pushed the FTS5 bigram tier past 10 s on a 2-vCPU host. The cap
/// is inclusive, and over-long input is refused loudly instead of truncated.
pub const MAX_QUERY_BYTES: usize = 2048;
/// Largest single `lex` hint, in bytes. Same reasoning as [`MAX_QUERY_BYTES`]:
/// each hint becomes its own BM25F sub-query.
pub const MAX_LEX_HINT_BYTES: usize = 512;

/// Lets callers classify a byte limit violation without rechecking the input.
#[derive(Debug)]
pub struct SearchTextTooLong(String);

impl std::fmt::Display for SearchTextTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SearchTextTooLong {}

/// How many nearest neighbours to fetch when query operators require checking
/// the original fields after KNN.
const OPERATOR_KNN_K: usize = 400;
/// Candidates each arm contributes per collection.
const ARM_K: usize = 80;

/// Soft wall-clock budget for a whole search. Once it is spent, an *optional*
/// rerank is abandoned rather than eating into the caller's answer: hydration
/// plus the final response must still happen.
const SOFT_RERANK_WALL: Duration = Duration::from_secs(16);

/// Smallest rerank timeout worth issuing. Below this a round trip cannot
/// finish, so a budget that only has this much left is treated as exhausted.
const MIN_RERANK_TIMEOUT: Duration = Duration::from_millis(100);

/// The timeout to hand the reranker, given how much of the soft wall is spent.
///
/// Returns `None` only when the remaining budget is below [`MIN_RERANK_TIMEOUT`]
/// *and* the rerank is optional (`optional` is `!live_probe && req.rerank !=
/// Some(true)`): a caller who did not ask for reranking gets the fusion order
/// back immediately instead of a doomed call. An explicit `rerank = true` or a
/// `live_probe` doctor probe is never silently dropped — it always gets
/// `client_cap.max(MIN_RERANK_TIMEOUT)`, independent of how much wall is left, so
/// the value never jumps non-monotonically at the 100 ms boundary as elapsed
/// grows.
///
/// With budget left it returns `client_cap.min(remaining)`, floored at
/// [`MIN_RERANK_TIMEOUT`]: the real remainder, never padded up to two seconds.
fn rerank_timeout_budget(
    elapsed: Duration,
    soft_wall: Duration,
    client_cap: Duration,
    optional: bool,
) -> Option<Duration> {
    if !optional {
        return Some(client_cap.max(MIN_RERANK_TIMEOUT));
    }
    let remaining = soft_wall.saturating_sub(elapsed);
    if remaining < MIN_RERANK_TIMEOUT {
        None
    } else {
        Some(client_cap.min(remaining).max(MIN_RERANK_TIMEOUT))
    }
}

/// Deduplicate rerank input texts within a single request while preserving
/// first-seen order. Returns `(unique_docs, doc_to_unique_index)`.
///
/// Identical chunk bodies are common — the same note copied into two
/// collections, or two adjacent chunks with the same text — and a reranker bills
/// per document. Collapsing them keeps the wire payload and the cost
/// proportional to distinct texts while every source still receives its score
/// through `doc_to_unique_index`. There is no cross-request cache: the map lives
/// and dies with the call.
fn dedup_rerank_docs(docs: Vec<String>) -> (Vec<String>, Vec<usize>) {
    let mut unique: Vec<String> = Vec::with_capacity(docs.len());
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(docs.len());
    let mut index_map: Vec<usize> = Vec::with_capacity(docs.len());
    for doc in docs {
        if let Some(&uidx) = seen.get(&doc) {
            index_map.push(uidx);
            continue;
        }
        let uidx = unique.len();
        seen.insert(doc.clone(), uidx);
        unique.push(doc);
        index_map.push(uidx);
    }
    (unique, index_map)
}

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

enum SearchKind<'a> {
    Normal,
    Diagnose(Option<&'a crate::query::Operators>, &'a mut crate::miss::Trace),
    Smoke,
}

pub struct Engine<'a> {
    pub cfg: &'a Config,
    pub index_dir: PathBuf,
    /// The config file this engine was built from. A detached background
    /// refresh must index exactly the collections the query searched, so the
    /// path travels with the engine instead of being re-derived by the child.
    pub config_path: Option<PathBuf>,
}

impl<'a> Engine<'a> {
    pub fn new(cfg: &'a Config, index_dir: PathBuf) -> Self {
        Self { cfg, index_dir, config_path: None }
    }

    pub fn with_config_path(cfg: &'a Config, index_dir: PathBuf, config_path: PathBuf) -> Self {
        Self { cfg, index_dir, config_path: Some(config_path) }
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
        self.search_inner(req, SearchKind::Normal)
    }

    /// Exercise the live providers with the effective retrieval settings.
    /// The probe skips cache, margin shortcuts, and background refresh.
    pub fn smoke_search(&self, req: &SearchRequest<'_>) -> Result<SearchResponse> {
        self.search_inner(req, SearchKind::Smoke)
    }

    /// Observe a configured search without scheduling a background refresh.
    pub(crate) fn search_for_miss(
        &self,
        req: &SearchRequest<'_>,
        ops: Option<&crate::query::Operators>,
        diagnostic: &mut crate::miss::Trace,
    ) -> Result<SearchResponse> {
        self.search_inner(req, SearchKind::Diagnose(ops, diagnostic))
    }

    fn search_inner(
        &self,
        req: &SearchRequest<'_>,
        kind: SearchKind<'_>,
    ) -> Result<SearchResponse> {
        let (allow_auto_sync, live_probe, ops_override, miss) = match kind {
            SearchKind::Normal => (true, false, None, None),
            SearchKind::Diagnose(ops, miss) => (false, false, ops, Some(miss)),
            SearchKind::Smoke => (false, true, None, None),
        };
        let mut trace = SearchTrace::new(miss);

        let prep = match self.prepare_search(req, ops_override, live_probe, &mut trace)? {
            PrepareOutcome::Ready(prep) => prep,
            PrepareOutcome::Empty(resp) => return Ok(resp),
        };

        let queued_at = Instant::now();
        let slot = (prep.names.len() > 1).then(|| search_slot(&self.index_dir));
        trace.queue_wait = queued_at.elapsed();
        if matches!(slot, Some((None, _))) { trace.notes.push("search_limit:process_only".into()); }
        let initial = (trace.notes.len(), trace.routing.clone(), trace.miss.as_deref().cloned());
        let (mut recalled, mut scored, best) = loop {
            let mut recalled = self.recall_candidates(&prep, req.explain, &mut trace)?;
            let Some(mut scored) = self.fuse_and_score(&recalled, &prep, &mut trace) else {
                drop(recalled.open_conns);
                drop(slot);
                return Ok(self.finalize_response(req, prep, Vec::new(), trace, allow_auto_sync));
            };
            if let Some(m) = trace.diagnostic() { m.fused(&scored); }
            let result = self.maybe_rerank(req, &prep, &mut recalled, &mut scored, live_probe, &mut trace);
            if !recalled.resume_after_rerank() {
                // Recompute local candidates once. Do not bill another HTTP
                // request or apply scores to a different list of passages.
                trace.replaying = true;
                let prior = trace.notes.split_off(initial.0);
                trace.notes.extend(prior.into_iter().filter(|n| n.starts_with("vector_unavailable:")));
                trace.notes.push("index_changed:retry".into());
                if let Err(err) = result { trace.notes.push(format!("rerank_unavailable: {err:#}")); }
                let routing = &trace.routing;
                trace.routing = Routing { embed_ms: routing.embed_ms, rerank_ms: routing.rerank_ms,
                    cache_hit: routing.cache_hit, ..initial.1.clone() };
                if let (Some(m), Some(old)) = (trace.miss.as_deref_mut(), &initial.2) { m.clone_from(old); }
                continue;
            }
            let best = result.unwrap_or_else(|err| {
                trace.notes.push(format!("rerank_unavailable: {err:#}"));
                None
            });
            break (recalled, scored, best);
        };
        const VECTOR_BATCH_FLOOR: f32 = 0.55;
        const VECTOR_HIT_FLOOR: f32 = 0.35;
        if recalled.verify_vector_only {
            if let Some(rs) = best {
                trace.notes.push(format!("vector_only_rerank_max:{rs:?}"));
            }
            match best {
                Some(rs) if rs >= VECTOR_BATCH_FLOOR => {
                    trace.routing.off_topic = Some(if rs >= 0.70 { "high" } else { "medium" }.into());
                    trace.notes.push("vector_only_rerank_verified".into());
                }
                _ => {
                    trace.notes.push("suppressed:low_confidence_vector_only".into());
                    if let Some(m) = trace.diagnostic() {
                        m.ungrounded(best, VECTOR_BATCH_FLOOR, prep.sw.rerank);
                    }
                    scored.clear();
                }
            }
        } else if prep.sw.off_topic_signal && prep.sw.off_topic_lexical_grounding
            && best.is_some_and(|rs| rs < 0.35) && !recalled.cands.combined.keyword.is_empty()
            && !recalled.cands.chunk_identity.values().any(|id| id.direct) {
            // An OR-only match can be as accidental as a vector neighbour.
            trace.notes.push("suppressed:low_confidence_fallback".into());
            trace.routing.off_topic = Some("low".into());
            if let Some(m) = trace.diagnostic() {
                m.suppressed(best, "Only weak lexical matches were found and reranking rejected the entire batch.".into());
            }
            scored.clear();
        }
        let judged = trace.diagnostic().and_then(|m| m.best_rerank(&scored));
        // A successful rerank pool covers the request. Never let its unjudged
        // tail back in through the score floor, quotas, MMR or AutoCut.
        scored.retain(|h| {
            let bd = h.score_breakdown.as_ref().unwrap();
            (!recalled.verify_vector_only || bd.rerank >= VECTOR_HIT_FLOOR)
                && (best.is_none() || bd.rerank_applied)
        });
        // Graph bonuses never select the rerank pool. On bypass or failure
        // the entire fused list remains eligible, just as before.
        if prep.sw.backlink_boost && !recalled.verify_vector_only {
            for (name, conn) in prep.names.iter().zip(&recalled.open_conns) {
                let Some(conn) = conn else { continue };
                let paths = scored.iter().filter(|h| h.collection == *name).map(|h| h.path.as_str());
                let mut paths = paths.peekable();
                if paths.peek().is_none() { continue; }
                let degrees = match crate::backlink::indegrees_for(conn, paths) {
                    Ok(degrees) => degrees,
                    Err(err) => {
                        trace.notes.push(format!("backlink_unavailable:{name}: {err:#}"));
                        continue;
                    }
                };
                for h in scored.iter_mut().filter(|h| h.collection == *name) {
                    if let Some(&degree) = degrees.get(&h.path) {
                        h.score_breakdown.as_mut().unwrap().backlink_boost = crate::backlink::boost(degree);
                    }
                }
            }
        }
        for h in &mut scored {
            let bd = h.score_breakdown.as_mut().unwrap();
            if !bd.rerank_applied || bd.rerank >= 0.20 {
                let bonus = fuse::clamp_bonus(bd.recency_boost + bd.proximity_boost + bd.backlink_boost);
                h.score = (h.score + bonus).clamp(0.0, 1.0);
            }
            bd.final_score = h.score;
        }
        scored.sort_by(|a, b| b.score_breakdown.as_ref().unwrap().rerank_applied
            .cmp(&a.score_breakdown.as_ref().unwrap().rerank_applied)
            .then_with(|| b.score.total_cmp(&a.score)));
        if let Some(m) = trace.diagnostic() { m.scored(&scored, req.min_score, judged, VECTOR_HIT_FLOOR); }
        let mut hits = self.hydrate_and_prune(req, &prep, &mut recalled, scored, &mut trace);
        if !req.explain {
            for h in &mut hits { h.score_breakdown = None; }
        }

        // Release the read-only collection handles before the gate spawns a
        // writer: the child opens the same databases read-write immediately, and
        // keeping readers alive across that hand-off can only make its
        // checkpoint wait on us.
        drop(recalled.open_conns);
        drop(slot);

        Ok(self.finalize_response(req, prep, hits, trace, allow_auto_sync))
    }

    /// Stage 1: validate input bounds, resolve collections and switches, parse
    /// query operators, expand lexical hints/synonyms, and compile the filter.
    fn prepare_search(
        &self,
        req: &SearchRequest<'_>,
        ops_override: Option<&crate::query::Operators>,
        live_probe: bool,
        trace: &mut SearchTrace,
    ) -> Result<PrepareOutcome> {

        // Bound the input before any stage can spend work on it.
        if req.query.len() > MAX_QUERY_BYTES {
            anyhow::bail!(SearchTextTooLong(format!(
                "query must be at most {MAX_QUERY_BYTES} bytes, got {}",
                req.query.len()
            )));
        }
        for (i, hint) in req.lex_hints.iter().enumerate() {
            if hint.len() > MAX_LEX_HINT_BYTES {
                anyhow::bail!(SearchTextTooLong(format!(
                    "lex hint {i} must be at most {MAX_LEX_HINT_BYTES} bytes, got {}",
                    hint.len()
                )));
            }
        }

        let names = self.resolve_collections(&req.collections)?;

        // Resolve every switch once, here. Nothing below reads `cfg.search.*`
        // directly: a switch with two readers is a switch with two meanings.
        //
        // The base switches follow the caller's `req.mode`, so the explicit
        // `--mode lexical` + `rerank = true` conflict is caught against what the
        // caller asked for, not against a fast-path downgrade.
        let base_sw = crate::switches::Switches::resolve_for(
            self.cfg,
            req.full_blood,
            req.mode,
            live_probe,
        );
        if base_sw.mode == crate::switches::Mode::Lexical && req.rerank == Some(true) {
            anyhow::bail!("mode `lexical` cannot be combined with rerank = true");
        }

        // `"exact phrase"` / `-exclusion`. With the switch off the whole query
        // is literal text, including any quote characters, which is what a
        // caller who turned the feature off asked for.
        let ops = if let Some(ops) = ops_override {
            ops.clone()
        } else if base_sw.query_operators {
            crate::query::Operators::parse(req.query)?
        } else {
            crate::query::Operators::literal(req.query)
        };
        ops.ensure_quote_anchor()?;

        // Strict-exact lexical fast path: an unambiguous exact query under the
        // default (omitted) mode, with no explicit rerank, answers from BM25F
        // alone. Downgrading the *effective* switches to `Mode::Lexical` before
        // they are read means `vectors`/`query_cache`/`rerank` are all false, so
        // no Embedder, no `query_cache.db`, no KNN, and no RerankerClient is even
        // constructed. `base_sw` is kept for the background-refresh gate so a
        // fast-path answer never silently drops the refresh embedding.
        let fast_path_exact = !live_probe
            && !req.mode_explicit
            && req.mode == crate::switches::Mode::Hybrid
            && req.rerank != Some(true)
            && fuse::is_strict_exact_query(&ops);
        let mut sw = if fast_path_exact {
            crate::switches::Switches::resolve_for(
                self.cfg,
                req.full_blood,
                crate::switches::Mode::Lexical,
                live_probe,
            )
        } else {
            base_sw.clone()
        };
        sw.apply_request(req.rerank, &mut trace.notes);
        trace.routing.full_blood = sw.full_blood;
        trace.routing.mode = sw.mode.as_str().to_string();
        if req.explain {
            trace.routing.switches = Some(sw.states.clone());
        }
        if names.is_empty() || (ops.text.trim().is_empty() && ops.phrases.is_empty()) {
            let reason = if names.is_empty() { "no collections selected" } else { "nothing_to_search_for" };
            trace.notes.push(reason.into());
            return Ok(PrepareOutcome::Empty(self.empty_routed(
                req,
                names,
                std::mem::take(&mut trace.notes),
                trace.started,
                std::mem::take(&mut trace.routing),
            )));
        }
        if !ops.is_plain() {
            trace.notes.push(format!(
                "query_operators:{} phrases, {} exclusions",
                ops.phrases.len(),
                ops.excluded.len() + ops.excluded_phrases.len()
            ));
        }
        if ops.operator_fallback {
            trace.notes.push("query_operators_not_applied:nothing_to_rank_on".into());
        }

        let clean_query = ops.snippet_query();
        // A pure quoted-phrase query (`"exact phrase"`, with optional `-exclusions`)
        // is an exact lookup: `Operators::parse` strips the quotes into `ops.phrases`,
        // so classify it as `Intent::Exact` before calling `classify_intent` on the
        // de-quoted text.
        let intent = if ops.text.is_empty() && !ops.phrases.is_empty() {
            crate::model::Intent::Exact
        } else {
            fuse::classify_intent(&clean_query)
        };
        let mut hints: Vec<String> = Vec::new();
        for h in &req.lex_hints {
            let h = h.trim();
            if !h.is_empty() && h != req.query.trim() && !hints.iter().any(|x| x == h) {
                hints.push(h.to_string());
            }
        }
        if hints.len() > MAX_LEX_HINTS {
            anyhow::bail!("at most {MAX_LEX_HINTS} lex hints are allowed, got {}", hints.len());
        }
        // Synonym groups are hints the config supplies. They enter the same
        // channel as caller hints, which is deliberate: one expansion path with
        // one damping rule is auditable, two would drift. Config synonyms fill
        // remaining slots up to `MAX_LEX_HINTS` instead of making a valid query
        // error out.
        let synonym_hints = sw.synonyms.then(|| self.cfg.synonyms.hints_for(&ops.text));
        if let Some(syn) = &synonym_hints {
            let mut applied: Vec<&str> = Vec::new();
            for h in syn {
                let h = h.trim();
                if hints.len() >= MAX_LEX_HINTS {
                    break;
                }
                if !h.is_empty() && !hints.iter().any(|x| x == h) {
                    hints.push(h.to_string());
                    applied.push(h);
                }
            }
            if !applied.is_empty() {
                trace.notes.push(format!("synonyms:{}", applied.join(",")));
            }
        }
        // Snippets look for the hint terms too, or a hit found only through a
        // hint would show an arbitrary opening window.
        let snippet_query: String = std::iter::once(clean_query.clone())
            .chain(hints.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");
        let filter_sql = filter::compile(req.filter.as_deref().unwrap_or(""), "c")?;

        Ok(PrepareOutcome::Ready(PreparedSearch {
            names,
            sw,
            refresh_sw: base_sw,
            fast_path_exact,
            ops,
            clean_query,
            intent,
            hints,
            snippet_query,
            filter_sql,
        }))
    }

    /// Stage 2: run lexical + optional vector recall across all selected
    /// collections (overlapping query embedding with local BM25F when parallel),
    /// merge isolated slots in collection order, and resolve effective `alpha`.
    fn recall_candidates(
        &self,
        prep: &PreparedSearch,
        explain: bool,
        trace: &mut SearchTrace,
    ) -> Result<RecalledCandidates> {
        let mut cands = CandidatePool::default();

        // A query embedding is only worth paying for when some selected
        // collection actually stores vectors. With every selected collection at
        // `embed = false`, keeping the provider out of the picture means no
        // Embedder, no embedding thread, no `query_cache.db`, and zero
        // embedding HTTP requests — the lexical arm alone answers the query.
        let any_selected_embed = prep
            .names
            .iter()
            .filter_map(|name| self.cfg.collection(name))
            .any(|c| c.embed);

        // A provider that cannot be constructed (unreadable key, bad mode) is a
        // degradation, not a failure, but it must be named: swallowing it left
        // only `profile_mismatch` notes that advised deleting the index.
        let embedder = if prep.sw.vectors && any_selected_embed {
            match crate::provider::Embedder::from_config(self.cfg) {
                Ok(e) => e,
                Err(err) => {
                    trace.notes.push(format!("vector_unavailable: {err:#}"));
                    None
                }
            }
        } else {
            // Name *why* the provider stayed out of the picture. An automatic
            // fast-path downgrade and an explicit `--mode lexical` both land in
            // this branch, and the two are not the same promise to the caller.
            if prep.fast_path_exact {
                trace.notes.push("fast_path:strict_exact".into());
            } else if prep.sw.mode == crate::switches::Mode::Lexical {
                trace.notes.push("mode:lexical".into());
            }
            None
        };

        // The cache is optional: a cache that cannot be opened costs one provider
        // round trip per query, and is named instead of silently ignored.
        let cache = if !trace.replaying && prep.sw.query_cache && any_selected_embed {
            match crate::qcache::QueryCache::open(
                &self.index_dir.join("query_cache.db"),
                self.cfg.search.query_cache_max_entries,
            ) {
                Ok(c) => Some(c),
                Err(err) => {
                    trace.notes.push(format!("query_cache_unavailable: {err:#}"));
                    None
                }
            }
        } else {
            None
        };

        let cache_entry = cache.as_ref().zip(embedder.as_ref()).map(|(cache, e)| {
            let key = crate::qcache::key(
                e.provider_id(),
                &e.endpoint(),
                e.model_id(),
                e.native_dims(),
                e.instruction_template(),
                &prep.clean_query,
            );
            (cache, key, e.native_dims())
        });
        let cached = if trace.replaying {
            trace.query_vec.take()
        } else {
            cache_entry.as_ref().and_then(|(c, key, dims)| c.get(key, *dims))
        };

        let tok_opts = crate::tokenize::TokenizeOptions {
            identifier_split: prep.sw.identifier_split,
        };
        let parallel = self.cfg.search.parallel;
        let mut work_order: Vec<usize> = (0..prep.names.len()).collect();
        if parallel && prep.names.len() > 1 {
            let sizes: Vec<u64> = prep
                .names
                .iter()
                .map(|n| std::fs::metadata(self.db_path(n)).map(|m| m.len()).unwrap_or(0))
                .collect();
            work_order.sort_by(|&a, &b| sizes[b].cmp(&sizes[a]).then_with(|| a.cmp(&b)));
        }
        let (budget_guard, granted_helpers) = if parallel {
            let want_helpers = available_cpus().min(prep.names.len()).min(4).saturating_sub(1);
            acquire_worker_budget(want_helpers)
        } else {
            (WorkerBudgetGuard { counter: &ACTIVE_SEARCH_WORKERS, reserved: 0 }, 0)
        };
        let slots: Vec<Mutex<CollectionSlot>> =
            (0..prep.names.len()).map(|_| Mutex::new(CollectionSlot::default())).collect();
        let phase_ctx = PhaseCtx {
            names: &prep.names,
            sw: &prep.sw,
            ops: &prep.ops,
            clean_query: &prep.clean_query,
            hints: &prep.hints,
            filter_sql: prep.filter_sql.as_ref(),
            embedder: embedder.as_ref(),
            tok_opts,
            explain,
        };

        // The first usable vector slot starts the one query request. Reuse
        // the slot's read-only probe so even a cold miss opens each DB once.
        // Only a participating collection can invalidate a cached prefix.
        let needs_query = |dims| cached.as_ref().is_none_or(|v| vector::validate_embedding_prefix(v, dims).is_err());
        let fetch = embedder.as_ref().filter(|_| !trace.replaying).map(|e| move || {
            let start = Instant::now();
            let result = e.embed_query(&prep.clean_query);
            (Some(result), start.elapsed())
        });
        let pause_lexical = || {
            for (name, slot) in prep.names.iter().zip(&slots) {
                let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
                let Some(conn) = slot.conn.as_ref() else { continue };
                match pause_read(conn) {
                    Ok(version) => slot.paused = Some(version),
                    Err(err) => *slot = CollectionSlot {
                        unavailable: Some(format!("collection_unavailable:{name}: {err:#}")),
                        ..CollectionSlot::default()
                    },
                }
            }
        };
        let (embed_result, embed_elapsed, bm25_elapsed) =
            if parallel && (fetch.is_some() || granted_helpers > 0) {
                std::thread::scope(|sc| {
                    let worker = std::sync::OnceLock::new();
                    let t_lex = Instant::now();
                    run_work_stealing(&work_order, granted_helpers, |idx| {
                        self.run_phase1_slot(idx, &phase_ctx, &slots, |dims| {
                            if let Some(fetch) = fetch.filter(|_| needs_query(dims)) {
                                worker.get_or_init(|| sc.spawn(fetch));
                            }
                        });
                    });
                    let bm25_elapsed = t_lex.elapsed();
                    if worker.get().is_some() { pause_lexical(); }
                    let (embed_result, embed_elapsed) = match worker.into_inner() {
                        Some(h) => h.join().unwrap_or_else(|_| (
                            Some(Err(anyhow::anyhow!("embedding worker panicked"))), Duration::ZERO,
                        )),
                        None => (None, Duration::ZERO),
                    };
                    (embed_result, embed_elapsed, bm25_elapsed)
                })
            } else {
                let mut need_embed = false;
                let t_lex = Instant::now();
                for idx in 0..prep.names.len() {
                    self.run_phase1_slot(idx, &phase_ctx, &slots, |dims| need_embed |= needs_query(dims));
                }
                let bm25_elapsed = t_lex.elapsed();
                if need_embed && fetch.is_some() { pause_lexical(); }
                let (embed_result, embed_elapsed) = fetch.filter(|_| need_embed).map(|f| f()).unwrap_or_default();
                (embed_result, embed_elapsed, bm25_elapsed)
            };

        let mut embed_err_note: Option<String> = None;
        let mut query_vec = cached.filter(|_| embed_result.is_none());
        let cache_hit = if trace.replaying { trace.routing.cache_hit } else { query_vec.is_some() };
        if let Some(res) = embed_result {
            match res {
                Ok(v) => {
                    if let Some((c, key, dims)) = cache_entry {
                        if slots.iter().all(|s| {
                            let slot = s.lock().unwrap_or_else(|e| e.into_inner());
                            !slot.has_vectors || vector::validate_embedding_prefix(&v, slot.dims).is_ok()
                        }) {
                            let _ = c.put(&key, dims, &v);
                        }
                    }
                    query_vec = Some(v);
                }
                Err(err) => {
                    embed_err_note = Some(format!("vector_unavailable: {err:#}"));
                }
            }
        }

        // Phase 2 reuses the same read handles for KNN and row resolution.
        let vec_elapsed = if embedder.is_some() {
            let t_v = Instant::now();
            for (idx, slot) in slots.iter().enumerate() {
                let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
                if let (Some(version), Some(conn)) = (slot.paused.take(), &slot.conn) {
                    if !matches!(resume_read(conn, version), Ok(true)) {
                        drop(slot);
                        self.run_phase1_slot(idx, &phase_ctx, &slots, |_| {});
                    }
                }
            }
            if parallel {
                run_work_stealing(&work_order, granted_helpers, |idx| {
                    self.run_phase2_slot(idx, &phase_ctx, query_vec.as_deref(), &slots);
                });
            } else {
                for idx in 0..prep.names.len() {
                    self.run_phase2_slot(idx, &phase_ctx, query_vec.as_deref(), &slots);
                }
            }
            t_v.elapsed()
        } else {
            Duration::ZERO
        };
        drop(budget_guard);

        if let Some(n) = embed_err_note {
            trace.notes.push(n);
        }
        if cache_hit {
            trace.notes.push("query_cache_hit".into());
        }

        // `alpha` is decided per collection below, because a collection built
        // without vectors contributes nothing to the vector arm. Reporting the
        // configured alpha for a BM25-only collection claims semantic ranking
        // that never happened; the collection's share is dropped instead.
        // Effective vector weight: the intent alpha, but only if at least one
        // searched collection actually answered from its vector arm.
        let alpha: f32;
        let mut any_vector_evidence = false;
        let mut any_has_vectors = false;
        let mut vectorless: Vec<String> = Vec::new();
        let mut alpha_note: Option<String> = None;
        let mut open_conns: Vec<Option<rusqlite::Connection>> = Vec::with_capacity(prep.names.len());
        let mut unavailable = Vec::new();
        for (idx, name) in prep.names.iter().enumerate() {
            let slot = std::mem::take(&mut *slots[idx].lock().unwrap_or_else(|e| e.into_inner()));
            unavailable.extend(slot.unavailable);
            let Some(collection) = self.cfg.collection(name) else {
                open_conns.push(slot.conn);
                continue; // unreachable: `resolve_collections` validated every name
            };
            trace.notes.extend(slot.notes);
            if slot.vectorless {
                vectorless.push(name.clone());
            }
            if slot.has_vectors {
                any_has_vectors = true;
            }
            for (cid, b) in slot.proximity {
                cands.proximity.insert((name.clone(), cid), b);
            }
            if let Some(hits) = slot.lex_hits {
                cands.record_lexical_hits_from_slot(
                    collection,
                    slot.has_vectors,
                    hits,
                    None,
                );
            }
            for hits in slot.hint_hits {
                cands.record_lexical_hits_from_slot(
                    collection,
                    slot.has_vectors,
                    hits,
                    Some(lexical::FALLBACK_DAMPING),
                );
            }
            // Business dates are cached per document path *inside this
            // collection*; the merge keys them by `(collection, path)` so two
            // collections holding the same relative path never share a date.
            for (p, d) in slot.dates {
                cands.doc_date.insert((name.clone(), p), d);
            }
            if slot.any_vector_evidence {
                any_vector_evidence = true;
            }
            for (rank, row) in slot.vec_rows.into_iter().enumerate() {
                let VectorRow { text_hash, chunk_id: cid, path, seq, line_start, line_end, distance } = row;
                let key = (name.clone(), cid);
                cands.chunk_vec_capable.insert(key.clone(), slot.has_vectors);
                cands.chunk_identity.entry(key.clone()).or_insert_with(|| ChunkIdentity {
                    key: (name.clone(), path),
                    direct: false,
                    text_hash,
                    seq,
                    line_start,
                    line_end,
                });
                cands.combined.vector.push((key.clone(), rank + 1));
                cands.vec_sim.insert(key.clone(), vector::distance_to_sim(distance));
                cands
                    .chunk_half_life
                    .entry(key)
                    .or_insert(collection.recency_half_life_days);
            }
            open_conns.push(slot.conn);
        }
        if !unavailable.is_empty() && open_conns.iter().all(Option::is_none) {
            anyhow::bail!("{}", unavailable.join("; "));
        }
        trace.notes.extend(unavailable);
        trace.routing.bm25_ms = bm25_elapsed.as_millis();
        trace.routing.embed_ms += embed_elapsed.as_millis();
        trace.routing.vector_ms = if query_vec.is_some() { vec_elapsed.as_millis() } else { 0 };
        trace.routing.cache_hit = cache_hit;

        // A collection whose index holds zero vectors cannot answer from the
        // vector arm, and `alpha * 0.0` is indistinguishable from "semantic
        // ranking found nothing". Collapse to pure BM25 and say so, instead of
        // advertising an alpha the run never used.
        let intent_alpha = prep.intent.weight();
        if query_vec.is_some() || (embedder.is_some() && !any_has_vectors) {
            if any_vector_evidence {
                alpha = intent_alpha;
            } else {
                alpha = 0.0;
                alpha_note = Some(if any_has_vectors {
                    format!("alpha_zero:no_vector_matches_in:{}", prep.names.join(","))
                } else {
                    format!("alpha_zero:no_vectors_in:{}", prep.names.join(","))
                });
            }
        } else {
            alpha = 0.0;
            if intent_alpha > 0.0 {
                alpha_note = Some("alpha_zero:no_provider".into());
            }
        }
        // Mixed request: state it once, so a low score on a lexical-only
        // collection is not mistaken for weak evidence.
        if alpha > 0.0 && !vectorless.is_empty() {
            trace.notes.push(format!("alpha_zero_per_collection:{}", vectorless.join(",")));
        }
        if let Some(n) = alpha_note.take() {
            trace.notes.push(n);
        }
        trace.routing.alpha = alpha;

        let verify_vector_only = prep.sw.off_topic_lexical_grounding && cands.combined.keyword.is_empty();
        if let Some(m) = trace.diagnostic() {
            let best = |arm: &[(ChunkKey, usize)], scores: &HashMap<ChunkKey, f32>| {
                arm.iter().filter(|(key, _)| cands.chunk_identity[key].key.1 == m.target)
                    .min_by_key(|(_, rank)| *rank).map(|(key, rank)| (*rank, scores[key]))
            };
            let keyword = best(&cands.combined.keyword, &cands.bm25_norm);
            let vector = best(&cands.combined.vector, &cands.vec_sim);
            let excluded = if keyword.is_none() && vector.is_none()
                && !(prep.ops.excluded.is_empty() && prep.ops.excluded_phrases.is_empty()) {
                self.find_exclusion(m, phase_ctx, &slots, query_vec.as_deref())?
            } else {
                None
            };
            if let Some(term) = excluded {
                m.excluded(term);
            } else {
                m.candidates(keyword, vector, !cands.combined.keyword.is_empty(),
                    !cands.combined.vector.is_empty(), prep.sw.vectors);
            }
        }
        trace.query_vec = query_vec;
        Ok(RecalledCandidates { cands, open_conns, alpha, verify_vector_only, passages: HashMap::new(), paused: Vec::new() })
    }

    /// Prove that a matching chunk would have reached either arm without the
    /// exclusion. Keep parsed phrases and reuse the query vector and empty slots.
    fn find_exclusion(
        &self,
        miss: &crate::miss::Trace,
        ctx: PhaseCtx<'_>,
        slots: &[Mutex<CollectionSlot>],
        query_vec: Option<&[f32]>,
    ) -> Result<Option<String>> {
        let ops = ctx.ops;
        let mut positive = ops.clone();
        positive.excluded.clear();
        positive.excluded_phrases.clear();
        let ctx = PhaseCtx { ops: &positive, ..ctx };
        for (idx, name) in ctx.names.iter().enumerate() {
            if !miss.homes.contains(name) { continue; }
            self.run_phase1_slot(idx, &ctx, slots, |_| {});
            if query_vec.is_some() { self.run_phase2_slot(idx, &ctx, query_vec, slots); }
            let slot = slots[idx].lock().unwrap_or_else(|e| e.into_inner());
            let Some(conn) = &slot.conn else { continue };
            let chunks = slot.lex_hits.iter().chain(&slot.hint_hits).flatten()
                .map(|h| (&h.path, &h.chunk_id))
                .chain(slot.vec_rows.iter().map(|h| (&h.path, &h.chunk_id)));
            for (path, id) in chunks {
                if path != &miss.target { continue; }
                if let Some(term) = crate::miss::matching_exclusion(conn, id, ops, ctx.tok_opts)? {
                    return Ok(Some(term));
                }
            }
        }
        Ok(None)
    }

    /// Stage 3: rank on pure relevance. Bonuses only affect the final order.
    fn fuse_and_score(
        &self,
        recalled: &RecalledCandidates,
        prep: &PreparedSearch,
        trace: &mut SearchTrace,
    ) -> Option<Vec<Hit>> {
        let cands = &recalled.cands;
        let alpha = recalled.alpha;

        // Without lexical support this verdict stays low until rerank verifies it.
        let top_vec_sim = cands.vec_sim.values().copied().reduce(f32::max);
        let off_topic = if prep.sw.off_topic_signal {
            crate::autocut::off_topic_verdict_with(
                top_vec_sim,
                !cands.combined.keyword.is_empty(),
                prep.sw.off_topic_lexical_grounding,
                &self.cfg.provider.off_topic,
            )
        } else {
            None
        };
        trace.routing.off_topic = off_topic.map(|b| b.as_str().to_string());

        let fused = fuse::rrf_keyed(&cands.combined);
        trace.routing.candidates = fused.len();
        if cands.combined.keyword.is_empty() && !cands.combined.vector.is_empty() {
            trace.notes.push("vector_only_no_lexical_support".into());
            if prep.sw.off_topic_signal && top_vec_sim.is_some_and(|v| v < self.cfg.provider.off_topic.low) {
                trace.notes.push("vector_only_low_cosine".into());
                trace.notes.push("suppressed:low_confidence_vector_only".into());
                if let Some(m) = trace.diagnostic() {
                    m.suppressed(top_vec_sim, format!(
                        "No keyword matches. The best cosine similarity was below {}, so search suppressed all vector candidates before reranking.",
                        self.cfg.provider.off_topic.low
                    ));
                }
                return None;
            }
        }

        if !cands.combined.vector.is_empty() && cands.combined.vector.len() < 3 {
            // A vector arm that returns almost nothing usually means the index
            // was built without embeddings, not that nothing is relevant.
            trace.notes.push(format!("vector_sparse:{} hits", cands.combined.vector.len()));
        }
        if fused.is_empty() {
            trace.notes.push("no_candidates".into());
            return None;
        }

        // Score every candidate, then decide about reranking.
        let now_secs = chrono::Utc::now().timestamp();
        let mut scored: Vec<Hit> = Vec::with_capacity(fused.len());
        for cand in &fused {
            let bm = *cands.bm25_norm.get(&cand.key).unwrap_or(&0.0);
            let vs = *cands.vec_sim.get(&cand.key).unwrap_or(&0.0);
            let raw = *cands.bm25_raw.get(&cand.key).unwrap_or(&0.0);
            let prox = *cands.proximity.get(&cand.key).unwrap_or(&0.0);
            // Identity is recorded by the arm that produced the chunk; a fused
            // id without it is a bug, so skip rather than emit an anonymous hit.
            let Some(id) = cands.chunk_identity.get(&cand.key) else {
                continue;
            };
            // The business date belongs to the document, not the chunk, and is
            // looked up by the same `(collection, path)` key the backlink graph
            // uses: a same-named file in another collection keeps its own date.
            let bdate = cands.doc_date.get(&id.key);
            let recency = fuse::recency_bonus(
                bdate.map(|d| d.secs).unwrap_or(0),
                now_secs,
                *cands.chunk_half_life.get(&cand.key).unwrap_or(&None),
            );
            let cand_alpha =
                if recalled.verify_vector_only {
                    1.0
                } else if alpha > 0.0 && *cands.chunk_vec_capable.get(&cand.key).unwrap_or(&false) {
                    alpha
                } else {
                    0.0
                };
            let (score, mut bd) = fuse::finalize(cand_alpha, raw, bm, vs, 0.0, cand.rrf);
            if !recalled.verify_vector_only {
                bd.recency_boost = recency;
                bd.proximity_boost = prox;
            }
            bd.keyword_rank = cand.keyword_rank;
            bd.vector_rank = cand.vector_rank;
            // Which input produced the recency figure. Without this an
            // operator cannot tell "old note" from "old note with a fresh
            // mtime", and the two need opposite fixes.
            bd.recency_date_source = bdate.map(|d| d.source.as_str().to_string());
            bd.recency_date = bdate.map(|d| d.text.clone());
            scored.push(Hit {
                chunk_id: cand.key.1.clone(),
                seq: id.seq,
                collection: id.key.0.clone(),
                path: id.key.1.clone(),
                title: None,
                heading: None,
                line_start: id.line_start,
                line_end: id.line_end,
                score,
                snippet: String::new(),
                score_breakdown: Some(bd),
                neighbors: Vec::new(),
            });
        }
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        Some(scored)
    }

    /// Stage 4: keep the original relevance ranks when reserving one seat per
    /// collection. Only a successful call marks a hit as judged.
    fn maybe_rerank(
        &self,
        req: &SearchRequest<'_>,
        prep: &PreparedSearch,
        recalled: &mut RecalledCandidates,
        scored: &mut [Hit],
        live_probe: bool,
        trace: &mut SearchTrace,
    ) -> Result<Option<f32>> {
        if !prep.sw.rerank {
            return Ok(None);
        }
        let mut skip = |reason: String| {
            if trace.miss.is_some() {
                trace.notes.push(format!("rerank_skipped:{reason}"));
            }
            trace.routing.rerank_skipped = true;
            trace.routing.rerank_skip_reason = Some(reason);
            Ok(None)
        };
        let gate = recalled.verify_vector_only;
        let optional = !live_probe && req.rerank != Some(true);
        if optional && scored.first().is_some_and(|h| {
            recalled.cands.chunk_identity[&(h.collection.clone(), h.chunk_id.clone())].direct
        }) {
            let mb = &self.cfg.reranker.margin_bypass;
            let reason = if scored.len() == 1 && req.min_score <= 0.0 {
                Some("single_candidate".into())
            } else if scored.len() >= 2 {
                fuse::margin_bypass(&[scored[0].score, scored[1].score], prep.sw.margin_bypass, mb.margin, mb.floor)
            } else { None };
            if let Some(reason) = reason {
                return skip(reason);
            }
        }
        let request = if trace.replaying {
            None
        } else {
            let Some(client) = crate::provider::RerankerClient::from_config_forced(self.cfg, true)? else {
                return Ok(None);
            };
            let cap = client.timeout().min(Duration::from_secs(self.cfg.provider.query_timeout_secs.max(1)));
            // Admission counts toward wall time but not the optional HTTP budget.
            let active = trace.started.elapsed().saturating_sub(trace.queue_wait);
            let Some(timeout) = rerank_timeout_budget(active, SOFT_RERANK_WALL, cap, optional) else {
                return skip("soft_budget_exhausted".into());
            };
            Some((client, timeout))
        };

        let capacity = if gate {
            16
        } else {
            self.cfg.reranker.candidates.max(req.limit.max(prep.names.len()).min(100))
        };
        let mut seen = HashSet::new();
        let mut pool: Vec<_> = scored.iter().enumerate()
            .filter_map(|(i, h)| seen.insert(&h.collection).then_some(i))
            .take(capacity).collect();
        let reserved = pool.len();
        for i in 0..scored.len() {
            if pool.len() == capacity { break; }
            if !pool[..reserved].contains(&i) { pool.push(i); }
        }
        pool.sort_unstable();
        let t = Instant::now();
        recalled.passages = Self::hydrate_text(&prep.names, &recalled.open_conns, pool.iter().map(|&i| &scored[i]));
        trace.hydrate_elapsed += t.elapsed();
        let docs = pool.iter().map(|&i| {
            let h = &scored[i];
            let p = recalled.passages.get(&(h.collection.clone(), h.chunk_id.clone()))
                .context("missing rerank passage")?;
            Ok(p.rerank_text())
        }).collect::<Result<Vec<_>>>()?;
        let (docs, index_map) = dedup_rerank_docs(docs);
        let scores = if let Some((client, timeout)) = request {
            for conn in recalled.open_conns.iter().flatten() {
                recalled.paused.push(pause_read(conn)?);
            }
            let t = Instant::now();
            let result = client.rerank_bounded(&prep.clean_query, &docs, timeout);
            trace.routing.rerank_ms = t.elapsed().as_millis();
            let scores = result?;
            trace.reranked = Some((docs, scores.clone()));
            scores
        } else {
            let Some((_, scores)) = trace.reranked.take().filter(|(old, _)| *old == docs) else {
                return skip("index_changed".into());
            };
            scores
        };
        for (i, uidx) in pool.into_iter().zip(index_map) {
            let h = &mut scored[i];
            let rs = scores[uidx];
            let direct = recalled.cands.chunk_identity[&(h.collection.clone(), h.chunk_id.clone())].direct;
            let weight = match i + 1 {
                _ if gate => 1.0,
                _ if !direct || rs < 0.20 => 0.75,
                1..=3 => 0.25,
                4..=10 => 0.40,
                _ => 0.60,
            };
            h.score = ((1.0 - weight) * h.score + weight * rs).clamp(0.0, 1.0);
            let bd = h.score_breakdown.as_mut().unwrap();
            bd.rerank = rs;
            bd.rerank_applied = true;
            bd.rerank_weight = Some(weight);
        }
        Ok(scores.into_iter().reduce(f32::max))
    }

    /// Stage 5: prune the candidates (floor / adjacent dedup / per-document
    /// quota / MMR), apply AutoCut, then hydrate snippets and neighbour windows
    /// only for the survivors.
    ///
    /// Identity is already on every hit, so pruning always sees the real chunk
    /// and hydration runs last on at most `limit` hits.
    fn hydrate_and_prune(
        &self,
        req: &SearchRequest<'_>,
        prep: &PreparedSearch,
        recalled: &mut RecalledCandidates,
        mut scored: Vec<Hit>,
        trace: &mut SearchTrace,
    ) -> Vec<Hit> {
        // The files projection only needs a quota of one. It never reads
        // bodies for diversity or deduplicates different files by content.
        let files_view = req.view == crate::model::SearchView::Files;
        let opts = if files_view {
            PruneOptions {
                min_score: req.min_score,
                mmr_lambda: 1.0,
                max_per_path: 1,
                dedup_adjacent: false,
            }
        } else {
            PruneOptions {
                min_score: req.min_score,
                // A disabled MMR is `lambda = 1.0`, not a separate branch: the
                // ordering it produces is the same pure-relevance order, so
                // there is one code path to reason about instead of two.
                mmr_lambda: if prep.sw.mmr { self.cfg.search.mmr_lambda } else { 1.0 },
                max_per_path: if prep.sw.per_document_quota {
                    self.cfg.search.max_per_path
                } else {
                    0
                },
                dedup_adjacent: prep.sw.dedup_adjacent,
            }
        };
        // Deduplicate eligible bodies before truncating the MMR window.
        let diversify = opts.mmr_lambda < 1.0 && req.limit > 1;
        let identities = &recalled.cands.chunk_identity;
        let mut seen = HashSet::new();
        prune::filter_hits(&mut scored, &opts, move |h| {
            !diversify || seen.insert(&identities[&(h.collection.clone(), h.chunk_id.clone())].text_hash)
        });
        let mut kept = scored;
        if let Some(m) = trace.diagnostic() { m.filtered(&kept); }
        if diversify && kept.len() > 1 {
            kept.truncate(req.limit.max(40));
            let t = Instant::now();
            let missing = kept.iter().filter(|h| {
                !recalled.passages.contains_key(&(h.collection.clone(), h.chunk_id.clone()))
            });
            let extra = Self::hydrate_text(&prep.names, &recalled.open_conns, missing);
            recalled.passages.extend(extra);
            trace.hydrate_elapsed += t.elapsed();
        }
        let mut pruned = prune::mmr(kept, req.limit, opts.mmr_lambda, &recalled.passages);
        if let Some(m) = trace.diagnostic() { m.selected(&pruned, req.limit); }

        // AutoCut: drop the tail when the score curve falls off a cliff.
        let autocut = crate::autocut::AutoCutOptions {
            enabled: prep.sw.autocut,
            ratio: self.cfg.search.autocut_ratio,
            min_keep: self.cfg.search.autocut_min_keep,
        };
        let dropped = apply_autocut(&mut pruned, &autocut);
        if dropped > 0 {
            trace.notes.push(format!("autocut:{dropped}"));
            if let Some(m) = trace.diagnostic() { m.autocut(&pruned, dropped); }
        }

        // Files view: `prune` already returned one chunk per
        // `(collection, path)` (the quota of one above), so this is the whole
        // projection. Body/title/neighbour hydration is skipped entirely — the
        // view exists to answer "which files" without paying for snippets. The
        // list may still be shorter than `req.limit`; never widen recall to pad
        // it back up.
        if files_view {
            trace.routing.hydrate_ms = trace.hydrate_elapsed.as_millis();
            return pruned;
        }

        // Only the survivors need snippets and neighbour windows.
        let context = if prep.sw.neighbour_readback { req.context_chunks } else { 0 };
        let t_h = Instant::now();
        let mut hydrated =
            Self::hydrate_by_ids(&prep.names, &recalled.open_conns, &pruned, &prep.snippet_query, context);
        trace.hydrate_elapsed += t_h.elapsed();
        for h in pruned.iter_mut() {
            if let Some(full) = hydrated.remove(&(h.collection.clone(), h.chunk_id.clone())) {
                h.title = full.title;
                h.heading = full.heading;
                h.snippet = full.snippet;
                h.neighbors = full.neighbors;
            }
        }
        trace.routing.hydrate_ms = trace.hydrate_elapsed.as_millis();
        pruned
    }

    /// Assemble the final response, freeze `took_ms`, fire the post-retrieval
    /// `auto_sync` gate (callers must have dropped `open_conns` first), and
    /// record `slow_search` telemetry when the latency threshold is crossed.
    fn finalize_response(
        &self,
        req: &SearchRequest<'_>,
        prep: PreparedSearch,
        hits: Vec<Hit>,
        mut trace: SearchTrace,
        allow_auto_sync: bool,
    ) -> SearchResponse {
        let took_ms = trace.started.elapsed().as_millis();
        trace.routing.total_ms = took_ms;

        // Display-only scope notes: one per matched `(collection, prefix)`, in
        // hit order. Computed from `hits` before they are consumed by either
        // projection, and emitted for both views. Never injects body/FTS/embed.
        let contexts =
            self.collect_contexts(hits.iter().map(|h| (h.collection.as_str(), h.path.as_str())));

        let (hits_out, view, files) = if req.view == crate::model::SearchView::Files {
            let file_hits: Vec<crate::model::FileHit> = hits
                .into_iter()
                .map(|h| crate::model::FileHit {
                    chunk_id: h.chunk_id,
                    collection: h.collection,
                    path: h.path,
                    line_start: h.line_start,
                    line_end: h.line_end,
                    score: h.score,
                    score_breakdown: h.score_breakdown,
                })
                .collect();
            (Vec::new(), Some("files".to_string()), Some(file_hits))
        } else {
            (hits, None, None)
        };

        let mut resp = SearchResponse {
            ok: true,
            query: req.query.to_string(),
            collections: prep.names,
            hits: hits_out,
            view,
            files,
            contexts,
            notes: trace.notes,
            took_ms,
            off_topic: trace.routing.off_topic.clone(),
            routing: if req.explain { Some(trace.routing.clone()) } else { None },
        };
        // The O(1) refresh gate runs *here*, after every retrieval stage has
        // already produced the answer and after `took_ms` is frozen, so the
        // number a caller reads is the retrieval and never a spawn. Launched up
        // front it would detach a `keen index --background` that saturates a
        // small box for seconds and slow the very query that asked for it.
        //
        // It reads `prep.refresh_sw` (the caller's mode), not `prep.sw`: a
        // single automatic strict-exact fast-path answer must not flip the
        // background refresh to `--no-embed`, while an explicit `--mode lexical`
        // still does.
        resp.notes
            .extend(self.refresh_notes(allow_auto_sync, &resp.collections, &prep.refresh_sw));
        if should_log_slow_search(allow_auto_sync, took_ms) {
            self.log_slow_search(
                req.query.len(),
                &trace.routing,
                &resp.collections,
                resp.files.as_ref().map_or(resp.hits.len(), Vec::len),
                took_ms,
            );
        }
        resp
    }

    /// The O(1) refresh gate, run as the very last step of a search.
    ///
    /// This is deliberately *not* called before retrieval. The gate detaches
    /// `keen index --background`, which then saturates a small host for seconds;
    /// on a 2-vCPU box that inflated the `vector_ms` of the query which fired it
    /// from ~1 s to 15.9-28.7 s. The gate exists to keep the foreground fast, so
    /// it must never compete with the query that triggered it. The answer is
    /// already built here, so starting the refresh later costs the caller
    /// nothing at all.
    ///
    /// `allow_auto_sync == false` (diagnostic searches) must not touch
    /// the index, so it returns no notes.
    fn refresh_notes(
        &self,
        allow_auto_sync: bool,
        names: &[String],
        sw: &crate::switches::Switches,
    ) -> Vec<String> {
        if !allow_auto_sync {
            return Vec::new();
        }
        crate::autosync::request_background_refresh(
            self.cfg,
            &self.index_dir,
            names,
            sw,
            self.config_path.as_deref(),
        )
    }

    fn log_slow_search(
        &self,
        query_len: usize,
        routing: &Routing,
        collections: &[String],
        hits: usize,
        took_ms: u128,
    ) {
        crate::diaglog::record(
            &self.index_dir,
            crate::diaglog::LogEvent::new("warn", "slow_search")
                .with_elapsed_ms(took_ms as u64)
                .with_detail(format!(
                    "query_len={query_len} mode={} collections={} hits={hits} took_ms={took_ms} bm25_ms={} embed_ms={} vector_ms={} rerank_ms={} hydrate_ms={}",
                    routing.mode,
                    collections.join(","),
                    routing.bm25_ms,
                    routing.embed_ms,
                    routing.vector_ms,
                    routing.rerank_ms,
                    routing.hydrate_ms,
                )),
        );
    }

    /// Keep the resolved switches in `--explain` even when recall never runs.
    fn empty_routed(
        &self,
        req: &SearchRequest<'_>,
        collections: Vec<String>,
        notes: Vec<String>,
        started: Instant,
        mut routing: Routing,
    ) -> SearchResponse {
        let took_ms = started.elapsed().as_millis();
        routing.total_ms = took_ms;
        let (view, files, hits) = if req.view == crate::model::SearchView::Files {
            (Some("files".to_string()), Some(Vec::new()), Vec::new())
        } else {
            (None, None, Vec::new())
        };
        SearchResponse {
            ok: true,
            query: req.query.to_string(),
            collections,
            hits,
            view,
            files,
            contexts: Vec::new(),
            notes,
            took_ms,
            off_topic: routing.off_topic.clone(),
            routing: if req.explain { Some(routing) } else { None },
        }
    }

    /// Display-only one-line scope notes for the collections/directories that
    /// actually matched, deduplicated to one note per `(collection, prefix)` in
    /// first-seen order.
    ///
    /// Matching is delegated to [`crate::config::Collection::describe_path`], so
    /// `api` never matches `api-old/`, the longest configured prefix wins, and a
    /// collection-level `description` is the fallback. This runs on the hit
    /// list alone: it reads no body text, FTS, embeddings, or the reranker.
    fn collect_contexts<'b>(
        &self,
        items: impl Iterator<Item = (&'b str, &'b str)>,
    ) -> Vec<crate::model::ContextNote> {
        let mut out: Vec<crate::model::ContextNote> = Vec::new();
        let mut seen: std::collections::HashSet<(String, Option<String>)> =
            std::collections::HashSet::new();
        for (coll, path) in items {
            let Some(collection) = self.cfg.collection(coll) else {
                continue;
            };
            let Some((prefix, desc)) = collection.describe_path(path) else {
                continue;
            };
            let key = (coll.to_string(), prefix.clone());
            if !seen.insert(key) {
                continue;
            }
            out.push(crate::model::ContextNote {
                collection: coll.to_string(),
                prefix,
                description: desc.to_string(),
            });
        }
        out
    }

    /// Group each hit's chunk id by the collection it already carries.
    fn group_ids_by_collection<'h>(names: &[String], hits: impl IntoIterator<Item = &'h Hit>) -> Vec<Vec<String>> {
        let name_idx: HashMap<&str, usize> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        let mut by_coll: Vec<Vec<String>> = vec![Vec::new(); names.len()];
        for h in hits {
            if let Some(&idx) = name_idx.get(h.collection.as_str()) {
                by_coll[idx].push(h.chunk_id.clone());
            }
        }
        by_coll
    }

    fn hydrate_text<'h>(
        names: &[String],
        open_conns: &[Option<rusqlite::Connection>],
        hits: impl IntoIterator<Item = &'h Hit>,
    ) -> HashMap<ChunkKey, Passage> {
        let mut out = HashMap::new();
        for (idx, coll_ids) in Self::group_ids_by_collection(names, hits).into_iter().enumerate() {
            if coll_ids.is_empty() {
                continue;
            }
            let Some(conn) = open_conns.get(idx).and_then(|c| c.as_ref()) else {
                continue;
            };
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT c.text, d.title, c.heading FROM chunks c
                 LEFT JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
            )
            else {
                continue;
            };
            for id in coll_ids {
                if let Ok(t) = stmt.query_row([id.as_str()], |r| Ok(Passage {
                    text: r.get(0)?, title: r.get(1)?, heading: r.get(2)?,
                })) {
                    out.insert((names[idx].clone(), id), t);
                }
            }
        }
        out
    }

    /// Snippets and neighbour windows for the hits' chunk ids, read from each
    /// hit's collection.
    fn hydrate_by_ids(
        names: &[String],
        open_conns: &[Option<rusqlite::Connection>],
        hits: &[Hit],
        query: &str,
        context: usize,
    ) -> HashMap<ChunkKey, Hit> {
        let mut out = HashMap::new();
        for (idx, coll_ids) in Self::group_ids_by_collection(names, hits).iter().enumerate() {
            if coll_ids.is_empty() {
                continue;
            }
            let Some(conn) = open_conns.get(idx).and_then(|c| c.as_ref()) else {
                continue;
            };
            let Ok(m) = lexical::hydrate(conn, coll_ids, query, context) else {
                continue;
            };
            out.extend(m.into_iter().map(|(k, v)| ((names[idx].clone(), k), v)));
        }
        out
    }

    fn run_phase1_slot(
        &self,
        idx: usize,
        ctx: &PhaseCtx<'_>,
        slots: &[Mutex<CollectionSlot>],
        on_vectors: impl FnOnce(usize),
    ) {
        let name = &ctx.names[idx];
        let Some(collection) = self.cfg.collection(name) else {
            return; // unreachable: `resolve_collections` validated every name
        };
        let mut slot = CollectionSlot::default();
        let db = self.db_path(name);
        if matches!(db.try_exists(), Ok(false)) {
            slot.notes.push(format!("collection_not_built:{name}"));
            *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = slot;
            return;
        }
        let conn = match schema::open_ro(&db).and_then(|conn| {
            // The connection belongs to this search. Dropping it rolls back
            // the read transaction on every normal, empty and error exit.
            conn.execute_batch("BEGIN DEFERRED")?;
            Ok(conn)
        }) {
            Ok(c) => c,
            Err(err) => {
                slot.unavailable = Some(format!("collection_unavailable:{name}: {err:#}"));
                *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = slot;
                return;
            }
        };
        let dims = self.cfg.dims_for(collection);

        // Cheap existence probe, not a count: these tables hold hundreds of
        // thousands of rows and the answer is only "any at all".
        let stored_vectors = collection.embed && vector::any_stored(&conn);
        if collection.embed && !stored_vectors {
            slot.notes.push(format!("collection_not_embedded:{name}"));
        }

        // The profile pins the vector space, so it only governs the vector
        // arm: text search is model-independent and stays valid. On a
        // mismatch the arm is skipped instead of comparing a query vector
        // from one model with document vectors from another, which yields
        // plausible nonsense. Offline (no embedder) there is no vector arm
        // and therefore nothing to mismatch.
        let mut profile_ok = true;
        if let Some(e) = ctx.embedder.filter(|_| collection.embed) {
            let want = schema::profile_hash(
                e.provider_id(),
                e.model_id(),
                dims,
                &collection.quantization,
            );
            if let Err(err) = self.cfg.validate_embedding_dims(collection) {
                slot.notes.push(format!("vector_unavailable:{name}: {err:#}"));
                profile_ok = false;
            } else if let Err(err) = schema::check_profile(&conn, &want) {
                slot.notes.push(format!("profile_mismatch:{name}: {err:#}"));
                profile_ok = false;
            }
        }
        let has_vectors = stored_vectors && profile_ok;
        if has_vectors { on_vectors(dims); }
        slot.has_vectors = has_vectors;
        slot.vectorless = !has_vectors;
        slot.dims = dims;

        let lex_query = lexical::LexQuery {
            ops: ctx.ops,
            filter: ctx.filter_sql,
            limit: ARM_K,
            long_query_fallback: ctx.sw.cjk_long_query_fallback,
            identifier_split: ctx.sw.identifier_split,
        };
        if ctx.sw.proximity_boost {
            if let Ok(near) = crate::proximity::near_hits_ops(&conn, ctx.clean_query, &lex_query) {
                for (cid, rank) in near {
                    slot.proximity.push((cid, crate::proximity::boost(rank)));
                }
            }
        }

        let need_date = ctx.explain || collection.recency_half_life_days.unwrap_or(0.0) > 0.0;
        let kw_result = lexical::search_ops(&conn, &lex_query);
        match kw_result {
            Ok((hits, fallback)) => {
                if fallback {
                    slot.notes.push(format!("lexical_or_fallback:{name}"));
                }
                if need_date {
                    for h in &hits {
                        load_doc_date(&conn, &h.path, &mut slot.dates);
                    }
                }
                slot.lex_hits = Some(hits);
            }
            Err(err) => slot.notes.push(format!("lexical_unavailable:{name}: {err:#}")),
        }

        for hint in ctx.hints {
            // Hints expand the base terms, never relax the caller's quoted
            // phrases or exclusions: a synonym must not smuggle in a term
            // the caller explicitly wrote `-term` to drop.
            let hint_ops = crate::query::Operators {
                text: hint.clone(),
                ..ctx.ops.clone()
            };
            let hint_result = lexical::search_ops(
                &conn,
                &lexical::LexQuery {
                    ops: &hint_ops,
                    filter: ctx.filter_sql,
                    limit: ARM_K,
                    long_query_fallback: ctx.sw.cjk_long_query_fallback,
                    identifier_split: ctx.sw.identifier_split,
                },
            );
            match hint_result {
                Ok((hits, _)) => {
                    if need_date {
                        for h in &hits {
                            load_doc_date(&conn, &h.path, &mut slot.dates);
                        }
                    }
                    slot.hint_hits.push(hits);
                }
                Err(err) => slot.notes.push(format!("lex_hint_unavailable:{name}: {err:#}")),
            }
        }

        slot.conn = Some(conn);
        *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = slot;
    }

    fn run_phase2_slot(
        &self,
        idx: usize,
        ctx: &PhaseCtx<'_>,
        query_vec: Option<&[f32]>,
        slots: &[Mutex<CollectionSlot>],
    ) {
        let name = &ctx.names[idx];
        let Some(collection) = self.cfg.collection(name) else {
            return;
        };
        let mut slot = std::mem::take(&mut *slots[idx].lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(conn) = slot.conn.take() {
            if let (Some(qv), true) = (query_vec, slot.has_vectors) {
                let k = if ctx.ops.is_plain() {
                    ARM_K
                } else {
                    OPERATOR_KNN_K
                };
                let pushdown = vector::pushdown_bare_exclusions(&ctx.ops.excluded, ctx.tok_opts);
                let vec_result = vector::knn_with_filter(
                    &conn,
                    qv,
                    slot.dims,
                    &collection.quantization,
                    k,
                    ctx.filter_sql,
                    (!pushdown.is_empty()).then_some(&pushdown),
                )
                .and_then(|neighbors| {
                    if let Some(id) = neighbors.first_invalid {
                        slot.notes.push(format!(
                            "vector_skipped:{name}:invalid {}; use keen index --path with --force to repair the note",
                            vector::location(&conn, id)
                        ));
                    }
                    let raw_count = neighbors.rows.len();
                    resolve_vector_rows(&conn, neighbors.rows, ctx.ops, ctx.tok_opts, ARM_K)
                        .map(|rows| (raw_count, rows))
                });
                match vec_result {
                    Ok((raw_count, rows)) => {
                        if !ctx.ops.is_plain() && raw_count == k && rows.len() < ARM_K {
                            slot.notes.push(format!(
                                "vector_operator_window_exhausted:{name}:scanned={raw_count},kept={}",
                                rows.len()
                            ));
                        }
                        if !rows.is_empty() {
                            slot.any_vector_evidence = true;
                        }
                        let need_date =
                            ctx.explain || collection.recency_half_life_days.unwrap_or(0.0) > 0.0;
                        if need_date {
                            for row in &rows {
                                load_doc_date(&conn, &row.path, &mut slot.dates);
                            }
                        }
                        slot.vec_rows = rows;
                    }
                    Err(err) => slot.notes.push(format!("vector_unavailable:{name}: {err:#}")),
                }
            }
            slot.conn = Some(conn);
        }
        *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = slot;
    }

    /// Index files that no configured collection owns: a collection removed
    /// from the config leaves its SQLite file (and WAL/SHM companions) behind,
    /// and so does a query cache that was switched off. Derived data, safe to
    /// delete; [`Engine::prune_orphans`] does it on request.
    pub fn orphan_indexes(&self) -> Result<Vec<OrphanIndex>> {
        let sw = crate::switches::Switches::resolve(self.cfg, None, crate::switches::Mode::Hybrid);
        self.orphan_indexes_with_switches(&sw)
    }

    pub fn orphan_indexes_with_switches(&self, sw: &crate::switches::Switches) -> Result<Vec<OrphanIndex>> {
        let mut out = Vec::new();
        let dir = self.index_dir.join("collections");
        if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
                let entry = entry?;
                let file = entry.file_name();
                let Some(name) = file.to_str().and_then(|s| s.strip_suffix(".sqlite")) else { continue };
                if self.cfg.collection(name).is_some() || name.is_empty() {
                    continue;
                }
                out.extend(Self::orphan_index(entry.path(), Some(name)));
            }
            out.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        }
        if !sw.query_cache {
            out.extend(Self::orphan_index(self.index_dir.join("query_cache.db"), None));
        }
        Ok(out)
    }

    /// A suffix alone never establishes ownership. Even read-only SQLite can
    /// create WAL/SHM files, so inspect only the checkpointed main database.
    fn orphan_index(path: PathBuf, collection: Option<&str>) -> Option<OrphanIndex> {
        let main = path.symlink_metadata().ok()?;
        if !main.is_file() {
            return None;
        }
        let raw = path.to_str()?;
        let conn = schema::open_immutable(&path).ok()?;
        let (kind, name, suffixes): (_, _, &[&str]) = if let Some(name) = collection {
            schema::check_version(&conn).ok()?;
            ("collection", name, &["-wal", "-shm", ".sync"])
        } else {
            if !crate::qcache::QueryCache::owns_database(&conn) {
                return None;
            }
            ("query_cache", "query_cache", &["-wal", "-shm"])
        };
        let mut bytes = main.len();
        let mut files = vec![path.clone()];
        for suffix in suffixes {
            let sidecar = PathBuf::from(format!("{raw}{suffix}"));
            match sidecar.symlink_metadata() {
                Ok(m) if m.is_file() => {
                    // An immutable probe cannot see ownership changes in the WAL.
                    if *suffix == "-wal" && m.len() != 0 {
                        return None;
                    }
                    bytes += m.len();
                    files.push(sidecar);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        if collection.is_some() {
            crate::turso_store::check_pages(&conn).ok()?;
        }
        Some(OrphanIndex { kind, name: name.into(), bytes, files })
    }

    /// Delete the orphans [`Engine::orphan_indexes`] lists, and nothing else.
    ///
    /// A collection whose sync lock is held belongs to a refresh that is still
    /// running, even though the config no longer names it: it is skipped and
    /// reported as still present, never deleted underneath the child.
    pub fn prune_orphans(&self) -> Result<Vec<OrphanIndex>> {
        let orphans = self.orphan_indexes()?;
        let mut removed = Vec::new();
        for o in orphans {
            if o.kind == "collection" && self.refresh_owns(&o.name) {
                continue;
            }
            for f in &o.files {
                std::fs::remove_file(f).with_context(|| format!("remove {}", f.display()))?;
            }
            removed.push(o);
        }
        Ok(removed)
    }

    /// Only a missing sidecar or a successful lock proves the index is idle.
    fn refresh_owns(&self, collection: &str) -> bool {
        let path = crate::autosync::lock_path(&self.index_dir, collection);
        match std::fs::OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => crate::autosync::try_lock(&file).is_err(),
            Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        }
    }

    /// Per-collection statistics, for `keen status`.
    pub fn status(&self) -> Vec<crate::model::CollectionStats> {
        self.cfg.collections.iter().map(|c| {
            let db = self.db_path(&c.name);
            let unavailable = |error| crate::model::CollectionStats {
                name: c.name.clone(),
                stale: true,
                error,
                ..Default::default()
            };
            let invalid_dims = self.cfg.validate_embedding_dims(c).err().map(|e| e.to_string());
            if matches!(db.try_exists(), Ok(false)) {
                return unavailable(invalid_dims);
            }
            let mut stats = match schema::open_ro(&db)
                .and_then(|conn| crate::writer::collection_stats(&conn, &c.name))
            {
                Ok(stats) => stats,
                Err(err) => return unavailable(Some(format!("unreadable: {err:#}"))),
            };
            stats.error = invalid_dims;
            let p = &self.cfg.provider;
            stats.profile_mismatch = c.embed && self.cfg.vectors_enabled() && !stats.profile_hash.is_empty()
                && stats.profile_hash != schema::profile_hash(&p.kind, &p.model, self.cfg.dims_for(c), &c.quantization);
            stats
        }).collect()
    }
}

fn should_log_slow_search(allow_auto_sync: bool, took_ms: u128) -> bool {
    // Exclude diagnostic searches from ordinary search telemetry.
    allow_auto_sync && took_ms >= 3000
}

/// Per-search timing, routing telemetry, and diagnostic notes threaded across
/// the pipeline stages of [`Engine::search_inner`].
struct SearchTrace<'a> {
    started: Instant,
    queue_wait: Duration,
    replaying: bool,
    query_vec: Option<Vec<f32>>,
    reranked: Option<(Vec<String>, Vec<f32>)>,
    routing: Routing,
    notes: Vec<String>,
    hydrate_elapsed: Duration,
    miss: Option<&'a mut crate::miss::Trace>,
}

impl<'a> SearchTrace<'a> {
    fn new(miss: Option<&'a mut crate::miss::Trace>) -> Self {
        Self {
            started: Instant::now(),
            queue_wait: Duration::ZERO,
            replaying: false,
            query_vec: None,
            reranked: None,
            routing: Routing::default(),
            notes: Vec::new(),
            hydrate_elapsed: Duration::ZERO,
            miss,
        }
    }

    fn diagnostic(&mut self) -> Option<&mut crate::miss::Trace> {
        self.miss.as_deref_mut().filter(|t| t.dropped_at.is_none())
    }
}

/// Validated query inputs produced by [`Engine::prepare_search`].
struct PreparedSearch {
    names: Vec<String>,
    sw: crate::switches::Switches,
    /// The switches `req.mode` alone resolves to, kept off the fast-path
    /// downgrade so the background-refresh gate embeds exactly what the caller's
    /// mode implies (a single automatic fast-path query must not stop the
    /// refresh embeddings; an explicit `--mode lexical` still passes `--no-embed`).
    refresh_sw: crate::switches::Switches,
    /// `true` when the strict-exact lexical fast path fired.
    fast_path_exact: bool,
    ops: crate::query::Operators,
    clean_query: String,
    intent: crate::model::Intent,
    hints: Vec<String>,
    snippet_query: String,
    filter_sql: Option<filter::CompiledFilter>,
}

enum PrepareOutcome {
    Ready(PreparedSearch),
    Empty(SearchResponse),
}

/// Merged lexical/vector candidate pool and open read-only handles from
/// [`Engine::recall_candidates`].
struct RecalledCandidates {
    cands: CandidatePool,
    open_conns: Vec<Option<rusqlite::Connection>>,
    alpha: f32,
    verify_vector_only: bool,
    passages: HashMap<ChunkKey, Passage>,
    paused: Vec<i64>,
}

impl RecalledCandidates {
    fn resume_after_rerank(&mut self) -> bool {
        // A failed version check invalidates the old results too. Fresh
        // recall isolates an unavailable collection from the healthy ones.
        self.open_conns.iter().flatten().zip(self.paused.drain(..))
            .all(|(conn, version)| matches!(resume_read(conn, version), Ok(true)))
    }
}

/// Shared read-only inputs for Phase 1 & Phase 2 collection tasks.
struct PhaseCtx<'a> {
    names: &'a [String],
    sw: &'a crate::switches::Switches,
    ops: &'a crate::query::Operators,
    clean_query: &'a str,
    hints: &'a [String],
    filter_sql: Option<&'a filter::CompiledFilter>,
    embedder: Option<&'a crate::provider::Embedder>,
    tok_opts: crate::tokenize::TokenizeOptions,
    explain: bool,
}

/// Isolated per-collection output merged deterministically in `names` order.
#[derive(Default)]
struct CollectionSlot {
    conn: Option<rusqlite::Connection>,
    unavailable: Option<String>,
    paused: Option<i64>,
    dims: usize,
    has_vectors: bool,
    vectorless: bool,
    notes: Vec<String>,
    proximity: Vec<(String, f32)>,
    lex_hits: Option<Vec<lexical::LexicalCandidate>>,
    hint_hits: Vec<Vec<lexical::LexicalCandidate>>,
    vec_rows: Vec<VectorRow>,
    any_vector_evidence: bool,
    /// Business date per *document path inside this collection*. Chunk ids are
    /// content-derived and repeat across collections, and a relative path such
    /// as `shared.md` exists in many vaults, so this map is never merged by
    /// path alone — the merge keys it by `(collection, path)`.
    dates: HashMap<String, crate::dates::BusinessDate>,
}

/// Where one candidate chunk really lives: the (collection, path) that owns it
/// and its line span. The key is the same one the backlink graph indexes by, so
/// lookups borrow it without cloning.
///
/// The retrieval arms already read these columns while they rank, so recording
/// them costs no extra query and pruning judges adjacency and per-file quota on
/// the real chunk. First writer wins, because two collections can hold the same
/// chunk id.
struct ChunkIdentity {
    text_hash: String,
    key: (String, String),
    direct: bool,
    seq: usize,
    line_start: usize,
    line_end: usize,
}

/// A chunk's identity across collections: `(collection, chunk_id)`. The same
/// `chunk_id` exists in two collections whenever two vaults hold an identical
/// file, so every accumulator is keyed by the pair, never by `chunk_id` alone.
pub(crate) type ChunkKey = (String, String);

pub(crate) struct Passage {
    pub text: String,
    title: Option<String>,
    heading: Option<String>,
}

impl Passage {
    fn rerank_text(&self) -> String {
        let mut doc = String::new();
        let [title, heading] = [&self.title, &self.heading].map(|s| {
            s.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(crate::chunk::fold_inline_base64_images)
        });
        if let Some(s) = &title { doc.push_str(&format!("Title: {s}\n")); }
        if let Some(s) = heading.filter(|h| Some(h) != title.as_ref()) {
            doc.push_str(&format!("Section: {s}\n"));
        }
        if !doc.is_empty() { doc.push('\n'); }
        doc.push_str(&self.text);
        doc
    }
}

/// Per-search candidate accumulators shared across the lexical, hint, and
/// vector arms of [`Engine::search_inner`].
#[derive(Default)]
struct CandidatePool {
    combined: fuse::KeyedRrfInput<ChunkKey>,
    bm25_norm: HashMap<ChunkKey, f32>,
    bm25_raw: HashMap<ChunkKey, f32>,
    vec_sim: HashMap<ChunkKey, f32>,
    // Business date per document, resolved from frontmatter/path and only
    // finally from mtime. A bulk re-clean (`.wxclean`) rewrites old files
    // with a fresh mtime, so using mtime directly would make a 2022 chat
    // and a 2026 chat tie on recency.
    //
    // Keyed by `(collection, path)`, never by chunk id
    // and never by path alone. Chunk ids are content-derived, so an identical
    // file yields the same id in two collections, and the same relative path
    // exists in two vaults; either key would let one collection's date leak
    // into the other's hits. Every chunk of one document shares the date, so
    // this also removes the per-chunk lookup the old map implied.
    doc_date: HashMap<(String, String), crate::dates::BusinessDate>,
    proximity: HashMap<ChunkKey, f32>,
    chunk_half_life: HashMap<ChunkKey, Option<f32>>,
    chunk_identity: HashMap<ChunkKey, ChunkIdentity>,
    // Whether the candidate's own collection can answer from a vector arm.
    //
    // A single run-level alpha applies one weight to hits from collections
    // that embed *and* to hits from collections that do not. For the latter
    // the vector arm contributed `vec_sim = 0`, so `(1-alpha) * bm25` quietly
    // demotes an exact lexical match in a reference corpus purely because
    // another collection in the same request happens to be embedded. The
    // weight a candidate is scored with must describe the arm that produced
    // it, so it is tracked per candidate and reported per hit.
    chunk_vec_capable: HashMap<ChunkKey, bool>,
}

impl CandidatePool {
    /// Record hits from a lexical pass (primary query when `damping` is `None`,
    /// or a `lex_hints` / synonym expansion when `damping` is `Some(factor)`).
    ///
    /// Primary hits write `bm25_norm` and `bm25_raw` directly; damped expansion
    /// hits only raise `bm25_norm` via `.max()` and fill `bm25_raw` only when
    /// absent so weaker expansion evidence never overwrites direct matches.
    fn record_lexical_hits_from_slot(
        &mut self,
        collection: &crate::config::Collection,
        has_vectors: bool,
        hits: Vec<lexical::LexicalCandidate>,
        damping: Option<f32>,
    ) {
        for h in hits {
            let key = (collection.name.clone(), h.chunk_id.clone());
            self.chunk_vec_capable.insert(key.clone(), has_vectors);
            self.chunk_identity
                .entry(key.clone())
                .or_insert_with(|| ChunkIdentity {
                    key: (collection.name.clone(), h.path),
                    direct: !h.fallback && damping.is_none(),
                    text_hash: h.text_hash,
                    seq: h.seq,
                    line_start: h.line_start,
                    line_end: h.line_end,
                });
            self.combined.keyword.push((key.clone(), h.rank));
            if let Some(factor) = damping {
                let damped = h.bm25_norm * factor;
                let e = self.bm25_norm.entry(key.clone()).or_insert(0.0);
                *e = e.max(damped);
                self.bm25_raw.entry(key.clone()).or_insert(h.bm25_raw);
            } else {
                self.bm25_norm.insert(key.clone(), h.bm25_norm);
                self.bm25_raw.insert(key.clone(), h.bm25_raw);
            }
            self.chunk_half_life.insert(key, collection.recency_half_life_days);
        }
    }
}

/// Resolve and cache one document's business date from SQLite.
///
/// Keyed by the document path *inside the collection being searched*: every
/// chunk of that document resolves to the same date, so one query per document
/// replaces one query per chunk. Two collections searching concurrently each
/// own a separate map, so the same path never shares a resolved date.
fn load_doc_date(
    conn: &rusqlite::Connection,
    path: &str,
    doc_dates: &mut HashMap<String, crate::dates::BusinessDate>,
) {
    if doc_dates.contains_key(path) {
        return;
    }
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT d.mtime, c.meta_json FROM docs d \
         JOIN chunks c ON c.path = d.path WHERE d.path = ?1 LIMIT 1",
    ) else {
        return;
    };
    let Ok((mtime, meta)) = stmt.query_row([path], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    }) else {
        return;
    };
    doc_dates.insert(path.to_string(), crate::dates::resolve(path, &meta, mtime));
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

/// Chunk identity and raw cosine distance. The caller owns the collection slot.
struct VectorRow {
    text_hash: String,
    chunk_id: String,
    path: String,
    seq: usize,
    line_start: usize,
    line_end: usize,
    distance: f32,
}

/// Map KNN rows that already satisfy the metadata filter to chunk ids. Verify
/// query operators (`"exact phrase"`, `-exclusion`) on the original fields.
///
/// Ranks are positions among the surviving rows. A plain query does not load
/// the fields inspected by query operators.
fn resolve_vector_rows(
    conn: &rusqlite::Connection,
    rows: Vec<(i64, f32)>,
    ops: &crate::query::Operators,
    tok_opts: crate::tokenize::TokenizeOptions,
    want: usize,
) -> Result<Vec<VectorRow>> {
    let check_ops = !ops.is_plain();
    let quoted = crate::query::QuotedClauses::new(ops);
    let sql = if check_ops {
        "SELECT c.chunk_id, c.path, c.line_start, c.line_end, c.seq, COALESCE(d.title, ''), COALESCE(c.heading, ''), c.text, c.meta_json, c.text_hash
         FROM vectors v
         JOIN chunks c ON c.chunk_id = v.chunk_id
         LEFT JOIN docs d ON d.path = c.path
         WHERE v.rowid = ?1"
    } else {
        "SELECT c.chunk_id, c.path, c.line_start, c.line_end, c.seq, c.text_hash FROM vectors v
         JOIN chunks c ON c.chunk_id = v.chunk_id WHERE v.rowid = ?1"
    };
    let mut stmt = conn.prepare_cached(sql)?;
    let mut out = Vec::new();
    for (rowid, distance) in rows {
        let mut q = stmt.query([rowid])?;
        let Some(r) = q.next()? else { continue };
        let cid: String = r.get(0)?;
        let path: String = r.get(1)?;
        if check_ops {
            let title: String = r.get(5)?;
            let heading: String = r.get(6)?;
            let text: String = r.get(7)?;
            let meta_json: String = r.get(8)?;
            let tags = extract_tags(&meta_json);
            let fields = operator_fields([&path, &title, &heading, &text], &tags);
            if !quoted.accepts_fields(&fields) || !ops.accepts_bare(&fields, tok_opts) {
                continue;
            }
        }
        let line_start = r.get::<_, u32>(2)? as usize;
        let line_end = r.get::<_, u32>(3)? as usize;
        let seq = r.get::<_, u32>(4)? as usize;
        out.push(VectorRow { text_hash: r.get("text_hash")?, chunk_id: cid, path, seq, line_start, line_end, distance });
        if out.len() >= want {
            break;
        }
    }
    Ok(out)
}

pub(crate) fn extract_tags(meta_json: &str) -> Vec<String> {
    use serde_json::Value;
    let Ok(Value::Object(mut meta)) = serde_json::from_str(meta_json) else {
        return Vec::new();
    };
    let Some(Value::Array(tags)) = meta.remove("tags") else {
        return Vec::new();
    };
    tags.into_iter()
        .filter_map(|tag| match tag {
            Value::String(s) => Some(s),
            _ => None,
        })
        .collect()
}

/// FTS indexes joined tags, but each tag is a separate field for query operators.
pub(crate) fn operator_fields<'a>(base: [&'a str; 4], tags: &'a [String]) -> Vec<&'a str> {
    base.into_iter().chain(tags.iter().map(String::as_str)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    #[test]
    fn recall_and_hydration_share_the_same_wal_snapshot() -> Result<()> {
        let (idx, cfg) = setup("consistent-read");
        let engine = Engine::new(&cfg, idx);
        let request = req("现金流", 2);
        let mut trace = SearchTrace::new(None);
        let PrepareOutcome::Ready(prep) = engine.prepare_search(&request, None, false, &mut trace)?
        else { panic!() };
        let recalled = engine.recall_candidates(&prep, false, &mut trace)?;
        let scored = engine.fuse_and_score(&recalled, &prep, &mut trace).unwrap();
        let writer = rusqlite::Connection::open(engine.db_path("wiki"))?;
        writer.execute("UPDATE chunks SET text='replacement'", [])?;
        let text = Engine::hydrate_text(&prep.names, &recalled.open_conns, &scored);
        assert!(!text.is_empty() && text.values().all(|p| p.text.contains("现金流")));
        drop(recalled);
        let busy: i32 = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        assert_eq!(busy, 0);
        Ok(())
    }

    #[test]
    fn failed_snapshot_resume_invalidates_only_local_results() -> Result<()> {
        let (idx, cfg) = setup("resume-error");
        let engine = Engine::new(&cfg, idx);
        let mut trace = SearchTrace::new(None);
        let PrepareOutcome::Ready(prep) = engine.prepare_search(&req("现金流", 2), None, false, &mut trace)?
        else { panic!() };
        let mut recalled = engine.recall_candidates(&prep, false, &mut trace)?;
        let conn = recalled.open_conns[0].as_ref().unwrap();
        recalled.paused.push(pause_read(conn)?);
        // Force BEGIN to fail. Local replay must still be possible.
        conn.execute_batch("BEGIN DEFERRED")?;
        assert!(!recalled.resume_after_rerank());
        Ok(())
    }

    #[test]
    fn unusable_search_slot_does_not_bypass_the_others() {
        let (idx, _) = setup("bad-search-slot");
        fs::create_dir(idx.join(".search-0.lock")).unwrap();
        let (permit, _guard) = search_slot(&idx);
        assert!(permit.is_some());
    }

    #[test]
    fn four_busy_search_slots_queue_only_multi_collection_queries() {
        let (idx, mut cfg) = setup("search-slots");
        let mut other = cfg.collections[0].clone();
        other.name = "other".into();
        cfg.collections.push(other);
        let engine = Engine::new(&cfg, idx.clone());
        let mut held: Vec<_> = (0..4).map(|i| {
            let file = crate::autosync::open_lock_file(&idx.join(format!(".search-{i}.lock")), true).unwrap();
            crate::autosync::try_lock(&file).unwrap();
            file
        }).collect();
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let engine = &engine;
            s.spawn(move || {
                let mut multi = req("现金流", 2);
                multi.collections.clear();
                tx.send(engine.search(&multi)).unwrap();
            });
            assert!(!engine.search(&req("现金流", 2)).unwrap().hits.is_empty());
            let waiting = rx.recv_timeout(Duration::from_millis(100));
            drop(held.remove(2));
            assert!(matches!(waiting, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            let answer = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert!(!answer.hits.is_empty());
            let slot = crate::autosync::open_lock_file(&idx.join(".search-2.lock"), false).unwrap();
            crate::autosync::try_lock(&slot).unwrap();
        });
    }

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
        index_collection(&plan, IndexMode::Manual).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "wiki"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault)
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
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
        // Direct callers are limited by distinct hints, unlike the CLI and MCP.
        r0.lex_hints = vec!["检索底座".into(); MAX_LEX_HINTS + 1];
        assert_eq!(e.search(&r0).unwrap().hits[0].path, "b.md");
        r0.lex_hints = (0..=MAX_LEX_HINTS).map(|i| format!("词{i}")).collect();
        assert!(e.search(&r0).is_err(), "more than MAX_LEX_HINTS must be refused");
    }

    #[test]
    fn an_oversized_query_or_hint_is_refused_before_any_work() {
        let (idx, cfg) = setup("query-cap");
        let e = Engine::new(&cfg, idx);
        let mut r0 = req("现金流", 5);
        // 3 bytes per character, so this is three times the cap.
        let over = "现".repeat(MAX_QUERY_BYTES);
        r0.query = &over;
        let err = e.search(&r0).unwrap_err();
        assert!(format!("{err:#}").contains("query must be at most"), "{err:#}");
        // Exactly at the cap is still a legal query.
        let at_cap = "a".repeat(MAX_QUERY_BYTES);
        r0.query = &at_cap;
        assert!(e.search(&r0).is_ok(), "the cap is inclusive");

        let mut r1 = req("现金流", 5);
        r1.lex_hints = vec!["词".repeat(MAX_LEX_HINT_BYTES)];
        let err = e.search(&r1).unwrap_err();
        assert!(format!("{err:#}").contains("lex hint 0 must be at most"), "{err:#}");
    }

    #[test]
    fn a_long_unspaced_cjk_query_stays_bounded() {
        let (idx, cfg) = setup("long-cjk");
        let e = Engine::new(&cfg, idx);
        // Two 600-character (1800-byte) legal unspaced CJK queries with >100
        // distinct bigrams: one matching the corpus (exercises selective
        // bigrams + widen_if_narrow) and one missing completely (exercises the
        // empty-result fallback OR).
        let distinct_tail: String = (0x4e00u32..0x4e00 + 597)
            .filter_map(char::from_u32)
            .collect();
        let matching = format!("现金流{distinct_tail}");
        let missing: String = (0x5100u32..0x5100 + 600)
            .filter_map(char::from_u32)
            .collect();
        for q in [matching.as_str(), missing.as_str()] {
            assert!(q.len() <= MAX_QUERY_BYTES);
            let mut r0 = req(q, 5);
            r0.mode = crate::switches::Mode::Lexical;
            let t = std::time::Instant::now();
            let r = e.search(&r0).unwrap();
            assert!(
                t.elapsed() < std::time::Duration::from_secs(10),
                "a legal long CJK query must stay bounded, took {:?}",
                t.elapsed()
            );
            assert!(r.took_ms < 10_000, "took_ms={}", r.took_ms);
        }
    }

    #[test]
    fn post_retrieval_early_return_gates_and_blank_query_does_not() {
        let (idx, mut cfg) = setup("early-gate");
        // Cooldown = 0 makes both halves non-vacuous: any call to the gate will
        // immediately emit `index_refresh:wiki:requested`.
        cfg.search.auto_sync_cooldown_secs = 0;
        cfg.search.query_operators = false;
        let e = Engine::new(&cfg, idx);

        // Blank query returns before validation/retrieval and must not trigger
        // a background refresh (preserving v0.4.0 semantics).
        let mut blank_req = req("   ", 5);
        blank_req.full_blood = Some(false);
        let blank = e.search(&blank_req).unwrap();
        assert!(blank.notes.iter().any(|n| n == "nothing_to_search_for"), "{:?}", blank.notes);
        assert!(
            !blank.notes.iter().any(|n| n.starts_with("index_refresh:")),
            "nothing_to_search_for must not schedule a refresh: {:?}",
            blank.notes
        );

        // Post-retrieval `no_candidates` still runs the gate after freezing
        // `took_ms` / `routing.total_ms` from a single sample.
        let miss = e.search(&req("完全不存在的词组", 5)).unwrap();
        assert!(miss.notes.iter().any(|n| n == "no_candidates"), "{:?}", miss.notes);
        assert!(
            miss.notes.iter().any(|n| n == "index_refresh:wiki:requested"),
            "post-retrieval empty return must still run the gate: {:?}",
            miss.notes
        );
        assert_eq!(miss.took_ms, miss.routing.as_ref().unwrap().total_ms);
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
    use crate::writer::{index_collection, IndexMode, IndexPlan};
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
        index_collection(&plan, IndexMode::Manual).unwrap();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "c"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault)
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
                })
            .unwrap()
    }

    fn tag_index(name: &str) -> (PathBuf, Config) {
        build(name, &[
            ("a.md", "---\ntags: [航运, 保险]\n---\n# E0425\n\nFirst note.\n"),
            ("b.md", "---\ntags: [航运保险]\n---\n# E0425\n\nSecond note.\n"),
            ("c.md", "---\ntags: [shipping, insurance]\n---\n# E0425\n\nThird note.\n"),
            ("d.md", "---\ntags: [shipping insurance]\n---\n# E0425\n\nFourth note.\n"),
        ])
    }

    // The identifier anchors exclusions and exercises the strict-exact token path.
    const TAG_QUERIES: &[(&str, &[&str])] = &[
        (r#""航运保险""#, &["b.md"]),
        (r#"E0425 -"航运保险""#, &["a.md", "c.md", "d.md"]),
        (r#""航运""#, &["a.md", "b.md"]),
        (r#"E0425 -"航运""#, &["c.md", "d.md"]),
        (r#""shipping insurance""#, &["d.md"]),
        (r#"E0425 -"shipping insurance""#, &["a.md", "b.md", "c.md"]),
        (r#""shipping" "insurance""#, &["c.md", "d.md"]),
        ("E0425 -航运保险", &["a.md", "c.md", "d.md"]),
    ];

    #[test]
    fn tag_boundaries_in_strict_exact_lexical_search() {
        let (idx, mut cfg) = tag_index("tag-lexical");
        // Keep every match even when NEAR rank bonuses create a score cliff.
        cfg.search.autocut_min_keep = 10;
        for &(query, expected) in TAG_QUERIES {
            let r = run(&cfg, idx.clone(), query, 10);
            assert!(r.notes.iter().any(|n| n == "fast_path:strict_exact"), "{query}");
            let mut paths: Vec<_> = r.hits.iter().map(|h| h.path.as_str()).collect();
            paths.sort_unstable();
            assert_eq!(paths, expected, "{query}");
        }
    }

    #[test]
    fn tag_boundaries_in_vector_rows() {
        let (idx, _) = tag_index("tag-vector");
        let conn = schema::open_ro(&idx.join("collections/c.sqlite")).unwrap();
        // The offline index already maps vector rowids to chunks.
        let mut stmt = conn.prepare(
            "SELECT v.rowid FROM vectors v JOIN chunks c ON c.chunk_id = v.chunk_id ORDER BY c.path",
        ).unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, 0.0))).unwrap()
            .collect::<rusqlite::Result<Vec<(i64, f32)>>>().unwrap();
        for &(query, expected) in TAG_QUERIES {
            let ops = crate::query::Operators::parse(query).unwrap();
            let hits = resolve_vector_rows(&conn, rows.clone(), &ops, Default::default(), 10).unwrap();
            assert_eq!(hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), expected, "{query}");
        }
    }

    #[test]
    fn tag_boundaries_in_matching_exclusion() {
        let (idx, _) = tag_index("tag-miss");
        let conn = schema::open_ro(&idx.join("collections/c.sqlite")).unwrap();
        for &(query, expected) in TAG_QUERIES {
            let Some(term) = query.strip_prefix("E0425 ") else { continue };
            let ops = crate::query::Operators::parse(query).unwrap();
            for path in ["a.md", "b.md", "c.md", "d.md"] {
                let id: String = conn.query_row(
                    "SELECT chunk_id FROM chunks WHERE path = ?1", [path], |r| r.get(0),
                ).unwrap();
                let reason = crate::miss::matching_exclusion(&conn, &id, &ops, Default::default()).unwrap();
                assert_eq!(reason.as_deref(), (!expected.contains(&path)).then_some(term), "{query} on {path}");
            }
        }
    }

    #[test]
    fn tag_boundaries_in_bare_exclusions() {
        // The writer normalizes tags to strings. Override stored JSON only for
        // irregular shapes, leaving an FTS match for the guard to verify.
        for (indexed, stored, term, excluded) in [
            ("[航运-保险]", None, "-航运保险", false),
            ("[航运_保险]", None, "-航运保险", false),
            ("[航运-保险, other]", None, "-航运保险", false),
            ("[航运_保险, other]", None, "-航运保险", false),
            ("[航运保险, other]", None, "-航运保险", true),
            ("[航运-保险]\nstatus: 中文", None, "-航运保险", false),
            ("[航运保险]", Some(r#""航运保险""#), "-航运保险", false),
            ("[航运保险]", Some(r#"{"x":"航运保险"}"#), "-航运保险", false),
            ("[航运保险]", Some(r#"[{"x":"航运保险"}]"#), "-航运保险", false),
            ("[123, 航运保险]", Some(r#"[123,"航运保险"]"#), "-航运保险", true),
            ("[航运保险]", Some(r#""航运保险""#), "-航", false),
            ("[draft]", Some(r#""draft""#), "-draft", false),
            ("[123, draft]", Some(r#"[123,"draft"]"#), "-123", false),
        ] {
            let body = format!("---\ntags: {indexed}\n---\n# E0425\n\nNote.\n");
            let (idx, mut cfg) = build("tag-bare", &[("note.md", &body)]);
            cfg.search.auto_sync = false;
            let conn = schema::open_rw(&idx.join("collections/c.sqlite"), 8, "int8").unwrap();
            if let Some(tags) = stored {
                conn.execute(
                    "UPDATE chunks SET meta_json = json_set(meta_json, '$.tags', json(?1))", [tags],
                ).unwrap();
            }
            let query = format!("E0425 {term}");
            let ops = crate::query::Operators::parse(&query).unwrap();
            let case = format!("{query} on {indexed}, stored={stored:?}");
            let want = usize::from(!excluded);
            for split in [false, true] {
                let mut q = lexical::LexQuery::new(&ops, 1);
                q.identifier_split = split;
                assert_eq!(lexical::search_ops(&conn, &q).unwrap().0.len(), want, "{case}, split={split}");
            }
            let r = run(&cfg, idx, &query, 1);
            assert!(r.notes.iter().any(|n| n == "fast_path:strict_exact"), "{case}");
            assert_eq!(r.hits.len(), want, "{case}");
            let (rowid, id): (i64, String) = conn.query_row(
                "SELECT rowid, chunk_id FROM vectors", [], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            let hits = resolve_vector_rows(&conn, vec![(rowid, 0.0)], &ops, Default::default(), 1).unwrap();
            assert_eq!(hits.len(), want, "{case}");
            let reason = crate::miss::matching_exclusion(&conn, &id, &ops, Default::default()).unwrap();
            assert_eq!(reason.as_deref(), excluded.then_some(term), "{case}");
        }
    }

    #[test]
    fn tag_boundaries_exclude_neighbours_before_the_vector_window() {
        check_tag_window("[航运保险, other]", "marine transport -航运保险");
        check_tag_window("[draft, other]", "marine transport -draft");
    }

    fn check_tag_window(tags: &str, query: &str) {
        let paths: Vec<_> = (0..OPERATOR_KNN_K).map(|i| format!("near{i}.md")).collect();
        let body = format!("---\ntags: {tags}\n---\nNearby.\n");
        let mut docs: Vec<_> = paths.iter().map(|p| (p.as_str(), body.as_str())).collect();
        docs.push(("target.md", "marine transport\n"));
        let (idx, mut cfg) = build("tag-window", &docs);
        cfg.search.auto_sync = false;
        cfg.provider.kind = "openai-compatible".into();
        cfg.provider.model = "mock-embed".into();
        cfg.provider.native_dims = 8;
        cfg.provider.base_url = crate::testutil::start_stub().0;
        let conn = schema::open_rw(&idx.join("collections/c.sqlite"), 8, "int8").unwrap();
        let profile = schema::profile_hash(&cfg.provider.kind, &cfg.provider.model, 8, "int8");
        schema::upsert_meta(&conn, "profile_hash", &profile).unwrap();
        // Give every neighbour the stub's query vector so the target ranks just outside k.
        let near = crate::testutil::fake_vector("marine transport");
        let mut far = near.clone();
        far[0] += 32.0;
        let mut stmt = conn.prepare(
            "SELECT v.rowid, c.path FROM vectors v JOIN chunks c USING(chunk_id)",
        ).unwrap();
        let items = stmt.query_map([], |r| {
            let target = r.get::<_, String>(1)? == "target.md";
            Ok((r.get(0)?, if target { far.clone() } else { near.clone() }))
        }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(vector::write_embeddings(&conn, 8, "int8", &items).unwrap(), OPERATOR_KNN_K + 1);

        for status in ["stable", "中文"] {
            conn.execute("UPDATE chunks SET meta_json = json_set(meta_json, '$.status', ?1)", [status]).unwrap();
            let r = run(&cfg, idx.clone(), query, 10);
            assert!(
                !r.notes.iter().any(|n| n.starts_with("vector_operator_window_exhausted")),
                "{query}, status={status}: {:?}", r.notes,
            );
            assert_eq!(r.hits.len(), 1, "{:?}", r.notes);
            assert_eq!(r.hits[0].path, "target.md");
            assert_eq!(r.hits[0].score_breakdown.as_ref().unwrap().vector_rank, Some(1), "{:?}", r.notes);
        }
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

    #[test]
    fn only_kept_hits_reserve_bodies_and_file_slots() {
        // The path match ranks both chunks of needle.md above their copies.
        // Its second chunk loses on file rules. The copy's first loses on
        // content, so its second must still be eligible under both rules.
        let body = format!("needle needle {}\nneedle {}", "x".repeat(240), "y".repeat(240));
        let (idx, mut cfg) = build("mmr-copies", &[("needle.md", &body), ("copy.md", &body)]);
        cfg.search.full_blood = false;
        cfg.search.autocut_enabled = false;
        for (adjacent, quota) in [(true, 0), (false, 1)] {
            cfg.search.dedup_adjacent = adjacent;
            cfg.search.max_per_path = quota;
            let r = run(&cfg, idx.clone(), "needle", 2);
            let kept: Vec<_> = r.hits.iter().map(|h| (h.path.as_str(), h.seq)).collect();
            assert_eq!(kept, [("needle.md", 0), ("copy.md", 1)], "adjacent={adjacent}, quota={quota}");
        }
    }

    #[test]
    fn exact_copies_do_not_fill_the_mmr_window() {
        let paths: Vec<_> = (0..45).map(|i| format!("copy{i}.md")).collect();
        let mut docs: Vec<_> = paths.iter().map(|p| (p.as_str(), "needle needle needle")).collect();
        docs.push(("distinct.md", "needle and a completely different topic"));
        let (idx, mut cfg) = build("mmr-window", &docs);
        cfg.search.autocut_min_keep = 3;
        let r = run(&cfg, idx, "needle", 3);
        assert_eq!(r.hits.len(), 2);
        assert_eq!(r.hits[1].path, "distinct.md");
        assert_eq!(r.hits[1].score_breakdown.as_ref().unwrap().keyword_rank, Some(46));
    }

    #[test]
    fn mmr_reads_the_survivors_after_a_long_document_hits_its_quota() {
        let long: String = (0..2000).map(|i| format!("needle needle needle needle {i} ")).collect();
        let (idx, mut cfg) = build("mmr-quota", &[
            ("long.md", &long),
            ("copy.md", "needle needle needle needle 456"),
            ("distinct.md", "needle unrelated characters and a completely different topic"),
        ]);
        cfg.search.max_per_path = 1;
        cfg.search.mmr_lambda = 0.0;
        cfg.search.autocut_min_keep = 2;
        let r = run(&cfg, idx, "needle", 2);
        assert_eq!(r.hits[0].path, "long.md");
        assert_eq!(r.hits[1].path, "distinct.md");
        assert!(r.hits[1].score_breakdown.as_ref().unwrap().keyword_rank.unwrap() > 40);
    }

    /// One long note fills the ranking, so the two weak documents behind it rank
    /// past the old 100-candidate budget.
    #[test]
    fn weak_documents_behind_a_long_note_keep_their_identity() {
        let (idx, mut cfg) = build(
            "wide",
            &[
                ("long.md", &format!("# long\n\n{}\n", "needle ".repeat(6000))),
                ("w1.md", "needle alpha beta gamma delta\nsecond filler line here\n"),
                ("w2.md", "needle epsilon zeta eta theta\nanother filler line\n"),
            ],
        );
        cfg.search.autocut_enabled = true;
        cfg.search.autocut_min_keep = 10;
        let r = run(&cfg, idx, "needle", 10);
        for path in ["w1.md", "w2.md"] {
            let h = r.hits.iter().find(|h| h.path == path).unwrap_or_else(|| {
                panic!(
                    "{path} dropped: {:?}",
                    r.hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>()
                )
            });
            assert_eq!(h.collection, "c", "identity lost on {path}");
            assert_eq!((h.line_start, h.line_end), (1, 2), "wrong span on {path}");
            assert!(!h.snippet.is_empty(), "no snippet on {path}");
            let rank = h.score_breakdown.as_ref().and_then(|b| b.keyword_rank).unwrap();
            assert!(rank > 100, "{path} ranked {rank}, expected rank > 100");
        }
        for h in &r.hits {
            assert!(!h.path.is_empty() && !h.collection.is_empty(), "anonymous hit {:?}", h.chunk_id);
        }
    }
}

#[cfg(test)]
mod business_date_recency {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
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
        index_collection(&plan, IndexMode::Manual).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "c"
path = {}
include_by_default = true
recency_half_life_days = 365
"#,
            serde_json::json!(vault)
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
                })
            .unwrap()
    }

    #[test]
    fn a_restamped_old_document_does_not_earn_fresh_recency() {
        let (idx, mut cfg) = build_restamped("restamp");
        // Inspect both copies before exact-body deduplication.
        cfg.search.full_blood = false;
        cfg.search.mmr = false;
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
        assert_eq!(r.hits.len(), 1, "exact copies keep the highest final score");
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
    use crate::writer::{index_collection, IndexMode, IndexPlan};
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
        index_collection(&plan, IndexMode::Manual).unwrap();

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
path = {}
include_by_default = true
{}
"#,
            serde_json::json!(vault),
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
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
    use crate::writer::{index_collection, EmbedPass, IndexMode, IndexPlan};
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
full_blood = false
autocut_enabled = false
max_per_path = 0

[[collections]]
name = "wiki"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault)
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
            embed: Some(EmbedPass { embedder: &e, concurrency: 1, max_pending: 0 }),
        }, IndexMode::Manual)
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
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
    fn quoted_phrase_keeps_exact_intent_alpha_zero() {
        let (idx, vault, url) = build("quoted-intent");
        let cfg = cfg_for(&url, "mock-embed", &vault);
        let e = Engine::new(&cfg, idx);
        let r = e.search(&req(r#""现金流""#)).unwrap();
        assert_eq!(
            r.routing.as_ref().unwrap().alpha,
            0.0,
            "a pure quoted phrase must classify as Intent::Exact (alpha=0.0): {:?}",
            r.routing
        );
        assert_eq!(r.hits.first().map(|h| h.path.as_str()), Some("concepts/a.md"));
    }

    #[test]
    fn vector_arm_exclusions_match_tags_and_word_boundaries() {
        let (url, _log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-vec-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("tagged.md"),
            "---\ntags: [draft]\n---\n# Ledger\n\nCashflow ledger entry.\n",
        )
        .unwrap();
        fs::write(
            vault.join("good.md"),
            "# Rust\n\nA good rust guide comparing C and systems programming.\n",
        )
        .unwrap();
        fs::write(vault.join("cpp.md"), "# Rust\n\nA rust and C++ guide.\n").unwrap();
        let idx = root.join("state");
        let db = idx.join("collections/wiki.sqlite");
        let cfg = cfg_for(&url, "mock-embed", &vault);
        let emb = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: emb.provider_id(),
            model_id: emb.model_id(),
            embed: Some(EmbedPass {
                embedder: &emb,
                concurrency: 1,
                max_pending: 0,
            }),
        }, IndexMode::Manual)
        .unwrap();

        let e = Engine::new(&cfg, idx);
        // `-draft` must exclude `tagged.md` (which has `draft` only in frontmatter tags)
        // from the vector arm too, not just BM25F.
        let r = e.search(&req("rust -draft")).unwrap();
        assert!(
            r.hits.iter().all(|h| h.path != "tagged.md"),
            "tagged.md leaked through the vector arm: {:?}",
            r.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
        );
        // `-go` must NOT exclude `good.md` (substring inside `good`) from the vector arm.
        let r2 = e.search(&req("rust -go")).unwrap();
        let good = r2
            .hits
            .iter()
            .find(|h| h.path == "good.md")
            .expect("good.md must survive `-go`");
        assert!(
            good.score_breakdown.as_ref().unwrap().vector_rank.is_some(),
            "vector arm must keep whole-word non-matches like `good` under `-go`"
        );
        let positive = e.search(&req(r#"rust "C++""#)).unwrap();
        assert_eq!(positive.hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["cpp.md"]);
        assert!(positive.hits[0].score_breakdown.as_ref().unwrap().vector_rank.is_some());
        let negative = e.search(&req(r#"rust -"C++""#)).unwrap();
        assert!(negative.hits.iter().all(|h| h.path != "cpp.md"));
        assert!(negative.hits.iter().any(|h| h.path == "good.md" && h.score_breakdown.as_ref().unwrap().vector_rank.is_some()));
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
            seq: 0,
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
    use crate::writer::{index_collection, EmbedPass, IndexMode, IndexPlan};
    use std::fs;

    struct Fixture {
        idx: std::path::PathBuf,
        vault: std::path::PathBuf,
        url: String,
    }

    /// Two collections over two vaults, both embedded through the local stub.
    fn build(name: &str) -> Fixture {
        build_with_dims(name, 8)
    }

    fn build_with_dims(name: &str, first_dims: usize) -> Fixture {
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
                dims: if coll == "a" { first_dims } else { 8 },
                quant: "int8",
                provider_id: e.provider_id(),
                model_id: e.model_id(),
                embed: Some(EmbedPass { embedder: &e, concurrency: 1, max_pending: 0 }),
            }, IndexMode::Manual)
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
path = {a}
include_by_default = true

[[collections]]
name = "b"
path = {b}
include_by_default = true
"#,
            a = serde_json::json!(vault.join("a")),
            b = serde_json::json!(vault.join("b")),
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
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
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
    fn only_compatible_vector_collections_trigger_query_embedding() {
        let f = build("compatible");
        let (url, requests) = start_stub();
        for parallel in [false, true] {
            let mut cfg = cfg_for(&url, &f.vault, "[search]\nquery_cache_enabled=false\nauto_sync=false");
            cfg.search.parallel = parallel;
            cfg.collections[0].mrl_dimensions = Some(4);
            cfg.collections[0].embed = false;
            let search = |cfg: &Config| Engine::new(cfg, f.idx.clone()).search(&req("现金流")).unwrap();
            let mixed = search(&cfg);
            assert!(!mixed.notes.iter().any(|n| n.starts_with("profile_mismatch")), "{:?}", mixed.notes);
            assert!(mixed.routing.unwrap().alpha > 0.0);
            assert_eq!(requests.lock().unwrap().len(), 1);
            requests.lock().unwrap().clear();
            cfg.provider.model = "other".into();
            let lexical = search(&cfg);
            assert_eq!(lexical.routing.unwrap().alpha, 0.0);
            assert_eq!(lexical.hits.len(), 2);
            assert!(requests.lock().unwrap().is_empty());
            cfg.provider.model = "mock-embed".into();
            cfg.provider.native_dims = 4;
            cfg.collections[1].mrl_dimensions = Some(8);
            assert_eq!(search(&cfg).routing.unwrap().alpha, 0.0);
            assert!(requests.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn query_cache_checks_the_selected_collection_dimensions() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let f = build_with_dims("mrl-cache", 4);
        let bad_prefix = Arc::new(AtomicBool::new(true));
        let stub_prefix = bad_prefix.clone();
        let url = crate::testutil::start_stub_response(move |_| {
            let head = if stub_prefix.load(Ordering::Relaxed) { 0.0 } else { 1.0 };
            serde_json::json!({ "data": [{ "index": 0, "embedding": [head, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0] }] }).to_string()
        });
        let mut cfg = cfg_for(&url, &f.vault, "[search]\nauto_sync = false\n");
        cfg.collections[0].mrl_dimensions = Some(4);
        let engine = Engine::new(&cfg, f.idx);
        let cache_hit = |collection: &str| {
            let response = engine.search(&SearchRequest {
                collections: vec![collection.into()],
                ..req("cashflow")
            }).unwrap();
            response.notes.iter().any(|note| note == "query_cache_hit")
        };

        assert!(!cache_hit("a"));
        assert!(!cache_hit("b"), "a must not cache the unusable prefix");
        assert!(cache_hit("b"), "the native vector is valid for b");
        bad_prefix.store(false, Ordering::Relaxed);
        assert!(!cache_hit("a"), "a must retry rather than use b's cached vector");
        assert!(cache_hit("a"), "the repaired vector is now reusable for a");
        // An invalid width in a cannot make b pay to repeat this query.
        let idx = engine.index_dir;
        cfg.collections[0].mrl_dimensions = Some(16);
        let mixed = Engine::new(&cfg, idx.clone()).search(&req("cashflow")).unwrap();
        assert!(mixed.routing.unwrap().cache_hit);
        cfg.provider.native_dims = 0;
        cfg.collections[1].mrl_dimensions = Some(8);
        cfg.collections[0].name = "unbuilt".into();
        let engine = Engine::new(&cfg, idx);
        assert!(!engine.search(&req("fresh query")).unwrap().routing.unwrap().cache_hit);
        assert!(engine.search(&req("fresh query")).unwrap().routing.unwrap().cache_hit);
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
        let broken = SearchRequest { collections: vec!["a".into()], ..req("现金流") };
        assert!(e.search(&broken).unwrap_err().to_string().contains("collection_unavailable:a"));
        let r = e.search(&req("现金流")).unwrap();
        assert_eq!(r.hits.len(), 1, "collection b still answers: {:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.starts_with("collection_unavailable:a")), "{:?}", r.notes);
        let stats = e.status();
        let a = stats.iter().find(|s| s.name == "a").unwrap();
        let b = stats.iter().find(|s| s.name == "b").unwrap();
        assert!(a.error.is_some(), "the broken collection reports itself: {a:?}");
        assert!(b.error.is_none() && b.chunks > 0, "{b:?}");
    }
}

#[cfg(test)]
mod v030_mechanisms {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    /// A vault with a hub note two others link to, a draft-only phrase, and a
    /// synonym pair. Offline (provider `none`) so every assertion is about
    /// keyword-side mechanics and costs no provider call.
    fn build(name: &str, extra_search: &str) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-v030-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("concepts")).unwrap();
        fs::create_dir_all(vault.join("notes")).unwrap();

        // The hub: pointed at by two other notes.
        fs::write(
            vault.join("concepts/hub.md"),
            "# 资金流\n\n资金流是现金流入与流出的时间序列，衡量企业的支付能力。\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/a.md"),
            "# 笔记甲\n\n继续看 [[concepts/hub]] 里的资金流定义。\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/b.md"),
            "# 笔记乙\n\n资金流的另一处提及，也指向 [[concepts/hub|Hub]]。\n",
        )
        .unwrap();
        // Two notes that both mention 资金流, so a boost has something to order.
        fs::write(
            vault.join("notes/leaf.md"),
            "# 叶子\n\n资金流这个说法在这里只出现一次，没有任何人链接它。\n",
        )
        .unwrap();
        // A note that mentions the excluded term.
        fs::write(
            vault.join("notes/draft.md"),
            "# 草稿\n\n这是一份资金流的 draft 草稿，还没定稿。\n",
        )
        .unwrap();
        // A note containing the K8s acronym, for the synonym group.
        fs::write(
            vault.join("notes/k8s.md"),
            "# K8s\n\nK8s 是 Kubernetes 的缩写，负责编排。\n",
        )
        .unwrap();
        fs::write(
            vault.join("notes/cluster.md"),
            "# 集群\n\nKubernetes 的调度与节点管理，与缩写无关的正文。\n",
        )
        .unwrap();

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
        index_collection(&plan, IndexMode::Manual).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

{synonyms}

[search]
{extra_search}

[[collections]]
name = "wiki"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault),
            synonyms = r#"[synonyms]
groups = [["K8s", "Kubernetes"]]"#,
        ))
        .unwrap();
        (idx, cfg)
    }

    fn ask<'a>(q: &'a str, limit: usize) -> SearchRequest<'a> {
        SearchRequest {
            query: q,
            collections: vec!["wiki".into()],
            limit,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
            mode: crate::switches::Mode::Hybrid,
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
        }
    }

    fn paths(r: &crate::model::SearchResponse) -> Vec<String> {
        r.hits.iter().map(|h| h.path.clone()).collect()
    }

    fn has_note(r: &crate::model::SearchResponse, want: &str) -> bool {
        r.notes.iter().any(|n| n.starts_with(want))
    }

    #[test]
    fn the_index_builds_a_link_graph_and_reports_it() {
        let (idx, _cfg) = build("graph", "");
        let db = idx.join("collections/wiki.sqlite");
        let conn = crate::schema::open_ro(&db).unwrap();
        let deg = crate::backlink::indegrees(&conn).unwrap();
        assert_eq!(deg.get("concepts/hub.md"), Some(&2), "two notes link here: {deg:?}");
        assert!(!deg.contains_key("notes/leaf.md"), "nothing links to the leaf");
        assert_eq!(crate::backlink::count_links(&conn).unwrap(), 2);
    }

    #[test]
    fn a_linked_note_outranks_an_unlinked_note_it_would_tie_with() {
        let (idx, cfg) = build("boost", "full_blood = false\nautocut_enabled = false\n");
        let e = Engine::new(&cfg, idx);
        let req = ask("资金流", 10);
        let mut trace = super::SearchTrace::new(None);
        let super::PrepareOutcome::Ready(prep) = e.prepare_search(&req, None, false, &mut trace).unwrap()
        else { panic!() };
        let recalled = e.recall_candidates(&prep, true, &mut trace).unwrap();
        let before = e.fuse_and_score(&recalled, &prep, &mut trace).unwrap();
        assert!(before.iter().any(|h| h.path == "concepts/hub.md"));
        assert!(before.iter().all(|h| h.score_breakdown.as_ref().unwrap().backlink_boost == 0.0));
        drop(recalled);
        let r = e.search(&ask("资金流", 10)).unwrap();
        let hub = r
            .hits
            .iter()
            .find(|h| h.path == "concepts/hub.md")
            .unwrap_or_else(|| panic!("hub missing: {:?}", paths(&r)));
        let leaf = r
            .hits
            .iter()
            .find(|h| h.path == "notes/leaf.md")
            .unwrap_or_else(|| panic!("leaf missing: {:?}", paths(&r)));
        let hb = hub.score_breakdown.as_ref().unwrap().backlink_boost;
        let lb = leaf.score_breakdown.as_ref().unwrap().backlink_boost;
        assert!(hb > 0.0, "the hub earns a graph bonus: {hb}");
        assert_eq!(lb, 0.0, "the leaf earns none");
        assert!(hub.score > leaf.score, "hub {} vs leaf {}", hub.score, leaf.score);
    }

    #[test]
    fn the_graph_can_be_switched_off_without_touching_the_index() {
        let (idx, cfg) = build("boost-off", "backlink_boost = false\nfull_blood = false\n");
        let e = Engine::new(&cfg, idx);
        let r = e.search(&ask("资金流", 10)).unwrap();
        for h in &r.hits {
            assert_eq!(
                h.score_breakdown.as_ref().unwrap().backlink_boost,
                0.0,
                "{} still got a graph bonus",
                h.path
            );
        }
    }

    #[test]
    fn a_quoted_phrase_is_required_verbatim() {
        let (idx, cfg) = build("phrase", "");
        let e = Engine::new(&cfg, idx);
        // A two-word phrase that exists in the hub note only.
        let r = e.search(&ask(r#""现金流入与流出""#, 10)).unwrap();
        assert_eq!(paths(&r), ["concepts/hub.md"], "{:?}", r.notes);
        assert!(has_note(&r, "query_operators:"), "{:?}", r.notes);
        // The same terms in the other order are a different phrase: zero hits.
        let r = e.search(&ask(r#""流出与流入现金""#, 10)).unwrap();
        assert!(r.hits.is_empty(), "order matters: {:?}", paths(&r));
    }

    #[test]
    fn an_exclusion_removes_only_the_notes_that_contain_it() {
        let (idx, cfg) = build("exclude", "full_blood = false\nautocut_enabled = false\n");
        let e = Engine::new(&cfg, idx);
        let all = e.search(&ask("资金流", 20)).unwrap();
        assert!(paths(&all).contains(&"notes/draft.md".to_string()), "{:?}", paths(&all));
        let filtered = e.search(&ask("资金流 -draft", 20)).unwrap();
        assert!(
            !paths(&filtered).contains(&"notes/draft.md".to_string()),
            "the excluded note survived: {:?}",
            paths(&filtered)
        );
        assert!(paths(&filtered).contains(&"concepts/hub.md".to_string()), "{:?}", paths(&filtered));
    }

    #[test]
    fn an_exclusion_that_would_leave_nothing_falls_back_to_literal_text() {
        let (idx, cfg) = build("exclude-only", "");
        let e = Engine::new(&cfg, idx);
        // `-draft` alone has nothing to rank on: it must not error and must not
        // return the whole corpus in arbitrary order.
        let r = e.search(&ask("-draft", 10)).unwrap();
        assert!(has_note(&r, "query_operators_not_applied"), "{:?}", r.notes);
        assert!(r.hits.len() <= 10);
    }

    #[test]
    fn an_unterminated_quote_is_a_clear_error() {
        let (idx, cfg) = build("quote-err", "");
        let e = Engine::new(&cfg, idx);
        let err = format!("{:#}", e.search(&ask(r#"资金流 "现金流入"#, 5)).unwrap_err());
        assert!(err.contains("unterminated quote"), "{err}");
        assert!(err.contains("byte "), "{err}");
    }

    #[test]
    fn an_unanchored_quote_is_diagnosed() {
        let (idx, cfg) = build("unanchored-quote", "");
        let e = Engine::new(&cfg, idx);
        for query in [r#""***" "---""#, "\"\u{0345}\""] {
            let err = e.search(&ask(query, 5)).unwrap_err();
            assert!(err.to_string().contains("indexed"), "{query:?}: {err:#}");
        }
    }

    #[test]
    fn operators_off_treats_the_query_as_literal_text() {
        let (idx, cfg) = build("ops-off", "query_operators = false\nfull_blood = false\n");
        let e = Engine::new(&cfg, idx);
        // With the switch off, the quotes are literal characters and the
        // unterminated form is not an error.
        let r = e.search(&ask(r#"资金流 "现金流入"#, 10)).unwrap();
        assert!(!has_note(&r, "query_operators:"), "{:?}", r.notes);
    }

    #[test]
    fn a_synonym_group_injects_a_hint_that_finds_the_other_spelling() {
        let (idx, cfg) = build("synonyms", "full_blood = false\nautocut_enabled = false\n");
        let e = Engine::new(&cfg, idx);
        // `K8s` occurs only in k8s.md; the hint `Kubernetes` also reaches
        // cluster.md, which the query alone cannot.
        let r = e.search(&ask("K8s", 10)).unwrap();
        assert!(has_note(&r, "synonyms:"), "{:?}", r.notes);
        assert_eq!(paths(&r)[0], "notes/k8s.md", "the exact note still wins first");
        assert!(
            paths(&r).contains(&"notes/cluster.md".to_string()),
            "the synonym reached the other spelling: {:?}",
            paths(&r)
        );
    }

    #[test]
    fn synonyms_off_means_zero_cost_and_no_hint() {
        let (idx, mut cfg) = build("synonyms-off", "full_blood = false\nautocut_enabled = false\n");
        cfg.synonyms.enabled = false;
        let e = Engine::new(&cfg, idx);
        let r = e.search(&ask("K8s", 10)).unwrap();
        assert!(!has_note(&r, "synonyms:"), "synonyms.enabled=false with full_blood=false must not expand: {:?}", r.notes);
        assert!(!paths(&r).contains(&"notes/cluster.md".to_string()), "{:?}", paths(&r));
        // Turning full_blood back on per-call overrides synonyms.enabled=false.
        let r_fb = e
            .search(&SearchRequest { full_blood: Some(true), ..ask("K8s", 10) })
            .unwrap();
        assert!(has_note(&r_fb, "synonyms:"), "full_blood=true turns wired synonyms back on: {:?}", r_fb.notes);
    }

    #[test]
    fn full_blood_is_reported_in_routing_and_can_be_overridden_per_call() {
        let (idx, cfg) = build("full-blood", "full_blood = false\nautocut_enabled = false\n");
        let e = Engine::new(&cfg, idx);
        let off = e.search(&ask("资金流", 10)).unwrap();
        let r = off.routing.as_ref().unwrap();
        assert!(!r.full_blood);
        assert_eq!(r.mode, "hybrid");
        let sw = r.switches.as_ref().unwrap();
        let autocut = sw.iter().find(|s| s.name == "autocut").unwrap();
        assert!(!autocut.effective && !autocut.overridden, "{autocut:?}");

        let on = e
            .search(&SearchRequest { full_blood: Some(true), ..ask("资金流", 10) })
            .unwrap();
        let r = on.routing.as_ref().unwrap();
        assert!(r.full_blood);
        let autocut = r.switches.as_ref().unwrap().iter().find(|s| s.name == "autocut").unwrap().clone();
        assert!(autocut.effective && autocut.overridden, "full_blood overrode it: {autocut:?}");
        assert!(has_note(&on, "full_blood_override:autocut"), "{:?}", on.notes);
    }

    #[test]
    fn lexical_mode_skips_the_provider_entirely() {
        let (idx, cfg) = build("mode", "");
        let e = Engine::new(&cfg, idx);
        let r = e
            .search(&SearchRequest { mode: crate::switches::Mode::Lexical, ..ask("资金流", 10) })
            .unwrap();
        let routing = r.routing.as_ref().unwrap();
        assert_eq!(routing.mode, "lexical");
        assert_eq!(routing.alpha, 0.0, "no semantic weight in lexical mode");
        assert_eq!(routing.vector_ms, 0, "no vector arm ran");
        assert!(!r.hits.is_empty(), "keyword search still answers");
        let sw = routing.switches.as_ref().unwrap();
        for name in ["vectors", "rerank", "query_cache"] {
            let s = sw.iter().find(|s| s.name == name).unwrap();
            assert!(!s.effective, "{name} must be off in lexical mode: {s:?}");
        }
    }

    #[test]
    fn lexical_mode_with_rerank_is_a_usage_error() {
        let (idx, cfg) = build("mode-rerank", "");
        let e = Engine::new(&cfg, idx);
        let err = e
            .search(&SearchRequest {
                mode: crate::switches::Mode::Lexical,
                rerank: Some(true),
                ..ask("资金流", 10)
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("cannot be combined"), "{err:#}");
    }

    #[test]
    fn the_three_new_mechanisms_appear_in_the_status_report() {
        let (_idx, cfg) = build("status", "");
        let ms = crate::mechanisms::global(&cfg);
        for name in ["full_blood", "backlink_boost", "query_operators", "synonyms"] {
            let m = ms
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("{name} missing from the report"));
            assert!(m.enabled, "{name} should be on by default: {m:?}");
            assert!(!m.value.is_empty(), "{name} reports no value");
        }
        let fb = ms.iter().find(|m| m.name == "full_blood").unwrap();
        assert!(fb.value.contains("on"), "{fb:?}");
    }

    #[test]
    fn prune_ignores_foreign_databases_logs_and_unowned_sidecars() {
        let (idx, cfg) = build("orphans-foreign", "query_cache_enabled = false");
        let e = Engine::new(&cfg, idx.clone());
        let foreign = e.db_path("other");
        rusqlite::Connection::open(&foreign).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE notes(body);").unwrap();
        let original = fs::read(&foreign).unwrap();
        let files = [
            "keen.log", "keen.log.1", "collections/plain.sqlite", "collections/other.sqlite.sync",
            "collections/lone.sqlite-wal", "collections/lone.sqlite-shm", "collections/lone.sqlite.sync",
            "query_cache.db-wal", "query_cache.db-shm",
        ];
        for path in files {
            fs::write(idx.join(path), b"keep").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(e.db_path("wiki"), e.db_path("alias")).unwrap();

        let listed = e.orphan_indexes().unwrap();
        let removed = e.prune_orphans().unwrap();
        assert!(listed.is_empty() && removed.is_empty(), "{listed:?} / {removed:?}");
        assert!(!foreign.with_extension("sqlite-wal").exists());
        assert!(!foreign.with_extension("sqlite-shm").exists());
        assert_eq!(fs::read(foreign).unwrap(), original);
        for path in files {
            assert_eq!(fs::read(idx.join(path)).unwrap(), b"keep");
        }
    }

    #[test]
    fn prune_skips_a_collection_marker_without_the_index_tables() {
        let (idx, cfg) = build("orphans-partial", "");
        let e = Engine::new(&cfg, idx);
        let path = e.db_path("partial");
        rusqlite::Connection::open(&path).unwrap()
            .pragma_update(None, "application_id", schema::APPLICATION_ID).unwrap();
        assert!(e.orphan_indexes().unwrap().is_empty());
        assert!(e.prune_orphans().unwrap().is_empty());
        assert!(path.exists());
    }

    #[test]
    fn missing_vector_pages_block_writes_and_pruning() -> Result<()> {
        let (idx, cfg) = build("orphan-pages", "");
        let engine = Engine::new(&cfg, idx);
        for (name, selector) in [("middle", "32768"), ("last", "(SELECT max(pos) FROM turso_pages)")] {
            let path = engine.db_path(name);
            let db = schema::open_rw(&path, 8192, "f32")?;
            schema::upsert_meta(&db, "profile_hash", &schema::profile_hash("test", "pages", 8192, "f32"))?;
            let rows: Vec<_> = (1..=4).map(|i| (i, vec![0.5; 8192])).collect();
            vector::write_embeddings(&db, 8192, "f32", &rows)?;
            drop(db);
            assert_eq!(engine.orphan_indexes()?.len(), 1);
            let db = schema::open_rw(&path, 8192, "f32")?;
            assert_eq!(db.execute(&format!("DELETE FROM turso_pages WHERE pos={selector}"), [])?, 1);
            drop(db);
            let before = fs::read(&path)?;
            assert!(schema::open_rw(&path, 8192, "f32").is_err());
            assert!(engine.prune_orphans()?.is_empty());
            assert_eq!(fs::read(path)?, before);
        }
        Ok(())
    }

    #[test]
    fn prune_skips_a_collection_with_an_uncheckpointed_owner_change() {
        let (idx, cfg) = build("orphans-wal", "");
        let e = Engine::new(&cfg, idx);
        let path = e.db_path("detached");
        let conn = schema::open_rw(&path, 8, "int8").unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA application_id=99887;").unwrap();
        assert!(schema::check_version(&schema::open_immutable(&path).unwrap()).is_ok());
        assert!(schema::check_version(&conn).is_err());
        assert!(e.orphan_indexes().unwrap().is_empty());
        assert!(e.prune_orphans().unwrap().is_empty());
        assert!(path.exists() && path.with_extension("sqlite-wal").exists());
    }

    #[test]
    fn prune_keeps_a_foreign_query_cache_database() {
        let (idx, cfg) = build("orphans-cache", "query_cache_enabled = false");
        let cache = idx.join("query_cache.db");
        let e = Engine::new(&cfg, idx);
        for mixed in [false, true] {
            // Even a real cache may share a database with unrelated data.
            let ddl = if mixed {
                crate::qcache::QueryCache::open(&cache, 16).unwrap();
                "CREATE TABLE notes(body);"
            } else {
                "CREATE TABLE query_cache(body);"
            };
            let conn = rusqlite::Connection::open(&cache).unwrap();
            conn.execute_batch(ddl).unwrap();
            // The unrelated table might still be in the WAL.
            assert!(e.orphan_indexes().unwrap().is_empty());
            drop(conn);
            assert!(e.orphan_indexes().unwrap().is_empty());
            assert!(e.prune_orphans().unwrap().is_empty());
            assert!(cache.exists());
            fs::remove_file(&cache).unwrap();
        }
    }

    #[test]
    fn prune_orphans_skips_collection_while_sync_lock_is_held() {
        let (idx, mut cfg) = build("orphans-locked", "");
        cfg.collections.clear();
        let e = Engine::new(&cfg, idx);
        let orphan = e.db_path("wiki");
        let lock = crate::autosync::sync_lock_path(&orphan);
        let holder = fs::OpenOptions::new().read(true).write(true).open(&lock).unwrap();
        crate::autosync::try_lock(&holder).unwrap();
        assert!(e.prune_orphans().unwrap().is_empty());
        let original = lock.metadata().unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&lock, readonly).unwrap();
        assert!(e.prune_orphans().unwrap().is_empty(), "a read-only lock can still be held");
        fs::set_permissions(&lock, original).unwrap();
        assert!(orphan.exists() && lock.exists());
        assert_eq!(e.orphan_indexes().unwrap()[0].name, "wiki");
        drop(holder);
        assert_eq!(e.prune_orphans().unwrap().len(), 1);
        assert!(!orphan.exists() && !lock.exists());
    }

    #[test]
    fn prune_removes_only_dropped_collections_and_a_disabled_cache() {
        let (idx, cfg) = build("orphans", "query_cache_enabled = false");
        let cache = idx.join("query_cache.db");
        crate::qcache::QueryCache::open(&cache, 16).unwrap();
        let e = Engine::new(&cfg, idx);
        let orphan = e.db_path("old#%20");
        schema::open_rw(&orphan, 8, "int8").unwrap();
        let wal = orphan.with_extension("sqlite-wal");
        fs::write(&wal, []).unwrap();

        let orphans = e.orphan_indexes().unwrap();
        let names: Vec<_> = orphans.iter().map(|o| (o.kind, o.name.as_str())).collect();
        assert_eq!(names, [("collection", "old#%20"), ("query_cache", "query_cache")]);
        assert!(orphans[0].files.contains(&wal) && orphans[0].bytes > 0);
        assert!(orphan.exists() && cache.exists());
        assert!(!orphan.with_extension("sqlite-shm").exists());
        assert!(!cache.with_extension("db-wal").exists());
        assert!(!e.search(&ask("资金流", 1)).unwrap().hits.is_empty());
        assert_eq!(e.prune_orphans().unwrap().len(), 2);
        assert!(!orphan.exists() && !wal.exists() && !cache.exists());
        assert!(e.orphan_indexes().unwrap().is_empty());
        assert!(!e.search(&ask("资金流", 1)).unwrap().hits.is_empty());
    }
}

#[cfg(test)]
mod p0_p1_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::testutil::start_stub;
    use crate::writer::{index_collection, EmbedPass, IndexMode, IndexPlan};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::Arc;

    fn start_rerank_stub() -> (String, Arc<AtomicUsize>) {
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
                    let l = line.trim().to_ascii_lowercase();
                    if let Some(v) = l.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                seen.fetch_add(1, Ordering::SeqCst);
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

    #[test]
    fn serial_vs_parallel_equivalence_and_worker_budget() {
        let (url, _log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-par-eq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let idx = root.join("state");
        let v_a = root.join("vault_a");
        let v_b = root.join("vault_b");
        let v_c = root.join("vault_c");
        fs::create_dir_all(&v_a).unwrap();
        fs::create_dir_all(&v_b).unwrap();
        fs::create_dir_all(&v_c).unwrap();

        // Identical document/chunk_id across alpha and beta, plus backlinks and
        // multi-chunk neighbor context.
        let shared = "# 现金流\n\n现金流 定义 与 资金周转。这里是足够长的一段关于现金流与资金管理的说明文字，用来触发分块。\n\n## 细则\n\n第二段现金流细节，继续补充更多关于流动性与自由度的内容。\n";
        fs::write(v_a.join("shared.md"), shared).unwrap();
        fs::write(
            v_a.join("ref_a.md"),
            "# 笔记甲\n\n参考 [[shared]] 的现金流定义，以及 现金流 风险。\n",
        )
        .unwrap();
        fs::write(v_b.join("shared.md"), shared).unwrap();
        fs::write(
            v_b.join("other_b.md"),
            "# 索引\n\n这里讨论 检索底座 和 现金流。\n",
        )
        .unwrap();
        fs::write(
            v_c.join("gamma.md"),
            "# 复盘\n\n现金流 定义 在 2026 年的实践，另见 同义词测试。\n",
        )
        .unwrap();

        let base_cfg = |parallel: bool| -> Config {
            toml::from_str(&format!(
                r#"
[provider]
kind = "openai-compatible"
base_url = "{url}"
model = "mock-embed"
native_dims = 8

[search]
parallel = {parallel}
query_cache_enabled = false
autocut_enabled = false
full_blood = false

[synonyms]
groups = [["现金流", "同义词测试"]]

[[collections]]
name = "alpha"
path = {}
include_by_default = true

[[collections]]
name = "beta"
path = {}
include_by_default = true

[[collections]]
name = "gamma"
path = {}
include_by_default = true
"#,
                serde_json::json!(v_a),
                serde_json::json!(v_b),
                serde_json::json!(v_c)
            ))
            .unwrap()
        };

        let cfg_ser = base_cfg(false);
        let cfg_par = base_cfg(true);
        let emb = crate::provider::Embedder::from_config(&cfg_ser).unwrap().unwrap();
        let chunk = ChunkOptions {
            target_chars: 60,
            overlap_chars: 10,
            min_chars: 10,
            ..Default::default()
        };
        for (name, vault) in [("alpha", &v_a), ("beta", &v_b), ("gamma", &v_c)] {
            let db = idx.join("collections").join(format!("{name}.sqlite"));
            let rep = index_collection(&IndexPlan {
                vault_root: vault,
                db_path: &db,
                collection: name,
                scan: ScanOptions::default(),
                chunk,
                dims: 8,
                quant: "int8",
                provider_id: emb.provider_id(),
                model_id: emb.model_id(),
                embed: Some(EmbedPass {
                    embedder: &emb,
                    concurrency: 1,
                    max_pending: 0,
                }),
            }, IndexMode::Manual)
            .unwrap();
            assert_eq!(rep.errors, 0, "{:?}", rep.first_error);
        }

        let req = SearchRequest {
            query: "现金流 定义",
            collections: vec!["alpha".into(), "beta".into(), "gamma".into()],
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 1,
            rerank: Some(false),
            explain: true,
            lex_hints: vec!["检索底座".into()],
            mode: crate::switches::Mode::Hybrid,
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
        };

        let ser = Engine::new(&cfg_ser, idx.clone()).search(&req).unwrap();
        let par = Engine::new(&cfg_par, idx).search(&req).unwrap();

        assert!(!ser.hits.is_empty());
        assert_eq!(ser.hits.len(), par.hits.len());
        assert_eq!(
            serde_json::to_value(&ser.hits).unwrap(),
            serde_json::to_value(&par.hits).unwrap(),
            "parallel search must match serial hits bit-for-bit"
        );
        assert_eq!(ser.notes, par.notes);
        assert_eq!(ser.off_topic, par.off_topic);

        // Worker budget guard enforces global cap and returns counter to 0 on Drop.
        let counter = AtomicUsize::new(0);
        let cap = available_cpus().min(4);
        {
            let (g1, h1) = acquire_worker_budget_on(&counter, 8);
            assert!(h1 <= cap.saturating_sub(1));
            if cap > 1 {
                assert_eq!(counter.load(Ordering::Acquire), 1 + h1);
                let (_g2, h2) = acquire_worker_budget_on(&counter, 4);
                assert_eq!(h2, 0, "saturated budget must degrade to 0 helpers");
            }
            drop(g1);
        }
        assert_eq!(counter.load(Ordering::Acquire), 0);

        // Unwind safety: a panicking scope still releases its budget reservation.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (_g, _) = acquire_worker_budget_on(&counter, 4);
            panic!("simulated worker panic");
        }));
        assert!(unwound.is_err());
        assert_eq!(counter.load(Ordering::Acquire), 0);

        // Other unit tests in this process may legitimately run `Engine::search`
        // concurrently, so asserting `== 0` on the process-global counter races
        // with sibling tests. Instead check the concurrency-safe cap invariant
        // (which also catches any `fetch_sub` underflow to `usize::MAX`).
        assert!(
            ACTIVE_SEARCH_WORKERS.load(Ordering::Acquire) <= cap,
            "ACTIVE_SEARCH_WORKERS exceeded cap {cap}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_optional_single_candidate_reranking_can_skip_the_call() {
        let (rerank_url, calls) = start_rerank_stub();
        let root = std::env::temp_dir().join(format!("keen-rerank-skip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("only.md"), "# 现金流\n\n现金流是唯一候选。\n").unwrap();
        let idx = root.join("state");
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

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"

[reranker.margin_bypass]
enabled = false

[search]
full_blood = false

[[collections]]
name = "wiki"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault)
        ))
        .unwrap();
        let engine = Engine::new(&cfg, idx);

        let r0 = engine
            .search(&SearchRequest {
                query: "现金流",
                collections: vec!["wiki".into()],
                limit: 10,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: None,
                explain: true,
                lex_hints: Vec::new(),
                mode: crate::switches::Mode::Hybrid,
                mode_explicit: false,
                view: crate::model::SearchView::Hits,
                full_blood: None,
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let rt0 = r0.routing.as_ref().unwrap();
        assert!(rt0.rerank_skipped);
        assert_eq!(rt0.rerank_skip_reason.as_deref(), Some("single_candidate"));

        let r1 = engine
            .search(&SearchRequest {
                query: "现金流",
                collections: vec!["wiki".into()],
                limit: 10,
                min_score: 0.0,
                filter: None,
                context_chunks: 0,
                rerank: Some(true),
                explain: true,
                lex_hints: Vec::new(),
                mode: crate::switches::Mode::Hybrid,
                mode_explicit: false,
                view: crate::model::SearchView::Hits,
                full_blood: None,
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let rt1 = r1.routing.as_ref().unwrap();
        assert!(!rt1.rerank_skipped);
        assert!(r1.hits[0].score_breakdown.as_ref().unwrap().rerank_applied);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn routing_reports_embed_ms_and_hydrate_ms_within_total_ms() {
        let (url, _log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-routing-ms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# 现金流\n\n现金流时间序列。\n").unwrap();
        let idx = root.join("state");
        let db = idx.join("collections/wiki.sqlite");
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{url}"
model = "mock-embed"
native_dims = 8

[[collections]]
name = "wiki"
path = {}
include_by_default = true
"#,
            serde_json::json!(vault)
        ))
        .unwrap();
        let emb = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: emb.provider_id(),
            model_id: emb.model_id(),
            embed: Some(EmbedPass {
                embedder: &emb,
                concurrency: 1,
                max_pending: 0,
            }),
        }, IndexMode::Manual)
        .unwrap();
        let resp = Engine::new(&cfg, idx)
            .search(&SearchRequest {
                query: "现金流",
                collections: vec!["wiki".into()],
                limit: 5,
                min_score: 0.0,
                filter: None,
                context_chunks: 1,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
                mode: crate::switches::Mode::Hybrid,
                mode_explicit: false,
                view: crate::model::SearchView::Hits,
                full_blood: None,
            })
            .unwrap();
        let rt = resp.routing.as_ref().expect("explain=true");
        assert!(rt.embed_ms <= rt.total_ms, "embed_ms={} > total_ms={}", rt.embed_ms, rt.total_ms);
        assert!(rt.hydrate_ms <= rt.total_ms, "hydrate_ms={} > total_ms={}", rt.hydrate_ms, rt.total_ms);
        let json = serde_json::to_value(&resp).unwrap();
        assert!(json["routing"].get("embed_ms").is_some(), "{json}");
        assert!(json["routing"].get("hydrate_ms").is_some(), "{json}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn run_work_stealing_propagates_worker_panic() {
        let counter = AtomicUsize::new(1);
        let main_id = std::thread::current().id();
        let barrier = std::sync::Barrier::new(2);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = WorkerBudgetGuard { counter: &counter, reserved: 1 };
            run_work_stealing(&[0, 1], 1, |_| {
                barrier.wait();
                if std::thread::current().id() != main_id {
                    panic!("worker boom");
                }
            });
        }));
        assert_eq!(
            counter.load(Ordering::Acquire),
            0,
            "WorkerBudgetGuard must release reserved slots on panic unwind"
        );
        let payload = res.expect_err("worker panic must propagate out of run_work_stealing");
        std::panic::resume_unwind(payload);
    }
}

#[cfg(test)]
mod cross_collection_identity {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    /// The body (frontmatter stripped) is byte-identical across both vaults, so
    /// `same.md` produces exactly the same `chunk_id` in `alpha` and `beta`. Only
    /// the YAML title and the surrounding corpus differ.
    const BODY: &str = "zebra matters for retrieval quality\n";

    fn build(name: &str) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-cross-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        for coll in ["alpha", "beta"] {
            fs::create_dir_all(vault.join(coll)).unwrap();
        }
        fs::write(
            vault.join("alpha/same.md"),
            format!("---\ntitle: Alpha Doc\n---\n{BODY}"),
        )
        .unwrap();
        fs::write(
            vault.join("beta/same.md"),
            format!("---\ntitle: Beta Doc\n---\n{BODY}"),
        )
        .unwrap();
        // `beta`'s extra fillers only hold other words, so they change the
        // collection's IDF and average length without ever matching `zebra`.
        for i in 0..30 {
            fs::write(
                vault.join("beta").join(format!("filler_{i}.md")),
                format!("padding {i}\n"),
            )
            .unwrap();
        }

        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        for coll in ["alpha", "beta"] {
            index_collection(
                &IndexPlan {
                    vault_root: &vault.join(coll),
                    db_path: &idx.join(format!("collections/{coll}.sqlite")),
                    collection: coll,
                    scan: ScanOptions::default(),
                    chunk: ChunkOptions::default(),
                    dims: 8,
                    quant: "int8",
                    provider_id: "none",
                    model_id: "",
                    embed: None,
                },
                IndexMode::Manual,
            )
            .unwrap();
        }

        let mut cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[[collections]]
name = "alpha"
path = {a}
include_by_default = true

[[collections]]
name = "beta"
path = {b}
include_by_default = true
"#,
            a = serde_json::json!(vault.join("alpha")),
            b = serde_json::json!(vault.join("beta")),
        ))
        .unwrap();
        // The test compares exact scores, so nothing may silently trim the tail.
        cfg.search.full_blood = false;
        cfg.search.mmr = false;
        cfg.search.autocut_enabled = false;
        (idx, cfg)
    }

    fn query(e: &Engine, collections: &[&str], hints: &[&str]) -> crate::model::SearchResponse {
        e.search(&SearchRequest {
            query: "zebra",
            collections: collections.iter().map(|s| s.to_string()).collect(),
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: hints.iter().map(|s| s.to_string()).collect(),
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
        })
        .unwrap()
    }

    #[test]
    fn cross_collection_identical_chunk_ids_keep_distinct_scores_and_titles() {
        let (idx, cfg) = build("identical");
        let e = Engine::new(&cfg, idx);

        // Single-collection baselines. `beta` carries 30 extra documents, so its
        // IDF differs and the identical chunk must score differently there.
        let alpha = query(&e, &["alpha"], &[]);
        let beta = query(&e, &["beta"], &[]);
        assert_eq!(alpha.hits.len(), 1, "alpha notes={:?}", alpha.notes);
        assert_eq!(beta.hits.len(), 1, "beta notes={:?}", beta.notes);
        let score_a = alpha.hits[0].score;
        let score_b = beta.hits[0].score;
        assert_ne!(score_a, score_b, "different corpora must yield different BM25 scores");
        assert_eq!(alpha.hits[0].title.as_deref(), Some("Alpha Doc"));
        assert_eq!(beta.hits[0].title.as_deref(), Some("Beta Doc"));

        // Merged in either order, with and without an extra lexical hint: two
        // hits, each keeping its own title and its own single-collection score.
        for order in [["alpha", "beta"], ["beta", "alpha"]] {
            for hints in [Vec::<&str>::new(), vec!["zebra"]] {
                let r = query(&e, &order, &hints);
                assert_eq!(
                    r.hits.len(),
                    2,
                    "order={order:?} hints={hints:?} notes={:?}",
                    r.notes
                );
                let a = r
                    .hits
                    .iter()
                    .find(|h| h.collection == "alpha")
                    .expect("alpha hit");
                let b = r
                    .hits
                    .iter()
                    .find(|h| h.collection == "beta")
                    .expect("beta hit");
                assert_eq!(
                    a.title.as_deref(),
                    Some("Alpha Doc"),
                    "order={order:?} hints={hints:?}"
                );
                assert_eq!(
                    b.title.as_deref(),
                    Some("Beta Doc"),
                    "order={order:?} hints={hints:?}"
                );
                assert!(
                    (a.score - score_a).abs() < 1e-5,
                    "alpha score drifted: {} vs {} order={order:?} hints={hints:?}",
                    a.score,
                    score_a
                );
                assert!(
                    (b.score - score_b).abs() < 1e-5,
                    "beta score drifted: {} vs {} order={order:?} hints={hints:?}",
                    b.score,
                    score_b
                );
            }
        }
    }
}

/// Business dates are a document property, cached per document path *inside one
/// collection* and merged across collections by `(collection, path)`.
#[cfg(test)]
mod doc_date_isolation {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexMode, IndexPlan};
    use std::fs;

    /// Enough matching text to split into several chunks per document.
    fn body(date: &str) -> String {
        format!(
            "---\ndate: {date}\n---\n# Zebra\n\nzebra alpha one\n\nzebra alpha two\n\n\
             zebra alpha three\n\nzebra alpha four\n\nzebra alpha five\n\n\
             zebra alpha six\n\nzebra alpha seven\n\nzebra alpha eight\n"
        )
    }

    fn build(name: &str) -> (std::path::PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("keen-docdate-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        for coll in ["coll_a", "coll_b"] {
            fs::create_dir_all(vault.join(coll)).unwrap();
            let date = if coll == "coll_a" { "2020-01-01" } else { "2026-06-01" };
            fs::write(vault.join(coll).join("shared.md"), body(date)).unwrap();
        }
        let idx = root.join("state");
        fs::create_dir_all(idx.join("collections")).unwrap();
        for coll in ["coll_a", "coll_b"] {
            index_collection(
                &IndexPlan {
                    vault_root: &vault.join(coll),
                    db_path: &idx.join(format!("collections/{coll}.sqlite")),
                    collection: coll,
                    scan: ScanOptions::default(),
                    chunk: ChunkOptions {
                        target_chars: 40,
                        overlap_chars: 0,
                        min_chars: 5,
                        ..ChunkOptions::default()
                    },
                    dims: 8,
                    quant: "int8",
                    provider_id: "none",
                    model_id: "",
                    embed: None,
                },
                IndexMode::Manual,
            )
            .unwrap();
        }
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[search]
full_blood = false
autocut_enabled = false
max_per_path = 0
per_document_quota = false
dedup_adjacent = false
mmr = false

[[collections]]
name = "coll_a"
path = {a}
include_by_default = true
recency_half_life_days = 3650.0

[[collections]]
name = "coll_b"
path = {b}
include_by_default = true
recency_half_life_days = 3650.0
"#,
            a = serde_json::json!(vault.join("coll_a")),
            b = serde_json::json!(vault.join("coll_b")),
        ))
        .unwrap();
        (idx, cfg)
    }

    fn search(e: &Engine) -> crate::model::SearchResponse {
        e.search(&SearchRequest {
            query: "zebra",
            collections: vec!["coll_a".into(), "coll_b".into()],
            limit: 50,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
            mode: Default::default(),
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
        })
        .unwrap()
    }

    #[test]
    fn same_named_doc_keeps_its_own_collections_business_date() {
        let (idx, cfg) = build("merged");
        let e = Engine::new(&cfg, idx.clone());
        let resp = search(&e);
        // Several chunks per document must reach the pool, otherwise the
        // per-document cache would not be exercised at all.
        for coll in ["coll_a", "coll_b"] {
            let n = resp.hits.iter().filter(|h| h.collection == coll).count();
            assert!(n >= 2, "{coll} produced {n} hits, notes={:?}", resp.notes);
        }
        // Each collection's hits carry that collection's own frontmatter date.
        // `shared.md` exists in both vaults, so anything shared here would show
        // up as one collection reporting the other's date.
        for hit in &resp.hits {
            assert_eq!(hit.path, "shared.md");
            let bd = hit
                .score_breakdown
                .as_ref()
                .unwrap_or_else(|| panic!("explain=true must fill score_breakdown: {hit:?}"));
            let want = if hit.collection == "coll_a" { "2020-01-01" } else { "2026-06-01" };
            assert_eq!(
                bd.recency_date.as_deref(),
                Some(want),
                "{} leaked a foreign business date (source {:?})",
                hit.collection,
                bd.recency_date_source
            );
            assert_eq!(bd.recency_date_source.as_deref(), Some("frontmatter.date"), "{}", hit.collection);
        }
        let _ = fs::remove_dir_all(&idx);
    }

    #[test]
    fn load_doc_date_resolves_each_path_once_and_never_across_collections() {
        let (idx, _cfg) = build("cache");
        let mut doc_dates: HashMap<String, crate::dates::BusinessDate> = HashMap::new();

        let conn_a = schema::open_ro(&idx.join("collections/coll_a.sqlite")).unwrap();
        load_doc_date(&conn_a, "shared.md", &mut doc_dates);
        assert_eq!(doc_dates.len(), 1);
        assert_eq!(doc_dates["shared.md"].text, "2020-01-01");
        // A repeated path reuses the cached entry instead of querying again.
        load_doc_date(&conn_a, "shared.md", &mut doc_dates);
        assert_eq!(doc_dates.len(), 1, "a repeated path must not add a second entry");
        assert_eq!(doc_dates["shared.md"].text, "2020-01-01");

        // One map per collection is what keeps the same relative path isolated:
        // each resolves to its own collection's frontmatter date.
        let mut doc_dates_b: HashMap<String, crate::dates::BusinessDate> = HashMap::new();
        let conn_b = schema::open_ro(&idx.join("collections/coll_b.sqlite")).unwrap();
        load_doc_date(&conn_b, "shared.md", &mut doc_dates_b);
        assert_eq!(doc_dates_b["shared.md"].text, "2026-06-01");
        assert_eq!(
            doc_dates["shared.md"].text, "2020-01-01",
            "coll_b must not overwrite coll_a's cached date"
        );
        let _ = fs::remove_dir_all(&idx);
    }
}

/// Item 29 (zero embedding when every selected collection has `embed=false`) and
/// Item 34 (the rerank soft-budget helper).
#[cfg(test)]
mod dynamic_caps {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::testutil::start_stub;
    use crate::writer::{index_collection, EmbedPass, IndexMode, IndexPlan};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    // ---- Item 34: rerank_timeout_budget -------------------------------------

    #[test]
    fn rerank_timeout_budget_covers_every_elapsed_and_mode() {
        let soft = Duration::from_secs(16);
        let cap = Duration::from_secs(30);
        let min = MIN_RERANK_TIMEOUT;
        let ms = Duration::from_millis;

        // elapsed = 0s: real remainder, capped by the client cap.
        assert_eq!(rerank_timeout_budget(Duration::ZERO, soft, cap, true), Some(soft));
        // ...but a smaller client cap wins when it is below the remainder.
        assert_eq!(
            rerank_timeout_budget(Duration::ZERO, soft, Duration::from_secs(5), true),
            Some(Duration::from_secs(5))
        );
        // elapsed = 15.5s: 0.5s left, handed over as-is (no 2s padding).
        assert_eq!(rerank_timeout_budget(ms(15_500), soft, cap, true), Some(ms(500)));
        // elapsed = 15.95s: 50ms left is below MIN -> optional skips.
        assert_eq!(rerank_timeout_budget(ms(15_950), soft, cap, true), None);
        // ...explicit and live_probe are never silently dropped.
        assert_eq!(rerank_timeout_budget(ms(15_950), soft, cap, false), Some(cap));
        // elapsed = 16.0s: exactly exhausted.
        assert_eq!(rerank_timeout_budget(Duration::from_secs(16), soft, cap, true), None);
        assert_eq!(rerank_timeout_budget(Duration::from_secs(16), soft, cap, false), Some(cap));
        // elapsed = 17.0s: past the wall, still the same split.
        assert_eq!(rerank_timeout_budget(Duration::from_secs(17), soft, cap, true), None);
        assert_eq!(rerank_timeout_budget(Duration::from_secs(17), soft, cap, false), Some(cap));
        // A client cap below MIN is floored at MIN, never zero.
        assert_eq!(
            rerank_timeout_budget(Duration::ZERO, soft, ms(5), true),
            Some(min),
            "an explicit call still gets the minimum window"
        );
    }

    // ---- Shared index helper ------------------------------------------------

    /// Index one collection. `embed` selects whether vectors are produced (and
    /// therefore whether the collection is a vector candidate at query time).
    fn index(coll: &str, vault: &std::path::Path, idx: &std::path::Path, embed: bool, embed_url: &str) {
        let db = idx.join("collections").join(format!("{coll}.sqlite"));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let plan = IndexPlan {
            vault_root: vault,
            db_path: &db,
            collection: coll,
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            // No vectors: this collection is a lexical-only candidate.
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        if embed {
            let cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{embed_url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
            ))
            .unwrap();
            let e = crate::provider::Embedder::from_config(&cfg).unwrap().unwrap();
            index_collection(
                &IndexPlan {
                    provider_id: e.provider_id(),
                    model_id: e.model_id(),
                    embed: Some(EmbedPass { embedder: &e, concurrency: 1, max_pending: 0 }),
                    ..plan
                },
                IndexMode::Manual,
            )
            .unwrap();
        } else {
            index_collection(&plan, IndexMode::Manual).unwrap();
        }
    }

    fn req(q: &str, collections: &[&str], mode: crate::switches::Mode) -> SearchRequest<'static> {
        SearchRequest {
            query: Box::leak(q.to_string().into_boxed_str()),
            collections: collections.iter().map(|s| s.to_string()).collect(),
            limit: 10,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: None,
            explain: true,
            lex_hints: Vec::new(),
            mode,
            mode_explicit: false,
            view: crate::model::SearchView::Hits,
            full_blood: None,
        }
    }

    fn rerank_stub() -> (String, Arc<AtomicUsize>) {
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
                let _ = std::io::Read::read_exact(&mut reader, &mut body);
                seen.fetch_add(1, Ordering::SeqCst);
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

    // ---- Item 29 -----------------------------------------------------------

    #[test]
    fn all_selected_embed_false_makes_zero_embedding_requests() {
        let (search_url, log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-zero-embed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        let idx = root.join("state");
        // No vectors: `embed = false` on the only collection.
        index("wiki", &vault, &idx, false, &search_url);

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{search_url}"
model = "mock-embed"
native_dims = 8

[search]
query_cache_enabled = true

[[collections]]
name = "wiki"
path = {}
include_by_default = true
embed = false
"#,
            serde_json::json!(vault)
        ))
        .unwrap();
        let resp = Engine::new(&cfg, idx.clone())
            .search(&req("现金流", &["wiki"], crate::switches::Mode::Hybrid))
            .unwrap();
        assert_eq!(log.lock().unwrap().len(), 0, "no embedding request may be sent");
        assert!(!resp.hits.is_empty(), "the lexical arm must still answer: {:?}", resp.notes);
        assert!(!idx.join("query_cache.db").exists(), "query_cache.db must not be created");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_selected_embed_false_still_reranks_when_configured() {
        let (search_url, log) = start_stub();
        let (rerank_url, calls) = rerank_stub();
        let root = std::env::temp_dir().join(format!("keen-zero-embed-rr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        // Two matching docs so there is more than one candidate to rerank.
        fs::write(vault.join("a.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(vault.join("b.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        let idx = root.join("state");
        index("wiki", &vault, &idx, false, &search_url);

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{search_url}"
model = "mock-embed"
native_dims = 8

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"

[reranker.margin_bypass]
enabled = false

[[collections]]
name = "wiki"
path = {}
include_by_default = true
embed = false
"#,
            serde_json::json!(vault)
        ))
        .unwrap();
        let resp = Engine::new(&cfg, idx.clone())
            .search(&req("现金流", &["wiki"], crate::switches::Mode::Hybrid))
            .unwrap();
        assert_eq!(log.lock().unwrap().len(), 0, "no embedding request may be sent");
        assert!(calls.load(Ordering::SeqCst) >= 1, "the independent reranker must still run");
        assert!(resp.hits.iter().any(|h| h.score_breakdown.as_ref().is_some_and(|b| b.rerank_applied)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_embed_false_and_true_sends_exactly_one_embedding_request() {
        let (index_url, _ilog) = start_stub();
        let (search_url, log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-mixed-embed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let v_lex = root.join("lex");
        let v_vec = root.join("vec");
        fs::create_dir_all(&v_lex).unwrap();
        fs::create_dir_all(&v_vec).unwrap();
        fs::write(v_lex.join("a.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        fs::write(v_vec.join("b.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        let idx = root.join("state");
        index("lex", &v_lex, &idx, false, &index_url);
        index("vec", &v_vec, &idx, true, &index_url);

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{search_url}"
model = "mock-embed"
native_dims = 8

[search]
query_cache_enabled = false
autocut_enabled = false

[[collections]]
name = "lex"
path = {}
include_by_default = true
embed = false

[[collections]]
name = "vec"
path = {}
include_by_default = true
embed = true
"#,
            serde_json::json!(v_lex),
            serde_json::json!(v_vec)
        ))
        .unwrap();
        let mixed = Engine::new(&cfg, idx.clone())
            .search(&req("现金流", &["lex", "vec"], crate::switches::Mode::Hybrid))
            .unwrap();
        assert!(mixed.routing.unwrap().alpha > 0.0, "{:?}", mixed.notes);
        assert_eq!(log.lock().unwrap().len(), 1, "one embed collection => exactly one query embedding");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lexical_mode_sends_zero_embedding_requests_even_with_embed_collections() {
        let (index_url, _ilog) = start_stub();
        let (search_url, log) = start_stub();
        let root = std::env::temp_dir().join(format!("keen-lex-mode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let v_vec = root.join("vec");
        fs::create_dir_all(&v_vec).unwrap();
        fs::write(v_vec.join("b.md"), "# 现金流\n\n现金流是资金流入与流出的时间序列。\n").unwrap();
        let idx = root.join("state");
        index("vec", &v_vec, &idx, true, &index_url);

        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{search_url}"
model = "mock-embed"
native_dims = 8

[[collections]]
name = "vec"
path = {}
include_by_default = true
embed = true
"#,
            serde_json::json!(v_vec)
        ))
        .unwrap();
        let r = Engine::new(&cfg, idx.clone())
            .search(&req("现金流", &["vec"], crate::switches::Mode::Lexical))
            .unwrap();
        assert_eq!(log.lock().unwrap().len(), 0, "lexical mode must not embed");
        assert!(r.notes.iter().any(|n| n == "mode:lexical"), "mode note: {:?}", r.notes);
        let _ = fs::remove_dir_all(&root);
    }

}

// ---- Wave 2: files view, strict-exact fast path, contexts, rerank dedup -----

#[cfg(test)]
mod wave2_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::model::SearchView;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, EmbedPass, IndexMode, IndexPlan};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn fresh_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "keen-wave2-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn index_coll(coll: &str, vault: &Path, idx: &Path, embed_url: Option<&str>) {
        let db = idx.join("collections").join(format!("{coll}.sqlite"));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let plan = IndexPlan {
            vault_root: vault,
            db_path: &db,
            collection: coll,
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        match embed_url {
            Some(url) => {
                let ecfg: Config = toml::from_str(&format!(
                    "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{url}\"\nmodel = \"mock-embed\"\nnative_dims = 8\n"
                ))
                .unwrap();
                let e = crate::provider::Embedder::from_config(&ecfg).unwrap().unwrap();
                index_collection(
                    &IndexPlan {
                        provider_id: e.provider_id(),
                        model_id: e.model_id(),
                        embed: Some(EmbedPass { embedder: &e, concurrency: 1, max_pending: 0 }),
                        ..plan
                    },
                    IndexMode::Manual,
                )
                .unwrap();
            }
            None => {
                index_collection(&plan, IndexMode::Manual).unwrap();
            }
        }
    }

    fn request<'a>(q: &'a str, colls: &[&str], limit: usize) -> SearchRequest<'a> {
        SearchRequest {
            query: q,
            collections: colls.iter().map(|s| s.to_string()).collect(),
            limit,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: true,
            lex_hints: Vec::new(),
            mode: crate::switches::Mode::Hybrid,
            mode_explicit: false,
            view: SearchView::Hits,
            full_blood: None,
        }
    }

    fn has_note(r: &SearchResponse, want: &str) -> bool {
        r.notes.iter().any(|n| n == want)
    }

    /// `(base_url, every request's documents array, request count)`.
    type CapturingRerankStub = (String, Arc<Mutex<Vec<Vec<String>>>>, Arc<AtomicUsize>);

    /// Rerank stub that records the `documents` array of every request.
    fn capturing_rerank_stub() -> CapturingRerankStub {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen_docs = Arc::new(Mutex::new(Vec::new()));
        let seen_docs2 = seen_docs.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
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
                    if let Some(v) =
                        line.trim().to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                calls2.fetch_add(1, Ordering::SeqCst);
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let docs: Vec<String> = req["documents"]
                    .as_array()
                    .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect())
                    .unwrap_or_default();
                seen_docs2.lock().unwrap().push(docs);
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
        (url, seen_docs, calls)
    }

    // ---- Item 1: files view -------------------------------------------------

    #[test]
    fn files_view_deduplicates_per_collection_and_path_and_skips_hydration() {
        let root = fresh_root("files-view");
        let va = root.join("va");
        let vb = root.join("vb");
        fs::create_dir_all(&va).unwrap();
        fs::create_dir_all(&vb).unwrap();
        // `big.md` is long enough to produce several matching chunks; after the
        // per-path quota the Hits view shows more than one, the Files view one.
        let para = "现金流是资金流入与流出的时间序列，每一段都在复盘现金流。\n\n";
        let big = format!("# 现金流\n\n{}", para.repeat(40));
        assert!(big.chars().count() > 1000, "fixture must span several windows");
        fs::write(va.join("big.md"), &big).unwrap();
        fs::write(va.join("shared.md"), "# 共享\n\n这里的现金流记录同一路径不同集合。\n").unwrap();
        fs::write(vb.join("shared.md"), "# 共享\n\n另一个集合里也有现金流。\n").unwrap();

        let (rerank_url, _docs, rerank_calls) = capturing_rerank_stub();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"
timeout_secs = 5

[reranker.margin_bypass]
enabled = false

[search]
auto_sync = false
full_blood = false
autocut_enabled = false

[[collections]]
name = "a"
path = {va}
include_by_default = true

[[collections]]
name = "b"
path = {vb}
include_by_default = true
"#,
            va = serde_json::json!(va),
            vb = serde_json::json!(vb),
        ))
        .unwrap();
        let idx = root.join("state");
        index_coll("a", &va, &idx, None);
        index_coll("b", &vb, &idx, None);
        let engine = Engine::new(&cfg, idx.clone());

        // Hits view: `big.md` yields more than one surviving chunk before dedup.
        let mut hreq = request("现金流", &["a", "b"], 10);
        hreq.rerank = Some(false);
        let hits_view = engine.search(&hreq).unwrap();
        let big_hits = hits_view.hits.iter().filter(|h| h.path == "big.md").count();
        assert!(
            big_hits >= 2,
            "fixture: Hits view must keep multiple big.md chunks, got {big_hits}: {:?}",
            hits_view.hits.iter().map(|h| (&h.collection, &h.path)).collect::<Vec<_>>()
        );

        // Files view without rerank: one entry per (collection, path), zero hydration.
        let mut freq = request("现金流", &["a", "b"], 10);
        freq.view = SearchView::Files;
        freq.rerank = Some(false);
        let before_no_rr = rerank_calls.load(Ordering::SeqCst);
        let files_view = engine.search(&freq).unwrap();
        assert_eq!(rerank_calls.load(Ordering::SeqCst), before_no_rr, "rerank=false skips reranker");
        let big_files = files_view.files.as_ref().unwrap().iter().filter(|f| f.path == "big.md").count();
        assert_eq!(big_files, 1, "same collection+path must collapse to the top-scoring entry");
        let shared = files_view.files.as_ref().unwrap().iter().filter(|f| f.path == "shared.md").count();
        assert_eq!(shared, 2, "same path in two collections must both be kept");
        assert_eq!(
            files_view.routing.as_ref().unwrap().hydrate_ms,
            0,
            "files view must skip snippet/neighbour hydration"
        );
        assert!(files_view.hits.is_empty(), "files view must not populate chunk hits");

        // JSON shape: view="files" + files, no "hits" key.
        let json = serde_json::to_string(&files_view).unwrap();
        assert!(json.contains(r#""view":"files""#), "{json}");
        assert!(json.contains(r#""files":["#), "expected a files array: {json}");
        assert!(!json.contains(r#""hits":"#), "files view must omit hits: {json}");

        // Rerank still runs under the files view.
        let mut freq_rr = request("现金流", &["a", "b"], 10);
        freq_rr.view = SearchView::Files;
        freq_rr.rerank = Some(true);
        let before = rerank_calls.load(Ordering::SeqCst);
        let files_rr = engine.search(&freq_rr).unwrap();
        assert!(
            rerank_calls.load(Ordering::SeqCst) > before,
            "an explicit rerank=true must still call the reranker under the files view"
        );
        assert!(
            files_rr.files.as_ref().unwrap().iter().all(|f| f
                .score_breakdown
                .as_ref()
                .map(|b| b.rerank_applied)
                .unwrap_or(false)),
            "files view entries keep the reranked breakdown"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A same-file second chunk must never crowd a distinct file out of `limit`.
    ///
    /// Before the files view was a quota of one, `big.md` could take both slots
    /// of `limit = 2` and the per-file dedup then collapsed them to a single
    /// entry, handing the caller a one-line answer to a two-line request. Both
    /// the default quota and an explicitly disabled quota must now honour the
    /// requested length.
    #[test]
    fn files_view_limit_two_does_not_let_one_file_crowd_out_the_second() {
        let root = fresh_root("files-limit2");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        // Three non-adjacent windows of one file, each packed with the query
        // term and separated by unrelated filler so the ranges never touch.
        let filler = "占位填充段落与检索无关。\n".repeat(120);
        let hot = "现金流现金流现金流是核心主题。\n".repeat(20);
        let big = format!("# 现金流\n\n{hot}\n{filler}\n{hot}\n{filler}\n{hot}\n");
        fs::write(vault.join("big.md"), &big).unwrap();
        let other = format!("# 另一篇\n\n{filler}\n顺带提到一次现金流。\n");
        fs::write(vault.join("other.md"), &other).unwrap();

        for (tag, search_cfg, expect_crowded_hits) in [
            ("default-quota", "mmr = false\n".to_string(), true),
            (
                "quota-off",
                "max_per_path = 0\nper_document_quota = false\ndedup_adjacent = false\nmmr = false\n".to_string(),
                true,
            ),
            ("default-all", String::new(), false),
        ] {
            let cfg: Config = toml::from_str(&format!(
                r#"
[provider]
kind = "none"

[search]
auto_sync = false
full_blood = false
autocut_enabled = false
{search_cfg}

[[collections]]
name = "wiki"
path = {vault}
include_by_default = true
"#,
                vault = serde_json::json!(vault),
            ))
            .unwrap();
            let idx = root.join(format!("state-{tag}"));
            index_coll("wiki", &vault, &idx, None);
            let engine = Engine::new(&cfg, idx.clone());

            // Sanity: at `limit = 2` the Hits view really does give big.md both
            // slots, which is what makes the files view worth testing here.
            let hits_view = engine.search(&request("现金流", &["wiki"], 2)).unwrap();
            let big_hits = hits_view.hits.iter().filter(|h| h.path == "big.md").count();
            if expect_crowded_hits {
                assert!(
                    big_hits >= 2,
                    "[{tag}] fixture: Hits view must put two big.md chunks in `limit = 2`: {:?}",
                    hits_view.hits.iter().map(|h| (&h.path, h.line_start)).collect::<Vec<_>>()
                );
            }

            let mut freq = request("现金流", &["wiki"], 2);
            freq.view = SearchView::Files;
            let files_view = engine.search(&freq).unwrap();
            let files = files_view.files.as_ref().unwrap();
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(
                files.len(),
                2,
                "[{tag}] a two-slot request must return two files, not one: {paths:?}"
            );
            assert_eq!(
                paths.iter().filter(|p| **p == "big.md").count(),
                1,
                "[{tag}] one entry per (collection, path): {paths:?}"
            );
            assert!(
                paths.contains(&"other.md"),
                "[{tag}] the second file must survive the quota of one: {paths:?}"
            );

            let _ = fs::remove_dir_all(&idx);
        }

        let _ = fs::remove_dir_all(&root);
    }

    // ---- Item 2: strict-exact fast path -------------------------------------

    #[test]
    fn strict_exact_fast_path_short_circuits_and_preserves_mixed_and_explicit_modes() {
        let root = fresh_root("fast-path");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("err.md"), "# 编译器\n\nE0425 是未找到名称的编译错误。\n").unwrap();
        fs::write(vault.join("code.md"), "# 写入\n\natomic_write_json 负责原子写入。\n").unwrap();
        fs::write(vault.join("path.md"), "# 搜索\n\n实现位于 src/search.rs 之中。\n").unwrap();
        fs::write(vault.join("http.md"), "# 协议\n\nHTTP/2 支持多路复用。\n").unwrap();
        fs::write(vault.join("cpp.md"), "# 语言\n\nC++ 的手动内存管理。\n").unwrap();
        fs::write(vault.join("c.md"), "# 语言\n\n纯 C 语言只有结构体与指针。\n").unwrap();
        fs::write(vault.join("macro.md"), "# 宏\n\nRust E0425 为什么在宏里才报错，这是个语义问题。\n").unwrap();
        fs::write(vault.join("cash.md"), "# 复盘\n\n2025 现金流 复盘记录了整年的流水。\n").unwrap();
        // Two documents sharing one uncached strict-exact code, so the
        // rerank opt-out below has a multi-candidate pool (a single candidate
        // is legitimately skipped as `single_candidate`).
        fs::write(vault.join("dup1.md"), "# 模块\n\nE0433 出现在第一个模块里。\n").unwrap();
        fs::write(vault.join("dup2.md"), "# 模块\n\nE0433 出现在第二个模块里。\n").unwrap();

        let (embed_url, embed_log) = crate::testutil::start_stub();
        let (rerank_url, _docs, rerank_calls) = capturing_rerank_stub();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "{embed_url}"
model = "mock-embed"
native_dims = 8

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"
timeout_secs = 5

[reranker.margin_bypass]
enabled = false

[search]
auto_sync = false
query_cache_enabled = true

[[collections]]
name = "wiki"
path = {vault}
include_by_default = true
embed = true
"#,
            vault = serde_json::json!(vault),
        ))
        .unwrap();
        let idx = root.join("state");
        index_coll("wiki", &vault, &idx, Some(&embed_url));
        let engine = Engine::new(&cfg, idx.clone());

        let embed_before = embed_log.lock().unwrap().len();
        let rerank_before = rerank_calls.load(Ordering::SeqCst);

        // Fast path: no embed, no rerank, no query_cache.db, fast-path note.
        for (q, want_path) in [
            ("E0425", "err.md"),
            ("atomic_write_json", "code.md"),
            ("src/search.rs", "path.md"),
            ("HTTP/2", "http.md"),
            (r#""C++""#, "cpp.md"),
        ] {
            let r = engine.search(&request(q, &["wiki"], 10)).unwrap();
            assert!(
                has_note(&r, "fast_path:strict_exact"),
                "query {q:?} must take the fast path; notes={:?}",
                r.notes
            );
            assert!(
                r.hits.iter().any(|h| h.path == want_path),
                "query {q:?} must find {want_path}: {:?}",
                r.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
            );
            if q == r#""C++""# {
                assert!(
                    !r.hits.iter().any(|h| h.path == "c.md"),
                    "quoted C++ must not match a pure-C document"
                );
            }
        }
        assert_eq!(
            embed_log.lock().unwrap().len(),
            embed_before,
            "the strict-exact fast path must send zero embedding requests"
        );
        assert_eq!(
            rerank_calls.load(Ordering::SeqCst),
            rerank_before,
            "the strict-exact fast path must send zero rerank requests"
        );
        assert!(
            !idx.join("query_cache.db").exists(),
            "the strict-exact fast path must not create query_cache.db"
        );

        // Mixed / semantic queries keep the full engine (embedding runs).
        for q in ["Rust E0425 为什么在宏里才报错", "2025 现金流 复盘"] {
            let before = embed_log.lock().unwrap().len();
            let r = engine.search(&request(q, &["wiki"], 10)).unwrap();
            assert!(
                !has_note(&r, "fast_path:strict_exact"),
                "query {q:?} must not be treated as strict exact"
            );
            assert!(
                embed_log.lock().unwrap().len() > before,
                "query {q:?} must call the embedder; notes={:?}",
                r.notes
            );
        }

        // Explicit mode opt-out.
        let mut mreq = request("E0425", &["wiki"], 10);
        mreq.mode_explicit = true;
        let before = embed_log.lock().unwrap().len();
        let r = engine.search(&mreq).unwrap();
        assert!(!has_note(&r, "fast_path:strict_exact"), "mode_explicit must opt out");
        assert!(embed_log.lock().unwrap().len() > before, "explicit hybrid must embed");

        // Explicit rerank opt-out: an uncached strict-exact code that lives in
        // two documents, so the hybrid path both embeds and reranks.
        let mut rreq = request("E0433", &["wiki"], 10);
        rreq.rerank = Some(true);
        let before = embed_log.lock().unwrap().len();
        let rr_before = rerank_calls.load(Ordering::SeqCst);
        let r = engine.search(&rreq).unwrap();
        assert!(!has_note(&r, "fast_path:strict_exact"), "rerank=true must opt out");
        assert!(embed_log.lock().unwrap().len() > before, "rerank path must embed");
        assert!(rerank_calls.load(Ordering::SeqCst) > rr_before, "rerank path must call reranker");

        // live_probe (smoke_search) opt-out.
        let before = embed_log.lock().unwrap().len();
        let r = engine.smoke_search(&request("E0425", &["wiki"], 10)).unwrap();
        assert!(!has_note(&r, "fast_path:strict_exact"), "live_probe must opt out");
        assert!(
            embed_log.lock().unwrap().len() > before,
            "live_probe must exercise the provider; notes={:?}",
            r.notes
        );

        let _ = fs::remove_dir_all(&root);
    }

    // ---- Item 3: contexts ---------------------------------------------------

    #[test]
    fn contexts_emits_longest_prefix_once_per_scope_and_never_enters_reranker() {
        let root = fresh_root("contexts");
        let vault = root.join("vault");
        fs::create_dir_all(vault.join("api")).unwrap();
        fs::create_dir_all(vault.join("api-old")).unwrap();
        fs::create_dir_all(vault.join("policy/2026")).unwrap();
        fs::create_dir_all(vault.join("policy/other")).unwrap();
        fs::write(vault.join("api/x.md"), "# 接口\n\n现金流相关的接口说明。\n").unwrap();
        fs::write(vault.join("api/y.md"), "# 接口\n\n现金流相关的另一个接口。\n").unwrap();
        fs::write(vault.join("api-old/x.md"), "# 旧接口\n\n现金流旧的接口记录。\n").unwrap();
        fs::write(vault.join("policy/2026/a.md"), "# 政策\n\n2026 现金流政策。\n").unwrap();
        fs::write(vault.join("policy/other/b.md"), "# 政策\n\n其他现金流政策。\n").unwrap();

        let (rerank_url, seen_docs, rerank_calls) = capturing_rerank_stub();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"
timeout_secs = 5

[reranker.margin_bypass]
enabled = false

[search]
auto_sync = false
full_blood = false
autocut_enabled = false

[[collections]]
name = "wiki"
path = {vault}
include_by_default = true
description = "DESC_COLLECTION 通用说明"
dir_descriptions = {{ api = "DESC_API 接口层", policy = "DESC_POLICY 政策层", "policy/2026" = "DESC_POLICY_2026 二〇二六政策" }}
"#,
            vault = serde_json::json!(vault),
        ))
        .unwrap();
        let idx = root.join("state");
        index_coll("wiki", &vault, &idx, None);
        let engine = Engine::new(&cfg, idx.clone());

        let mut req = request("现金流", &["wiki"], 10);
        req.rerank = Some(true);
        let resp = engine.search(&req).unwrap();

        let ctx = &resp.contexts;
        let api_notes = ctx.iter().filter(|c| c.prefix.as_deref() == Some("api")).count();
        assert_eq!(api_notes, 1, "same directory must emit one note: {ctx:?}");
        let p2026 = ctx.iter().filter(|c| c.prefix.as_deref() == Some("policy/2026")).count();
        assert_eq!(p2026, 1, "deepest policy prefix appears once: {ctx:?}");
        let policy_only = ctx.iter().filter(|c| c.prefix.as_deref() == Some("policy")).count();
        assert_eq!(policy_only, 1, "policy/other yields the policy note: {ctx:?}");
        assert!(
            !ctx.iter().any(|c| c.prefix.as_deref() == Some("api-old")),
            "api-old is not a configured prefix: {ctx:?}"
        );
        let fallback = ctx
            .iter()
            .find(|c| c.prefix.is_none())
            .expect("api-old falls back to the collection description");
        assert_eq!(fallback.description, "DESC_COLLECTION 通用说明");
        // The 2026 file takes only the deepest description; not stacked.
        let d2026 = ctx
            .iter()
            .find(|c| c.prefix.as_deref() == Some("policy/2026"))
            .unwrap();
        assert_eq!(d2026.description, "DESC_POLICY_2026 二〇二六政策");

        // Reranker never receives a description line.
        assert!(rerank_calls.load(Ordering::SeqCst) >= 1, "rerank stub must be hit");
        for batch in seen_docs.lock().unwrap().iter() {
            for doc in batch {
                assert!(
                    !doc.contains("DESC_"),
                    "display-only description leaked into rerank input: {doc:?}"
                );
            }
        }

        // Files view carries the same contexts (order-independent: the two runs
        // may rank hits differently, but the note set is the same).
        let mut freq = request("现金流", &["wiki"], 10);
        freq.view = SearchView::Files;
        let fresp = engine.search(&freq).unwrap();
        let mut a = resp.contexts.clone();
        let mut b = fresp.contexts.clone();
        let key = |c: &crate::model::ContextNote| (c.collection.clone(), c.prefix.clone(), c.description.clone());
        a.sort_by_key(key);
        b.sort_by_key(key);
        assert_eq!(b, a, "files view must emit the same display-only contexts");

        let _ = fs::remove_dir_all(&root);
    }

    // ---- Item 4: rerank dedup ----------------------------------------------

    #[test]
    fn rerank_uses_title_and_section_then_mmr_deduplicates_bodies() {
        let root = fresh_root("rerank-dedup");
        let va = root.join("va");
        let vb = root.join("vb");
        fs::create_dir_all(&va).unwrap();
        fs::create_dir_all(&vb).unwrap();
        // Four files, three distinct rerank inputs, two distinct bodies.
        let body_x = "# 现金流\n\n现金流是资金流入与流出的时间序列。\n";
        let body_y = "# 现金流\n\n现金流用于按月复盘记录。\n";
        fs::write(va.join("one.md"), body_x).unwrap();
        fs::write(va.join("two.md"), body_y).unwrap();
        fs::write(vb.join("one.md"), body_x).unwrap();
        fs::write(vb.join("two.md"), body_y).unwrap();

        let (rerank_url, seen_docs, rerank_calls) = capturing_rerank_stub();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[reranker]
enabled = true
base_url = "{rerank_url}"
model = "mock-rerank"
timeout_secs = 5

[reranker.margin_bypass]
enabled = false

[search]
auto_sync = false
full_blood = false
autocut_enabled = false

[[collections]]
name = "a"
path = {va}
include_by_default = true

[[collections]]
name = "b"
path = {vb}
include_by_default = true
"#,
            va = serde_json::json!(va),
            vb = serde_json::json!(vb),
        ))
        .unwrap();
        let idx = root.join("state");
        index_coll("a", &va, &idx, None);
        index_coll("b", &vb, &idx, None);
        let db = rusqlite::Connection::open(idx.join("collections/b.sqlite")).unwrap();
        db.execute("UPDATE docs SET title = 'Budget' WHERE path = 'one.md'", []).unwrap();
        db.execute("UPDATE chunks SET heading = '2026' WHERE path = 'one.md'", []).unwrap();
        let engine = Engine::new(&cfg, idx.clone());

        let mut req = request("现金流", &["a", "b"], 10);
        req.rerank = Some(true);
        let resp = engine.search(&req).unwrap();
        assert!(rerank_calls.load(Ordering::SeqCst) >= 1, "rerank must run");
        let last = seen_docs.lock().unwrap().last().cloned().unwrap_or_default();
        assert_eq!(last.len(), 3, "only identical payloads share a score");
        assert!(last.iter().any(|s| s.starts_with("Title: Budget\nSection: 2026\n\n")));
        assert!(!last.iter().any(|s| s.contains("Title: 现金流\nSection: 现金流")));
        let title = format!("data:image/png;base64,{}", "A".repeat(64));
        let doc = Passage { title: Some(title.clone()), heading: Some(title), text: "body".into() };
        assert_eq!(doc.rerank_text(), "Title: data:image/png;base64,[omitted]\n\nbody");
        assert_eq!(resp.hits.len(), 2, "only distinct bodies reach MMR");
        assert_ne!(resp.hits[0].path, resp.hits[1].path);
        assert!(resp.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().rerank == 0.9));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn forced_rerank_reserves_each_collection_and_never_backfills_from_the_tail() {
        let root = fresh_root("pool");
        let idx = root.join("state");
        let rr = crate::testutil::start_stub_response(|req| {
            let results: Vec<_> = req["documents"].as_array().unwrap().iter().enumerate()
                .map(|(i, text)| serde_json::json!({"index":i, "relevance_score":
                    if text.as_str().unwrap().contains("wiki") { 0.95 } else { 0.01 }})).collect();
            serde_json::json!({"results":results}).to_string()
        });
        let mut cfg = Config::default();
        cfg.reranker.base_url = rr;
        cfg.reranker.model = "mock-rerank".into();
        cfg.reranker.candidates = 2;
        cfg.reranker.margin_bypass.floor = 0.0;
        cfg.reranker.margin_bypass.margin = 0.0;
        for (coll, n) in [("sessions", 5), ("wiki", 1)] {
            let vault = root.join(coll);
            fs::create_dir_all(&vault).unwrap();
            for i in 0..n {
                let body = if coll == "wiki" { "# wiki\n\nevidence".into() } else { format!("# evidence\n\nevidence {i}") };
                fs::write(vault.join(format!("{i}.md")), body).unwrap();
            }
            index_coll(coll, &vault, &idx, None);
            cfg.collections.push(toml::from_str(&format!("name = '{coll}'\npath = '{}'", vault.display())).unwrap());
        }
        let engine = Engine::new(&cfg, idx);
        let mut req = request("evidence", &["sessions", "wiki"], 2);
        req.rerank = Some(true);
        let r = engine.search(&req).unwrap();
        assert!(!r.routing.unwrap().rerank_skipped);
        assert_eq!(r.hits[0].collection, "wiki");
        assert!(r.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().rerank_applied));
        let _ = fs::remove_dir_all(&root);
    }

    fn verification_fixture(name: &str) -> (PathBuf, Config, Arc<[AtomicUsize; 2]>) {
        let root = fresh_root(name);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for i in 0..20 {
            fs::write(vault.join(format!("{i}.md")), format!("# evidence {i}\n\npassage {i}")).unwrap();
        }
        let calls = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let embeds = calls.clone();
        let embed = crate::testutil::start_stub_response(move |req| {
            embeds[0].fetch_add(1, Ordering::SeqCst);
            let data: Vec<_> = req["input"].as_array().unwrap().iter().enumerate().map(|(i, text)| {
                let text = text.as_str().unwrap();
                let (x, y) = if text.contains("passage 19") { (0, 1) }
                    else if text.contains("passage ") && !text.contains("passage 0") { (1, 1) }
                    else if text == "distant" { (-1, 0) } else { (1, 0) };
                serde_json::json!({"index":i,"embedding":[x,y,0,0,0,0,0,0]})
            }).collect();
            serde_json::json!({"data":data}).to_string()
        });
        let reranks = calls.clone();
        let rr = crate::testutil::start_stub_response(move |req| {
            reranks[1].fetch_add(1, Ordering::SeqCst);
            let n = req["documents"].as_array().unwrap().len();
            let other = if req["query"] == "cliff" { 0.40 } else { 0.25 };
            let best = match req["query"].as_str() {
                Some("paraphrase") if n == 16 => 0.71,
                Some("cliff") => 0.90,
                Some("unrelated") => 0.54999,
                _ => 0.25,
            };
            let results: Vec<_> = (0..n)
                .map(|i| serde_json::json!({"index":i,"relevance_score":if i == 15 { best } else { other }})).collect();
            serde_json::json!({"results": results}).to_string()
        });
        let cfg: Config = toml::from_str(&format!(r#"
[provider]
kind = "openai-compatible"
base_url = "{embed}"
model = "mock-embed"
native_dims = 8
[reranker]
base_url = "{rr}"
model = "mock-rerank"
[[collections]]
name = "wiki"
path = {}
"#, serde_json::json!(vault))).unwrap();
        let idx = root.join("state");
        index_coll("wiki", &vault, &idx, Some(&embed));
        calls[0].store(0, Ordering::SeqCst);
        (root, cfg, calls)
    }

    #[test]
    fn rerank_wait_releases_wal_and_discards_obsolete_candidates() {
        let (root, mut cfg, calls) = verification_fixture("snapshot-rerank");
        cfg.search.query_cache_enabled = false;
        let db = root.join("state/collections/wiki.sqlite");
        let writes = calls.clone();
        cfg.reranker.base_url = crate::testutil::start_stub_response(move |req| {
            if writes[1].fetch_add(1, Ordering::SeqCst) == 0 {
                let writer = rusqlite::Connection::open(&db).unwrap();
                writer.busy_timeout(Duration::ZERO).unwrap();
                writer.execute("UPDATE chunks SET line_start = line_start + 100, line_end = line_end + 100", []).unwrap();
                let busy: i32 = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).unwrap();
                assert_eq!(busy, 0);
            }
            let results: Vec<_> = (0..req["documents"].as_array().unwrap().len())
                .map(|i| serde_json::json!({"index":i,"relevance_score":0.88})).collect();
            serde_json::json!({"results":results}).to_string()
        });
        let engine = Engine::new(&cfg, root.join("state"));
        let mut req = request("evidence", &["wiki"], 3);
        req.rerank = Some(true);
        let answer = engine.search(&req).unwrap();
        assert!(!answer.hits.is_empty() && answer.hits.iter().all(|h| h.line_start > 100));
        assert_eq!(calls.each_ref().map(|c| c.load(Ordering::SeqCst)), [1, 1]);
        assert!(answer.hits.iter().all(|h| h.score_breakdown.as_ref().unwrap().rerank_applied));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embedding_wait_allows_checkpoint_and_refreshes_lexical_rows() {
        let (root, mut cfg, _) = verification_fixture("snapshot-embed");
        let db = root.join("state/collections/wiki.sqlite");
        cfg.search.parallel = false;
        cfg.provider.base_url = crate::testutil::start_stub_response(move |_| {
            let writer = rusqlite::Connection::open(&db).unwrap();
            writer.busy_timeout(Duration::ZERO).unwrap();
            writer.execute("UPDATE chunks SET line_start=101, line_end=102", []).unwrap();
            let busy: i32 = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).unwrap();
            assert_eq!(busy, 0);
            r#"{"data":[{"index":0,"embedding":[1,0,0,0,0,0,0,0]}]}"#.into()
        });
        let engine = Engine::new(&cfg, root.join("state"));
        let answer = engine.search(&request("evidence", &["wiki"], 5)).unwrap();
        assert!(!answer.hits.is_empty() && answer.hits.iter().all(|h| h.line_start == 101));
        assert!(answer.hits.iter().any(|h| h.score_breakdown.as_ref().unwrap().keyword_rank.is_some()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_default_collections_still_validates_and_explains_without_model_calls() {
        let (root, cfg, calls) = verification_fixture("no-defaults");
        let engine = Engine::new(&cfg, root.join("state"));
        let mut req = request("paraphrase", &[], 10);
        req.rerank = Some(true);
        req.mode = crate::switches::Mode::Lexical;
        assert!(engine.search(&req).unwrap_err().to_string().contains("cannot be combined"));
        req.mode = crate::switches::Mode::Hybrid;
        req.full_blood = Some(false);
        let response = engine.search(&req).unwrap();
        assert!(response.hits.is_empty() && has_note(&response, "no collections selected"));
        let routing = response.routing.unwrap();
        assert_eq!(routing.mode, "hybrid");
        assert!(routing.switches.unwrap().iter().any(|s| s.name == "rerank" && s.effective));
        assert_eq!(calls.each_ref().map(|n| n.load(Ordering::SeqCst)), [0, 0]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn miss_distinguishes_content_dedup_from_a_full_limit() {
        let root = fresh_root("miss-dedup");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for path in ["a.md", "b.md"] {
            fs::write(vault.join(path), "# evidence\n\nidentical passage").unwrap();
        }
        let idx = root.join("state");
        index_coll("wiki", &vault, &idx, None);
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = 'none'\n[[collections]]\nname = 'wiki'\npath = {}", serde_json::json!(vault)
        )).unwrap();
        let result = Engine::new(&cfg, idx.clone()).search(&request("evidence", &["wiki"], 10)).unwrap();
        assert_eq!(result.hits.len(), 1);
        let other = if result.hits[0].path == "a.md" { "b.md" } else { "a.md" };
        let report = crate::miss::analyze(&cfg, &idx, &crate::miss::MissRequest {
            query: "evidence", target_path: other, collections: vec!["wiki".into()], filter: None,
        }).unwrap();
        assert_eq!(report.dropped_at.as_deref(), Some("prune_or_limit"));
        let reason = &report.stages.last().unwrap().detail;
        assert!(reason.contains("duplicate") && !reason.contains("filled"), "{reason}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn miss_keeps_the_rerank_skip_reason_when_the_soft_budget_expires() {
        let (root, cfg, calls) = verification_fixture("miss-rerank-budget");
        let engine = Engine::new(&cfg, root.join("state"));
        let req = SearchRequest { rerank: None, explain: false, ..request("paraphrase", &["wiki"], 10) };
        let mut miss = crate::miss::Trace::new(&crate::miss::MissRequest {
            query: req.query, target_path: "0.md", collections: req.collections.clone(), filter: None,
        });
        let mut trace = SearchTrace::new(Some(&mut miss));
        let PrepareOutcome::Ready(prep) = engine.prepare_search(&req, None, false, &mut trace).unwrap() else { panic!() };
        let mut recalled = engine.recall_candidates(&prep, false, &mut trace).unwrap();
        let mut hits = engine.fuse_and_score(&recalled, &prep, &mut trace).unwrap();
        trace.started -= SOFT_RERANK_WALL;
        engine.maybe_rerank(&req, &prep, &mut recalled, &mut hits, false, &mut trace).unwrap();
        assert_eq!(calls[1].load(Ordering::SeqCst), 0);
        assert_eq!(trace.routing.rerank_skip_reason.as_deref(), Some("soft_budget_exhausted"));
        assert!(trace.notes.iter().any(|n| n == "rerank_skipped:soft_budget_exhausted"), "{:?}", trace.notes);
        // The same wall-clock delay spent waiting for a slot leaves the budget intact.
        trace.queue_wait = SOFT_RERANK_WALL;
        engine.maybe_rerank(&req, &prep, &mut recalled, &mut hits, false, &mut trace).unwrap();
        assert_eq!(calls[1].load(Ordering::SeqCst), 1);
        // Reusing completed scores cannot consume another provider timeout.
        assert!(recalled.resume_after_rerank());
        trace.queue_wait = Duration::ZERO;
        trace.replaying = true;
        let mut fresh = engine.fuse_and_score(&recalled, &prep, &mut trace).unwrap();
        let best = engine.maybe_rerank(&req, &prep, &mut recalled, &mut fresh, false, &mut trace).unwrap();
        assert_eq!(best, Some(0.71));
        assert_eq!(calls[1].load(Ordering::SeqCst), 1);
        drop(recalled);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn miss_distinguishes_an_inactive_reranker_from_failed_or_weak_verification() {
        let (root, mut cfg, _) = verification_fixture("miss-verification");
        for (url, detail) in [
            (cfg.reranker.base_url.clone(), "0.54999 was below 0.55"),
            (String::new(), "off_topic_lexical_grounding"),
            (crate::testutil::start_stub_response(|_| "{}".to_string()), "failed"),
        ] {
            cfg.reranker.base_url = url;
            let report = crate::miss::analyze(&cfg, &root.join("state"), &crate::miss::MissRequest {
                query: "unrelated", target_path: "0.md", collections: vec!["wiki".into()], filter: None,
            }).unwrap();
            assert_eq!(report.dropped_at.as_deref(), Some("off_topic_suppression"));
            assert!(report.stages.last().unwrap().detail.contains(detail), "{report:#?}");
            if report.stages.last().unwrap().score.is_some() {
                assert!(report.notes.iter().any(|n| n == "vector_only_rerank_max:0.54999"));
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn miss_traces_real_vector_decisions_without_repeating_model_requests() {
        let (root, mut cfg, calls) = verification_fixture("miss-vectors");
        cfg.search.query_cache_enabled = false;
        for (query, path, reason, reranks) in [
            ("paraphrase", "0.md", "vector_verification", 1),
            ("paraphrase", "19.md", "rerank_window", 1),
            ("unrelated", "0.md", "off_topic_suppression", 1),
            ("distant", "0.md", "off_topic_suppression", 0),
            ("evidence absent", "0.md", "off_topic_suppression", 1),
            ("cliff", "0.md", "autocut", 1),
            ("paraphrase -0", "0.md", "query_exclusion", 1),
        ] {
            cfg.search.limit = if query == "cliff" { 20 } else { 10 };
            let report = crate::miss::analyze(&cfg, &root.join("state"), &crate::miss::MissRequest {
                query, target_path: path, collections: vec!["wiki".into()], filter: None,
            }).unwrap();
            let counts = calls.each_ref().map(|n| n.swap(0, Ordering::SeqCst));
            assert_eq!((report.dropped_at.as_deref(), counts), (Some(reason), [1, reranks]), "{report:#?}");
            if reason != "query_exclusion" {
                assert!(report.stages.iter().any(|s| s.stage == "vector_candidates" && s.survived), "{report:#?}");
            }
            if reason == "vector_verification" {
                let stage = report.stages.last().unwrap();
                assert_eq!(stage.score, Some(0.25));
                assert!(stage.detail.contains("0.35"));
            }
            assert!(!report.notes.iter().any(|n| n.starts_with("index_refresh:")));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vector_only_needs_a_verified_small_pool_even_with_a_high_cosine() {
        let (root, cfg, _) = verification_fixture("verify");
        let engine = Engine::new(&cfg, root.join("state"));
        for (query, rerank, count) in [("paraphrase", None, 1), ("unrelated", None, 0), ("paraphrase", Some(false), 0)] {
            let r = engine.search(&SearchRequest {rerank, ..request(query, &["wiki"], 10)}).unwrap();
            assert_eq!(r.routing.as_ref().unwrap().candidates, 20, "{:?}", r.notes);
            assert_eq!(r.hits.len(), count, "{:?}", r.notes);
            if count == 1 {
                assert!(has_note(&r, "vector_only_rerank_verified"));
                assert_eq!(r.hits[0].score, 0.71);
            } else {
                assert!(has_note(&r, "suppressed:low_confidence_vector_only"));
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fallback_suppression_respects_grounding_and_signal_opt_outs() {
        let (root, mut cfg, _) = verification_fixture("or-gate");
        let req = SearchRequest { rerank: Some(true), ..request("evidence absent", &["wiki"], 10) };
        for (signal, grounding) in [(true, true), (true, false), (false, true)] {
            cfg.search.full_blood = signal;
            cfg.provider.off_topic.enabled = signal;
            cfg.search.off_topic_lexical_grounding = grounding;
            let r = Engine::new(&cfg, root.join("state")).search(&req).unwrap();
            assert_eq!(has_note(&r, "suppressed:low_confidence_fallback"), signal && grounding);
            assert_eq!(r.hits.is_empty(), signal && grounding);
        }
        let _ = fs::remove_dir_all(&root);
    }
}
