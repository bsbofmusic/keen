<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**One 17 MB static binary. Zero daemon. Hybrid search for Markdown vaults and AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Architecture & Full Reference](docs/ARCHITECTURE.md)

</div>

Point `keen` at any folder of `.md` files (Obsidian vaults, project docs, exported chats) to search it from your terminal or inside an AI coding agent over MCP.

- **Read-only & disposable:** Never mutates your `.md` files. Indexes live in local SQLite files you can delete and rebuild anytime.
- **Zero-cost offline, instant hybrid:** Runs free offline with lexical, phrase, and YAML metadata search (**17 ms** single query, **16.1 MB** peak RSS on 21k docs / 458k chunks). Plug in any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) for full hybrid retrieval (**556 ms p50** at 4-thread concurrency, **0 MB** idle RAM).
- **Agent-native output:** Clean JSON on every CLI command and a pure `stdio` MCP server built on the official Rust SDK (`rmcp`).

## Design Creed

`keen` is built as a small-bore pocket cannon, not a platform. Every feature and PR is held to five rules:

1. **Minimal & thin:** One ~17 MB static executable across Linux, macOS, and Windows. No Docker, no background daemon, no bundled local LLM competing with your main agent for reasoning.
2. **Public crates first:** Delegate storage, parsing, vector math, HTTP/TLS, and MCP framing to battle-tested public Rust crates. Custom code stays strictly in the thin retrieval brain.
3. **High-leverage mechanics over heavy infra:** Match heavy RAG stacks using pure CPU/SQLite mechanics (exact lexical fast-path, metadata pushdown inside KNN, BM25F + RRF + MMR + AutoCut, `[[wikilink]]` boosts, business-date decay, byte-capped streaming reads) instead of servers and clusters.
4. **Subtract before adding:** Prefer deleting shims, dead paths, and transitive dependencies over adding abstractions. When an upstream crate closes a gap, retire the local code.
5. **Zero forced re-embedding:** Preserve on-disk vector compatibility across upgrades. Never force a full re-embed of existing indexes unless the user explicitly switches embedding models.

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

