#!/usr/bin/env python3
"""Retrieval-eval RUNNER for Cortex.

Seeds a synthetic corpus into a running Cortex API, waits for the async
embedding backfill to finish, then runs a THREE-ARM retrieval ablation
(search ``mode`` = hybrid | vector | fulltext) and computes recall@k + MRR per
arm, printing a per-arm results table.

Layout
------
* Pure metric functions (``reciprocal_rank``, ``recall_at_k``, the aggregators,
  and ``build_search_request``) are importable with NO network and NO API —
  they are the TDD target and are unit-tested in ``test_run_eval.py``.
* All HTTP / seed / embed-wait glue is genuine I/O; it lives behind ``main()``
  and is exercised only at live-run time (not unit-TDD'd).

Config (env or flags, localhost defaults — no real infra is hardcoded):
    CORTEX_API_URL   base URL (default http://localhost:3000)   --api-url
    CORTEX_TOKEN     JWT, used directly if set                  --token
    CORTEX_API_KEY   API key, exchanged at /auth/token          --api-key
                     corpus / queries paths                     --corpus --queries
                     result limit (default 10)                  --limit
                     raw per-query JSON dump                     --out
"""

from __future__ import annotations

# ===========================================================================
# PURE METRIC FUNCTIONS (no I/O — unit-tested)
# ===========================================================================

#: k values reported for recall@k.
DEFAULT_KS = (1, 3, 5, 10)

#: The three ablation arms, matching SearchMode in api/src/search/models.rs.
MODES = ("hybrid", "vector", "fulltext")

#: Accepted search modes for request-payload validation.
VALID_MODES = MODES


def reciprocal_rank(ranked_ids, relevant_set):
    """1 / (rank of the first relevant id in ``ranked_ids``), else 0.0.

    Rank is 1-based. ``relevant_set`` may be any iterable; it is coerced to a
    set. Returns 0.0 when no relevant id appears in the ranked list.
    """
    relevant = set(relevant_set)
    for index, rid in enumerate(ranked_ids):
        if rid in relevant:
            return 1.0 / (index + 1)
    return 0.0


def recall_at_k(ranked_ids, relevant_set, k):
    """|relevant ∩ top-k| / |relevant|.

    Guards divide-by-zero: an empty ``relevant_set`` yields 0.0 rather than
    raising. ``relevant_set`` may be any iterable.
    """
    relevant = set(relevant_set)
    if not relevant:
        return 0.0
    top_k = set(ranked_ids[:k])
    hits = len(top_k & relevant)
    return hits / len(relevant)


def _mean(values):
    """Arithmetic mean; 0.0 over an empty sequence (no queries)."""
    values = list(values)
    return sum(values) / len(values) if values else 0.0


def aggregate_mrr(pairs):
    """Mean reciprocal rank over queries.

    ``pairs`` is an iterable of ``(ranked_ids, relevant_set)`` — one per query.
    """
    return _mean(reciprocal_rank(ranked, relevant) for ranked, relevant in pairs)


def aggregate_recall_at_k(pairs, k):
    """Mean recall@k over queries. ``pairs`` as in :func:`aggregate_mrr`."""
    return _mean(recall_at_k(ranked, relevant, k) for ranked, relevant in pairs)


def aggregate_metrics(pairs, ks=DEFAULT_KS):
    """Return ``{"mrr": ..., "recall@1": ..., ...}`` for one arm's queries."""
    pairs = list(pairs)
    metrics = {"mrr": aggregate_mrr(pairs)}
    for k in ks:
        metrics[f"recall@{k}"] = aggregate_recall_at_k(pairs, k)
    return metrics


