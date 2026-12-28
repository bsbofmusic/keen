//! Document-to-document links, for a bounded in-degree boost.
//!
//! The writer records body wikilinks and frontmatter `sources` in the same
//! transaction as the document. Resolving those targets against active paths
//! needs only the collection database. Search uses the resulting in-degree as
//! a small bonus capped by [`MAX_BOOST`].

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

/// Value stored in [`LINKS_META`] after successful link resolution.
pub const LINKS_REV: &str = "2";
/// Pending resolution survives a failed rebuild and is retried on the next run.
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
    CREATE TABLE link_targets (
        src_path TEXT NOT NULL,
        target TEXT NOT NULL
    );
    CREATE INDEX idx_link_targets_src ON link_targets(src_path);
    CREATE TABLE links (
        src_path TEXT NOT NULL,
        dst_path TEXT NOT NULL
    );
    CREATE INDEX idx_links_dst ON links(dst_path);
";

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
/// Delegated to `pulldown-cmark` with [`pulldown_cmark::Options::ENABLE_WIKILINKS`], so the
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
        let [key, val] = pair.as_array()?.as_slice() else {
            return None;
        };
        Some((key.as_str()?, val.as_str()?))
    });
    let is_target = |key: &str| matches!(key, "sources.resource" | "sources.path");
    let explicit = pairs.clone().any(|(key, _)| is_target(key));
    for (key, val) in pairs {
        let structured = is_target(key);
        let mapped = if explicit {
            structured
        } else {
            key.starts_with("sources.")
        };
        if key != "sources" && !mapped {
            continue;
        }
        // Plain lists may use commas. A path or resource is a single target
        // even when the filename contains a comma.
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

/// Merge parsed wikilinks with frontmatter sources and replace the targets in
/// the writer's document transaction.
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
    tx.prepare_cached("DELETE FROM link_targets WHERE src_path = ?1")?
        .execute([path])?;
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
    let active: HashSet<&str> = paths.iter().map(String::as_str).collect();

    let mut seen = HashSet::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT src_path, target FROM link_targets")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (src, target) = row?;
            if !active.contains(src.as_str()) {
                continue;
            }
            let Some(Some(dst)) = resolver.get(&target) else {
                continue;
            };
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

/// Number of resolved edges currently stored in `links`.
pub fn count_links(conn: &Connection) -> Result<usize> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM links", [], |r| r.get(0))?;
    Ok(usize::try_from(count)?)
}

