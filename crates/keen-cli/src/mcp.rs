//! stdio MCP server, built on the official `rmcp` SDK.
//!
//! Five tools, all `readOnlyHint: true`. There is deliberately no tool that can
//! index, write, or mutate anything: indexing is a CLI concern, and an agent
//! must not be able to make the index inconsistent with the vault.
//!
//! The SDK owns the protocol: framing, `initialize` and version negotiation,
//! notifications, and the JSON-RPC errors for unknown tools. This file owns the
//! tools. Each tool's input schema is generated from its argument struct, which
//! is also what deserializes the call, so the two cannot drift apart. Range
//! limits live in `helpers` and are advertised from the same constants.

use crate::helpers::{self, MAX_CONTEXT_CHUNKS, MAX_GET_IDS, MAX_LIMIT, MAX_WINDOW_LINES};
use anyhow::{anyhow, Result};
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::error::ErrorKind;
use clap::Parser;
use keen_core::config::{default_config_path, default_index_dir, Config};
use keen_core::search::{Engine, SearchRequest, SearchTextTooLong, MAX_LEX_HINTS};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{CallToolResult, JsonObject};
use rmcp::handler::server::tool::schema_for_input;
use rmcp::schemars::JsonSchema;
use rmcp::service::ServerInitializeError;
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// `main` forwards everything after the verb unparsed.
#[derive(Parser)]
#[command(name = "keen mcp", about = "Read-only MCP server over stdio", no_binary_name = true)]
struct McpArgs {
    /// Config file. Default: the per-user keen config.
    #[arg(long, value_parser = OsStringValueParser::new().map(PathBuf::from))]
    config: Option<PathBuf>,
    /// Directory holding the per-collection indexes. Default: the per-user index dir.
    #[arg(long, value_parser = OsStringValueParser::new().map(PathBuf::from))]
    index_dir: Option<PathBuf>,
}

fn resolve_paths(args: McpArgs) -> (PathBuf, PathBuf) {
    let config_path = args
        .config
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(default_config_path);
    let index_dir = args
        .index_dir
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(default_index_dir);
    (config_path, index_dir)
}

pub fn serve(argv: &[String]) -> Result<()> {
    let args = match McpArgs::try_parse_from(argv) {
        Ok(args) => args,
        Err(err) if err.kind() == ErrorKind::DisplayHelp => err.exit(),
        Err(err) => return Err(err.into()),
    };
    let (config_path, index_dir) = resolve_paths(args);
    let cfg = Config::load(&config_path)?;

    // One thread reads stdin for the whole session; the rest run tool calls.
    // The cap keeps a client that fires many calls at once from opening an
    // unbounded number of SQLite connections and embedding requests.
    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(8).enable_all().build()?;
    runtime.block_on(async {
        let service = match Keen::new(cfg, index_dir, config_path).serve(stdio()).await {
            Ok(service) => service,
            // stdin closed before the handshake finished: no client, nothing to serve.
            Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        service.waiting().await?;
        Ok(())
    })
}

#[derive(Clone)]
struct Keen {
    cfg: Arc<Config>,
    index_dir: Arc<PathBuf>,
    /// The config this session loaded. `keen_search` hands it to the detached
    /// refresh so the child indexes exactly the collections that were searched.
    config_path: Arc<PathBuf>,
    tool_router: ToolRouter<Self>,
}

#[tool_handler(
    router = self.tool_router,
    name = "keen",
    instructions = "Read-only hybrid retrieval over the Markdown vault. \
     Use keen_search to find passages, keen_get to read them, keen_metadata to \
     discover filterable fields. No tool writes the vault and no tool indexes \
     synchronously: keen_search answers from the current index immediately and \
     may start one detached `keen index --background` refresh, which is reported \
     in the `notes` of the response."
)]
impl ServerHandler for Keen {}

#[tool_router]
impl Keen {
    fn new(cfg: Config, index_dir: PathBuf, config_path: PathBuf) -> Self {
        Self {
            cfg: Arc::new(cfg),
            index_dir: Arc::new(index_dir),
            config_path: Arc::new(config_path),
            tool_router: Self::tool_router(),
        }
    }