def build_search_request(query, mode="hybrid", limit=10, rerank=False, tag=None):
    """Build the ``POST /search`` JSON payload for ONE ablation arm.

    HARD REQUIREMENT: ``rerank`` defaults to ``False``. Single-arm modes
    otherwise still get the server-side confidence gate + recency bonus +
    near-duplicate dedup (see api/src/search/handlers.rs), which contaminates
    the arm-vs-arm comparison. The ablation MUST send ``rerank: false``.

    ``tag`` scopes the search to a single seeded corpus. The API applies the
    tag filter in ALL THREE modes (verified in api/src/search/handlers.rs:
    ``AND ($6::text IS NULL OR $6 = ANY(tags))`` — HYBRID_SQL param $6,
    VECTOR_SQL/FULLTEXT_SQL param $5, each bound with ``.bind(&req.tag)``).
    When ``tag`` is None the key is OMITTED entirely (never sent as null) so
    the SQL's ``$N::text IS NULL`` short-circuit disables the filter.
    """
    if mode not in VALID_MODES:
        raise ValueError(f"mode must be one of {VALID_MODES}, got {mode!r}")
    payload = {"query": query, "mode": mode, "rerank": rerank, "limit": limit}
    if tag is not None:
        payload["tag"] = tag
    return payload


# ===========================================================================
# I/O GLUE (network + files) — behind main(), exercised only at live-run time
# ===========================================================================

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

DEFAULT_API_URL = "http://localhost:3000"
API_PREFIX = "/api/v1"
CORPUS_SOURCE = "eval-corpus"


def _http_json(url, payload=None, token=None, method=None, timeout=30.0):
    """Minimal stdlib JSON HTTP call. Returns (status_code, parsed_body|None)."""
    headers = {"Accept": "application/json"}
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if method is None:
        method = "POST" if data is not None else "GET"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8")
            return resp.status, (json.loads(body) if body else None)
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")
        raise RuntimeError(f"HTTP {exc.code} for {method} {url}: {detail}") from exc


def resolve_token(base_url, cli_token=None, cli_api_key=None):
    """Prefer an explicit JWT (flag/CORTEX_TOKEN); else exchange an API key."""
    token = cli_token or os.environ.get("CORTEX_TOKEN")
    if token:
        return token
    api_key = cli_api_key or os.environ.get("CORTEX_API_KEY")
    if not api_key:
        raise SystemExit(
            "Auth required: set CORTEX_TOKEN (JWT) or CORTEX_API_KEY "
            "(exchanged at /auth/token), or pass --token / --api-key."
        )
    return exchange_api_key(base_url, api_key)


def exchange_api_key(base_url, api_key):
    """POST {api_key} -> JWT. Response field is ``token`` (auth/handlers.rs).

    The auth router is merged into the /api/v1-nested router, so the real path
    is /api/v1/auth/token; we try that first and fall back to /auth/token for
    robustness against router changes.
    """
    last_err = None
    for path in (f"{base_url}{API_PREFIX}/auth/token", f"{base_url}/auth/token"):
        try:
            _status, body = _http_json(path, payload={"api_key": api_key})
            return body["token"]
        except RuntimeError as exc:
            last_err = exc
            if "HTTP 404" in str(exc):
                continue
            raise
    raise RuntimeError(f"Could not reach auth/token endpoint: {last_err}")


def seed_corpus(base_url, token, corpus, run_tag=None):
    """Create each corpus memory; return {local_id -> server_uuid}.

    Body uses ``type`` (serde-renamed from memory_type in memories/models.rs).
    Response is 201 with the created memory including its server ``id``.

    ``run_tag`` (when given) is appended to every memory's tags so this run's
    corpus can be isolated at search time — see build_search_request/evaluate.
    """
    id_map = {}
    for item in corpus:
        tags = list(item.get("tags") or [])
        if run_tag is not None:
            tags = tags + [run_tag]
        payload = {
            "content": item["content"],
            "type": item.get("type"),
            "tags": tags or None,
            "source": item.get("source", CORPUS_SOURCE),
        }
        payload = {k: v for k, v in payload.items() if v is not None}
        _status, body = _http_json(
            f"{base_url}{API_PREFIX}/memories", payload=payload, token=token
        )
        id_map[item["id"]] = body["id"]
    return id_map


