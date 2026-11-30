"""Search receipt replay harness and offline selective-reranking calibration (#39).

Drives the public sqlite-vec-search-lab JSONL CLI and records per-query receipts:
- candidate counts by stage (keyword, vector, union, shortlist, reranked, edges, packed)
- RRF score margins and MiniLM scores / rank agreement
- revision_repair evidence decisions, token costs, supplemental reads, hashing/encode counts
- separate startup vs. warm timings for retrieval, packing, reranking, and generation

Use `calibrate_rerank_gate` on collected warm receipts to evaluate RRF-margin
skip thresholds offline before enabling any live selective-rerank gate.
"""

from __future__ import annotations

import argparse
from contextlib import closing
import json
from pathlib import Path
import time
from typing import Any, Callable

from rust_test_client import RustAdapter


def _percentile(values: list[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    idx = min(len(ordered) - 1, int(pct * len(ordered)))
    return ordered[idx]


def _rrf_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
    scores = [float(r["score"]) for r in rows]
    top1 = scores[0] if len(scores) >= 1 else None
    top2 = scores[1] if len(scores) >= 2 else None
    top4 = scores[3] if len(scores) >= 4 else (scores[-1] if scores else None)
    return {
        "top1": top1,
        "top2": top2,
        "margin_1_2": (top1 - top2) if (top1 is not None and top2 is not None) else None,
        "margin_1_4": (top1 - top4) if (top1 is not None and top4 is not None) else None,
        "top_ids": [r["id"] for r in rows[:4]],
        "scores": [{"id": r["id"], "score": float(r["score"])} for r in rows],
    }


def _minilm_summary(rows: list[dict[str, Any]], rrf_top_ids: list[int]) -> dict[str, Any]:
    scores = [float(r["score"]) for r in rows]
    top1 = scores[0] if len(scores) >= 1 else None
    top2 = scores[1] if len(scores) >= 2 else None
    top_ids = [r["id"] for r in rows[:4]]
    return {
        "top1": top1,
        "top2": top2,
        "margin_1_2": (top1 - top2) if (top1 is not None and top2 is not None) else None,
        "top_ids": top_ids,
        "agrees_top1": bool(top_ids and rrf_top_ids and top_ids[0] == rrf_top_ids[0]),
        "top4_overlap": len(set(top_ids) & set(rrf_top_ids)),
        "scores": [
            {
                "id": r["id"],
                "score": float(r["score"]),
                "rrf_score": float(r["rrf_score"]),
            }
            for r in rows
        ],
    }


def _run_cascade_stage(
    adapter: RustAdapter,
    corpus: str,
    base_args: dict[str, Any],
    q: dict[str, Any],
    retrieval_ms: float,
    rrf_top_ids: list[int],
    candidates: dict[str, Any],
    timings: dict[str, float | None],
) -> dict[str, Any]:
    casc_args = {
        **base_args,
        "preset": "cascade15",
        "rerank_query": q.get("rerank_query", q["text"]),
        "candidates": 25,
        "limit": 15,
    }
    casc_res = adapter.call({"op": "search", "corpus": corpus, "args": casc_args})
    if not casc_res.get("ok"):
        raise RuntimeError(f"cascade15 failed for {q['id']}: {casc_res}")
    cascade_total_ms = float(casc_res["elapsed_ms"])
    timings["reranking_ms"] = max(0.0, cascade_total_ms - retrieval_ms)
    timings["cascade_total_ms"] = cascade_total_ms
    candidates["shortlist_count"] = casc_res.get("shortlist_count")
    candidates["reranked_count"] = casc_res.get("reranked_count")
    return _minilm_summary(casc_res["rows"], rrf_top_ids)


def _run_repair_stage(
    adapter: RustAdapter,
    corpus: str,
    base_args: dict[str, Any],
    q: dict[str, Any],
    retrieval_ms: float,
    candidates: dict[str, Any],
    timings: dict[str, float | None],
    tokens: dict[str, int | None],
) -> tuple[dict[str, Any], str | None]:
    rep_args: dict[str, Any] = {
        **base_args,
        "preset": "revision_repair",
        "revision_intent": q.get("revision_intent", "current"),
    }
    if "evictable_span_ids" in q:
        rep_args["evictable_span_ids"] = q["evictable_span_ids"]
    rep_res = adapter.call({"op": "search", "corpus": corpus, "args": rep_args})
    if not rep_res.get("ok"):
        raise RuntimeError(f"revision_repair failed for {q['id']}: {rep_res}")
    repair_total_ms = float(rep_res["elapsed_ms"])
    timings["packing_ms"] = max(0.0, repair_total_ms - retrieval_ms)
    timings["revision_repair_total_ms"] = repair_total_ms
    candidates["edge_hit_count"] = len(rep_res.get("edge_hit_ids", []))
    candidates["packed_spans"] = rep_res.get("returned", 0)
    tokens["packet_tokens"] = rep_res.get("packet_tokens")
    rr = rep_res["revision_repair"]
    evidence = {
        "intent": rr.get("intent"),
        "action": rr.get("action"),
        "claim_id": rr.get("claim_id"),
        "approved_form": rr.get("approved_form"),
        "old_form": rr.get("old_form"),
        "budget_outcome": rr.get("budget_outcome"),
        "evicted_span_ids": rr.get("evicted_span_ids"),
        "supplemental_fetch": bool(rr.get("supplemental_fetch", False)),
        "bytes_hashed": rr.get("bytes_hashed"),
        "packet_encodes": rr.get("packet_encodes"),
    }
    return evidence, rep_res.get("packet")


def _execute_query(
    adapter: RustAdapter,
    corpus: str,
    q: dict[str, Any],
    boot_kind: str,
    use_cascade: bool,
    use_repair: bool,
    reader_fn: Callable[[str, str], tuple[str, dict[str, int] | None]] | None,
) -> dict[str, Any]:
    base_args: dict[str, Any] = {"text": q["text"]}
    if "vector" in q:
        base_args["vector"] = q["vector"]
    else:
        base_args["embedding_id"] = q["embedding_id"]

    rrf_args = {
        **base_args,
        "preset": "rrf",
        "candidates": 25 if use_cascade else 12,
        "limit": 15 if use_cascade else 4,
    }
    rrf_res = adapter.call({"op": "search", "corpus": corpus, "args": rrf_args})
    if not rrf_res.get("ok"):
        raise RuntimeError(f"rrf search failed for {q['id']}: {rrf_res}")
    retrieval_ms = float(rrf_res["elapsed_ms"])
    branches = rrf_res.get("branches", {})
    rrf_info = _rrf_summary(rrf_res["rows"])

    candidates: dict[str, Any] = {
        "keyword_returned": branches.get("keyword", {}).get("returned", 0),
        "vector_returned": branches.get("vector", {}).get("returned", 0),
        "candidate_union": rrf_res.get("candidate_union", len(rrf_res["rows"])),
    }
    timings: dict[str, float | None] = {
        "retrieval_ms": retrieval_ms,
        "packing_ms": None,
        "reranking_ms": None,
        "generation_ms": None,
    }
    tokens: dict[str, int | None] = {
        "packet_tokens": None,
        "prompt_tokens": None,
        "completion_tokens": None,
    }

    minilm_info = (
        _run_cascade_stage(
            adapter, corpus, base_args, q, retrieval_ms, rrf_info["top_ids"], candidates, timings
        )
        if use_cascade
        else None
    )
    evidence_info, packet = (
        _run_repair_stage(adapter, corpus, base_args, q, retrieval_ms, candidates, timings, tokens)
        if use_repair
        else (None, None)
    )

    answer = None
    if reader_fn is not None and packet is not None:
        t_gen = time.perf_counter()
        answer, usage = reader_fn(q.get("question", q["text"]), packet)
        timings["generation_ms"] = (time.perf_counter() - t_gen) * 1000.0
        if usage:
            tokens["prompt_tokens"] = usage.get("prompt_tokens")
            tokens["completion_tokens"] = usage.get("completion_tokens")

    return {
        "query_id": q["id"],
        "boot_kind": boot_kind,
        "candidates": candidates,
        "rrf": rrf_info,
        "minilm": minilm_info,
        "evidence": evidence_info,
        "tokens": tokens,
        "timings_ms": timings,
        "answer": answer,
    }


def _summarize_receipts(
    adapter_startup_ms: float,
    cold_receipts: list[dict[str, Any]],
    warm_receipts: list[dict[str, Any]],
    use_cascade: bool,
) -> dict[str, Any]:
    def collect(key: str) -> list[float]:
        return [r["timings_ms"][key] for r in warm_receipts if r["timings_ms"][key] is not None]

    reranker_cold_ms = (
        cold_receipts[0]["timings_ms"]["reranking_ms"]
        if cold_receipts and cold_receipts[0]["timings_ms"]["reranking_ms"] is not None
        else None
    )
    return {
        "boot": {
            "adapter_startup_ms": round(adapter_startup_ms, 3),
            "reranker_cold_ms": round(reranker_cold_ms, 3) if reranker_cold_ms is not None else None,
        },
        "warm_p95_ms": {
            "retrieval_ms": _percentile(collect("retrieval_ms"), 0.95),
            "packing_ms": _percentile(collect("packing_ms"), 0.95),
            "reranking_ms": _percentile(collect("reranking_ms"), 0.95),
            "generation_ms": _percentile(collect("generation_ms"), 0.95),
        },
        "supplemental_fetches": sum(
            1 for r in warm_receipts if (r["evidence"] or {}).get("supplemental_fetch")
        ),
        "calibration": calibrate_rerank_gate(warm_receipts) if use_cascade else [],
    }


def run_receipt_replay(
    config_path: Path,
    corpus: str,
    queries: list[dict[str, Any]],
    *,
    run_cascade: bool = False,
    run_revision_repair: bool = False,
    reader_fn: Callable[[str, str], tuple[str, dict[str, int] | None]] | None = None,
    warmup_queries: int = 1,
) -> dict[str, Any]:
    """Replay queries through the public JSONL CLI and emit structured search receipts."""
    t_boot = time.perf_counter()
    with closing(RustAdapter(config_path)) as adapter:
        desc = adapter.call({"op": "describe", "corpus": corpus})
        adapter_startup_ms = (time.perf_counter() - t_boot) * 1000.0
        if not desc.get("ok"):
            raise RuntimeError(f"describe failed: {desc}")

        presets = set(desc.get("search_presets", ["rrf"]))
        use_cascade = run_cascade and ("cascade15" in presets)
        use_repair = run_revision_repair and ("revision_repair" in presets)

        cold_receipts = [
            _execute_query(adapter, corpus, q, "cold", use_cascade, use_repair, reader_fn)
            for q in queries[:warmup_queries]
        ]
        warm_receipts = [
            _execute_query(adapter, corpus, q, "warm", use_cascade, use_repair, reader_fn)
            for q in queries
        ]

    return {
        "corpus": corpus,
        "presets_run": {
            "rrf": True,
            "cascade15": use_cascade,
            "revision_repair": use_repair,
        },
        "summary": _summarize_receipts(adapter_startup_ms, cold_receipts, warm_receipts, use_cascade),
        "cold_receipts": cold_receipts,
        "warm_receipts": warm_receipts,
    }


def calibrate_rerank_gate(
    receipts: list[dict[str, Any]],
    thresholds: list[float] | None = None,
) -> list[dict[str, Any]]:
    """Offline sweep of RRF top-1/top-2 margin thresholds for selective reranking.

    Rule under evaluation: skip MiniLM reranking when `rrf.margin_1_2 >= threshold`.
    """
    eligible = [r for r in receipts if r.get("minilm") is not None]
    if not eligible:
        return []
    if thresholds is None:
        observed = sorted(
            {
                round(r["rrf"]["margin_1_2"], 6)
                for r in eligible
                if r["rrf"]["margin_1_2"] is not None
            }
        )
        thresholds = sorted({0.0, 0.001, 0.002, 0.004, 0.008, 0.016, *observed})

    table = []
    for tau in thresholds:
        skipped = 0
        top1_matches = 0
        top4_overlaps = []
        latencies = []
        for r in eligible:
            margin = r["rrf"]["margin_1_2"]
            skip = margin is not None and margin >= tau
            if skip:
                skipped += 1
                top1_matches += int(r["minilm"]["agrees_top1"])
                top4_overlaps.append(r["minilm"]["top4_overlap"] / max(1, len(r["minilm"]["top_ids"])))
                latencies.append(r["timings_ms"]["retrieval_ms"])
            else:
                top1_matches += 1
                top4_overlaps.append(1.0)
                latencies.append(
                    r["timings_ms"]["retrieval_ms"] + (r["timings_ms"]["reranking_ms"] or 0.0)
                )
        n = len(eligible)
        table.append(
            {
                "rrf_margin_threshold": tau,
                "total_queries": n,
                "skipped_count": skipped,
                "skip_rate": round(skipped / n, 4),
                "rerank_calls": n - skipped,
                "top1_agreement_rate": round(top1_matches / n, 4),
                "avg_top4_recall_vs_minilm": round(sum(top4_overlaps) / n, 4),
                "estimated_warm_p95_ms": round(_percentile(latencies, 0.95) or 0.0, 3),
            }
        )
    return table


def main() -> None:
    parser = argparse.ArgumentParser(description="Emit search receipts from a JSONL query replay.")
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--corpus", default="demo")
    parser.add_argument("--queries", type=Path, required=True, help="JSON file containing a list of query dicts")
    parser.add_argument("--cascade", action="store_true")
    parser.add_argument("--revision-repair", action="store_true")
    parser.add_argument("--output", type=Path, help="Optional JSON output path")
    args = parser.parse_args()

    queries = json.loads(args.queries.read_text())
    report = run_receipt_replay(
        args.config,
        args.corpus,
        queries,
        run_cascade=args.cascade,
        run_revision_repair=args.revision_repair,
    )
    rendered = json.dumps(report, indent=2)
    if args.output:
        args.output.write_text(rendered + "\n")
    else:
        print(rendered)


if __name__ == "__main__":
    main()
