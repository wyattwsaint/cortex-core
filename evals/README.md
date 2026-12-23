# Retrieval evaluation harness

A small, self-contained harness that measures Cortex's retrieval quality and runs a
three-mode **ablation** over the search `mode` — `hybrid` vs `vector` vs `fulltext`.
Everything here is synthetic and reproducible: a frozen fictional corpus, a frozen set
of gold queries with known-relevant documents, and a runner that seeds the corpus into a
running Cortex API, waits for embeddings, and computes recall@k + MRR per mode.

## Contents

| File | What it is |
|------|-----------|
| `corpus.json` | 120 synthetic memories in one fictional domain ("Kestrel Nine" / the *Solstice* observability platform), spanning all 8 memory types, with topical clusters and distractors so retrieval is non-trivial. |
| `queries.json` | 30 gold queries, each with `relevant_ids` (local corpus handles) and a `kind` label. |
| `run_eval.py` | The runner: seed → wait for embedding backfill → 3-mode ablation → recall@k + MRR table. Pure metric functions are unit-tested; HTTP/seed glue is I/O behind `main()`. |
| `test_corpus.py` | Validates the data (schema, id integrity, type/kind coverage, and an infra/PII leak scan). |
| `test_run_eval.py` | Unit tests for the metric functions and the `rerank=false` request builder. |

### Query kinds — why they exist

The 30 queries are split 10/10/10 to expose where each search mode wins:

- **`lexical`** — the query shares distinctive exact keywords with its relevant memory (favors full-text).
- **`semantic`** — a paraphrase using synonyms with little/no keyword overlap (favors vector).
- **`mixed`** — partial keyword overlap plus paraphrase (favors hybrid).

## Running it

Prerequisites: a running Cortex API, its Postgres (with pgvector), and an embedding
backend (Ollama with `nomic-embed-text`) reachable by the API. Auth is a Bearer JWT —
supply a pre-minted token or an API key that the runner exchanges at `/auth/token`.

```bash
cd evals
CORTEX_API_URL=http://localhost:3000 \
CORTEX_API_KEY=<your-api-key> \
python run_eval.py --out results.json
```

Metric unit tests need only `pytest` (no network, no API):

```bash
python -m pytest evals -q
```

### The `rerank=false` requirement

The runner sends `"rerank": false` on **every** ablation query, and this is deliberate.
With reranking on, single-arm modes still receive the server-side confidence gate +
recency bonus + near-duplicate dedup, which contaminates a mode-vs-mode comparison. To
measure the *retrieval* mode in isolation, reranking must be disabled. `run_eval.py`
defaults `rerank` to `False` and a unit test pins that default.

## Results

Real numbers from a clean run against a local API (Postgres/pgvector + Ollama
`nomic-embed-text`, 768-dim), `rerank=false`, `limit=10`, 30 queries over 120 docs.
Reproduce with the command above; raw per-query output is dumped to `results.json`.

**Overall (mean over all 30 queries):**

| mode | MRR | recall@1 | recall@3 | recall@5 | recall@10 |
|------|-----|----------|----------|----------|-----------|
| hybrid   | 0.983 | 0.817 | 0.917 | 0.950 | 1.000 |
| vector   | 0.983 | 0.817 | 0.917 | 0.950 | 1.000 |
| fulltext | 0.367 | 0.350 | 0.350 | 0.350 | 0.350 |

**By query kind (MRR / recall@5 / recall@10, n = 10 each):**

| mode | lexical | mixed | semantic |
|------|---------|-------|----------|
| vector   | 1.000 / 1.000 / 1.000 | 1.000 / 0.950 / 1.000 | 0.950 / 0.900 / 1.000 |
| hybrid   | 1.000 / 1.000 / 1.000 | 1.000 / 0.950 / 1.000 | 0.950 / 0.900 / 1.000 |
| fulltext | 1.000 / 1.000 / 1.000 | 0.100 / 0.050 / 0.050 | 0.000 / 0.000 / 0.000 |

## Interpretation

- **Vector retrieval dominates on this corpus.** It finds a relevant document in the
  top-10 for every query (recall@10 = 1.000) and ranks one first for 82% of them
  (recall@1 = 0.817). Its strength is exactly the paraphrase queries where wording
  diverges from the stored memory.

- **Full-text collapses off-keyword.** It's perfect on `lexical` queries (MRR 1.000) but
  returns *no results at all* for 19 of 30 queries — it scores MRR 0.100 on `mixed` and
  0.000 on `semantic`. Lexical matching simply can't bridge a synonym gap. This is the
  point of the split: it makes the vector/full-text gap visible rather than averaging it
  away.

- **Hybrid ≡ vector here — and that's expected, not a bug.** The hybrid and vector modes
  return *byte-identical* ranked lists for all 30 queries. Two things cause this: (1) for
  the 19 queries where full-text is empty, hybrid's fusion has only the vector list to
  work with; (2) on the rest, the default fusion is vector-weighted (`semantic_weight=0.7`)
  and `rrf_k=60` flattens rank deltas, so full-text can't reorder a top-10 that vector
  already fills correctly. When vector alone already saturates recall, fusion has no room
  to improve the measured metrics.

### Limitation / where this eval would grow

Because vector retrieval saturates even on the `lexical` queries, this corpus can't
demonstrate hybrid *beating* vector. To separate the two you'd need queries where vector
alone **misses** but full-text nails — exact rare tokens that embed poorly (error codes,
version strings, opaque identifiers). Adding such a cluster (and an assertion that a
both-arms match outranks a single-arm-only match) is the natural next iteration and would
turn the hybrid mode from "matches vector" into "provably additive."
