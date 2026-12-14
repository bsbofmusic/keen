//! Diversity pruning: relevance floor, per-document quota, adjacent-chunk
//! collapse, and MMR.
//!
//! All four run after fusion and before hydration, because a single long
//! transcript otherwise fills every slot: a 1.2 MiB session note yields
//! hundreds of similarly-scored chunks.

use crate::model::Hit;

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
pub fn prune(hits: Vec<Hit>, limit: usize, opts: &PruneOptions) -> Vec<Hit> {
    if limit == 0 {
        return Vec::new();
    }
    let mut kept: Vec<Hit> = hits
        .into_iter()
        .filter(|h| h.score >= opts.min_score)
        .collect();

    kept.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    if opts.dedup_adjacent {
        kept = collapse_adjacent(kept);
    }

    if opts.max_per_path > 0 {
        kept = apply_quota(kept, opts.max_per_path);
    }

    mmr(kept, limit, opts.mmr_lambda)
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
    use std::collections::HashMap;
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

/// Maximal Marginal Relevance over the already-relevance-sorted list.
///
/// Similarity here is binary: two chunks are "similar" when they come from the
/// same file. That is coarse but honest — computing true text similarity for
/// every pair costs O(n²) and buys very little once the quota is in place.
///
/// Selection stops as soon as `limit` survivors exist, instead of re-ordering
/// the whole list and truncating: the tail costs O(n²) and is thrown away.
fn mmr(mut remaining: Vec<Hit>, limit: usize, lambda: f32) -> Vec<Hit> {
    if limit == 0 || remaining.is_empty() {
        return Vec::new();
    }
    let lambda = lambda.clamp(0.0, 1.0);
    // Pure relevance, or nothing to choose between: the sorted order *is* the
    // answer, and running the O(n²) loop would only reproduce it.
    if lambda >= 1.0 || remaining.len() <= 1 || limit == 1 {
        remaining.truncate(limit);
        return remaining;
    }
    let mut out: Vec<Hit> = Vec::with_capacity(limit);
    out.push(remaining.remove(0));

    while out.len() < limit && !remaining.is_empty() {
        // Pick the candidate maximizing lambda*rel - (1-lambda)*same_file.
        // Strict `>` keeps the first maximum, so equal-scoring candidates keep
        // their relative order.
        let mut chosen: Option<usize> = None;
        let mut chosen_val = f32::NEG_INFINITY;
        for (i, h) in remaining.iter().enumerate() {
            let same = if out.iter().any(|p| same_file(p, h)) { 1.0 } else { 0.0 };
            let val = lambda * h.score - (1.0 - lambda) * same;
            if val > chosen_val {
                chosen_val = val;
                chosen = Some(i);
            }
        }
        out.push(remaining.remove(chosen.expect("remaining is non-empty")));
    }
    out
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
    fn mmr_spreads_across_files() {
        let hits = vec![
            hit("a1", "a.md", 1.0, 1, 40),
            hit("a2", "a.md", 0.99, 100, 140),
            hit("b1", "b.md", 0.90, 1, 40),
        ];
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
        assert_eq!(out.len(), 2);
        let files: std::collections::HashSet<&str> = out.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(files.len(), 2, "MMR must prefer a second file over a same-file chunk: {out:?}");
    }

    #[test]
    fn limit_is_respected() {
        let hits: Vec<Hit> = (0..50)
            .map(|i| hit(&format!("c{i}"), &format!("p{i}.md"), 1.0 - i as f32 * 0.01, 1, 40))
            .collect();
        let out = prune(hits, 5, &PruneOptions::default());
        assert_eq!(out.len(), 5);
    }

    /// The pre-optimisation shape, kept as an oracle: full MMR over everything,
    /// then truncate. Selection is greedy over a prefix, so the two must agree
    /// item by item, not merely in length.
    fn legacy_prune(hits: Vec<Hit>, limit: usize, opts: &PruneOptions) -> Vec<Hit> {
        let mut kept: Vec<Hit> = hits
            .into_iter()
            .filter(|h| h.score >= opts.min_score)
            .collect();
        kept.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if opts.dedup_adjacent {
            kept = collapse_adjacent(kept);
        }
        if opts.max_per_path > 0 {
            kept = apply_quota(kept, opts.max_per_path);
        }
        if kept.len() > 1 {
            let lambda = opts.mmr_lambda.clamp(0.0, 1.0);
            let mut remaining = kept;
            let mut full = vec![remaining.remove(0)];
            while !remaining.is_empty() {
                let mut chosen = 0usize;
                let mut chosen_val = f32::NEG_INFINITY;
                for (i, h) in remaining.iter().enumerate() {
                    let same = if full.iter().any(|p| same_file(p, h)) { 1.0 } else { 0.0 };
                    let val = lambda * h.score - (1.0 - lambda) * same;
                    if val > chosen_val {
                        chosen_val = val;
                        chosen = i;
                    }
                }
                full.push(remaining.remove(chosen));
            }
            kept = full;
        }
        kept.truncate(limit);
        kept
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
        let hits = vec![
            hit("a1", "a.md", 1.0, 1, 40),
            hit("a2", "a.md", 0.99, 100, 140),
            hit("b1", "b.md", 0.10, 1, 40),
            hit("b2", "b.md", 0.09, 100, 140),
        ];
        let opts = PruneOptions { mmr_lambda: 0.0, max_per_path: 0, dedup_adjacent: false, min_score: 0.0 };
        let out = prune(hits, 4, &opts);
        // Every un-seen file beats every repeat of an already-chosen file,
        // whatever the scores say.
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

    #[test]
    fn bounded_mmr_matches_the_full_mmr_prefix() {
        let mk = |n: usize| -> Vec<Hit> {
            let files = ["a.md", "b.md", "c.md", "d.md", "e.md"];
            (0..n)
                .map(|i| {
                    hit(
                        &format!("id{i:03}"),
                        files[i % files.len()],
                        1.0 - (i % 7) as f32 * 0.013,
                        (i / files.len()) * 100 + 1,
                        (i / files.len()) * 100 + 50,
                    )
                })
                .collect()
        };
        for (n, limit, lambda) in [
            (100usize, 10usize, 0.72f32),
            (100, 1, 0.72),
            (100, 100, 0.5),
            (13, 4, 0.0),
            (2, 2, 0.72),
        ] {
            let opts = PruneOptions {
                mmr_lambda: lambda,
                max_per_path: 2,
                min_score: 0.0,
                dedup_adjacent: true,
            };
            let want = ids(&legacy_prune(mk(n), limit, &opts));
            let got = ids(&prune(mk(n), limit, &opts));
            assert_eq!(got, want, "n={n} limit={limit} lambda={lambda}");
        }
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