Prebuilt binaries with SHA-256 checksums for Linux (`x86_64` / `aarch64` static musl), macOS (`x86_64` / Apple Silicon), and Windows (`x86_64`) are on the [latest release page](https://github.com/bsbofmusic/keen/releases/latest). Build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+ and a C toolchain).

### 2. Index and search a folder

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow" --limit 3
```

`keen init` writes `config.toml` and builds the offline keyword index (safe and incremental to re-run). Every command emits structured JSON to `stdout`:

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

Add `keen mcp` (zero stderr noise over `stdio`) to Claude Code, Cursor, Codex, or any MCP host:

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

*(Pass the absolute path to `keen` if your MCP host does not inherit your shell `PATH`.)*

| MCP Tool | Role |
| :--- | :--- |
| `keen_search` | Hybrid or lexical search with ranked snippets, paths, and line ranges; triggers detached background refresh after returning. Pass `view="files"` for a deduplicated per-file list. |
| `keen_get` | Fetch chunks by ID/path or read live lines from disk (`from_line` / `max_lines`, marks `stale: true` if edited). `max_bytes` caps the compact JSON payload (excluding MCP envelope). |
| `keen_metadata` | Inspect actual YAML frontmatter fields and value distributions so agents write accurate `--filter` expressions. |
| `keen_status` | Per-collection document, chunk, and vector counts plus config fingerprint. |
| `keen_doctor` | Verify credentials, provider reachability, and SQLite index integrity. |

## Configuration

Default paths: `~/.config/keen/config.toml` and `~/.local/state/keen` on Linux/macOS (`%APPDATA%\keen` and `%LOCALAPPDATA%\keen` on Windows). Override with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

Keep `kind = "none"` for free offline mode, or fill `[provider]` and `[reranker]` for full hybrid search:

```toml
[provider]
# Offline: kind = "none"
# Hybrid:  kind = "openai-compatible"
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # Local Ollama: http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # Or bge-m3 / Qwen3-Embedding
native_dims = 3072                         # Must match model output dimensions
api_key_file = "~/.config/keen/api.key"    # Omit for keyless local endpoints

[reranker]
enabled = false                            # Set true for any compatible /rerank endpoint
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # DashScope uses "/reranks"
api_key_file = "~/.config/keen/api.key"

[search]
full_blood = true   # true = enable all wired mechanisms; false = tune 18 switches individually
limit = 10
context_chunks = 0  # Set 1 or 2 to include neighboring chunks around each hit
auto_sync = true    # Detached, windowless background refresh after search

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
quantization = "int8"                      # "int8" (4x smaller, default) or "f32"
description = "Personal knowledge base"    # Optional display-only note per collection
dir_descriptions = { policy = "Current active decisions" }  # Optional display-only per-dir notes
```

Run `keen index` once after enabling embeddings; unchanged paragraphs reuse compatible vectors automatically. Collection and directory descriptions appear under `contexts` (most specific directory wins) and never alter indexing or ranking.

<details>
<summary>What <code>full_blood = true</code> enables (18 switches reference)</summary>

Activates every wired mechanism without faking missing credentials: BM25F field weighting, CJK/identifier tokenization, original-text phrase & exclusion verification, `sqlite-vec` native metadata pre-filtering, `[[wikilink]]` backlink boost, business-date recency decay, RRF fusion, MMR diversity, per-document quota, adjacent-chunk dedup, AutoCut tail trimming, off-topic safety signaling, query cache, bounded parallel search, and detached background auto-sync.

Set `full_blood = false` to toggle any switch independently. See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** for all 18 switches, vendor endpoint examples (OpenAI, DashScope, SiliconFlow, Ollama), and internal invariants.

</details>

## CLI Cheat Sheet

Exit codes: `0` ok, `1` runtime error, `2` usage error. Errors emit `{"ok":false,"error":"..."}` to `stderr`.

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config and build initial offline keyword index (idempotent). |
| `keen search --query <text>` | Search collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`, `--files`). |
| `keen get` | Read chunks by ID/path or disk line ranges (`--from-line`, `--max-lines`, `--max-bytes`). |
| `keen index` | Build or incrementally refresh indexes (`--collection all`, or `--path <file> --force`). |
| `keen miss` | Explain exactly why a note missed a query (filtered, excluded, unindexed, or below cutoff). |
| `keen status` | Per-collection document, chunk, vector counts, and profile hash. |
| `keen doctor` | Verify config, credentials, provider health, and index integrity (`--smoke-query`). |
| `keen prune` | List (or `--apply` remove) orphaned SQLite files from deleted collections. |
| `keen mcp` | Start the read-only `stdio` MCP server. |

```bash
# YAML frontmatter filter (pushed directly into sqlite-vec KNN)
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# Lightweight per-file view (one entry per file, skips snippets and neighbors)
keen search --query "architecture" --files

# Original-text phrase & exclusion ("C++" never matches plain "C")
keen search --query '"C++" -draft' --mode lexical

# Extra lexical hints (synonyms or cross-language terms)
keen search --query "cashflow" --lex "现金流" --lex "working capital"

# Strict UTF-8 byte-capped read with resume cursor
keen get --collection notes --path concepts/cashflow.md --from-line 1 --max-bytes 8192

# Diagnose why a note did not rank, or run a live end-to-end check
keen miss --collection notes --path concepts/cashflow.md --query "margin"
keen doctor --smoke-query "cashflow"
```

- **Exact fast-path:** Lookups like `E0425` or quoted phrases can skip embedding and reranking automatically (pass `--mode hybrid` to opt out).
- **Resumable reads:** When `get --max-bytes` returns `truncated: true`, continue with `--from-line <next_line>` or remaining IDs from `next_id`. If one line or chunk exceeds the budget, raise it to `next_chunk_bytes`.

## Public Stack & Evolution Tech Tree

Foundational layers stay on upstream stable crates tracked weekly by Dependabot:

