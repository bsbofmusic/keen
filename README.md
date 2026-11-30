# keen

A pure-Rust, single-binary, **read-only** hybrid retrieval blade over a local
Markdown vault: SQLite FTS5 BM25F for exact wording, sqlite-vec for meaning, an
optional reranker, fused into one comparable score. No server, no daemon, no
write path into your notes. It forks the retrieval core of `bsbofmusic/orderk`
with the LLM write-back subsystems ("jianling" / "sword_spirit") removed, and
replaces orderk's broken Chinese BM25. Two crates, one stripped binary, one
SQLite file per collection, read-only to everything but `index`.

## Why the Chinese fix matters

FTS5's `unicode61` tokenizer treats a whole run of Han characters as **one**
token, because every ideograph is a Unicode letter. Measured here: indexing
`现金流是资金流入与流出的时间序列` produced a single term, so querying `现金流`
matched **0 rows**. `trigram` fixes only needles of ≥ 3 characters, so the most
common Chinese query length — two characters — still failed. The fix, on the
index and the query side: (1) every CJK character becomes **its own token**;
(2) each whitespace-delimited query segment is wrapped in an FTS5 **phrase**
(`"现 金 流"`), so adjacency is still required; (3) segments are **AND**ed,
falling back to **OR** only when AND returns zero. Measured on 11,829 real
chunks: this costs **1.62 B/char** of contentless inverted index, against
**5.31 B/char** for character bigrams — phrase queries recover the adjacency
bigrams would have provided, for less disk.

## Install

```bash
cargo build --release            # Rust >= 1.75, no C++ runtime, no Python
install -m 0755 target/release/keen ~/.local/bin/keen
```

## Config

`~/.config/keen/config.toml` (`--config` / `$KEEN_CONFIG`); indexes at
`~/.local/state/keen/collections/<name>.sqlite` (`--index-dir` / `$KEEN_INDEX_DIR`).
Defaults are "offline, nothing enabled": every model-dependent knob is opt-in.

```toml
# ---- vendor-neutral template: fill in your own provider -------------------
[provider]
kind = "openai-compatible"            # "none" = offline, pure BM25F
base_url = "https://<your-openai-compatible-provider>/v1"
model = "<your-embedding-model>"
native_dims = <model output dims>     # validated; never guessed from a response
api_key_file = "~/.config/keen/secrets/<provider>.key"  # 0600 file, never inline
[provider.query_instruction]          # query side only, never documents
enabled = false                       # enable only if the model card says so
template = "Instruct: {task}\nQuery: {q}"
[reranker]
enabled = false                       # opt in; omit for pure BM25F + vectors
base_url = "https://<your-rerank-provider>/v1"
model = "<your-rerank-model>"
api_key_file = "~/.config/keen/secrets/<provider>.key"
endpoint_path = "/rerank"             # singular is the common case
candidates = 40
[reranker.margin_bypass]              # skip the remote call when top1 already wins
enabled = true                        # margin = 0.15, floor = 0.60
[search]                              # limit = 10, min_score = 0.0
context_chunks = 1                    # neighbouring chunks attached per hit
mmr_lambda = 0.72                     # 1.0 = relevance, 0.0 = diversity
max_per_path = 2                      # per-document quota; 0 disables
dedup_adjacent = true                 # collapse touching chunks from one file
[[collections]]
name = "wiki"
path = "~/memory-vault/wiki"
include_by_default = true
# mrl_dimensions = 1024               # omit = native dims; MRL models only
quantization = "int8"                 # or "f32"
recency_half_life_days = 0            # null/0 = off; correct for books
embed = true                          # latest_release_only = true by default
include_prefixes = []                 # exclude_prefixes = []

# ---- multi-vendor examples: only these values change ---------------------
#
# OpenAI
#   base_url = "https://api.openai.com/v1", model = "text-embedding-3-large"
#   native_dims = 3072, rerank: none
#
# Alibaba DashScope (note the PLURAL rerank path)
#   embed  base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
#          model = "qwen3.7-text-embedding"   native_dims = 1024
#   rerank base_url = "https://dashscope.aliyuncs.com/compatible-api/v1"
#          model = "qwen3.7-text-rerank"      endpoint_path = "/reranks"
#
# SiliconFlow
#   base_url = "https://api.siliconflow.cn/v1"
#   model = "Qwen/Qwen3-Embedding-4B"         native_dims = 2560 (MRL-capable)
#   rerank = "Qwen/Qwen3-Reranker-4B"         endpoint_path = "/rerank"
#
# Local ollama / llama-server / vLLM / TEI — same code path, no key file
#   base_url = "http://127.0.0.1:11434/v1"    model = "bge-m3"
#
# Offline
#   [provider] kind = "none"                  (no vectors, no rerank, pure BM25F)
```

`api_key_file` must be mode `0600`; the code refuses a key file readable by
group or other, and there is no way to pass a key inline.

## CLI

Seven verbs, all JSON on stdout, all flags `--kebab-case`.

