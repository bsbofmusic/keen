//! `keen` command line interface.
//!
//! Six verbs, and no others:
//!   index   build/refresh the derived index (the only writer)
//!   search  query
//!   get     fetch chunk text by id or by path
//!   status  per-collection snapshot
//!   doctor  health probe + optional smoke query
//!   mcp     stdio MCP server
//!
//! Everything prints JSON on stdout. Nothing here ever writes to the vault.

use anyhow::{anyhow, bail, Result};
use keen_core::config::{default_config_path, default_index_dir, Config};
use keen_core::search::{Engine, SearchRequest};
use keen_core::writer::{index_collection, IndexPlan};
use keen_core::{chunk::ChunkOptions, scan::ScanOptions};
use serde_json::{json, Value};
use std::path::PathBuf;

mod helpers;
mod mcp;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        std::process::exit(2);
    }
    let result = match args[0].as_str() {
        "index" => cmd_index(&args[1..]),
        "search" => cmd_search(&args[1..]),
        "get" => cmd_get(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "doctor" => cmd_doctor(&args[1..]),
        "miss" => cmd_miss(&args[1..]),
        "mcp" => mcp::serve(&args[1..]),
        "--version" | "-V" | "version" => {
            println!("{}", json!({ "name": "keen", "version": env!("CARGO_PKG_VERSION") }));
            Ok(())
        }
        "--help" | "-h" | "help" => {
            print_usage();
            Ok(())
        }
        other => {
            print_usage();
            Err(anyhow!("unknown command `{other}`"))
        }
    };

    if let Err(err) = result {
        let payload = json!({
            "ok": false,
            "error": format!("{err:#}"),
        });
        eprintln!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        std::process::exit(1);
    }
}

fn print_usage() {
    eprintln!(
        "keen {} — read-only hybrid retrieval over Markdown\n\
         \n\
         USAGE:\n\
         \x20 keen index   [--config PATH] [--collection NAME|all] [--json]\n\
         \x20 keen search  --query TEXT [--collections a,b] [--limit N] [--filter EXPR]\n\
         \x20             [--min-score F] [--context-chunks N] [--rerank on|off] [--explain]\n\
         \x20             [--lex TEXT]...   (repeatable; each value is one lexical hint)\n\
         \x20 keen get     --ids id1,id2 | --path P [--from-line N] [--max-lines N]\n\
         \x20             [--collections a,b]\n\
         \x20 keen status  [--json]\n\
         \x20 keen doctor  [--smoke-query TEXT] [--json]   (exits 1 when a check fails)\n\
         \x20 keen miss    --query TEXT --path REL/PATH [--filter EXPR]\n\
         \x20 keen mcp     [--config PATH] [--index-dir DIR]\n\
         \n\
         search defaults (limit, min-score, context-chunks) come from [search] in the config.\n\
         Every command prints JSON. `keen` never writes to the vault.\n",
        env!("CARGO_PKG_VERSION")
    );
}

// ---------------------------------------------------------------- arg parsing

/// Parsed flags for one verb.
///
/// Two rules, both learned from a real failure:
///
/// 1. **Every flag a verb accepts is declared.** An undeclared flag is a hard
///    error, never a silent no-op. `keen search --collection wiki` used to parse
///    cleanly, ignore the filter, and search all six collections — a wrong
///    answer that looks like a right one.
/// 2. **Repeatable flags accumulate.** `--collections a --collections b` and
///    `--collections a,b` mean the same thing, so a caller never has to know
///    which spelling the implementation happened to pick. `--collection` and
///    `--collections` are aliases because `keen index` uses the singular and
///    `keen search` the plural; making the caller remember that is a trap.
#[derive(Debug)]
struct Args {
    flags: std::collections::HashMap<String, Vec<String>>,
    switches: std::collections::HashSet<String>,
    /// Which flags this invocation is allowed to see.
    known: &'static [&'static str],
}

/// Flags that take no value.
const SWITCHES: &[&str] = &["json", "explain", "force", "dry-run"];

