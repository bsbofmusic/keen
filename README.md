<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**A fast, single-binary search knife for your Markdown folder and AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Architecture & Full Reference](docs/ARCHITECTURE.md)

</div>

Plain-text search (`grep`, `ripgrep`) only matches exact words, so it misses a note the moment you forget how you phrased it. Heavy RAG stacks and memory servers fix that, but force you to run Docker, PostgreSQL, or background daemons that eat gigabytes of RAM.

**`keen` sits cleanly in between.** Point it at any folder of `.md` files (an Obsidian vault, project docs, or exported chat logs) and search them from your terminal or inside your AI coding agent via MCP.

- **Your files stay yours:** 100% read-only over plain Markdown. Indexes are disposable local SQLite caches you can delete and rebuild anytime.
- **One binary, zero daemon:** A ~17 MB native executable for Linux, macOS, and Windows. Runs on demand, exits immediately (**0 MB idle RAM**).
- **Free offline, or full hybrid:** Works out of the box with no API key (keyword + phrase + YAML metadata search), or plugs into any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) for semantic search.
- **Built for AI agents, never competing with them:** `keen` never bundles a heavy local LLM to "think" for you. Your main agent handles reasoning and query expansion; `keen` focuses strictly on fast, grounded retrieval and returns clean JSON on every command.

---

## Quick Start (3 Steps)

### 1. Install