    /// Run `f` off the async thread (SQLite and the embedding HTTP call block)
    /// and shape its outcome as a tool result: exactly one text block holding
    /// the whole JSON payload, mirrored in `structuredContent`.
    ///
    /// An earlier version appended a second text item holding only the
    /// degradation notes, so a client that displays the last `content` block
    /// showed `notes: lexical_or_fallback:wechat` and no hits at all. Notes
    /// belong inside the payload, where they are already serialized. A failure
    /// is `isError: true` with `{"ok": false, "error": ...}` so a broken query
    /// never looks like an empty result.
    async fn blocking<F>(&self, f: F) -> CallToolResult
    where
        F: FnOnce(&Config, &PathBuf, &PathBuf) -> Result<Value> + Send + 'static,
    {
        let (cfg, index_dir, config_path) =
            (self.cfg.clone(), self.index_dir.clone(), self.config_path.clone());
        let outcome = tokio::task::spawn_blocking(move || f(&cfg, &index_dir, &config_path))
            .await
            .map_err(|e| anyhow!("tool task failed: {e}"))
            .and_then(|r| r);
        match outcome {
            Ok(payload) => CallToolResult::structured(payload),
            Err(e) => CallToolResult::structured_error(json!({ "ok": false, "error": format!("{e:#}") })),
        }
    }

    #[tool(
        name = "keen_search",
        description = "Read-only hybrid retrieval over the Markdown memory vault (BM25F + optional vector + optional rerank). Returns ranked passages with path, heading, line range, score breakdown and a snippet, answered immediately from the current index. Pass view=\"files\" for a lightweight per-file list deduplicated by collection and path (no snippets, no neighbour hydration). It never writes the vault and never indexes synchronously; it may start one detached `keen index --background` refresh, reported in `notes` as `index_refresh:<collection>:...` plus one `index_refresh_reminder`.",
        input_schema = input_schema::<SearchArgs>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true)
    )]
    async fn keen_search(&self, args: JsonObject) -> CallToolResult {
        self.blocking(move |cfg, index_dir, config_path| search(cfg, index_dir, config_path, parse(args)?)).await
    }

    #[tool(
        name = "keen_get",
        description = "Read-only. Fetch indexed chunks by chunk id(s), or a document by its exact indexed vault-relative path (any other path is not_found). Without a window a path returns its indexed chunks, which overlap. With from_line and/or max_lines (path lookups only) it returns exactly one entry holding the exact lines from_line..from_line+max_lines-1 read from the current source file, clipped to the file (from_line defaults to 1, max_lines to 400, at most 2000), plus `window` {line_start, line_end, total_lines} and `stale: true` when the file changed since it was indexed. Pass max_bytes to cap the serialized UTF-8 size of the JSON: it keeps whole chunks/lines and adds `truncated: true` plus a resume cursor (`next_id` or `next_line`) when the full response would exceed the budget.",
        input_schema = input_schema::<GetArgs>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true)
    )]
    async fn keen_get(&self, args: JsonObject) -> CallToolResult {
        self.blocking(move |cfg, index_dir, _| get(cfg, index_dir, parse(args)?)).await
    }

    #[tool(
        name = "keen_status",
        description = "Per-collection index snapshot: document/chunk/vector counts, profile hash, build time. Read-only.",
        input_schema = input_schema::<EmptyArgs>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true)
    )]
    async fn keen_status(&self, args: JsonObject) -> CallToolResult {
        self.blocking(move |cfg, index_dir, _| {
            parse::<EmptyArgs>(args)?;
            status(cfg, index_dir)
        }).await
    }

    #[tool(
        name = "keen_doctor",
        description = "Health probe: credential readability, provider/reranker configuration, and whether each collection is built, readable and has content. Read-only.",
        input_schema = input_schema::<EmptyArgs>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true)
    )]
    async fn keen_doctor(&self, args: JsonObject) -> CallToolResult {
        self.blocking(move |cfg, index_dir, _| {
            parse::<EmptyArgs>(args)?;
            doctor(cfg, index_dir)
        }).await
    }

    #[tool(
        name = "keen_metadata",
        description = "Discover which frontmatter fields exist in a collection and their value distribution (counts are documents), so a filter can be written without guessing. Read-only.",
        input_schema = input_schema::<MetadataArgs>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true)
    )]
    async fn keen_metadata(&self, args: JsonObject) -> CallToolResult {
        self.blocking(move |cfg, index_dir, _| metadata(cfg, index_dir, parse(args)?)).await
    }
}

