# keen — Architecture & Reference Guide

A pure-Rust, single-binary, **read-only** hybrid retrieval blade over a local
Markdown vault: SQLite FTS5 BM25F for exact wording, sqlite-vec for meaning, an
optional reranker, fused into one comparable score. There is no server or daemon.
Each collection has one SQLite file for its derived index.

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
2. frontmatter `started_at` (session notes; `2026-10-28T09:03:21Z` reads as its date, no timezone shift)
3. frontmatter `created`
4. `YYYY-MM-DD` or `YYYY-MM` in the file path or filename, or a whole `YYYY/`
   (or `YYYY.md`) segment; a year must be followed by a non-digit and lie in
   1900–2100, so `2026-W45/`, `0001-adr.md` and a `20261102` run are not dates
5. frontmatter `updated`
6. `mtime` — last resort only

Resolution costs one metadata string and one path, so it happens at query time:
correcting recency needs no re-index and no re-embedding. Under `--explain` each
hit reports `recency_date`, `recency_date_source` (`frontmatter.date` /
`frontmatter.started_at` / `frontmatter.created` / `path` / `frontmatter.updated`
/ `mtime`) and `recency_boost`, so a suspicious ordering
can be traced to its input instead of guessed at.

## Install

See the [Quick Start](../README.md#quick-start-3-steps) for the cargo-dist
installers. Linux release binaries are static musl builds on x86‑64 and ARM64.

From source (Rust >= 1.90, a C compiler for the bundled SQLite; no C++ runtime):

```bash
cargo build --release
install -m 0755 target/release/keen ~/.local/bin/keen
# portable static build, as the release does (needs musl-tools):
CFLAGS_x86_64_unknown_linux_musl="-include $PWD/scripts/musl-compat.h" \
  cargo build --release --target x86_64-unknown-linux-musl
```

`scripts/musl-compat.h` only supplies the BSD `u_int*_t` aliases that sqlite-vec
0.1.9 expects and musl does not define; it goes away when upstream fixes
[asg017/sqlite-vec#314](https://github.com/asg017/sqlite-vec/issues/314).

## Config

On Linux and macOS the default config is `~/.config/keen/config.toml` and the
index directory is `~/.local/state/keen`. Windows uses `%APPDATA%\keen\config.toml`
and `%LOCALAPPDATA%\keen`. The collection databases are under `collections/`
in the index directory. Set `--config` / `KEEN_CONFIG` and `--index-dir` /
`KEEN_INDEX_DIR` to use other locations.
Defaults are "offline, nothing enabled": every model-dependent knob is opt-in.

```toml
# ---- vendor-neutral template: fill in your own provider -------------------
[provider]
kind = "openai-compatible"            # "none" = offline, pure BM25F
base_url = "https://<your-openai-compatible-provider>/v1"
model = "<your-embedding-model>"
native_dims = <model output dims>     # validated; never guessed from a response
api_key_file = "~/.config/keen/secrets/<provider>.key"  # 0600 file, never inline
timeout_secs = 30                     # indexing batches, retried 3x
query_timeout_secs = 10               # query embedding: one attempt, then pure BM25F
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
full_blood = true                     # master switch: forces every wired mechanism on (override per-call with --full-blood off)
context_chunks = 1                    # neighbouring chunks attached per hit
mmr_lambda = 0.72                     # 1.0 = relevance, 0.0 = diversity
max_per_path = 2                      # per-document quota; 0 disables
dedup_adjacent = true                 # collapse touching chunks from one file
backlink_boost = true                 # bounded in-degree tiebreaker (+0.05 max) from [[wikilinks]] and sources:
query_operators = true                # "exact phrase" and -exclusion across both arms
auto_sync = true                      # O(1) gate after the answer + one detached `keen index --background`
auto_sync_cooldown_secs = 60          # per-collection cooldown after a clean stamp (0 = check every search)
parallel = true                       # bounded zero-dep parallel search + embed/BM25F overlap
[index]
embed_limit = 0                       # 0 = unlimited (protected by vhash idempotency + 3-failure breaker); set >0 to cap
[synonyms]
enabled = true
groups = [["K8s", "Kubernetes"]]      # optional bidirectional synonym groups -> lex hints
[[collections]]
name = "wiki"
path = "~/notes/wiki"
include_by_default = true
# mrl_dimensions = 1024               # omit = native dims; MRL models only
quantization = "int8"                 # or "f32" (float column); anything else is rejected
chunking = "window"                   # or "markdown": structure-aware cuts (see below)
respect_ignore = true                 # honour .gitignore/.ignore/.keenignore inside the collection root
exclude_globs = ["drafts/**", "*.tmp.md"]  # gitignore-style, relative to the collection root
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
group or other, and there is no way to pass a key inline. The config is
validated on load: an unknown `provider.kind`, a duplicate collection name or an
unsupported `quantization` is an error naming the setting. Connecting to any
endpoint is bounded at 5 s, so a black-holed host costs one connect timeout,
not the whole read budget; a query never waits longer than
`query_timeout_secs` for its embedding before answering from BM25F with a
`vector_unavailable` note.

## CLI

Nine verbs, all JSON on stdout, all flags `--kebab-case`.

```bash
keen init   --path ~/notes                # configure and build the keyword index
keen index  --collection wiki            # full incremental pass
keen index  --collection wiki --path concepts/现金流.md [--force]  # targeted single-file refresh / forced rebuild
keen search --query "现金流 时间序列" --limit 5 --explain
keen search --query '"现金流入与流出" -draft' --mode lexical  # exact phrase + exclusion, pure BM25F (0 provider calls)
keen search --query "rust borrow" --filter "status == 'stable' && tag contains 'lang'"
keen search --query "内存 对齐" --collections wiki,brain     # one flag, comma-separated
keen search --query "内存 对齐" --collection wiki --collection brain   # repeats accumulate
keen search --query "现金流" --lex "cash flow" --lex "资金周转"     # caller-supplied expansions
keen search --query "现金流" --full-blood off --explain             # per-call override of full_blood master switch
keen get    --ids 8f2c…,41ab…            # or --path concepts/现金流.md (relative to collection root)
keen get    --path concepts/现金流.md --from-line 30 --max-lines 40   # exact file lines
keen status                              # effective switches + per-collection counts
keen doctor --smoke-query "已知短语"
keen miss   --query "…" --path concepts/现金流.md   # why did this note not come back?
keen prune                               # list orphaned index files
keen mcp                                 # stdio MCP server
```

`--collection` and `--collections` are the same flag on `search`, `miss`, `get`
and `index`; it may be repeated, values may be comma-separated, and duplicates
collapse, so `--collections wiki,brain` and `--collections wiki --collections
brain` mean the same thing. Nothing is guessed beyond that; every one of these
exits 1 with a JSON error on stderr:

- an unrecognised flag (the message lists the flags that verb accepts);
- an unknown collection name, on every verb (it used to be an `ok: true` empty
  answer with a note, indistinguishable from "searched and found nothing");
- a value that does not parse (`--limit abc`, `--min-score x`, `--rerank maybe`)
  or is out of range (`limit` 1–50, `context-chunks` 0–3, `min-score` 0–1,
  `from-line` ≥ 1, `max-lines` 1–2000, at most 8 `--lex`, at most 50 ids);
- a malformed `--filter` (an unterminated quote used to abort the process);
- `get` on a path that is not an indexed document (`nope.md`,
  `../../etc/passwd`): only exact indexed paths are ever read;
- `doctor` when any check fails (the JSON report is still printed on stdout,
  with `failed` and `degraded` counted separately — a degraded collection is
  reported, not treated as a breakage, see below);
- `index` when any document could not be read: `ok: false`, `partial: true`, a
  non-zero exit, and the documents named in `reports[].failed_documents` — a
  partial pass is reported, never dressed up as a clean one.

Search defaults (`limit`, `min_score`, `context_chunks`) come from `[search]`.
`get --path` returns the indexed chunks; with `--from-line` / `--max-lines` it
returns exactly those lines of the source file (one block, no overlap repeats,
`max-lines` defaults to 400), plus `stale: true` when the file changed after it
was indexed.

Filters (`--filter`, MCP `filter`) see `path`, `heading`, `text`, `title`, the
typed frontmatter keys (`status`, `confidence`, `source_type`, `date`, `updated`,
`valid_from`, `valid_until`), `tag`/`tags`, and **any other frontmatter key**
(`type`, `created`, `started_at`, …) — exactly the fields `keen_metadata`
reports. The compiled fragment is bound after each statement's own parameters
and applied to both arms. The vector arm passes eligible rowids to sqlite-vec
before it selects the nearest 80. Queries with phrases or exclusions fetch up
to 400 eligible neighbours and check the original fields before keeping 80.

`keen status` lists every mechanism it can see — **34** — as `name` /
`layer` (`default-on` for pure mechanics, `configured` when a model or corpus
setting decides it) / `enabled` / `value`, plus `version`, `full_blood`,
`switches`, `capabilities`, `orphans`, and one row per collection. `business_date_recency` and
`off_topic_lexical_grounding` are the two newest; `cjk_long_query_fallback` and
`query_embedding_cache` describe the CJK widening and the instruction-aware
cache key documented here. Each collection row also carries `vectors_pending`:
every chunk owns one stored vector (identical text is embedded once and copied,
never shared), so `chunks - vectors` is the number of chunks still waiting for
an embedding — fresh text or an interrupted embed pass — and `keen index
--collection <name>` closes it. A collection whose file exists but cannot be
read shows `error` instead of disappearing from `status` and `doctor`.

`--explain` adds `score_breakdown` (bm25_raw, bm25_norm, vec_sim, rrf, bonuses)
and `routing` (per-arm timings incl. `embed_ms` and `hydrate_ms`, `alpha`, candidates, rerank skip reason); `keen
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

Removing an optional part never takes the rest down: `status` reports each
capability (`bm25f`, `vectors`, `reranker`, `query_cache`) as `on`, `off` or
`degraded`, and a `degraded` one names its reason. A search with a dead embedder,
a dead reranker or an unusable query cache still answers from BM25F and says so in
`notes`. A collection removed from the config leaves its database behind;
`keen prune` lists those files, `keen prune --apply` deletes them, and nothing
inside the vault is ever touched.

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

Stdio, five tools, every one `readOnlyHint: true`.

| tool | purpose |
|---|---|
| `keen_search` | hybrid retrieval; `query`, `collections`, `limit` (1–50), `filter`, `context_chunks` (0–3), `min_score` (0–1), `rerank`, `explain`, `lex` (≤ 8 extra BM25F sub-queries) |
| `keen_get` | stored chunk text by id(s) (≤ 50, deduplicated), or every chunk under an indexed path; `from_line` (≥ 1) / `max_lines` (1–2000) return exact source lines |
| `keen_status` | docs/chunks/vectors/vectors_pending, profile hash, build time, `capabilities`, `orphans` |
| `keen_doctor` | credential readability, provider config, per-collection health |
| `keen_metadata` | which frontmatter fields exist and their value distribution |

Each result carries **exactly one** `content` item, and that item is the complete
JSON payload — hits, paths, line numbers, score breakdown, notes — with
`structuredContent` populated from the same value. An earlier build appended a
second text item holding only `notes: …`, so a client that rendered the last
content block showed the notes and looked as if the hits had been lost.
Tool-level failures set `isError: true` with `{"ok": false, "error": …}`: an
unknown collection, a path that is not indexed, a missing `collection` on
`keen_metadata`, and any unknown argument or value outside its schema
(`invalid params: …`). Protocol errors stay JSON-RPC errors: unknown tool
`-32602`, a non-object or batch request `-32600`. A line that is not valid JSON
cannot carry an id, so `rmcp` drops it without a reply (v0.1.2 answered
`-32700`); the connection keeps serving.
`initialize` answers with the client's protocol version when it is one keen
supports, else its latest. The server is built on `rmcp` 3.12, so each tool's
`inputSchema` is generated from the argument struct (with the same bounds the
hand-written schema advertised) rather than maintained by hand.

`collections` accepts an array or a comma-separated string, and `collection` is
an alias, so a string cannot silently widen to every collection. `keen_get`
reports the window it applied in `window`.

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
- **Offline** — `provider.kind = "none"` (or no readable key): the vector arm is
  absent and `alpha` is forced to **0.0**, which is pure BM25F, not pure vectors.
  `keen index` needs no dimensions in this mode. An unreadable key is reported
  as `vector_unavailable: …`, never as a profile mismatch.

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
  another. **Profile hash** pins (provider, model, dims, quant): `index` refuses,
  and search skips that collection's vector arm with a `profile_mismatch` note
  (its BM25F arm still answers) instead of blending two vector spaces.
  Changing the model means deleting that collection's sqlite and re-indexing.
- **Content-addressed vectors** (`vhash = sha256(provider|model|dims|text_hash)`):
  unchanged paragraphs are never re-embedded; identical text is embedded once.
- **Query-cache key includes the instruction contract and the endpoint**, not
  just `provider|model|dims|query`: toggling `provider.query_instruction` or
  pointing `base_url` at another server changes the key, so a vector computed
  under another contract can never be served.
- **Contentless FTS** (`content=''`, `contentless_delete=1`) makes `snippet()` and
  `highlight()` return NULL, so snippets come from `chunks.text` in Rust. **BM25
  weights** are `bm25(fts, 0.0, 3.0, 4.0, 2.0, 1.0, 0.5)` over `chunk_id
  (UNINDEXED), path, title, heading, body, tags`: the leading `0.0` is required
  because `bm25()` assigns weights positionally, and omitting it shifts every
  weight one slot. FTS5 scores are **negative** (better = more negative), so
  normalization is `|raw| / (1 + |raw|)`; the inverse form is a bug.

## Structure-aware chunking (opt-in)

`collection.chunking` selects the splitter:

- `"window"` (default) — the character-window splitter with scored break points,
  used by every collection built so far. v0.2.0 does not change its output, so an
  existing index needs no re-embedding.
- `"markdown"` — `pulldown-cmark` + `text-splitter` cut on block structure
  (headings, lists, tables, code fences) instead of near a character budget.

Switching a collection changes its chunk text, and vectors are keyed on chunk
text, so the first `index` run after switching re-embeds that collection. Measured
on this corpus: `markdown` reuses only 7–17 % of stored chunk hashes; the whole
457k-chunk corpus would cost ~94 M characters (~66 M tokens, ~37k embedding calls
at batch 10), and `wiki` + `brain` alone ~1.3 M characters (~575 calls). The
`embed_limit` guard (below) stops the pass and reports the backlog before anything
is sent, so the spend is always visible first. There is no evidence yet that
`markdown` retrieves better; treat it as an experiment to A/B test, not an upgrade.

`index` protects itself structurally: `--no-embed` does the structural pass only
(unchanged profile, no provider calls), same-run `vhash` idempotency ensures no
duplicate content hash is ever sent to the embedding provider twice in one run,
and a 3-consecutive-failure circuit breaker aborts a broken provider early
instead of hammering through a backlog. `[index].embed_limit` (and
`--embed-limit N`) defaults to **0** (unlimited, so legitimate backlogs finish
without manual `--embed-all`), while setting a positive cap still stops the pass
and reports `embed_skipped` (exit 0, never silent); `--embed-all` overrides any
configured cap. Targeted `--path <REL/PATH>` (repeatable, single explicit
`--collection <name>`) validates path safety and the collection's scan rules and
embeds only the targeted file(s); adding `--force` clears and rebuilds strictly
that file's own chunks, vectors, and edges without touching sibling documents.

Two failure modes are reported by name rather than only counted:

- `failed_documents` lists every document that could not be indexed and why
  (non-UTF-8 bytes, unreadable, over the 64 MiB cap). Those paths are retried on
  the next run even though their `(mtime, size)` look unchanged, and a document
  that can never be indexed does **not** freeze `format_rev` — otherwise one
  such file would keep every later run re-reading the whole collection.
- `ignored_by_ignore_files` lists markdown files that a `.gitignore`, `.ignore`
  or `.keenignore` inside the collection root excluded. Honouring ignore rules
  is new in v0.2.0, so a stale rule is visible instead of silently shrinking a
  collection.

## Upstream dependencies

Direct crates only. Versions are the ones locked in `Cargo.lock`; `Cargo.toml`
carries caret ranges except where a pin is deliberate. "Tracking" records what
happens when upstream moves, not whether the current version is fashionable.
Weekly Dependabot (`.github/dependabot.yml`) tracks upstream stable releases for
both Cargo (minor/patch grouped) and GitHub Actions; each PR triggers CI tests
(`.github/workflows/ci.yml`) automatically and is merged/released on demand.

| crate | version | responsibility | tracking |
|---|---|---|---|
| `rusqlite` | 0.43.0 (from 0.31.0) | SQLite access; `bundled` feature, so no system libsqlite3 | track upstream minor releases. 0.43 changed the `libsqlite3-sys` `sqlite3_auto_extension` callback signature: `pzErrMsg` is now `*mut *mut c_char`, and `crates/keen-core/src/schema.rs` was adjusted. This is a bindgen correction, not an ABI change — the callback receives the same three pointers |
| `ureq` | 3.6.0 (from 3.5.2) | HTTP client for embedding and rerank calls | track 3.x. 3.6.0 switches default rustls crypto provider from `ring` to `aws-lc-rs` (with prebuilt `x86_64-unknown-linux-musl` bindings) and adds Content-Length connection reuse (#1246); keen shares a process-wide `ureq::Agent` pool (`SHARED_AGENT`) with per-request timeouts |
| `sqlite-vec` | `=0.1.9` (pinned) | vector index loaded as a SQLite extension | follow upstream `0.1.10+` and the IVF-DiskANN release; do not adopt alpha builds; do not hand-roll an ANN index. Its embedded SQLite redefines `uint8_t` from the BSD `u_int*_t` names, which musl lacks ([#314](https://github.com/asg017/sqlite-vec/issues/314)), so musl builds force-include `scripts/musl-compat.h`; delete that file when upstream fixes it |
| `serde` | 1.0.230 | config and JSON derive | current; no migration outstanding |
| `serde_json` | 1.0.157 | JSON output for the CLI and MCP | current; no migration outstanding |
| `regex` | 1.13.2 | tokenizer, identifier and date-pattern matching | current; no migration outstanding |
| `toml` | 1.2.3+spec-1.1.0 | config parsing | upgraded from 0.8.23 in v0.3.3; TOML 1.1 spec support |
| `chrono` | 0.4.45 | timestamps and recency arithmetic | current; no migration outstanding |
| `sha2` | 0.11.3 | content addressing (`vhash`, chunk ids, cache keys) | upgraded from 0.10.9 in v0.3.3, eliminating duplicate `sha2` 0.10 in `Cargo.lock` |
| `hex` | 0.4.3 | hex encoding of digests | current; no migration outstanding |
| `anyhow` | 1.0.105 | error context in the CLI and core | current; no migration outstanding |
| `clap` | 4.6.10 | CLI parsing, generated help and usage errors (derive) | replaced the hand-rolled parser in v0.2.0; keep the derive API |
| `ignore` | 0.4.35 | vault file enumeration with `.gitignore` / `.ignore` / `.keenignore` semantics | replaced `walkdir` in v0.2.0; `walkdir` is now only a dev-dependency (the parity test keeps the old scanner as a reference) |
| `serde-saphyr` | 3.0.0 | YAML 1.2 frontmatter parser (`#![forbid(unsafe_code)]`) | upgraded from 2.2.0 in v0.3.3 (`allow_numeric_underscores = false` + `visit_i128`/`visit_u128`); `serde_yaml` is unmaintained and `serde_yml` has an advisory; neither may be substituted |
| `pulldown-cmark` | 0.13.6 | CommonMark parsing: heading detection (fences, setext, nesting) and the opt-in structure-aware splitter | v0.2.0; heading detection no longer guesses from `#` prefixes |
| `text-splitter` | 0.33.6 | `MarkdownSplitter` for `chunking = "markdown"` | v0.2.0, opt-in. Pulls `icu_segmenter`, which costs ~3 MB of binary; `chunking = "window"` (the default) does not use it at runtime |
| `rmcp` | 3.12.1 | MCP server over stdio with generated JSON Schema | replaced the hand-written JSON-RPC loop in v0.2.0. Features are deliberately minimal (`server`, `macros`, `transport-io`); no `reqwest`/`openssl` may enter the tree, or the static musl release breaks |
| `tokio` | 1 | runtime underneath `rmcp` (`rt` only, current-thread; blocking work stays on `spawn_blocking`) | keep the feature set minimal |
| `serde_path_to_error` | 0.1 | names the offending argument in MCP `invalid params` messages | v0.2.0 |
| `walkdir` | 3.1.0 | dev-dependency only: the pre-`ignore` scanner kept as the reference for the parity test | do not reintroduce it on the runtime path |

Two ureq migration details are worth keeping:

- **Proxies come from the environment.** ureq 3.x's default config already
  reads `ALL_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY`
  (`Proxy::try_from_env()`); keen sets the same value explicitly on the agent it
  builds, which is redundant but keeps the behaviour visible at the call site.
  System root certificates come from the `platform-verifier` feature.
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

### v0.3.3

Zero-cost SQLite/HTTP search and status speedups, bounded zero-dependency
parallel search across collections, and a full refresh of all 20 direct
workspace crates to their latest stable releases.

- **P0 zero-cost search & status optimizations.** `lexical.rs` and
  `proximity.rs` now use an FTS5 deferred `JOIN` subquery when unfiltered (rank
  inside FTS5 first, join `chunks` only for top-`limit` hits). Each search
  reuses one open read-only `Connection` per collection across phases and
  hydration, uses `prepare_cached`, targets hydration by collection (`hydrate_text`
  / `hydrate_by_ids`), and skips `load_chunk_date` unless `--explain` or
  recency decay requires it. `collection_stats` reads O(1) cached `stat_docs` /
  `stat_chunks` / `stat_vectors` keys in `meta` with atomic invalidation on
  writes (and live `COUNT(*)` fallback if missing/partial). `provider.rs`
  shares a process-wide `ureq::Agent` keep-alive pool (`SHARED_AGENT`) with
  per-request timeouts. Single-candidate reranking (`scored.len() <= 1`) is
  skipped when `min_score <= 0.0` (`rerank_skip_reason = "single_candidate"`).
  `QueryCache` sets `PRAGMA user_version = 1` and throttles LRU `UPDATE` writes
  below half capacity, `schema::open_ro` sets `PRAGMA query_only=ON`, and
  `Routing` now surfaces `embed_ms` and `hydrate_ms`.
- **P1 zero-dependency bounded parallel search.** `[search].parallel = true`
  (default) runs `std::thread::scope` with a global `ACTIVE_SEARCH_WORKERS`
  budget capped at `min(ncpu, 4)` and file-size-descending work-stealing across
  collections: Phase 1 overlaps remote `embed_query` (on cache miss) with
  local BM25F retrieval, Phase 2 parallelizes vector KNN and backlinks, and
  results merge deterministically in `names` order.
- **Latest-stable public-crate refresh.** All 20 direct workspace dependencies
  are on latest crates.io stable (`rmcp 3.12.1`, `serde 1.0.230`,
  `serde_json 1.0.157`, `ureq 3.6.0`, `sha2 0.11.3`, `toml 1.2.3+spec-1.1.0`,
  `serde-saphyr 3.0.0`, `walkdir 3.1.0`), keeping `sqlite-vec =0.1.9` pinned
  and MSRV at `1.90`.

### v0.4.1

Timing correction for the v0.4.0 gate: the refresh is now scheduled *after* the
answer is built, and the child is deprioritised.

- **The gate runs last, not first.** `search.rs` used to call
  `autosync::request_background_refresh` before the BM25F and vector stages. The
  gate only stats files and takes a lock, but the child it detaches
  (`keen index --background`) immediately sweeps every configured collection —
  ~20k documents, ~13 s of saturated CPU and IO. On a 2-vCPU host that starved
  the very query that fired it: measured `vector_ms` 15,877-28,681 ms for
  queries whose vector work alone is ~1 s. The call now sits at the
  post-retrieval exits (the hit-returning path plus the post-retrieval empty
  returns `suppressed:low_confidence_vector_only` and `no_candidates`), so a
  search never competes with the refresh it schedules. The reported `took_ms`
  is likewise measured before the gate, so latency numbers no longer include
  the spawn.
- **Readers are closed before the hand-off.** The gate now runs with the answer
  already built, so the parent drops its read-only collection handles first;
  otherwise the detached child would open the same databases read-write and
  checkpoint against readers that are still open.
- **The early-failure ghost hand-off retries.** A child that dies before it ever
  takes a lock (unreadable credential) races the parent's `spawning:` re-stamp,
  which lands microseconds after `spawn()`. A single `try_lock` made that
  conversion a coin flip, so `mark_background_error` now retries across the
  parent's write instead of leaving a dead `spawning:` stamp behind.
- **The child is `nice +10`.** In `spawn_refresh`'s Unix `pre_exec`,
  `libc::setpriority(PRIO_PROCESS, 0, 10)` follows `setsid()`. `setsid` is
  POSIX async-signal-safe; `setpriority` is *not* on the POSIX async-signal-safe
  list, so it is justified by implementation inspection (thin glibc/musl syscall
  stub, no heap allocation, no locks; error paths only write static-TLS `errno`)
  rather than by the standard. `PRIO_PROCESS` with `who = 0` addresses the
  forked child and raising nice to `+10` needs no privilege unless the parent
  already runs at `nice > 10` (in which case `EACCES` is harmlessly ignored).
  The call is deliberately non-fatal: a kernel that refuses the deprioritisation
  must not abort the spawn, because a refresh at normal priority is still better
  than no refresh, and it is already the lower-value side of the trade.
- **Longer cooldown on a small host.** The reference config uses
  `auto_sync_cooldown_secs = 1800`: a sweep costs ~13 s over ~20k files, and the
  6-hour pipeline already owns bulk catch-up, so a 5-minute foreground cadence
  is wasted IO rather than freshness.

Input bounds added in the same release, all of them refusals rather than
truncations or silent degradations:

- **Query and hint size.** `MAX_QUERY_BYTES = 2048` and
  `MAX_LEX_HINT_BYTES = 512` are defined once in `search.rs` and enforced both
  in `Engine::search_inner` and in `helpers::validate_search`, so the CLI and
  MCP surfaces cannot admit what the engine would refuse. An over-long query is
  an error, not a prefix: 9 KiB of unspaced CJK used to stall the FTS5 bigram
  tier past 10 s.
- **Bounded selective bigrams.** `run_selective_bigrams` probes at most
  `MAX_SELECTIVE_BIGRAMS = 32` distinct pairs, and both its final full-`OR`
  fallback and the post-tier `widen_if_narrow` pass use the same deduplicated,
  capped set — capping only the probe loop would have left the fallback and
  widening query unbounded.
- **`has:` is the only filter prefix.** The `:` sugar used to fall through to
  `exists_expr` for *any* identifier, so `not_has:status` and `tag:rust`
  answered an existence question nobody asked with `rc=0`. Anything but `has`
  (case-insensitive) is now an error naming `has:<field>` and `<field> == '<value>'`.
- **Bounded filter nesting.** `MAX_FILTER_DEPTH = 64` caps `parse_atom`'s
  recursion, which bounds both parser stack use and the generated SQL size.
- **Read-only mmap.** `schema::open_ro` sets `PRAGMA mmap_size = 268435456`, so
  a `sqlite-vec` scan over a 600 MB+ collection reads pages through the page
  cache instead of one `pread()` each.

### v0.4.0

The in-process, time-budgeted `auto_sync` is gone. A search now costs a handful
of syscalls and never indexes anything itself.

- **O(1) foreground gate.** Per target collection the gate stats the collection
  database and the vault root, then takes a non-blocking advisory lock on
  `<collection>.sqlite.sync`. No directory walk, no SQLite open, no provider
  construction, so the cost does not grow with the vault.
- **One detached child.** Every collection that needs work is handed to a single
  `keen index --background --collections a,b,c`, started with `stdin`/`stdout`/
  `stderr` on `/dev/null` and `setsid()` in a `pre_exec` hook, so the MCP
  JSON-RPC stream and the caller's terminal are never touched and the child
  survives the parent. A `--mode lexical` search passes `--no-embed` to that
  child, so a lexical refresh costs zero vectors and zero provider requests.
  The parent keeps the child in a tracked table and reaps it with `try_wait()`
  on every later gate call, so a long-lived `keen mcp` never accumulates
  zombies.
- **Stamp protocol.** The sidecar holds one line: `<unix_ms>` (clean),
  `backoff:<unix_ms>:<reason>` (`error`, `embed_limit`, `embed_deferred`,
  `spawn_failed`), `running:<start_ms>:<est_secs>` or
  `spawning:<start_ms>:<pid>`. A lock the gate can take proves nobody is
  refreshing, so a `running:` stamp left by a crashed or OOM-killed process is
  never trusted and the next search refreshes at once; every time difference
  self-heals a future timestamp. A background run never waits for a real
  refresh (it skips the collection silently), and only retries through the
  millisecond-long hand-off window where a parent is still publishing
  `spawning:`.
- **Notes contract.** `SearchResponse.notes` carries
  `index_refresh:<collection>:requested`, `:running`, `:running:eta~<n>s` or
  `:skipped:<not_built|vault_missing|backoff|lock_error|spawn_failed|unsupported_platform>`, plus one
  consolidated `index_refresh_reminder: …` whenever a refresh is running or was
  just triggered. A gate that is switched off (`auto_sync = false`) or killed
  (`KEEN_NO_BG_SPAWN=1`) stays completely silent: no notes, no child.
- **Removed.** `auto_sync_budget_ms`, `scan_report_budgeted`, `open_rw_budgeted`,
  `index_collection_budgeted`, `write_document_budgeted`, `embed_documents_bounded`
  and `prune`'s blind delete of a collection a refresh still owns (pruning now
  skips any orphan whose sync lock is held).

### v0.3.2

Hard end-to-end budget guards for pre-query `auto_sync` under bulk `mtime`
storms, soft lag reminders in CLI/MCP search responses, and a zero-dependency
bounded diagnostic log surfaced in `keen doctor`.

- **Full-stage `auto_sync` wall-clock deadline & `mtime`-storm tolerance.**
  `auto_sync_budget_ms` now guards every phase — parallel directory walk
  (`scan_report_budgeted`), SQLite metadata scan, `stat`/diff, prioritized
  writes (new/size-changed small docs before same-size `mtime`-only refreshes
  in batched `UPDATE`s), per-document cost guards (byte/chunk/vector-delete
  caps deferring oversized files to manual `keen index`), deletion, scoped
  embedding, and link rebuilds. Budgeted opens set `wal_autocheckpoint = 0`,
  `journal_size_limit = 32 MiB`, and conditional `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`
  so large WALs never stall pre-query search; manual `keen index` runs
  `PRAGMA wal_checkpoint(TRUNCATE)`. Query-path reranking is also bounded
  against `query_timeout_secs` and gateway headroom.
- **State consistency & livelock prevention.** `.sync` is stamped clean only
  when a pass finishes with no remaining work; interrupted or `--mode lexical`
  embeddings persist exact missing paths in `meta.auto_sync_pending_embed` so
  the next hybrid search catches up only those paths without full-table scans.
  Zero-progress truncations write a `backoff:<ts>:<phase>` marker (bypassed by
  hybrid queries for `embed_deferred` and cleared by clean `keen index`) and
  future-dated `.sync` timestamps self-heal instead of freezing sync.
- **Soft lag reminders & bounded `keen.log` diagnostics.** Truncated, locked,
  or errored `auto_sync` runs immediately return results from the current index
  with an actionable `auto_sync_reminder: …` note and append structured JSONL
  events to `<index_dir>/keen.log` (`0600`, single backup `keen.log.1`, hard
  2 MiB ceiling, zero stdout/stderr pollution), summarized in `keen doctor`.

### v0.3.1

Zero-daemon pre-query incremental catch-up (`auto_sync`), targeted single-file
indexing (`--path [--force]`), structural anti-runaway embedding guards, and
single-source CLI/MCP diagnostics (34 mechanisms reported by `keen status`).

- **Throttled pre-query `auto_sync` (zero daemon, zero child process).**
  `[search].auto_sync` defaults to `true` (`auto_sync_cooldown_secs = 60`,
  `auto_sync_budget_ms = 3000`). On each search over already-built collections,
  keen checks a per-collection `<collection>.sqlite.sync` cooldown stamp, takes
  a non-blocking advisory lock (`File::try_lock`, coordinated with manual
  `keen index`), runs a read-only `(mtime, size)` + revision pre-check (never
  triggering surprise embeddings on idle `--no-embed` backlogs), and catches up
  vault deltas in-process within the shared wall-clock budget. Budget overflow
  commits finished work, leaves cooldown unstamped, and emits
  `auto_sync:partial:<c>`; errors and embed skips surface explicitly as
  `auto_sync_error:<c>` / `auto_sync_embed_skipped:<c>`; vault files stay
  strictly read-only and MCP `stdio` stays completely clean.
- **Targeted `keen index --path <REL/PATH> [--force]`.** Repeatable `--path`
  requires a single explicit `--collection <name>` (rejects missing, multiple,
  or `all`), validates relative/no-traversal/symlink-confined paths and the
  collection's full `ScanOptions` (`.md`, `SKIP_DIRS`, prefixes, `exclude_globs`,
  `.gitignore`/`.ignore`/`.keenignore`, `latest_release_only`) before opening
  SQLite, and scopes embedding strictly to the targeted file(s). `--force`
  (requires `--path`) clears and re-embeds strictly the named file's own rows
  without harming sibling documents (even those sharing identical `vhash` text)
  and never falls back to another document's stale vector across batches.
- **Default `embed_limit = 0` + structural anti-runaway guards.**
  `[index].embed_limit` now defaults to `0` (unlimited) while `--embed-limit N`
  and `--embed-all` remain available. Two structural guards protect paid
  providers at all times: per-run `vhash` idempotency (identical text is never
  sent to the provider twice in one run, with in-run rowid tracking) and a
  3-consecutive-failure circuit breaker that persists already-paid sibling
  batches before aborting with `embed_skipped`.
- **Single-source `status`/`doctor` + top-level `version` + code convergence.**
  `keen status`, `keen doctor`, `keen_status`, and `keen_doctor` now share one
  implementation in `keen-cli/src/helpers.rs` and include top-level `"version"`.
  `keen-core/src/search.rs` was converged with zero behavior change
  (deduplicated chunk-date lookup, unified lexical/hint hit recording, eliminated
  redundant vector-arm path query and dead snapshots).

### v0.3.0

Master switch, per-mechanism controls, pure lexical mode, and three retrieval
mechanisms (33 mechanisms reported by `keen status`).

- **`full_blood` master switch + independent per-mechanism switches.**
  `[search].full_blood` defaults to `true`, forcing every wired mechanism on
  (while never conjuring an unconfigured provider or reranker); setting
  `full_blood = false` (or `--full-blood off` / MCP `full_blood: false` per
  call) hands control back to each individual boolean (`0`/`1`/`true`/`false`)
  under `[search]`, `[reranker]`, and `[synonyms]`. Every run's resolved switch
  table is visible in `keen status`, `keen_status`, and `--explain`.
- **Per-call retrieval mode (`--mode hybrid|lexical`, MCP `mode`).**
  `mode = "lexical"` runs pure BM25F with zero embedding or rerank calls while
  keeping all local mechanics (proximity, backlinks, operators, pruning,
  AutoCut). Combining `mode = "lexical"` with `rerank = true` is an explicit
  error.
- **Backlink graph weighting (`backlink_boost`).** `keen index` extracts
  `[[wikilinks]]` and frontmatter `sources:` into per-collection `link_targets`
  and `links` tables (backfilled once from stored `chunks` with zero re-embedding
  and retried via `links_rev = "dirty"` if interrupted). Search looks up
  in-degrees per candidate path via `idx_links_dst` and applies a bounded,
  log-damped tiebreaker (`MAX_BOOST = 0.05`).
- **Query operators (`query_operators`).** `"exact phrase"` and `-exclusion`
  (including `-"excluded phrase"`, Unicode whitespace delimiters, and a uniform
  `MAX_EXCLUSIONS = 16` bound) apply identically across BM25F (all tiers +
  `lex` hints + NEAR proximity) and the vector arm (including frontmatter `tags`
  and FTS5 token-boundary matching). Pure quoted phrases preserve
  `Intent::Exact` (`alpha = 0.0`); an exclusion-only query falls back to literal
  text with a note instead of returning arbitrary rows; an unterminated quote is
  a clear error.
- **Bidirectional synonym groups (`[synonyms]`).** Configured groups expand
  matching queries through the single damped `lex`-hint channel with zero
  built-in corpus jargon.
- **Low-maintenance dependency tracking.** Added weekly `.github/dependabot.yml`
  (grouped Cargo minor/patch + GitHub Actions) and `.github/workflows/ci.yml`
  so dependency PRs run the full workspace test suite automatically.

### v0.2.2

Two verdict fixes: `doctor` and `index` no longer say `ok: true` when part of
the answer is missing.

- **A vector backlog is no longer a clean bill of health.** A collection
  configured to embed but holding chunks with no stored vector still answers
  from BM25F, so `doctor` passed it as healthy while its vector recall was
  silently short: those chunks can never come back from the vector arm. The row
  now reads `vectors_pending=<n> (vector recall degraded)` with
  `"degraded": true`, and the report separates two verdicts that used to be one
  boolean: `failed` (a collection that cannot be read, a misconfigured provider
  -- exit 1) and `degraded` (readable, but incomplete recall). The top-level
  `status` is `ok` / `degraded` / `failing`, so `degraded` is never mistakable
  for `ok` while `doctor && …` keeps meaning "nothing is broken": a deliberate
  backlog left by the spend guard is a decision, and a gate that stays red
  forever is a gate everyone learns to ignore. A collection that cannot embed by
  design — `provider.kind = "none"`, or a collection with `embed = false` — is
  never called degraded, so offline deployments and `--no-embed` refreshes stay
  green. `keen doctor` and `keen_doctor` compute this from the same helper and
  report the same numbers.
- **A partial index run is not a success.** `keen index` printed `"ok": true`
  next to `errors > 0`, so an automation checking `jq .ok` never looked at
  `failed_documents`. The top level is now `ok: false, partial: true` with a
  non-zero exit and the error count, while every per-collection report is still
  printed in full and the healthy documents stay indexed.

### v0.2.1

Post-release audit fixes; no behaviour change on a healthy collection.

- **The format revision converges again.** It was recorded only when a pass had
  zero errors, so a single document that can never be indexed (non-UTF-8 bytes,
  unreadable, over the 64 MiB cap) kept `format_rev` stale forever and made every
  later `keen index` re-read, re-chunk and rewrite the FTS row of the whole
  collection — exactly the v0.2.0 migration path. The revision is now recorded
  when the pass completes; failed documents are listed in `failed_documents`,
  remembered in `meta.failed_docs`, and retried (their `(mtime, size)` and
  `doc_hash` shortcuts are not trusted) until they index.
- **Notes hidden by an ignore file are reported.** Honourning `.gitignore` /
  `.ignore` / `.keenignore` inside a collection root is new in v0.2.0, so a stale
  rule could silently remove a subtree; `ignored_by_ignore_files` now lists what
  it excluded (only when the root actually carries such a file).
- `keen_status` over MCP returns the same `capabilities` and `orphans` blocks as
  `keen status`; the CLI and the tool are one report.
- `index` output gained `failed_documents` and `ignored_by_ignore_files`; a
  self-comparing assertion in the chunker tests was removed; README states the
  real MSRV (1.90, raised by the v0.2.0 components).

### v0.2.0

Five upstream components replaced, the incremental writer rebuilt, and the
indexing bottleneck measured and fixed.

- **Header-only refresh is ~180× faster.** `keen index` on the 209k-chunk
  `wechat` collection was capped at ~300 chunks/minute (an 11-hour pass). The
  reuse lookup used `rowid IN (SELECT rowid FROM vec)`, which made SQLite
  materialise every vector rowid of the collection *per chunk* (131.8 ms/chunk
  measured on a 197k-vector copy, against 0.037 ms for a point lookup), and the
  writer deleted and re-inserted every chunk of a changed document. It now diffs
  by `chunk_id`: a surviving id keeps its chunk row, `vec` row and `vectors` row,
  and only line numbers, heading, metadata and the FTS row are refreshed — and
  only when one of those inputs changed. Measured on a copy of the real
  collection: 618 chunks in 120 s before, 114,023 after; a full 209k-chunk pass
  now takes ~3.5 minutes. A frontmatter-only edit touches no vector at all.
- **Fixed a vector-copy bug present since v0.1.1.** Copying a stored vector for a
  chunk whose text also exists in another document used
  `INSERT INTO vec SELECT vec_int8(embedding) FROM vec`; SQLite materialises a
  SELECT that reads the table it inserts into, the int8 subtype is lost, and
  sqlite-vec rejected every such insert — so any note repeating a paragraph of
  another note was not indexed, apart from an error count.
- **`clap` 4.6.10** replaces the hand-rolled argument parser: one help text per
  verb, usage errors exit 2 with the same JSON error object, runtime errors exit
  1. Every v0.1.2 flag and range is preserved.
- **`ignore` 0.4.35** replaces `walkdir`: `.gitignore`, `.ignore` and
  `.keenignore` inside a collection root are honoured (a *parent* directory's
  ignore file is not, so a parent `/archive/` rule cannot hide the `archive`
  collection), plus `respect_ignore` and `exclude_globs` per collection, with a
  deterministic sorted walk. The old scanner stays as a dev-dependency and a
  parity test asserts identical file lists on the real vault.
- **`serde-saphyr` 2.2.0** replaces the hand-rolled YAML header parser: YAML 1.2,
  `#![forbid(unsafe_code)]`. Nested OKF 0.2 fields are flattened to dotted keys
  (`generated.by`, `sources.resource`) so they stay filterable, and a note whose
  header is not valid YAML is still indexed (body intact, empty frontmatter) and
  counted in `frontmatter_warnings` instead of vanishing.
- **`pulldown-cmark` 0.13.6** decides what a heading is: `# comment` lines inside
  code fences, `#tag` lines, indented `#` and HTML blocks no longer become chunk
  headings or the document title, while setext headings and headings nested in
  lists and block quotes now do. Chunk boundaries and text are byte-identical to
  v0.1.2 for documents without such lines (proven against the old chunker kept in
  the test module: 40,045 chunks), so this needs a re-chunk (`format_rev = "3"`)
  but no re-embedding. `text-splitter` 0.33.6 adds the opt-in
  `chunking = "markdown"` strategy with the cost numbers above.
- **`rmcp` 3.12.0** replaces the hand-written MCP JSON-RPC loop: generated JSON
  Schema per tool plus a transport-level test suite that spawns the real binary
  and speaks stdio. Every v0.1.2 guard (ranges, unknown collection, `not_found`,
  `collection is required`, one content block + `structuredContent`,
  `isError: true`) is preserved and tested.
- **Hot-swappable parts.** Every statement over the `vec` table lives behind
  `vector.rs` (swapping sqlite-vec for another ANN backend touches that file and
  one DDL line); optional capabilities degrade individually and report themselves
  in `status` (`capabilities`) and in search `notes`; `keen prune` cleans up index
  files of removed collections; hits carry their collection, so `index.md` in two
  collections no longer shares one per-file quota.
- **New safety rails.** `--no-embed` / `--embed-limit` / `--embed-all` spend
  guard, `frontmatter_warnings` and `pending_chunks` in the index report, and a
  64 MiB per-document cap.

### v0.1.2

Precision-audit release; every item below has a regression test.

- **Portable release binary.** `keen-linux-x86_64` is now a static musl build
  from GitHub Actions; the v0.1.1 asset requested a `/nix/store` ELF interpreter
  and did not start on ordinary distributions.
- **Metadata filters work.** The filter's placeholders started at `?1`, which
  the FTS statement already used for `MATCH`, so every filtered search returned
  nothing (`path startswith …`) or failed (`bad JSON path`). Filters are now bound
  after each statement's own parameters, apply to the vector arm as well, can
  read any frontmatter key `keen_metadata` reports (`type`, `created`,
  `started_at`, …) and `title`, accept multi-byte field names, and an
  unterminated quote is an error instead of a process abort.
- **Explicit failures.** Unknown collections are errors on every verb and MCP
  tool; non-numeric or out-of-range flags and MCP arguments are rejected; `get`
  on a non-indexed path is `not_found`; `keen_metadata {}` says `collection is
  required`; `doctor` exits 1 when a check fails and no longer reports a
  disabled reranker, offline mode or a key-less local server as failures; a
  collection whose vector backlog is not empty is `degraded`, not green
  (v0.2.2), and a partial `index` is `ok: false` (v0.2.2).
- **No silent index damage.** A file moved away and back is re-indexed (the
  soft-deleted row used to match the "unchanged" shortcut forever); vector and
  FTS deletes propagate errors instead of `.ok()`; `format_rev` is recorded only
  when every document was rewritten; files over 64 MiB are skipped and named.
- **Honest vector arm.** A profile mismatch skips that collection's vector arm
  instead of comparing two vector spaces; an unreadable key is reported as
  `vector_unavailable`; `collection_not_embedded` means no stored vectors, not a
  failed query embedding; query embedding is one attempt bounded by
  `query_timeout_secs` (default 10 s) with a 5 s connect bound, so a dead
  endpoint degrades to BM25F in seconds instead of minutes.
- **Same-source `keen miss`.** It replays the real `Engine::search` (candidate
  pool, real answer, autocut-off variant) instead of a second scoring
  implementation, so its verdict always agrees with `search`.
- **Smaller fixes.** `lex` / `--lex` hints are real BM25F sub-queries; AutoCut
  finds the cliff on sorted scores instead of the MMR order; the NEAR proximity
  list is ranked by relevance; `quantization = "f32"` works; `get` windows return
  exact source lines; `status` shows `vectors_pending` and unreadable
  collections; business dates read `started_at` / `created` and no longer treat
  `2026-W45/` or a digit run as a year; chunking is linear in document size; the
  query cache key includes the endpoint; `[search]` defaults are honoured; a
  third party's name was removed from test fixtures.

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
