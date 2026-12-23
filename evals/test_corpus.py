"""Validation tests for the retrieval-eval data files (corpus.json, queries.json).

This is the green gate for the eval DATA. It does not test retrieval logic; it
asserts that the two hand-authored JSON files satisfy the runner's data contract
and contain no real-infrastructure / PII leakage.

Run:  cd evals && python -m pytest test_corpus.py -q
"""
import json
from pathlib import Path

import pytest

import leakscan  # repo root is on sys.path via the root pytest.ini

HERE = Path(__file__).parent
ALLOWED_TYPES = {
    "decision",
    "preference",
    "fact",
    "observation",
    "pattern",
    "thought",
    "procedure",
    "correction",
}
ALLOWED_KINDS = {"lexical", "semantic", "mixed"}


def _load(name):
    with open(HERE / name, "r", encoding="utf-8") as fh:
        return json.load(fh)


@pytest.fixture(scope="module")
def corpus():
    return _load("corpus.json")


@pytest.fixture(scope="module")
def queries():
    return _load("queries.json")


@pytest.fixture(scope="module")
def corpus_ids(corpus):
    return {item["id"] for item in corpus}


# --- structural ------------------------------------------------------------

def test_files_are_json_arrays(corpus, queries):
    assert isinstance(corpus, list), "corpus.json must be a JSON array"
    assert isinstance(queries, list), "queries.json must be a JSON array"


def test_corpus_size(corpus):
    assert len(corpus) >= 110, f"expected ~120 corpus items, got {len(corpus)}"


def test_queries_size(queries):
    assert len(queries) >= 28, f"expected ~30 queries, got {len(queries)}"


def test_corpus_item_shape(corpus):
    required = {"id", "content", "type", "tags", "source"}
    for item in corpus:
        assert isinstance(item, dict)
        missing = required - set(item)
        assert not missing, f"{item.get('id')} missing fields {missing}"
        assert isinstance(item["id"], str) and item["id"]
        assert isinstance(item["content"], str) and item["content"].strip()
        assert item["type"] in ALLOWED_TYPES, f"{item['id']} bad type {item['type']!r}"
        assert isinstance(item["tags"], list) and all(
            isinstance(t, str) for t in item["tags"]
        )
        assert item["source"] == "eval-corpus", f"{item['id']} source must be 'eval-corpus'"


def test_corpus_ids_unique(corpus):
    ids = [item["id"] for item in corpus]
    assert len(ids) == len(set(ids)), "corpus ids must be unique"


def test_all_types_present_and_balanced(corpus):
    counts = {}
    for item in corpus:
        counts[item["type"]] = counts.get(item["type"], 0) + 1
    for t in ALLOWED_TYPES:
        assert counts.get(t, 0) >= 6, f"type {t!r} appears {counts.get(t, 0)} times (need >=6)"


# --- queries ---------------------------------------------------------------

def test_query_shape(queries, corpus_ids):
    required = {"id", "query", "relevant_ids", "kind", "note"}
    for q in queries:
        assert isinstance(q, dict)
        missing = required - set(q)
        assert not missing, f"{q.get('id')} missing fields {missing}"
        assert isinstance(q["id"], str) and q["id"]
        assert isinstance(q["query"], str) and q["query"].strip()
        assert q["kind"] in ALLOWED_KINDS, f"{q['id']} bad kind {q['kind']!r}"
        assert isinstance(q["note"], str) and q["note"].strip()
        assert isinstance(q["relevant_ids"], list) and q["relevant_ids"], (
            f"{q['id']} relevant_ids must be a non-empty list"
        )
        for rid in q["relevant_ids"]:
            assert rid in corpus_ids, f"{q['id']} references unknown corpus id {rid!r}"


def test_query_ids_unique(queries):
    ids = [q["id"] for q in queries]
    assert len(ids) == len(set(ids)), "query ids must be unique"


def test_kind_groups_each_have_enough(queries):
    counts = {k: 0 for k in ALLOWED_KINDS}
    for q in queries:
        counts[q["kind"]] += 1
    for k in ALLOWED_KINDS:
        assert counts[k] >= 8, f"kind {k!r} has {counts[k]} queries (need >=8)"


# --- infra-leak / PII scan -------------------------------------------------

def _all_text(corpus, queries):
    parts = []
    for item in corpus:
        parts.append(item["content"])
        parts.extend(item["tags"])
        parts.append(item["id"])
        parts.append(item["source"])
    for q in queries:
        parts.append(q["query"])
        parts.append(q["note"])
        parts.append(q["id"])
    return "\n".join(parts)


def test_no_infra_or_pii_leak(corpus, queries):
    # The repo-wide leak scan's content rules; no second copy of the patterns here.
    findings = leakscan.scan_text(_all_text(corpus, queries), "evals/corpus+queries")
    assert findings == [], "infra/PII leak: " + ", ".join(str(f) for f in findings)
