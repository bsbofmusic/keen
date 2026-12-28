//! `keen` command line interface.
//!
//! Commands:
//!   init    create the config and build the initial keyword index
//!   index   build/refresh the derived index
//!   search  query
//!   get     fetch chunk text by id or by path
//!   status  per-collection snapshot
//!   doctor  health probe + optional smoke query
//!   miss    explain why a note is not returned for a query
//!   prune   list or remove orphaned indexes
//!   mcp     stdio MCP server
//!
//! plus `version` / `--version` / `-V` and `help` / `--help` / `-h`.
//!
//! Everything prints JSON on stdout. Nothing here ever writes to the vault.

use anyhow::{bail, Context, Result};
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use keen_core::config::{default_config_path, default_index_dir, Config};
use keen_core::search::{Engine, SearchRequest};
use keen_core::writer::{index_collection, index_paths, EmbedPass, IndexPlan, ManualIndexLock};
use keen_core::{chunk::ChunkOptions, scan::ScanOptions};
use serde_json::{json, Value};
use std::path::PathBuf;

mod helpers;
mod mcp;

// The command line. Two rules, both learned from a real failure:
//
// 1. **Every flag a verb accepts is declared.** An undeclared flag is a hard
//    error, never a silent no-op. `keen search --collection wiki` once parsed
//    cleanly, ignored the filter and searched all six collections: a wrong
//    answer that looks like a right one.
// 2. **Repeatable flags accumulate.** `--collections a --collections b` and
//    `--collections a,b` mean the same thing, and `--collection` is an alias
//    of `--collections`, so a caller never has to remember which verb uses
//    which spelling. A repeated single-valued flag is not an error: the last
//    one wins.
#[derive(Parser, Debug)]
#[command(
    name = "keen",
    about = "Read-only hybrid retrieval over Markdown",
    override_usage = "keen <COMMAND> [OPTIONS]\n       keen --version",
    after_help = "Search defaults (limit, min-score, context-chunks) come from [search] in the config.\n\
                  Every command prints JSON, and keen never writes to the vault.\n\
                  \n\
                  Exit codes: 0 ok, 1 runtime error, 2 usage error.\n\
                  Errors are printed on stderr as {\"ok\":false,\"error\":\"...\"}.",
    // `--version` must print the JSON the release CI parses, not clap's text.
    disable_version_flag = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Print the version as JSON and exit
    #[arg(short = 'V', long)]
    version: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Configure a Markdown directory and build its keyword index
    Init(InitArgs),
    /// Build or refresh the derived index
    Index(IndexArgs),
    /// Search the indexed collections
    Search(SearchArgs),
    /// Fetch chunk text by id, or an exact line window of a note by path
    Get(GetArgs),
    /// Show a per-collection index snapshot
    Status(Common),
    /// Probe provider and index health; exits 1 when a check fails
    Doctor(DoctorArgs),
    /// Explain why a note is not returned for a query
    Miss(MissArgs),
    /// List (and with --apply delete) index files no configured collection owns
    Prune(PruneArgs),
    /// Serve MCP over stdio (arguments are parsed by the server)
    #[command(
        override_usage = "keen mcp [--config PATH] [--index-dir DIR]",
        after_help = "Options, read by the server:\n  --config <PATH>    Config file\n  --index-dir <DIR>  Index directory"
    )]
    Mcp {
        /// Forwarded unparsed to the MCP server: --config PATH, --index-dir DIR
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        args: Vec<String>,
    },
    /// Print the version as JSON
    Version,
}

/// Flags every verb except `mcp` accepts. Flattened into each verb, so the
/// `args_override_self` below applies to every one of them: a repeated
/// single-valued flag (`--limit 3 --limit 7`) keeps the last value, as the
/// hand-rolled parser did, instead of being a usage error.
///
/// `allow_negative_numbers` lets `-1` reach the number parser, so
/// `--context-chunks -1` fails as "invalid value '-1' for --context-chunks"
/// rather than as an unexpected argument, and `--min-score -0.1` reaches
/// `validate_search`, which owns the 0..=1 range.
#[derive(Args, Debug)]
struct InitArgs {
    /// Directory containing Markdown notes to index
    #[arg(long, value_name = "DIR")]
    path: PathBuf,
    /// Collection name [default: sanitized directory name, or "notes"]
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// OpenAI-compatible embeddings base URL (omit for zero-cost offline BM25F)
    #[arg(long, value_name = "URL")]
    base_url: Option<String>,
    /// Embedding model name (required with --base-url)
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// Native embedding dimensions (required with --base-url)
    #[arg(long, value_name = "N")]
    dims: Option<usize>,
    /// Path to a 0600 API key file (optional; omit for local ollama/vLLM)
    #[arg(long, value_name = "FILE")]
    api_key_file: Option<PathBuf>,
    /// Overwrite an existing config file only if the target index does not exist
    #[arg(long)]
    force: bool,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct PruneArgs {
    #[command(flatten)]
    common: Common,
    /// Delete what the listing found (without it, nothing is removed)
    #[arg(long)]
    apply: bool,
}

#[derive(Args, Debug)]
#[command(args_override_self = true, allow_negative_numbers = true)]
struct Common {
    /// Config file [default: $KEEN_CONFIG or the platform's Keen config directory]
    #[arg(long, value_name = "PATH", value_parser = OsStringValueParser::new().map(PathBuf::from))]
    config: Option<PathBuf>,
    /// Index directory [default: $KEEN_INDEX_DIR or the platform's Keen index directory]
    #[arg(long, value_name = "DIR", value_parser = OsStringValueParser::new().map(PathBuf::from))]
    index_dir: Option<PathBuf>,
    /// Accepted for compatibility; output is always JSON
    #[arg(long)]
    #[allow(dead_code)]
    json: bool,
}

#[derive(Args, Debug)]
struct IndexArgs {
    /// Collections to index, comma-separated or repeated; `all` = every configured one [default: those with include_by_default]
    #[arg(
        long = "collections",
        visible_alias = "collection",
        alias = "collection(s)",
        value_name = "NAME",
        value_delimiter = ','
    )]
    collections: Vec<String>,
    /// Index only these vault-relative path(s) (repeatable, never comma-split; requires a single --collection)
    #[arg(long = "path", value_name = "REL/PATH", allow_hyphen_values = true, value_parser = text_value)]
    paths: Vec<String>,
    /// With --path, force re-chunking, re-linking and re-embedding of only the specified path(s)
    #[arg(long, requires = "paths")]
    force: bool,
    /// Build the keyword index only; send nothing to the embedding provider
    #[arg(long, conflicts_with_all = ["embed_limit", "embed_all"])]
    no_embed: bool,
    /// Skip the embedding pass, and say so, when more than N chunks wait for a vector (0 = unlimited) [default: [index].embed_limit (0)]
    #[arg(long, value_name = "N", conflicts_with = "embed_all")]
    embed_limit: Option<usize>,
    /// Embed every waiting chunk, however many (overrides [index].embed_limit)
    #[arg(long)]
    embed_all: bool,
    /// Detached refresh started by a search: never wait for a lock, never print,
    /// and record the outcome in the diagnostic log only
    #[arg(long, conflicts_with = "paths")]
    background: bool,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct SearchArgs {
    /// What to look for
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true, value_parser = text_value)]
    query: String,
    /// Collections to search, comma-separated or repeated [default: those with include_by_default]
    #[arg(
        long = "collections",
        visible_alias = "collection",
        alias = "collection(s)",
        value_name = "NAME",
        value_delimiter = ','
    )]
    collections: Vec<String>,
    /// Number of hits to return [default: [search].limit]
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    /// Drop hits scoring below this [default: [search].min_score]
    #[arg(long, value_name = "F")]
    min_score: Option<f32>,
    /// Metadata filter, e.g. `status == stable && has:tags`
    #[arg(long, value_name = "EXPR", allow_hyphen_values = true, value_parser = text_value)]
    filter: Option<String>,
    /// Neighbouring chunks to add around each hit [default: [search].context_chunks]
    #[arg(long, value_name = "N")]
    context_chunks: Option<usize>,
    /// Rerank the candidates: on, off, true or false [default: the config]
    #[arg(long, value_name = "on|off", value_parser = parse_rerank)]
    rerank: Option<bool>,
    /// Include the score breakdown and every resolved switch of this run
    #[arg(long)]
    explain: bool,
    /// Return a lightweight per-file list (deduplicated by collection and path, skipping snippets and neighbours)
    #[arg(long)]
    files: bool,
    /// Retrieval mode: `hybrid` (BM25F + vector + rerank) or `lexical` (pure
    /// BM25F: no query embedding, no rerank call) [default: hybrid]
    #[arg(long, value_name = "hybrid|lexical", value_parser = parse_mode)]
    mode: Option<keen_core::switches::Mode>,
    /// Override full_blood for this call. `on` respects explicit reranker.enabled = false.
    /// Use --rerank on to request reranking for this call.
    #[arg(long, value_name = "on|off", value_parser = parse_rerank)]
    full_blood: Option<bool>,
    /// Extra lexical hint (synonym, translation, spelling); repeatable, never split on commas
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true, value_parser = text_value)]
    lex: Vec<String>,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct GetArgs {
    /// Chunk ids, comma-separated or repeated (or use --path)
    #[arg(long, value_name = "ID", value_delimiter = ',')]
    ids: Vec<String>,
    /// Note to read, relative to its collection root (or use --ids)
    #[arg(long, value_name = "REL/PATH", allow_hyphen_values = true, value_parser = text_value)]
    path: Option<String>,
    /// First line of the window, counted from 1 (with --path only)
    #[arg(long, value_name = "N")]
    from_line: Option<usize>,
    /// Number of lines in the window (with --path only)
    #[arg(long, value_name = "N")]
    max_lines: Option<usize>,
    /// Cap the serialized UTF-8 byte length of the JSON response (truncates whole chunks/lines with a resume cursor)
    #[arg(long, value_name = "N")]
    max_bytes: Option<usize>,
    /// Restrict the lookup to these collections, comma-separated or repeated [default: all configured]
    #[arg(
        long = "collections",
        visible_alias = "collection",
        alias = "collection(s)",
        value_name = "NAME",
        value_delimiter = ','
    )]
    collections: Vec<String>,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct DoctorArgs {
    /// Also run this query without the cache or background refresh, requiring at least one hit
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true, value_parser = text_value)]
    smoke_query: Option<String>,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct MissArgs {
    /// The query that should have returned the note
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true, value_parser = text_value)]
    query: String,
    /// The note that was expected, relative to its collection root
    #[arg(long, value_name = "REL/PATH", allow_hyphen_values = true, value_parser = text_value)]
    path: String,
    /// Collections to search, comma-separated or repeated [default: those with include_by_default]
    #[arg(
        long = "collections",
        visible_alias = "collection",
        alias = "collection(s)",
        value_name = "NAME",
        value_delimiter = ','
    )]
    collections: Vec<String>,
    /// Metadata filter applied to the query, as for `search`
    #[arg(long, value_name = "EXPR", allow_hyphen_values = true, value_parser = text_value)]
    filter: Option<String>,
    #[command(flatten)]
    common: Common,
}

