//! AutoCut and the off-topic signal.
//!
//! ## AutoCut
//!
//! A fixed `limit` is a promise the engine cannot always keep. When twelve
//! results are relevant and the thirteenth is noise, returning ten is right;
//! when only three are relevant, returning ten means padding the answer with
//! seven documents that merely share a character with the query. AutoCut finds
//! the largest relative cliff in the sorted score curve and cuts there.
//!
//! It never cuts below `min_keep` (default 1), and a score that fails
//! `min_score` is dropped by the relevance floor instead, which is a separate,
//! stricter decision.
//!
//! ## Off-topic signal
//!
//! Vector similarity is absolute, unlike a rank. A query about a topic the vault
//! does not cover still returns its 40 nearest chunks, and those chunks may sit
//! at cosine 0.2 — which means "nothing here is close", not "these are the 40
//! best". Reporting the band makes that visible without refusing to answer:
//! a low band alongside an exact lexical hit is a normal, useful case.

use crate::config::OffTopic;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    High,
    Medium,
    Low,
}

impl Band {
    pub fn as_str(self) -> &'static str {
        match self {
            Band::High => "high",
            Band::Medium => "medium",
            Band::Low => "low",
        }
    }
}

/// Band the top-1 vector similarity. `None` when vectors were not used.
pub fn off_topic_band(top_sim: Option<f32>, cfg: &OffTopic) -> Option<Band> {
    if !cfg.enabled {
        return None;
    }
    let sim = top_sim?;
    if sim >= cfg.high {
        Some(Band::High)
    } else if sim >= cfg.low {
        Some(Band::Medium)
    } else {
        Some(Band::Low)
    }
}

/// The evidence a result set is actually grounded in the corpus.
///
/// Cosine similarity is *always* positive for something: an embedded index
/// returns its k nearest neighbours even for a query about a topic it has never
/// seen. `sim >= 0.5` therefore cannot by itself distinguish "the best passage
/// on this subject" from "the least unrelated passage in the vault".
///
/// Lexical evidence can: FTS5 only returns rows whose tokens actually occur. So
/// a set with **no** lexical support at all is vector padding, and calling that
/// `low` is a statement of fact rather than a heuristic.
pub fn off_topic_verdict(
    top_sim: Option<f32>,
    has_lexical_evidence: bool,
    cfg: &OffTopic,
) -> Option<Band> {
    if !cfg.enabled {
        return None;
    }
    off_topic_verdict_with(top_sim, has_lexical_evidence, true, cfg)
}

/// [`off_topic_verdict`] with the grounding rule made optional.
///
/// `grounded` is the `off_topic_lexical_grounding` switch. When it is off, the
/// band is the raw absolute-similarity band and a vector-only result set is
/// reported as whatever the cosine measured. That is a legitimate setting for
/// someone whose corpus is deliberately paraphrase-only (no shared vocabulary by
/// construction), but it is not the default: for most corpora a vector arm that
/// found no lexical support has found *nothing*, and calling that `high` is how
/// a search engine starts answering questions the vault does not cover.
pub fn off_topic_verdict_with(
    top_sim: Option<f32>,
    has_lexical_evidence: bool,
    grounded: bool,
    cfg: &OffTopic,
) -> Option<Band> {
    // Callers that invoke `_with` have already resolved the `off_topic_signal`
    // switch (including `full_blood`), so honour the thresholds even when the
    // raw `cfg.enabled` sub-switch was false.
    let sim = top_sim?;
    let band = if sim >= cfg.high {
        Band::High
    } else if sim >= cfg.low {
        Band::Medium
    } else {
        Band::Low
    };
    if grounded && !has_lexical_evidence && band != Band::Low {
        // No token of the query occurs anywhere in the searched collections.
        return Some(Band::Low);
    }
    Some(band)
}

#[derive(Debug, Clone, Copy)]
pub struct AutoCutOptions {
    pub enabled: bool,
    /// A drop of at least this fraction counts as a cliff.
    pub ratio: f32,
    pub min_keep: usize,
}

