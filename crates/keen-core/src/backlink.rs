//! Document-to-document links, for a bounded in-degree boost.
//!
//! The vault is a graph whether or not anything reads it as one: notes say
//! `[[concepts/现金流]]` in prose and list their inputs under a frontmatter
//! `sources:` key. A note that twelve other notes point at is structural — it is
//! the note the corpus treats as load-bearing — and BM25F cannot see that at all,
//! because it scores terms inside one document.
//!
//! What this deliberately is **not**: a graph search, a PageRank, or a second
//! index to keep consistent with the first. It is one table of edges and one
//! integer per file, used as a *tiebreaker-sized* bonus ([`MAX_BOOST`], ±5% of the
//! unit score) on top of the fused score. That budget is chosen so a hub cannot
//! outrank a genuinely better lexical match: a backlink is evidence that a
//! document matters, not evidence that it answers this query. Inflating it is how
//! a search engine starts returning the index page for every question.
//!
//! Three properties keep it cheap:
//!
//! * **The vault is never written to.** Edges live in the collection database, and
//!   the parse is a scan of text the writer already holds.
//! * **No embedding is invalidated.** The `links` table is derived from chunk text
//!   that is already stored, so building it costs SQLite reads and zero provider
//!   calls — even a multi-hundred-thousand-chunk corpus gains the mechanism without
//!   re-embedding a single chunk.
//! * **Absence is not an error.** A database built by an older version has no
//!   `links` table; a search against it gets no boost and no note, because "this
//!   index predates the feature" is not something the caller can act on mid-query.

use anyhow::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// Ceiling of the in-degree bonus, in score units.
///
/// The bonus budget in [`crate::fuse::clamp_bonus`] is 0.25 total for recency and
/// proximity together; a backlink gets 0.05 of that, which is enough to break a
/// near-tie and not enough to invent one.
pub const MAX_BOOST: f32 = 0.05;

/// In-degree at which the boost is effectively saturated.
///
/// A logarithmic curve needs a reference point. Using "the maximum in-degree in
/// this collection" would make the boost depend on corpus statistics: adding one
/// heavily-linked note would silently weaken every other boost. A fixed constant
/// keeps the mechanism stable across collections and across index rebuilds, which
/// matters more than being technically scale-free.
const SATURATION_DEGREE: f32 = 50.0;

/// Meta key recording that link extraction has run at the current rules.
///
/// Separate from `format_rev` on purpose: bumping `format_rev` forces every
/// document to be re-chunked and its FTS row rewritten, which on a large
/// collection costs minutes. Link extraction needs nothing of the sort — it reads
/// text that is already in `chunks`, so it can be backfilled in one pass.
pub const LINKS_REV: &str = "2";
/// Stored while `link_targets` is current but `links` still needs resolution
/// (e.g. after a transient `rebuild_links` failure), so the next idle run
/// retries resolution without re-scanning all chunks.
pub const LINKS_DIRTY: &str = "dirty";
pub const LINKS_META: &str = "links_rev";

