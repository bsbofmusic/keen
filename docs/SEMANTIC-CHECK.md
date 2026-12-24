# When a close match misses the answer

How large can a carry-on bag be? E5 ranked a seven-kilogram weight limit first (cosine 0.893).
How much does it cost to remove a wisdom tooth? BGE found a price for cleaning teeth (0.640).
Both scores come from the Chinese questions in rows 04 and 16 of the [test set](semantic-check.tsv).

On these synthetic notes, a hypothetical cosine cutoff of 0.62 kept one correct BGE hit and let every E5 result through.
These counts describe this test set alone. They do not estimate accuracy on your notes.

## What the rules returned

Each group has 32 questions. Each pair asks about the same topic in Chinese and English.
We wrote the questions so no character in any raw question appears anywhere in the notes.
“Correct” and “Wrong” count returned first hits for answerable questions. The last three columns count false positives.

| Model | Rule | Correct | Wrong | Missing detail | Similar subject | Unrelated |
|---|---|---:|---:|---:|---:|---:|
| Either | Return nothing | 0 | 0 | 0 | 0 | 0 |
| BGE | Always return first hit | 20 | 12 | 32 | 32 | 32 |
| BGE | Cosine ≥ 0.62 | 1 | 0 | 0 | 1 | 0 |
| BGE | Lead ≥ 0.05 | 10 | 1 | 8 | 8 | 4 |
| E5 | Always return first hit | 30 | 2 | 32 | 32 | 32 |
| E5 | Cosine ≥ 0.62 | 30 | 2 | 32 | 32 | 32 |
| E5 | Lead ≥ 0.05 | 3 | 0 | 0 | 0 | 0 |

Always returning the first hit gave BGE 14/16 correct in Chinese and 6/16 in English. E5 scored 14/16 and 16/16, respectively.
Row 15 has an ambiguous label. We took 古董展 to mean the local museum’s permanent antiques exhibit, though it could be a separate show.

## Repeat the comparison

1. Pool all 16 `note` and 16 `distractor` cells into one collection. Embed only the cell text.
   For each `yes_zh` or `yes_en` question, the target is the `note` in that row.
   The other questions ask for a missing detail (`missing`), a similar subject (`neighbor`)
   or something unrelated (`far`). None has an answer anywhere in the collection.
2. Use `tokenizer.json` and `onnx/model_quantized.onnx` from each linked revision.
   Encode each string separately with special tokens and L2-normalize the pooled vector.
   - For [BGE small zh v1.5](https://huggingface.co/Xenova/bge-small-zh-v1.5/tree/75c43b069aac4d136ba6bc1122f995fedcfd2781), prefix every query with `为这个句子生成表示以用于检索相关文章：`.
     Leave notes unchanged. Take the first token (CLS).
   - For [multilingual E5 small](https://huggingface.co/Xenova/multilingual-e5-small/tree/761b726dd34fb83930e26aab4e9ac3899aa1fa78), prefix queries with `query:` and notes with `passage:`,
     each followed by one space. Average all non-padding tokens.
3. Rank all 32 notes by cosine similarity for each question without reranking.
   The lead is the first score minus the second. Apply each rule separately.

Replaying the same float32 vectors in the `keen` v0.6.1 CLI yielded no keyword hits across 128 questions.
Applying the hypothetical 0.62 cutoff to the top scores reproduced the two 0.62 rows in the table.
