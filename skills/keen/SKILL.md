---
name: keen
description: "Use keen for semantic and hybrid recall over a local Markdown vault (SQLite FTS5 weighted BM25 with optional vectors and reranking). Covers when to choose exact search, graph tools, or session archives, and how to run keen with cloud, local, or offline providers."
---

# keen

Use `keen` to find passages in a local Markdown vault. It reads notes without
editing them and returns the path, heading, line range and score. Read the
source lines before quoting a result.

For a fresh installation, use the [release installers](https://github.com/bsbofmusic/keen/releases/latest)
and run `keen init --path <notes-directory>`. It builds a keyword index you
can query immediately. Repeating the command for the same collection keeps
your config and indexes incrementally. Offline initialization sets `embed = false`.
To switch to hybrid, configure an embedding provider, set `embed = true` and
build into a fresh `KEEN_INDEX_DIR` with `keen index --collection <name>`.
Keep using that directory for search. It applies to all collections.

### Upgrading to Keen 0.7.1

Keep the model settings and chunking strategy. Restart long-running MCP
processes. Check `keen_status` or `keen status` for each collection’s
`vector_backend`. A `mixed` summary means both formats are present.

- `turso` uses embedded Turso Core 0.8.4. Keen writes vectors to a native
  Turso SQL table whose pages live inside the local SQLite collection.
  SQLite FTS5 still handles keywords. Storage requires no cloud service.
- `sqlite-vec` collections remain searchable, including alongside `turso`
  collections. Migrate before indexing or refreshing, even for keyword-only
  collections. Neither search nor background refresh performs the upgrade.

Turso indexes from 0.7.0 need no conversion or re-embedding. For an
authorized migration from `sqlite-vec`, stop older writers and keep a consistent backup
outside the index directory. Run `keen migrate --collection notes` in the CLI
for one existing collection or `keen migrate --collection all` for all built
configured collections. Each commits separately. The command preserves the
profile, chunks, FTS and pending embeddings without reading notes or calling
models. `converted` counts vectors and can be zero for a keyword-only or
already migrated index. Confirm `turso` in `keen status`, then run `keen doctor`.
Index source changes separately. To use an older binary again, restore the
backup or rebuild in a separate directory with that binary.

## When to use

Use `keen` when someone remembers the meaning but has forgotten the wording.

- "I remember discussing X but not what it was called"
- "find the note about why we dropped that approach"
- Chinese queries such as `现金流`, `沉没成本` and short terms like `成本`
- a question that needs evidence from several notes

Start with `keen_search` (MCP) or `keen search --query …` (CLI).

- With `query_operators` on by default, quoted phrases preserve punctuation,
  ignore case and collapse whitespace in both searches. Spaces between CJK
  characters are optional. Quoted-only queries keep `alpha = 0.0`. `-term` or
  `-"excluded phrase"` drops chunks matching it in path, title, heading, body or
  frontmatter tags (≤ 16 exclusions). Generated labels alone never trigger
  `-path`, `-status` or `-source`.
- Omit `mode` to allow the exact shortcut for `/mcp/keen`, `a/b/c` or quoted
  phrases. Bare `C++` gets literal lexical checks but can still match vectors.
  Quote it to require the symbols in both arms. Explicit `"hybrid"` opts out
  of the shortcut. `"lexical"` skips model calls and rejects `rerank: true`.
- `full_blood` overrides `[search].full_blood` (default `true`) for one call
  (`--full-blood on|off`). Explicit `false` survives for `[reranker].enabled`,
  `auto_sync`, `query_cache_enabled` and `off_topic_lexical_grounding`.
  `parallel` is separate.
- `rerank: true` (`--rerank on`) overrides an explicit opt-out and skips
  `margin_bypass` for one hybrid search. It can send the query and passages to
  a paid endpoint. `rerank: false` skips reranking but still allows embeddings.
- Use `lex: ["cash flow", "资金周转"]` or repeated `--lex` for synonyms,
  translations and spellings. The query can use 2,048 UTF-8 bytes. Supply up to
  8 hints of 512 bytes each, counting repeats. Hints and `[synonyms].groups`
  contribute extra keyword matches at reduced weight.
- Use `keen_metadata` to find keys for `filter`. Try `path startswith 'concepts/'`,
  `status == 'stable'`, `type == 'concept'`, `started_at startswith '2026-11'`,
  `tag == 'rust'` or `has:created`. Filters apply to both searches. Both vector
  backends restrict eligible IDs before selecting the nearest k by cosine distance.
- `view: "files"` (`--files`) returns one hit per collection and path without
  snippets or neighbors. In the default passage view, only hits that pass
  filtering can block copies or adjacent chunks or use a file’s quota.
- `keen_get {path, from_line, max_lines}` returns exact source lines of an
  indexed note (≤ 2000). `stale: true` means the file changed since indexing.
  If one line exceeds `max_bytes`, raise it to `next_chunk_bytes` or pass the
  hit’s `chunk_id` in `ids` (`keen get --ids <chunk_id>`). Retrying the same
  cursor with fewer lines cannot help.

Omit `arguments` or send `{}` for `keen_status` and `keen_doctor`. Explicit
`arguments: null` returns JSON-RPC `-32602`. An unknown collection, wrong-type or out-of-range
argument (`limit` 1–50, `context_chunks` 0–3, `min_score` 0–1, up to 50 IDs),
malformed filter or unindexed path returns `isError: true` with
`{"ok": false, "error": …}`. CLI runtime errors and errors in forwarded
`keen mcp` arguments exit 1. Top-level argument parsing errors exit 2.
`keen prune` lists index files no configured collection owns (`--apply` deletes
them), never touches the vault, and cleans up after a collection you removed.
Check the error before retrying a failed call.

## When NOT to use

| intent | route | why not keen |
|---|---|---|
| byte-for-byte search across raw files, including unindexed ones | `rg` | keen searches its index |
| graph / structure / "who links here" / backlinks / orphans | the vault's link or graph tools | keen uses in-degree only as a bounded +0.05 ranking tiebreaker |
| verbatim past conversation or tool output | search the session archive directly | keen searches indexed Markdown notes |
| which frontmatter fields exist / value distribution | `keen_metadata` (required `collection`, optional `key`) | inspect fields before writing a filter |
| you need an exact quotation | the original session archive or a `keen_get` source-line window | verify the wording directly at the source |

Use a collection's `exclude_prefixes` for folders already covered by a separate
archive. Keen reads `.gitignore`, `.ignore`, and `.keenignore` inside the
collection root. Ignore rules in a parent directory cannot hide a nested
collection.

## Defaults and model costs

An offline `keen init` needs no model. When adding a provider, check
`keen status` for the effective settings and the collection’s `embed` flag.

| Layer | Setting | Default | When to change it |
|---|---|---|---|
| model | `provider.kind/base_url/model/native_dims` | none | you have an embedding endpoint |
| model | `provider.query_instruction.*` | off | the model card documents a query prefix |
| model | `collection.mrl_dimensions` | native | the model is MRL-trained and you want smaller vectors |
| model | `collection.quantization` | `int8` | switch to `f32` only if recall matters more than size (needs a rebuild) |
| model | `provider.query_timeout_secs` | `10` | seconds to wait for query embedding before lexical fallback |
| model | `collection.recency_half_life_days` | off | recent notes should rank higher |
| model | `reranker.enabled` | follows `full_blood` when omitted and a URL and model are configured | set `false` to stop automatic reranking even with `full_blood = true` |
| model | `reranker.endpoint_path` | `/rerank` | the endpoint expects another path, such as `/reranks` on DashScope |
| model | `reranker.instruct` | automatic for model names containing `qwen3` (case-insensitive), omitted otherwise | set a custom instruction or `""` to omit the field |
| mechanics | `full_blood` and individual settings | `true` | `keen status` shows 18 resolved `switches`. Set `full_blood = false` to follow individual settings. |

### When only vectors match

In a [bilingual test](../../docs/SEMANTIC-CHECK.md), a cosine cutoff of 0.62
would have kept just one correct BGE answer and let all 96 unanswerable E5
questions through. A high score alone cannot establish that a note answers
the question.

By default, with no keyword hits and a best cosine at least `low` (0.35),
keen needs a reranker to verify up to 16 passages. The batch needs a best score
of at least 0.55. Individual hits need at least 0.35 on rerank. Without
verification, try `--lex` with a term from the note. To accept the risk of
unverified hits, set `off_topic_lexical_grounding = false` under `[search]`.
The cosine floor still applies with `off_topic_signal` active. Automatic
reranking remains a separate choice.

## Three states

Choose the provider and reranker independently. Check `embed` per collection.

```toml
# Cloud example with OpenAI-compatible embeddings and Cohere-style reranking
[provider]
kind = "openai-compatible"
base_url = "https://<your-openai-compatible-provider>/v1"
model = "<your-embedding-model>"
native_dims = 1024                     # replace with the model's actual width
api_key_file = "~/.config/keen/secrets/<provider>.key"   # 0600, never inline
[reranker]
enabled = true
base_url = "https://<your-rerank-provider>/v1"
model = "<your-rerank-model>"
endpoint_path = "/rerank"           # check the provider's path
api_key_file = "~/.config/keen/secrets/<reranker>.key"
```

Check the endpoint paths for the selected service.

| vendor | embed base | rerank base | rerank path |
|---|---|---|---|
| OpenAI | `https://api.openai.com/v1` | (none) | (none) |
| Alibaba DashScope | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `https://dashscope.aliyuncs.com/compatible-api/v1` | **`/reranks`** (plural) |
| SiliconFlow | `https://api.siliconflow.cn/v1` | same | `/rerank` |
| Cohere | (not shown) | `https://api.cohere.com/v1` | `/rerank` |

For local embeddings, point the same keys at an OpenAI-compatible endpoint
on Ollama, llama-server, vLLM or TEI. Match `native_dims` to the model’s output.

```toml
[provider]
kind = "openai-compatible"
base_url = "http://127.0.0.1:11434/v1"
model = "bge-m3"                    # whatever embed model the server serves
native_dims = 1024                  # no api_key_file, no C++ runtime linked
```

Omit `[reranker]` unless the local server exposes Cohere-style `/rerank` JSON.
Then reuse the same block with that `base_url` and the model name it reports.

For `OFFLINE`, set `kind = "none"` under `[provider]` and omit `[reranker]`.
`alpha` becomes `0.0`. `keen index` needs no dimensions in this mode.
`--no-embed` refreshes text and metadata without calling an embedding provider.

Changing provider kind, model, dimensions or quantization changes `profile_hash`.
Indexing refuses a mismatch and search skips that collection’s vector arm.
Restore the prior settings or build a separate index for the new profile.

## Indexing, cost and chunking

`keen index --collection notes` skips unchanged documents and reuses compatible
vectors for unchanged text. To refresh one file, use `--collection notes --path a.md`.
Targeted indexing follows scan rules and only embeds the selected paths. Add
`--force` only to clear and rebuild those files’ chunks, vectors and links.

After search, `[search].auto_sync = true` can start a detached
`keen index --background` for already-built collections. The default is
`auto_sync_cooldown_secs = 60`. Results come
from the current index. `--mode lexical` also keeps the child offline with
`--no-embed`. The automatic exact shortcut alone preserves normal background
embedding. Set `auto_sync = false` to skip automatic refreshes.

`--no-embed` skips embedding for this run. A later hybrid refresh can fill
missing vectors. `[index].embed_limit` defaults to `0` (unlimited). A positive
`--embed-limit N` applies **per collection**. Keen checks for missing vectors
before sending requests and skips embedding for any collection with more than
N chunks waiting in scope. Two collections with N each can send 2N chunks.
Check `embed_skipped` and `pending_chunks` even after a successful exit.
`--embed-all` overrides the cap. Three consecutive embedding failures stop
further batches.

A manual full index lists ignored Markdown in `ignored_by_ignore_files` and
individual failures in `failed_documents`. Background refreshes still apply
ignore rules and log warnings. They skip the extra walk to build the ignored
file list. An incomplete walk cannot turn unseen files into deletions.

If a v0.6.1 index lost a `sources` link from a note containing only YAML
frontmatter, refresh that source once with
`keen index --collection notes --path a.md --force --no-embed`. Replace `a.md`
with the source path. `links_rev` stays at `2`, so an unchanged note would be
skipped. Avoid this command for notes with a body. Their vectors would be
cleared and left pending.

`collection.chunking` is `"window"` (default) or `"markdown"` (structure-aware
cuts on headings, lists, tables and fences). Switching strategies can change
many text hashes and incur embedding costs. Test on a copy first.

## Acceptance and troubleshooting

```bash
keen status
keen doctor
keen doctor --smoke-query "cashflow"     # live, uncached, potentially billable
keen search --query "cashflow" --explain
keen miss --collection notes --query "cashflow" --path cashflow.md
```

`keen_doctor` checks local state. Only the CLI offers `--smoke-query` and
`keen miss`. A smoke test requires a hit, skips background refresh and
respects an explicitly disabled reranker. A degraded report exits 0. A failed
check exits 1. Read `notes[]` before trusting a thin or empty search result.

| note | meaning | action |
|---|---|---|
| `no_candidates` | both searches returned nothing | rephrase or use `rg` for literal text |
| `vector_only_low_cosine` | no lexical hits and the strongest vector fell below the cosine floor | rephrase or add `--lex` hints |
| `vector_only_rerank_verified` | the reranker verified a pool of up to 16 vector-only hits | check the source for translations and paraphrases |
| `suppressed:low_confidence_vector_only` | low cosine or, with default grounding, no successful verification | inspect `notes` and `keen miss` before retrying |
| `lexical_or_fallback:<coll>` | AND found no rows, so OR was used | check the broader matches |
| `vector_unavailable[:<coll>]` | query embedding or collection vector lookup failed. FTS5 hits may still be available. | Read the error detail and check `keen_doctor`. Use `mode: "lexical"` for an offline retry. |
| `profile_mismatch:<coll>` | index was built with another provider/model/dims/quant and that collection's vector arm was skipped | restore the prior profile or build a separate index |
| `collection_not_built:<coll>` | no SQLite file yet | `keen index --collection <coll>` |
| `collection_not_embedded:<coll>` | built, but `embed = true` and no vector is stored | re-index with a provider, or accept BM25 |
| `lex_hint_unavailable:<coll>` | one `lex` lookup failed in that collection | check the hint text |
| `vector_sparse:<n> hits` | only one or two vector hits | check collection size, filters and vector counts |
| `vectors_pending` in `keen status` | estimated backlog `max(0, chunks - vectors)` for collections set to embed. Stray vector rows can make it too low. | review costs before `keen index --collection <coll>` |
| `vectors_pending=<n> (vector recall degraded)` in `keen doctor` | lexical search still works, but some vectors are missing. A backlog alone is `degraded` with exit 0. Offline collections are exempt. | `keen index --collection <coll>` after checking the embedding budget |
| `index` prints `"ok": false, "partial": true` | the pass reports a document, provider, or other indexing error alongside any successful work | read `reports[].first_error`, `reports[].failed_documents`, and `reports[].pending_chunks` |
| `autocut:<n>` | `n` hits fell below a sharp score drop | inspect a known miss before adjusting `autocut_ratio` |
| `rerank_disabled_by_request` | the caller disabled automatic reranking for this query | check the request if verification was needed |
| `query_cache_unavailable: …` | the cache database could not be opened | check `<index_dir>/query_cache.db` before repeating paid calls |
| `query_cache_hit` | the query embedding came from the LRU cache | informational. The key includes endpoint, model, dims and instruction |
| `index_refresh:<coll>:requested` | a detached refresh was requested | search again after it finishes if recent edits matter |
| `index_refresh:<coll>:running` / `index_refresh:<coll>:running:eta~<n>s` | a refresh is already in progress | allow time for it to finish |
| `index_refresh:<coll>:skipped:<reason>` | possible reasons include `not_built`, `vault_missing`, `backoff`, `lock_error` and `spawn_failed` | check `keen doctor` and the collection path before a manual index |
| `index_refresh_reminder: …` | recent edits may be missing while a refresh runs | retry after the refresh |

`doctor` scans up to 1 MiB across both logs. `counts_24h_truncated: true` means
the 24-hour counts are lower bounds.

`search --explain` shows `routing.switches` for this request, `routing.alpha`
for the initial vector weight and `routing.rerank_skip_reason` for shortcuts.
Check `score_breakdown.keyword_rank`, `vector_rank`, `rerank_applied` and
`rerank_weight` on each hit. The model weight varies by rank and evidence.

`keen miss` checks the index and any `--filter` first, then traces one search
with the configured defaults. It may incur normal search costs. An exclusion
can require another local lookup with the same vector. It never schedules a
refresh. Read `dropped_at`, `stages[].detail` and `notes`. `rerank_window`
means no passage from the file reached the model. `vector_verification` means
the file scored below 0.35 in a passing batch. `off_topic_suppression` applies
to the batch. `rerank_skipped:soft_budget_exhausted` means time ran out before an optional
rerank call. `prune_or_limit` covers duplicate filtering, quotas and selection.

## Hard rules

- **Read-only vault.** Keen reads Markdown. Indexes, cache and logs live separately.
- **The index is derived.** Rebuilding can incur embedding costs. Keep a working
  index until you have verified its replacement.
- **Verify quotations at the source.** Use the original archive or use
  `keen_get` with the note path and line range to read the exact source lines.
