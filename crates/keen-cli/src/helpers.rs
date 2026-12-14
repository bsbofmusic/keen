//! Shared tool helpers used by both the CLI verbs and the MCP tools.
//!
//! Every range check lives here once, so `keen search --limit 0` and
//! `keen_search {"limit": 0}` fail with the same reason instead of one surface
//! clamping and the other erroring.

use anyhow::{anyhow, bail, Context, Result};
use keen_core::config::Config;
use keen_core::model::CollectionStats;
pub use keen_core::search::{MAX_CONTEXT_CHUNKS, MAX_LIMIT};
use keen_core::search::{Engine, MAX_LEX_HINT_BYTES, MAX_LEX_HINTS, MAX_QUERY_BYTES};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Most distinct chunk ids one `get` may fetch.
pub const MAX_GET_IDS: usize = 50;
/// Largest line window one `get` may return.
pub const MAX_WINDOW_LINES: usize = 2000;
/// Window size when only `from_line` is given.
pub const DEFAULT_WINDOW_LINES: usize = 400;
/// Vector column width for a collection that never stores a vector.
///
/// The schema always creates a `vec0` table and the profile hash includes its
/// width, so a collection indexed without an embedder still needs some width;
/// 8 keeps the empty table tiny.
pub const PLACEHOLDER_DIMS: usize = 8;

/// Range checks shared by `keen search` and the `keen_search` tool.
///
/// The size caps come from `keen_core::search`, which enforces the same limits
/// on its own entry point: one definition, so a CLI-only cap could never let a
/// query through that the engine would have refused.
pub fn validate_search(
    query: &str,
    limit: usize,
    context_chunks: usize,
    min_score: f32,
    lex: &[String],
) -> Result<()> {
    if query.len() > MAX_QUERY_BYTES {
        bail!("query must be at most {MAX_QUERY_BYTES} bytes, got {}", query.len());
    }
    if !(1..=MAX_LIMIT).contains(&limit) {
        bail!("limit must be between 1 and {MAX_LIMIT}, got {limit}");
    }
    if context_chunks > MAX_CONTEXT_CHUNKS {
        bail!("context_chunks must be between 0 and {MAX_CONTEXT_CHUNKS}, got {context_chunks}");
    }
    if !min_score.is_finite() || !(0.0..=1.0).contains(&min_score) {
        bail!("min_score must be between 0.0 and 1.0, got {min_score}");
    }
    if lex.len() > MAX_LEX_HINTS {
        bail!("at most {MAX_LEX_HINTS} lex hints are allowed, got {}", lex.len());
    }
    for (i, hint) in lex.iter().enumerate() {
        if hint.len() > MAX_LEX_HINT_BYTES {
            bail!("lex hint {i} must be at most {MAX_LEX_HINT_BYTES} bytes, got {}", hint.len());
        }
    }
    Ok(())
}

/// The `max_pending` of the embedding pass for `keen index`: the most chunks
/// that may be waiting for a vector before the pass is skipped. `0` (default)
/// disables the hard cap so a fresh install indexes completely out of the box;
/// `--embed-limit N` overrides `[index].embed_limit` (including `0` to lift a
/// configured cap), and `--embed-all` always returns `0`.
pub fn embed_budget(embed_all: bool, cli_limit: Option<usize>, config_limit: usize) -> usize {
    if embed_all {
        return 0;
    }
    cli_limit.unwrap_or(config_limit)
}

/// Checks shared by `keen get` and the `keen_get` tool. Returns the ids
/// deduplicated in first-seen order.
pub fn validate_get(
    ids: Vec<String>,
    path: Option<&str>,
    from_line: Option<usize>,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<Vec<String>> {
    let mut unique: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        if !id.is_empty() && !unique.iter().any(|u| u == id) {
            unique.push(id.to_string());
        }
    }
    let has_path = path.is_some_and(|p| !p.trim().is_empty());
    if unique.is_empty() && !has_path {
        bail!("either ids or path is required");
    }
    if !unique.is_empty() && has_path {
        bail!("pass either ids or path, not both");
    }
    if !unique.is_empty() && (from_line.is_some() || max_lines.is_some()) {
        bail!("from_line/max_lines apply to path lookups only");
    }
    if unique.len() > MAX_GET_IDS {
        bail!("at most {MAX_GET_IDS} distinct ids are allowed, got {}", unique.len());
    }
    if from_line == Some(0) {
        bail!("from_line must be >= 1, got 0");
    }
    if let Some(n) = max_lines {
        if !(1..=MAX_WINDOW_LINES).contains(&n) {
            bail!("max_lines must be between 1 and {MAX_WINDOW_LINES}, got {n}");
        }
    }
    if max_bytes == Some(0) {
        bail!("max_bytes must be >= 1, got 0");
    }
    Ok(unique)
}

/// Vector width to create a collection with.
///
/// Offline mode (`[provider] kind = "none"`) and `embed = false` collections
/// store no vectors, so a missing dimension is not an error for them.
pub fn storage_dims(configured: usize, embeds: bool, name: &str) -> Result<usize> {
    if configured > 0 {
        return Ok(configured);
    }
    if !embeds {
        return Ok(PLACEHOLDER_DIMS);
    }
    bail!(
        "collection `{name}` resolves to 0 dimensions: set provider.native_dims \
         or collection.mrl_dimensions"
    )
}

/// One `doctor` check for one collection. A collection that is missing or
/// unreadable fails, with the action that fixes it.
/// One `doctor` row for a collection.
///
/// `embed_configured` is the collection's own `embed` switch, not whether a
/// provider happens to be reachable: a collection built offline, or refreshed
/// with `--no-embed`, is a valid configuration and must not be reported as
/// broken. A collection that *is* configured to embed but has chunks without a
/// stored vector has genuinely degraded recall — those hits can never come back
/// from the vector arm — so the row says `vectors_pending=<n> (vector recall
/// degraded)` and sets `degraded: true`. The top-level verdict treats degraded
/// as not-green, which is the whole point: `doctor` used to report a collection
/// with a 20k-chunk vector backlog as healthy.
pub fn collection_check(s: &CollectionStats, embed_configured: bool) -> Value {
    let pending = (s.chunks - s.vectors).max(0);
    let (ok, detail) = if let Some(err) = &s.error {
        (false, format!("unreadable: {err}"))
    } else if s.stale {
        (false, format!("not built: run keen index --collection {}", s.name))
    } else if embed_configured && pending > 0 {
        // Still readable and searchable, but the vector arm is incomplete.
        (
            true,
            format!(
                "docs={} chunks={} vectors={} vectors_pending={pending} (vector recall degraded) built_at={}",
                s.docs, s.chunks, s.vectors, s.built_at
            ),
        )
    } else {
        (
            s.chunks > 0,
            format!(
                "docs={} chunks={} vectors={} built_at={}",
                s.docs, s.chunks, s.vectors, s.built_at
            ),
        )
    };
    let degraded = ok && embed_configured && pending > 0;
    json!({
        "component": format!("collection:{}", s.name),
        "ok": ok,
        "degraded": degraded,
        "detail": detail,
    })
}

/// Shared `status` payload for both `keen status` and the `keen_status` MCP
/// tool, so a capability that is off or degraded cannot look healthy to one
/// caller and broken to the other.
pub fn status_report(cfg: &Config, index_dir: &Path) -> Value {
    let engine = Engine::new(cfg, index_dir.to_path_buf());
    let stats = engine.status();
    let sw = keen_core::switches::Switches::resolve(cfg, None, keen_core::switches::Mode::Hybrid);
    json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "index_dir": index_dir.display().to_string(),
        "full_blood": sw.full_blood,
        "vectors_enabled": cfg.vectors_enabled(),
        "reranker_enabled": sw.rerank,
        "switches": sw.states,
        "mechanisms": keen_core::mechanisms::global(cfg),
        "capabilities": keen_core::mechanisms::capabilities(cfg, index_dir),
        "collections": keen_core::mechanisms::collections(cfg, &stats),
        "orphans": engine.orphan_indexes().unwrap_or_default(),
    })
}

/// Provider probes, per-collection health rows, and diagnostic log summary
/// shared by `keen doctor` and the `keen_doctor` MCP tool.
pub fn doctor_checks(cfg: &Config, index_dir: &Path) -> Vec<Value> {
    let mut checks = Vec::new();
    for (name, ok, detail) in keen_core::provider::probe(cfg) {
        checks.push(json!({ "component": name, "ok": ok, "detail": detail }));
    }
    for s in Engine::new(cfg, index_dir.to_path_buf()).status() {
        // A collection only *can* embed when a provider is configured at all;
        // offline deployments keep `embed = true` and have no vectors by design.
        let embeds = cfg.vectors_enabled()
            && cfg.collection(&s.name).map(|c| c.embed).unwrap_or(false);
        checks.push(collection_check(&s, embeds));
    }

    let collection_names: Vec<String> = cfg.collections.iter().map(|c| c.name.clone()).collect();
    let summary = keen_core::diaglog::summarize(index_dir, &collection_names);
    let diag_degraded = !summary.lagging_collections.is_empty();
    let large_wal_advisory = (!summary.large_wals.is_empty()).then(|| {
        let items: Vec<String> = summary
            .large_wals
            .iter()
            .map(|w| format!("{}({}MiB)", w.collection, w.bytes / (1024 * 1024)))
            .collect();
        format!("large_wals=[{}]", items.join(", "))
    });
    let mut diag_detail = if !diag_degraded {
        if summary.counts_24h_truncated {
            // The 24h window is only partially covered: counts are lower bounds.
            format!(
                "clean (log_bytes={}, tail_scanned={} [lower bound], 24h: requested>={} running>={} error>={} slow>={})",
                summary.log_bytes,
                summary.tail_bytes_scanned,
                summary.counts_24h.index_refresh_requested,
                summary.counts_24h.index_refresh_running,
                summary.counts_24h.index_refresh_error,
                summary.counts_24h.slow_search,
            )
        } else {
            format!(
                "clean (log_bytes={}, tail_scanned={}, 24h: requested={} running={} error={} slow={})",
                summary.log_bytes,
                summary.tail_bytes_scanned,
                summary.counts_24h.index_refresh_requested,
                summary.counts_24h.index_refresh_running,
                summary.counts_24h.index_refresh_error,
                summary.counts_24h.slow_search,
            )
        }
    } else {
        let mut fix_names: Vec<&str> = Vec::new();
        let items: Vec<String> = summary
            .lagging_collections
            .iter()
            .map(|l| {
                if !fix_names.contains(&l.name.as_str()) {
                    fix_names.push(&l.name);
                }
                format!("{}({})", l.name, l.event)
            })
            .collect();
        let cmd = if fix_names.len() == 1 {
            format!("run: keen index --collection {}", fix_names[0])
        } else {
            format!("run: keen index --collections {}", fix_names.join(","))
        };
        format!("lagging=[{}]; {cmd}", items.join(", "))
    };
    if diag_degraded && summary.counts_24h_truncated {
        diag_detail.push_str(&format!(
            "; 24h counts are lower bounds over last {}B",
            summary.tail_bytes_scanned
        ));
    }
    if let Some(advisory) = large_wal_advisory {
        diag_detail.push_str(&format!("; {advisory}"));
    }
    checks.push(json!({
        "component": "diagnostics",
        "ok": true,
        "degraded": diag_degraded,
        "detail": diag_detail,
        "log_path": summary.log_path,
        "log_bytes": summary.log_bytes,
        "tail_bytes_scanned": summary.tail_bytes_scanned,
        "counts_24h_truncated": summary.counts_24h_truncated,
        "counts_24h": summary.counts_24h,
        "lagging_collections": summary.lagging_collections,
        "large_wals": summary.large_wals,
        "recent_events": summary.recent_events,
    }));
    checks
}