/// Free-text values (`--query`, `--filter`, `--lex`, `--smoke-query`, `--path`)
/// may start with a single hyphen (`--query -draft`), as they always could. A
/// value starting with `--` is the next flag, so the value is missing: without
/// this check `--query --limit 5` would search for the text "--limit".
fn text_value(v: &str) -> Result<String, String> {
    if v.starts_with("--") && v.len() > 2 {
        return Err(format!("a value is required, found `{v}`, which looks like a flag"));
    }
    Ok(v.to_string())
}

/// `--rerank` is a tri-state: absent means "use the configured default". Any
/// other spelling is a usage error, not a silent default.
fn parse_rerank(v: &str) -> Result<bool, String> {
    match v {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err("expected on, off, true or false".to_string()),
    }
}

/// `--mode hybrid|lexical`, validated by the engine so the two spellings live in
/// one place.
fn parse_mode(raw: &str) -> std::result::Result<keen_core::switches::Mode, String> {
    keen_core::switches::Mode::parse(raw).map_err(|e| format!("{e:#}"))
}

/// Exit codes:
///
/// * `0`: success; `--help`/`help` (clap's help on stdout); `--version`/
///   `version`; `doctor` with every check passing; `index` with a skipped
///   embedding pass (the skip is reported in the JSON, it is not a failure).
/// * `1`: runtime error. The command line was well formed but the request
///   failed: unreadable config, unknown collection, `not_found`, a value
///   outside its range (`--limit 0`, `--max-lines 2001`, from
///   `helpers::validate_*`), a failed `doctor` check.
/// * `2`: usage error. clap could not parse the command line: unknown flag, a
///   flag that belongs to another verb, positional argument, missing value or
///   missing required flag, unparsable value (`--limit abc`), conflicting
///   flags (`--no-embed --embed-all`), no command at all.
///
/// Both error classes print `{"ok":false,"error":"..."}` on stderr; usage
/// errors carry clap's message on one line. Nothing that clap can catch is
/// checked again here, and nothing outside the grammar (ranges, ids vs path)
/// is checked by clap: `helpers::validate_*` stays the only source of those.
fn main() {
    let cli = match Cli::try_parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            // Help goes to stdout with exit 0, exactly as clap prints it.
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => err.exit(),
            _ => fail(2, &one_line(&err.to_string())),
        },
    };
    let command = match (cli.version, cli.command) {
        (true, _) => Command::Version,
        (false, Some(command)) => command,
        (false, None) => fail(2, "a command is required; run `keen --help` to list them"),
    };
    // A detached refresh must never write to the console that spawned it: its
    // only channels are the index it updates and the diagnostic log.
    let detached = match &command {
        Command::Index(a) if a.background => Some((
            index_dir_of(&a.common),
            distinct(a.collections.clone()),
        )),
        _ => None,
    };
    if let Err(err) = run(command) {
        match detached {
            Some((index_dir, collections)) => {
                // A child that died before its loop (e.g. unreadable config)
                // still failed every collection it was sent for: name
                // them, and turn their `spawning:` ghosts into real backoffs.
                let named: Vec<_> = collections.into_iter().filter(|c| Config::valid_collection_name(c)).collect();
                if named.is_empty() {
                    keen_core::diaglog::record(
                        &index_dir,
                        keen_core::diaglog::LogEvent::new("error", "index_refresh_error")
                            .with_detail(format!("{err:#}")),
                    );
                } else {
                    for name in named {
                        refresh_error(&index_dir, &name, format!("{err:#}"));
                        keen_core::autosync::mark_background_error(&index_dir, &name);
                    }
                }
                std::process::exit(0);
            }
            None => fail(1, &format!("{err:#}")),
        }
    }
}

/// Print the error object on stderr and exit with `code`.
fn fail(code: i32, message: &str) -> ! {
    eprintln!("{:#}", json!({ "ok": false, "error": message }));
    std::process::exit(code)
}

/// A clap error on one line: the message and its tips, without the `error:`
/// prefix, the `Usage:` block or the "for more information" footer.
fn one_line(rendered: &str) -> String {
    let body: Vec<&str> = rendered
        .split("\n\n")
        .filter(|p| !p.trim_start().starts_with("Usage:") && !p.trim_start().starts_with("For more information"))
        .collect();
    let line = body.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    line.strip_prefix("error: ").map(str::to_string).unwrap_or(line)
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Init(a) => cmd_init(a),
        Command::Index(a) => cmd_index(a),
        Command::Search(a) => cmd_search(a),
        Command::Get(a) => cmd_get(a),
        Command::Status(c) => cmd_status(&c),
        Command::Doctor(a) => cmd_doctor(a),
        Command::Miss(a) => cmd_miss(a),
        Command::Prune(a) => cmd_prune(a),
        Command::Mcp { args } => mcp::serve(&args),
        Command::Version => {
            println!("{}", json!({ "name": "keen", "version": env!("CARGO_PKG_VERSION") }));
            Ok(())
        }
    }
}