macOS / Linux:

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows (x86-64 PowerShell):

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Prebuilt packages with SHA-256 checksums for Linux (`x86_64` / `aarch64` static musl), macOS (`x86_64` / Apple Silicon), and Windows (`x86_64`) are on the [latest release page](https://github.com/bsbofmusic/keen/releases/latest). Open a new shell if your terminal has not picked up `~/.local/bin`. You can also build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+ and a C toolchain).

### 2. Point it at a folder and search

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow" --limit 3
```

`keen init` writes your config and builds an offline keyword index right away (re-running it on the same folder is safe and incremental). Every command outputs clean JSON ready for scripts or AI agents:

```json
{
  "hits": [
    {
      "collection": "notes",
      "path": "concepts/cashflow.md",
      "heading": "Cashflow > Operating Margin",
      "line_start": 12,
      "line_end": 28,
      "score": 0.9118,
      "snippet": "..."
    }
  ]
}
```

### 3. Connect to your AI agent (MCP)

`keen mcp` runs over clean `stdio` via the official Rust MCP SDK (`rmcp`) with zero stderr noise. Add it to Claude Code, Cursor, Codex, or any MCP host:

```json
{
  "mcpServers": {
    "keen": {
      "command": "keen",
      "args": ["mcp"]
    }
  }
}
```

*(If your MCP host does not inherit your shell `PATH`, pass the absolute path to the `keen` binary.)*

The server exposes 5 read-only tools designed to work together:

| MCP Tool | What your agent uses it for |
| :--- | :--- |
| `keen_search` | Hybrid or lexical search across collections; returns ranked snippets with file paths and line ranges, and can trigger a detached background index refresh without blocking. Pass `view="files"` for a lightweight per-file list deduplicated by collection and path. |
| `keen_get` | Fetch indexed chunks by ID or path, or read lines from the current file with `from_line` / `max_lines` (`stale: true` if changed). `max_bytes` limits the compact JSON tool result, excluding the MCP envelope. |
| `keen_metadata` | Inspect which YAML frontmatter fields and values exist in a collection so the agent writes accurate `--filter` queries without guessing. |
| `keen_status` | Fast snapshot of document, chunk, and vector counts per collection. |
| `keen_doctor` | Health check covering credentials, provider reachability, and index integrity. |

---

## Two Ways to Run `keen`

Switch anytime in `config.toml` or per query with `--mode`:

| | Offline Mode (`--mode lexical`) | Full Hybrid Mode (`full_blood = true`) |
| :--- | :--- | :--- |
| **Cost & setup** | **$0**, no API key, works fully offline | Any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) |
| **What it feels like** | `ripgrep` with a brain: exact phrases (`"C++"`), exclusions (`-draft`), YAML frontmatter filters, `[[wikilink]]` boosts, business-date recency | Finds the right concept note even when you forget the exact wording, reranks top hits, deduplicates overlapping chunks, and flags off-topic queries |
| **Measured speed (21k docs / 458k chunks)** | **17 ms** single query · **355 ms p50** (8-thread) · **16.1 MB** peak RSS | **556 ms p50** (4-thread concurrent, all switches ON) · **0 MB** idle RAM |

---

## Configuration (Offline to Full-Blood)

Default paths: `~/.config/keen/config.toml` and `~/.local/state/keen` on Linux/macOS (`%APPDATA%\keen` and `%LOCALAPPDATA%\keen` on Windows). Override with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

Here is a complete, ready-to-edit `config.toml`. Start with `kind = "none"` for offline use, or fill in `[provider]` and `[reranker]` for full semantic hybrid search:

```toml
[provider]
# Offline: kind = "none"
# Hybrid:  kind = "openai-compatible"
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # Or local Ollama: http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # Or bge-m3 / Qwen3-Embedding
native_dims = 3072                         # Must match your model's output dimensions
api_key_file = "~/.config/keen/api.key"    # Omit for keyless local servers like Ollama

[reranker]
enabled = false                            # Set true with any compatible /rerank endpoint
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # DashScope uses "/reranks"
api_key_file = "~/.config/keen/api.key"

[search]
full_blood = true   # true = enable every wired retrieval mechanism; false = tune 18 switches individually
limit = 10
context_chunks = 0  # Set to 1 or 2 to include neighboring chunks around each hit
auto_sync = true    # Detached, windowless background refresh after search (never blocks your query)

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
quantization = "int8"                      # "int8" (4x smaller, default) or "f32"
description = "Personal knowledge base"     # Optional one-line note shown per matched collection
dir_descriptions = { policy = "Current active decisions" }  # Optional per-directory one-liners (display only)
```

After switching from offline to `openai-compatible`, run `keen index` once to embed your chunks (unchanged paragraphs reuse existing vectors automatically).

Search results group optional descriptions under `contexts`. For `policy/archive/a.md`, the directory note for `policy/archive` takes precedence over `policy`. Editing these notes changes only what readers see.

<details>
<summary>What <code>full_blood = true</code> turns on (and where to tune all 18 switches)</summary>

With `full_blood = true` (default), `keen` automatically activates every wired mechanism without faking missing credentials: BM25F field weighting, CJK/identifier tokenization, exact phrase & exclusion operators, YAML frontmatter pre-filtering inside `sqlite-vec`, `[[wikilink]]` backlink boost, business-date recency decay, RRF fusion, MMR diversity, per-document quota, adjacent-chunk dedup, AutoCut tail trimming, off-topic safety signaling, query cache, bounded parallel search, and detached background auto-sync.

Every switch can be toggled independently when `full_blood = false`. See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** for all 18 switches, multi-vendor endpoint examples (OpenAI, DashScope, SiliconFlow, Ollama), and design invariants.

</details>

---

## Command Reference

Every CLI command outputs JSON to `stdout` and structured errors (`{"ok":false,"error":"..."}`) to `stderr` (exit codes: `0` ok, `1` runtime error, `2` usage error):

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config for a Markdown folder and build its initial keyword index (idempotent). |
| `keen search --query <text>` | Search indexed collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`, `--files` for a per-file list). |
| `keen get` | Fetch indexed chunks by ID or path, or read a line range from disk. `--max-bytes N` limits successful output to N UTF-8 bytes, including the final newline. |
| `keen index` | Build or incrementally refresh indexes (`--collection all`, or surgical `--path <file> --force`). |
| `keen miss` | Explain exactly why a specific note did not appear in a query's results (filtered out, excluded, unindexed, or ranked below cutoff). |
| `keen status` | Per-collection document, chunk, and vector counts plus profile hash. |
| `keen doctor` | Verify config, credentials, provider health, and index integrity (supports `--smoke-query`). |
| `keen prune` | List (and with `--apply` remove) orphaned SQLite files left behind by deleted collections. |
| `keen mcp` | Start the read-only MCP server over `stdio`. |

Everyday examples:

