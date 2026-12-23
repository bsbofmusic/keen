<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**One binary. No daemon. Hybrid search for Markdown vaults and AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Architecture & Full Reference](docs/ARCHITECTURE.md)

</div>

Point `keen` at any folder of `.md` files (Obsidian vaults, project docs, exported chats) to search it from your terminal or inside an AI coding agent over MCP.

- **Read-only vault.** Each collection gets a rebuildable SQLite index. The static [v0.6.0 Linux x86-64 binary](https://github.com/bsbofmusic/keen/releases/tag/v0.6.0) measured about 17 MB unpacked.
- **Offline by default.** Search words, phrases and YAML metadata without an API key. Add OpenAI-compatible embeddings and an optional Cohere-style reranker for hybrid search. See the [measurements](docs/ARCHITECTURE.md#measured-numbers) for latency and memory use.
- **Agent-ready.** Read JSON from the CLI or connect over `stdio` using the official Rust MCP SDK (`rmcp`).

**Upgrading to v0.6.1 from v0.6.0?** Keep your embedding profile and default `window` chunking. The next `keen index` skips unchanged documents and reuses all existing vectors. [Release notes](CHANGELOG.md#v061-2026-12-23)

## Design Creed

Five rules keep this pocket cannon small.

1. **Ship one executable per platform.** Linux, macOS and Windows need no Docker, daemon or bundled LLM.
2. **Use public crates first.** Leave storage, parsing, vector math, HTTP/TLS and MCP framing to upstream libraries.
3. **Make SQLite do the work.** Combine FTS5 weighted BM25, filtered KNN and a small ranking pipeline. Keep reads within the agent’s byte budget.
4. **Subtract before adding.** Retire shims and duplicate paths as upstream libraries catch up.
5. **Protect existing vectors.** Keep compatible indexes usable across upgrades. Make changes to the embedding profile or chunking an explicit choice.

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

`keen init` creates `config.toml` and the offline keyword index. Repeating it for the same collection is incremental. A search over a sample note returns these fields, among others.

```json
{
  "hits": [
    {
      "collection": "notes",
      "chunk_id": "ck_3212ddb12a080863e39f89ca",
      "path": "cashflow.md",
      "heading": "Cashflow",
      "line_start": 1,
      "line_end": 3,
      "snippet": "# Cashflow Operating cashflow. 现金流。"
    }
  ]
}
```

### 3. Connect to your AI agent (MCP)

Add `keen mcp` to a `stdio` MCP host such as Cursor or Codex.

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
| `keen_search` | Search across collections with snippets, paths and line ranges. A detached refresh may start once the answer is ready. Pass `view="files"` for one result per file. |
| `keen_get` | Fetch chunks by ID/path or read live lines from disk (`from_line` / `max_lines`, marks `stale: true` if edited). `max_bytes` caps the compact JSON payload (excluding MCP envelope). |
| `keen_metadata` | Inspect actual YAML frontmatter fields and value distributions so agents write accurate `--filter` expressions. |
| `keen_status` | Inspect effective switches, counts and the embedding profile hash for each collection. |
| `keen_doctor` | Check key files, provider settings, index health and recent diagnostics. For a live query, use `keen doctor --smoke-query <text>` on the CLI. |

## Configuration

Linux and macOS use `~/.config/keen/config.toml` and `~/.local/state/keen`. Windows uses `%APPDATA%\keen\config.toml` and `%LOCALAPPDATA%\keen`. Override them with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

For offline use, keep `[provider]` at `kind = "none"` and omit `[reranker]`. For hybrid search, adapt the example below. Omit `[reranker]` if you only want embeddings. On Unix, set key file permissions to `0600`.

```toml
[provider]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # Local Ollama: http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # Or bge-m3 / Qwen3-Embedding
native_dims = 3072                         # Must match model output dimensions
api_key_file = "~/.config/keen/openai.key" # Omit for keyless local endpoints

[reranker]
enabled = true
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # DashScope uses "/reranks"
api_key_file = "~/.config/keen/siliconflow.key"
# instruct = ""                            # Disable the automatic Qwen3 instruction

[search]
full_blood = true   # Use available mechanisms with the exceptions below
limit = 10
context_chunks = 1  # 0–3 neighboring chunks on each side
auto_sync = true    # Detached, windowless background refresh after search

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
embed = true
quantization = "int8"                      # Default, one byte per component vs four for "f32"
description = "Personal knowledge base"    # Optional display-only note per collection
dir_descriptions = { policy = "Current active decisions" }  # Optional display-only per-dir notes
```

Offline initialization writes `embed = false`. To switch to hybrid, configure the provider and set `embed = true` for the collection. The old index has a different profile. Point `KEEN_INDEX_DIR` at a fresh directory for both indexing and search. This affects every collection. Run `keen index` for default collections or `keen index --collection all` for all of them.

With a compatible profile, incremental indexing reuses unchanged vectors. Descriptions appear in `contexts` only, with the most specific directory taking precedence.

**Rerank instructions.** When `instruct` is absent from `[reranker]`, keen sends a retrieval instruction only for model names containing `qwen3` (case-insensitive). You can supply a custom string for any model. Set `instruct = ""` to omit the field if the endpoint rejects it.

<details>
<summary>How <code>full_blood</code> resolves the 18 switches in <code>keen status</code></summary>

`[search].full_blood` defaults to `true`. A configured reranker URL and model can activate reranking even with `enabled = false`. Use `--rerank off` for one query, or set `full_blood = false` to follow individual settings. `--mode lexical` skips both embedding and reranking.

| Effective state names | Behaviour with `full_blood = true` |
| :--- | :--- |
| `vectors`, `rerank`, `margin_bypass`, `off_topic_signal`, `synonyms` | Require a configured provider, reranker or synonym groups as applicable. |
| `identifier_split`, `cjk_long_query_fallback`, `query_operators`, `proximity_boost`, `backlink_boost` | Enable lexical processing and ranking signals. |
| `autocut`, `per_document_quota`, `mmr`, `adjacent_dedup`, `neighbour_readback` | Enable result controls. `max_per_path = 0` removes the quota. |
| `auto_sync`, `query_cache`, `off_topic_lexical_grounding` | Respect explicit `false` for `auto_sync`, `query_cache_enabled` and `off_topic_lexical_grounding` in `[search]`. |

`[search].parallel` defaults to `true` and is independent of these 18 states. See the [configuration reference](docs/ARCHITECTURE.md#two-layers-of-switches) for the corresponding keys.

</details>

## CLI Cheat Sheet

Exit codes are `0` for success, `1` for runtime errors and `2` for argument parsing errors. Check `stderr` for JSON errors and `stdout` for `doctor` and partial indexing reports.

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config and build initial offline keyword index (idempotent). |
| `keen search --query <text>` | Search collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`, `--files`). |
| `keen get` | Read chunks by ID/path or disk line ranges (`--from-line`, `--max-lines`, `--max-bytes`). |
| `keen index` | Build or refresh indexes (`--collection all`, or `--collection notes --path <file> --force` to rebuild one file). |
| `keen miss` | Explain exactly why a note missed a query (filtered, excluded, unindexed, or below cutoff). |
| `keen status` | Per-collection document, chunk, vector counts, and profile hash. |
| `keen doctor` | Check config, credentials, indexes and logs. Add `--smoke-query <text>` for a live test. |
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
keen get --collection notes --path cashflow.md --from-line 1 --max-bytes 8192

# Diagnose why a note did not rank, or run a live end-to-end check
keen miss --collection notes --path cashflow.md --query "margin"
keen doctor --smoke-query "cashflow"
```

Resume a truncated read with `--from-line <next_line>` or the remaining IDs starting at `next_id`. If one source line exceeds the budget, raise `--max-bytes` to `next_chunk_bytes` or use `keen get --ids <chunk_id>`. `keen doctor` reads up to 1 MiB of recent logs. When `counts_24h_truncated` is true, the 24-hour counts are lower bounds.

## How a query becomes a result

| Stage | What happens |
| :--- | :--- |
| Exact lookups | With mode omitted, `E0425`, `/mcp/keen` and quoted phrases can skip embedding and reranking. `--mode hybrid` opts out. Lexical search checks bare `a/b/c` and `C++` literally. Bare `C++` still allows vector matches, so quote it to require the spelling everywhere. |
| Words and exclusions | SQLite FTS5 weighted BM25 ranks matches. Quoted lookups stream one ranked query per pass. Lexical, vector and proximity searches check exclusions against path, title, heading, body and tags. Generated labels alone cannot trigger `-path`, `-status` or `-source`. |
| CJK fallback | `Keen语义搜索` can retry as `Keen 语义搜索`. Long unspaced queries try rare bigrams first, sampling at most 32 distinct pairs from both ends. |
| Filtering | Document-only vector filters evaluate metadata once per document and expand matching paths before KNN. Conditions on `heading` or `text` and pushed-down exclusions keep per-chunk checks. |
| Verification | With default grounding and no lexical hits, low cosine stops the search. Otherwise a reranker must verify a pool of up to 16 vector hits. This lets translations and paraphrases through while suppressing unverified results. `keen miss` explains which check failed. |
| Reranking | The pool reserves each collection’s top hit as space allows. SQLite supplies title, section and passage. Identical rendered inputs share a score. `margin_bypass` requires direct lexical evidence for the leading hit. `--rerank on` overrides it. |
| Ordering | RRF merges candidate lists. Rerank weight depends on initial position and lexical evidence. Very low rerank scores suppress bonuses. Recency applies after reranking. A successful rerank keeps only judged hits. |
| Diversity | With MMR active, `text_hash` removes exact copies. Adjacent chunks are identified by `seq`. After per-file quotas, MMR compares character trigrams by Jaccard similarity. AutoCut trims sharp score drops. `--files` keeps distinct files even when their text matches. |

## Public Stack & Evolution Tech Tree

Foundational layers stay on upstream stable crates tracked weekly by Dependabot:

| Layer | Public Crate | Role |
| :--- | :--- | :--- |
| CLI & walk | `clap` · `ignore` | Argument validation and `.gitignore`-aware parallel scan |
| YAML & Markdown | `serde-saphyr 3.1` · `pulldown-cmark` · `text-splitter` | Frontmatter, fence-aware headings, optional structural chunking |
| Storage, FTS & vectors | `rusqlite 0.44` · SQLite FTS5 · `sqlite-vec 0.1.9` | One index per collection, weighted BM25 and pre-filtered KNN |
| MCP & HTTP | `rmcp 3.17` · `tokio 1.55` · `ureq` · `rustls` | Official MCP `stdio` server and synchronous HTTP/TLS |

### 1. Upstream fixes and retirement criteria

`sqlite-vec` stays pinned to `=0.1.9`. The `0.1.10-alpha.4` amalgamation references C sources missing from its archive ([#387](https://github.com/asg017/sqlite-vec/issues/387)). Check stable builds against existing indexes and all five release targets before upgrading.

| Track | When to adopt or remove local code |
| :--- | :--- |
| Exact vector scan | Benchmark x86 AVX2 int8 [#379](https://github.com/asg017/sqlite-vec/pull/379), ARM NEON int8 [#377](https://github.com/asg017/sqlite-vec/pull/377), skipping fully filtered blocks [#330](https://github.com/asg017/sqlite-vec/pull/330), heap selection [#378](https://github.com/asg017/sqlite-vec/pull/378) and runtime CPU dispatch [#307](https://github.com/asg017/sqlite-vec/pull/307). Check f64 accumulation for float32 cosine and normalization [#376](https://github.com/asg017/sqlite-vec/pull/376). |
| Approximate search | Keep exact KNN until DiskANN [#348](https://github.com/asg017/sqlite-vec/pull/348) and IVF [#350](https://github.com/asg017/sqlite-vec/pull/350) respect `rowid IN` and distance constraints pass [#308](https://github.com/asg017/sqlite-vec/issues/308) / [#316](https://github.com/asg017/sqlite-vec/pull/316). Then compare recall, latency and migration cost. |
| Linux musl | Remove `scripts/musl-compat.h` and the forced include once both musl builds work without the BSD aliases ([#314](https://github.com/asg017/sqlite-vec/issues/314)). |
| Markdown and CJK | [text-splitter#1434](https://github.com/benbrandt/text-splitter/issues/1434) concerns folding inline `data:image` base64 while preserving offsets. Keep `window` as the default. Revisit a dictionary tokenizer only if its size and FTS rebuild cost are justified. |
| Build and diagnostics | Drop the `actions/checkout = "v7"` override when the selected `cargo-dist` generates it by default ([#2508](https://github.com/axodotdev/cargo-dist/pull/2508)). Once the Rust minimum reaches 1.91, replace `diaglog::floor_char_slice` with [`str::floor_char_boundary`](https://doc.rust-lang.org/std/primitive.str.html#method.floor_char_boundary). |

### 2. Evolution roadmap

These are candidates for future work.

- Measure ranking changes against real queries and expected paths using nDCG and MRR.
- Test one-hop `[[wikilink]]` expansion in SQLite if link neighbours improve recall.
- Evaluate path and heading prefixes for **embedding** at the next model migration that already requires re-embedding.
- Evaluate an optional reasoning reranker for cross-note questions once API stability and false rejection rates allow it.
- Keep expansion with callers via `--lex` unless frequent low-confidence CLI searches justify a local option.

### 3. What stays in keen

Keep Markdown-specific ranking, source verification, byte budgets and diagnostics together. Reuse vectors when only line numbers move. Skip in-degree lookups for empty `links` tables. Refresh the index after retrieval under a per-collection lock.

## Changelog & License

See the [release history through v0.6.1](CHANGELOG.md). Licensed under [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) (`SPDX-License-Identifier: LicenseRef-MITNC-1.0`). Section 2 defines excluded parties and the terms for independent users.
