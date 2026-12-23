//! Diversity pruning: relevance floor, per-document quota, adjacent-chunk
//! collapse, and MMR.
//!
//! Content diversity uses stored passage bodies before snippet generation.

use crate::model::Hit;
use crate::search::{ChunkKey, Passage};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy)]
pub struct PruneOptions {
    /// MMR lambda: 1.0 is pure relevance, 0.0 is pure diversity.
    pub mmr_lambda: f32,
    /// Maximum surviving chunks per file.
    pub max_per_path: usize,
    /// Drop anything scoring below this.
    pub min_score: f32,
    /// Drop a chunk whose line range touches the previous one from the same file.
    pub dedup_adjacent: bool,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            mmr_lambda: 0.72,
            max_per_path: 2,
            min_score: 0.0,
            dedup_adjacent: true,
        }
    }
}

/// Apply all four filters. Order matters and is fixed:
///   1. relevance floor (cheap, drops garbage outright),
///   2. adjacent collapse (removes near-duplicates before they distort MMR),
///   3. per-document quota,
///   4. MMR re-ordering over the survivors.
pub fn prune(mut hits: Vec<Hit>, limit: usize, opts: &PruneOptions) -> Vec<Hit> {
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    prune_with_content(hits, limit, opts, &HashMap::new())
}

/// The engine supplies the final relevance order and raw passage text. Standalone
/// callers of `prune` have only the text in their snippets.
pub(crate) fn prune_with_content(
    mut kept: Vec<Hit>, limit: usize, opts: &PruneOptions, passages: &HashMap<ChunkKey, Passage>,
) -> Vec<Hit> {
    if limit == 0 {
        return Vec::new();
    }
    kept.retain(|h| h.score >= opts.min_score);

    if opts.dedup_adjacent {
        kept = collapse_adjacent(kept);
    }

    if opts.max_per_path > 0 {
        kept = apply_quota(kept, opts.max_per_path);
    }

    mmr(kept, limit, opts.mmr_lambda, passages)
}

/// A path is only unique inside one collection (`index.md` exists in many), so
/// "the same file" is the pair. Keyed on the path alone, two different notes in
/// different collections shared one per-file quota and collapsed each other as
/// "adjacent".
fn same_file(a: &Hit, b: &Hit) -> bool {
    a.path == b.path && a.collection == b.collection
}

fn file_key(h: &Hit) -> String {
    format!("{}\u{0}{}", h.collection, h.path)
}

fn collapse_adjacent(hits: Vec<Hit>) -> Vec<Hit> {
    let mut out: Vec<Hit> = Vec::with_capacity(hits.len());
    for h in hits {
        let overlaps = out.iter().any(|p| {
            same_file(p, &h)
                && (h.line_start <= p.line_end.saturating_add(1)
                    && p.line_start <= h.line_end.saturating_add(1))
        });
        if !overlaps {
            out.push(h);
        }
    }
    out
}

fn apply_quota(hits: Vec<Hit>, cap: usize) -> Vec<Hit> {
    let mut per: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        let n = per.entry(file_key(&h)).or_insert(0);
        if *n >= cap {
            continue;
        }
        *n += 1;
        out.push(h);
    }
    out
}

fn trigrams(text: &str) -> HashSet<[char; 3]> {
    let chars: Vec<_> = text.chars().collect();
    chars.windows(3).map(|w| [w[0], w[1], w[2]]).collect()
}