/// Trim names, drop empty ones and collapse duplicates (first spelling wins),
/// so a repeated or aliased `--collections` can neither silently narrow nor
/// silently widen a request.
fn distinct(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let t = v.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn requested_collections(values: Vec<String>) -> Result<Vec<String>> {
    let explicit = !values.is_empty();
    let names = distinct(values);
    if explicit && names.is_empty() {
        bail!("--collection must name at least one collection");
    }
    Ok(names)
}

fn load_config(common: &Common) -> Result<(Config, PathBuf)> {
    let cfg = Config::load(&config_path_of(common))?;
    Ok((cfg, index_dir_of(common)))
}

/// The config file this invocation reads. A background refresh inherits it
/// explicitly, so the child can never resolve a different set of collections.
fn config_path_of(common: &Common) -> PathBuf {
    common
        .config
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(default_config_path)
}

fn index_dir_of(common: &Common) -> PathBuf {
    common
        .index_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(default_index_dir)
}

fn print_json(v: &Value) {
    println!("{v:#}");
}

/// The capped form: `--max-bytes` is a promise about the bytes a caller has to
/// read, so a budgeted response is printed compactly — exactly the encoding the
/// budget was measured in, plus the single trailing newline the line protocol
/// adds. Pretty-printing it would silently break that promise.
fn print_json_capped(v: &Value) {
    println!("{v}");
}

// ------------------------------------------------------------------- commands

fn cmd_index(args: IndexArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    let background = args.background;
    let reports = run_index(args, &cfg, &index_dir, None)?;
    // Detached refreshes report failures through the diagnostic log.
    if background {
        return Ok(());
    }
    print_index_result(json!({}), reports)
}

fn run_index(
    args: IndexArgs,
    cfg: &Config,
    index_dir: &std::path::Path,
    mut manual_lock: Option<&mut ManualIndexLock<'_>>,
) -> Result<Vec<Value>> {
    let max_pending = helpers::embed_budget(args.embed_all, args.embed_limit, cfg.index.embed_limit);

    // `all` is a keyword, not a collection name; keep it spelled the same way
    // on every verb even though `search` has no use for it.
    let requested = requested_collections(args.collections)?;
    if !args.paths.is_empty() {
        if requested.is_empty() {
            bail!("--path requires an explicit single --collection <name>");
        }
        if requested.len() > 1 {
            bail!(
                "--path requires a single --collection, got {} ({})",
                requested.len(),
                requested.join(", ")
            );
        }
        if requested[0] == "all" {
            bail!("--path cannot be combined with --collection all; name one collection");
        }
        if args.paths.iter().any(|p| p.trim().is_empty()) {
            bail!("--path must not be blank");
        }
    }
    let names: Vec<String> = if requested.is_empty() {
        cfg.default_collections()
    } else if requested.iter().any(|n| n == "all") {
        // Expanding `all` must not hide a typo in another explicit name.
        let mut all: Vec<_> = cfg.collections.iter().map(|c| c.name.clone()).collect();
        all.extend(requested.into_iter().filter(|n| n != "all" && cfg.collection(n).is_none()));
        all
    } else {
        requested
    };
    if names.is_empty() {
        bail!("no collections to index");
    }

    // Check the entire foreground batch before opening a database or sending
    // any text. Only a collection that needs embeddings may read the key.
    let provider = std::cell::LazyCell::new(|| keen_core::provider::Embedder::from_config(cfg));
    let prepare = |name: &str| -> Result<_> {
        let c = cfg.collection(name).with_context(|| format!("unknown collection `{name}`"))?;
        cfg.validate_embedding_dims(c)?;
        if !std::path::Path::new(&c.path).is_dir() {
            bail!("collection `{name}` path is not a directory: {}", c.path);
        }
        let embedder = if c.embed && !args.no_embed {
            match &*provider {
                Ok(e) => e.as_ref(),
                Err(e) => bail!("collection `{name}`: {e:#}"),
            }
        } else {
            None
        };
        // Lock the whole detached batch up front. A slow first collection must
        // not leave later ones available for duplicate refreshes.
        let db = index_dir.join("collections").join(format!("{name}.sqlite"));
        let held = if args.background {
            let Some(lock) = keen_core::writer::try_acquire_background_lock(&db)? else {
                return Ok(None); // another refresh owns it
            };
            Some(lock)
        } else {
            None
        };
        Ok(Some((c, db, held, embedder)))
    };
    let mut ready = Vec::with_capacity(names.len());
    for name in names {
        match prepare(&name) {
            Ok(Some(job)) => ready.push(job),
            Ok(None) => continue,
            Err(e) if args.background => {
                refresh_error(index_dir, &name, format!("{e:#}"));
                if cfg.collection(&name).is_some() {
                    keen_core::autosync::mark_background_error(index_dir, &name);
                }
            }
            Err(e) => return Err(e),
        }
    }

    let mut reports = Vec::new();
    for (c, db, held, embedder) in ready {
        let name = &c.name;
        let dims = match cfg.dims_for(c) {
            d @ 1..=keen_core::schema::MAX_STORAGE_DIMS => d,
            _ => helpers::PLACEHOLDER_DIMS, // offline or embed = false
        };
        let plan = IndexPlan {
            vault_root: std::path::Path::new(&c.path),
            db_path: &db,
            collection: name,
            scan: ScanOptions::for_collection(c),
            chunk: ChunkOptions::for_collection(c),
            dims,
            quant: &c.quantization,
            // `--no-embed` defers an enabled profile. `embed = false` tells
            // the writer to preserve any existing profile without a backlog.
            provider_id: if c.embed { &cfg.provider.kind } else { "disabled" },
            model_id: if cfg.vectors_enabled() { &cfg.provider.model } else { "" },
            embed: embedder.map(|embedder| EmbedPass {
                embedder,
                concurrency: cfg.provider.concurrency,
                max_pending,
            }),
        };

        let index_started = std::time::Instant::now();
        let outcome = match (held, args.paths.is_empty()) {
            (Some(lock), true) => keen_core::writer::index_collection_with_lock(&plan, lock),
            (None, true) => match manual_lock.as_deref_mut() {
                Some(lock) => lock.index(&plan),
                None => index_collection(&plan, keen_core::writer::IndexMode::Manual),
            },
            (_, false) => index_paths(&plan, &args.paths, args.force),
        };
        let report = match outcome {
            Ok(report) => report,
            Err(e) if args.background => {
                refresh_error(index_dir, name, format!("{e:#}"));
                continue;
            }
            Err(e) => {
                if !reports.is_empty() {
                    print_json(&json!({
                        "ok": false, "partial": true, "errors": index_error_count(&reports) + 1,
                        "reports": reports, "failed_collection": name,
                    }));
                }
                return Err(e);
            }
        };
        // A document the pass could not read is a failed refresh, not a
        // silent one: the stamp already says `backoff:error`, and this is the
        // line `keen doctor` reads to name the collection.
        if args.background && report.errors > 0 {
            refresh_error(
                index_dir,
                name,
                report
                    .first_error
                    .clone()
                    .unwrap_or_else(|| format!("{} error(s)", report.errors)),
            );
        }
        if args.background && !report.scan_warnings.is_empty() {
            let detail = if report.scan_warnings.len() == 1 {
                report.scan_warnings[0].clone()
            } else {
                format!("{} ({} total)", report.scan_warnings[0], report.scan_warnings.len())
            };
            keen_core::diaglog::record(
                index_dir,
                keen_core::diaglog::LogEvent::new("warn", "scan_warning")
                    .with_collection(name)
                    .with_detail(detail),
            );
        }
        // A collection another refresh already owns is skipped, not failed:
        // `index_complete` would otherwise tell `doctor` the lag is resolved.
        if args.paths.is_empty()
            && !report.skipped
            && report.errors == 0
            && report.embed_skipped.is_none()
            && report.pending_chunks == 0
        {
            keen_core::diaglog::record(
                index_dir,
                keen_core::diaglog::LogEvent::new("info", "index_complete")
                    .with_collection(name)
                    .with_elapsed_ms(index_started.elapsed().as_millis() as u64)
                    .with_detail(format!(
                        "scanned={} indexed={} updated={} removed={} embedded={} pending={}",
                        report.scanned,
                        report.indexed,
                        report.updated,
                        report.removed,
                        report.embedded,
                        report.pending_chunks
                    )),
            );
        }
        // Detached refreshes consume the log above, never a CLI report.
        if args.background {
            continue;
        }
        let mut entry = json!({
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
            "pending_chunks": report.pending_chunks,
            "links_resolved": report.links_resolved,
            "errors": report.errors,
            "first_error": report.first_error,
            "frontmatter_warnings": report.frontmatter_warnings,
            "first_frontmatter_warning": report.first_frontmatter_warning,
            "failed_documents": report.failed_paths,
            "ignored_by_ignore_files": report.ignored_by_ignore_files,
        });
        // Present only when the guard stopped the pass: a skipped pass is not
        // an error (exit 0), so this key is how a caller learns of it.
        if let Some(why) = report.embed_skipped {
            entry["embed_skipped"] = json!(why);
        }
        // Present only when the walk reported warnings (e.g. a malformed ignore
        // line or unreadable directory): structured data instead of raw stderr.
        if !report.scan_warnings.is_empty() {
            entry["scan_warnings"] = json!(report.scan_warnings);
        }
        reports.push(entry);
    }
    Ok(reports)
}

fn index_error_count(reports: &[Value]) -> u64 {
    reports.iter().map(|r| r["errors"].as_u64().unwrap_or(0)).sum()
}

fn print_index_result(mut output: Value, reports: Vec<Value>) -> Result<()> {
    let errors = index_error_count(&reports);
    let failed_documents: usize = reports.iter()
        .filter_map(|r| r["failed_documents"].as_array())
        .map(Vec::len)
        .sum();
    output["ok"] = json!(errors == 0);
    output["partial"] = json!(errors > 0);
    output["errors"] = json!(errors);
    output["reports"] = Value::Array(reports);
    print_json(&output);
    match errors {
        0 => Ok(()),
        _ if failed_documents == 0 => bail!("index: {errors} error(s); see reports[].first_error and reports[].embed_skipped"),
        _ if errors > failed_documents as u64 => bail!("index: {errors} error(s), including {failed_documents} failed document(s); see reports[].failed_documents, reports[].first_error and reports[].embed_skipped"),
        _ => bail!("index: {failed_documents} document(s) could not be indexed; see reports[].failed_documents"),
    }
}

/// A detached refresh has no console and no exit code to report: a collection
/// it could not refresh goes into the diagnostic log under its own name, which
/// is what `keen doctor` turns into a lagging collection.
fn refresh_error(index_dir: &std::path::Path, name: &str, detail: String) {
    keen_core::diaglog::record(
        index_dir,
        keen_core::diaglog::LogEvent::new("error", "index_refresh_error")
            .with_collection(name)
            .with_detail(detail),
    );
}

fn cmd_search(args: SearchArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    if args.query.trim().is_empty() {
        bail!("--query must not be blank");
    }
    let limit = args.limit.unwrap_or(cfg.search.limit);
    let min_score = args.min_score.unwrap_or(cfg.search.min_score);
    let context_chunks = args.context_chunks.unwrap_or(cfg.search.context_chunks);
    helpers::validate_search(limit, context_chunks, min_score, args.lex.len())?;

    let engine = Engine::with_config_path(&cfg, index_dir, config_path_of(&args.common));
    let resp = engine.search(&SearchRequest {
        query: &args.query,
        collections: requested_collections(args.collections)?,
        limit,
        min_score,
        filter: args.filter,
        context_chunks,
        rerank: args.rerank,
        explain: args.explain,
        lex_hints: args.lex,
        mode: args.mode.unwrap_or_default(),
        mode_explicit: args.mode.is_some(),
        view: if args.files { keen_core::model::SearchView::Files } else { keen_core::model::SearchView::Hits },
        full_blood: args.full_blood,
    })?;

    print_json(&serde_json::to_value(&resp)?);
    Ok(())
}

fn cmd_get(args: GetArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    let request = helpers::validate_get(
        args.ids, args.path.as_deref(), args.from_line, args.max_lines, args.max_bytes,
        "either --ids or --path is required",
    )?;
    let v = request.fetch(&cfg, &index_dir, &requested_collections(args.collections)?)?;
    if args.max_bytes.is_some() {
        print_json_capped(&v);
    } else if v["chunks"].as_array().is_some_and(|items| items.len() >= 128) {
        use std::io::{BufWriter, Write};
        let mut out = BufWriter::new(std::io::stdout().lock());
        serde_json::to_writer_pretty(&mut out, &v)?;
        writeln!(out)?;
        out.flush()?;
    } else {
        print_json(&v);
    }
    Ok(())
}

fn cmd_miss(args: MissArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    if args.query.trim().is_empty() || args.path.trim().is_empty() {
        bail!("--query and --path must not be blank");
    }
    let report = keen_core::miss::analyze(
        &cfg,
        &index_dir,
        &keen_core::miss::MissRequest {
            query: &args.query,
            target_path: &args.path,
            collections: requested_collections(args.collections)?,
            filter: args.filter,
        },
    )?;
    print_json(&serde_json::to_value(&report)?);
    Ok(())
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).expect("string serialization cannot fail")
}

