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
         \x20 keen index   [--config PATH] [--collection NAME|all] [--vault PATH] [--json]\n\
         \x20 keen search  [--query TEXT] [--collections a,b] [--limit N] [--filter EXPR]\n\
         \x20             [--min-score F] [--context-chunks N] [--rerank on|off] [--explain]\n\
         \x20 keen get     [--ids id1,id2] | [--path P] [--from-line N] [--max-lines N]\n\
         \x20 keen status  [--json]\n\
         \x20 keen doctor  [--smoke-query TEXT] [--json]\n\
         \x20 keen miss    --query TEXT --path REL/PATH [--filter EXPR]\n\
         \x20 keen mcp     [--config PATH]\n\
         \n\
         Every command prints JSON. `keen` never writes to the vault.\n",
        env!("CARGO_PKG_VERSION")
    );
}

// ---------------------------------------------------------------- arg parsing

struct Args {
    flags: std::collections::HashMap<String, String>,
    switches: std::collections::HashSet<String>,
}

impl Args {
    fn parse(argv: &[String]) -> Result<Self> {
        let mut flags = std::collections::HashMap::new();
        let mut switches = std::collections::HashSet::new();
        let mut i = 0usize;
        while i < argv.len() {
            let a = &argv[i];
            if !a.starts_with("--") {
                bail!("unexpected positional argument `{a}`");
            }
            let key = a.trim_start_matches("--").to_string();
            if let Some((k, v)) = key.split_once('=') {
                flags.insert(k.to_string(), v.to_string());
                i += 1;
                continue;
            }
            // A switch is a flag with no following value.
            let known_switches = ["json", "explain", "force", "dry-run"];
            if known_switches.contains(&key.as_str()) {
                switches.insert(key);
                i += 1;
                continue;
            }
            let Some(val) = argv.get(i + 1) else {
                bail!("flag --{key} requires a value");
            };
            flags.insert(key, val.clone());
            i += 2;
        }
        Ok(Self { flags, switches })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.flags.get(key).map(|s| s.as_str())
    }

    fn get_usize(&self, key: &str, default: usize) -> usize {
        self.get(key).and_then(|s| s.parse().ok()).unwrap_or(default)
    }

    fn get_f32(&self, key: &str, default: f32) -> f32 {
        self.get(key).and_then(|s| s.parse().ok()).unwrap_or(default)
    }

    fn switch(&self, key: &str) -> bool {
        self.switches.contains(key)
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

fn cmd_index(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
    let (cfg, index_dir) = load_config(&args)?;

    let only: Option<Vec<String>> = args.get("collection").map(|s| {
        if s == "all" {
            cfg.collections.iter().map(|c| c.name.clone()).collect()
        } else {
            s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
        }
    });
    let names = only.unwrap_or_else(|| cfg.default_collections());
    if names.is_empty() {
        bail!("no collections to index");
    }

    let embedder = keen_core::provider::Embedder::from_config(&cfg)?;
    let mut reports = Vec::new();

    for name in &names {
        let Some(c) = cfg.collection(name) else {
            bail!("unknown collection `{name}`");
        };
        let dims = cfg.dims_for(c);
        if dims == 0 {
            bail!(
                "collection `{name}` resolves to 0 dimensions: set provider.native_dims \
                 or collection.mrl_dimensions"
            );
        }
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

fn cmd_search(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
    let (cfg, index_dir) = load_config(&args)?;
    let query = args.get("query").unwrap_or("").to_string();
    if query.trim().is_empty() {
        bail!("--query is required");
    }
    let collections: Vec<String> = args
        .get("collections")
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();

    let rerank = match args.get("rerank") {
        Some("on") | Some("true") => Some(true),
        Some("off") | Some("false") => Some(false),
        _ => None,
    };

    let engine = Engine::new(&cfg, index_dir);
    let resp = engine.search(&SearchRequest {
        query: &query,
        collections,
        limit: args.get_usize("limit", 10),
        min_score: args.get_f32("min-score", 0.0),
        filter: args.get("filter").map(ToString::to_string),
        context_chunks: args.get_usize("context-chunks", 1),
        rerank,
        explain: args.switch("explain"),
        lex_hints: Vec::new(),
    })?;

    print_json(&serde_json::to_value(&resp)?);
    Ok(())
}

fn cmd_get(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
    let (cfg, index_dir) = load_config(&args)?;
    let ids: Vec<String> = args
        .get("ids")
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let path = args.get("path");
    if ids.is_empty() && path.is_none() {
        bail!("either --ids or --path is required");
    }
    let v = helpers::get(&cfg, &index_dir, ids, path);
    print_json(&v);
    Ok(())
}

fn cmd_miss(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
    let (cfg, index_dir) = load_config(&args)?;
    let query = args.get("query").unwrap_or("");
    let path = args.get("path").unwrap_or("");
    if query.trim().is_empty() || path.trim().is_empty() {
        bail!("--query and --path are both required");
    }
    let collections: Vec<String> = args
        .get("collections")
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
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

fn cmd_status(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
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

fn cmd_doctor(argv: &[String]) -> Result<()> {
    let args = Args::parse(argv)?;
    let (cfg, index_dir) = load_config(&args)?;
    let mut checks = Vec::new();

    for (name, ok, detail) in keen_core::provider::probe(&cfg) {
        checks.push(json!({ "component": name, "ok": ok, "detail": detail }));
    }

    let engine = Engine::new(&cfg, index_dir.clone());
    for s in engine.status() {
        let ok = s.chunks > 0;
        checks.push(json!({
            "component": format!("collection:{}", s.name),
            "ok": ok,
            "detail": format!("docs={} chunks={} vectors={} built_at={}", s.docs, s.chunks, s.vectors, s.built_at),
        }));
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

    let all_ok = checks.iter().all(|c| c["ok"].as_bool().unwrap_or(false));
    print_json(&json!({
        "ok": all_ok,
        "checks": checks,
        "smoke": smoke,
    }));
    Ok(())
}