/// Compute the top-level `doctor` verdict and JSON payload from `checks`.
///
/// Two kinds of not-green are reported separately: `failed` tracks faults
/// (an unreadable collection, a misconfigured provider) while `degraded`
/// tracks recall shortfalls (chunks waiting for vectors). `ok` tracks faults
/// (`failed == 0`); `status` reports `"failing"`, `"degraded"`, or `"ok"`.
/// `"smoke"` is included only when `smoke` is `Some(_)`.
pub fn doctor_verdict(checks: Vec<Value>, smoke: Option<Value>) -> (Value, usize, usize) {
    let failed = checks
        .iter()
        .filter(|c| !c["ok"].as_bool().unwrap_or(false))
        .count();
    let degraded = checks
        .iter()
        .filter(|c| c["degraded"].as_bool().unwrap_or(false))
        .count();
    let ok = failed == 0;
    let status = if failed > 0 {
        "failing"
    } else if degraded > 0 {
        "degraded"
    } else {
        "ok"
    };
    let mut payload = json!({
        "ok": ok,
        "version": env!("CARGO_PKG_VERSION"),
        "status": status,
        "failed": failed,
        "degraded": degraded,
        "checks": checks,
    });
    if let Some(s) = smoke {
        payload["smoke"] = s;
    }
    (payload, failed, degraded)
}

/// The collections a `get` reads, in config order. Empty means every
/// configured collection; an unknown name is an error.
fn selected<'c>(cfg: &'c Config, index_dir: &Path, requested: &[String]) -> Result<Vec<&'c keen_core::config::Collection>> {
    if !requested.is_empty() {
        Engine::new(cfg, index_dir.to_path_buf()).resolve_collections(requested)?;
    }
    Ok(cfg
        .collections
        .iter()
        .filter(|c| requested.is_empty() || requested.iter().any(|n| n == &c.name))
        .collect())
}

fn db_path(index_dir: &Path, name: &str) -> PathBuf {
    index_dir.join("collections").join(format!("{name}.sqlite"))
}

fn names(cs: &[&keen_core::config::Collection]) -> String {
    if cs.is_empty() {
        return "no collections".into();
    }
    cs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// The serialized byte length of a response: the strict currency of `--max-bytes`
/// (and the MCP `max_bytes`). This is the real compact UTF-8 JSON length, so a
/// Chinese character costs 3 bytes and an emoji 4 — never a `LENGTH()`-style
/// character count.
///
/// The trailing newline the CLI line protocol adds is counted too, so a capped
/// response printed by `print_json_capped` is bounded end to end, not just in
/// the logical payload.
fn json_bytes(v: &Value) -> usize {
    serde_json::to_vec(v).map(|b| b.len() + 1).unwrap_or(usize::MAX)
}

/// Serialized length of one `Value` used as a JSON array element.
///
/// Paired with [`array_bytes`] this is what makes page sizing incremental: the
/// whole page never has to be re-serialized to learn its length.
fn elem_bytes(v: &Value) -> usize {
    serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX)
}

/// Serialized length of one string as a JSON array element.
fn str_elem_bytes(s: &str) -> usize {
    serde_json::to_vec(s).map(|b| b.len()).unwrap_or(usize::MAX)
}

/// Length of the JSON array `[e0, e1, …]` given the element count and the sum of
/// the elements' own serialized lengths: `[` + elements joined by `,` + `]`, and
/// the empty array is exactly `[]`.
fn array_bytes(n: usize, sum: usize) -> usize {
    if n == 0 {
        2
    } else {
        sum.saturating_add(n).saturating_add(1)
    }
}

/// Decimal digits of `n`, the width of `"missing":<n>`.
fn digits(n: usize) -> usize {
    let mut d = 1;
    let mut v = n;
    while v >= 10 {
        v /= 10;
        d += 1;
    }
    d
}

/// Grow a response measured with *empty* arrays into the real page.
///
/// `shell` is the serialized length of the very same response — same shape, same
/// resume cursor, same `missing` field — but with `chunks` and `missing_ids`
/// both empty and `missing` equal to `0`. Substituting the two real arrays is
/// then exact arithmetic: remove the two `[]` bodies, add the real arrays, and
/// widen `"missing":0` to `"missing":<n>` when the count needs more digits.
///
/// This is what makes page sizing incremental. Re-serializing the whole page
/// after every id is O(n²) in the page size; a shell costs O(1) and this
/// transformation is O(1).
fn grow_shell(
    shell: usize,
    missing_n: usize,
    chunk_n: usize,
    chunk_sum: usize,
    missing_sum: usize,
) -> usize {
    if shell == usize::MAX {
        return usize::MAX;
    }
    shell
        .saturating_sub(4)
        .saturating_add(array_bytes(chunk_n, chunk_sum))
        .saturating_add(array_bytes(missing_n, missing_sum))
        .saturating_add(digits(missing_n).saturating_sub(1))
}

/// One indexed chunk as the `get` block reports it. Kept in one place so the
/// id path, the chunk path and the window path cannot drift apart.
#[allow(clippy::too_many_arguments)]
fn chunk_value(
    id: &str,
    collection: &str,
    path: String,
    title: Option<String>,
    heading: Option<String>,
    line_start: i64,
    line_end: i64,
    text: String,
) -> Value {
    json!({
        "chunk_id": id,
        "collection": collection,
        "path": path,
        "title": title,
        "heading": heading,
        "line_start": line_start,
        "line_end": line_end,
        "text": text,
    })
}

/// What a truncated response says about the unit that would not fit: the bytes
/// that unit needs and a human hint. `None` when the next unit does fit.
type OversizeHint = Option<(usize, String)>;

/// The ids-mode resume cursor: `(next_id, remaining, oversize hint)`.
type IdsTruncation<'a> = Option<(&'a str, usize, OversizeHint)>;

/// The path-chunk resume cursor: `(next_line, remaining, oversize hint)`.
type PathTruncation = Option<(i64, usize, OversizeHint)>;

/// The ids-mode payload. Without `truncation` this is the plain, back-compatible
/// shape; with it the response carries the resume cursor (and, for a zero-chunk
/// response, the size the first chunk needs).
fn ids_payload(chunks: &[Value], missing_ids: &[String], truncation: IdsTruncation<'_>) -> Value {
    match truncation {
        None => json!({
            "ok": true,
            "chunks": chunks,
            "missing": missing_ids.len(),
            "missing_ids": missing_ids,
        }),
        Some((next_id, remaining, hint)) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(true));
            obj.insert("chunks".into(), json!(chunks));
            obj.insert("missing".into(), json!(missing_ids.len()));
            obj.insert("missing_ids".into(), json!(missing_ids));
            obj.insert("truncated".into(), json!(true));
            obj.insert("next_id".into(), json!(next_id));
            obj.insert("remaining".into(), json!(remaining));
            if let Some((needed, hint)) = hint {
                obj.insert("next_chunk_bytes".into(), json!(needed));
                obj.insert("hint".into(), json!(hint));
            }
            Value::Object(obj)
        }
    }
}

/// The path-chunk payload; the truncated form adds `next_line` so a caller can
/// resume with `--from-line <next_line>`.
fn path_payload(path: &str, collection: &str, chunks: &[Value], truncation: PathTruncation) -> Value {
    match truncation {
        None => json!({
            "ok": true,
            "path": path,
            "collection": collection,
            "chunks": chunks,
        }),
        Some((next_line, remaining, hint)) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(true));
            obj.insert("path".into(), json!(path));
            obj.insert("collection".into(), json!(collection));
            obj.insert("chunks".into(), json!(chunks));
            obj.insert("truncated".into(), json!(true));
            obj.insert("next_line".into(), json!(next_line));
            obj.insert("remaining".into(), json!(remaining));
            if let Some((needed, hint)) = hint {
                obj.insert("next_chunk_bytes".into(), json!(needed));
                obj.insert("hint".into(), json!(hint));
            }
            Value::Object(obj)
        }
    }
}

/// The line-window payload. `chunks` is passed whole so a zero-line minimal
/// response can carry `chunks: []` and `line_end = from - 1`.
#[allow(clippy::too_many_arguments)]
fn window_response(
    rel: &str,
    collection: &str,
    chunks: Value,
    from: usize,
    max: usize,
    line_end: usize,
    total: usize,
    stale: bool,
    truncated: Option<(usize, Option<(usize, String)>)>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(true));
    obj.insert("path".into(), json!(rel));
    obj.insert("collection".into(), json!(collection));
    obj.insert("chunks".into(), chunks);
    obj.insert(
        "window".into(),
        json!({
            "from_line": from,
            "max_lines": max,
            "line_start": from,
            "line_end": line_end,
            "total_lines": total,
        }),
    );
    obj.insert("stale".into(), json!(stale));
    if let Some((next_line, hint)) = truncated {
        obj.insert("truncated".into(), json!(true));
        obj.insert("next_line".into(), json!(next_line));
        if let Some((needed, hint)) = hint {
            obj.insert("next_chunk_bytes".into(), json!(needed));
            obj.insert("hint".into(), json!(hint));
        }
    }
    Value::Object(obj)
}