fn sanitize_collection_name(raw: Option<&str>, dir: &std::path::Path) -> Result<String> {
    if let Some(explicit) = raw {
        let trimmed = explicit.trim();
        if trimmed.is_empty()
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("collection name `{explicit}` must be non-empty ASCII letters, digits, `-` or `_`");
        }
        if trimmed.eq_ignore_ascii_case("all") {
            bail!("collection name `all` is reserved; choose another name with --name");
        }
        return Ok(trimmed.to_string());
    }
    let derived: String = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    Ok(if derived.is_empty() || derived.eq_ignore_ascii_case("all") {
        "notes".to_string()
    } else {
        derived
    })
}

/// Create or reuse the collection's config and run the normal indexing path
/// with embeddings disabled, including when a provider is configured.
fn cmd_init(args: InitArgs) -> Result<()> {
    let vault_meta = std::fs::metadata(&args.path)
        .map_err(|e| anyhow::anyhow!("vault path `{}` is not readable: {e}", args.path.display()))?;
    if !vault_meta.is_dir() {
        bail!("vault path `{}` is not a directory", args.path.display());
    }
    let abs_vault = std::fs::canonicalize(&args.path)
        .map_err(|e| anyhow::anyhow!("resolve `{}`: {e}", args.path.display()))?;
    let vault_str = abs_vault.to_str().context("vault path is not valid UTF-8")?;
    let collection = sanitize_collection_name(args.name.as_deref(), &abs_vault)?;

    let has_any_provider = args.base_url.is_some() || args.model.is_some() || args.dims.is_some();
    if args.api_key_file.is_some() && !has_any_provider {
        bail!("--api-key-file requires --base-url, --model and --dims");
    }
    let hybrid = if has_any_provider {
        let base_url = args
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--base-url is required when configuring a provider"))?;
        let model = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--model is required when configuring a provider"))?;
        let dims = args
            .dims
            .filter(|&d| d > 0)
            .ok_or_else(|| anyhow::anyhow!("--dims must be > 0 when configuring a provider"))?;
        Some((base_url.to_string(), model.to_string(), dims))
    } else {
        None
    };

    let config_path = config_path_of(&args.common);
    let index_dir = index_dir_of(&args.common);
    let db = index_dir.join("collections").join(format!("{collection}.sqlite"));
    let mut lock = ManualIndexLock::acquire(&db)?;
    let config_exists = match std::fs::symlink_metadata(&config_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing symlinked config path {}", config_path.display());
        }
        Ok(meta) if !meta.is_file() => bail!("config path {} is not a file", config_path.display()),
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("stat {}", config_path.display())),
    };
    // Index rows use vault-relative paths. Reuse requires a matching vault in
    // the current config. The collection lock also serializes competing inits.
    let db_exists = db.try_exists()?;
    if db_exists && args.force {
        bail!("collection `{collection}` already has an index. Before using --force, remove it, choose a new --name, or change both --index-dir and --config. If sharing the config, keep passing the new --index-dir");
    }
    let previous = if config_exists && !args.force {
        Some(Config::load(&config_path)?)
    } else {
        None
    };
    if db_exists {
        let indexed_root = previous.as_ref().and_then(|cfg| cfg.collection(&collection))
            .and_then(|c| std::fs::canonicalize(&c.path).ok());
        if indexed_root.as_deref() != Some(abs_vault.as_path()) {
            bail!("collection `{collection}` already has an index without a matching vault; choose a different --name or --index-dir");
        }
    }
    let key_file = args.api_key_file.as_deref().map(|path| {
        path.to_str().context("API key file path is not valid UTF-8")
    }).transpose()?;
    let (cfg, staged) = if let Some(cfg) = previous {
        let configured = cfg.collection(&collection).with_context(|| {
            format!("{} has no collection `{collection}`; choose its --name or use --force to replace it", config_path.display())
        })?;
        if std::fs::canonicalize(&configured.path)? != abs_vault {
            bail!("collection `{collection}` already points to {}. Use --force only with a fresh index", configured.path);
        }
        if let Some((base_url, model, dims)) = &hybrid {
            let p = &cfg.provider;
            // The embedder strips trailing slashes before appending its endpoint path.
            if p.kind != "openai-compatible" || p.base_url.trim_end_matches('/') != base_url.trim_end_matches('/')
                || p.model != *model || p.native_dims != *dims || p.api_key_file.as_deref() != key_file
            {
                bail!("the supplied provider differs from {}. Use --force only with a fresh index", config_path.display());
            }
        }
        (cfg, None)
    } else {
        let mut toml = String::from("# keen — read-only hybrid retrieval over Markdown\n\n[provider]\n");
        if let Some((base_url, model, dims)) = &hybrid {
            toml.push_str(&format!(
                "kind = \"openai-compatible\"\nbase_url = {}\nmodel = {}\nnative_dims = {dims}\n",
                toml_str(base_url), toml_str(model),
            ));
            if let Some(key_file) = key_file {
                toml.push_str(&format!("api_key_file = {}\n", toml_str(key_file)));
            }
        } else {
            toml.push_str("kind = \"none\"\n");
        }
        toml.push_str(&format!(
            "\n[search]\nfull_blood = true\n\n[[collections]]\nname = {}\npath = {}\ninclude_by_default = true\nembed = {}\n",
            toml_str(&collection), toml_str(vault_str), hybrid.is_some(),
        ));
        let staged = stage_init_config(&config_path, &toml)?;
        (Config::load(&staged.0)?, Some(staged))
    };

    let hybrid = cfg.vectors_enabled() && cfg.collection(&collection).is_some_and(|c| c.embed);
    let mut paths = String::new();
    for (flag, path) in [("--config", &args.common.config), ("--index-dir", &args.common.index_dir)] {
        if let Some(path) = path {
            let path = path.to_string_lossy().replace('\'', "'\\''");
            let sep = if path.starts_with('-') { "=" } else { " " };
            paths.push_str(&format!(" {flag}{sep}'{path}'"));
        }
    }
    let sep = if collection.starts_with('-') { "=" } else { " " };
    let mut next = vec![
        format!("keen search --collection{sep}{collection} --query \"...\"{paths}"),
        format!("keen doctor{paths}"),
    ];
    if hybrid {
        next.push(format!("keen index --collection{sep}{collection}{paths}"));
    }
    let output = json!({
        "config": config_path.to_string_lossy(),
        "collection": collection,
        "path": vault_str,
        "mode": if hybrid { "hybrid" } else { "offline" },
        "next": next,
    });
    let mut fresh_db = if staged.is_some() {
        Some(FreshInitIndex::new(&db)?)
    } else {
        None
    };
    let reports = run_index(IndexArgs {
        collections: vec![collection],
        paths: Vec::new(),
        force: false,
        no_embed: true,
        embed_limit: None,
        embed_all: false,
        background: false,
        common: args.common,
    }, &cfg, &index_dir, Some(&mut lock))?;
    // Keep the current config usable until the new collection is ready.
    if index_error_count(&reports) == 0 {
        if let Some(staged) = staged {
            staged.publish(&config_path, args.force)?;
        }
        if let Some(fresh_db) = &mut fresh_db {
            fresh_db.published = true;
        }
    }
    print_index_result(output, reports)
}