def _extract_total(body):
    """Return the integer ``total`` from a list-endpoint response body.

    Fail fast (RuntimeError naming the keys actually present) rather than
    returning None on an unexpected shape — a silent None makes
    ``wait_for_embeddings`` spin to the full timeout and wrongly blame Ollama.
    """
    if not isinstance(body, dict) or "total" not in body:
        keys = sorted(body.keys()) if isinstance(body, dict) else type(body).__name__
        raise RuntimeError(
            f"embed-readiness response missing 'total' field; got keys {keys}"
        )
    value = body["total"]
    if isinstance(value, bool) or not isinstance(value, int):
        raise RuntimeError(
            f"embed-readiness 'total' must be an int, got {value!r} "
            f"(response keys {sorted(body.keys())})"
        )
    return int(value)


def count_missing_embeddings(base_url, token, source):
    """Exact readiness signal: COUNT of corpus rows with embedding IS NULL.

    Creating a memory tags it ``embed:pending`` and spawns a background embed
    that, on success, atomically writes the vector AND strips the tag
    (repository::set_embedding_clear_pending). The list endpoint's
    ``missing_embedding=true`` filter maps to ``embedding IS NULL`` and its
    ``total`` COUNT honors that filter — so this is the exact DB-level signal,
    and it's precisely what vector/hybrid SQL gates on (embedding IS NOT NULL).
    """
    qs = urllib.parse.urlencode(
        {"source": source, "missing_embedding": "true", "per_page": 1}
    )
    _status, body = _http_json(
        f"{base_url}{API_PREFIX}/memories?{qs}", token=token, method="GET"
    )
    return _extract_total(body)


def wait_for_embeddings(base_url, token, source, timeout_s=600.0, poll_interval_s=2.0):
    """Poll until no corpus memory is missing its embedding, or raise on timeout.

    Vector and hybrid arms require vectors (fulltext does not); this gate must
    pass before those arms run so the ablation is not measured mid-backfill.
    """
    deadline = time.monotonic() + timeout_s
    while True:
        pending = count_missing_embeddings(base_url, token, source)
        if pending == 0:
            return
        if time.monotonic() >= deadline:
            raise TimeoutError(
                f"Embeddings not ready after {timeout_s:.0f}s: {pending} corpus "
                "memories still have embedding IS NULL. Is Ollama reachable from "
                "the API (host.docker.internal)? Check the embed backfill logs."
            )
        time.sleep(poll_interval_s)


def run_search(base_url, token, query, mode, limit, rerank=False, tag=None):
    """POST /search for one arm; return the ranked list of server UUIDs.

    Response is a BARE JSON ARRAY of results (search/handlers.rs), each a dict
    with at least ``id`` and ``score``. ``tag`` scopes the search to this run's
    seeded corpus (applied server-side in all three modes).
    """
    payload = build_search_request(query, mode=mode, limit=limit, rerank=rerank, tag=tag)
    _status, body = _http_json(
        f"{base_url}{API_PREFIX}/search", payload=payload, token=token
    )
    return [row["id"] for row in body]


def evaluate(base_url, token, corpus, queries, limit, ks=DEFAULT_KS, rerank=False,
             embed_timeout_s=600.0):
    """Seed -> wait for embeddings -> run the 3-arm ablation -> score.

    Returns ``(results, per_query_records)`` where ``results`` maps each mode to
    its aggregate metrics dict and ``per_query_records`` is the raw per-query,
    per-arm dump.
    """
    # Per-run tag isolates THIS run's seeded corpus so every ablation search
    # ranks only against these rows — search with no filter ranks against ALL
    # memories in the DB, so metrics would only be valid on an empty DB and
    # consecutive runs would contaminate each other.
    run_tag = f"eval-run-{uuid.uuid4().hex[:8]}"

    id_map = seed_corpus(base_url, token, corpus, run_tag=run_tag)
    print(f"Seeded {len(id_map)} corpus memories (source={CORPUS_SOURCE}, tag={run_tag}).",
          file=sys.stderr)

    # Readiness counts by source (all rows this run share source=eval-corpus);
    # search scoping uses run_tag. Both key off THIS run.
    print("Waiting for embedding backfill...", file=sys.stderr)
    wait_for_embeddings(base_url, token, CORPUS_SOURCE, timeout_s=embed_timeout_s)
    print("All corpus embeddings ready.", file=sys.stderr)

    arms = {mode: [] for mode in MODES}  # mode -> list of (ranked_ids, relevant_set)
    per_query = []

    for q in queries:
        # Translate LOCAL relevant handles to server UUIDs.
        relevant_local = q.get("relevant_ids", [])
        relevant_uuids = {id_map[lid] for lid in relevant_local if lid in id_map}
        missing = [lid for lid in relevant_local if lid not in id_map]
        if missing:
            print(
                f"WARN query {q.get('id')}: relevant_ids not in corpus: {missing}",
                file=sys.stderr,
            )

        for mode in MODES:
            ranked = run_search(base_url, token, q["query"], mode, limit,
                                 rerank=rerank, tag=run_tag)
            arms[mode].append((ranked, relevant_uuids))

            record = {
                "query_id": q.get("id"),
                "query": q["query"],
                "kind": q.get("kind"),
                "mode": mode,
                "relevant_local": list(relevant_local),
                "relevant_uuids": sorted(relevant_uuids),
                "ranked_uuids": ranked,
                "reciprocal_rank": reciprocal_rank(ranked, relevant_uuids),
            }
            for k in ks:
                record[f"recall@{k}"] = recall_at_k(ranked, relevant_uuids, k)
            per_query.append(record)

    results = {mode: aggregate_metrics(pairs, ks) for mode, pairs in arms.items()}
    return results, per_query