/// Truncate at the sharpest cliff in `scores`, which must be sorted descending.
///
/// Returns the number of results to keep (never `0` when `scores` is non-empty
/// and `min_keep >= 1`).
pub fn keep_count(scores: &[f32], opts: &AutoCutOptions) -> usize {
    let n = scores.len();
    if n == 0 {
        return 0;
    }
    let floor = opts.min_keep.max(1).min(n);
    if !opts.enabled || n <= floor {
        return n;
    }
    let ratio = opts.ratio.clamp(0.0, 1.0);

    let mut best_cut: Option<(usize, f32)> = None;
    for i in 1..n {
        let prev = scores[i - 1];
        let cur = scores[i];
        // A cliff is a *relative* drop: how much of the previous score is lost.
        // 0.004 -> 0.002 loses half of a negligible score, which is a big ratio
        // but a meaningless absolute gap — and the same 50% rule correctly cuts
        // 1.000 -> 0.500, where the loss is real. We deliberately compare the
        // ratio only; an absolute floor would need a second, unrelated knob.
        if prev <= 0.0 {
            continue;
        }
        let drop = (prev - cur) / prev;
        if drop < ratio {
            continue;
        }
        // `i` results are kept (indices 0..i).
        if i < floor {
            continue;
        }
        if best_cut.map(|(_, d)| drop > d).unwrap_or(true) {
            best_cut = Some((i, drop));
        }
    }

    match best_cut {
        Some((i, _)) => i.max(floor),
        None => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(enabled: bool, ratio: f32, min_keep: usize) -> AutoCutOptions {
        AutoCutOptions { enabled, ratio, min_keep }
    }

    #[test]
    fn cuts_at_an_obvious_cliff() {
        let s = [0.90, 0.88, 0.85, 0.40, 0.38, 0.35];
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 3);
    }

    #[test]
    fn keeps_everything_when_the_curve_is_smooth() {
        let s = [0.90, 0.87, 0.84, 0.81, 0.78];
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 5);
    }

    #[test]
    fn disabled_means_no_cut() {
        let s = [0.9, 0.1, 0.05];
        assert_eq!(keep_count(&s, &opts(false, 0.25, 1)), 3);
    }

    /// `keep_count` returns the number of results to keep, so a cliff after
    /// index `i` keeps `i` results. Both cliffs below must be recomputed by
    /// hand, not eyeballed:
    ///   s = [0.9, 0.1, 0.05]
    ///   after idx 1: (0.9-0.1)/0.9 = 0.889   keeps 1
    ///   after idx 2: (0.1-0.05)/0.1 = 0.500  keeps 2
    /// The sharpest is the first, but `min_keep` can forbid it.
    #[test]
    fn min_keep_forbids_a_cut_that_would_leave_too_few() {
        let s = [0.9, 0.1, 0.05];
        // min_keep=2 forbids keeping 1, so the next cliff (keep 2) applies.
        assert_eq!(keep_count(&s, &opts(true, 0.25, 2)), 2);
        // min_keep=1 allows the sharpest cliff.
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 1);
    }

    #[test]
    fn a_deeper_cliff_wins_over_a_shallow_one() {
        // s = [0.9, 0.85, 0.8, 0.1, 0.05]
        //   after idx 1: 0.056 (too small)
        //   after idx 2: 0.059 (too small)
        //   after idx 3: 0.875  -> keep 3
        //   after idx 4: 0.500  -> keep 4
        let s = [0.9, 0.85, 0.8, 0.1, 0.05];
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 3, "the deepest cliff wins");
        // With min_keep=4 the deep cliff is forbidden and the shallow one applies.
        assert_eq!(keep_count(&s, &opts(true, 0.25, 4)), 4);
    }

    #[test]
    fn single_result_is_returned() {
        assert_eq!(keep_count(&[0.5], &opts(true, 0.25, 1)), 1);
    }

    #[test]
    fn empty_input_returns_zero() {
        assert_eq!(keep_count(&[], &opts(true, 0.25, 1)), 0);
    }

    #[test]
    fn picks_the_sharpest_of_several_cliffs() {
        // cliffs after index 2 (0.80->0.50, 37%) and after index 4 (0.50->0.10, 80%)
        let s = [0.9, 0.85, 0.8, 0.5, 0.5, 0.1, 0.09];
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 5);
    }

    #[test]
    fn micro_drops_below_ratio_are_ignored() {
        let s = [0.900, 0.899, 0.898, 0.897];
        assert_eq!(keep_count(&s, &opts(true, 0.25, 1)), 4);
    }

    /// The rule is purely relative, so a big ratio on a negligible score is a
    /// cut. [(0.004 - 0.002)/0.004 = 0.5] This is the documented behaviour, not
    /// an accident: there is no absolute floor in the formula.
    #[test]
    fn tiny_absolute_scores_still_cut_on_a_large_relative_drop() {
        assert_eq!(keep_count(&[0.004, 0.002], &opts(true, 0.25, 1)), 1);
        // Strictly below the 25% ratio (12.5% drop) it keeps both, however small the numbers.
        assert_eq!(keep_count(&[0.004, 0.0035], &opts(true, 0.25, 1)), 2);
    }
}

#[cfg(test)]
mod off_topic_tests {
    use super::*;

    fn cfg(enabled: bool, high: f32, low: f32) -> OffTopic {
        OffTopic { enabled, high, low }
    }

    #[test]
    fn bands_follow_the_thresholds() {
        let c = cfg(true, 0.62, 0.35);
        assert_eq!(off_topic_band(Some(0.80), &c), Some(Band::High));
        assert_eq!(off_topic_band(Some(0.62), &c), Some(Band::High));
        assert_eq!(off_topic_band(Some(0.50), &c), Some(Band::Medium));
        assert_eq!(off_topic_band(Some(0.35), &c), Some(Band::Medium));
        assert_eq!(off_topic_band(Some(0.10), &c), Some(Band::Low));
    }

    #[test]
    fn no_vectors_means_no_band() {
        assert_eq!(off_topic_band(None, &cfg(true, 0.62, 0.35)), None);
        assert_eq!(off_topic_verdict(None, true, &cfg(true, 0.62, 0.35)), None);
    }

    #[test]
    fn no_lexical_evidence_forces_low() {
        // A vector arm always returns k neighbours, even for a topic the corpus
        // has never seen. Cosine 0.50 with zero lexical support is not
        // "medium confidence"; it is "these are the least unrelated passages".
        let c = cfg(true, 0.62, 0.35);
        assert_eq!(off_topic_verdict(Some(0.50), false, &c), Some(Band::Low));
        assert_eq!(off_topic_verdict(Some(0.70), false, &c), Some(Band::Low));
    }

    #[test]
    fn lexical_evidence_keeps_the_similarity_band() {
        let c = cfg(true, 0.62, 0.35);
        assert_eq!(off_topic_verdict(Some(0.70), true, &c), Some(Band::High));
        assert_eq!(off_topic_verdict(Some(0.50), true, &c), Some(Band::Medium));
        // Lexical support cannot mask a genuinely low similarity.
        assert_eq!(off_topic_verdict(Some(0.10), true, &c), Some(Band::Low));
    }

    #[test]
    fn disabled_means_no_band() {
        assert_eq!(off_topic_band(Some(0.9), &cfg(false, 0.62, 0.35)), None);
    }
}