impl Args {
    fn parse(argv: &[String], known: &'static [&'static str]) -> Result<Self> {
        let _ = known;
        let mut flags: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut switches = std::collections::HashSet::new();
        let mut i = 0usize;
        while i < argv.len() {
            let a = &argv[i];
            if !a.starts_with("--") {
                bail!("unexpected positional argument `{a}` (expected --flag VALUE)");
            }
            let raw = a.trim_start_matches("--").to_string();
            if raw.is_empty() {
                bail!("empty flag name");
            }
            let (key, inline) = match raw.split_once('=') {
                Some((k, v)) => (normalize(k).to_string(), Some(v.to_string())),
                None => (normalize(&raw).to_string(), None),
            };
            if !known.contains(&key.as_str()) {
                let mut hint = known.to_vec();
                hint.sort_unstable();
                bail!(
                    "unknown flag `--{}`. This verb accepts: {}",
                    raw,
                    hint.iter().map(|k| format!("--{k}")).collect::<Vec<_>>().join(", ")
                );
            }
            if SWITCHES.contains(&key.as_str()) {
                if inline.is_some() {
                    bail!("`--{key}` is a switch and takes no value");
                }
                switches.insert(key);
                i += 1;
                continue;
            }
            match inline {
                // `--flag=value` consumes exactly one argv entry.
                Some(v) => {
                    flags.entry(key).or_default().push(v);
                    i += 1;
                }
                None => {
                    let Some(v) = argv.get(i + 1) else {
                        bail!("flag --{key} requires a value");
                    };
                    // A following flag is a missing value, not a value that
                    // happens to start with `--`.
                    if v.starts_with("--") && v.len() > 2 {
                        bail!("flag --{key} requires a value (found `{v}`)");
                    }
                    flags.entry(key).or_default().push(v.clone());
                    i += 2;
                }
            }
        }
        Ok(Self { flags, switches, known })
    }

    /// Last value wins. Used for single-valued flags.
    fn get(&self, key: &str) -> Option<&str> {
        self.flags.get(key).and_then(|v| v.last()).map(|s| s.as_str())
    }

    /// Every value, any spelling, split on commas. Used for list flags.
    ///
    /// `--collection a,b --collections c` and `--collections a --collections b`
    /// both yield `[a, b, c]`-style sets with duplicates removed, so a repeated
    /// or aliased flag can never silently narrow *or* silently widen a search.
    fn list(&self, keys: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for keyspec in keys {
            for v in self.flags.get(*keyspec).into_iter().flatten() {
                for part in v.split(',') {
                    let t = part.trim();
                    if !t.is_empty() && !out.iter().any(|x| x == t) {
                        out.push(t.to_string());
                    }
                }
            }
        }
        out
    }

    /// Every value of a repeatable flag, verbatim: no comma splitting, because
    /// a value such as a lexical hint may itself contain commas.
    fn values(&self, key: &str) -> Vec<String> {
        self.flags.get(key).cloned().unwrap_or_default()
    }

    /// A non-negative integer flag. A value that does not parse is an error
    /// naming the flag: `--limit abc` used to fall back to the default and
    /// look like a successful run.
    fn get_opt_usize(&self, key: &str) -> Result<Option<usize>> {
        self.get(key)
            .map(|s| {
                s.trim()
                    .parse::<usize>()
                    .map_err(|_| anyhow!("invalid value `{s}` for --{key}: expected a non-negative integer"))
            })
            .transpose()
    }

    fn get_usize(&self, key: &str, default: usize) -> Result<usize> {
        Ok(self.get_opt_usize(key)?.unwrap_or(default))
    }

    fn get_f32(&self, key: &str, default: f32) -> Result<f32> {
        let Some(s) = self.get(key) else { return Ok(default) };
        match s.trim().parse::<f32>() {
            Ok(v) if v.is_finite() => Ok(v),
            _ => bail!("invalid value `{s}` for --{key}: expected a finite number"),
        }
    }

    fn switch(&self, key: &str) -> bool {
        let _ = self.known;
        self.switches.contains(key)
    }
}

