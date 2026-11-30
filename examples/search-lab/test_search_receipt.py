"""Verify search receipt replay harness and offline selective-rerank calibration."""

import json
import sqlite3
import sys

from search_receipt import calibrate_rerank_gate, run_receipt_replay
from test_revision_repair import APPROVED, OLD, QUERY, revision_index


def test_receipt_replay_records_all_stages_and_timings(revision_index, tmp_path):
    config_path, db, _ = revision_index
    # Add title column and a lightweight persistent cascade helper to exercise all 4 stages.
    helper = tmp_path / "stub_cascade.py"
    helper.write_text(
        """
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    cands = req["candidates"][:15]
    # Reverse order for "flip" queries, preserve order otherwise.
    flip = "flip" in req["query"]
    out = [
        {"id": item["id"], "score": float(i if flip else len(cands) - i)}
        for i, item in enumerate(cands)
    ]
    print(json.dumps(out), flush=True)
"""
    )
    with db:
        db.execute("ALTER TABLE documents ADD COLUMN title TEXT")
        db.execute("UPDATE documents SET title = 'doc title'")
    cfg = json.loads(config_path.read_text())
    cfg["corpora"]["demo"]["cascade"] = {
        "title_column": "title",
        "command": [sys.executable, str(helper)],
        "persistent": True,
    }
    config_path.write_text(json.dumps(cfg))

    def stub_reader(question: str, packet: str):
        return (
            APPROVED if APPROVED in packet else OLD,
            {"prompt_tokens": len(packet.split()) + len(question.split()), "completion_tokens": 3},
        )

    queries = [
        {
            "id": "q1_repair",
            "text": QUERY,
            "rerank_query": "keep order",
            "vector": [0, 0],
            "revision_intent": "current",
            "question": "What is the native build command?",
        },
        {
            "id": "q2_noop_flip",
            "text": "unrelated query",
            "rerank_query": "flip order",
            "vector": [0, 0],
            "revision_intent": "current",
            "question": "Unrelated question?",
        },
    ]
    report = run_receipt_replay(
        config_path,
        "demo",
        queries,
        run_cascade=True,
        run_revision_repair=True,
        reader_fn=stub_reader,
        warmup_queries=1,
    )

    assert report["presets_run"] == {"rrf": True, "cascade15": True, "revision_repair": True}
    boot = report["summary"]["boot"]
    assert boot["adapter_startup_ms"] > 0.0
    assert boot["reranker_cold_ms"] is not None and boot["reranker_cold_ms"] >= 0.0
    assert len(report["cold_receipts"]) == 1
    assert report["cold_receipts"][0]["boot_kind"] == "cold"
    assert len(report["warm_receipts"]) == 2
    assert all(r["boot_kind"] == "warm" for r in report["warm_receipts"])

    r1, r2 = report["warm_receipts"]
    # Stage candidate counts
    assert r1["candidates"]["vector_returned"] >= 4
    assert r1["candidates"]["candidate_union"] >= 4
    assert r1["candidates"]["shortlist_count"] >= 4
    assert r1["candidates"]["reranked_count"] >= 4
    assert r1["candidates"]["edge_hit_count"] == 6
    assert r1["candidates"]["packed_spans"] == 4

    # RRF margins & MiniLM agreement
    assert r1["rrf"]["top1"] is not None and r1["rrf"]["margin_1_2"] is not None
    assert r1["minilm"]["agrees_top1"] is True
    assert r2["minilm"]["agrees_top1"] is False

    # Evidence decisions & token costs
    assert r1["evidence"]["action"] == "replaced"
    assert r1["evidence"]["supplemental_fetch"] is True
    assert r1["evidence"]["bytes_hashed"] > 0
    assert r1["evidence"]["packet_encodes"] >= 1
    assert r2["evidence"]["action"] == "unchanged"
    assert r2["evidence"]["supplemental_fetch"] is False
    assert report["summary"]["supplemental_fetches"] == 1

    assert r1["tokens"]["packet_tokens"] <= 128
    assert r1["tokens"]["prompt_tokens"] > 0
    assert r1["tokens"]["completion_tokens"] == 3

    # Separate stage timings
    for r in (r1, r2):
        t = r["timings_ms"]
        assert t["retrieval_ms"] >= 0.0
        assert t["packing_ms"] >= 0.0
        assert t["reranking_ms"] >= 0.0
        assert t["generation_ms"] >= 0.0

    # Offline calibration table generated
    cal = report["summary"]["calibration"]
    assert len(cal) >= 2
    assert all("rrf_margin_threshold" in row and "skip_rate" in row for row in cal)


def test_calibrate_rerank_gate_monotonic_tradeoff():
    receipts = [
        {
            "rrf": {"margin_1_2": 0.010},
            "minilm": {"agrees_top1": True, "top4_overlap": 4, "top_ids": [1, 2, 3, 4]},
            "timings_ms": {"retrieval_ms": 0.3, "reranking_ms": 12.0},
        },
        {
            "rrf": {"margin_1_2": 0.001},
            "minilm": {"agrees_top1": False, "top4_overlap": 2, "top_ids": [5, 2, 3, 6]},
            "timings_ms": {"retrieval_ms": 0.3, "reranking_ms": 12.0},
        },
    ]
    table = calibrate_rerank_gate(receipts, thresholds=[0.0, 0.005, 0.020])
    # tau=0.0 skips both -> top1 agreement 0.5, warm p95 = 0.3ms
    assert table[0]["skipped_count"] == 2
    assert table[0]["top1_agreement_rate"] == 0.5
    assert table[0]["estimated_warm_p95_ms"] == 0.3
    # tau=0.005 skips only high-margin query -> 100% top1 agreement, 50% rerank calls saved
    assert table[1]["skipped_count"] == 1
    assert table[1]["rerank_calls"] == 1
    assert table[1]["top1_agreement_rate"] == 1.0
    assert table[1]["avg_top4_recall_vs_minilm"] == 1.0
    # tau=0.020 skips neither -> always-on reranking
    assert table[2]["skipped_count"] == 0
    assert table[2]["rerank_calls"] == 2
    assert table[2]["top1_agreement_rate"] == 1.0
