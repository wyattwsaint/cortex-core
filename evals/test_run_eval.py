"""Unit tests for the pure retrieval-eval metric functions.

These tests exercise ONLY the pure functions in run_eval.py — no network, no
API, no third-party deps (pytest only). The HTTP/seed/embed-wait glue in
run_eval.py lives behind main() and is validated at live-run time, not here.

Written test-first (red-green-refactor): these fail (module/functions absent)
before run_eval.py's metric functions are implemented.
"""

import pytest

from run_eval import (
    reciprocal_rank,
    recall_at_k,
    aggregate_mrr,
    aggregate_recall_at_k,
    aggregate_metrics,
    build_search_request,
    _extract_total,
    format_table,
)


# --------------------------------------------------------------------------
# reciprocal_rank(ranked_ids, relevant_set) -> 1/rank of first relevant, else 0
# --------------------------------------------------------------------------

def test_reciprocal_rank_relevant_at_rank_1():
    assert reciprocal_rank(["a", "b", "c"], {"a"}) == pytest.approx(1.0)


def test_reciprocal_rank_relevant_lower_down():
    # first relevant is at index 2 -> rank 3 -> 1/3
    assert reciprocal_rank(["x", "y", "a", "b"], {"a"}) == pytest.approx(1.0 / 3.0)


def test_reciprocal_rank_no_relevant_present():
    assert reciprocal_rank(["x", "y", "z"], {"a", "b"}) == pytest.approx(0.0)


def test_reciprocal_rank_empty_ranked_list():
    assert reciprocal_rank([], {"a"}) == pytest.approx(0.0)


def test_reciprocal_rank_multiple_relevant_uses_first_hit():
    # relevant appear at rank 2 and rank 4; RR uses the FIRST hit -> 1/2
    assert reciprocal_rank(["x", "a", "y", "b"], {"a", "b"}) == pytest.approx(0.5)


def test_reciprocal_rank_accepts_list_relevant():
    # relevant may be passed as a list, not only a set
    assert reciprocal_rank(["a", "b"], ["b"]) == pytest.approx(0.5)


# --------------------------------------------------------------------------
# recall_at_k(ranked_ids, relevant_set, k) -> |relevant ∩ top-k| / |relevant|
# --------------------------------------------------------------------------

def test_recall_at_k_all_relevant_in_top_k():
    assert recall_at_k(["a", "b", "c"], {"a", "b"}, 3) == pytest.approx(1.0)


def test_recall_at_k_partial():
    # relevant = {a, d}; top-2 = [a, b] -> 1 of 2 found -> 0.5
    assert recall_at_k(["a", "b", "c", "d"], {"a", "d"}, 2) == pytest.approx(0.5)


def test_recall_at_k_k_larger_than_list():
    # k=10 but only 3 results; both relevant present -> full recall
    assert recall_at_k(["a", "b", "c"], {"a", "c"}, 10) == pytest.approx(1.0)


def test_recall_at_k_no_relevant_present():
    assert recall_at_k(["x", "y", "z"], {"a", "b"}, 3) == pytest.approx(0.0)


def test_recall_at_k_k_equals_1():
    # only the top-1 counts
    assert recall_at_k(["a", "b"], {"a", "b"}, 1) == pytest.approx(0.5)
    assert recall_at_k(["x", "a"], {"a"}, 1) == pytest.approx(0.0)


def test_recall_at_k_empty_relevant_set_is_zero_not_error():
    # guard against divide-by-zero; empty relevant set -> 0.0
    assert recall_at_k(["a", "b"], set(), 3) == pytest.approx(0.0)


# --------------------------------------------------------------------------
# aggregators: mean over queries -> MRR and mean recall@k
# --------------------------------------------------------------------------

def _pairs():
    # (ranked_ids, relevant_set) per query
    return [
        (["a", "b", "c"], {"a"}),        # RR 1.0 ; recall@1 1.0
        (["x", "y", "a"], {"a"}),        # RR 1/3 ; recall@1 0.0
        (["x", "y", "z"], {"a"}),        # RR 0.0 ; recall@1 0.0
    ]


def test_aggregate_mrr_mean_over_queries():
    expected = (1.0 + (1.0 / 3.0) + 0.0) / 3.0
    assert aggregate_mrr(_pairs()) == pytest.approx(expected)


def test_aggregate_recall_at_k_mean_over_queries():
    # recall@1: 1.0, 0.0, 0.0 -> mean 1/3
    assert aggregate_recall_at_k(_pairs(), 1) == pytest.approx(1.0 / 3.0)