/// Flag aliases that mean the same thing on every verb.
///
/// `collection` / `collections` / `collection(s)` all name the same set; the
/// engine only ever wanted "which collections", so accepting every spelling is
/// correct rather than lenient.
fn normalize(key: &str) -> &str {
    match key {
        "collection" | "collections" | "collection(s)" => "collections",
        other => other,
    }
}

fn load_config(args: &Args) -> Result<(Config, PathBuf)> {
    let path = args
        .get("config")
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let cfg = Config::load(&path)?;
    let index = args
        .get("index-dir")
        .map(PathBuf::from)
        .unwrap_or_else(default_index_dir);
    Ok((cfg, index))
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

// ------------------------------------------------------------------- commands

/// Flags `keen index` accepts.
const INDEX_FLAGS: &[&str] = &["config", "index-dir", "collections", "json"];

fn cmd_index(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, INDEX_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;

    // `all` is a keyword, not a collection name; keep it spelled the same way
    // on every verb even though `search` has no use for it.
    let requested = args.list(&["collections"]);
    let names: Vec<String> = if requested.is_empty() {
        cfg.default_collections()
    } else if requested.iter().any(|n| n == "all") {
        cfg.collections.iter().map(|c| c.name.clone()).collect()
    } else {
        requested
    };
    if names.is_empty() {
        bail!("no collections to index");
    }

    let embedder = keen_core::provider::Embedder::from_config(&cfg)?;
    let mut reports = Vec::new();

    for name in &names {
        let Some(c) = cfg.collection(name) else {
            bail!("unknown collection `{name}`");
        };
        // Offline mode (`[provider] kind = "none"`) and `embed = false` store
        // no vectors, so they need no real dimension; only a collection that
        // will actually be embedded must resolve one.
        let dims = helpers::storage_dims(cfg.dims_for(c), embedder.is_some() && c.embed, name)?;
        let vault = PathBuf::from(&c.path);
        if !vault.is_dir() {
            bail!("collection `{name}` path is not a directory: {}", c.path);
        }
        let db = index_dir.join("collections").join(format!("{name}.sqlite"));

        let scan = ScanOptions {
            include_prefixes: c.include_prefixes.clone(),
            exclude_prefixes: c.exclude_prefixes.clone(),
            latest_release_only: c.latest_release_only,
        };
        let embed_pass = match (&embedder, c.embed) {
            (Some(e), true) => Some(keen_core::writer::EmbedPass {
                embedder: e,
                dims,
                quant: &c.quantization,
                concurrency: cfg.provider.concurrency,
                max_pending: 0,
            }),
            _ => None,
        };
        let model_owned = embedder
            .as_ref()
            .map(|e| e.model_id().to_string())
            .unwrap_or_default();
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: name,
            scan,
            chunk: ChunkOptions::default(),
            dims,
            quant: &c.quantization,
            provider_id: if embedder.is_some() { "openai-compatible" } else { "none" },
            model_id: &model_owned,
            embed: embed_pass,
        };

        let report = index_collection(&plan)?;
        reports.push(json!({
            "collection": name,
            "db": db.display().to_string(),
            "scanned": report.scanned,
            "indexed": report.indexed,
            "updated": report.updated,
            "unchanged": report.unchanged,
            "removed": report.removed,
            "chunks_written": report.chunks_written,
            "chunks_reused": report.chunks_reused,
            "embedded": report.embedded,
            "errors": report.errors,
            "first_error": report.first_error,
        }));
    }

    print_json(&json!({ "ok": true, "reports": reports }));
    Ok(())
}

/// Flags `keen search` accepts. `--collection` and `--collections` are the
/// same flag; the parser normalizes both before validation.
const SEARCH_FLAGS: &[&str] = &[
    "config", "index-dir", "query", "collections", "limit", "min-score",
    "filter", "context-chunks", "rerank", "explain", "json", "lex",
];

