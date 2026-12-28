<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**An ultra-lightweight Markdown search blade.**

One statically linked Rust executable. 34 retrieval mechanisms. 18 independent switches. Full power by default.

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.91%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Keen roadmap](#keen-roadmap) · [Architecture & reference](docs/ARCHITECTURE.md)

</div>

Point it at a folder of `.md` files: an Obsidian vault, project docs, exported chats. Search from your terminal, or let an AI agent call it over MCP. Every hit comes back with a **file path and line numbers**.

`grep` and `ripgrep` match exact words. Forget how you phrased a note, and they miss it. Heavy RAG stacks understand meaning, but ask you to run Docker, a database server or a background daemon. keen takes neither path. Storage goes to SQLite FTS5 and embedded Turso. The retrieval layer packages classic mechanisms, optimized, into one executable. No Docker. No database server. No daemon.

## Why keen

- **Full power by default, or one switch at a time.** `full_blood = true` is the default and turns on every mechanism whose prerequisites are met. Set it to `false` and the 18 switches are controlled individually. `keen status` reports each switch's configured, available and effective state.
- **Pure lexical, or hybrid.** `--mode lexical` runs BM25F only. No model calls. No cost. No network. `--mode hybrid` adds vector search and reranking. With no mode given, quoted phrases, error codes like `E0425` and paths take an exact shortcut that skips model calls.
- **Local or cloud models.** Embeddings use an OpenAI-compatible API; reranking uses a Cohere-compatible API. Cloud options include OpenAI, SiliconFlow and DashScope; local options include Ollama, llama-server, vLLM and TEI. keen links no inference runtime of its own.
- **Offline by default.** `keen init` builds a keyword index right away. Keyword, phrase and YAML metadata searches need no API key.
- **Classic mechanisms, packaged.** Field-weighted BM25F, reciprocal rank fusion, intent-weighted convex combination, MMR diversity, AutoCut cliff trimming and FTS5 NEAR proximity boosts, plus position-aware rerank weights adapted from [QMD](https://github.com/tobi/qmd). `keen status` lists 34 mechanisms in all.
- **Built for Chinese too.** CJK text is indexed per character and matched as phrases. If `Keen语义搜索` misses, keen splits the script boundary and retries. Long unspaced CJK queries fall back to character bigrams, rarest first.
- **Filter first, then search exactly.** YAML frontmatter filters apply to both the keyword and vector arms, before the nearest vectors are chosen. Vector search is exact cosine.
- **Clean results.** Per-file quotas, adjacent-chunk dedup, cross-file duplicate removal and MMR keep copies from crowding the list, and AutoCut trims at a score cliff. Unverified vector-only hits stay hidden by default, which helps an agent see when the vault has no answer.
- **Missed a note? See why.** `keen miss` traces the stage that dropped it.
- **Original text within an agent's budget.** Results start as snippets. `keen get --max-bytes` reads source lines under a byte cap and returns a resume cursor when truncated. A path with line numbers reads the current file from disk and marks `stale: true` if it changed.
- **No paying twice for embeddings.** Unchanged text is never re-embedded. Identical text within a collection reuses its vector, and a frontmatter-only change touches no vector.
- **Read-only, rebuildable.** The Markdown files are the source of truth; keen never edits them. Vector pages, the FTS5 index and ID mappings commit or roll back together in local SQLite. Nothing goes to Turso Cloud. External embedding and reranking services still receive the inputs you configure.
- **Catches up after the answer.** Once results are returned, a low-priority background refresh updates the index without blocking the query.
- **Made for agents.** `keen mcp` serves 5 read-only MCP tools over stdio. DeepSeek Harness users can install [dsh-keen](https://github.com/bsbofmusic/dsh-keen).

## Quick Start (3 Steps)

### 1. Install

Keen runs on **Linux x86-64 and ARM64**. The [latest release](https://github.com/bsbofmusic/keen/releases/latest) includes both static musl archives, the shell installer and SHA-256 checksums.

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

To build from source, run `cargo install --locked --path crates/keen-cli` from the repository root with Rust 1.91 or later and a C toolchain.

### 2. Index and search a folder

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow" --limit 3
```

`keen init` creates `config.toml` and the offline keyword index. Repeating it for the same collection is incremental. When switching `--index-dir` with `init --force`, use a separate `--config` or keep passing the paths shown in `next`.

Here are selected fields from a sample search.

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

For **DeepSeek Harness (DSH)**, install [dsh-keen](https://github.com/bsbofmusic/dsh-keen) on Web or Desktop. In chat, use `/keen local` to reuse Keen's defaults or `/keen /home/me/notes` to build a private offline keyword index on the DSH host.

DSH connects directly to Keen over MCP. For a private index, check the configuration and index paths in the connector before upgrading. Reconnect with the updated executable and the directory you intend to use.

| MCP Tool | Role |
| :--- | :--- |
| `keen_search` | Search across collections with snippets, paths and line ranges. A detached refresh may start once the answer is ready. Pass `view="files"` for one result per file. |
| `keen_get` | Fetch indexed chunks by `ids` (up to 50 distinct IDs) or `path`. Add `from_line` or `max_lines` to a path to read live lines from disk. Edits show `stale: true`. `max_bytes` caps the compact JSON payload, excluding the MCP envelope. |
| `keen_metadata` | Inspect actual YAML frontmatter fields and value distributions so agents write accurate `--filter` expressions. |
| `keen_status` | Inspect effective switches, counts and the embedding profile hash for each collection. |
| `keen_doctor` | Check key files, provider settings, index health and recent diagnostics. For a live query, use `keen doctor --smoke-query <text>` on the CLI. |

## CLI Cheat Sheet

Exit codes are `0` for success, `1` for runtime errors and `2` for argument parsing errors. Check `stderr` for JSON errors and `stdout` for `doctor` and partial indexing reports.

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config and build initial offline keyword index (idempotent). |
| `keen search --query <text>` | Search collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`, `--files`, `--rerank`, `--full-blood`). |
| `keen get` | Read chunks by ID/path or disk line ranges (`--from-line`, `--max-lines`, `--max-bytes`). |
| `keen index` | Build or refresh indexes (`--collection all`, or `--collection notes --path <file> --force` to rebuild one file; `--no-embed` skips embedding for that run). |
| `keen miss` | Trace a note through one search with your configured defaults. Pass the same `--query`, `--collection` and `--filter` plus the expected `--path`. |
| `keen status` | Per-collection document, chunk and vector counts, profile hash, and the 34 mechanisms and 18 switches. |
| `keen doctor` | Check config, credentials, indexes and logs. Add `--smoke-query <text>` for a live test. |
| `keen prune` | List (or `--apply` remove) orphaned SQLite files from deleted collections. |
| `keen mcp` | Serve read-only tools over `stdio`. Searches can refresh the local index. |

```bash
# Pure lexical search: no model calls
keen search --query "cashflow" --mode lexical

# Filter by YAML frontmatter before selecting the nearest vectors
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# Lightweight per-file view (one entry per file, skips snippets and neighbors)
keen search --query "architecture" --files

# Quoted phrase and exclusion ("C++" matches "c++" but skips plain "C")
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

`keen miss` can incur the normal model costs of a search. It checks the index and filter first. An exclusion may require another local lookup using the same query vector. In `dropped_at`, `rerank_window` means the model never saw the file. `vector_verification` means it saw the file and scored it too low. In `notes`, `rerank_skipped:soft_budget_exhausted` means there was too little time left to start optional reranking. [How to read the trace](docs/ARCHITECTURE.md#diagnosing-a-missing-note)

## How a query becomes a result

| What you want to do | How keen handles it |
| :--- | :--- |
| Keep the `++` in `C++` | Quote `"C++"` to require the symbols in both keyword and semantic matches. Quoted phrases ignore case and collapse whitespace. Spaces between CJK characters are optional. With no explicit mode, `E0425`, `/mcp/keen` and quoted phrases can skip model calls. `--mode hybrid` disables this shortcut. |
| Exclude a word | `-path` checks the path, title, heading, body and tags. A `path` label added by keen does not count. The same applies to `-status` and `-source`. |
| Mix scripts without spaces | If `Keen语义搜索` misses, keen retries as `Keen 语义搜索`. For long CJK queries it samples up to 32 distinct character pairs from both ends and tries rare pairs first. |
| Search only matching notes | Keen filters before choosing the nearest vectors by cosine distance. Ties go to the smaller vector ID. If the ten closest notes are drafts, a search for published notes can still find the eleventh. |
| Use different words | You remember "money I can't get back", but the note says "sunk costs"; vector search can still find it. By default, when keywords miss but vectors are close enough, keen can make one extra call to the configured reranker to check up to 16 hits. Unverified hits stay hidden. |
| Search several collections | Each collection's top hit gets a rerank slot as space allows. The model sees the title, section and passage together. Identical inputs share a score. After a successful rerank, only scored hits can appear. |
| Request reranking | `margin_bypass` can skip reranking on a wide lead only if the leader matches the query terms directly. With `--rerank on`, even a wide lead triggers a rerank request. |
| See fewer copies | For multiple passages with MMR active (`mmr_lambda < 1`), keen checks for identical text among eligible passages and downranks similar ones. Only kept passages count toward file quotas and block adjacent chunks. AutoCut trims at a sharp score drop. Use `--files` to keep distinct files with identical text. |

<details>
<summary>How much of the score comes from the reranker?</summary>

Keen adapts [QMD](https://github.com/tobi/qmd)'s position-aware blending. The initial score combines lexical and vector relevance. Use the first matching row below.

| After a successful rerank | Initial weight | Rerank weight | Effect |
| :--- | ---: | ---: | :--- |
| No lexical hits, vector-only verification | 0% | 100% | The best rerank score must reach 0.55. Only scores of at least 0.35 survive. No bonuses apply. |
| Other candidates without a direct lexical hit or with a rerank score below 0.20 | 25% | 75% | Give the model more influence. Below 0.20, drop recency, proximity and backlink bonuses. |
| Direct hit, initial rank 1 to 3 | 75% | 25% | Protect strong literal matches near the top. |
| Direct hit, initial rank 4 to 10 | 60% | 40% | Balance initial relevance with the passage assessment. |
| Direct hit, initial rank 11 or lower | 40% | 60% | Give lower-ranked passages more room to move up. |

Run `keen search --query "cashflow" --explain`. Check `routing.switches` for this request's rerank setting and `score_breakdown.rerank_applied` for each hit. Only hits with `rerank_applied` set to `true` show `rerank_weight`. [Full scoring rules](docs/ARCHITECTURE.md#fusion-reranking-and-verification)

</details>

## Configuration

Keen reads `~/.config/keen/config.toml` and stores indexes in `~/.local/state/keen`. Override them with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

For offline use, keep `[provider]` at `kind = "none"` and omit `[reranker]`. For hybrid search, adapt the example below. Omit `[reranker]` if you only want embeddings. Set key file permissions to `0600`.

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
full_blood = true   # Full power: enable every mechanism whose prerequisites are met; false = follow the 18 individual switches
limit = 10
context_chunks = 1  # 0 to 3 neighboring chunks on each side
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

**Control model costs.** A remote embedding service receives the text it embeds. A remote reranker receives the query and selected passages. For one offline search, use `--mode lexical`. This also prevents its background refresh from embedding new text. `keen index --no-embed` skips embedding for that run. A later hybrid refresh can fill missing vectors. [Embedding limits apply per collection](docs/ARCHITECTURE.md#indexing-and-background-refresh).

**Rerank instructions.** When `instruct` is absent from `[reranker]`, keen sends a retrieval instruction only for model names containing `qwen3` (case-insensitive). You can supply a custom string for any model. Set `instruct = ""` to omit the field if the endpoint rejects it.

**What if the keywords miss?** A note about a carry-on's weight can rank first when you ask about its size. In a [test with 32 synthetic notes and 128 questions](docs/SEMANTIC-CHECK.md), a cosine cutoff of 0.62 would have kept just one correct BGE answer. With E5 it would have returned a hit for every question, including all 96 with no answer.

By default, keen hides vector-only hits unless a reranker verifies them. Try a term from the note with `--lex` or configure a reranker. To allow unverified matches at the risk of false positives, set `off_topic_lexical_grounding = false` under `[search]`. With `off_topic_signal` active, a vector-only search still stops if the best cosine is below `[provider.off_topic].low` (default 0.35). This setting leaves automatic reranking unchanged.

<details>
<summary>How <code>full_blood</code> resolves the 18 switches in <code>keen status</code></summary>

`[search].full_blood` defaults to `true`. Set it to `false` to follow individual settings. With a reranker URL and model configured, omitting `[reranker].enabled` follows `full_blood`. Explicit `true` or `false` takes precedence. For one hybrid search, `--rerank on` or `--rerank off` (MCP `rerank: true` or `false`) overrides that choice. `--mode lexical` skips both models and rejects `--rerank on`.

| Effective state names | Behaviour with `full_blood = true` |
| :--- | :--- |
| `vectors`, `rerank`, `margin_bypass`, `off_topic_signal`, `synonyms` | Require a configured provider, reranker or synonym groups as applicable. |
| `identifier_split`, `cjk_long_query_fallback`, `query_operators`, `proximity_boost`, `backlink_boost` | Enable lexical processing and ranking signals. |
| `autocut`, `per_document_quota`, `mmr`, `adjacent_dedup`, `neighbour_readback` | Enable result controls. `max_per_path = 0` removes the quota. |
| `auto_sync`, `query_cache`, `off_topic_lexical_grounding` | Respect explicit `false` for `auto_sync`, `query_cache_enabled` and `off_topic_lexical_grounding` in `[search]`. |

`[search].parallel` defaults to `true` and is independent of these 18 states. See the [configuration reference](docs/ARCHITECTURE.md#two-layers-of-switches) for the corresponding keys.

</details>

## Components

| Layer | Components | Role |
| :--- | :--- | :--- |
| CLI & file discovery | `clap` · `ignore` | Argument validation and parallel scans that respect `.gitignore` |
| YAML & Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | Frontmatter, headings outside code fences and optional structural chunking |
| Storage & search | `rusqlite` · SQLite FTS5 · `turso_core` · `turso_sqlite` | One index per collection, weighted BM25 and exact cosine search over stored vectors |
| MCP & HTTP | `rmcp` · `tokio` · `ureq` | MCP over `stdio` and synchronous HTTP with `rustls` |

[Dependencies and pinned versions](docs/ARCHITECTURE.md#upstream-dependencies) · [How to compare accuracy, latency and indexing costs](docs/ARCHITECTURE.md#upgrade-and-retirement-criteria)

## Upgrading to Keen 0.8

Keen 0.8 supports only Turso indexes (schema 2). On 0.7.x, check each collection's `vector_backend` in `keen status` before upgrading. Run `keen doctor` after updating the executable.

- **Complete 0.7.x indexes marked `turso`** can be reused with their vectors. Keep your settings and index directory, then restart any running `keen mcp` processes. The default `int8` quantization is unchanged.
- **If the index uses an older format or fails the format check**, keep the old directory. Keen 0.8 won't search or overwrite these indexes and has no migration command. Even for keyword-only collections, point `KEEN_INDEX_DIR` at a new directory and [rebuild from Markdown](docs/ARCHITECTURE.md#rebuild-from-markdown). Use that directory for search and MCP. Recreating vectors can incur charges.

<details>
<summary>Search and indexing tips</summary>

| Remaining limit | Practical workaround |
| :--- | :--- |
| Raw YAML values named `title`, `path` or `tag` can differ from the built-in fields | Filter on the actual title, relative file path and `tags` list. Notes with only YAML have no chunks and may be absent from metadata counts. |
| Custom numbers compare as text | `seats > 9` can miss `12`. Use equality or compare numbers after retrieval. |
| Bare words like `path`, `heading` and `src` can match index labels | Quote the words, then read the matching lines. |
| A missing ID at the end can cause early truncation even if the complete response would fit | Retry with `next_chunk_bytes` to leave room for a resume cursor. |
| Moving text and leaving a redirect can cost an extra embedding | Index the new location before changing the old note to improve reuse. |
| The scanner can skip ordinary `releases/` subdirectories or equal-size edits preserving the exact timestamp | Disable `latest_release_only` for ordinary folders. Use `--force` on known edits, allowing for re-embedding costs. |
| A killed first `init` can leave an index of uncertain ownership | Inspect the files and retry with a different collection name or index directory. |

For a missing `sources` link, [refresh the note that declares it](docs/ARCHITECTURE.md#repair-a-missing-backlink).

</details>

## Keen roadmap

These are proposals. See the [changelog](CHANGELOG.md) for shipped features.

| Idea | Decision | Why |
| :--- | :--- | :--- |
| Compare releases on the same questions | Expand the [bilingual test](docs/SEMANTIC-CHECK.md) to full searches | Include exact names, paraphrases and unanswerable questions. Track the first correct rank, useful hits in the top ten, false positives and model calls. |
| Follow `[[wikilink]]` once | Try on a small sample | A search might find meeting minutes when the answer is in a linked decision. Follow one link and measure the extra answers and time. |
| Suggest synonyms automatically | Keep `--lex` and synonym groups | A nickname can miss a formal term. If this happens often, check how many useful and unrelated notes automatic suggestions add. |
| Rerank several notes together | Keep it optional | For questions that need two sources, check whether the model finds both and how much time and money the extra calls cost. |
| Include paths and titles in embeddings | Wait for a planned model change | A passage labelled "Scope" gives few clues about which contract it covers. Adding a title requires new vectors. Test it when re-embedding is already planned. |
| Prefilter with binary vectors | Defer | A 1,024-dimensional code takes 128 bytes at 1 bit per dimension. Rescoring cannot recover hits discarded in the first pass. A second index also needs updates. |

## Changelog & License

See the [release history](CHANGELOG.md). Licensed under [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) (`SPDX-License-Identifier: LicenseRef-MITNC-1.0`). Section 2 defines excluded parties and the terms for independent users.