/// Roll back an unpublished index created by this init while its lock is held.
struct FreshInitIndex {
    paths: [PathBuf; 3],
    published: bool,
}

impl FreshInitIndex {
    fn new(db: &std::path::Path) -> Result<Self> {
        let paths = ["", "-wal", "-shm"].map(|suffix| {
            let mut path = db.as_os_str().to_owned();
            path.push(suffix);
            PathBuf::from(path)
        });
        for path in &paths {
            match std::fs::symlink_metadata(path) {
                Ok(_) => bail!("found an existing index file {}; choose a different --name or --index-dir", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
            }
        }
        Ok(Self { paths, published: false })
    }
}

impl Drop for FreshInitIndex {
    fn drop(&mut self) {
        if !self.published {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

struct StagedInitConfig(PathBuf);

impl StagedInitConfig {
    fn publish(self, config_path: &std::path::Path, force: bool) -> Result<()> {
        if force {
            std::fs::rename(&self.0, config_path)
        } else {
            // Publish a complete file without replacing a concurrent init.
            std::fs::hard_link(&self.0, config_path)
        }
        .with_context(|| format!("install {}", config_path.display()))
    }
}

impl Drop for StagedInitConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn stage_init_config(config_path: &std::path::Path, toml: &str) -> Result<StagedInitConfig> {
    if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp_path = config_path.with_extension(format!("toml.tmp.{}", std::process::id()));
    // O_CREAT | O_EXCL (`create_new`) refuses to follow a pre-planted symlink
    // or clobber an existing file at the temp path (TOCTOU defence).
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .with_context(|| format!("create {}", tmp_path.display()))?;
    let staged = StagedInitConfig(tmp_path);
    let result = std::io::Write::write_all(&mut file, toml.as_bytes());
    drop(file);
    result.with_context(|| format!("write {}", staged.0.display()))?;
    Ok(staged)
}

/// List, and with `--apply` delete, derived index files that no configured
/// collection (and no enabled capability) owns: a collection removed from the
/// config leaves its database, WAL and SHM files behind forever, and switching
/// the query cache off leaves `query_cache.db`. Nothing in the vault is touched.
fn cmd_prune(args: PruneArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    let engine = Engine::new(&cfg, index_dir);
    let orphans = if args.apply { engine.prune_orphans()? } else { engine.orphan_indexes()? };
    print_json(&json!({
        "ok": true,
        "applied": args.apply,
        "bytes": orphans.iter().map(|o| o.bytes).sum::<u64>(),
        "orphans": orphans,
    }));
    Ok(())
}

fn cmd_status(common: &Common) -> Result<()> {
    let (cfg, index_dir) = load_config(common)?;
    print_json(&helpers::status_report(&cfg, &index_dir));
    Ok(())
}

fn cmd_doctor(args: DoctorArgs) -> Result<()> {
    let (cfg, index_dir) = load_config(&args.common)?;
    let mut checks = helpers::doctor_checks(&cfg, &index_dir);

    let mut smoke = Value::Null;
    if let Some(q) = args.smoke_query.as_deref() {
        let engine = Engine::new(&cfg, index_dir);
        match engine.smoke_search(&SearchRequest {
            query: q,
            collections: Vec::new(),
            limit: 3,
            min_score: 0.0,
            filter: None,
            context_chunks: 0,
            rerank: None,
            explain: false,
            lex_hints: Vec::new(),
            mode: Default::default(),
            mode_explicit: false,
            view: keen_core::model::SearchView::Hits,
            full_blood: None,
        }) {
            Ok(r) => {
                let provider_errors: Vec<_> = r.notes.iter().filter(|note| {
                    note.starts_with("vector_unavailable:") || note.starts_with("rerank_unavailable:")
                        || note.starts_with("profile_mismatch:")
                }).map(String::as_str).collect();
                let hits = r.hits.len();
                let mut detail = format!("{hits} hits in {} ms", r.took_ms);
                if !provider_errors.is_empty() {
                    detail.push_str(": ");
                    detail.push_str(&provider_errors.join(", "));
                }
                smoke = json!({
                    "query": q,
                    "hits": hits,
                    "top_path": r.hits.first().map(|h| h.path.clone()),
                    "took_ms": r.took_ms,
                    "notes": r.notes,
                });
                checks.push(json!({
                    "component": "smoke",
                    "ok": hits > 0,
                    "degraded": hits > 0 && !provider_errors.is_empty(),
                    "detail": detail,
                }));
            }
            Err(err) => {
                checks.push(json!({ "component": "smoke", "ok": false, "detail": format!("{err:#}") }));
            }
        }
    }

    let (payload, failed, degraded) = helpers::doctor_verdict(checks, Some(smoke));
    print_json(&payload);
    // The report stays on stdout; the exit status carries the verdict so
    // `keen doctor && …` means what it says.
    if failed > 0 {
        bail!("doctor: {failed} check(s) failed, {degraded} degraded");
    }
    Ok(())
}

#[cfg(test)]
mod arg_tests {
    use super::*;

    fn parse(v: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("keen").chain(v.iter().copied()))
    }

    fn search(v: &[&str]) -> SearchArgs {
        let mut argv = vec!["search"];
        argv.extend_from_slice(v);
        match parse(&argv).unwrap().command {
            Some(Command::Search(a)) => a,
            other => panic!("not a search: {other:?}"),
        }
    }

    fn get(v: &[&str]) -> GetArgs {
        let mut argv = vec!["get"];
        argv.extend_from_slice(v);
        match parse(&argv).unwrap().command {
            Some(Command::Get(a)) => a,
            other => panic!("not a get: {other:?}"),
        }
    }

    fn index(v: &[&str]) -> Result<IndexArgs, clap::Error> {
        let mut argv = vec!["index"];
        argv.extend_from_slice(v);
        parse(&argv).map(|c| match c.command {
            Some(Command::Index(a)) => a,
            other => panic!("not an index: {other:?}"),
        })
    }

    /// The one-line message a failed parse prints, with its kind.
    fn usage_error(v: &[&str]) -> (ErrorKind, String) {
        let err = parse(v).unwrap_err();
        (err.kind(), one_line(&err.to_string()))
    }

    #[test]
    fn singular_and_plural_collection_are_the_same_flag() {
        let a = search(&["--query", "x", "--collection", "wiki"]);
        let b = search(&["--query", "x", "--collections", "wiki"]);
        assert_eq!(distinct(a.collections), vec!["wiki".to_string()]);
        assert_eq!(distinct(b.collections), vec!["wiki".to_string()]);
        // The odd spelling the old parser also tolerated.
        let c = search(&["--query", "x", "--collection(s)", "wiki"]);
        assert_eq!(distinct(c.collections), vec!["wiki".to_string()]);
        // Every verb that takes the flag takes both spellings.
        assert_eq!(distinct(get(&["--path", "a.md", "--collection", "wiki"]).collections), vec!["wiki"]);
        assert_eq!(distinct(index(&["--collection", "wiki"]).unwrap().collections), vec!["wiki"]);
        let Some(Command::Miss(m)) = parse(&["miss", "--query", "x", "--path", "a.md", "--collection", "wiki"]).unwrap().command
        else {
            panic!("not a miss")
        };
        assert_eq!(distinct(m.collections), vec!["wiki"]);
    }

    #[test]
    fn repeated_and_comma_separated_values_accumulate() {
        let a = search(&[
            "--query", "x", "--collections", "wiki", "--collections", "brain", "--collection", "sessions",
        ]);
        assert_eq!(distinct(a.collections), vec!["wiki", "brain", "sessions"]);
        let b = search(&["--query", "x", "--collections", "wiki,brain,sessions"]);
        assert_eq!(distinct(b.collections), vec!["wiki", "brain", "sessions"]);
        // Duplicates must collapse instead of widening the request; blanks vanish.
        let c = search(&["--query", "x", "--collections", "wiki, wiki,,"]);
        assert_eq!(distinct(c.collections), vec!["wiki"]);
        // ids accumulate the same way (validate_get deduplicates them later).
        let g = get(&["--ids", "a,b", "--ids", "c"]);
        assert_eq!(g.ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn a_value_that_looks_like_a_flag_is_not_swallowed() {
        // `--query --limit` must fail rather than search for the literal
        // string "--limit" and drop the real limit.
        assert!(parse(&["search", "--query", "--limit", "5"]).is_err());
        assert!(parse(&["get", "--path", "--ids", "a"]).is_err());
        // With nothing after it the flag-like value itself is what clap reports.
        let (kind, msg) = usage_error(&["search", "--query", "--limit"]);
        assert_eq!(kind, ErrorKind::ValueValidation, "{msg}");
        assert!(msg.contains("--query") && msg.contains("--limit"), "{msg}");
        let (kind, _) = usage_error(&["search", "--query", "x", "--lex", "--explain"]);
        assert_eq!(kind, ErrorKind::ValueValidation);
    }

    #[test]
    fn a_single_hyphen_is_part_of_a_text_value() {
        // Only `--` introduces a flag: `-draft` is a query, `-1` a hint.
        let a = search(&["--query", "-draft", "--lex", "-1", "--filter", "-x"]);
        assert_eq!((a.query.as_str(), a.lex, a.filter.as_deref()), ("-draft", vec!["-1".to_string()], Some("-x")));
        assert_eq!(get(&["--path", "-notes.md"]).path.as_deref(), Some("-notes.md"));
        // A bare `--` is not a flag either; it is a value, as before.
        assert_eq!(search(&["--query", "--"]).query, "--");
    }

    #[test]
    fn unknown_flags_are_a_hard_error() {
        let (kind, msg) = usage_error(&["search", "--query", "x", "--collection-name", "wiki"]);
        assert_eq!(kind, ErrorKind::UnknownArgument);
        assert!(msg.contains("--collection-name"), "the error must name the flag: {msg}");
        assert!(!msg.contains('\n') && !msg.contains('\u{1b}'), "one plain line: {msg:?}");
        assert!(!msg.contains("Usage:"), "{msg}");
    }

    #[test]
    fn a_flag_valid_for_another_verb_is_still_unknown_here() {
        // `--vault` belongs to nobody; `--query` belongs to search, not status.
        for argv in [
            &["search", "--query", "x", "--vault", "/tmp"][..],
            &["index", "--vault", "/tmp"],
            &["status", "--query", "x"],
            &["get", "--path", "a.md", "--limit", "3"],
            &["doctor", "--collections", "wiki"],
            &["miss", "--query", "x", "--path", "a.md", "--limit", "3"],
        ] {
            let (kind, msg) = usage_error(argv);
            assert_eq!(kind, ErrorKind::UnknownArgument, "{argv:?}: {msg}");
        }
        let (_, msg) = usage_error(&["index", "--vault", "/tmp"]);
        assert!(msg.contains("--vault"), "{msg}");
    }

    #[test]
    fn inline_values_parse_the_same_way() {
        let a = search(&["--query=x", "--limit=3"]);
        assert_eq!(a.query, "x");
        assert_eq!(a.limit, Some(3));
    }

    #[test]
    fn a_repeated_single_valued_flag_keeps_the_last_value() {
        let a = search(&["--query", "x", "--limit", "3", "--limit", "7", "--explain", "--explain"]);
        assert_eq!(a.limit, Some(7));
        assert!(a.explain);
        let a = search(&["--query", "a", "--query", "b"]);
        assert_eq!(a.query, "b");
    }

    #[test]
    fn numeric_flags_are_strict() {
        for bad in [
            &["search", "--query", "x", "--limit", "abc"][..],
            &["search", "--query", "x", "--limit", "2.5"],
            &["search", "--query", "x", "--limit", ""],
            &["search", "--query", "x", "--context-chunks", "-1"],
            &["search", "--query", "x", "--min-score", "high"],
            &["search", "--query", "x", "--min-score", ""],
            &["get", "--path", "a.md", "--from-line", "x"],
            &["get", "--path", "a.md", "--max-lines", "1e3"],
            &["index", "--embed-limit", "many"],
        ] {
            let (kind, msg) = usage_error(bad);
            assert_eq!(kind, ErrorKind::ValueValidation, "{bad:?}: {msg}");
            let flag = bad.iter().rev().nth(1).unwrap();
            if kind == ErrorKind::ValueValidation {
                assert!(msg.contains(flag), "{bad:?}: {msg}");
            }
        }
        assert_eq!(search(&["--query", "x", "--min-score", "0.25"]).min_score, Some(0.25));
        // A negative or non-finite score still parses; `validate_search` owns the range.
        assert_eq!(search(&["--query", "x", "--min-score", "-0.1"]).min_score, Some(-0.1));
        assert!(search(&["--query", "x", "--min-score", "nan"]).min_score.unwrap().is_nan());
        // Absent flags stay absent, so the config's [search] defaults apply.
        let a = search(&["--query", "x"]);
        assert_eq!((a.limit, a.min_score, a.context_chunks), (None, None, None));
    }

    #[test]
    fn rerank_accepts_only_its_four_spellings() {
        assert_eq!(search(&["--query", "x"]).rerank, None);
        for (v, want) in [("on", true), ("true", true), ("off", false), ("false", false)] {
            assert_eq!(search(&["--query", "x", "--rerank", v]).rerank, Some(want), "{v}");
        }
        let (kind, msg) = usage_error(&["search", "--query", "x", "--rerank", "maybe"]);
        assert_eq!(kind, ErrorKind::ValueValidation);
        assert!(msg.contains("--rerank") && msg.contains("maybe"), "{msg}");
        assert!(parse(&["search", "--query", "x", "--rerank", "ON"]).is_err());
    }

    #[test]
    fn lex_is_repeatable_and_never_comma_split() {
        let a = search(&["--query", "x", "--lex", "red, green", "--lex", "blue"]);
        assert_eq!(a.lex, vec!["red, green".to_string(), "blue".to_string()]);
        assert!(search(&["--query", "x"]).lex.is_empty());
    }

    #[test]
    fn switches_take_no_value() {
        assert!(search(&["--query", "x", "--explain"]).explain);
        assert!(!search(&["--query", "x"]).explain);
        assert!(parse(&["search", "--query", "x", "--explain=true"]).is_err());
        // `--json` is accepted on every verb except mcp, and does nothing.
        for verb in ["status", "doctor"] {
            assert!(parse(&[verb, "--json"]).is_ok(), "{verb}");
        }
        assert!(parse(&["search", "--query", "x", "--json"]).is_ok());
    }

    #[test]
    fn files_and_max_bytes_flags_parse() {
        // `--files` is a bare switch; absent by default.
        assert!(search(&["--query", "x", "--files"]).files);
        assert!(!search(&["--query", "x"]).files);
        assert!(parse(&["search", "--query", "x", "--files=true"]).is_err());

        // `--max-bytes` takes a positive integer; absent stays absent so the
        // default (unbounded) payload applies.
        assert_eq!(get(&["--ids", "a", "--max-bytes", "1024"]).max_bytes, Some(1024));
        assert_eq!(get(&["--ids", "a"]).max_bytes, None);
        // It parses as a number, so `0` is accepted here and refused later by
        // `helpers::validate_get` (a runtime error, not a usage error).
        assert_eq!(get(&["--ids", "a", "--max-bytes", "0"]).max_bytes, Some(0));
        // A non-numeric value never parses as a `usize`.
        assert!(parse(&["get", "--ids", "a", "--max-bytes", "abc"]).is_err());
        assert!(parse(&["get", "--ids", "a", "--max-bytes", "-1"]).is_err());
    }

    #[test]
    fn missing_values_and_required_flags_are_usage_errors() {
        let (kind, msg) = usage_error(&["search", "--query"]);
        assert_eq!(kind, ErrorKind::InvalidValue);
        assert!(msg.contains("--query"), "{msg}");
        let (kind, msg) = usage_error(&["search"]);
        assert_eq!(kind, ErrorKind::MissingRequiredArgument);
        assert!(msg.contains("--query"), "the missing flag must be named: {msg}");
        let (kind, msg) = usage_error(&["miss", "--query", "x"]);
        assert_eq!(kind, ErrorKind::MissingRequiredArgument);
        assert!(msg.contains("--path"), "{msg}");
    }

    #[test]
    fn positional_arguments_are_rejected() {
        for argv in [&["search", "wiki"][..], &["search", "--query", "x", "wiki"], &["status", "extra"]] {
            let (kind, msg) = usage_error(argv);
            assert_eq!(kind, ErrorKind::UnknownArgument, "{argv:?}: {msg}");
        }
    }

    #[test]
    fn unknown_and_missing_commands_are_usage_errors() {
        let (kind, msg) = usage_error(&["frobnicate"]);
        assert_eq!(kind, ErrorKind::InvalidSubcommand);
        assert!(msg.contains("frobnicate"), "{msg}");
        // No command parses (the caller prints the usage error): version is the only bare flag.
        let cli = parse(&[]).unwrap();
        assert!(cli.command.is_none() && !cli.version);
    }

    #[test]
    fn version_and_help_spellings() {
        for argv in [&["--version"][..], &["-V"]] {
            let cli = parse(argv).unwrap();
            assert!(cli.version && cli.command.is_none(), "{argv:?}");
        }
        assert!(matches!(parse(&["version"]).unwrap().command, Some(Command::Version)));
        // `--version` stands alone: it never silently wins over a command.
        assert!(parse(&["--version", "status"]).is_err());
        assert!(parse(&["status", "--version"]).is_err());
        for argv in [&["--help"][..], &["-h"], &["help"], &["search", "--help"], &["help", "search"], &["mcp", "--help"]] {
            assert_eq!(parse(argv).unwrap_err().kind(), ErrorKind::DisplayHelp, "{argv:?}");
        }
    }

    #[test]
    fn mcp_forwards_its_arguments_untouched() {
        let rest = ["--config", "c.toml", "--index-dir", "/tmp/i", "--future-flag", "-x", "pos"];
        let mut argv = vec!["mcp"];
        argv.extend(rest);
        let Some(Command::Mcp { args }) = parse(&argv).unwrap().command else { panic!("not mcp") };
        assert_eq!(args, rest);
        let Some(Command::Mcp { args }) = parse(&["mcp"]).unwrap().command else { panic!("not mcp") };
        assert!(args.is_empty());
        let Some(Command::Mcp { args }) = parse(&["mcp", "--index-dir=/tmp/i"]).unwrap().command else {
            panic!("not mcp")
        };
        assert_eq!(args, ["--index-dir=/tmp/i"]);
    }

    #[test]
    fn embed_flags_map_onto_the_spend_guard() {
        let a = index(&[]).unwrap();
        assert_eq!((a.no_embed, a.embed_all, a.embed_limit), (false, false, None));
        assert_eq!(helpers::embed_budget(a.embed_all, a.embed_limit, Config::default().index.embed_limit), 0);
        assert_eq!(index(&["--embed-limit", "12"]).unwrap().embed_limit, Some(12));
        assert_eq!(index(&["--embed-limit", "0"]).unwrap().embed_limit, Some(0));
        assert!(index(&["--no-embed"]).unwrap().no_embed);
        assert!(index(&["--embed-all"]).unwrap().embed_all);
        for bad in [
            &["--no-embed", "--embed-all"][..],
            &["--no-embed", "--embed-limit", "10"],
            &["--embed-all", "--embed-limit", "10"],
        ] {
            let err = index(bad).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{bad:?}");
        }
    }

    #[test]
    fn usage_errors_render_as_one_plain_line() {
        let one = one_line(
            "error: unexpected argument '--bogus' found\n\n  tip: a similar argument exists: '--json'\n\nUsage: keen status [OPTIONS]\n\nFor more information, try '--help'.\n",
        );
        assert_eq!(one, "unexpected argument '--bogus' found tip: a similar argument exists: '--json'");
        let one = one_line("error: the following required arguments were not provided:\n  --query <TEXT>\n\nUsage: keen search --query <TEXT>\n\nFor more information, try '--help'.\n");
        assert_eq!(one, "the following required arguments were not provided: --query <TEXT>");
    }

    #[test]
    fn every_verb_documents_every_flag() {
        use clap::CommandFactory;
        // A flag without a one-line description reads badly in `--help`.
        fn walk(cmd: &clap::Command, path: &str) {
            for a in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
                assert!(a.get_help().is_some(), "{path}: --{} has no help text", a.get_id());
            }
            for sub in cmd.get_subcommands() {
                assert!(sub.get_about().is_some(), "{path} {}: no description", sub.get_name());
                walk(sub, &format!("{path} {}", sub.get_name()));
            }
        }
        walk(&Cli::command(), "keen");
    }

    #[test]
    fn index_path_is_repeatable_and_force_requires_path() {
        let a = index(&["--collection", "wiki", "--path", "a.md", "--path", "b.md", "--force"]).unwrap();
        assert_eq!(a.paths, vec!["a.md".to_string(), "b.md".to_string()]);
        assert!(a.force);

        let comma = index(&["--collection", "wiki", "--path", "dir/a,b.md"]).unwrap();
        assert_eq!(comma.paths, vec!["dir/a,b.md".to_string()]);
        assert!(!comma.force);

        let (kind, msg) = usage_error(&["index", "--collection", "wiki", "--force"]);
        assert_eq!(kind, ErrorKind::MissingRequiredArgument, "{msg}");
        assert!(msg.contains("--path"), "{msg}");
    }

    #[test]
    fn index_background_is_opt_in_and_never_combined_with_path() {
        assert!(!index(&["--collection", "wiki"]).unwrap().background);
        assert!(index(&["--background", "--collection", "wiki"]).unwrap().background);

        let (kind, msg) = usage_error(&["index", "--collection", "wiki", "--path", "a.md", "--background"]);
        assert_eq!(kind, ErrorKind::ArgumentConflict, "{msg}");
    }
}

#[cfg(test)]
mod offline_tests {
    use super::*;
    use crate::helpers::testutil::{fixture, Fixture};

    /// Parse `keen <verb> --config .. --index-dir .. <rest>` for a fixture.
    fn command(f: &Fixture, verb: &str, rest: &[&str]) -> Command {
        let mut argv = vec![
            "keen".to_string(),
            verb.to_string(),
            "--config".to_string(),
            f.config_path.display().to_string(),
            "--index-dir".to_string(),
            f.index_dir.display().to_string(),
        ];
        argv.extend(rest.iter().map(|s| s.to_string()));
        Cli::try_parse_from(argv).unwrap().command.unwrap()
    }

    fn run_ok(f: &Fixture, verb: &str, rest: &[&str]) {
        run(command(f, verb, rest)).unwrap_or_else(|e| panic!("{verb} {rest:?}: {e:#}"));
    }

    #[test]
    fn offline_index_without_dims_works_and_doctor_reports_the_verdict() {
        // `[provider] kind = "none"` and no dims anywhere: the documented
        // offline mode used to fail with "resolves to 0 dimensions".
        let f = fixture("offline", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], true);
        assert_eq!(f.cfg.dims_for(&f.cfg.collections[0]), 0);
        run_ok(&f, "index", &["--collection", "wiki"]);
        assert!(f.index_dir.join("collections/wiki.sqlite").exists());

        // `empty` is configured but never built: doctor must fail.
        let e = run(command(&f, "doctor", &[])).unwrap_err();
        assert_eq!(format!("{e:#}"), "doctor: 1 check(s) failed, 0 degraded");
        let stats = Engine::new(&f.cfg, f.index_dir.clone()).status();
        let empty = stats.iter().find(|s| s.name == "empty").unwrap();
        let check = helpers::collection_check(empty, false);
        assert_eq!(check["ok"], false);
        assert_eq!(check["degraded"], false);
        assert_eq!(check["detail"], "not built: run keen index --collection empty");

        // A collection configured to embed but holding chunks without vectors
        // is readable yet degraded: `doctor` must not call that green.
        let mut lagging = empty.clone();
        lagging.name = "lagging".into();
        lagging.stale = false;
        lagging.chunks = 100;
        lagging.vectors = 60;
        let degraded = helpers::collection_check(&lagging, true);
        assert_eq!(degraded["ok"], true, "it still answers");
        assert_eq!(degraded["degraded"], true);
        assert!(degraded["detail"].as_str().unwrap().contains("vectors_pending=40 (vector recall degraded)"), "{degraded}");
        // Offline collections (embed = false) never look degraded.
        let offline = helpers::collection_check(&lagging, false);
        assert_eq!(offline["degraded"], false, "{offline}");
        assert!(!offline["detail"].as_str().unwrap().contains("vectors_pending"));
    }

    #[test]
    fn index_all_builds_every_configured_collection() {
        let f = fixture("index-all", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], true);
        let cfg = std::fs::read_to_string(&f.config_path).unwrap();
        std::fs::write(&f.config_path, format!("{cfg}mrl_dimensions = 512\n")).unwrap();
        run_ok(&f, "index", &["--collection", "all"]);
        for (name, dims) in [("wiki", helpers::PLACEHOLDER_DIMS), ("empty", 512)] {
            let db = f.index_dir.join(format!("collections/{name}.sqlite"));
            assert_eq!(keen_core::schema::detect_dims(&db), Some(dims), "{name}");
        }
    }

    #[test]
    fn background_index_logs_completion_without_collecting_cli_reports() {
        let f = fixture("background-report", &[("a.md", "# Alpha\n\nOffline indexing works.\n")], false);
        let Command::Index(args) = command(&f, "index", &["--background"]) else { unreachable!() };
        let reports = run_index(args, &f.cfg, &f.index_dir, None).unwrap();
        let log = std::fs::read_to_string(f.index_dir.join(keen_core::diaglog::LOG_FILE)).unwrap();
        assert!(log.lines().any(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            event["event"] == "index_complete" && event["collection"] == "wiki"
                && event["detail"].as_str().unwrap().contains("scanned=1 indexed=1")
        }), "{log}");
        assert!(reports.is_empty(), "detached refresh returned {reports:?}");
    }

