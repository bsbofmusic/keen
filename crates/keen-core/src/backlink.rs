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
pub const LINKS_REV: &str = "1";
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
    CREATE INDEX IF NOT EXISTS idx_links_src ON links(src_path);
";

/// Normalize a link target into the comparable form used for `dst_path`.
///
/// `[[concepts/现金流]]`, `[[现金流]]`, `[[现金流|别名]]`, `[[现金流#小节]]` and
/// `concepts/现金流.md` all have to end up comparable to a docs path, because
/// hand-written notes use all of them for the same target.
fn normalize_target(raw: &str) -> Option<String> {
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
/// A single linear scan: `[[` opens, `]]` closes, and an unterminated `[[` is
/// skipped rather than consuming the rest of the document. Markdown code fences
/// are not special-cased — a wikilink-shaped string inside a fenced example is
/// still a plausible edge, and the cost of a rare false edge is one 5% bonus
/// spread over a saturated log curve, while the cost of a fence-tracking bug is
/// silently missing every link in a note.
pub fn extract_wikilinks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(rel) = text[i + 2..].find("]]") {
                let inner = &text[i + 2..i + 2 + rel];
                // A wikilink never spans another `[[` or a newline. Without
                // this check an unterminated `[[` swallows the next real link
                // on the page (`[[ broken … [[ok]]` would record the whole
                // span as one target), which silently credits the wrong file.
                if inner.contains("[[") || inner.contains('\n') {
                    i += 2;
                    continue;
                }
                if let Some(t) = normalize_target(inner) {
                    if seen.insert(t.clone()) {
                        out.push(t);
                    }
                }
                i = i + 2 + rel + 2;
                continue;
            }
            // Unterminated: stop looking rather than looping.
            break;
        }
        let step = utf8_len(bytes[i]);
        i += step;
    }
    out
}

/// The `sources:` values a document declares in its frontmatter.
///
/// The parser flattens nested frontmatter into dotted keys, so a `sources:` list
/// of mappings arrives as `sources.resource = source_doc_1`; both that shape and a
/// plain `sources = "a, b"` are accepted.
pub fn source_targets(meta_json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(meta_json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(extra) = v.get("extra").and_then(|e| e.as_array()) else {
        return out;
    };
    for pair in extra {
        let Some(arr) = pair.as_array() else { continue };
        if arr.len() != 2 {
            continue;
        }
        let (Some(key), Some(val)) = (arr[0].as_str(), arr[1].as_str()) else { continue };
        if key != "sources" && !key.starts_with("sources.") {
            continue;
        }
        for part in val.split(',') {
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

/// Replace one document's raw targets. Called inside the writer's transaction.
pub fn write_document_targets(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    text: &str,
    meta_json: &str,
) -> Result<usize> {
    tx.execute_batch(LINKS_SCHEMA)?;
    let targets = targets_of(text, meta_json);
    tx.execute("DELETE FROM link_targets WHERE src_path = ?1", [path])?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO link_targets(src_path, target) VALUES(?1, ?2)")?;
        for t in &targets {
            stmt.execute(rusqlite::params![path, t])?;
        }
    }
    Ok(targets.len())
}

/// Populate `link_targets` from already-stored `chunks` when an index predates
/// [`LINKS_REV`].
///
/// Streams one document at a time (`ORDER BY c.path`, using `idx_chunks_path`
/// without a temp sort) so memory stays O(1 document) even on a 200k-chunk
/// collection, and touches zero vectors or FTS rows. Returns how many documents
/// were scanned for backfill.
pub fn backfill_targets_if_needed(conn: &Connection) -> Result<usize> {
    if matches!(
        crate::schema::get_meta(conn, LINKS_META).as_deref(),
        Some(LINKS_REV) | Some(LINKS_DIRTY)
    ) {
        return Ok(0);
    }
    conn.execute_batch(LINKS_SCHEMA)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM link_targets", [])?;

    let mut docs = 0usize;
    {
        let mut read = tx.prepare(
            "SELECT c.path, c.text, c.meta_json
               FROM chunks c JOIN docs d ON d.path = c.path
              WHERE d.active = 1
              ORDER BY c.path",
        )?;
        let mut ins = tx.prepare("INSERT INTO link_targets(src_path, target) VALUES(?1, ?2)")?;
        let mut cur_path: Option<String> = None;
        let mut cur_targets: Vec<String> = Vec::new();
        let mut cur_seen: HashSet<String> = HashSet::new();
        let mut meta_done = false;

        let flush = |ins: &mut rusqlite::Statement<'_>,
                     path: &str,
                     targets: &mut Vec<String>,
                     seen: &mut HashSet<String>|
         -> Result<()> {
            for t in targets.drain(..) {
                ins.execute(rusqlite::params![path, t])?;
            }
            seen.clear();
            Ok(())
        };

        let rows = read.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (path, text, meta_json) = row?;
            if cur_path.as_deref() != Some(path.as_str()) {
                if let Some(prev) = cur_path.take() {
                    flush(&mut ins, &prev, &mut cur_targets, &mut cur_seen)?;
                }
                cur_path = Some(path);
                docs += 1;
                meta_done = false;
            }
            for t in extract_wikilinks(&text) {
                if cur_seen.insert(t.clone()) {
                    cur_targets.push(t);
                }
            }
            if !meta_done {
                for t in source_targets(&meta_json) {
                    if cur_seen.insert(t.clone()) {
                        cur_targets.push(t);
                    }
                }
                meta_done = true;
            }
        }
        if let Some(prev) = cur_path {
            flush(&mut ins, &prev, &mut cur_targets, &mut cur_seen)?;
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
    conn.execute_batch(LINKS_SCHEMA)?;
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

fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(source_targets("{}").is_empty());
        assert!(source_targets("not json").is_empty());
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
}
