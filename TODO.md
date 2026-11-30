# TODO

Live progress ledger. "DONE" means the behaviour is exercised by a test or a
recorded real run, not that the file exists.

## Shipped

| area | status | evidence |
|---|---|---|
| Foundation (`model`/`config`/`parse`/`scan`/`chunk`/`tokenize`/`snippet`) | DONE | 20 unit tests; CJK boundary and emoji regression tests |
| CJK BM25F (per-char tokens, phrase, AND→OR→bigram) | DONE | 30/565/16/63 hits on real corpus; 3-tier tests |
| Vector layer (sqlite-vec int8, cosine metric, MRL slice) | DONE | roundtrip tests; `distance_metric=cosine` guard test |
| Fusion (RRF + convex combination, intent alpha) | DONE | 12 tests incl. `alpha=0.0` = pure BM25 |
| Pruning (floor / adjacent / quota / MMR / autocut) | DONE | 12 tests, hand-computed cliff expectations |
| Recency decay (per-collection half-life switch) | DONE | on/off ordering test |
| HTTP provider (OpenAI-compatible + rerank, `endpoint_path`) | DONE | DashScope `/reranks`, SiliconFlow, ollama, offline |
| Query-embedding LRU cache | DONE | 5 tests incl. dimension-poisoning and LRU order |
| Miss analysis (`keen miss`) | DONE | real trace on `concepts/现金流.md` |
| Identifier splitting | DONE | `margin_bypass` → `margin`+`bypass`+whole |
| Proximity boost (FTS5 NEAR) | DONE | 3 tests |
| Off-topic band | DONE | band threshold tests |
| CLI (7 verbs) | DONE | `--help`, all verbs exercised |
| MCP server (5 read-only tools) | DONE | live `/mcp/keen` tools/list + tools/call |
| Release binary + install | DONE | 6.9 MB stripped → `~/.local/bin/keen` |
| Full 6-collection index | DONE | 21,181 docs / 469,628 chunks |
| Central `keen` Skill | DONE | `skill-proposal-gate --apply` |
| `memory-vault-operations` route pointer | DONE | one sentence, no duplicated body |

## Measured on this host

- wiki: 410 docs / 2,752 chunks / 2,752 vectors (1024d int8)
- brain: 177 docs / 4,264 chunks / 4,264 vectors
- libraries: 1,100 docs / 60,125 chunks (BM25F only)
- wechat: 13,918 docs / 209,148 chunks (BM25F only)
- sessions: 4,008 docs / 144,028 chunks (BM25F only)
- raw: 1,568 docs / 49,311 chunks (BM25F only)
- Search latency: 0.6–3.6 s wall (remote embed + rerank); 10–170 ms pure local

## Deferred / anti-patterns (deliberately not built)

| item | why not |
|---|---|
| HNSW / external vector DB | 200k×int8 KNN measures ~218 ms; HNSW buys ~36 ms for a C++ dependency |
| Local ML runtime (llama.cpp / ONNX / candle) | Forbidden by design; remote HTTP or pure BM25F only |
| Semantic chunking | Non-deterministic: same input would produce a different index tomorrow, breaking "delete and rebuild" |
| LLM per-chunk summaries / RAPTOR | Becomes a second semantic source of truth and costs one call per chunk |
| Built-in HyDE / multi-pass LLM query rewriting | Rewriting belongs to the calling agent; the engine executes deterministic lex/vec |
| Batch embedding of `libraries`/`wechat`/`sessions`/`raw` | Optional follow-up; those four run BM25F-only today. A provider Batch API pass would add vectors without blocking |
| Chinese single-character IDF | A single Han character is a token here, so its IDF is near zero and it contributes noise; the phrase requirement is what carries precision. Adding IDF weighting per character was measured as negative-value and dropped |
| Frequency damping on BM25 | Tested and reverted: it lowered recall on the short-query case this corpus actually sees |
| `raw/transcripts` in the index | Duplicates `sessions/`; verbatim quotes belong to AgentsView `/mcp/sessions` |

## Known gaps

- Non-`wiki`/`brain` collections have no vectors, so `vec_sim` is 0 and `alpha`
  still applies — the convex combination is then effectively BM25-only for them.
  This is correct behaviour, reported by `keen status` as `vectors: 0`.
- `libraries` still reports a handful of skipped files on a cold build
  (duplicate `chunk_id` from byte-identical release copies); a second pass
  indexes them. Zero errors on steady state.
