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

An unspaced sentence still has no phrase to match (`小钢炮架构设计原则`), so the
last tier falls back to character bigrams. OR-ing *every* bigram at once matched
~9k rows on the 144k-chunk sessions collection, and FTS5 had to BM25-score all of
them (~2.3–2.6 s, and similar on the 209k-chunk wechat collection). The bigrams
are now ordered by document frequency read from the FTS index itself and added
rarest-first, stopping as soon as enough candidates exist; if nothing is found
the full OR still runs, so recall does not regress. Measured on that query: BM25
time on `sessions` fell from ~2.5 s to roughly 0.15–0.6 s.

## Recency uses a business date, not mtime

`docs.mtime` answers "when was this file last written", which is not the same
question as "when does this conversation belong". A bulk re-clean — a WeChat
export rewritten by a newer cleaner, say — restamps years-old files with today's
mtime, and decay then treats a 2022 conversation and a 2026 one identically.
Recency therefore resolves a **business date** per candidate chunk, first match
wins:

1. frontmatter `date`
2. `YYYY-MM-DD`, `YYYY-MM` or `YYYY/` in the file path or filename
3. frontmatter `updated`
4. `mtime` — last resort only

Resolution costs one metadata string and one path, so it happens at query time:
correcting recency needs no re-index and no re-embedding. Under `--explain` each
hit reports `recency_date`, `recency_date_source` (`frontmatter.date` / `path` /
`frontmatter.updated` / `mtime`) and `recency_boost`, so a suspicious ordering
can be traced to its input instead of guessed at.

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
keen search --query "内存 对齐" --collections wiki,brain     # one flag, comma-separated
keen search --query "内存 对齐" --collection wiki --collection brain   # repeats accumulate
keen get    --ids 8f2c…,41ab…            # or --path concepts/现金流.md (relative to collection root)
keen status                              # effective switches + per-collection counts
keen doctor --smoke-query "已知短语"
keen miss   --query "…" --path concepts/现金流.md   # why did this note not come back?
keen mcp                                 # stdio MCP server
```

`--collection` and `--collections` are the same flag on `search`, `miss` and
`index`; it may be repeated, values may be comma-separated, and duplicates
collapse, so `--collections wiki,brain` and `--collections wiki --collections
brain` mean the same thing. Nothing is guessed beyond that: an unrecognised flag
is a hard error with exit code 1, naming the flags that verb accepts. `keen
search --collection-name wiki` fails loudly now; it used to parse cleanly, drop
the restriction, and quietly search all six collections. `get` is the exception
and takes no collection flag: `--path` is tried against each built collection and
the first match wins.

`keen status` lists every mechanism it can see — **29** at v0.1.1 — as `name` /
`layer` (`default-on` for pure mechanics, `configured` when a model or corpus
setting decides it) / `enabled` / `value`, so a switch that is off is visible
rather than implied, plus one row per collection. `business_date_recency` and
`off_topic_lexical_grounding` are the two newest; `cjk_long_query_fallback` and
`query_embedding_cache` describe the CJK widening and the instruction-aware
cache key documented here.

`--explain` adds `score_breakdown` (bm25_raw, bm25_norm, vec_sim, rrf, bonuses)
and `routing` (per-arm timings, `alpha`, candidates, rerank skip reason); `keen
miss --query … --path <rel>` replays the pipeline and names the first stage
that dropped that file.

## Off-topic radar and honest alpha

`off_topic` (`high` / `medium` / `low`) is a top-level field on **every** search
response, not something that only exists inside `--explain`. A caller who asked
for no diagnostics still has to know whether the vault answered the question or
merely returned its nearest neighbours.

Cosine alone cannot tell those apart: a vector arm always returns its k nearest
chunks, so a positive similarity is not evidence that the corpus covers the
topic. The band is therefore evidence-gated. If **no** lexical (FTS5) arm matched
anything, it is forced to `low` whatever the cosine says. When the whole result
set is vector-only and `low`, the hits are suppressed rather than padded, and the
notes say `vector_only_no_lexical_support` and
`suppressed:low_confidence_vector_only`. A nonsense query comes back as
`off_topic: low` with zero hits — not ten nearest-neighbour rows wearing a score.

`alpha` is the vector/BM25 mix weight. `--explain` used to print the intent's
alpha even when the searched collections held zero vectors, so a pure-BM25 run
advertised `alpha 0.55`. Now the run's `routing.alpha` is `0.0` when no searched
collection actually supplied vector evidence, and a note states the reason:
`alpha_zero:no_vectors_in:<collections>` or `alpha_zero:no_provider`. A
collection built without vectors no longer has a vector weight credited to it
that was never applied.

## Candidate windows and the per-file quota

A fixed 80-chunk candidate window over a 47k-chunk reference collection can be
65 chunks from one manuscript plus 15 from another. `max_per_path` then trims
real answers instead of duplicates, because the quota cannot recover files the
window never saw. When the window comes back full *and* covers fewer than
`min(limit, 8)` distinct files, the same FTS expression is re-run with a wider
window (`limit * 8`, capped at 800 rows); the wider result is kept only when it
actually uncovered more files, so a complete narrow result is never re-queried
and the bigger scan has to justify itself. Motivating case: `子平母法 格局` over
the `libraries` collection surfaced 2 files before the change and more files
after.

## MCP

stdio, five tools, every one `readOnlyHint: true`. Gateway route `/mcp/keen`.

| tool | purpose |
|---|---|
| `keen_search` | hybrid retrieval; `query`, `collections`, `limit`, `filter`, `context_chunks`, `min_score`, `rerank`, `explain`, `lex` |
| `keen_get` | stored chunk text by id(s), or every chunk under a path (first matching collection wins); `from_line` / `max_lines` select a line window |
| `keen_status` | docs/chunks/vectors, profile hash, build time |
| `keen_doctor` | credential readability, provider config, per-collection health |
| `keen_metadata` | which frontmatter fields exist and their value distribution |

Each result carries **exactly one** `content` item, and that item is the complete
JSON payload — hits, paths, line numbers, score breakdown, notes — with
`structuredContent` populated from the same value. An earlier build appended a
second text item holding only `notes: …`, so a client that rendered the last
content block showed the notes and looked as if the hits had been lost.
Tool-level failures now also set `isError: true`, so a broken call is not
indistinguishable from a healthy empty result.

`collections` accepts an array or a comma-separated string, and `collection` is
an alias, so a string cannot silently widen to every collection. `keen_get`
honours `from_line` / `max_lines` and reports the window it applied in `window`.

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
| mechanics | rarest-first bigram widening, window widening 80 → up to 800 | on | cheap re-query beats scoring 9k rows or returning 2 files |
| mechanics | convex fusion, MMR, quota, dedup, floor | on | one long file must not own every slot |

## Offline and local

- **Cloud or local** — any OpenAI-compatible `/embeddings` plus a Cohere-style
  `/rerank`; ollama, llama-server, vLLM and TEI speak the same JSON, need no key
  and link no C++ runtime.
- **Offline** — `provider.kind = "none"` (or no key): the vector arm is absent
  and `alpha` is forced to **0.0**, which is pure BM25F, not pure vectors.

## Measured numbers

Real wiki collection, measured when these latencies were taken: 410 documents →
3,289 chunks, one OpenAI-compatible embedding model at 1024 d.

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
- **Query-cache key includes the instruction contract**, not just
  `provider|model|dims|query`: toggling `provider.query_instruction` changes the
  key, so a vector computed under the other instruction can never be served.
- **Contentless FTS** (`content=''`, `contentless_delete=1`) makes `snippet()` and
  `highlight()` return NULL, so snippets come from `chunks.text` in Rust. **BM25
  weights** are `bm25(fts, 0.0, 3.0, 4.0, 2.0, 1.0, 0.5)` over `chunk_id
  (UNINDEXED), path, title, heading, body, tags`: the leading `0.0` is required
  because `bm25()` assigns weights positionally, and omitting it shifts every
  weight one slot. FTS5 scores are **negative** (better = more negative), so
  normalization is `|raw| / (1 + |raw|)`; the inverse form is a bug.

## Upstream dependencies

Direct crates only. Versions are the ones locked in `Cargo.lock`; `Cargo.toml`
carries caret ranges except where a pin is deliberate. "Tracking" records what
happens when upstream moves, not whether the current version is fashionable.

| crate | version | responsibility | tracking |
|---|---|---|---|
| `rusqlite` | 0.43.0 (from 0.31.0) | SQLite access; `bundled` feature, so no system libsqlite3 | track upstream minor releases. 0.43 changed the `libsqlite3-sys` `sqlite3_auto_extension` callback signature: `pzErrMsg` is now `*mut *mut c_char`, and `crates/keen-core/src/schema.rs` was adjusted. This is a bindgen correction, not an ABI change — the callback receives the same three pointers |
| `ureq` | 3.5.2 (from 2.12.1) | HTTP client for embedding and rerank calls | track 3.x. Migration added native environment-proxy support and system roots; the 2.x API is gone (see notes below) |
| `sqlite-vec` | `=0.1.9` (pinned) | vector index loaded as a SQLite extension | follow upstream `0.1.10+` and the IVF-DiskANN release; do not adopt alpha builds; do not hand-roll an ANN index |
| `serde` | 1.0.229 | config and JSON derive | current; no migration outstanding |
| `serde_json` | 1.0.154 | JSON output for the CLI and MCP | current; no migration outstanding |
| `regex` | 1.13.2 | tokenizer, identifier and date-pattern matching | current; no migration outstanding |
| `toml` | 0.8.23 | config parsing | current; no migration outstanding |
| `chrono` | 0.4.45 | timestamps and recency arithmetic | current; no migration outstanding |
| `sha2` | 0.10.9 | content addressing (`vhash`, chunk ids, cache keys) | current; no migration outstanding |
| `hex` | 0.4.3 | hex encoding of digests | current; no migration outstanding |
| `anyhow` | 1.0.105 | error context in the CLI and core | current; no migration outstanding |
| `walkdir` | 2.5.1 | vault file enumeration | current; no migration outstanding |

Two ureq migration details are worth keeping:

- **Proxies are opt-in.** ureq 3 does not apply the environment on its own. The
  agent is built with `ureq::Agent::config_builder()`, calls
  `ureq::Proxy::try_from_env()` (`ALL_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY` /
  `NO_PROXY`), and applies the result explicitly; a host without those variables
  behaves exactly as before. System root certificates come from the
  `platform-verifier` feature.
- **The 3.x API is not the 2.x API.** `.header()` replaces `.set()`, and
  `body_mut().with_config().limit(N).read_to_vec()` replaces the old body reader.
  `ureq::Error::StatusCode(u16)` no longer carries a response body, so the status
  is reported without one.

`sqlite-vec` stays pinned because the ANN index is a dependency to track, not
something this repository should grow. The intent is to move when upstream
`0.1.10+` or IVF-DiskANN is stable enough to adopt, to skip alpha builds, and not
to hand-roll an ANN index in the meantime.

## Rebuild from scratch

```bash
rm -rf ~/.local/state/keen
keen index --collection all
keen doctor --smoke-query "已经知道会命中的短语"
```

Every run after that is incremental: only changed files and changed paragraphs
are redone.

## Changelog

### v0.1.1

Behaviour already in the tree, now documented: business-date recency
(`recency_date`, `recency_date_source`, `recency_boost`), strict collection flags
with hard errors for unknown flags, an honest `alpha` with `alpha_zero:*` notes,
evidence-gated `off_topic` on every response, rarest-first CJK bigram fallback,
candidate-window widening, the single-`content` MCP result shape with
`isError: true`, the instruction-aware query-cache key, and the `rusqlite` 0.43 /
`ureq` 3.5 / `sqlite-vec` 0.1.9 dependency set. `keen status` reports **29**
mechanisms, up from 27.

Two vector-write defects surfaced while pinning the reuse path and are fixed in
the same release. The intra-document reuse branch swallowed its own write error
(`.ok()`), so a chunk could be reported as `reused` while its `vec` row silently
never appeared; and a stored `int8` blob re-inserted as a bare blob is read as
float32, which sqlite-vec rejects ("expected to be of type int8, but a float32
vector was provided"). Both reuse paths now write through `vec_int8(...)` and
propagate the error instead of hiding it.
`writer::tests::changing_one_chunk_keeps_every_other_vector` pins the invariant:
editing one chunk of a multi-chunk note yields `chunks_reused == total - 1`,
drops exactly one stored vector, and leaves zero vectors whose chunk no longer
exists.

### v0.1.0

Initial release: read-only hybrid retrieval over a Markdown vault, 27 mechanisms.