/// Only compare each remaining passage to the newest selection. Its maximum
/// similarity to earlier selections is already known.
fn mmr(mut hits: Vec<Hit>, limit: usize, lambda: f32, passages: &HashMap<ChunkKey, Passage>) -> Vec<Hit> {
    let lambda = lambda.clamp(0.0, 1.0);
    if lambda < 1.0 && limit > 1 && hits.len() > 1 {
        let mut grams: Vec<_> = hits.iter().map_while(|h| {
            let text = if passages.is_empty() {
                &h.snippet
            } else {
                &passages.get(&(h.collection.clone(), h.chunk_id.clone()))?.text
            };
            Some((trigrams(text), 0.0_f32))
        }).collect();
        for i in 1..limit.min(grams.len()) {
            let (selected, rest) = grams.split_at_mut(i);
            let last = &selected[i - 1].0;
            let mut best = f32::NEG_INFINITY;
            let mut chosen = i;
            for (j, (set, max_sim)) in rest.iter_mut().enumerate() {
                let common = set.intersection(last).count();
                let union = set.len() + last.len() - common;
                *max_sim = max_sim.max(common as f32 / union.max(1) as f32);
                let value = lambda * hits[i + j].score - (1.0 - lambda) * *max_sim;
                if value > best {
                    best = value;
                    chosen = i + j;
                }
            }
            hits[i..=chosen].rotate_right(1);
            grams[i..=chosen].rotate_right(1);
        }
    }
    hits.truncate(limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str, path: &str, score: f32, ls: usize, le: usize) -> Hit {
        Hit {
            chunk_id: id.into(),
            collection: String::new(),
            path: path.into(),
            title: None,
            heading: None,
            line_start: ls,
            line_end: le,
            score,
            snippet: String::new(),
            score_breakdown: None,
            neighbors: Vec::new(),
        }
    }

    /// `index.md` in two collections is two different files.
    #[test]
    fn the_same_path_in_two_collections_is_not_the_same_file() {
        let mut a = hit("a", "index.md", 0.9, 1, 10);
        a.collection = "wiki".into();
        let mut b = hit("b", "index.md", 0.8, 1, 10);
        b.collection = "brain".into();
        let out = prune(
            vec![a.clone(), b.clone()],
            10,
            &PruneOptions { max_per_path: 1, ..Default::default() },
        );
        assert_eq!(out.len(), 2, "quota, adjacency and MMR must key on (collection, path): {out:?}");
        // Within one collection they still collapse.
        b.collection = "wiki".into();
        let out = prune(vec![a, b], 10, &PruneOptions { max_per_path: 1, ..Default::default() });
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn relevance_floor_drops_low_scores() {
        let hits = vec![hit("a", "p1", 0.9, 1, 10), hit("b", "p2", 0.1, 1, 10)];
        let out = prune(hits, 10, &PruneOptions { min_score: 0.3, ..Default::default() });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].chunk_id, "a");
    }

    #[test]
    fn per_document_quota_is_enforced() {
        let hits: Vec<Hit> = (0..10)
            .map(|i| hit(&format!("c{i}"), "same.md", 1.0 - i as f32 * 0.01, i * 100 + 1, i * 100 + 50))
            .collect();
        let out = prune(
            hits,
            10,
            &PruneOptions { max_per_path: 2, dedup_adjacent: false, ..Default::default() },
        );
        assert_eq!(out.len(), 2, "quota must cap at 2");
    }

    #[test]
    fn adjacent_chunks_collapse() {
        let hits = vec![
            hit("a", "same.md", 0.9, 1, 40),
            hit("b", "same.md", 0.8, 38, 80),
            hit("c", "same.md", 0.7, 200, 240),
        ];
        let out = prune(
            hits,
            10,
            &PruneOptions { dedup_adjacent: true, max_per_path: 0, ..Default::default() },
        );
        assert_eq!(out.len(), 2, "overlapping ranges must collapse: {out:?}");
        assert!(out.iter().any(|h| h.chunk_id == "c"));
    }

    #[test]
    fn mmr_penalizes_copied_content_not_distinct_sections_of_one_file() {
        let mut hits = vec![
            hit("a1", "a.md", 1.0, 1, 40),
            hit("a2", "a.md", 0.90, 100, 140),
            hit("b1", "b.md", 0.99, 1, 40),
        ];
        hits[0].snippet = "每周讨论现金流的变化趋势，一月".into();
        hits[1].snippet = "仓库本季度缺货数量".into();
        hits[2].snippet = "每周讨论现金流的变化趋势，二月".into();
        let out = prune(
            hits,
            2,
            &PruneOptions {
                mmr_lambda: 0.3,
                max_per_path: 0,
                min_score: 0.0,
                dedup_adjacent: false,
            },
        );
        assert_eq!(ids(&out), ["a1", "a2"]);
    }

    #[test]
    fn limit_is_respected() {
        let hits: Vec<Hit> = (0..50)
            .map(|i| hit(&format!("c{i}"), &format!("p{i}.md"), 1.0 - i as f32 * 0.01, 1, 40))
            .collect();
        let out = prune(hits, 5, &PruneOptions::default());
        assert_eq!(out.len(), 5);
    }

    fn ids(out: &[Hit]) -> Vec<String> {
        out.iter().map(|h| h.chunk_id.clone()).collect()
    }

    #[test]
    fn a_zero_limit_is_empty() {
        let hits = vec![hit("a", "p1", 0.9, 1, 10), hit("b", "p2", 0.8, 1, 10)];
        assert!(prune(hits, 0, &PruneOptions::default()).is_empty());
    }

    #[test]
    fn lambda_one_is_pure_relevance_order() {
        let hits: Vec<Hit> = (0..6)
            .map(|i| hit(&format!("c{i}"), "same.md", 1.0 - i as f32 * 0.1, i * 100 + 1, i * 100 + 50))
            .collect();
        let opts = PruneOptions { mmr_lambda: 1.0, max_per_path: 0, dedup_adjacent: false, min_score: 0.0 };
        let out = prune(hits.clone(), 3, &opts);
        assert_eq!(ids(&out), vec!["c0", "c1", "c2"], "lambda=1 keeps the score order");
        assert_eq!(out.len(), 3);
        // Everything fits: the whole list comes back, still in score order.
        assert_eq!(ids(&prune(hits, 10, &opts)), vec!["c0", "c1", "c2", "c3", "c4", "c5"]);
    }

    #[test]
    fn lambda_zero_is_pure_diversity() {
        let mut hits = vec![
            hit("a1", "a.md", 1.0, 1, 40),
            hit("a2", "a.md", 0.99, 100, 140),
            hit("b1", "b.md", 0.10, 1, 40),
            hit("b2", "b.md", 0.09, 100, 140),
        ];
        for h in &mut hits { h.snippet = h.path.clone(); }
        let opts = PruneOptions { mmr_lambda: 0.0, max_per_path: 0, dedup_adjacent: false, min_score: 0.0 };
        let out = prune(hits, 4, &opts);
        // An unseen body beats an exact repeat regardless of relevance.
        assert_eq!(ids(&out), vec!["a1", "b1", "a2", "b2"], "{:?}", ids(&out));
    }

    #[test]
    fn equal_scores_keep_their_relative_order() {
        let hits = vec![
            hit("a", "a.md", 0.5, 1, 10),
            hit("b", "b.md", 0.5, 1, 10),
            hit("c", "c.md", 0.5, 1, 10),
        ];
        let opts = PruneOptions { mmr_lambda: 0.3, max_per_path: 0, dedup_adjacent: false, min_score: 0.0 };
        assert_eq!(ids(&prune(hits, 3, &opts)), vec!["a", "b", "c"]);
    }

    /// Two collections holding the same path are two files at every stage.
    #[test]
    fn mmr_treats_the_same_path_in_two_collections_as_two_files() {
        let mut a = hit("a1", "same.md", 0.9, 1, 10);
        a.collection = "wiki".into();
        let mut b = hit("b1", "same.md", 0.9, 1, 10);
        b.collection = "brain".into();
        let opts = PruneOptions { mmr_lambda: 0.0, max_per_path: 1, dedup_adjacent: true, min_score: 0.0 };
        assert_eq!(prune(vec![a, b], 2, &opts).len(), 2);
    }
}