/// DDL for the two link tables.
///
/// `link_targets` holds what a document *said* (normalized but unresolved, so it
/// survives renaming the target); `links` holds what those targets resolved to
/// *now*. Splitting them is what keeps the common path cheap: extracting targets
/// is a per-document write with no knowledge of the rest of the corpus, and
/// resolution is one pass over a table of a few thousand rows at the end of an
/// index run. Resolving per document instead would rebuild the path map once per
/// note — tens of thousands of times on a large collection.
pub const LINKS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS link_targets (
        src_path TEXT NOT NULL,
        target TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_link_targets_src ON link_targets(src_path);
    CREATE TABLE IF NOT EXISTS links (
        src_path TEXT NOT NULL,
        dst_path TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_links_dst ON links(dst_path);
";

/// The backfill's document scan.
///
/// `ORDER BY c.path` alone, not `(c.path, c.seq)`: `seq` would be an extra sort
/// term, and SQLite reports that as `USE TEMP B-TREE FOR LAST TERM OF ORDER BY`.
/// Ordering by `path` alone streams straight through `idx_chunks_path` with no
/// temporary sort at all, which is what keeps a large collection's body text out
/// of a materialised sort. The per-document `seq` order is restored in Rust by
/// [`backfill_targets_if_needed_from_vault`], which only ever holds one document.
///
/// The body (`c.text`) is deliberately **not** selected: the normal path reads
/// the document's source file, and the fallback reads the chunk text in `seq`
/// order for that one document at emit time. So a run over a vault with readable
/// sources never pulls a single chunk body through this cursor.
const BACKFILL_SCAN_SQL: &str = "SELECT c.path, c.seq, c.meta_json
               FROM chunks c JOIN docs d ON d.path = c.path
              WHERE d.active = 1
              ORDER BY c.path";

/// Normalize a link target into the comparable form used for `dst_path`.
///
/// `[[concepts/现金流]]`, `[[现金流]]`, `[[现金流|别名]]`, `[[现金流#小节]]` and
/// `concepts/现金流.md` all have to end up comparable to a docs path, because
/// hand-written notes use all of them for the same target.
pub(crate) fn normalize_target(raw: &str) -> Option<String> {
    let mut t = raw.trim();
    if t.is_empty() {
        return None;
    }
    // `[[a|display]]` -> `a`
    if let Some((head, _)) = t.split_once('|') {
        t = head.trim();
    }
    // `[[a#section]]` -> `a`
    if let Some((head, _)) = t.split_once('#') {
        t = head.trim();
    }
    let t = t.trim_start_matches("./").trim_matches('/');
    if t.is_empty() {
        return None;
    }
    // External URLs and mail links are not graph edges inside the vault.
    if t.contains("://") || t.contains('@') {
        return None;
    }
    let lower = t.to_lowercase();
    let stripped = lower.strip_suffix(".md").unwrap_or(&lower);
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_string())
}

/// Extract `[[wikilink]]` targets from a body of text.
///
/// Delegated to `pulldown-cmark` with [`Options::ENABLE_WIKILINKS`], so the
/// extraction matches what a real Markdown renderer considers a link: the
/// `[[target]]` and `![[target]]` forms arrive as `LinkType::WikiLink` `Link`
/// and `Image` starts, and wikilink-shaped strings inside inline code or fenced
/// code blocks are not parsed as links and therefore never recorded. The hand
/// bracket scan this replaced could not tell code from prose and silently
/// credited fenced examples.
pub fn extract_wikilinks(text: &str) -> Vec<String> {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for ev in Parser::new_ext(text, Options::ENABLE_WIKILINKS) {
        let dest = match &ev {
            Event::Start(Tag::Link {
                link_type: LinkType::WikiLink { .. },
                dest_url,
                ..
            })
            | Event::Start(Tag::Image {
                link_type: LinkType::WikiLink { .. },
                dest_url,
                ..
            }) => dest_url.as_ref(),
            _ => continue,
        };
        if let Some(t) = normalize_target(dest) {
            if seen.insert(t.clone()) {
                out.push(t);
            }
        }
    }
    out
}

/// The `sources:` values a document declares in its frontmatter.
///
/// Flattened mappings lose item boundaries. Prefer an explicit resource or path
/// over sibling attributes like `kind`. Keep plain lists and fall back to the
/// original dotted keys for collections using other source mappings.
pub fn source_targets(meta_json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(meta_json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(extra) = v.get("extra").and_then(|e| e.as_array()) else {
        return out;
    };
    let pairs = extra.iter().filter_map(|pair| {
        let [key, val] = pair.as_array()?.as_slice() else { return None };
        Some((key.as_str()?, val.as_str()?))
    });
    let is_target = |key: &str| matches!(key, "sources.resource" | "sources.path");
    let explicit = pairs.clone().any(|(key, _)| is_target(key));
    for (key, val) in pairs {
        let structured = is_target(key);
        let mapped = if explicit { structured } else { key.starts_with("sources.") };
        if key != "sources" && !mapped {
            continue;
        }
        // YAML lists already repeat the key. A path or resource is one target,
        // even when the filename contains a comma. Keep legacy comma lists.
        for part in val.split(|c| c == ',' && !structured) {
            if let Some(t) = normalize_target(part) {
                if seen.insert(t.clone()) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// Resolve a normalized link target against the collection's document paths.
///
/// Two spellings resolve, in this order: the full path without `.md`
/// (`concepts/现金流`), then the bare filename stem (`现金流`) when it is
/// unambiguous. An ambiguous stem resolves to nothing — picking one of two files
/// with the same name would credit the wrong document, and a wrong 5% bonus is
/// worse than a missing one.
fn build_resolver(paths: &[String]) -> HashMap<String, Option<String>> {
    let mut by_full: HashMap<String, Option<String>> = HashMap::new();
    let mut by_stem: HashMap<String, Option<String>> = HashMap::new();
    for p in paths {
        let lower = p.to_lowercase();
        let full = lower.strip_suffix(".md").unwrap_or(&lower).to_string();
        by_full.insert(full.clone(), Some(p.clone()));
        if let Some(stem) = full.rsplit('/').next() {
            by_stem
                .entry(stem.to_string())
                .and_modify(|slot| *slot = None) // collision: unresolvable
                .or_insert_with(|| Some(p.clone()));
        }
    }
    // Exact full paths always take precedence over bare stems (e.g. a root
    // `index.md` must not be shadowed when `sub/index.md` also exists).
    for (k, v) in by_stem {
        by_full.entry(k).or_insert(v);
    }
    by_full
}

/// Extract every raw link target a document declares.
///
/// Wikilinks from the body plus `sources:` from the frontmatter, normalized and
/// de-duplicated, still unresolved.
pub fn targets_of(text: &str, meta_json: &str) -> Vec<String> {
    let mut out = extract_wikilinks(text);
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    for t in source_targets(meta_json) {
        if seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out
}

/// Replace one document's raw targets from an already-extracted wikilink list.
/// Called inside the writer's transaction.
///
/// The caller has the parsed body in hand, so it extracts wikilinks itself and
/// passes them here; `source_targets` from the frontmatter is merged in. This
/// avoids re-scanning the reassembled chunk text and keeps the code-fence
/// handling in one place ([`extract_wikilinks`]). The `links`/`link_targets`
/// DDL is no longer run here — it lives in `schema::init_schema`.
pub(crate) fn write_document_targets_with_wikilinks(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    wikilinks: &[String],
    meta_json: &str,
) -> Result<usize> {
    let mut targets: Vec<String> = Vec::with_capacity(wikilinks.len());
    let mut seen: HashSet<String> = HashSet::new();
    for t in wikilinks {
        if seen.insert(t.clone()) {
            targets.push(t.clone());
        }
    }
    for t in source_targets(meta_json) {
        if seen.insert(t.clone()) {
            targets.push(t);
        }
    }
    tx.prepare_cached("DELETE FROM link_targets WHERE src_path = ?1")?.execute([path])?;
    {
        let mut stmt =
            tx.prepare_cached("INSERT INTO link_targets(src_path, target) VALUES(?1, ?2)")?;
        for t in &targets {
            stmt.execute(rusqlite::params![path, t])?;
        }
    }
    Ok(targets.len())
}

/// Replace one document's raw targets from a body of text. Called inside the
/// writer's transaction.
pub fn write_document_targets(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    text: &str,
    meta_json: &str,
) -> Result<usize> {
    let wikilinks = extract_wikilinks(text);
    write_document_targets_with_wikilinks(tx, path, &wikilinks, meta_json)
}

/// Populate `link_targets` when an index predates [`LINKS_REV`].
///
/// Thin wrapper: the caller that has a vault root passes it so extraction can
/// read each document's real source (a body with intact code fences). Without a
/// vault root the backfill falls back to the stored chunk text.
pub fn backfill_targets_if_needed(conn: &Connection) -> Result<usize> {
    backfill_targets_if_needed_from_vault(conn, None)
}

/// Populate `link_targets` from each active document, when an index predates
/// [`LINKS_REV`].
///
/// When `vault_root` is given and `root/path` reads back, the document's real
/// body is re-parsed ([`crate::parse::body_of_raw`]) so wikilinks are extracted
/// with correct code-fence handling — the stored `chunks` text is reassembled
/// from cut windows and cannot reconstruct a fenced block, which would leak
/// fake `[[links]]` out of code samples. `source_targets` still come from the
/// first chunk's `meta_json`, since the parser already flattened the
/// frontmatter into it. Without a source file (pure-DB tests, a moved/deleted
/// file) the document's chunk text is scanned instead.
///
/// Streams one document at a time so memory stays O(1 document) on a
/// 200k-chunk collection, and touches zero vectors or FTS rows: no re-embed.
/// Returns how many documents were scanned.
pub(crate) fn backfill_targets_if_needed_from_vault(
    conn: &Connection,
    vault_root: Option<&std::path::Path>,
) -> Result<usize> {
    if matches!(
        crate::schema::get_meta(conn, LINKS_META).as_deref(),
        Some(LINKS_REV) | Some(LINKS_DIRTY)
    ) {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;

    let mut docs = 0usize;
    {
        let mut read = tx.prepare(BACKFILL_SCAN_SQL)?;
        let mut cur_path: Option<String> = None;
        // `(seq, meta_json)` of the lowest-`seq` chunk seen for the current
        // document. Picking by `seq` rather than by arrival order keeps the
        // frontmatter source of truth stable: the scan is ordered by `path`
        // only, so the first row of a document is not guaranteed to be its
        // first chunk.
        let mut cur_meta: Option<(i64, String)> = None;

        // Reassemble one document's stored chunk text, in `seq` order.
        //
        // Only reached when the source file cannot be read back: the scan is
        // ordered by `path` alone, so the chunk bodies are not held in memory
        // while streaming. This is one indexed lookup on the document's own
        // path, so it costs the fallback case and nothing else.
        let fallback_text = |path: &str| -> Result<String> {
            // Cached: a vault with moved/deleted files takes this path once per
            // missing document, and the SQL text never changes.
            let mut stmt = tx.prepare_cached("SELECT text FROM chunks WHERE path = ?1 ORDER BY seq")?;
            let rows = stmt.query_map([path], |r| r.get::<_, String>(0))?;
            let mut joined = String::new();
            for row in rows {
                joined.push_str(&row?);
                joined.push('\n');
            }
            Ok(joined)
        };

        // Replace only the paths this scan can reconstruct. A frontmatter-only
        // note can have `sources` targets but no chunk to carry its metadata.
        let finish = |path: &str, meta: &Option<(i64, String)>| -> Result<()> {
            let body = vault_root
                .and_then(|root| {
                    let abs = root.join(path);
                    crate::writer::read_doc_bounded(&abs, crate::writer::MAX_DOC_BYTES).ok()
                })
                .map(|(raw, _stamp)| crate::parse::body_of_raw(&raw).to_string());
            let text = match body {
                Some(body) => body,
                None => fallback_text(path)?,
            };
            let meta_json = meta.as_ref().map_or("{}", |(_, json)| json.as_str());
            write_document_targets(&tx, path, &text, meta_json)?;
            Ok(())
        };

        let rows = read.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (path, seq, meta_json) = row?;
            if cur_path.as_deref() != Some(path.as_str()) {
                if let Some(prev) = cur_path.take() {
                    finish(&prev, &cur_meta)?;
                }
                cur_path = Some(path);
                cur_meta = None;
                docs += 1;
            }
            if cur_meta.as_ref().is_none_or(|(best, _)| seq < *best) {
                cur_meta = Some((seq, meta_json));
            }
        }
        if let Some(prev) = cur_path {
            finish(&prev, &cur_meta)?;
        }
    }
    tx.commit()?;
    Ok(docs)
}

/// Resolve every raw target against the active document set and rewrite `links`.
///
/// One pass over `link_targets` joined in Rust against the path map, so the cost
/// is proportional to the number of edges, not to documents × edges. Idempotent,
/// deduplicated per `(src, dst)` pair, wrapped in one transaction, and the
/// `links_rev` meta key is written last so an interrupted run redoes it.
pub fn rebuild_links(conn: &Connection) -> Result<usize> {
    let mut paths: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT DISTINCT path FROM docs WHERE active = 1")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            paths.push(r?);
        }
    }
    let resolver = build_resolver(&paths);
    let active: std::collections::HashSet<&str> =
        paths.iter().map(|p| p.as_str()).collect();

    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT src_path, target FROM link_targets")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (src, target) = row?;
            if !active.contains(src.as_str()) {
                continue;
            }
            let Some(Some(dst)) = resolver.get(&target) else { continue };
            if dst != &src && seen.insert((src.clone(), dst.clone())) {
                edges.push((src, dst.clone()));
            }
        }
    }

    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM links", [])?;
    {
        let mut stmt = tx.prepare("INSERT INTO links(src_path, dst_path) VALUES(?1, ?2)")?;
        for (src, dst) in &edges {
            stmt.execute(rusqlite::params![src, dst])?;
        }
    }
    crate::schema::upsert_meta(&tx, LINKS_META, LINKS_REV)?;
    tx.commit()?;
    Ok(edges.len())
}

/// Number of resolved edges currently stored in `links` (0 when absent).
pub fn count_links(conn: &Connection) -> usize {
    conn.query_row("SELECT COUNT(*) FROM links", [], |r| r.get::<_, i64>(0))
        .map(|n| n.max(0) as usize)
        .unwrap_or(0)
}

/// In-degree per document path, for boosting.
///
/// Returns an empty map when the table does not exist yet: an index built before
/// this feature simply gets no boost, which is the correct answer — there is no
/// graph in it to read.
pub fn indegrees(conn: &Connection) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT dst_path, COUNT(*) FROM links GROUP BY dst_path")
    else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
        return out;
    };
    for row in rows.flatten() {
        out.insert(row.0, row.1.max(0) as u32);
    }
    out
}

/// In-degree for a bounded set of candidate paths, using `idx_links_dst`.
///
/// Search only needs degrees for the ~10–80 distinct files returned by the
/// candidate arms; looking up each via the index avoids scanning and grouping
/// the entire `links` table on every query.
pub fn indegrees_for<'a, I>(conn: &Connection, paths: I) -> HashMap<String, u32>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = HashMap::new();
    if conn.query_row("SELECT 1 FROM links LIMIT 1", [], |_| Ok(())).is_err() {
        return out;
    }
    let Ok(mut stmt) = conn.prepare("SELECT COUNT(*) FROM links WHERE dst_path = ?1") else {
        return out;
    };
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path) {
            continue;
        }
        if let Ok(n) = stmt.query_row([path], |r| r.get::<_, i64>(0)) {
            if n > 0 {
                out.insert(path.to_string(), n as u32);
            }
        }
    }
    out
}