def test_aggregate_mrr_empty_is_zero():
    assert aggregate_mrr([]) == pytest.approx(0.0)


def test_aggregate_metrics_returns_mrr_and_all_ks():
    m = aggregate_metrics(_pairs(), ks=(1, 3, 5, 10))
    assert m["mrr"] == pytest.approx((1.0 + 1.0 / 3.0 + 0.0) / 3.0)
    assert m["recall@1"] == pytest.approx(1.0 / 3.0)
    # every query finds its single relevant within top-3
    assert m["recall@3"] == pytest.approx((1.0 + 1.0 + 0.0) / 3.0)
    assert set(m.keys()) == {"mrr", "recall@1", "recall@3", "recall@5", "recall@10"}


# --------------------------------------------------------------------------
# build_search_request — HARD REQUIREMENT: rerank must default to False so the
# ablation arms are not contaminated by confidence/recency reranking + dedup.
# --------------------------------------------------------------------------

def test_build_search_request_defaults_rerank_false():
    payload = build_search_request("hello world")
    assert payload["rerank"] is False


def test_build_search_request_all_modes_default_rerank_false():
    for mode in ("hybrid", "vector", "fulltext"):
        assert build_search_request("q", mode=mode)["rerank"] is False


def test_build_search_request_propagates_fields():
    payload = build_search_request("find me", mode="vector", limit=5)
    assert payload["query"] == "find me"
    assert payload["mode"] == "vector"
    assert payload["limit"] == 5


def test_build_search_request_rejects_unknown_mode():
    with pytest.raises(ValueError):
        build_search_request("q", mode="bm25")


# --------------------------------------------------------------------------
# build_search_request tag scoping — Fix 1: every ablation search must be
# scoped to THIS run's seeded corpus via a per-run tag. When tag is given it
# must appear in the payload; when omitted the key must NOT be present (the
# API's `$6::text IS NULL` gate depends on the field being absent/null).
# --------------------------------------------------------------------------

def test_build_search_request_includes_tag_when_given():
    payload = build_search_request("q", tag="eval-run-x")
    assert payload["tag"] == "eval-run-x"


def test_build_search_request_omits_tag_key_by_default():
    payload = build_search_request("q")
    assert "tag" not in payload


def test_build_search_request_omits_tag_key_when_none_explicit():
    payload = build_search_request("q", tag=None)
    assert "tag" not in payload


# --------------------------------------------------------------------------
# _extract_total — Fix 2: embed-readiness must fail fast on an unexpected
# response shape rather than returning None and spinning to the full timeout.
# --------------------------------------------------------------------------

def test_extract_total_returns_int():
    assert _extract_total({"total": 5}) == 5


def test_extract_total_missing_field_raises_naming_keys():
    with pytest.raises(RuntimeError) as exc:
        _extract_total({"items": []})
    # error must name the missing field and the keys actually present
    assert "total" in str(exc.value)
    assert "items" in str(exc.value)


def test_extract_total_non_int_raises():
    with pytest.raises(RuntimeError):
        _extract_total({"total": "not-a-number"})


# --------------------------------------------------------------------------
# format_table — Fix 4: pure characterization test of the results table.
# --------------------------------------------------------------------------

def _table_results():
    def metrics(mrr, r1, r3, r5, r10):
        return {"mrr": mrr, "recall@1": r1, "recall@3": r3,
                "recall@5": r5, "recall@10": r10}
    return {
        "hybrid": metrics(0.983, 0.9, 0.95, 0.97, 1.0),
        "vector": metrics(0.812, 0.7, 0.8, 0.85, 0.9),
        "fulltext": metrics(0.654, 0.5, 0.6, 0.7, 0.75),
    }


def test_format_table_structure_and_values():
    out = format_table(_table_results(), ks=(1, 3, 5, 10))
    lines = out.splitlines()
    # header line names the mode column and MRR
    assert "mode" in lines[0]
    assert "MRR" in lines[0]
    # separator line of dashes directly under the header
    assert set(lines[1].replace(" ", "")) == {"-"}
    # exactly one row per mode
    assert any("hybrid" in ln for ln in lines)
    assert any("vector" in ln for ln in lines)
    assert any("fulltext" in ln for ln in lines)
    mode_rows = [ln for ln in lines if any(
        m in ln for m in ("hybrid", "vector", "fulltext"))]
    assert len(mode_rows) == 3
    # a metric value is rendered to 3 decimals
    assert "0.983" in out