| Layer | Public Crate | Role |
| :--- | :--- | :--- |
| CLI & walk | `clap` · `ignore` | Argument validation and `.gitignore`-aware parallel scan |
| YAML & Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | Safe frontmatter, code-fence-aware headings, optional AST chunking |
| Storage, FTS & vectors | `rusqlite` · SQLite FTS5 · `sqlite-vec` | Single-file ACID index, native pre-filtered KNN, 0 MB idle RAM |
| MCP & HTTP | `rmcp` · `ureq` · `rustls` | Official MCP `stdio` server and minimal synchronous HTTP/TLS |

### 1. Wait for Upstream (Adopt & Delete Local Code)

Track upstream releases and verify against existing indexes and 3-OS release targets before adopting:

1. **Retire `scripts/musl-compat.h`** ([`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)): Drop the musl BSD `u_int*_t` shim once upstream fixes embedded SQLite header builds on musl.
2. **Adopt upstream `f64` cosine/normalization accuracy** ([`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)): Upgrade `sqlite-vec` once our precision fix for `float32` scalar cosine distance and `vec_normalize` ships in a stable release.
3. **Evaluate faster vector search:** Compare stable [`sqlite-vec` releases](https://github.com/asg017/sqlite-vec/releases) against exact scan on recall, latency, [filter correctness](https://github.com/asg017/sqlite-vec/issues/308), and migration cost before adopting `rescore` or `DiskANN` (trigger: corpus approaching 1M+ vectors).
4. **Retire default custom window chunker (`chunk.rs`)** ([`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)): Converge default chunking onto `text-splitter` once upstream exposes line/offset-friendly Markdown splitting with lighter CJK packaging.
5. **Keep lightweight CJK tokenization:** Embedding Jieba via `lindera-sqlite` grew the static musl binary from 17.1 to 69.6 MB ([`lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)) and required an FTS rebuild. Revisit only when a compact, single-config CJK alternative emerges.

### 2. Candidate Mechanisms (High Leverage, Gated by Trigger)

Deferred until their trigger justifies the complexity:

- **Golden-query regression suite (next best low-risk step):** Offline benchmark of real queries and expected note paths (nDCG/MRR) so ranking tweaks, `sqlite-vec` upgrades, and new mechanisms are measured rather than guessed.
- **1-hop `[[wikilink]]` neighborhood expansion (`--expand-links`):** Pure SQLite lookup returning or boosting immediate link neighbors of top-K hits; delivers most local-graph recall gains with zero new dependencies and zero vector rebuilds.
- **Contextual chunk prefixes (gate: next embedding-model migration):** Inject file path and heading breadcrumbs into embedded text only when a full re-embed is already required by an embedding model change.
- **Optional reasoning reranker tier (gate: GA stability & low false-block rate):** Keep dedicated rerankers as default; add an opt-in reasoning-model tier for cross-note causal queries only once provider safety false-positives and API stability are resolved.
- **Opt-in local query expansion:** Keep synonym/translation hints on the caller side via `--lex` by default; only add an optional local hook if human CLI queries frequently hit low-score/off-topic fallbacks.

### 3. Keep Custom (Core Moat, Do Not Outsource)

Thin, Markdown-native retrieval layers that generic engines do not provide:

- **Agent budget & diagnostics:** `search --files`, strict UTF-8 `get --max-bytes` with resume cursors, `--explain`, and `keen miss`.
- **Hybrid ranking & annealing pipeline:** Strict-exact lexical fast-path (protecting symbols like `CI/CD`), BM25F + RRF fusion, MMR diversity, per-document quota, adjacent-chunk dedup, AutoCut tail trimming, business-date recency decay, `[[wikilink]]` boost, and per-request rerank dedup.
- **Zero-reembed sync & durability:** Line-shift FTS skip, `embed = false` fast bypass, post-retrieval low-priority refresh (`nice +10`), cross-platform file locking, original-text phrase/exclusion verification, and bounded rotating diagnostics (`diaglog.rs`, 2 MiB cap).

## Changelog & License

Full release history (`v0.1.0` through `v0.6.0`): **[CHANGELOG.md](CHANGELOG.md)**. Licensed under **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)** (`SPDX-License-Identifier: LicenseRef-MITNC-1.0`).