/// The bonus a document earns for being pointed at.
///
/// `ln(1+deg)/ln(1+50)` in `[0, 1]`, scaled to [`MAX_BOOST`]. The log curve is
/// what stops a note with 400 inbound links from dwarfing one with 40: the
/// difference between "hub" and "load-bearing hub" is not 10×.
pub fn boost(degree: u32) -> f32 {
    if degree == 0 {
        return 0.0;
    }
    let scaled = ((1.0 + degree as f32).ln()) / ((1.0 + SATURATION_DEGREE).ln());
    (scaled * MAX_BOOST).clamp(0.0, MAX_BOOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_links_skip_candidate_lookups() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        let paths = ["a.md", "b.md"].into_iter().inspect(|_| panic!("unexpected lookup"));
        assert!(indegrees_for(&conn, paths).is_empty());
    }

    #[test]
    fn wikilinks_are_extracted_in_all_the_spellings_notes_use() {
        let body = "见 [[concepts/现金流]] 与 [[现金流定义|定义]]，以及 [[x#小节]]。";
        let got = extract_wikilinks(body);
        assert_eq!(
            got,
            ["concepts/现金流", "现金流定义", "x"],
            "display text and anchors are stripped: {got:?}"
        );
    }

    #[test]
    fn a_markdown_extension_and_leading_dot_slash_normalize_away() {
        assert_eq!(extract_wikilinks("[[./a/b.md]]"), ["a/b"]);
    }

    #[test]
    fn external_links_are_not_graph_edges() {
        let got = extract_wikilinks("[[https://example.com/x]] [[a]]");
        assert_eq!(got, ["a"], "a URL is not a note: {got:?}");
    }

    #[test]
    fn an_unterminated_double_bracket_does_not_swallow_the_next_real_link() {
        // `[[ never closed … [[ok]]` used to record the whole span as one
        // target, crediting the wrong file. The real link is still found.
        let got = extract_wikilinks("before [[ never closed and then [[ok]]");
        assert_eq!(got, ["ok"], "the unterminated opener is skipped, not merged");
        let got = extract_wikilinks("[[ok]] then [[ never closed");
        assert_eq!(got, ["ok"]);
    }

    #[test]
    fn duplicates_are_collapsed() {
        assert_eq!(extract_wikilinks("[[a]] [[a]] [[A]]"), ["a"]);
    }

    #[test]
    fn frontmatter_sources_are_read_from_the_flattened_extra_list() {
        let meta = r#"{"extra":[["sources.resource","source_doc_1"],["status","stable"]]}"#;
        assert_eq!(source_targets(meta), ["source_doc_1"]);
        let meta = r#"{"extra":[["sources","a, b"]]}"#;
        assert_eq!(source_targets(meta), ["a", "b"]);
        let meta = r#"{"extra":[["sources","a"],["sources.kind","msg"],["sources.resource","b"],["sources.title","note"]]}"#;
        assert_eq!(source_targets(meta), ["a", "b"]);
        let meta = r#"{"extra":[["sources.path","a.md"],["sources.path","b.md"]]}"#;
        assert_eq!(source_targets(meta), ["a", "b"]);
        let meta = r#"{"extra":[["sources.resource","a"],["sources.path","b.md"],["sources.kind","msg"]]}"#;
        assert_eq!(source_targets(meta), ["a", "b"]);
        assert_eq!(source_targets(r#"{"extra":[["sources.book","legacy"]]}"#), ["legacy"]);
        assert!(source_targets("{}").is_empty());
        assert!(source_targets("not json").is_empty());
    }

    #[test]
    fn structured_sources_keep_commas_in_the_target_name() {
        let raw = "---\nsources:\n  - path: a,b.md\n  - resource: c,d.md\n  - path: e.md\n  - f, g\n  - h\n---\n";
        let doc = crate::parse::parse_document("note.md", raw, 0, 0);
        let meta = serde_json::to_string(&doc.frontmatter).unwrap();
        assert_eq!(source_targets(&meta), ["a,b", "c,d", "e", "f", "g", "h"]);
    }

    #[test]
    fn an_ambiguous_stem_resolves_to_nothing() {
        let paths = vec!["a/index.md".to_string(), "b/index.md".to_string(), "c/only.md".to_string()];
        let r = build_resolver(&paths);
        assert_eq!(r.get("index"), Some(&None), "two files, so the stem is unusable");
        assert_eq!(r.get("c/only"), Some(&Some("c/only.md".to_string())));
        assert_eq!(r.get("only"), Some(&Some("c/only.md".to_string())));
    }

    #[test]
    fn exact_root_path_beats_an_ambiguous_stem_and_uppercase_md_resolves() {
        let paths = vec![
            "index.md".to_string(),
            "sub/index.md".to_string(),
            "NOTES.MD".to_string(),
        ];
        let r = build_resolver(&paths);
        assert_eq!(
            r.get("index"),
            Some(&Some("index.md".to_string())),
            "exact full path at root must not be shadowed by stem collision"
        );
        assert_eq!(r.get("sub/index"), Some(&Some("sub/index.md".to_string())));
        assert_eq!(r.get("notes"), Some(&Some("NOTES.MD".to_string())));
        assert_eq!(extract_wikilinks("[[NOTES.MD]] [[index.MD]]"), ["notes", "index"]);
    }

    #[test]
    fn the_boost_is_bounded_and_log_damped() {
        assert_eq!(boost(0), 0.0);
        let one = boost(1);
        let ten = boost(10);
        let fifty = boost(50);
        let huge = boost(100_000);
        assert!(one > 0.0 && one < ten && ten < fifty);
        assert!(huge <= MAX_BOOST, "the cap is structural: {huge}");
        assert!(fifty >= MAX_BOOST * 0.95, "saturation is reached at 50: {fifty}");
        // Ten times the in-degree must be far less than ten times the bonus.
        assert!(ten < one * 10.0);
    }

    fn fixture() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE chunks(path TEXT, seq INTEGER, text TEXT, meta_json TEXT);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        conn
    }

    fn add_doc(conn: &rusqlite::Connection, path: &str, active: i64) {
        conn.execute("INSERT INTO docs VALUES(?1, ?2)", rusqlite::params![path, active]).unwrap();
    }

    fn add_targets(conn: &rusqlite::Connection, src: &str, targets: &[&str]) {
        for t in targets {
            conn.execute(
                "INSERT INTO link_targets VALUES(?1, ?2)",
                rusqlite::params![src, t],
            )
            .unwrap();
        }
    }

    #[test]
    fn a_document_never_links_to_itself() {
        let conn = fixture();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        add_targets(&conn, "a.md", &["a", "b"]);
        assert_eq!(rebuild_links(&conn).unwrap(), 1, "only the edge to b survives");
        let deps = indegrees(&conn);
        assert_eq!(deps.get("b.md"), Some(&1));
        assert_eq!(deps.get("a.md"), None);
    }

    #[test]
    fn rebuild_is_idempotent_and_records_the_revision() {
        let conn = fixture();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        add_targets(&conn, "a.md", &["b"]);
        assert_eq!(rebuild_links(&conn).unwrap(), 1);
        assert_eq!(rebuild_links(&conn).unwrap(), 1, "a second run must not double the edges");
        assert_eq!(crate::schema::get_meta(&conn, LINKS_META).as_deref(), Some(LINKS_REV));
    }

    #[test]
    fn an_index_without_the_table_reports_no_degrees_instead_of_failing() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(indegrees(&conn).is_empty());
    }

    #[test]
    fn soft_deleted_documents_are_not_link_targets_and_do_not_emit_edges() {
        let conn = fixture();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "gone.md", 0);
        add_targets(&conn, "a.md", &["gone"]);
        add_targets(&conn, "gone.md", &["a"]);
        assert_eq!(rebuild_links(&conn).unwrap(), 0, "a retired note earns and emits no edges");
    }

    #[test]
    fn a_target_is_resolved_through_the_two_spellings_a_note_uses() {
        let conn = fixture();
        add_doc(&conn, "concepts/现金流.md", 1);
        add_doc(&conn, "concepts/other.md", 1);
        add_targets(&conn, "concepts/other.md", &["concepts/现金流", "现金流"]);
        assert_eq!(rebuild_links(&conn).unwrap(), 1, "both spellings are one edge");
        assert_eq!(indegrees(&conn).get("concepts/现金流.md"), Some(&1));
    }

    #[test]
    fn targets_of_merges_body_wikilinks_and_frontmatter_sources() {
        let meta = r#"{"extra":[["sources","a, b"]]}"#;
        assert_eq!(targets_of("see [[c]] and [[a]]", meta), ["c", "a", "b"]);
    }

    #[test]
    fn backfill_populates_targets_from_existing_chunks_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE chunks(path TEXT, seq INTEGER, text TEXT, meta_json TEXT);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        // The link tables themselves are normally created by `schema::init_schema`,
        // so a bare test database has to add them explicitly.
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        conn.execute("INSERT INTO chunks VALUES('a.md', 0, 'see [[b]]', '{}')", []).unwrap();
        conn.execute("INSERT INTO chunks VALUES('a.md', 1, 'and [[b]] again', '{}')", []).unwrap();
        let scanned = backfill_targets_if_needed(&conn).unwrap();
        assert_eq!(scanned, 1);
        assert_eq!(rebuild_links(&conn).unwrap(), 1);
        assert_eq!(indegrees(&conn).get("b.md"), Some(&1));
        assert_eq!(count_links(&conn), 1);
        // Once `links_rev` is stamped, backfill is a no-op.
        assert_eq!(backfill_targets_if_needed(&conn).unwrap(), 0);
        // `LINKS_DIRTY` skips the chunk scan too, while still letting rebuild_links run.
        crate::schema::upsert_meta(&conn, LINKS_META, LINKS_DIRTY).unwrap();
        assert_eq!(backfill_targets_if_needed(&conn).unwrap(), 0);
        assert_eq!(rebuild_links(&conn).unwrap(), 1);
        assert_eq!(crate::schema::get_meta(&conn, LINKS_META).as_deref(), Some(LINKS_REV));
        // Point lookup returns only the requested paths with non-zero degree.
        let subset = indegrees_for(&conn, ["a.md", "b.md", "b.md"]);
        assert_eq!(subset.get("b.md"), Some(&1));
        assert!(!subset.contains_key("a.md"));
    }

    #[test]
    fn wikilinks_body_embed_anchor_and_alias_are_all_extracted() {
        let body = "see [[body]] and ![[embed]] and [[a#h|alias]]";
        assert_eq!(
            extract_wikilinks(body),
            ["body", "embed", "a"],
            "plain, embedded, and anchored/aliased forms are all edges"
        );
    }

    #[test]
    fn inline_code_and_fenced_code_fake_wikilinks_are_ignored() {
        // Inline code span: the `[[...]]` inside backticks is literal text.
        assert_eq!(extract_wikilinks("a `[[inline_code]]` b"), Vec::<String>::new());
        // Fenced code block: wikilink-shaped text inside is not a link.
        let fenced = "```\n[[fenced]]\n```\n\nthen [[real]]";
        assert_eq!(extract_wikilinks(fenced), ["real"]);
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("keen-backlink-{}-{}", name, std::process::id()))
    }

    #[test]
    fn backfill_from_vault_reads_the_source_and_ignores_fenced_fakes() {
        let root = tmp("vault");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // a.md links to b (real) but also carries a fenced fake link.
        std::fs::write(
            root.join("a.md"),
            "---\ntitle: A\n---\nsee [[b]]\n\n```\n[[fenced_fake]]\n```\n",
        )
        .unwrap();
        std::fs::write(root.join("b.md"), "target").unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE chunks(path TEXT, seq INTEGER, text TEXT, meta_json TEXT);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        // Chunk text is reassembled windows; the source file above is the truth.
        conn.execute(
            "INSERT INTO chunks VALUES('a.md', 0, 'see [[b]]\\n\\n```\\n[[fenced_fake]]\\n```', '{}')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO chunks VALUES('b.md', 0, 'target', '{}')", []).unwrap();

        let scanned = backfill_targets_if_needed_from_vault(&conn, Some(&root)).unwrap();
        assert_eq!(scanned, 2);
        assert_eq!(rebuild_links(&conn).unwrap(), 1, "only a -> b resolves");
        // The fenced fake never became a raw target.
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM link_targets WHERE target = 'fenced_fake'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "a code-fence fake link must not become an edge");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_old_index_without_links_tables_stays_safe_and_unwritten() {
        let p = tmp("old.sqlite");
        let _ = std::fs::remove_file(&p);
        // Build a real index, then strip the link tables to mimic an old one.
        {
            let c = crate::schema::open_rw(&p, 8, "int8").unwrap();
            c.execute_batch("DROP TABLE links; DROP TABLE link_targets;").unwrap();
            let present: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('links','link_targets')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(present, 0);
        }
        let ro = crate::schema::open_ro(&p).unwrap();
        // Safe reads: empty degrees, zero edges — no error, no table materialised.
        assert!(indegrees(&ro).is_empty());
        assert_eq!(count_links(&ro), 0);
        let present: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('links','link_targets')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(present, 0, "read-only open must never create the link tables");
        drop(ro);
        let _ = std::fs::remove_file(&p);
    }

    /// The backfill scan must stream through `idx_chunks_path`, not sort.
    ///
    /// The previous `ORDER BY c.path, c.seq` already used the path index for the
    /// leading term but then sorted each document's rows: SQLite reports that as
    /// `USE TEMP B-TREE FOR LAST TERM OF ORDER BY (seq)`. Dropping `seq` from the
    /// ORDER BY must remove that temporary B-tree entirely.
    #[test]
    fn backfill_scan_plan_has_no_temp_btree() {
        let p = tmp("backfill-plan.sqlite");
        let _ = std::fs::remove_file(&p);
        {
            let c = crate::schema::open_rw(&p, 8, "int8").unwrap();
            c.execute(
                "INSERT INTO docs(path, title, doc_hash, mtime, size, active, indexed_at)
                 VALUES('a.md', NULL, 'h', 0, 0, 1, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            for seq in 0..3 {
                c.execute(
                    "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading,
                                        meta_json, text, text_hash)
                     VALUES(?1, 'a.md', ?2, ?2, ?2, NULL, '{}', 'body', 'th')",
                    rusqlite::params![format!("a#{seq}"), seq],
                )
                .unwrap();
            }
            // A real planner decision, not a synthetic one: this is the schema
            // the production path actually opens.
            let plan: Vec<String> = {
                let mut stmt =
                    c.prepare(&format!("EXPLAIN QUERY PLAN {BACKFILL_SCAN_SQL}")).unwrap();
                let rows = stmt.query_map([], |r| r.get::<_, String>(3)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            };
            let joined = plan.join(" | ");
            assert!(
                !joined.contains("TEMP B-TREE"),
                "the scan must not sort: {joined}"
            );
            assert!(
                joined.contains("idx_chunks_path"),
                "the scan must stream through the path index: {joined}"
            );
        }
        let _ = std::fs::remove_file(&p);
    }

    /// Out-of-order `seq` across chunks: the fallback reassembly must sort.
    ///
    /// The rows arrive ordered by `path` only, so a document's chunks can show up
    /// in any order. If the fallback concatenated them as they arrived, a fence
    /// split across two chunks would be reassembled inverted and its
    /// `[[fenced_fake]]` would leak out as a real edge.
    #[test]
    fn out_of_order_seq_reassembles_the_fence_and_drops_the_fake_link() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE chunks(path TEXT, seq INTEGER, text TEXT, meta_json TEXT);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        add_doc(&conn, "fenced_fake.md", 1);
        // Inserted highest-seq first, so arrival order is the reverse of `seq`.
        conn.execute(
            "INSERT INTO chunks VALUES('a.md', 1, '\n```\nafter [[b]]', '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks VALUES('a.md', 0, 'before\n```\n[[fenced_fake]]', '{}')",
            [],
        )
        .unwrap();

        let scanned = backfill_targets_if_needed(&conn).unwrap();
        assert_eq!(scanned, 1);
        let targets: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT target FROM link_targets WHERE src_path = 'a.md' ORDER BY target")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert!(
            targets.contains(&"b".to_string()),
            "the real link outside the fence must survive: {targets:?}"
        );
        assert!(
            !targets.contains(&"fenced_fake".to_string()),
            "chunks joined in `seq` order keep the fence intact: {targets:?}"
        );
    }

    /// Out-of-order `seq`: the document's metadata comes from its first chunk.
    ///
    /// `chunks.meta_json` carries the flattened frontmatter only on `seq = 0`.
    /// With rows ordered by `path` alone, "the first row" is not "the first
    /// chunk", so the source must be chosen by lowest `seq`.
    #[test]
    fn out_of_order_seq_takes_metadata_from_the_first_chunk() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE chunks(path TEXT, seq INTEGER, text TEXT, meta_json TEXT);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "from_first.md", 1);
        add_doc(&conn, "from_later.md", 1);
        // seq 1 arrives first and carries the wrong frontmatter.
        conn.execute(
            r#"INSERT INTO chunks VALUES('a.md', 1, 'later body', '{"extra":[["sources","from_later"]]}')"#,
            [],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO chunks VALUES('a.md', 0, 'first body', '{"extra":[["sources","from_first"]]}')"#,
            [],
        )
        .unwrap();

        assert_eq!(backfill_targets_if_needed(&conn).unwrap(), 1);
        let targets: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT target FROM link_targets WHERE src_path = 'a.md' ORDER BY target")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert!(
            targets.contains(&"from_first".to_string()),
            "the first chunk owns the frontmatter: {targets:?}"
        );
        assert!(
            !targets.contains(&"from_later".to_string()),
            "a later chunk's metadata must not win by arrival order: {targets:?}"
        );
    }
}
