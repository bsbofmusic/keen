---
name: keen
description: "Use keen for semantic and hybrid recall over a local Markdown vault (SQLite FTS5 weighted BM25 with optional vectors and reranking). Covers when to choose exact search, graph tools, or session archives, and how to run keen with cloud, local, or offline providers."
---

# keen

`keen` is a read-only hybrid retriever over any local Markdown vault. Use it as the
recall router, not as a fact source: it returns ranked passages with path,
heading, line range and score, and never quotes verbatim for you from memory.

For a fresh installation, use the [release installers](https://github.com/bsbofmusic/keen/releases/latest)
and run `keen init --path <notes-directory>`. It builds a keyword index you
can query immediately. Repeating the command for the same collection keeps
your config and indexes incrementally. Offline initialization sets `embed = false`.
To switch to hybrid, configure an embedding provider, set `embed = true` and
build into a fresh `KEEN_INDEX_DIR` with `keen index --collection <name>`.
Keep using that directory for search. It applies to all collections.
Upgrading from v0.6.0 to v0.6.1 with the same profile and default `window`
chunking reuses the existing index and vectors.

## When to use

Reach for `keen` when the user remembers the *meaning* but not the *wording*:

- "I remember discussing X but not what it was called"
- "find the note about why we dropped that approach"
- Chinese queries whose exact phrasing is unknown (`现金流`, `沉没成本`, 2-char
  terms are fine here — that is the whole point of the tokenizer)
- a question that spans several notes and needs the best passages, not a file
  listing

Use `keen_search` (MCP) or `keen search --query …` (CLI). Useful arguments:

- Query operators (default on, `query_operators`): `"exact phrase"` requires
  verbatim wording in both arms (quoted-only keeps `alpha = 0.0`); `-term` /
  `-"excluded phrase"` drops chunks matching it in path, title, heading, body or
  frontmatter tags (≤ 16 exclusions). Generated labels alone never trigger
  `-path`, `-status` or `-source`.
- Omit `mode` to allow the exact shortcut for `/mcp/keen`, `a/b/c` or quoted
  phrases. Bare `C++` gets literal lexical checks but can still match vectors.
  Quote it to require the spelling in both arms. Explicit `"hybrid"` opts out
  of the shortcut. `"lexical"` skips model calls and rejects `rerank: true`.
- `full_blood` overrides `[search].full_blood` (default `true`) for one call
  (`--full-blood on|off`). Explicit `false` survives for `auto_sync`,
  `query_cache_enabled` and `off_topic_lexical_grounding`. `parallel` is separate.
- `rerank: true` (`--rerank on`) overrides `margin_bypass` for a configured
  reranker. `rerank: false` skips reranking even with `full_blood` on.
- `lex: ["cash flow", "资金周转"]` (≤ 8): your own synonyms, translations or
  spellings. Each runs as an extra lexical sub-query and joins the fusion (configured
  `[synonyms].groups` also expand through this same damped channel).
- `filter`: `path startswith 'concepts/'`, `status == 'stable'`,
  `type == 'concept'`, `started_at startswith '2026-11'`, `tag == 'rust'`,
  `has:created`. Any frontmatter key `keen_metadata` lists is filterable; the
  filter narrows both arms, including the eligible rows before vector top‑k.
- `keen_get {path, from_line, max_lines}` returns exact source lines of an
  indexed note (≤ 2000). `stale: true` means the file changed since indexing.
  If one line exceeds `max_bytes`, raise it to `next_chunk_bytes` or pass the
  hit’s `chunk_id` in `ids` (`keen get --ids <chunk_id>`). Retrying the same
  cursor with fewer lines cannot help.

Omit `arguments` or send `{}` for `keen_status` and `keen_doctor`. Explicit
`arguments: null` returns JSON-RPC `-32602`. An unknown collection, wrong-type or out-of-range
argument (`limit` 1–50, `context_chunks` 0–3, `min_score` 0–1, ids ≤ 50),
malformed filter or unindexed path returns `isError: true` with
`{"ok": false, "error": …}`. CLI runtime errors and errors in forwarded
`keen mcp` arguments exit 1. Top-level argument parsing errors exit 2.
`keen prune` lists index files no configured collection owns (`--apply` deletes
them), never touches the vault, and cleans up after a collection you removed.
Fix a failed call; do not retry it unchanged.

## When NOT to use

| intent | route | why not keen |
|---|---|---|
| byte-for-byte search across raw files, including unindexed ones | `rg` | keen searches its index |
| graph / structure / "who links here" / backlinks / orphans | the vault's link or graph tools | keen uses in-degree only as a bounded +0.05 ranking tiebreaker |
| verbatim past conversation or tool output | search the session archive directly | keen searches indexed Markdown notes |
| which frontmatter fields exist / value distribution | `keen_metadata` (`collection:` required, optional `key`) | discovery, not retrieval |
| you need an exact quotation | the original session archive or a `keen_get` source-line window | verify the wording directly at the source |

Use a collection's `exclude_prefixes` for folders already covered by a separate
archive. Keen reads `.gitignore`, `.ignore`, and `.keenignore` inside the
collection root. Ignore rules in a parent directory cannot hide a nested
collection.

## Switches: what is on

Two layers. Model/corpus-dependent knobs are **off by default** because their
right value depends on the model and the corpus. Zero-model mechanics are **on**
because they are pure engineering.

| layer | knob | default | turn it on when |
|---|---|---|---|
| model | `provider.kind/base_url/model/native_dims` | none | you have an embedding endpoint |
| model | `provider.query_instruction.*` | off | the model card documents a query prefix |
| model | `collection.mrl_dimensions` | native | the model is MRL-trained and you want smaller vectors |
| model | `collection.quantization` | `int8` | switch to `f32` only if recall matters more than size (needs a rebuild) |
| model | `provider.query_timeout_secs` | `10` | seconds to wait for query embedding before lexical fallback |
| model | `collection.recency_half_life_days` | off | the corpus is notes, not books |
| model | `reranker.enabled` | off | `full_blood = true` can activate a configured URL and model even with `enabled = false` |
| model | `reranker.endpoint_path` | `/rerank` | the vendor spells it differently (DashScope: `/reranks`) |
| model | `reranker.instruct` | automatic for model names containing `qwen3` (case-insensitive), omitted otherwise | set a custom instruction or `""` to omit the field |
| mechanics | `full_blood` and individual settings | `true` | `keen status` shows 18 resolved `switches`. Set `full_blood = false` to follow individual settings. |

## Three states

Choose the provider and reranker independently. Check `embed` per collection.

```toml
# CLOUD — any OpenAI-compatible embed endpoint + Cohere-style rerank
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
endpoint_path = "/rerank"           # singular is common; check the vendor
```

Vendor quirks worth knowing, none of them baked in:

| vendor | embed base | rerank base | rerank path |
|---|---|---|---|
| OpenAI | `https://api.openai.com/v1` | (none) | — |
| Alibaba DashScope | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `https://dashscope.aliyuncs.com/compatible-api/v1` | **`/reranks`** (plural) |
| SiliconFlow | `https://api.siliconflow.cn/v1` | same | `/rerank` |
| Cohere | — | `https://api.cohere.com/v1` | `/rerank` |

`LOCAL` — same keys, different values (ollama; llama-server / vLLM / TEI are the
same JSON at their own `/v1`):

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

Any other vendor is the same three keys with a different `base_url` / `model` /
`native_dims`; nothing in keen is vendor-bound.
Changing provider kind, model, dimensions or quantization changes `profile_hash`.
Indexing refuses a mismatch and search skips that collection’s vector arm.
Restore the prior settings or build a separate index for the new profile.

## Indexing, cost and chunking

`keen index --collection X` is incremental: an unchanged file is skipped by
(mtime, size), a file whose header changed but whose paragraphs did not keeps
every stored vector, and only new text is embedded. Already-built collections
catch up through `auto_sync` (`[search].auto_sync = true`,
`auto_sync_cooldown_secs = 60`): a search runs an O(1) gate *after* the answer is
built — two stats and one non-blocking lock per collection, no vault walk and no
database open — and when something needs work it detaches one
`keen index --background` child with null stdio (a separate session on Unix,
no console window on Windows). The query
answers immediately from the current index and never waits; vault files are
never written, and a `--mode lexical` search passes `--no-embed` to that child,
so a lexical refresh costs zero vectors and zero provider requests. To rebuild
one file now, run `keen index --collection X --path <rel/path.md>` (`--force`
clears and re-embeds strictly that file's own chunks/vectors/edges; requires one
explicit `--collection` and enforces its scan rules).

`--no-embed` does the structural pass only. `[index].embed_limit` /
`--embed-limit N` defaults to `0` (unlimited), protected by same-run `vhash`
idempotency (identical text is never sent twice in one run) and a
3-consecutive-failure circuit breaker. A positive `--embed-limit N` skips the
pass with `embed_skipped` (exit 0) when more than N chunks wait; `--embed-all`
lifts any cap. Check `pending_chunks` and finish later: a big backlog silently
loses vector recall, and `keen doctor` reports it as `degraded`, so a green
doctor means the vector arm is complete.

Two report fields answer "why is a note missing": `failed_documents` names each
document that could not be indexed and why (one that never can does not block the
format revision, and is retried every run), and `ignored_by_ignore_files` lists
markdown a `.gitignore`/`.ignore`/`.keenignore` inside the collection root
excluded.

`collection.chunking` is `"window"` (default) or `"markdown"` (structure-aware
cuts on headings, lists, tables and fences). Switching strategies can change
many text hashes and incur embedding costs. Test on a copy first.

## Acceptance and troubleshooting

```bash
keen doctor --smoke-query "已知短语"     # end-to-end: key, provider, collections, uncached query;
                                        # status ok|degraded|failing, exit 1 only when failing
keen status                              # effective switches + docs/chunks/vectors/vectors_pending per collection
keen search --query "…" --explain        # score_breakdown + routing per query
keen miss   --query "…" --path <rel>     # why did this specific note not come back?
```

Read `notes[]` before trusting a thin or empty result:

| note | meaning | action |
|---|---|---|
| `no_candidates` | both arms returned nothing | rephrase; if the term is an exact string, use `rg` instead |
| `vector_only_low_cosine` | no lexical hits and the strongest vector fell below the cosine floor | rephrase or add `--lex` hints |
| `vector_only_rerank_verified` | the reranker verified a pool of up to 16 vector-only hits | check the source for translations and paraphrases |
| `suppressed:low_confidence_vector_only` | low cosine or, with default grounding, no successful verification | inspect `notes` and `keen miss` before retrying |
| `lexical_or_fallback:<coll>` | AND found no rows, so OR was used | results are looser; expect weaker precision |
| `vector_unavailable[:<coll>]` | the provider could not be built (key file), the query embedding failed or timed out (≤ `query_timeout_secs`), or that collection's vector arm failed | check the key/endpoint; BM25-only answers still valid |
| `profile_mismatch:<coll>` | index was built with another provider/model/dims/quant and that collection's vector arm was skipped | restore the prior profile or build a separate index |
| `collection_not_built:<coll>` | no SQLite file yet | `keen index --collection <coll>` |
| `collection_not_embedded:<coll>` | built, but `embed = true` and no vector is stored | re-index with a provider, or accept BM25 |
| `lex_hint_unavailable:<coll>` | one `lex` sub-query failed in that collection | the main query still answered; check the hint text |
| `vector_sparse:<n> hits` | vector arm returned almost nothing | usually means the index was built without embeddings |
| `vectors_pending > 0` in `keen status` | that many chunks hold no stored vector yet (fresh text, or an interrupted embed pass); every chunk owns its own vector row, so this is never deduplication | `keen index --collection <coll>` closes the gap; unchanged chunks never re-embed |
| `vectors_pending=<n> (vector recall degraded)` in `keen doctor` | lexical search still works, but some vectors are missing. A backlog alone is `degraded` with exit 0. Offline collections are exempt. | `keen index --collection <coll>` after checking the embedding budget |
| `index` prints `"ok": false, "partial": true` | the pass reports a document, provider, or other indexing error alongside any successful work | read `reports[].first_error`, `reports[].failed_documents`, and `reports[].pending_chunks` |
| `autocut:<n>` | the score curve fell off a cliff and `n` tail hits were dropped | expected; lower `limit` or raise `autocut_ratio` only if recall suffers |
| `rerank_disabled_by_request` | the caller forced `rerank: false` | informational, not an error |
| `query_cache_unavailable: …` | the cache database could not be opened; every query is embedded afresh | check the file under `<index_dir>/query_cache.db` |
| `query_cache_hit` | the query embedding came from the LRU cache | informational. The key includes endpoint, model, dims and instruction |
| `index_refresh:<coll>:requested` | the O(1) gate found the collection outside its cooldown and detached one `keen index --background` for it; the hits above come from the index as it was | retry the search shortly; the refresh is already running |
| `index_refresh:<coll>:running` / `index_refresh:<coll>:running:eta~<n>s` | another refresh holds the collection's sync lock (the ETA comes from the last run's `sync_last_secs`); no second child was started | retry after the estimate; nothing to do |
| `index_refresh:<coll>:skipped:<reason>` | `not_built` (run `keen index` once), `vault_missing` (the collection path is gone), `backoff` (the last run stopped early: `error`, `embed_limit` or `embed_deferred`), `lock_error`, `spawn_failed` | for `backoff`/`spawn_failed` inspect `keen doctor` `diagnostics` and run `keen index --collection <coll>` |
| `index_refresh_reminder: …` | at least one refresh is running or was just triggered; results came from the current index, so the newest edits may be missing | retry the search shortly |

`doctor` scans up to 1 MiB across both logs. `counts_24h_truncated: true` means
the 24-hour counts are lower bounds.

`--explain` also gives `routing.alpha` (`0.0` = pure BM25: no provider, or an
exact-intent query; higher = more vector weight) and, per hit,
`score_breakdown.keyword_rank` / `vector_rank` for the arm(s) that found it.
`keen miss` replays the search with the configured defaults. A margin bypass
appears under `rerank_skipped` and `rerank_skip_reason`.

Reuse is content-addressed and type-exact: editing a note rewrites only the
chunks whose text changed, unchanged chunks keep their stored `int8` vector
(`chunks_reused == total - 1` for a one-chunk edit), and only new text is
embedded. Since v0.1.1 a failed vector write is an index error instead of a
silent `reused` — "reported as reused but the vector arm never returns it" is a
bug to report, not a setting to tune.

## Hard rules

- **Read-only vault.** Keen reads Markdown. Indexes, cache and logs live separately.
- **The index is derived.** Rebuilding can incur embedding costs. Keep a working
  index until you have verified its replacement.
- **Verify quotations at the source.** Use the original archive or use
  `keen_get` with the note path and line range to read the exact source lines.