```bash
keen index  --collection wiki            # the only writer
keen search --query "现金流 时间序列" --limit 5 --explain
keen search --query "rust borrow" --filter "status == 'stable' && tag contains 'lang'"
keen get    --ids 8f2c…,41ab…            # or --path concepts/现金流.md (relative to collection root)
keen status                              # effective switches + per-collection counts
keen doctor --smoke-query "已知短语"
keen miss   --query "…" --path concepts/现金流.md   # why did this note not come back?
keen mcp                                 # stdio MCP server
```

`--explain` adds `score_breakdown` (bm25_raw, bm25_norm, vec_sim, rrf, bonuses)
and `routing` (per-arm timings, `alpha`, candidates, rerank skip reason); `keen
miss --query … --path <rel>` replays the pipeline and names the first stage
that dropped that file.

## MCP

stdio, five tools, every one `readOnlyHint: true`. Gateway route `/mcp/keen`.

| tool | purpose |
|---|---|
| `keen_search` | hybrid retrieval; `query`, `collections`, `limit`, `filter`, `context_chunks`, `min_score`, `rerank`, `explain`, `lex` |
| `keen_get` | stored chunk text by id(s), or every chunk under one collection-relative path |
| `keen_status` | docs/chunks/vectors, profile hash, build time |
| `keen_doctor` | credential readability, provider config, per-collection health |
| `keen_metadata` | which frontmatter fields exist and their value distribution |

## Two layers of switches

| layer | knob | default | why |
|---|---|---|---|
| model | `provider.kind` / `base_url` / `model` / `native_dims` | none / 0 | no vendor is "the" right one; a wrong width corrupts storage |
| model | `provider.query_instruction.*` / `collection.mrl_dimensions` | off / native | only some models want a prefix or MRL truncation |
| model | `collection.recency_half_life_days` / `quantization` | null / `int8` | books never decay; `f32` only when recall beats size |
| model | `reranker.enabled` / `margin_bypass.*` | off / on (0.15, 0.60) | 380–1400 ms; skip when top1 already wins |
| model | `reranker.endpoint_path` | `/rerank` | `/reranks` exists; hard-coding breaks one vendor |
| mechanics | per-collection SQLite, SHA-256 addressing, shared prefilter | on | isolation, reuse; a filter on one arm only would change the fusion |
| mechanics | breadcrumbs, ~340-char chunks (≈512 tokens), 15% overlap | on | boundaries and context without a model |
| mechanics | weighted BM25F + CJK per-char tokens (AND→OR) | on | the whole point of the fork |
| mechanics | convex fusion, MMR, quota, dedup, floor | on | one long file must not own every slot |

## Offline and local

- **Cloud or local** — any OpenAI-compatible `/embeddings` plus a Cohere-style
  `/rerank`; ollama, llama-server, vLLM and TEI speak the same JSON, need no key
  and link no C++ runtime.
- **Offline** — `provider.kind = "none"` (or no key): the vector arm is absent
  and `alpha` is forced to **0.0**, which is pure BM25F, not pure vectors.

## Measured numbers

Real wiki collection: 410 documents → 3,289 chunks, Bailian `qwen3.7` 1024d.

| stage | latency |
|---|---|
| BM25 arm | ~50–200 ms |
| vector KNN arm | ~246 ms |
| rerank (40 candidates, remote) | ~380–1400 ms |
| end-to-end, remote embed + rerank | 0.77–1.9 s |
| offline (pure BM25) | 10–170 ms |

Vectors: 200k at int8/512d = **104 MiB** database, KNN `k=50` in **~218 ms**.

## Design invariants

- **Read-only.** `search` / `get` / `status` / `doctor` / `miss` / `mcp` open
  collection indexes with `SQLITE_OPEN_READ_ONLY`; only `index` writes. The
  `application_id = 0x4B45454E` ("KEEN") stamp refuses a foreign database.
- **One database per collection**, so rebuilding one corpus cannot invalidate
  another. **Profile hash** pins (provider, model, dims, quant): search reports
  `profile_mismatch` and `index` refuses, instead of blending two vector spaces.
  Changing the model means deleting that collection's sqlite and re-indexing.
- **Content-addressed vectors** (`vhash = sha256(provider|model|dims|text_hash)`):
  unchanged paragraphs are never re-embedded; identical text is embedded once.
- **Contentless FTS** (`content=''`, `contentless_delete=1`) makes `snippet()` and
  `highlight()` return NULL, so snippets come from `chunks.text` in Rust. **BM25
  weights** are `bm25(fts, 0.0, 3.0, 4.0, 2.0, 1.0, 0.5)` over `chunk_id
  (UNINDEXED), path, title, heading, body, tags`: the leading `0.0` is required
  because `bm25()` assigns weights positionally, and omitting it shifts every
  weight one slot. FTS5 scores are **negative** (better = more negative), so
  normalization is `|raw| / (1 + |raw|)`; the inverse form is a bug.

## Rebuild from scratch

```bash
rm -rf ~/.local/state/keen
keen index --collection all
keen doctor --smoke-query "已经知道会命中的短语"
```

Every run after that is incremental: only changed files and changed paragraphs
are redone.