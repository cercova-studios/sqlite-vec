"""Verify bounded semantic matching against one-hop expansion on graph fixtures."""

from contextlib import closing
import json
from pathlib import Path
import sqlite3

import pytest

from fixture import create
from rust_test_client import RustAdapter
from semantic_match import (
    bounded_semantic_match,
    one_hop_expand,
    score_relationship_result,
)

ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture
def graph_corpus(tmp_path):
    ext = ROOT / "dist/vec0.dylib"
    if not ext.exists():
        ext = ROOT / "dist/vec0.so"
    cfg_path = create(tmp_path, ext)
    cfg = json.loads(cfg_path.read_text())
    cfg["corpora"]["demo"]["graph"] = {
        "node_type": "Component",
        "edge_type": "DEPENDS_ON",
        "edge_id": "id",
    }
    cfg["corpora"]["demo"]["edges"] = "id_edges"
    cfg_path.write_text(json.dumps(cfg))

    with closing(sqlite3.connect(cfg["database"])) as db:
        db.enable_load_extension(True)
        db.load_extension(str(ext))
        db.enable_load_extension(False)
        db.executescript(
            """
            delete from documents;
            delete from vectors;
            delete from lexical;
            create table id_edges(id integer primary key, src integer, dst integer);
            """
        )
        # Graph:
        # 1 (planner) -> 2 (region) -> 3 (executor) -> 4 (kernel)
        # 1 (planner) -> 5 (noise_a), 1 -> 6 (noise_b)
        # 7 (isolated) (no path to 4)
        docs = [
            (1, "planner derive rules", [1.0, 0.0]),
            (2, "region scheduler", [0.7, 0.3]),
            (3, "executor pipeline", [0.3, 0.7]),
            (4, "kernel flash attention", [0.0, 1.0]),
            (5, "telemetry metrics log", [0.9, 0.1]),
            (6, "cli flag parser", [0.85, 0.15]),
            (7, "isolated backup tool", [-1.0, 0.0]),
        ]
        for nid, body, vec in docs:
            db.execute(
                "insert into documents values (?,?,'ours',0,null,null,?,?,0,0)",
                (nid, f"doc:{nid}", f"src:{nid}", body),
            )
            db.execute(
                "insert into vectors(rowid,embedding) values (?,?)",
                (nid, json.dumps(vec)),
            )
            db.execute("insert into lexical(rowid,body) values (?,?)", (nid, body))
        edges = [
            (10, 1, 2),
            (11, 2, 3),
            (12, 3, 4),
            (13, 1, 5),
            (14, 1, 6),
        ]
        db.executemany("insert into id_edges values (?,?,?)", edges)
        db.commit()
    return cfg_path


def test_bounded_semantic_match_recovers_multihop_and_drops_fanout_noise(graph_corpus):
    with closing(RustAdapter(graph_corpus)) as adapter:
        # Multi-hop query: planner (1) -> kernel (4), true path [1, 2, 3, 4].
        one_hop = one_hop_expand(
            adapter, "demo", text="planner", vector=[1.0, 0.0], anchor_k=1
        )
        matched = bounded_semantic_match(
            adapter,
            "demo",
            node_type="Component",
            edge_type="DEPENDS_ON",
            left_text="planner",
            left_vector=[1.0, 0.0],
            right_text="kernel",
            right_vector=[0.0, 1.0],
            anchor_k=2,
            max_pairs=4,
            max_matches=1,
        )

    assert one_hop["node_ids"] == [1, 2, 5, 6]
    assert score_relationship_result(one_hop["node_ids"], [1, 2, 3, 4])["target_found"] is False

    assert len(matched["matches"]) == 1
    assert matched["matches"][0]["nodes"] == [1, 2, 3, 4]
    assert matched["matches"][0]["edge_ids"] == [10, 11, 12]
    assert matched["matches"][0]["hops"] == 3
    m_score = score_relationship_result(matched["node_ids"], [1, 2, 3, 4])
    assert m_score["exact_path_covered"] is True
    assert m_score["noise_nodes"] == 0
    assert m_score["precision"] == 1.0


def test_bounded_semantic_match_abstains_on_unconnected_pair(graph_corpus):
    with closing(RustAdapter(graph_corpus)) as adapter:
        matched = bounded_semantic_match(
            adapter,
            "demo",
            node_type="Component",
            edge_type="DEPENDS_ON",
            left_text="isolated",
            left_vector=[-1.0, 0.0],
            right_text="kernel",
            right_vector=[0.0, 1.0],
            anchor_k=1,
            max_pairs=2,
            max_matches=1,
        )
    assert matched["matches"] == []
    assert matched["node_ids"] == []
    assert matched["witness_calls"] == 1
    assert score_relationship_result(matched["node_ids"], None)["exact_path_covered"] is True


def test_bounded_semantic_match_enforces_max_hops(graph_corpus):
    with closing(RustAdapter(graph_corpus)) as adapter:
        # True path planner (1) -> kernel (4) is 3 hops; max_hops=2 rejects it.
        rejected = bounded_semantic_match(
            adapter,
            "demo",
            node_type="Component",
            edge_type="DEPENDS_ON",
            left_text="planner",
            left_vector=[1.0, 0.0],
            right_text="kernel",
            right_vector=[0.0, 1.0],
            anchor_k=1,
            max_pairs=1,
            max_matches=1,
            max_hops=2,
        )
    assert rejected["matches"] == []
    assert rejected["node_ids"] == []
    assert rejected["witness_calls"] == 1