fn cmd_search(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, SEARCH_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;
    let query = args.get("query").unwrap_or("").to_string();
    if query.trim().is_empty() {
        bail!("--query is required");
    }
    let collections = args.list(&["collections"]);
    let rerank = parse_rerank(args.get("rerank"))?;
    let limit = args.get_usize("limit", cfg.search.limit)?;
    let min_score = args.get_f32("min-score", cfg.search.min_score)?;
    let context_chunks = args.get_usize("context-chunks", cfg.search.context_chunks)?;
    let lex_hints = args.values("lex");
    helpers::validate_search(limit, context_chunks, min_score, &lex_hints)?;

    let engine = Engine::new(&cfg, index_dir);
    let resp = engine.search(&SearchRequest {
        query: &query,
        collections,
        limit,
        min_score,
        filter: args.get("filter").map(ToString::to_string),
        context_chunks,
        rerank,
        explain: args.switch("explain"),
        lex_hints,
    })?;

    print_json(&serde_json::to_value(&resp)?);
    Ok(())
}

/// `--rerank` is a tri-state: absent means "use the configured default". Any
/// other spelling is an error, not a silent default.
fn parse_rerank(v: Option<&str>) -> Result<Option<bool>> {
    match v {
        None => Ok(None),
        Some("on") | Some("true") => Ok(Some(true)),
        Some("off") | Some("false") => Ok(Some(false)),
        Some(other) => bail!("invalid value `{other}` for --rerank: expected on, off, true or false"),
    }
}

const GET_FLAGS: &[&str] = &[
    "config", "index-dir", "ids", "path", "from-line", "max-lines", "json", "collections",
];

fn cmd_get(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, GET_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;
    let path = args.get("path").filter(|p| !p.trim().is_empty());
    if args.list(&["ids"]).is_empty() && path.is_none() {
        bail!("either --ids or --path is required");
    }
    let from_line = args.get_opt_usize("from-line")?;
    let max_lines = args.get_opt_usize("max-lines")?;
    let ids = helpers::validate_get(args.list(&["ids"]), path, from_line, max_lines)?;
    let v = helpers::get_windowed(
        &cfg,
        &index_dir,
        ids,
        path,
        from_line,
        max_lines,
        &args.list(&["collections"]),
    )?;
    print_json(&v);
    Ok(())
}

const MISS_FLAGS: &[&str] = &[
    "config", "index-dir", "query", "path", "collections", "filter", "json",
];

fn cmd_miss(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, MISS_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;
    let query = args.get("query").unwrap_or("");
    let path = args.get("path").unwrap_or("");
    if query.trim().is_empty() || path.trim().is_empty() {
        bail!("--query and --path are both required");
    }
    let collections = args.list(&["collections"]);
    let report = keen_core::miss::analyze(
        &cfg,
        &index_dir,
        &keen_core::miss::MissRequest {
            query,
            target_path: path,
            collections,
            filter: args.get("filter").map(ToString::to_string),
        },
    )?;
    print_json(&serde_json::to_value(&report)?);
    Ok(())
}

const STATUS_FLAGS: &[&str] = &["config", "index-dir", "json"];

fn cmd_status(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, STATUS_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;
    let engine = Engine::new(&cfg, index_dir.clone());
    let stats = engine.status();
    print_json(&json!({
        "ok": true,
        "index_dir": index_dir.display().to_string(),
        "vectors_enabled": cfg.vectors_enabled(),
        "reranker_enabled": cfg.reranker.enabled,
        "mechanisms": keen_core::mechanisms::global(&cfg),
        "collections": keen_core::mechanisms::collections(&cfg, &stats),
    }));
    Ok(())
}

const DOCTOR_FLAGS: &[&str] = &["config", "index-dir", "smoke-query", "json"];