```bash
# Search with YAML frontmatter filters (pushed natively into sqlite-vec KNN)
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# List one entry per file instead of per chunk (skips snippets and neighbours)
keen search --query "architecture" --files

# Exact phrase & exclusion verified against original text ("C++" never matches plain "C")
keen search --query '"C++" -draft' --mode lexical

# Pass extra lexical hints (synonyms or translations) alongside your main query
keen search --query "cashflow" --lex "现金流" --lex "working capital"

# Read lines 1..80 of a matched note directly from disk
keen get --collection notes --path concepts/cashflow.md --from-line 1 --max-lines 80

# Cap the get response by real UTF-8 bytes; a truncated reply carries a resume cursor
keen get --collection notes --path concepts/cashflow.md --from-line 1 --max-bytes 8192

# Debug why a note didn't show up for a query
keen miss --collection notes --path concepts/cashflow.md --query "margin"

# Check health with a live end-to-end smoke query
keen doctor --smoke-query "cashflow"
```

With `--files`, `files` replaces `hits`. Each entry keeps the collection, path, chunk ID, line range and score. `--limit` counts distinct files across collections. For exact lookups such as `E0425` or a quoted phrase, keen can skip vector search and reranking. Pass `--mode hybrid` to opt out of this shortcut.

When `get` returns `truncated: true`, resume with `--from-line` set to `next_line`, or pass the remaining IDs starting at `next_id`. Indexed chunks can overlap. For continuous reading, start with `--from-line 1`. If the first line or chunk cannot fit, raise the budget to `next_chunk_bytes` when provided. A budget too small for the cursor itself returns an error.

---

## Why It Stays Tiny & Low-Maintenance

`keen` delegates every foundational layer to battle-tested public Rust crates and keeps custom code strictly to retrieval logic:

| Layer | Public Crate | Role |
| :--- | :--- | :--- |
| CLI & directory walk | `clap` · `ignore` | Argument validation and `.gitignore`-aware parallel traversal |
| YAML & Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | Safe frontmatter, code-fence-aware headings, optional AST chunking |
| Storage, FTS & vectors | `rusqlite` · SQLite FTS5 · `sqlite-vec` | Single-file ACID index, native pre-filtered KNN, 0 MB idle RAM |
| MCP & HTTP | `rmcp` · `ureq` · `rustls` | Official MCP `stdio` server and minimal synchronous HTTP/TLS |

Weekly Dependabot PRs track upstream stable releases automatically.

### Evolution Roadmap & Tech Tree

Any future work must preserve the core invariants: single static binary (~17 MB), zero daemon (0 MB idle RAM), strictly read-only on `.md` sources, and no forced re-embedding of existing vector indexes unless explicitly migrating embedding models.

#### 1. Wait for Upstream (Adopt & Delete Local Code)
Track upstream releases and test against existing indexes and 3-OS release targets before adopting:

1. **Retire `scripts/musl-compat.h` musl build shim** ([`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)): Remove the musl BSD `u_int*_t` compatibility header and force-include once upstream fixes the embedded SQLite header build on musl.
2. **Adopt upstream `f64` cosine/normalization accuracy** ([`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)): Upgrade `sqlite-vec` once our precision fix for `float32` scalar cosine distance and `vec_normalize` merges and ships in a stable release.
3. **Evaluate faster vector search.** Compare stable [`sqlite-vec` releases](https://github.com/asg017/sqlite-vec/releases) against the current exact scan on recall, latency, [filter correctness](https://github.com/asg017/sqlite-vec/issues/308), and migration cost before adopting `rescore` or `DiskANN` (target trigger: corpus approaching 1M+ vectors).
4. **Retire the default custom window chunker (`chunk.rs`)** ([`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)): Converge default chunking onto `text-splitter` once upstream exposes line/offset-friendly Markdown splitting with lighter CJK packaging.
5. **Keep the lightweight CJK tokenizer.** In [our static musl experiment](https://github.com/lindera/lindera-sqlite/issues/91), embedding Jieba grew the binary from 17.1 to 69.6 MB and switching tokenizers required rebuilding FTS. Revisit only when a compact, single-config CJK alternative emerges.

#### 2. Candidate Mechanisms (High Leverage, Gated by Trigger)
High-value upgrades that fit the single-binary budget, deferred until their trigger is met:

- **Golden-query regression suite (next best low-risk step):** Maintain an offline benchmark of real queries and expected note paths (nDCG/MRR) so ranking tweaks, `sqlite-vec` upgrades, and new mechanisms are verified quantitatively rather than by feel.
- **1-hop `[[wikilink]]` neighborhood expansion (`--expand-links`):** Pure SQLite lookup returning or boosting immediate link neighbors of top-K hits; captures most local-graph recall gains with zero new dependencies and zero vector rebuilds.
- **Contextual chunk prefixes (gate: next embedding-model migration):** Inject file path and heading breadcrumbs into embedded text only when a full re-embed is already required by an embedding model upgrade.
- **Optional reasoning reranker tier (gate: GA stability & low false-block rate):** Keep dedicated rerankers as the default; consider adding an opt-in reasoning-model rerank mode for cross-note causal queries only once provider safety false-positives and API stability are resolved.
- **Opt-in local query expansion:** Keep synonym/translation hints on the caller side via `--lex` by default; only add an optional expansion hook if direct human CLI queries frequently hit low-score/off-topic fallbacks.

#### 3. Keep Custom (Core Moat, Do Not Outsource)
Thin, Markdown-native retrieval layers that generic engines do not provide:

- **Agent-first budget & diagnostics:** `search --files`, byte-capped `get --max-bytes` with resume cursors, `--explain`, and `keen miss`.
- **Hybrid ranking & annealing pipeline:** Strict-exact lexical fast-path (protecting symbols like `CI/CD`), BM25F + RRF fusion, MMR diversity, per-document quota, adjacent-chunk dedup, AutoCut tail trimming, business-date recency decay, `[[wikilink]]` boost, and per-request rerank dedup.
- **Zero-reembed incremental sync & durability:** Line-shift FTS skip, `embed = false` fast bypass, post-retrieval low-priority background refresh (`nice +10`), cross-platform file locking, original-text phrase/exclusion verification, and bounded rotating diagnostics (`diaglog.rs`, 2 MiB cap).

---

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for the complete release history (`v0.1.0` through `v0.6.0`).

### v0.6.0

- **Upgrade in place.** Existing v0.5.1 indexes using the default `window` strategy need no rebuild or re-embedding. The next `keen index` refreshes backlinks and affected tokenizer rows once on local CPU without touching vectors.
- **Choose sources before reading.** Use `search --files` to pick a file and `get --max-bytes` to read within a budget. Both options are also available over MCP.
- **More accurate matches.** Identical chunks in different collections keep their own scores. Overlapping windows return the correct neighbours, and code examples no longer add backlink weight after the refresh.
- **Fewer provider calls.** Exact lookups can use lexical search alone. Identical passages share one rerank score per request, and collections with `embed = false` no longer trigger query embedding when searched on their own.

### v0.5.1

- **Source-aware wide windows:** Wide searches now keep each candidate’s collection, path and line range through pruning. This prevents missing sources and accidental merges at the tail of the candidate list. Only returned hits need snippets and requested context. Across 42 probes on six index snapshots, no hit lacked a source. No reindex is needed. The scoring formula is unchanged, though affected results can differ.
- **`rusqlite 0.44`:** SQLite `3.55.0`. In a dependency-only control static musl build the binary grows 57,472 B (+0.34%, 17,098,896 → 17,156,368 B). Existing indexes keep working.

### v0.5.0

- **Native metadata pre-filtering in `sqlite-vec`:** Filters run inside KNN before selecting top-k vectors, eliminating narrow-filter recall drops with zero index rebuild from `v0.4.5`.
- **Full Windows / macOS / Linux parity:** Native Windows config/index paths, windowless background refresh (`LockFileEx` + Win32 process liveness), and 3-OS native CI.
- **One-line native installers:** Unified `cargo-dist` release pipeline publishing 5 platform binaries, Shell/PowerShell installers, and SHA-256 checksums, plus idempotent `keen init` with automatic initial keyword indexing.

<details>
<summary>Previous releases (v0.4.0 – v0.4.5)</summary>

- **v0.4.5:** Preserve text around ultra-long base64 image lines; verify quoted phrases and exclusions against original text (`"C++"` no longer matches plain `C`); harden provider validation and single-file refresh.
- **v0.4.4:** Public-repo hygiene, modularized search pipeline, stderr-free `keen-core` library.
- **v0.4.3:** Deterministic CI tests, `keen init` hardening, poison-safe slot locks.
- **v0.4.2:** Introduced `keen init` subcommand and host-agnostic defaults.
- **v0.4.1:** Moved background refresh after retrieval, added `nice +10` child priority and strict input bounds.
- **v0.1.0 – v0.4.0:** See the full history in [CHANGELOG.md](CHANGELOG.md).

</details>

## License

[MIT](LICENSE)
