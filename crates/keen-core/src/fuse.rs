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