fn cmd_doctor(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv, DOCTOR_FLAGS)?;
    let (cfg, index_dir) = load_config(&args)?;
    let mut checks = Vec::new();

    for (name, ok, detail) in keen_core::provider::probe(&cfg) {
        checks.push(json!({ "component": name, "ok": ok, "detail": detail }));
    }

    let engine = Engine::new(&cfg, index_dir.clone());
    for s in engine.status() {
        checks.push(helpers::collection_check(&s));
    }

    let mut smoke = Value::Null;
    if let Some(q) = args.get("smoke-query") {
        match engine.search(&SearchRequest {
            query: q,
            collections: Vec::new(),
            limit: 3,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: Some(false),
            explain: false,
            lex_hints: Vec::new(),
        }) {
            Ok(r) => {
                smoke = json!({
                    "query": q,
                    "hits": r.hits.len(),
                    "top_path": r.hits.first().map(|h| h.path.clone()),
                    "took_ms": r.took_ms,
                    "notes": r.notes,
                });
                checks.push(json!({
                    "component": "smoke",
                    "ok": !r.hits.is_empty(),
                    "detail": format!("{} hits in {} ms", r.hits.len(), r.took_ms),
                }));
            }
            Err(err) => {
                checks.push(json!({ "component": "smoke", "ok": false, "detail": format!("{err:#}") }));
            }
        }
    }

    let failed = checks.iter().filter(|c| !c["ok"].as_bool().unwrap_or(false)).count();
    print_json(&json!({
        "ok": failed == 0,
        "checks": checks,
        "smoke": smoke,
    }));
    // The report stays on stdout; the exit status carries the verdict so
    // `keen doctor && …` means what it says.
    if failed > 0 {
        bail!("doctor: {failed} check(s) failed");
    }
    Ok(())
}

#[cfg(test)]
mod arg_tests {
    use super::*;