// Tool arguments. An absent or `null` argument is "not given"; a wrong JSON
// type is `invalid params` naming the argument, never a silent fallback to the
// default (`"limit": "5"` used to return 10 hits).

// A collection restriction: an array of names, or what a human types into a
// JSON field, a comma-separated string. Accepting only one shape meant a
// caller who passed the other silently got **every** collection, which is the
// opposite of what they asked for.
#[derive(Deserialize, JsonSchema)]
#[serde(untagged, expecting = "a string or an array of strings")]
#[schemars(crate = "rmcp::schemars", inline)]
enum Collections {
    Many(Vec<String>),
    One(String),
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
struct SearchArgs {
    /// Natural language or keyword query.
    #[schemars(required)]
    query: Option<String>,
    /// Restrict to these collections. Accepts an array or a comma-separated string. An unknown name is an error.
    collections: Option<Collections>,
    /// Alias of `collections` for a single collection name.
    collection: Option<Collections>,
    /// Maximum hits. Default: the configured [search].limit (10 unless configured).
    #[serde(default, deserialize_with = "uint")]
    #[schemars(range(min = 1, max = MAX_LIMIT))]
    limit: Option<usize>,
    /// Drop results below this normalized score (0..1). Default: the configured [search].min_score.
    #[schemars(range(min = 0, max = 1))]
    min_score: Option<f32>,
    /// Metadata filter, e.g. status == 'stable' && tag == 'rust'. Supports == != > >= < <= contains startswith and `field between 'A'..'B'`.
    filter: Option<String>,
    /// Attach this many neighbouring chunks per hit. Default: the configured [search].context_chunks (1 unless configured).
    #[serde(default, deserialize_with = "uint")]
    #[schemars(range(min = 0, max = MAX_CONTEXT_CHUNKS))]
    context_chunks: Option<usize>,
    /// Force rerank on/off. Omit to use the configured default.
    rerank: Option<bool>,
    /// Include per-stage score breakdown and routing timings. Default false.
    explain: Option<bool>,
    /// Optional explicit lexical sub-queries (caller-supplied query expansion: synonyms, translations, spellings). Each runs as its own BM25F query.
    #[schemars(length(max = MAX_LEX_HINTS))]
    lex: Option<Vec<String>>,
    /// Retrieval mode: `hybrid` (default: BM25F + vector + rerank) or `lexical` (pure BM25F: no query embedding, no rerank).
    mode: Option<String>,
    /// Override `[search].full_blood` for this call. `true` respects explicit `reranker.enabled = false`. Set `rerank = true` to request reranking for this call.
    full_blood: Option<bool>,
    /// Result view: `hits` (default, with snippets and neighbours) or `files` (lightweight per-file list deduplicated by collection and path, skipping snippet and neighbour hydration).
    view: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
struct GetArgs {
    /// Chunk ids from keen_search hits; duplicates collapse. Ids that do not exist are listed in `missing_ids`; if none exists the call fails with not_found.
    #[schemars(length(max = MAX_GET_IDS))]
    ids: Option<Vec<String>>,
    /// Exact vault-relative path of an indexed document, as returned in search hits.
    path: Option<String>,
    /// Restrict to these collections. Accepts an array or a comma-separated string. An unknown name is an error.
    collections: Option<Collections>,
    /// Alias of `collections` for a single collection name. Default: every configured collection.
    collection: Option<Collections>,
    /// Path lookups only: first file line of the window (1-based). Default 1 when max_lines is given.
    #[serde(default, deserialize_with = "uint")]
    #[schemars(range(min = 1))]
    from_line: Option<usize>,
    /// Path lookups only: number of file lines in the window. Default 400 when from_line is given.
    #[serde(default, deserialize_with = "uint")]
    #[schemars(range(min = 1, max = MAX_WINDOW_LINES))]
    max_lines: Option<usize>,
    /// Maximum serialized UTF-8 bytes for the logical JSON response. Truncates whole chunks or lines with a resume cursor when exceeded.
    #[serde(default, deserialize_with = "uint")]
    #[schemars(range(min = 1))]
    max_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
struct MetadataArgs {
    #[schemars(required)]
    collection: Option<String>,
    /// Optional: only report this key.
    key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
struct EmptyArgs {}

/// The tool's `inputSchema`, generated from its argument struct.
///
/// Every argument is optional or lenient about `null`, so the generator marks
/// each as nullable (`"type": ["integer", "null"]`), adds a `"default": null`
/// and a non-standard `"format": "uint"`. That is accurate but triples the
/// size of `tools/list` and trips up schema validators in some clients, so the
/// per-argument schemas are reduced to the plain form: `"type": "integer"`.
fn input_schema<T: JsonSchema + 'static>() -> Arc<JsonObject> {
    let mut schema = (*schema_for_input::<T>().expect("an argument struct is a JSON object schema")).clone();
    if let Value::Object(properties) = schema.entry("properties".to_owned()).or_insert_with(|| json!({})) {
        properties.values_mut().for_each(plain);
    }
    Arc::new(schema)
}

fn plain(property: &mut Value) {
    let Value::Object(p) = property else { return };
    p.remove("default");
    p.remove("format");
    if let Some(Value::Array(types)) = p.get_mut("type") {
        types.retain(|t| t != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            p.insert("type".into(), only);
        }
    }
    if let Some(Value::Array(variants)) = p.get_mut("anyOf") {
        variants.retain(|v| v != &json!({ "type": "null" }));
        if let [Value::Object(only)] = variants.as_slice() {
            let only = only.clone();
            p.remove("anyOf");
            for (k, v) in only {
                p.entry(k).or_insert(v);
            }
        }
    }
}

/// Deserialize tool arguments, naming the offending argument on failure.
fn parse<T: DeserializeOwned>(args: JsonObject) -> Result<T> {
    serde_path_to_error::deserialize(Value::Object(args)).map_err(bad)
}

fn bad(msg: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("invalid params: {msg}")
}

/// A non-negative integer. `5.0` counts, as JSON Schema `integer` says it
/// should; `5.5`, `-1` and `"5"` are errors.
fn uint<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    let Some(n) = Option::<serde_json::Number>::deserialize(d)? else {
        return Ok(None);
    };
    n.as_u64()
        .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64))
        .and_then(|u| usize::try_from(u).ok())
        .map(Some)
        .ok_or_else(|| D::Error::custom(format!("must be a non-negative integer, got {n}")))
}