/// In-degree per document path, for boosting.
pub fn indegrees(conn: &Connection) -> Result<HashMap<String, u32>> {
    let mut stmt = conn.prepare("SELECT dst_path, COUNT(*) FROM links GROUP BY dst_path")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// In-degree for a bounded set of candidate paths, using `idx_links_dst`.
///
/// Search only needs degrees for the ~10–80 distinct files returned by the
/// candidate arms; looking up each via the index avoids scanning and grouping
/// the entire `links` table on every query.
pub fn indegrees_for<'a, I>(conn: &Connection, paths: I) -> Result<HashMap<String, u32>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = HashMap::new();
    if !conn.prepare("SELECT 1 FROM links LIMIT 1")?.exists([])? {
        return Ok(out);
    }
    let mut stmt = conn.prepare("SELECT COUNT(*) FROM links WHERE dst_path = ?1")?;
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path) {
            continue;
        }
        let n: u32 = stmt.query_row([path], |r| r.get(0))?;
        if n > 0 {
            out.insert(path.to_string(), n);
        }
    }
    Ok(out)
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
        let paths = ["a.md", "b.md"]
            .into_iter()
            .inspect(|_| panic!("unexpected lookup"));
        assert!(indegrees_for(&conn, paths).unwrap().is_empty());
        assert!(indegrees(&conn).unwrap().is_empty());
        assert_eq!(count_links(&conn).unwrap(), 0);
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
        assert_eq!(
            got,
            ["ok"],
            "the unterminated opener is skipped, not merged"
        );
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
        assert_eq!(
            source_targets(r#"{"extra":[["sources.book","reading"]]}"#),
            ["reading"]
        );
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
        let paths = vec![
            "a/index.md".to_string(),
            "b/index.md".to_string(),
            "c/only.md".to_string(),
        ];
        let r = build_resolver(&paths);
        assert_eq!(
            r.get("index"),
            Some(&None),
            "two files, so the stem is unusable"
        );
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
        assert_eq!(
            extract_wikilinks("[[NOTES.MD]] [[index.MD]]"),
            ["notes", "index"]
        );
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
        assert!(
            fifty >= MAX_BOOST * 0.95,
            "saturation is reached at 50: {fifty}"
        );
        // Ten times the in-degree must be far less than ten times the bonus.
        assert!(ten < one * 10.0);
    }

    fn fixture() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE docs(path TEXT, active INTEGER);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(LINKS_SCHEMA).unwrap();
        conn
    }

    fn add_doc(conn: &rusqlite::Connection, path: &str, active: i64) {
        conn.execute(
            "INSERT INTO docs VALUES(?1, ?2)",
            rusqlite::params![path, active],
        )
        .unwrap();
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
        assert_eq!(
            rebuild_links(&conn).unwrap(),
            1,
            "only the edge to b survives"
        );
        let deps = indegrees(&conn).unwrap();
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
        assert_eq!(
            rebuild_links(&conn).unwrap(),
            1,
            "a second run must not double the edges"
        );
        assert_eq!(
            crate::schema::get_meta(&conn, LINKS_META).as_deref(),
            Some(LINKS_REV)
        );
    }

    #[test]
    fn link_query_errors_reach_the_caller() {
        let conn = fixture();
        conn.execute_batch("INSERT INTO links VALUES ('a.md', 'b.md'), ('b.md', x'80')")
            .unwrap();
        assert!(
            indegrees(&conn).is_err(),
            "a bad row must not produce a partial graph"
        );
        conn.execute_batch("DROP TABLE links").unwrap();
        assert!(indegrees(&conn).is_err());
        assert!(indegrees_for(&conn, ["a.md"]).is_err());
        assert!(count_links(&conn).is_err());
    }

    #[test]
    fn soft_deleted_documents_are_not_link_targets_and_do_not_emit_edges() {
        let conn = fixture();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "gone.md", 0);
        add_targets(&conn, "a.md", &["gone"]);
        add_targets(&conn, "gone.md", &["a"]);
        assert_eq!(
            rebuild_links(&conn).unwrap(),
            0,
            "a retired note earns and emits no edges"
        );
    }

    #[test]
    fn a_target_is_resolved_through_the_two_spellings_a_note_uses() {
        let conn = fixture();
        add_doc(&conn, "concepts/现金流.md", 1);
        add_doc(&conn, "concepts/other.md", 1);
        add_targets(&conn, "concepts/other.md", &["concepts/现金流", "现金流"]);
        assert_eq!(
            rebuild_links(&conn).unwrap(),
            1,
            "both spellings are one edge"
        );
        assert_eq!(
            indegrees(&conn).unwrap().get("concepts/现金流.md"),
            Some(&1)
        );
    }

    #[test]
    fn targets_of_merges_body_wikilinks_and_frontmatter_sources() {
        let meta = r#"{"extra":[["sources","a, b"]]}"#;
        assert_eq!(targets_of("see [[c]] and [[a]]", meta), ["c", "a", "b"]);
    }

    #[test]
    fn dirty_targets_resolve_without_reparsing_documents() -> Result<()> {
        let conn = fixture();
        add_doc(&conn, "a.md", 1);
        add_doc(&conn, "b.md", 1);
        let tx = conn.unchecked_transaction()?;
        let meta = r#"{"extra":[["sources","b"]]}"#;
        assert_eq!(
            write_document_targets(&tx, "a.md", "[[b]] `[[code]]`", meta)?,
            1
        );
        crate::schema::upsert_meta(&tx, LINKS_META, LINKS_DIRTY)?;
        tx.commit()?;
        assert_eq!(rebuild_links(&conn)?, 1);
        assert_eq!(count_links(&conn)?, 1);
        assert_eq!(
            crate::schema::get_meta(&conn, LINKS_META).as_deref(),
            Some(LINKS_REV)
        );
        let subset = indegrees_for(&conn, ["a.md", "b.md", "b.md"])?;
        assert_eq!(subset, HashMap::from([("b.md".to_string(), 1)]));
        Ok(())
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
        assert_eq!(
            extract_wikilinks("a `[[inline_code]]` b"),
            Vec::<String>::new()
        );
        // Fenced code block: wikilink-shaped text inside is not a link.
        let fenced = "```\n[[fenced]]\n```\n\nthen [[real]]";
        assert_eq!(extract_wikilinks(fenced), ["real"]);
    }
}