    fn args(v: &[&str], known: &'static [&'static str]) -> Result<Args> {
        let owned: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        Args::parse(&owned, known)
    }

    #[test]
    fn singular_and_plural_collection_are_the_same_flag() {
        let a = args(&["--query", "x", "--collection", "wiki"], SEARCH_FLAGS).unwrap();
        let b = args(&["--query", "x", "--collections", "wiki"], SEARCH_FLAGS).unwrap();
        assert_eq!(a.list(&["collections"]), vec!["wiki".to_string()]);
        assert_eq!(a.list(&["collections"]), b.list(&["collections"]));
    }

    #[test]
    fn repeated_and_comma_separated_values_accumulate() {
        let a = args(
            &["--query", "x", "--collections", "wiki", "--collections", "brain", "--collection", "sessions"],
            SEARCH_FLAGS,
        )
        .unwrap();
        assert_eq!(a.list(&["collections"]), vec!["wiki", "brain", "sessions"]);
        let b = args(&["--query", "x", "--collections", "wiki,brain,sessions"], SEARCH_FLAGS).unwrap();
        assert_eq!(b.list(&["collections"]), vec!["wiki", "brain", "sessions"]);
        // Duplicates must collapse instead of widening the request.
        let c = args(&["--query", "x", "--collections", "wiki,wiki"], SEARCH_FLAGS).unwrap();
        assert_eq!(c.list(&["collections"]), vec!["wiki"]);
    }

    #[test]
    fn a_value_that_looks_like_a_flag_is_not_swallowed() {
        // `--query --limit` must fail rather than search for the literal
        // string "--limit" and drop the real limit.
        assert!(args(&["--query", "--limit", "5"], SEARCH_FLAGS).is_err());
    }

    #[test]
    fn unknown_flags_are_a_hard_error() {
        let e = args(&["--query", "x", "--collection-name", "wiki"], SEARCH_FLAGS).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("unknown flag"), "{msg}");
        assert!(msg.contains("--collections"), "the error must list what is accepted: {msg}");
    }

    #[test]
    fn a_flag_valid_for_another_verb_is_still_unknown_here() {
        // `--vault` belongs to `index`; `search` must not silently accept it.
        assert!(args(&["--vault", "/tmp"], SEARCH_FLAGS).is_err());
    }

    #[test]
    fn inline_values_parse_the_same_way() {
        let a = args(&["--query=x", "--limit=3"], SEARCH_FLAGS).unwrap();
        assert_eq!(a.get("query"), Some("x"));
        assert_eq!(a.get_usize("limit", 10).unwrap(), 3);
    }

    #[test]
    fn numeric_flags_are_strict() {
        let a = args(&["--query", "x", "--limit", "abc"], SEARCH_FLAGS).unwrap();
        let msg = format!("{:#}", a.get_usize("limit", 10).unwrap_err());
        assert!(msg.contains("--limit") && msg.contains("abc"), "{msg}");
        let a = args(&["--query", "x", "--context-chunks", "-1"], SEARCH_FLAGS).unwrap();
        assert!(a.get_usize("context-chunks", 1).is_err());
        let a = args(&["--query", "x", "--limit", "2.5"], SEARCH_FLAGS).unwrap();
        assert!(a.get_usize("limit", 10).is_err());
        for bad in ["nan", "inf", "high", ""] {
            let a = args(&["--query", "x", &format!("--min-score={bad}")], SEARCH_FLAGS).unwrap();
            let msg = format!("{:#}", a.get_f32("min-score", 0.0).unwrap_err());
            assert!(msg.contains("--min-score"), "{bad}: {msg}");
        }
        let a = args(&["--query", "x", "--min-score", "0.25"], SEARCH_FLAGS).unwrap();
        assert_eq!(a.get_f32("min-score", 0.0).unwrap(), 0.25);
        // Absent flags take the caller's default.
        let a = args(&["--query", "x"], SEARCH_FLAGS).unwrap();
        assert_eq!(a.get_usize("limit", 7).unwrap(), 7);
        let g = args(&["--path", "a.md", "--from-line", "x"], GET_FLAGS).unwrap();
        assert!(format!("{:#}", g.get_opt_usize("from-line").unwrap_err()).contains("--from-line"));
        let g = args(&["--path", "a.md", "--max-lines", "1e3"], GET_FLAGS).unwrap();
        assert!(g.get_opt_usize("max-lines").is_err());
    }

    #[test]
    fn rerank_accepts_only_its_four_spellings() {
        assert_eq!(parse_rerank(None).unwrap(), None);
        assert_eq!(parse_rerank(Some("on")).unwrap(), Some(true));
        assert_eq!(parse_rerank(Some("true")).unwrap(), Some(true));
        assert_eq!(parse_rerank(Some("off")).unwrap(), Some(false));
        assert_eq!(parse_rerank(Some("false")).unwrap(), Some(false));
        let msg = format!("{:#}", parse_rerank(Some("maybe")).unwrap_err());
        assert!(msg.contains("--rerank") && msg.contains("maybe"), "{msg}");
    }

    #[test]
    fn index_no_longer_accepts_vault() {
        let e = args(&["--vault", "/tmp"], INDEX_FLAGS).unwrap_err();
        assert!(format!("{e:#}").contains("unknown flag `--vault`"), "{e:#}");
    }

    #[test]
    fn lex_is_repeatable_and_never_comma_split() {
        let a = args(&["--query", "x", "--lex", "red, green", "--lex", "blue"], SEARCH_FLAGS).unwrap();
        assert_eq!(a.values("lex"), vec!["red, green".to_string(), "blue".to_string()]);
        assert!(args(&["--query", "x"], SEARCH_FLAGS).unwrap().values("lex").is_empty());
    }

    #[test]
    fn switches_take_no_value() {
        assert!(args(&["--explain"], SEARCH_FLAGS).unwrap().switch("explain"));
        assert!(args(&["--explain=true"], SEARCH_FLAGS).is_err());
    }

    #[test]
    fn missing_value_is_reported_against_the_right_flag() {
        let e = args(&["--query"], SEARCH_FLAGS).unwrap_err();
        assert!(format!("{e:#}").contains("--query requires a value"));
    }

    #[test]
    fn positional_arguments_are_rejected() {
        assert!(args(&["wiki"], SEARCH_FLAGS).is_err());
    }
}