/// Merge `collections` and `collection` into one ordered, de-duplicated list.
fn collection_names(given: [Option<Collections>; 2]) -> Result<Vec<String>> {
    let explicit = given.iter().any(Option::is_some);
    let mut out: Vec<String> = Vec::new();
    for part in given.into_iter().flatten().flat_map(|c| match c {
        Collections::Many(v) => v,
        Collections::One(s) => vec![s],
    }) {
        for name in part.split(',').map(str::trim) {
            if !name.is_empty() && !out.iter().any(|o| o == name) {
                out.push(name.to_string());
            }
        }
    }
    if explicit && out.is_empty() {
        return Err(bad("collections must name at least one collection"));
    }
    Ok(out)
}

fn search(cfg: &Config, index_dir: &Path, config_path: &Path, a: SearchArgs) -> Result<Value> {
    let query = a.query.unwrap_or_default();
    if query.trim().is_empty() {
        return Err(bad("query is required"));
    }
    let limit = a.limit.unwrap_or(cfg.search.limit);
    let context_chunks = a.context_chunks.unwrap_or(cfg.search.context_chunks);
    let min_score = a.min_score.unwrap_or(cfg.search.min_score);
    let lex_hints = a.lex.unwrap_or_default();
    let mode = match a.mode.as_deref() {
        Some(raw) => keen_core::switches::Mode::parse(raw).map_err(|e| bad(format!("{e:#}")))?,
        None => keen_core::switches::Mode::Hybrid,
    };
    let view = match a.view.as_deref() {
        Some(raw) => keen_core::model::SearchView::parse(raw).map_err(|e| bad(format!("{e:#}")))?,
        None => keen_core::model::SearchView::Hits,
    };
    if mode == keen_core::switches::Mode::Lexical && a.rerank == Some(true) {
        return Err(bad("mode `lexical` cannot be combined with rerank = true"));
    }
    helpers::validate_search(limit, context_chunks, min_score, lex_hints.len()).map_err(bad)?;
    let engine = Engine::with_config_path(cfg, index_dir.to_path_buf(), config_path.to_path_buf());
    let response = engine.search(&SearchRequest {
        query: &query,
        collections: collection_names([a.collections, a.collection])?,
        limit,
        min_score,
        filter: a.filter,
        context_chunks,
        rerank: a.rerank,
        explain: a.explain.unwrap_or(false),
        lex_hints,
        mode,
        mode_explicit: a.mode.is_some(),
        view,
        full_blood: a.full_blood,
    }).map_err(|e| if e.is::<SearchTextTooLong>() { bad(e) } else { e })?;
    Ok(serde_json::to_value(&response)?)
}