/// Fetch chunk text by ids or by path, optionally as an exact line window of
/// the source file. One implementation, called from `keen get` and from the
/// `keen_get` MCP tool. Callers run [`validate_get`] first.
///
/// A window reads the file itself rather than slicing chunks: chunks overlap
/// and their text is trimmed, so stitching them repeated lines and reported
/// approximate line numbers. The window exists because a caller reading a
/// 5,000-line manuscript to find one paragraph otherwise pays for the whole
/// file in its context window.
///
/// `max_bytes` caps the whole serialized response — the real UTF-8 byte length
/// of the compact JSON plus the CLI's trailing newline, never a character count.
/// Whenever this returns `Ok`, the hard invariant `json_bytes(&out) <= budget`
/// holds; a response that cannot meet it is either truncated with a resume
/// cursor or refused with a clear parameter error.
#[allow(clippy::too_many_arguments)]
pub fn get_windowed(
    cfg: &Config,
    index_dir: &Path,
    ids: Vec<String>,
    path: Option<&str>,
    from_line: Option<usize>,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
    collections: &[String],
) -> Result<Value> {
    let cs = selected(cfg, index_dir, collections)?;
    get_bounded(index_dir, &cs, ids, path, from_line, max_lines, max_bytes)
}

/// Shared core: resolves the mode and validates once, so `get` (no byte cap)
/// and `get_windowed` (with or without one) never diverge.
fn get_bounded(
    index_dir: &Path,
    cs: &[&keen_core::config::Collection],
    ids: Vec<String>,
    path: Option<&str>,
    from_line: Option<usize>,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<Value> {
    let ids = validate_get(ids, path, from_line, max_lines, max_bytes)?;
    if let Some(p) = path {
        if from_line.is_none() && max_lines.is_none() {
            return get_by_path_chunks(index_dir, cs, p, max_bytes);
        }
        return get_by_window(index_dir, cs, p, from_line, max_lines, max_bytes);
    }
    get_by_ids(index_dir, cs, &ids, max_bytes)
}

/// Path A: chunk text by ids. Lookups walk the requested ids in order and, for
/// each, every opened collection in collection order — so request order is
/// preserved instead of being scrambled by a collection-outer loop.
///
/// With a `max_bytes` budget, ids past the cut are never looked at, so they are
/// never reported as missing; the response carries `next_id`/`remaining` and the
/// caller resumes from there.
fn get_by_ids(
    index_dir: &Path,
    cs: &[&keen_core::config::Collection],
    ids: &[String],
    max_bytes: Option<usize>,
) -> Result<Value> {
    use rusqlite::OptionalExtension;

    let mut conns: Vec<(String, rusqlite::Connection)> = Vec::new();
    for c in cs {
        let db = db_path(index_dir, &c.name);
        if !db.exists() {
            continue;
        }
        let conn =
            keen_core::schema::open_ro(&db).with_context(|| format!("collection `{}`", c.name))?;
        conns.push((c.name.clone(), conn));
    }

    // One prepared statement per connection, reused for every requested id.
    //
    // Re-preparing inside the id loop compiled the same SQL once per id per
    // collection; this holds the statement for the whole call instead.
    let mut lookups: Vec<(&str, rusqlite::Statement<'_>)> = Vec::with_capacity(conns.len());
    for (cname, conn) in &conns {
        let stmt = conn.prepare(
            "SELECT c.path, d.title, c.heading, c.line_start, c.line_end, c.text
             FROM chunks c LEFT JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
        )?;
        lookups.push((cname.as_str(), stmt));
    }

    let mut chunks: Vec<Value> = Vec::new();
    let mut missing_ids: Vec<String> = Vec::new();

    // Byte accounting for the page, kept as running sums.
    //
    // The page is `ids_payload(&chunks, &missing_ids, …)`, whose only
    // variable-size parts are the two arrays (plus the width of `missing`, which
    // `grow_shell` widens). Re-serializing the whole page after every id made
    // this path O(n²) in the page size; a shell of empty arrays plus these sums
    // give the byte-identical count in O(page) overall.
    //
    // The shell of the page *cut* at index `idx` (resume cursor `ids[idx]`) is
    // `cut_shell`; the completed page ends with `full_shell`. Each is a few dozen
    // bytes, so computing whichever the current step needs is O(1).
    let full_shell = json_bytes(&ids_payload(&[], &[], None));
    let cut_shell = |idx: usize| {
        json_bytes(&ids_payload(
            &[],
            &[],
            Some((ids[idx].as_str(), ids.len() - idx, None)),
        ))
    };
    let mut chunk_sum = 0usize;
    let mut missing_sum = 0usize;

    for (idx, id) in ids.iter().enumerate() {
        let mut matched: Vec<Value> = Vec::new();
        for (cname, stmt) in lookups.iter_mut() {
            type GetRow = (String, Option<String>, Option<String>, i64, i64, String);
            let row: Option<GetRow> = stmt
                .query_row([id.as_str()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                })
                .optional()?;
            if let Some((p, title, heading, ls, le, text)) = row {
                matched.push(chunk_value(id.as_str(), cname, p, title, heading, ls, le, text));
            }
        }

        let matched_sum: usize = matched.iter().map(elem_bytes).sum();
        // `max_bytes == None` means the original, uncapped behavior.
        let fits = match max_bytes {
            None => true,
            Some(budget) => {
                let (n_chunks, sum_chunks, n_missing, sum_missing) = if matched.is_empty() {
                    (
                        chunks.len(),
                        chunk_sum,
                        missing_ids.len() + 1,
                        missing_sum + str_elem_bytes(id.as_str()),
                    )
                } else {
                    (
                        chunks.len() + matched.len(),
                        chunk_sum + matched_sum,
                        missing_ids.len(),
                        missing_sum,
                    )
                };
                // If accepting `id` leaves more requested ids behind it, a
                // later overflow will return this page with `next_id = ids[idx + 1]`.
                // If `id` is the last requested id, accepting it completes the
                // full page with no truncation cursor.
                let shell = if idx + 1 < ids.len() {
                    cut_shell(idx + 1)
                } else {
                    full_shell
                };
                grow_shell(shell, n_missing, n_chunks, sum_chunks, sum_missing) <= budget
            }
        };

        if matched.is_empty() {
            if fits {
                missing_sum += str_elem_bytes(id.as_str());
                missing_ids.push(id.clone());
                continue;
            }
            // This id did not make it in, so it must not be counted as missing —
            // it is where the next page resumes.
            if !chunks.is_empty() {
                return Ok(ids_payload(&chunks, &missing_ids, Some((id.as_str(), ids.len() - idx, None))));
            }
            let remaining = ids.len() - idx;
            let needed =
                json_bytes(&ids_payload(&chunks, &missing_ids, Some((id.as_str(), remaining, None))));
            bail!(
                "max_bytes ({}) is too small for the minimal response ({needed} bytes); it cannot even record the missing ids (raise max_bytes)",
                max_bytes.unwrap_or(0)
            );
        }

        if fits {
            chunk_sum += matched_sum;
            chunks.extend(matched);
            continue;
        }

        // This id's chunk does not fit.
        if !chunks.is_empty() {
            // The previous iteration already proved this exact page (same shell,
            // next_id = this id) fits, so returning it is safe.
            return Ok(ids_payload(&chunks, &missing_ids, Some((id.as_str(), ids.len() - idx, None))));
        }

        // The very first chunk found does not fit. Report exactly how big a page
        // holding just it would be. `chunks` is empty here, so `matched` *is*
        // that page's chunk list — no copy is needed to measure it.
        let needed = json_bytes(&ids_payload(
            &matched,
            &missing_ids,
            ids.get(idx + 1).map(|n| (n.as_str(), ids.len() - (idx + 1), None)),
        ));
        let hint = format!(
            "increase max_bytes to at least {needed} or fetch by path with from_line/max_lines"
        );
        let remaining = ids.len() - idx;
        let minimal = ids_payload(&[], &missing_ids, Some((id.as_str(), remaining, Some((needed, hint)))));
        let min_bytes = json_bytes(&minimal);
        if min_bytes <= max_bytes.unwrap_or(0) {
            return Ok(minimal);
        }
        bail!(
            "max_bytes ({}) is too small for the minimal response ({min_bytes} bytes); first chunk `{id}` needs {needed} bytes (or use path with from_line/max_lines)",
            max_bytes.unwrap_or(0)
        );
    }

    if chunks.is_empty() {
        bail!("not_found: none of the {} requested id(s) exists in {}", ids.len(), names(cs));
    }
    Ok(ids_payload(&chunks, &missing_ids, None))
}

/// Path B: the indexed chunks of one document by path, without a line window.
/// Truncation reports `next_line` (a chunk's `line_start`) so the caller can
/// continue with `--path <p> --from-line <next_line>`.
fn get_by_path_chunks(
    index_dir: &Path,
    cs: &[&keen_core::config::Collection],
    p: &str,
    max_bytes: Option<usize>,
) -> Result<Value> {
    let (c, _) = find_document(index_dir, cs, p)?;
    let conn = keen_core::schema::open_ro(&db_path(index_dir, &c.name))?;
    let mut stmt = conn.prepare(
        "SELECT seq, line_start, line_end, heading, text FROM chunks
         WHERE path = ?1 ORDER BY seq ASC",
    )?;
    // (line_start, chunk value) in seq order.
    let mut rows: Vec<(i64, Value)> = Vec::new();
    {
        let iter = stmt.query_map([p], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                json!({
                    "seq": r.get::<_, i64>(0)?,
                    "line_start": r.get::<_, i64>(1)?,
                    "line_end": r.get::<_, i64>(2)?,
                    "heading": r.get::<_, Option<String>>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "collection": c.name,
                }),
            ))
        })?;
        for row in iter {
            rows.push(row?);
        }
    }

    let total = rows.len();
    let budget = match max_bytes {
        None => {
            let chunks: Vec<Value> = rows.iter().map(|(_, v)| v.clone()).collect();
            return Ok(path_payload(p, &c.name, &chunks, None));
        }
        Some(b) => b,
    };

    // `chunks` is the only variable-size part of the payload, so its page length
    // is `[` + the kept chunks joined by `,` + `]` measured against the shell of
    // the same payload with no chunks. That keeps the loop linear in the page
    // size instead of re-serializing the whole page at every step.
    let full_shell = json_bytes(&path_payload(p, &c.name, &[], None));
    let cut_shell = |next_line: i64, rem: usize| {
        json_bytes(&path_payload(p, &c.name, &[], Some((next_line, rem, None))))
    };
    // Shells carry `"chunks":[]`, i.e. 2 bytes of array; `grow_shell` subtracts
    // 4 for two arrays, so the single-array payload uses the same arithmetic one
    // `[]` at a time.
    let page_len = |shell: usize, n: usize, sum: usize| -> usize {
        if shell == usize::MAX {
            return usize::MAX;
        }
        let empty_array = 2;
        shell
            .saturating_sub(empty_array)
            .saturating_add(array_bytes(n, sum))
    };

    let mut kept: Vec<Value> = Vec::new();
    let mut kept_sum = 0usize;
    let mut i = 0;
    while i < total {
        let elem = &rows[i].1;
        let elem_len = elem_bytes(elem);
        let more = i + 1 < total;
        let shell = if more {
            cut_shell(rows[i + 1].0, total - (i + 1))
        } else {
            full_shell
        };
        if page_len(shell, kept.len() + 1, kept_sum + elem_len) <= budget {
            kept.push(elem.clone());
            kept_sum += elem_len;
            i += 1;
            continue;
        }

        // This chunk does not fit (`kept` holds only the chunks accepted so far).
        if !kept.is_empty() {
            // The previous iteration already proved this exact page (same shell,
            // next_line = this chunk's line_start) fits.
            let next_line = rows[i].0;
            let rem = total - i;
            return Ok(path_payload(p, &c.name, &kept, Some((next_line, rem, None))));
        }

        // The first chunk alone does not fit.
        let next_line = rows[i].0;
        let rem = total - i;
        let needed = if more {
            page_len(cut_shell(rows[i + 1].0, total - (i + 1)), 1, elem_len)
        } else {
            page_len(full_shell, 1, elem_len)
        };
        let hint = format!(
            "increase max_bytes to at least {needed} or fetch by path with from_line/max_lines"
        );
        let minimal = path_payload(p, &c.name, &[], Some((next_line, rem, Some((needed, hint)))));
        let min_bytes = json_bytes(&minimal);
        if min_bytes <= budget {
            return Ok(minimal);
        }
        bail!(
            "max_bytes ({budget}) is too small for the minimal response ({min_bytes} bytes); first chunk of `{p}` needs {needed} bytes (or use from_line/max_lines)"
        );
    }

    let out = path_payload(p, &c.name, &kept, None);
    let out_len = json_bytes(&out);
    if out_len > budget {
        bail!(
            "max_bytes ({budget}) is too small for the minimal response ({} bytes); `{p}` has no chunks to return",
            out_len
        );
    }
    Ok(out)
}

