"""Bounded semantic matching prototype and one-hop comparison harness (#39).

Anchors candidate pairs in scoped hybrid search hits and eligible graph
neighbors, verifies paths with the existing bounded `witness` (`g2/1`)
operation, and compares against one-hop `traverse` expansion before exposing
any new public search mode.
"""

from __future__ import annotations

from typing import Any

from rust_test_client import RustAdapter

DEFAULT_WORK_BUDGET = 100_000
DEFAULT_BYTES_BUDGET = 262_144


def _hybrid_anchors(
    adapter: RustAdapter,
    corpus: str,
    text: str,
    vector: list[float],
    *,
    candidates: int = 12,
    limit: int = 4,
) -> tuple[list[dict[str, Any]], float]:
    res = adapter.call(
        {
            "op": "search",
            "corpus": corpus,
            "args": {
                "mode": "hybrid",
                "text": text,
                "vector": vector,
                "candidates": candidates,
                "limit": limit,
            },
        }
    )
    if not res.get("ok"):
        raise RuntimeError(f"hybrid anchor search failed: {res}")
    return res["rows"], float(res["elapsed_ms"])


def _ordered_candidate_pairs(
    left_rows: list[dict[str, Any]],
    right_rows: list[dict[str, Any]],
    max_pairs: int,
) -> list[tuple[int, int, float]]:
    scored: list[tuple[float, int, int]] = []
    seen: set[tuple[int, int]] = set()
    for lrow in left_rows:
        lid, lscore = int(lrow["id"]), float(lrow["score"])
        for rrow in right_rows:
            rid, rscore = int(rrow["id"]), float(rrow["score"])
            if lid == rid or (lid, rid) in seen:
                continue
            seen.add((lid, rid))
            scored.append((lscore + rscore, lid, rid))
    scored.sort(key=lambda item: (-item[0], item[1], item[2]))
    return [(src, dst, score) for score, src, dst in scored[:max_pairs]]


def one_hop_expand(
    adapter: RustAdapter,
    corpus: str,
    *,
    text: str,
    vector: list[float],
    anchor_k: int = 4,
    expand_limit: int = 16,
) -> dict[str, Any]:
    """Baseline: scoped hybrid anchors followed by one-hop `traverse` expansion."""
    rows, search_ms = _hybrid_anchors(adapter, corpus, text, vector, limit=anchor_k)
    seed_ids = [int(r["id"]) for r in rows]
    if not seed_ids:
        return {
            "mode": "one_hop",
            "seed_ids": [],
            "node_ids": [],
            "neighbor_ids": [],
            "elapsed_ms": search_ms,
        }
    trav = adapter.call(
        {
            "op": "traverse",
            "corpus": corpus,
            "args": {"ids": seed_ids, "depth": 1, "limit": expand_limit},
        }
    )
    if not trav.get("ok"):
        raise RuntimeError(f"one-hop traverse failed: {trav}")
    node_ids = [int(r["id"]) for r in trav["rows"]]
    neighbors = [int(r["id"]) for r in trav["rows"] if int(r["depth"]) == 1]
    return {
        "mode": "one_hop",
        "seed_ids": seed_ids,
        "node_ids": node_ids,
        "neighbor_ids": neighbors,
        "elapsed_ms": search_ms + float(trav["elapsed_ms"]),
    }


def bounded_semantic_match(
    adapter: RustAdapter,
    corpus: str,
    *,
    node_type: str,
    edge_type: str,
    left_text: str,
    left_vector: list[float],
    right_text: str | None = None,
    right_vector: list[float] | None = None,
    anchor_k: int = 4,
    max_pairs: int = 6,
    max_matches: int = 2,
    max_hops: int | None = 4,
    work_budget: int = DEFAULT_WORK_BUDGET,
    bytes_budget: int = DEFAULT_BYTES_BUDGET,
) -> dict[str, Any]:
    """Anchor candidate pairs in scoped hybrid hits and verify paths via `witness`."""
    left_rows, left_ms = _hybrid_anchors(adapter, corpus, left_text, left_vector, limit=anchor_k)
    total_ms = left_ms
    if right_text is not None and right_vector is not None:
        right_rows, right_ms = _hybrid_anchors(
            adapter, corpus, right_text, right_vector, limit=anchor_k
        )
        total_ms += right_ms
    else:
        right_rows = left_rows

    pairs = _ordered_candidate_pairs(left_rows, right_rows, max_pairs=max_pairs)
    matches: list[dict[str, Any]] = []
    witness_calls = 0
    witness_ms = 0.0

    for src, dst, pair_score in pairs:
        if len(matches) >= max_matches:
            break
        witness_calls += 1
        wit = adapter.call(
            {
                "op": "witness",
                "corpus": corpus,
                "args": {
                    "version": "g2/1",
                    "node_type": node_type,
                    "edge_type": edge_type,
                    "direction": "out",
                    "source": src,
                    "target": dst,
                    "work": work_budget,
                    "bytes": bytes_budget,
                },
            }
        )
        if not wit.get("ok"):
            raise RuntimeError(f"witness failed for ({src}, {dst}): {wit}")
        witness_ms += float(wit["elapsed_ms"])
        path = wit.get("path", [])
        hops = len(path) - 1
        if len(path) >= 2 and (max_hops is None or hops <= max_hops):
            matches.append(
                {
                    "source": src,
                    "target": dst,
                    "anchor_score": pair_score,
                    "hops": hops,
                    "nodes": [int(step[0]) for step in path],
                    "edge_ids": [int(step[1]) for step in path[1:]],
                }
            )

    # Preserve unique witness path nodes in match order.
    node_ids: list[int] = []
    seen_nodes: set[int] = set()
    for m in matches:
        for nid in m["nodes"]:
            if nid not in seen_nodes:
                seen_nodes.add(nid)
                node_ids.append(nid)

    return {
        "mode": "bounded_semantic_match",
        "left_anchor_ids": [int(r["id"]) for r in left_rows],
        "right_anchor_ids": [int(r["id"]) for r in right_rows],
        "pairs_considered": len(pairs),
        "witness_calls": witness_calls,
        "matches": matches,
        "node_ids": node_ids,
        "witness_ms": witness_ms,
        "elapsed_ms": total_ms + witness_ms,
    }


def score_relationship_result(
    node_ids: list[int],
    expected_path: list[int] | None,
) -> dict[str, Any]:
    """Score retrieved node set against an expected directed path (or None for negative)."""
    retrieved = set(node_ids)
    if expected_path is None:
        return {
            "expected_connected": False,
            "exact_path_covered": len(node_ids) == 0,
            "target_found": False,
            "noise_nodes": len(node_ids),
            "precision": 1.0 if not node_ids else 0.0,
        }
    expected = set(expected_path)
    hits = len(retrieved & expected)
    return {
        "expected_connected": True,
        "exact_path_covered": expected.issubset(retrieved),
        "target_found": expected_path[-1] in retrieved,
        "noise_nodes": len(retrieved - expected),
        "precision": round(hits / len(retrieved), 4) if retrieved else 0.0,
    }