def format_table(results, ks=DEFAULT_KS):
    """Fixed-width per-arm table: mode x [MRR, recall@k...]."""
    headers = ["mode", "MRR"] + [f"recall@{k}" for k in ks]
    rows = [headers]
    for mode in MODES:
        m = results[mode]
        rows.append(
            [mode, f"{m['mrr']:.3f}"] + [f"{m[f'recall@{k}']:.3f}" for k in ks]
        )
    widths = [max(len(r[i]) for r in rows) for i in range(len(headers))]
    lines = []
    for ri, row in enumerate(rows):
        lines.append("  ".join(cell.ljust(widths[i]) for i, cell in enumerate(row)))
        if ri == 0:
            lines.append("  ".join("-" * widths[i] for i in range(len(headers))))
    return "\n".join(lines)


def _load_json(path):
    with open(path, "r", encoding="utf-8") as fh:
        return json.load(fh)


def parse_args(argv):
    p = argparse.ArgumentParser(description="Cortex three-arm retrieval ablation.")
    p.add_argument("--api-url", default=os.environ.get("CORTEX_API_URL", DEFAULT_API_URL))
    p.add_argument("--token", default=None, help="JWT; overrides CORTEX_TOKEN.")
    p.add_argument("--api-key", default=None, help="API key; overrides CORTEX_API_KEY.")
    p.add_argument("--corpus", default="corpus.json")
    p.add_argument("--queries", default="queries.json")
    p.add_argument("--limit", type=int, default=10)
    p.add_argument("--embed-timeout", type=float, default=600.0,
                   help="Seconds to wait for embedding backfill (default 600).")
    p.add_argument("--out", default=None, help="Dump raw per-query results as JSON here.")
    return p.parse_args(argv)


def main(argv=None):
    args = parse_args(argv if argv is not None else sys.argv[1:])
    base_url = args.api_url.rstrip("/")

    token = resolve_token(base_url, cli_token=args.token, cli_api_key=args.api_key)
    corpus = _load_json(args.corpus)
    queries = _load_json(args.queries)

    results, per_query = evaluate(
        base_url, token, corpus, queries, args.limit,
        embed_timeout_s=args.embed_timeout,
    )

    print()
    print(f"Three-arm retrieval ablation (rerank=false, limit={args.limit}, "
          f"{len(queries)} queries, {len(corpus)} corpus docs)")
    print(format_table(results))

    if args.out:
        payload = {
            "config": {
                "api_url": base_url,
                "limit": args.limit,
                "rerank": False,
                "corpus_size": len(corpus),
                "query_count": len(queries),
                "modes": list(MODES),
            },
            "arms": results,
            "per_query": per_query,
        }
        with open(args.out, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
        print(f"\nWrote raw per-query results to {args.out}", file=sys.stderr)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