/// Path C: an exact line window read from the source file. Truncation keeps
/// whole lines and reports `next_line` so a caller stitches the original back
/// together with `--from-line <next_line>`.
fn get_by_window(
    index_dir: &Path,
    cs: &[&keen_core::config::Collection],
    rel: &str,
    from_line: Option<usize>,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<Value> {
    let from = from_line.unwrap_or(1).max(1);
    let max = max_lines.unwrap_or(DEFAULT_WINDOW_LINES);
    let (c, indexed_hash) = find_document(index_dir, cs, rel)?;

    let root = Path::new(&c.path)
        .canonicalize()
        .with_context(|| format!("collection `{}` root {}", c.name, c.path))?;
    let file = Path::new(&c.path)
        .join(rel)
        .canonicalize()
        .with_context(|| format!("source file of `{rel}` in collection `{}`", c.name))?;
    // Indexed paths come from a scan of the root, but a symlink swapped in
    // since then must not turn `get` into a reader of arbitrary files.
    if !file.starts_with(&root) {
        bail!("`{rel}` does not resolve to a file inside collection `{}`", c.name);
    }
    let (raw, _) = keen_core::writer::read_doc_bounded(&file, keen_core::writer::MAX_DOC_BYTES)
        .with_context(|| format!("read source file of `{rel}` in collection `{}`", c.name))?;
    let stale = keen_core::parse::doc_hash_of(&raw) != indexed_hash;

    let body = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    // One pass over the file: it has to know `total_lines` regardless, and it
    // records each line's content end only while the line is inside the window
    // (`from..=wanted_end`). Lines break on `\n` only, so a CRLF file keeps its
    // `\r`, and a final newline does not start another line.
    let wanted_end = from.saturating_add(max - 1);
    let mut total = 0usize;
    let mut win_line_ends: Vec<usize> = Vec::with_capacity(max.min(4096));
    let mut offset = 0usize;
    // Start of the window's first line. The scan always stops by `wanted_end`,
    // so the byte range a window can read is bounded by the window, and only the
    // line count is O(file).
    let mut win_start = 0usize;
    for line in body.split_inclusive('\n') {
        total += 1;
        if total == from {
            win_start = offset;
        }
        if total >= from && total <= wanted_end {
            win_line_ends.push(offset + line.len() - usize::from(line.ends_with('\n')));
        }
        offset += line.len();
        if total == wanted_end {
            break;
        }
    }
    // The scan stopped at `wanted_end`; the rest of the file only matters for
    // `total_lines`. Count remaining lines without keeping any per-line state;
    // a final non-empty fragment without a trailing `\n` still counts as a line.
    if offset < body.len() {
        let rest = &body[offset..];
        total += rest.bytes().filter(|&b| b == b'\n').count() + usize::from(!rest.ends_with('\n'));
    }
    if from > total {
        bail!("from_line {from} is past the end of `{rel}` ({total} lines)");
    }
    let end = wanted_end.min(total);
    let win_count = end - from + 1;
    debug_assert_eq!(
        win_line_ends.len(),
        win_count,
        "the scan must record exactly the window's own lines"
    );

    let full_text = &body[win_start..*win_line_ends.last().unwrap()];
    let full = window_response(
        rel,
        &c.name,
        json!([{ "collection": c.name, "line_start": from, "line_end": end, "text": full_text }]),
        from,
        max,
        end,
        total,
        stale,
        None,
    );

    let budget = match max_bytes {
        None => return Ok(full),
        Some(b) => b,
    };
    if json_bytes(&full) <= budget {
        return Ok(full);
    }

    // The full window overflows: find the largest whole-line prefix that fits.
    let max_k = end - from;
    if max_k >= 1 {
        let (mut lo, mut hi, mut best) = (1usize, max_k, None::<usize>);
        while lo <= hi {
            let mid = (lo + hi) / 2;
            let line_end = from + mid - 1;
            let text = &body[win_start..win_line_ends[mid - 1]];
            let page = window_response(
                rel,
                &c.name,
                json!([{ "collection": c.name, "line_start": from, "line_end": line_end, "text": text }]),
                from,
                max,
                line_end,
                total,
                stale,
                Some((from + mid, None)),
            );
            if json_bytes(&page) <= budget {
                best = Some(mid);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        if let Some(k) = best {
            let line_end = from + k - 1;
            let text = &body[win_start..win_line_ends[k - 1]];
            return Ok(window_response(
                rel,
                &c.name,
                json!([{ "collection": c.name, "line_start": from, "line_end": line_end, "text": text }]),
                from,
                max,
                line_end,
                total,
                stale,
                Some((from + k, None)),
            ));
        }
    }

    // Not even the first line fits. Report how many bytes one line needs.
    //
    // The cursor after a one-line window points at the next line only when there
    // *is* one: a one-line request (`max_lines = 1`) or a one-line file ends the
    // read there, and a `next_line` past the end would promise a resumable page
    // the budget cannot serve.
    let line_cursor = (from < end).then_some((from + 1, None));
    let text = &body[win_start..win_line_ends[0]];
    let needed = json_bytes(&window_response(
        rel,
        &c.name,
        json!([{ "collection": c.name, "line_start": from, "line_end": from, "text": text }]),
        from,
        max,
        from,
        total,
        stale,
        line_cursor,
    ));
    let hint = format!("increase max_bytes to at least {needed} or read fewer lines with max_lines");
    let minimal = window_response(
        rel,
        &c.name,
        json!([]),
        from,
        max,
        from.saturating_sub(1),
        total,
        stale,
        Some((from, Some((needed, hint)))),
    );
    let min_bytes = json_bytes(&minimal);
    if min_bytes <= budget {
        return Ok(minimal);
    }
    bail!(
        "max_bytes ({budget}) is too small for the minimal response ({min_bytes} bytes); one line of `{rel}` needs {needed} bytes (or use max_lines 1)"
    );
}

/// The first selected collection holding `rel` as an active document, with
/// the indexed `doc_hash`. Only an exact path match counts: this lookup is the
/// guard that keeps `get` from reading anything that is not an indexed note.
fn find_document<'c>(
    index_dir: &Path,
    cs: &[&'c keen_core::config::Collection],
    rel: &str,
) -> Result<(&'c keen_core::config::Collection, String)> {
    let mut unreadable = Vec::new();
    for c in cs {
        let db = db_path(index_dir, &c.name);
        if !db.exists() {
            continue;
        }
        let found = keen_core::schema::open_ro(&db).and_then(|conn| {
            use rusqlite::OptionalExtension;
            Ok(conn
                .query_row(
                    "SELECT doc_hash FROM docs WHERE path = ?1 AND active = 1",
                    [rel],
                    |r| r.get::<_, String>(0),
                )
                .optional()?)
        });
        match found {
            Ok(Some(hash)) => return Ok((c, hash)),
            Ok(None) => {}
            Err(e) => unreadable.push(format!("{}: {e:#}", c.name)),
        }
    }
    let mut msg = format!("not_found: `{rel}` is not an indexed document in {}", names(cs));
    if !unreadable.is_empty() {
        msg.push_str(&format!(" (unreadable: {})", unreadable.join("; ")));
    }
    Err(anyhow!(msg))
}

/// Fetch indexed chunk text by ids or by path. Thin wrapper over the shared
/// core kept for test parity checks against the uncapped behavior.
#[cfg(test)]
pub fn get(
    cfg: &Config,
    index_dir: &Path,
    ids: Vec<String>,
    path: Option<&str>,
    collections: &[String],
) -> Result<Value> {
    let cs = selected(cfg, index_dir, collections)?;
    get_bounded(index_dir, &cs, ids, path, None, None, None)
}

/// List frontmatter keys and their most common values in a collection.
/// Counts are documents, not chunks: every chunk of a note carries the same
/// `meta_json`, so counting rows made long notes look like many notes.
pub fn metadata(cfg: &Config, index_dir: &Path, args: &Value) -> Result<Value> {
    let name = args.get("collection").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    if name.is_empty() {
        bail!("collection is required");
    }
    let only_key = args.get("key").and_then(|v| v.as_str());
    Engine::new(cfg, index_dir.to_path_buf()).resolve_collections(&[name.to_string()])?;
    let db = db_path(index_dir, name);
    if !db.exists() {
        bail!("collection `{name}` is not built: run keen index --collection {name}");
    }
    let conn = keen_core::schema::open_ro(&db).with_context(|| format!("collection `{name}`"))?;

    use std::collections::{HashMap, HashSet};
    let mut counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    // SQLite takes the bare column from the row that holds MIN(seq).
    let mut stmt = conn.prepare("SELECT meta_json, MIN(seq) FROM chunks GROUP BY path")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut documents = 0usize;
    for mj in rows {
        let mj = mj?;
        documents += 1;
        let Ok(v) = serde_json::from_str::<Value>(&mj) else { continue };
        let Some(obj) = v.as_object() else { continue };
        let mut pairs: HashSet<(String, String)> = HashSet::new();
        for (k, val) in obj {
            if k == "extra" {
                for pair in val.as_array().into_iter().flatten() {
                    if let Some([pk, pv]) = pair.as_array().map(|p| p.as_slice()) {
                        if let (Some(pk), Some(pv)) = (pk.as_str(), pv.as_str()) {
                            pairs.insert((pk.to_string(), pv.to_string()));
                        }
                    }
                }
                continue;
            }
            if let Some(s) = val.as_str() {
                pairs.insert((k.clone(), s.to_string()));
            }
            for e in val.as_array().into_iter().flatten() {
                if let Some(s) = e.as_str() {
                    pairs.insert((k.clone(), s.to_string()));
                }
            }
        }
        for (k, v) in pairs {
            *counts.entry(k).or_default().entry(v).or_insert(0) += 1;
        }
    }

    let mut out = serde_json::Map::new();
    for (k, vals) in counts {
        if only_key.is_some_and(|want| k != want) {
            continue;
        }
        let mut top: Vec<(String, usize)> = vals.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(20);
        out.insert(
            k,
            json!(top
                .into_iter()
                .map(|(v, n)| json!({ "value": v, "count": n }))
                .collect::<Vec<_>>()),
        );
    }
    Ok(json!({ "ok": true, "collection": name, "documents": documents, "fields": out }))
}

/// Test fixtures shared by the CLI and MCP tests: a temp vault, an offline
/// config pointing at it, and an index built through the real writer.
#[cfg(test)]
pub(crate) mod testutil {
    use keen_core::chunk::ChunkOptions;
    use keen_core::config::Config;
    use keen_core::writer::{index_collection, IndexMode, IndexPlan};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    pub struct Fixture {
        pub root: PathBuf,
        pub vault: PathBuf,
        pub index_dir: PathBuf,
        pub config_path: PathBuf,
        pub cfg: Config,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A vault with `files`, one offline collection `wiki` over it, and an
    /// optional second, never-built collection `empty`. Not indexed yet.
    pub fn fixture(tag: &str, files: &[(&str, &str)], with_unbuilt: bool) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "keen-cli-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let vault = root.join("vault");
        let index_dir = root.join("index");
        std::fs::create_dir_all(&vault).unwrap();
        for (rel, body) in files {
            let p = vault.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        }
        let mut toml = format!(
            "[provider]\nkind = \"none\"\n\n[[collections]]\nname = \"wiki\"\npath = {}\ninclude_by_default = true\n",
            serde_json::json!(vault)
        );
        if with_unbuilt {
            let other = root.join("other");
            std::fs::create_dir_all(&other).unwrap();
            toml.push_str(&format!("\n[[collections]]\nname = \"empty\"\npath = {}\n", serde_json::json!(other)));
        }
        let config_path = root.join("config.toml");
        std::fs::write(&config_path, toml).unwrap();
        let cfg = Config::load(&config_path).unwrap();
        Fixture { root, vault, index_dir, config_path, cfg }
    }

    /// Index `wiki` with small, heavily overlapping chunks.
    pub fn index(f: &Fixture) {
        let db = f.index_dir.join("collections").join("wiki.sqlite");
        let plan = IndexPlan {
            vault_root: Path::new(&f.vault),
            db_path: &db,
            collection: "wiki",
            scan: Default::default(),
            chunk: ChunkOptions {
                target_chars: 80,
                overlap_chars: 30,
                min_chars: 10,
                ..Default::default()
            },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let r = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(r.errors, 0, "{:?}", r.first_error);
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::{fixture, index};
    use super::*;

    fn lines_doc(n: usize) -> String {
        (1..=n).map(|i| format!("line {i:03} alpha beta gamma\n")).collect()
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn embed_budget_defaults_to_zero_and_respects_config_and_cli() {
        assert_eq!(embed_budget(false, None, 0), 0);
        assert_eq!(embed_budget(false, None, 5000), 5000);
        assert_eq!(embed_budget(false, Some(1), 5000), 1);
        assert_eq!(embed_budget(false, Some(0), 5000), 0);
        // `--embed-all` wins whatever `[index].embed_limit` says.
        assert_eq!(embed_budget(true, None, 5000), 0);
    }

    #[test]
    fn search_ranges_are_enforced() {
        assert!(validate_search("q", 1, 0, 0.0, &[]).is_ok());
        assert!(validate_search("q", 50, 3, 1.0, &s(&["a"; 8])).is_ok());
        for (limit, ctx, min, lex, want) in [
            (0, 1, 0.0, 0, "limit"),
            (51, 1, 0.0, 0, "limit"),
            (10, 4, 0.0, 0, "context_chunks"),
            (10, 1, 2.0, 0, "min_score"),
            (10, 1, -0.1, 0, "min_score"),
            (10, 1, f32::NAN, 0, "min_score"),
            (10, 1, 0.0, 9, "lex"),
        ] {
            let e = validate_search("q", limit, ctx, min, &vec!["x".to_string(); lex]).unwrap_err();
            assert!(format!("{e:#}").contains(want), "{want}: {e:#}");
        }
    }

    #[test]
    fn oversized_queries_and_hints_are_refused() {
        let long = "a".repeat(MAX_QUERY_BYTES + 1);
        let e = validate_search(&long, 10, 1, 0.0, &[]).unwrap_err();
        assert!(format!("{e:#}").contains("query must be at most"), "{e:#}");
        assert!(validate_search(&"a".repeat(MAX_QUERY_BYTES), 10, 1, 0.0, &[]).is_ok());

        let hint = "a".repeat(MAX_LEX_HINT_BYTES + 1);
        let e = validate_search("q", 10, 1, 0.0, &[hint]).unwrap_err();
        assert!(format!("{e:#}").contains("lex hint 0 must be at most"), "{e:#}");
        assert!(validate_search("q", 10, 1, 0.0, &["a".repeat(MAX_LEX_HINT_BYTES)]).is_ok());
    }

    #[test]
    fn get_ranges_are_enforced() {
        let ids = validate_get(s(&["a", "b", "a", " "]), None, None, None, None).unwrap();
        assert_eq!(ids, s(&["a", "b"]));
        // 60 ids that collapse to 50 distinct ones are fine.
        let many: Vec<String> = (0..60).map(|i| format!("ck_{}", i % 50)).collect();
        assert_eq!(validate_get(many, None, None, None, None).unwrap().len(), 50);
        let too_many: Vec<String> = (0..51).map(|i| format!("ck_{i}")).collect();
        assert!(validate_get(too_many, None, None, None, None).is_err());
        assert!(validate_get(vec![], Some("a.md"), Some(0), None, None).is_err());
        assert!(validate_get(vec![], Some("a.md"), None, Some(0), None).is_err());
        assert!(validate_get(vec![], Some("a.md"), None, Some(2001), None).is_err());
        assert!(validate_get(vec![], Some("a.md"), Some(1), Some(2000), None).is_ok());
        let e = validate_get(s(&["a"]), None, Some(1), None, None).unwrap_err();
        assert!(format!("{e:#}").contains("path lookups only"));
        assert!(validate_get(vec![], None, None, None, None).is_err());
        assert!(validate_get(s(&["a"]), Some("a.md"), None, None, None).is_err());
        // `max_bytes = 0` is refused with a message that names the field.
        let e = validate_get(s(&["a"]), None, None, None, Some(0)).unwrap_err();
        assert!(format!("{e:#}").contains("max_bytes must be >= 1, got 0"), "{e:#}");
        assert!(validate_get(s(&["a"]), None, None, None, Some(1)).is_ok());
    }

    #[test]
    fn offline_collections_get_placeholder_dims() {
        assert_eq!(storage_dims(0, false, "wiki").unwrap(), PLACEHOLDER_DIMS);
        assert_eq!(storage_dims(512, false, "wiki").unwrap(), 512);
        assert_eq!(storage_dims(512, true, "wiki").unwrap(), 512);
        let e = storage_dims(0, true, "wiki").unwrap_err();
        assert!(format!("{e:#}").contains("0 dimensions"), "{e:#}");
    }

    #[test]
    fn window_over_overlapping_chunks_returns_exact_unique_lines() {
        let doc = lines_doc(40);
        let f = fixture("window", &[("notes/long.md", &doc)], false);
        index(&f);

        // The fixture must really produce overlapping chunks, or this test
        // proves nothing about de-duplication.
        let plain = get(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), &[]).unwrap();
        let spans: usize = plain["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["line_end"].as_u64().unwrap() - c["line_start"].as_u64().unwrap() + 1) as usize)
            .sum();
        assert!(spans > 40, "chunks must overlap, spans={spans}");

        let file_lines: Vec<&str> = doc.lines().collect();
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), Some(1), Some(2000), None, &[]).unwrap();
        let chunks = v["chunks"].as_array().unwrap();
        assert_eq!(chunks.len(), 1, "{v}");
        let text = chunks[0]["text"].as_str().unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), file_lines);
        assert_eq!(v["window"]["total_lines"], 40);
        assert_eq!(v["window"]["line_end"], 40);
        assert_eq!(v["stale"], false);
        assert_eq!(v["collection"], "wiki");

        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), Some(7), Some(5), None, &[]).unwrap();
        let text = v["chunks"][0]["text"].as_str().unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), file_lines[6..11].to_vec());
        assert_eq!(v["chunks"][0]["line_start"], 7);
        assert_eq!(v["chunks"][0]["line_end"], 11);

        // Only max_lines: from defaults to 1. Only from_line: clipped at EOF.
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), None, Some(3), None, &[]).unwrap();
        assert_eq!(v["chunks"][0]["text"].as_str().unwrap().lines().count(), 3);
        assert_eq!(v["window"]["from_line"], 1);
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), Some(38), None, None, &[]).unwrap();
        assert_eq!(v["window"]["max_lines"], DEFAULT_WINDOW_LINES);
        assert_eq!(v["chunks"][0]["text"].as_str().unwrap().lines().collect::<Vec<_>>(), file_lines[37..].to_vec());

        let e = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), Some(41), None, None, &[]).unwrap_err();
        assert!(format!("{e:#}").contains("past the end"), "{e:#}");

        // A changed source file is reported, and the window shows the new text.
        std::fs::write(f.vault.join("notes/long.md"), lines_doc(41)).unwrap();
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("notes/long.md"), Some(41), Some(1), None, &[]).unwrap();
        assert_eq!(v["stale"], true);
        assert_eq!(v["chunks"][0]["text"], "line 041 alpha beta gamma");
    }

    #[test]
    fn crlf_lines_keep_their_endings() {
        let f = fixture("crlf", &[("a.md", "one\r\ntwo\r\nthree\r\n")], false);
        index(&f);
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("a.md"), Some(1), Some(2), None, &[]).unwrap();
        assert_eq!(v["chunks"][0]["text"], "one\r\ntwo\r");
        assert_eq!(v["window"]["total_lines"], 3);
    }

    #[test]
    fn window_handles_empty_single_line_and_last_line_edges() {
        let f = fixture(
            "window-edges",
            &[
                ("no-nl.md", "single line without newline"),
                ("with-nl.md", "single line with newline\n"),
                ("three.md", "first\nsecond\nthird"),
                ("empty.md", "seed\n"),
            ],
            false,
        );
        index(&f);
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("no-nl.md"), Some(1), Some(5), None, &[]).unwrap();
        assert_eq!(v["chunks"][0]["text"], "single line without newline");
        assert_eq!(v["window"]["total_lines"], 1);
        assert_eq!(v["window"]["line_end"], 1);

        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("with-nl.md"), Some(1), Some(1), None, &[]).unwrap();
        assert_eq!(v["chunks"][0]["text"], "single line with newline");
        assert_eq!(v["window"]["total_lines"], 1);

        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("three.md"), Some(3), Some(1), None, &[]).unwrap();
        assert_eq!(v["chunks"][0]["text"], "third");
        assert_eq!(v["window"]["total_lines"], 3);

        // Truncate an indexed file to empty: from_line 1 must be past EOF.
        std::fs::write(f.vault.join("empty.md"), "").unwrap();
        let e = get_windowed(&f.cfg, &f.index_dir, vec![], Some("empty.md"), Some(1), Some(1), None, &[]).unwrap_err();
        assert!(format!("{e:#}").contains("past the end"), "{e:#}");
    }

    #[test]
    fn a_window_refuses_oversized_or_non_regular_replacements() {
        let f = fixture("window-bounded", &[("a.md", "one\ntwo\n")], false);
        index(&f);
        let path = f.vault.join("a.md");
        let get = || get_windowed(&f.cfg, &f.index_dir, vec![], Some("a.md"), None, Some(1), None, &[]);
        std::fs::File::create(&path).unwrap().set_len(keen_core::writer::MAX_DOC_BYTES + 1).unwrap();
        let err = get().unwrap_err();
        assert!(format!("{err:#}").contains("byte limit"), "{err:#}");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = format!("{:#}", get().unwrap_err());
        assert!(err.contains("read source file"), "{err}");
        #[cfg(unix)]
        assert!(err.contains("regular file"), "{err}");
    }

    #[test]
    fn paths_that_are_not_indexed_documents_are_not_found() {
        let f = fixture("notfound", &[("a.md", "# A\n\nhello world\n")], false);
        index(&f);
        for p in ["nope.md", "../../etc/passwd", "/etc/passwd", "./a.md"] {
            for window in [None, Some(1)] {
                let e = get_windowed(&f.cfg, &f.index_dir, vec![], Some(p), window, None, None, &[]).unwrap_err();
                let msg = format!("{e:#}");
                assert!(msg.starts_with("not_found:") && msg.contains("wiki"), "{p}: {msg}");
            }
        }
        assert!(get(&f.cfg, &f.index_dir, vec![], Some("a.md"), &[]).is_ok());
    }

    #[test]
    fn unknown_collections_are_rejected_by_get() {
        let f = fixture("unknowncol", &[("a.md", "# A\n\nhello world\n")], false);
        index(&f);
        let e = get_windowed(&f.cfg, &f.index_dir, vec![], Some("a.md"), None, None, None, &s(&["nosuch"])).unwrap_err();
        assert!(format!("{e:#}").contains("unknown collection `nosuch`"), "{e:#}");
        assert!(get(&f.cfg, &f.index_dir, vec![], Some("a.md"), &s(&["wiki"])).is_ok());
    }

    #[test]
    fn ids_report_partial_and_total_misses() {
        let f = fixture("ids", &[("a.md", &lines_doc(10))], false);
        index(&f);
        let plain = get(&f.cfg, &f.index_dir, vec![], Some("a.md"), &[]).unwrap();
        let conn = keen_core::schema::open_ro(&f.index_dir.join("collections/wiki.sqlite")).unwrap();
        let id: String = conn
            .query_row("SELECT chunk_id FROM chunks WHERE path = 'a.md' ORDER BY seq LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert!(plain["chunks"].as_array().unwrap().len() > 1);

        let v = get(&f.cfg, &f.index_dir, vec![id.clone(), id.clone(), "ck_nope".into()], None, &[]).unwrap();
        assert_eq!(v["chunks"].as_array().unwrap().len(), 1, "duplicates collapse: {v}");
        assert_eq!(v["missing"], 1);
        assert_eq!(v["missing_ids"], json!(["ck_nope"]));

        let e = get(&f.cfg, &f.index_dir, s(&["ck_nope"]), None, &[]).unwrap_err();
        assert!(format!("{e:#}").starts_with("not_found:"), "{e:#}");
    }

    #[test]
    fn metadata_counts_documents_and_rejects_bad_collections() {
        let long = format!("---\ntags: [rust, cli]\nstatus: stable\n---\n{}", lines_doc(30));
        let f = fixture(
            "meta",
            &[("long.md", &long), ("short.md", "---\ntags: [rust]\n---\n# S\n\nshort note body here\n")],
            true,
        );
        index(&f);
        let v = metadata(&f.cfg, &f.index_dir, &json!({ "collection": "wiki" })).unwrap();
        assert_eq!(v["documents"], 2, "{v}");
        let tags = v["fields"]["tags"].as_array().unwrap();
        assert_eq!(tags[0], json!({ "value": "rust", "count": 2 }), "{v}");
        assert_eq!(v["fields"]["status"][0]["count"], 1, "{v}");

        let only = metadata(&f.cfg, &f.index_dir, &json!({ "collection": "wiki", "key": "status" })).unwrap();
        assert_eq!(only["fields"].as_object().unwrap().len(), 1);

        let e = metadata(&f.cfg, &f.index_dir, &json!({})).unwrap_err();
        assert!(format!("{e:#}").contains("collection is required"));
        let e = metadata(&f.cfg, &f.index_dir, &json!({ "collection": "nosuch" })).unwrap_err();
        assert!(format!("{e:#}").contains("unknown collection `nosuch` (configured: wiki, empty)"), "{e:#}");
        let e = metadata(&f.cfg, &f.index_dir, &json!({ "collection": "empty" })).unwrap_err();
        assert!(format!("{e:#}").contains("not built"), "{e:#}");
    }

    #[test]
    fn status_report_and_doctor_verdict_preserve_expected_shapes() {
        let f = fixture("status-doctor", &[("a.md", "# A\n\nhello world\n")], false);
        index(&f);
        let st = status_report(&f.cfg, &f.index_dir);
        assert_eq!(st["ok"], true);
        assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
        for key in [
            "ok",
            "version",
            "index_dir",
            "full_blood",
            "vectors_enabled",
            "reranker_enabled",
            "switches",
            "mechanisms",
            "capabilities",
            "collections",
            "orphans",
        ] {
            assert!(st.get(key).is_some(), "missing status key `{key}`: {st}");
        }

        let checks = doctor_checks(&f.cfg, &f.index_dir);
        let (mcp_doc, failed, degraded) = doctor_verdict(checks.clone(), None);
        assert_eq!((failed, degraded), (0, 0));
        assert_eq!(mcp_doc["ok"], true);
        assert_eq!(mcp_doc["status"], "ok");
        assert!(mcp_doc.get("smoke").is_none(), "MCP verdict omits smoke: {mcp_doc}");

        let (cli_doc, _, _) = doctor_verdict(checks, Some(Value::Null));
        assert_eq!(cli_doc.get("smoke"), Some(&Value::Null), "CLI verdict keeps smoke: {cli_doc}");

        let (deg_doc, df, dd) = doctor_verdict(
            vec![json!({ "component": "collection:w", "ok": true, "degraded": true, "detail": "lagging" })],
            None,
        );
        assert_eq!((df, dd), (0, 1));
        assert_eq!(deg_doc["ok"], true);
        assert_eq!(deg_doc["status"], "degraded");

        let (fail_doc, ff, fd) = doctor_verdict(
            vec![
                json!({ "component": "collection:w", "ok": false, "degraded": false, "detail": "missing" }),
                json!({ "component": "collection:x", "ok": true, "degraded": true, "detail": "lagging" }),
            ],
            None,
        );
        assert_eq!((ff, fd), (1, 1));
        assert_eq!(fail_doc["ok"], false);
        assert_eq!(fail_doc["status"], "failing");
    }

    #[test]
    fn doctor_checks_treats_large_wal_as_advisory_not_degraded() {
        let f = fixture("large-wal", &[("a.md", "# A\n\nhello world\n")], false);
        index(&f);
        let wal = f.index_dir.join("collections/wiki.sqlite-wal");
        let file = std::fs::File::create(&wal).unwrap();
        file.set_len(keen_core::diaglog::LARGE_WAL_BYTES + 4096).unwrap();

        let checks = doctor_checks(&f.cfg, &f.index_dir);
        let diag = checks
            .iter()
            .find(|c| c["component"] == "diagnostics")
            .unwrap();
        assert_eq!(diag["degraded"], false, "{diag}");
        assert_eq!(diag["large_wals"].as_array().unwrap().len(), 1, "{diag}");
        assert!(diag["detail"].as_str().unwrap().contains("large_wals=[wiki("), "{diag}");
        let (verdict, failed, degraded) = doctor_verdict(checks, None);
        assert_eq!((failed, degraded), (0, 0));
        assert_eq!(verdict["status"], "ok", "{verdict}");
    }

    #[test]
    fn doctor_checks_reports_tail_coverage_for_small_and_oversized_logs() {
        // Small log: full coverage, no truncation, plain `=` counts.
        let small = fixture("tail-small", &[("a.md", "# A\n\nhello world\n")], false);
        index(&small);
        keen_core::diaglog::record(
            &small.index_dir,
            keen_core::diaglog::LogEvent::new("warn", "slow_search")
                .with_collection("wiki"),
        );
        let checks = doctor_checks(&small.cfg, &small.index_dir);
        let diag = checks
            .iter()
            .find(|c| c["component"] == "diagnostics")
            .unwrap();
        let small_bytes = diag["log_bytes"].as_u64().unwrap();
        assert!(small_bytes > 0 && small_bytes < keen_core::diaglog::TAIL_READ_BYTES, "{diag}");
        assert_eq!(diag["tail_bytes_scanned"].as_u64().unwrap(), small_bytes, "{diag}");
        assert_eq!(diag["counts_24h_truncated"], false, "{diag}");
        let small_detail = diag["detail"].as_str().unwrap();
        assert!(small_detail.contains(&format!("tail_scanned={small_bytes},")), "{small_detail}");
        assert!(!small_detail.contains("[lower bound]"), "{small_detail}");

        // Oversized log: 800 events blow past 64 KiB -> tail capped, lower bound.
        let big = fixture("tail-big", &[("a.md", "# A\n\nhello world\n")], false);
        index(&big);
        for i in 0..800 {
            keen_core::diaglog::record(
                &big.index_dir,
                keen_core::diaglog::LogEvent::new("warn", "slow_search")
                    .with_collection("wiki")
                    .with_detail(format!("event-{i:04}-{}", "x".repeat(120))),
            );
        }
        let checks = doctor_checks(&big.cfg, &big.index_dir);
        let diag = checks
            .iter()
            .find(|c| c["component"] == "diagnostics")
            .unwrap();
        let big_bytes = diag["log_bytes"].as_u64().unwrap();
        assert!(big_bytes > keen_core::diaglog::TAIL_READ_BYTES, "{diag}");
        assert_eq!(
            diag["tail_bytes_scanned"].as_u64().unwrap(),
            keen_core::diaglog::TAIL_READ_BYTES,
            "{diag}"
        );
        assert_eq!(diag["counts_24h_truncated"], true, "{diag}");
        let big_detail = diag["detail"].as_str().unwrap();
        assert!(
            big_detail.contains(&format!(
                "tail_scanned={} [lower bound]",
                keen_core::diaglog::TAIL_READ_BYTES
            )),
            "{big_detail}"
        );
        assert!(big_detail.contains("requested>="), "{big_detail}");
    }

    /// Serialized byte length — the same currency `--max-bytes` enforces.
    fn jb(v: &Value) -> usize {
        json_bytes(v)
    }

    /// Every distinct chunk id of `path`, in seq order.
    fn chunk_ids(f: &super::testutil::Fixture, path: &str) -> Vec<String> {
        let conn = keen_core::schema::open_ro(&f.index_dir.join("collections/wiki.sqlite")).unwrap();
        let mut stmt = conn
            .prepare("SELECT chunk_id FROM chunks WHERE path = ?1 ORDER BY seq ASC")
            .unwrap();
        let rows = stmt.query_map([path], |r| r.get::<_, String>(0)).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    #[test]
    fn validate_get_rejects_zero_max_bytes() {
        let e = validate_get(s(&["a"]), None, None, None, Some(0)).unwrap_err();
        assert!(format!("{e:#}").contains("max_bytes must be >= 1, got 0"), "{e:#}");
        assert!(validate_get(s(&["a"]), None, None, None, Some(1)).is_ok());
        assert!(validate_get(vec![], Some("a.md"), None, None, Some(0)).is_err());
    }

    #[test]
    fn max_bytes_counts_real_utf8_bytes_not_characters() {
        // Heavy Chinese (3 bytes each) plus JSON-escaped quotes and newlines: the
        // serialized UTF-8 length is well over double the character count.
        let doc: String = (0..50)
            .map(|i| format!("第{i:02}行 中文内容测试：\"引号\"与换行\n"))
            .collect();
        let chars = doc.chars().count();
        let real = doc.len();
        assert!(real > chars * 2, "utf8 doc must dwarf char count: chars={chars} bytes={real}");
        let f = fixture("utf8-budget", &[("cn.md", &doc)], false);
        index(&f);

        // Budget strictly between the char count and the real byte length: a
        // character-count implementation would think everything fits.
        let budget = chars + (real - chars) / 2;
        assert!(budget > chars && budget < real, "budget={budget} chars={chars} bytes={real}");

        let v = get_windowed(
            &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(2000), Some(budget), &[],
        )
        .unwrap();
        assert!(jb(&v) <= budget, "response {} bytes > budget {budget}: {v}", jb(&v));
        assert_eq!(v["truncated"], true, "must truncate on byte count, not chars: {v}");
        assert!(v["next_line"].as_u64().unwrap() > 1, "{v}");
    }

    #[test]
    fn ids_truncation_does_not_report_unchecked_ids_as_missing() {
        let f = fixture("ids-cont", &[("a.md", &lines_doc(30))], false);
        index(&f);
        let ids = chunk_ids(&f, "a.md");
        assert!(ids.len() >= 3, "need a few chunks: {ids:?}");
        let (c1, c2) = (ids[0].clone(), ids[1].clone());
        let bad = "ck_after_the_cut".to_string();

        // Budget = exactly the page holding only c1 with a next_id=c2 shell.
        let single = get(&f.cfg, &f.index_dir, vec![c1.clone()], None, &[]).unwrap();
        let c1_chunks = single["chunks"].as_array().unwrap().clone();
        let shell = ids_payload(&c1_chunks, &[], Some((c2.as_str(), 2, None)));
        let budget = jb(&shell);

        let v = get_windowed(
            &f.cfg, &f.index_dir, vec![c1.clone(), c2.clone(), bad.clone()], None, None, None,
            Some(budget), &[],
        )
        .unwrap();
        assert!(jb(&v) <= budget, "{} > {budget}: {v}", jb(&v));
        assert_eq!(v["chunks"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["chunks"][0]["chunk_id"], c1);
        assert_eq!(v["truncated"], true, "{v}");
        assert_eq!(v["next_id"], c2, "{v}");
        assert_eq!(v["remaining"], 2, "{v}");
        // `bad` sits past the cut and must NOT be reported missing.
        assert_eq!(v["missing"], 0, "{v}");
        assert_eq!(v["missing_ids"], json!([]), "{v}");

        // Resume from next_id over the remaining ids; now the bad id is seen.
        let rest = get_windowed(
            &f.cfg, &f.index_dir, vec![c2.clone(), bad.clone()], None, None, None, None, &[],
        )
        .unwrap();
        assert_eq!(rest.get("truncated"), None, "no more truncation: {rest}");
        let got: Vec<&str> = rest["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["chunk_id"].as_str().unwrap())
            .collect();
        assert_eq!(got, vec![c2.as_str()], "{rest}");
        assert_eq!(rest["missing_ids"], json!([bad]), "{rest}");
    }

    #[test]
    fn first_chunk_too_big_yields_minimal_hint_or_clear_error() {
        // Long Chinese lines so one chunk's serialized text outweighs the hint.
        let doc: String = (0..4)
            .map(|_| format!("{}\n", "中文内容测试".repeat(20)))
            .collect();
        let f = fixture("first-chunk", &[("big.md", &doc)], false);
        index(&f);
        let c1 = chunk_ids(&f, "big.md")[0].clone();

        let single = get(&f.cfg, &f.index_dir, vec![c1.clone()], None, &[]).unwrap();
        let needed = jb(&single);
        let hint = format!("increase max_bytes to at least {needed} or fetch by path with from_line/max_lines");
        let minimal = ids_payload(&[], &[], Some((c1.as_str(), 1, Some((needed, hint.clone())))));
        let budget = jb(&minimal);
        assert!(budget < needed, "minimal ({budget}) must be smaller than full chunk ({needed})");

        let v = get_windowed(&f.cfg, &f.index_dir, vec![c1.clone()], None, None, None, Some(budget), &[])
            .unwrap();
        assert!(jb(&v) <= budget, "{} > {budget}: {v}", jb(&v));
        assert_eq!(v["chunks"], json!([]), "{v}");
        assert_eq!(v["truncated"], true, "{v}");
        assert_eq!(v["next_id"], c1, "{v}");
        assert_eq!(v["next_chunk_bytes"], json!(needed), "{v}");
        assert_eq!(v["hint"], json!(hint), "{v}");

        // A tiny budget cannot even fit the minimal hint response.
        let e = get_windowed(&f.cfg, &f.index_dir, vec![c1.clone()], None, None, None, Some(16), &[])
            .unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("max_bytes") && msg.contains("bytes"), "{msg}");
        assert!(msg.contains("too small"), "{msg}");
    }

    #[test]
    fn path_and_window_max_bytes_truncate_on_whole_units() {
        let doc: String = (1..=60)
            .map(|i| format!("第{i:02}行 中文测试内容 \"引号\" 与更多文字\n"))
            .collect();
        let f = fixture("path-bytes", &[("cn.md", &doc)], false);
        index(&f);

        // Path chunk mode: the returned chunks must be a prefix of the full set,
        // truncated with a resumable next_line, and never over budget.
        let full = get(&f.cfg, &f.index_dir, vec![], Some("cn.md"), &[]).unwrap();
        let full_texts: Vec<String> = full["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap().to_string())
            .collect();
        assert!(full_texts.len() > 1, "fixture must chunk into many blocks");

        let budget = 700usize;
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("cn.md"), None, None, Some(budget), &[])
            .unwrap();
        assert!(jb(&v) <= budget, "{} > {budget}: {v}", jb(&v));
        assert_eq!(v["truncated"], true, "{v}");
        let kept: Vec<String> = v["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap().to_string())
            .collect();
        assert!(kept.len() < full_texts.len(), "must actually truncate: {v}");
        assert_eq!(kept, full_texts[..kept.len()].to_vec(), "kept blocks must be a prefix");
        assert!(v["next_line"].as_u64().unwrap() >= 1, "{v}");

        // Window mode: each truncated window keeps whole lines and `next_line`
        // stitches the original back together.
        let mut from = 1usize;
        let mut collected = String::new();
        let mut guard = 0;
        loop {
            let w = get_windowed(
                &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(from), Some(60), Some(budget), &[],
            )
            .unwrap();
            assert!(jb(&w) <= budget, "{} > {budget}: {w}", jb(&w));
            let text = w["chunks"][0]["text"].as_str().unwrap();
            if !collected.is_empty() {
                collected.push('\n');
            }
            collected.push_str(text);
            if w["truncated"] != true {
                break;
            }
            let next = w["next_line"].as_u64().unwrap() as usize;
            assert!(next > from, "next_line must advance: {w}");
            from = next;
            guard += 1;
            assert!(guard < 500, "window loop did not converge");
        }
        let expected = doc.lines().collect::<Vec<_>>().join("\n");
        assert_eq!(collected, expected, "stitched windows must equal the original");
    }

    #[test]
    fn no_max_bytes_keeps_the_original_shape() {
        let f = fixture("no-budget", &[("a.md", &lines_doc(10))], false);
        index(&f);
        let ids = chunk_ids(&f, "a.md");

        // ids path: identical to the legacy `get`, and no cursor fields.
        let legacy = get(&f.cfg, &f.index_dir, ids.clone(), None, &[]).unwrap();
        let windowed = get_windowed(&f.cfg, &f.index_dir, ids, None, None, None, None, &[]).unwrap();
        assert_eq!(legacy, windowed, "None budget must equal legacy get");
        for key in ["truncated", "next_id", "remaining", "next_chunk_bytes"] {
            assert!(windowed.get(key).is_none(), "unexpected `{key}`: {windowed}");
        }

        // path chunk mode: no window/cursor fields.
        let p = get_windowed(&f.cfg, &f.index_dir, vec![], Some("a.md"), None, None, None, &[]).unwrap();
        for key in ["truncated", "next_line", "remaining"] {
            assert!(p.get(key).is_none(), "unexpected `{key}`: {p}");
        }

        // window mode: no truncation fields.
        let w = get_windowed(&f.cfg, &f.index_dir, vec![], Some("a.md"), Some(1), Some(5), None, &[]).unwrap();
        for key in ["truncated", "next_line"] {
            assert!(w.get(key).is_none(), "unexpected `{key}`: {w}");
        }
    }

    /// The reported `next_chunk_bytes` must be a budget that actually works.
    ///
    /// Every "first unit too big" branch prints `needed` and tells the caller to
    /// raise `max_bytes` to at least that. Re-requesting with exactly `needed`
    /// therefore has to succeed and include the unit the hint was about.
    /// `needed - 1` must still refuse it, so `needed` is the true threshold.
    #[test]
    fn next_chunk_bytes_hint_is_exact_and_resumable() {
        // ---- one-line window -------------------------------------------------
        let doc = format!("{}\n{}\n", "中文内容测试".repeat(25), "第二行同样是中文内容".repeat(20));
        let f = fixture("hint-window", &[("cn.md", &doc)], false);
        index(&f);

        // `max_lines = 1` over a multi-line file: the hint is the one-line page.
        // Pick a budget large enough for the minimal cursor shell (~260 B) but
        // smaller than the ~600 B first line.
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(1), Some(380), &[])
            .unwrap();
        assert_eq!(v["chunks"], json!([]), "{v}");
        assert_eq!(v["window"]["total_lines"], 2, "trailing newline must not inflate total_lines: {v}");
        let needed = v["next_chunk_bytes"].as_u64().unwrap() as usize;
        let hint = v["hint"].as_str().unwrap().to_string();
        assert!(hint.contains(&format!("at least {needed}")), "{v}");

        let ok = get_windowed(
            &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(1), Some(needed), &[],
        )
        .unwrap();
        assert!(jb(&ok) <= needed, "{} > {needed}: {ok}", jb(&ok));
        assert!(ok.get("truncated").is_none(), "single-line window fits without cursor: {ok}");
        assert_eq!(
            ok["chunks"][0]["line_start"], 1,
            "the hinted budget must serve the first line it reported: {ok}"
        );
        let too_small = get_windowed(
            &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(1), Some(needed - 1), &[],
        )
        .unwrap();
        assert_eq!(
            too_small["chunks"], json!([]),
            "needed-1 must still not fit the first line: {too_small}"
        );

        // ---- multi-line window ----------------------------------------------
        let v = get_windowed(&f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(5), Some(380), &[])
            .unwrap();
        let needed = v["next_chunk_bytes"].as_u64().unwrap() as usize;
        let ok = get_windowed(
            &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(5), Some(needed), &[],
        )
        .unwrap();
        assert!(jb(&ok) <= needed, "{} > {needed}: {ok}", jb(&ok));
        assert_eq!(ok["next_line"], 2, "multi-line window with 1-line budget resumes at line 2: {ok}");
        assert_eq!(ok["chunks"][0]["line_start"], 1, "{ok}");
        let too_small = get_windowed(
            &f.cfg, &f.index_dir, vec![], Some("cn.md"), Some(1), Some(5), Some(needed - 1), &[],
        )
        .unwrap();
        assert_eq!(too_small["chunks"], json!([]), "needed-1 must not fit: {too_small}");

        // ---- single-line file: no cursor past the end ------------------------
        let one = "唯一的这一行内容比较长，用来验证单行文件的游标。".repeat(12);
        let g = fixture("hint-single", &[("one.md", &one)], false);
        index(&g);
        let v = get_windowed(&g.cfg, &g.index_dir, vec![], Some("one.md"), Some(1), Some(5), Some(380), &[])
            .unwrap();
        assert_eq!(v["chunks"], json!([]), "{v}");
        assert_eq!(v["window"]["total_lines"], 1, "{v}");
        let needed = v["next_chunk_bytes"].as_u64().unwrap() as usize;
        let ok = get_windowed(
            &g.cfg, &g.index_dir, vec![], Some("one.md"), Some(1), Some(5), Some(needed), &[],
        )
        .unwrap();
        assert!(jb(&ok) <= needed, "{} > {needed}: {ok}", jb(&ok));
        assert!(
            ok.get("next_line").is_none() && ok.get("truncated").is_none(),
            "a single-line file served at needed has nowhere to resume: {ok}"
        );
        assert_eq!(ok["chunks"][0]["text"].as_str().unwrap(), one, "{ok}");
        let too_small = get_windowed(
            &g.cfg, &g.index_dir, vec![], Some("one.md"), Some(1), Some(5), Some(needed - 1), &[],
        )
        .unwrap();
        assert_eq!(too_small["chunks"], json!([]), "needed-1 must not fit: {too_small}");

        // ---- path-chunk mode -------------------------------------------------
        // Each line is ~380 UTF-8 bytes so even a single chunk is >500 bytes,
        // cleanly above the ~250 B minimal cursor shell and the 380 B test cap.
        let doc: String = (1..=12)
            .map(|i| format!("第{i:02}行 {} \"引号\"。\n", "中文测试内容预算校验".repeat(12)))
            .collect();
        let no_trail = "第一行\n第二行\n第三行";
        let h = fixture("hint-path", &[("cn.md", &doc), ("notrail.md", no_trail)], false);
        index(&h);
        let nt = get_windowed(&h.cfg, &h.index_dir, vec![], Some("notrail.md"), Some(1), Some(1), None, &[])
            .unwrap();
        assert_eq!(nt["window"]["total_lines"], 3, "no-trailing-newline file must count final line: {nt}");
        let v = get_windowed(&h.cfg, &h.index_dir, vec![], Some("cn.md"), None, None, Some(380), &[])
            .unwrap();
        assert_eq!(v["chunks"], json!([]), "{v}");
        let needed = v["next_chunk_bytes"].as_u64().unwrap() as usize;
        let ok = get_windowed(&h.cfg, &h.index_dir, vec![], Some("cn.md"), None, None, Some(needed), &[])
            .unwrap();
        assert!(jb(&ok) <= needed, "{} > {needed}: {ok}", jb(&ok));
        assert!(
            !ok["chunks"].as_array().unwrap().is_empty(),
            "the hinted budget must serve the first chunk: {ok}"
        );
        let too_small =
            get_windowed(&h.cfg, &h.index_dir, vec![], Some("cn.md"), None, None, Some(needed - 1), &[])
                .unwrap();
        assert_eq!(too_small["chunks"], json!([]), "needed-1 must not fit: {too_small}");

        // ---- ids mode --------------------------------------------------------
        let mut ids = chunk_ids(&h, "cn.md");
        ids.truncate(5);
        assert!(ids.len() >= 2, "fixture should produce multiple chunks: {ids:?}");
        let single = get(&h.cfg, &h.index_dir, vec![ids[0].clone()], None, &[]).unwrap();
        let full_value = single["chunks"][0].clone();
        let expected_needed = jb(&ids_payload(
            &[full_value],
            &[],
            Some((ids[1].as_str(), ids.len() - 1, None)),
        ));
        let v = get_windowed(&h.cfg, &h.index_dir, ids.clone(), None, None, None, Some(380), &[])
            .unwrap();
        assert_eq!(v["chunks"], json!([]), "{v}");
        let needed = v["next_chunk_bytes"].as_u64().unwrap() as usize;
        assert_eq!(needed, expected_needed, "{v}");
        assert!(jb(&v) <= 380, "{} > 380: {v}", jb(&v));
        let ok = get_windowed(&h.cfg, &h.index_dir, ids.clone(), None, None, None, Some(needed), &[])
            .unwrap();
        assert!(jb(&ok) <= needed, "{} > {needed}: {ok}", jb(&ok));
        assert_eq!(ok["chunks"].as_array().unwrap().len(), 1, "{ok}");
        let too_small =
            get_windowed(&h.cfg, &h.index_dir, ids.clone(), None, None, None, Some(needed - 1), &[])
                .unwrap();
        assert_eq!(too_small["chunks"], json!([]), "needed-1 must not fit: {too_small}");
    }

    /// The inline byte arithmetic must agree with a full serialization.
    ///
    /// `grow_shell` and `array_bytes` exist to avoid O(n²) re-serialization; if
    /// they ever drift from `serde_json`, a page could be admitted over budget.
    #[test]
    fn incremental_byte_accounting_matches_full_serialization() {
        // Sweep element counts including 0 and 10+: the digit width of
        // `"missing"` only changes at 10, so both sides of that boundary matter.
        for n in [0usize, 1, 9, 10, 11, 99, 100] {
            let chunks: Vec<Value> = (0..n)
                .map(|i| chunk_value(&format!("id{i}"), "wiki", "p.md".into(), None, None, 1, 2, "中".into()))
                .collect();
            let missing: Vec<String> = (0..n).map(|i| format!("gone{i}")).collect();
            let chunk_sum: usize = chunks.iter().map(elem_bytes).sum();
            let missing_sum: usize = missing.iter().map(|m| str_elem_bytes(m)).sum();
            for trunc in [None, Some(("resume", 7, None))] {
                let shell = json_bytes(&ids_payload(&[], &[], trunc.clone()));
                assert_eq!(
                    grow_shell(shell, missing.len(), chunks.len(), chunk_sum, missing_sum),
                    json_bytes(&ids_payload(&chunks, &missing, trunc.clone())),
                    "incremental accounting drifted at n={n}, trunc={trunc:?}"
                );
            }
            assert_eq!(array_bytes(0, 0), serde_json::to_vec(&json!([])).unwrap().len());
            let arr: Vec<Value> = chunks.clone();
            assert_eq!(
                array_bytes(arr.len(), arr.iter().map(elem_bytes).sum()),
                serde_json::to_vec(&arr).unwrap().len(),
                "array_bytes drifted at n={n}"
            );
        }
    }
}