#[cfg(test)]
mod get_flags_tests {
    use super::*;

    #[test]
    fn get_accepts_the_collection_alias() {
        let owned: Vec<String> =
            ["--path", "a.md", "--collection", "wiki"].iter().map(|s| s.to_string()).collect();
        let a = Args::parse(&owned, GET_FLAGS).unwrap();
        assert_eq!(a.list(&["collections"]), vec!["wiki".to_string()]);
    }

    #[test]
    fn get_still_rejects_a_flag_it_does_not_implement() {
        let owned: Vec<String> = ["--vault", "/tmp"].iter().map(|s| s.to_string()).collect();
        assert!(Args::parse(&owned, GET_FLAGS).is_err());
    }
}

#[cfg(test)]
mod offline_tests {
    use super::*;
    use crate::helpers::testutil::fixture;

    fn argv(f: &crate::helpers::testutil::Fixture, rest: &[&str]) -> Vec<String> {
        let mut v = vec![
            "--config".to_string(),
            f.config_path.display().to_string(),
            "--index-dir".to_string(),
            f.index_dir.display().to_string(),
        ];
        v.extend(rest.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn offline_index_without_dims_works_and_doctor_reports_the_verdict() {
        // `[provider] kind = "none"` and no dims anywhere: the documented
        // offline mode used to fail with "resolves to 0 dimensions".
        let f = fixture("offline", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], true);
        assert_eq!(f.cfg.dims_for(&f.cfg.collections[0]), 0);
        cmd_index(&argv(&f, &["--collection", "wiki"])).unwrap();
        assert!(f.index_dir.join("collections/wiki.sqlite").exists());

        // `empty` is configured but never built: doctor must fail.
        let e = cmd_doctor(&argv(&f, &[])).unwrap_err();
        assert_eq!(format!("{e:#}"), "doctor: 1 check(s) failed");
        let stats = Engine::new(&f.cfg, f.index_dir.clone()).status();
        let empty = stats.iter().find(|s| s.name == "empty").unwrap();
        let check = helpers::collection_check(empty);
        assert_eq!(check["ok"], false);
        assert_eq!(check["detail"], "not built: run keen index --collection empty");
    }

    #[test]
    fn doctor_passes_when_every_collection_is_built() {
        let f = fixture("doctor-ok", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        cmd_index(&argv(&f, &[])).unwrap();
        cmd_doctor(&argv(&f, &["--smoke-query", "offline"])).unwrap();
    }

    #[test]
    fn search_and_get_validate_before_running() {
        let f = fixture("cli-validate", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        cmd_index(&argv(&f, &[])).unwrap();
        cmd_search(&argv(&f, &["--query", "offline", "--lex", "indexing, works"])).unwrap();
        for bad in [
            &["--query", "x", "--limit", "0"][..],
            &["--query", "x", "--limit", "abc"],
            &["--query", "x", "--context-chunks", "4"],
            &["--query", "x", "--min-score", "2"],
            &["--query", "x", "--rerank", "maybe"],
            &["--query", "x", "--collection", "nosuch"],
        ] {
            assert!(cmd_search(&argv(&f, bad)).is_err(), "{bad:?}");
        }
        cmd_get(&argv(&f, &["--path", "a.md", "--max-lines", "2"])).unwrap();
        for bad in [
            &["--path", "a.md", "--collection", "nosuch"][..],
            &["--path", "nope.md"],
            &["--path", "a.md", "--from-line", "0"],
            &["--path", "a.md", "--max-lines", "2001"],
            &["--ids", "ck_x", "--from-line", "1"],
        ] {
            assert!(cmd_get(&argv(&f, bad)).is_err(), "{bad:?}");
        }
    }
}