fn get(cfg: &Config, index_dir: &Path, a: GetArgs) -> Result<Value> {
    let request = helpers::validate_get(
        a.ids.unwrap_or_default(), a.path.as_deref(), a.from_line, a.max_lines, a.max_bytes,
        "either ids or path is required",
    ).map_err(bad)?;
    request.fetch(cfg, index_dir, &collection_names([a.collections, a.collection])?)
}

/// Same payload as `keen status`: the CLI and the MCP tool are one report, so a
/// capability that is off or degraded cannot look healthy to one caller and
/// broken to the other.
fn status(cfg: &Config, index_dir: &Path) -> Result<Value> {
    Ok(helpers::status_report(cfg, index_dir))
}

fn doctor(cfg: &Config, index_dir: &Path) -> Result<Value> {
    let checks = helpers::doctor_checks(cfg, index_dir);
    let (payload, _, _) = helpers::doctor_verdict(checks, None);
    Ok(payload)
}

fn metadata(cfg: &Config, index_dir: &Path, a: MetadataArgs) -> Result<Value> {
    let collection = a.collection.as_deref().map(str::trim).filter(|c| !c.is_empty())
        .ok_or_else(|| bad("collection is required"))?;
    helpers::metadata(cfg, index_dir, collection, a.key.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> JsonObject {
        v.as_object().expect("an object").clone()
    }

    fn limit(v: Value) -> Result<Option<usize>> {
        Ok(parse::<SearchArgs>(args(json!({ "query": "q", "limit": v })))?.limit)
    }

    #[test]
    fn integers_may_be_written_as_whole_floats() {
        assert_eq!(limit(json!(5)).unwrap(), Some(5));
        assert_eq!(limit(json!(5.0)).unwrap(), Some(5));
        assert_eq!(limit(json!(null)).unwrap(), None);
        assert_eq!(parse::<SearchArgs>(args(json!({ "query": "q" }))).unwrap().limit, None);
        for bad in [json!(5.5), json!(-1), json!(-1.0), json!("5"), json!(true), json!([5])] {
            let e = limit(bad.clone()).unwrap_err().to_string();
            assert!(e.starts_with("invalid params: limit: "), "{bad}: {e}");
        }
    }

    #[test]
    fn view_accepts_files_and_hits_and_refuses_anything_else() {
        // Absent means the default `hits` projection.
        assert_eq!(parse::<SearchArgs>(args(json!({ "query": "q" }))).unwrap().view, None);
        // Both spellings parse through to the resolved view enum.
        for (raw, want) in [
            ("files", keen_core::model::SearchView::Files),
            ("hits", keen_core::model::SearchView::Hits),
            ("  Files  ", keen_core::model::SearchView::Files),
        ] {
            let a = parse::<SearchArgs>(args(json!({ "query": "q", "view": raw }))).unwrap();
            let view = match a.view.as_deref() {
                Some(v) => keen_core::model::SearchView::parse(v).unwrap(),
                None => keen_core::model::SearchView::Hits,
            };
            assert_eq!(view, want, "{raw}");
        }
        // An unknown view is an `invalid params` error naming the bad value.
        let cfg = Config::default();
        let dir = PathBuf::new();
        let config_path = PathBuf::from("config.toml");
        let e = search(&cfg, &dir, &config_path, parse(args(json!({ "query": "q", "view": "invalid" }))).unwrap())
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("invalid params: "), "{e}");
        assert!(e.contains("view") && e.contains("invalid"), "{e}");
    }

    #[test]
    fn max_bytes_accepts_positive_ints_and_refuses_zero_and_non_ints() {
        let bytes = |v: Value| -> Result<Option<usize>> {
            Ok(parse::<GetArgs>(args(json!({ "ids": ["a"], "max_bytes": v })))?.max_bytes)
        };
        assert_eq!(bytes(json!(1024)).unwrap(), Some(1024));
        assert_eq!(bytes(json!(1024.0)).unwrap(), Some(1024));
        assert_eq!(bytes(json!(null)).unwrap(), None);
        assert_eq!(parse::<GetArgs>(args(json!({ "ids": ["a"] }))).unwrap().max_bytes, None);
        // `0` parses (a non-negative integer) and is refused later by
        // `helpers::validate_get`, surfacing as `invalid params`.
        let cfg = Config::default();
        let dir = PathBuf::new();
        let e = get(&cfg, &dir, parse(args(json!({ "ids": ["a"], "max_bytes": 0 }))).unwrap())
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("invalid params: "), "{e}");
        assert!(e.contains("max_bytes"), "{e}");
        // Non-integers are rejected at deserialization time.
        for bad in [json!(-1), json!(5.5), json!("10"), json!(true), json!([10])] {
            let e = bytes(bad.clone()).unwrap_err().to_string();
            assert!(e.starts_with("invalid params: max_bytes: "), "{bad}: {e}");
        }
    }

    #[test]
    fn collections_accept_both_spellings_and_both_shapes() {
        let names = |v: Value| -> Result<Vec<String>> {
            let a = parse::<GetArgs>(args(v))?;
            collection_names([a.collections, a.collection])
        };
        assert_eq!(names(json!({ "collections": ["wiki", "brain"] })).unwrap(), ["wiki", "brain"]);
        assert_eq!(names(json!({ "collections": "wiki, brain" })).unwrap(), ["wiki", "brain"]);
        assert_eq!(names(json!({ "collection": "sessions" })).unwrap(), ["sessions"]);
        assert_eq!(names(json!({ "collection": ["sessions"] })).unwrap(), ["sessions"]);
        assert_eq!(names(json!({ "collections": ["a", "b,a"], "collection": "c,b" })).unwrap(), ["a", "b", "c"]);
        assert!(names(json!({})).unwrap().is_empty());
        assert!(names(json!({ "collections": null, "collection": null })).unwrap().is_empty());
        assert!(names(json!({ "collections": null, "collection": "" })).is_err());
        assert!(names(json!({ "collections": [] })).is_err());
        // Any other shape is an error, never "every collection".
        for bad in [json!({ "collections": 3 }), json!({ "collections": ["wiki", 3] }), json!({ "collection": {} })] {
            let e = names(bad.clone()).unwrap_err().to_string();
            assert!(e.starts_with("invalid params: ") && e.contains("a string or an array of strings"), "{bad}: {e}");
        }
    }

    #[test]
    fn required_arguments_report_themselves_by_name() {
        let e = |r: Result<Value>| r.unwrap_err().to_string();
        let cfg = Config::default();
        let dir = PathBuf::new();
        assert_eq!(e(metadata(&cfg, &dir, parse(args(json!({}))).unwrap())), "invalid params: collection is required");
        let config_path = PathBuf::from("config.toml");
        assert_eq!(
            e(search(&cfg, &dir, &config_path, parse(args(json!({ "query": " " }))).unwrap())),
            "invalid params: query is required"
        );
    }

    #[test]
    fn empty_cli_paths_fall_back_to_defaults() {
        let empty = McpArgs::try_parse_from(["--config", "", "--index-dir", ""]).unwrap();
        let (cfg, idx) = resolve_paths(empty);
        assert_eq!(cfg, default_config_path());
        assert_eq!(idx, default_index_dir());

        let explicit = McpArgs::try_parse_from(["--config", "/tmp/c.toml", "--index-dir", "/tmp/idx"]).unwrap();
        let (cfg, idx) = resolve_paths(explicit);
        assert_eq!(cfg, PathBuf::from("/tmp/c.toml"));
        assert_eq!(idx, PathBuf::from("/tmp/idx"));
    }
}