    #[test]
    fn doctor_passes_when_every_collection_is_built() {
        let f = fixture("doctor-ok", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        run_ok(&f, "index", &[]);
        run_ok(&f, "doctor", &["--smoke-query", "offline"]);
    }

    #[test]
    fn schema_one_is_unreadable_even_for_offline_commands() {
        let f = fixture("schema-one", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], true);
        let cfg = std::fs::read_to_string(&f.config_path).unwrap();
        std::fs::write(&f.config_path, format!("{cfg}\n[search]\nauto_sync = false\n")).unwrap();
        std::fs::write(f.root.join("other/b.md"), "# Beta\n\nA readable note.\n").unwrap();
        run_ok(&f, "index", &["--collection", "all"]);
        let db = f.index_dir.join("collections/wiki.sqlite");
        // Keep the indexed text intact so a reader that skips the format check would find it.
        rusqlite::Connection::open(&db).unwrap().execute_batch(
            "PRAGMA application_id = 0x4B45454E;
             UPDATE meta SET v='1' WHERE k='schema_version';",
        ).unwrap();
        let before = std::fs::read(&db).unwrap();
        let status = helpers::status_report(&f.cfg, &f.index_dir);
        assert_eq!(status["vector_backend"], "turso");
        assert_eq!(status["collections"][0]["built"], false);
        assert!(status["collections"][0]["error"].is_string(), "{status}");
        assert_eq!(status["collections"][1]["vector_backend"], "turso");
        assert!(run(command(&f, "doctor", &[])).is_err());
        let args = ["--collection", "wiki", "--mode", "lexical", "--query", "offline"];
        let err = format!("{:#}", run(command(&f, "search", &args)).unwrap_err());
        assert!(err.contains("collection_unavailable:wiki") && err.contains("fresh index directory"), "{err}");
        for args in [&["--path", "a.md"][..], &["--path", "a.md", "--max-lines", "1"]] {
            let err = run(command(&f, "get", args)).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.starts_with("unreadable:") && msg.contains("wiki"), "{msg}");
        }
        run_ok(&f, "get", &["--path", "b.md"]);
        assert!(run(command(&f, "index", &["--collection", "wiki", "--no-embed"])).is_err());
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }

    #[test]
    fn offline_index_accepts_every_embed_flag_and_reports_pending() {
        // Offline there is no embedder, so the flags change nothing; the guard
        // itself is covered end to end in tests/cli_binary.rs.
        let f = fixture("offline-embed", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        for flags in [&["--no-embed"][..], &["--embed-all"], &["--embed-limit", "1"], &["--embed-limit", "0"]] {
            run_ok(&f, "index", flags);
        }
    }

    #[test]
    fn search_and_get_validate_before_running() {
        let f = fixture("cli-validate", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        run_ok(&f, "index", &[]);
        run_ok(&f, "search", &["--query", "offline", "--lex", "indexing, works"]);
        for bad in [
            &["--query", "x", "--limit", "0"][..],
            &["--query", "x", "--limit", "51"],
            &["--query", "x", "--context-chunks", "4"],
            &["--query", "x", "--min-score", "2"],
            &["--query", "x", "--min-score", "-0.1"],
            &["--query", "x", "--min-score", "nan"],
            &["--query", "  "],
            &["--query", "x", "--lex", "1", "--lex", "2", "--lex", "3", "--lex", "4", "--lex", "5", "--lex", "6", "--lex", "7", "--lex", "8", "--lex", "9"],
            &["--query", "x", "--collection", "nosuch"],
        ] {
            assert!(run(command(&f, "search", bad)).is_err(), "{bad:?}");
        }
        run_ok(&f, "get", &["--path", "a.md", "--max-lines", "2"]);
        for bad in [
            &[][..],
            &["--path", "a.md", "--collection", "nosuch"],
            &["--path", "nope.md"],
            &["--path", "a.md", "--from-line", "0"],
            &["--path", "a.md", "--max-lines", "2001"],
            &["--ids", "ck_x", "--from-line", "1"],
            &["--ids", "ck_x", "--path", "a.md"],
        ] {
            assert!(run(command(&f, "get", bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn status_and_miss_run() {
        let f = fixture("status-miss", &[("a.md", "# Alpha\n\nkeen offline indexing works\n")], false);
        run_ok(&f, "index", &[]);
        run_ok(&f, "status", &[]);
        run_ok(&f, "miss", &["--query", "offline", "--path", "a.md"]);
        assert!(run(command(&f, "miss", &["--query", " ", "--path", "a.md"])).is_err());
    }

    #[test]
    fn sanitize_collection_name_handles_reserved_all_and_special_dirs() {
        use std::path::Path;
        // Auto-derived `all` (including after sanitization) falls back to `notes`.
        assert_eq!(sanitize_collection_name(None, Path::new("/tmp/all")).unwrap(), "notes");
        assert_eq!(sanitize_collection_name(None, Path::new("/tmp/---ALL---")).unwrap(), "notes");
        assert_eq!(sanitize_collection_name(None, Path::new("/tmp/my notes")).unwrap(), "my-notes");
        assert_eq!(sanitize_collection_name(None, Path::new("/tmp/笔记")).unwrap(), "notes");
        assert_eq!(sanitize_collection_name(None, Path::new("/tmp/wiki_v2")).unwrap(), "wiki_v2");
        // Explicit `--name all` is rejected loudly.
        for reserved in ["all", " All ", "aLL"] {
            let err = format!("{:#}", sanitize_collection_name(Some(reserved), Path::new("/tmp/vault")).unwrap_err());
            assert!(err.contains("reserved"), "{reserved:?}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn cmd_init_refuses_preexisting_temp_symlink_without_following() {
        let root = std::env::temp_dir().join(format!("keen-init-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let sentinel = root.join("victim.txt");
        std::fs::write(&sentinel, "DO NOT TOUCH").unwrap();
        let cfg_path = root.join("config.toml");
        let tmp_path = cfg_path.with_extension(format!("toml.tmp.{}", std::process::id()));
        std::os::unix::fs::symlink(&sentinel, &tmp_path).unwrap();

        let err = cmd_init(InitArgs {
            path: vault,
            name: None,
            base_url: None,
            model: None,
            dims: None,
            api_key_file: None,
            force: true,
            common: Common {
                config: Some(cfg_path.clone()),
                index_dir: Some(root.join("index")),
                json: false,
            },
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("create "), "{err:#}");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "DO NOT TOUCH");
        assert!(!cfg_path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
