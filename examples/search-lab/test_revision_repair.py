"""Verify #39 revision evidence contract and CLI/MCP parity through public transports."""

import asyncio
from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from fixture import create
from rust_test_client import RustAdapter, command

ROOT = Path(__file__).resolve().parents[2]
QUERY = "native build command needle"
OLD = "needle make loadable"
APPROVED = "needle just loadable"
CURRENT_ARGS = {
    "text": QUERY,
    "vector": [0, 0],
    "preset": "revision_repair",
    "revision_intent": "current",
}
COMPARE_ARGS = {
    "text": QUERY,
    "vector": [0, 0],
    "preset": "revision_repair",
    "revision_intent": "compare",
}


def anchor_for(file_tuple, quote):
    _, name, revision, raw = file_tuple
    start = raw.index(quote.encode())
    return dict(
        repository="fixture",
        path=name,
        revision=revision,
        file_sha256=hashlib.sha256(raw).hexdigest(),
        byte_start=start,
        byte_end=start + len(quote),
    )


@pytest.fixture
def revision_index(tmp_path):
    extension = ROOT / "dist/vec0.dylib"
    if not extension.exists():
        extension = ROOT / "dist/vec0.so"
    path = create(tmp_path, extension)
    cfg = json.loads(path.read_text())
    cfg["corpora"]["demo"].update(
        source_spans={"repository": "fixture", "files": "source_files"},
        revision_repair={
            "edge_corpus": "relations",
            "claims": "claims.json",
            "tokenizer": "tokenizer.json",
        },
    )
    cfg["corpora"]["relations"] = dict(
        documents="relation_docs",
        vectors="relation_vectors",
        fts="relation_fts",
        edges="relation_links",
        dimensions=2,
        tenant="ours",
        as_of=100,
    )
    path.write_text(json.dumps(cfg))
    # Local tokenizer artifact with one token per whitespace-delimited word.
    (tmp_path / "tokenizer.json").write_text(
        json.dumps(
            {
                "version": "1.0",
                "truncation": {
                    "direction": "Right",
                    "max_length": 1,
                    "strategy": "LongestFirst",
                    "stride": 0,
                },
                "padding": None,
                "added_tokens": [],
                "normalizer": None,
                "pre_tokenizer": {"type": "WhitespaceSplit"},
                "post_processor": None,
                "decoder": None,
                "model": {
                    "type": "WordLevel",
                    "vocab": {"[UNK]": 0},
                    "unk_token": "[UNK]",
                },
            }
        )
    )
    with closing(sqlite3.connect(cfg["database"])) as db:
        db.enable_load_extension(True)
        db.load_extension(str(extension))
        db.enable_load_extension(False)
        db.executescript(
            """
            delete from documents;
            delete from vectors;
            delete from lexical;
            create table source_files(id integer primary key, path text, revision text, content blob);
            alter table documents add column file_id integer;
            alter table documents add column byte_start integer;
            alter table documents add column byte_end integer;
            create table relation_docs as select * from documents where 0;
            create virtual table relation_vectors using vec0(embedding float[2]);
            create virtual table relation_fts using fts5(body);
            create table relation_links(id integer primary key, src integer, dst integer);
            """
        )
        old_file = ("before\n" + OLD + "\n").encode()
        new_file = ("prefix\n" + APPROVED + "\n").encode()
        support3 = "support three context".encode()
        support4 = "support four context".encode()
        files = [
            (1, "build.md", "old", old_file),
            (2, "build.md", "new", new_file),
            (3, "other.md", "old", old_file),
            (4, "support3.md", "old", support3),
            (5, "support4.md", "old", support4),
        ]
        db.executemany("insert into source_files values (?,?,?,?)", files)
        documents = [
            (1, 1, 7, 7 + len(OLD), [0, 0]),  # overlapping old hit (rank 1)
            (2, 3, 7, 7 + len(OLD), [1, 0]),  # unrelated, identical bytes (rank 2)
            (3, 4, 0, len(support3), [2, 0]),  # base support (rank 3)
            (4, 5, 0, len(support4), [3, 0]),  # base support (rank 4)
            (8, 1, 0, len(old_file), [40, 0]),  # canonical old endpoint
            (9, 2, 0, len(new_file), [50, 0]),  # approved lives beyond top 4
        ]
        for key, file_id, start, end, vector in documents:
            body = files[file_id - 1][3][start:end].decode()
            db.execute(
                """insert into documents values (?,?,'ours',0,null,null,?,?,0,0,?,?,?)""",
                (key, f"doc:{key}", f"text:{key}", body, file_id, start, end),
            )
            db.execute(
                "insert into vectors(rowid,embedding) values (?,?)",
                (key, json.dumps(vector)),
            )
            db.execute("insert into lexical(rowid,body) values (?,?)", (key, body))

        # 6 edge hits: rank 1 is a wrong-subject edge whose old anchor matches doc 1;
        # ranks 2..5 are unregistered; rank 6 (id 106) is the relevant build claim.
        edges = [
            (101, (8, 9), [0, 0]),
            (102, (3, 4), [1, 0]),
            (103, (3, 4), [2, 0]),
            (104, (3, 4), [3, 0]),
            (105, (3, 4), [4, 0]),
            (106, (8, 9), [5, 0]),
        ]
        for key, ends, vec in edges:
            db.execute(
                """insert into relation_docs (id,tenant,valid_from,body,source_id)
                   values (?,'ours',0,?,?)""",
                (key, QUERY, f"edge:{key}"),
            )
            db.execute(
                "insert into relation_vectors(rowid,embedding) values (?,?)",
                (key, json.dumps(vec)),
            )
            db.execute(
                "insert into relation_fts(rowid,body) values (?,?)",
                (key, QUERY),
            )
            db.execute("insert into relation_links values (?,?,?)", (key, *ends))
        db.commit()

        claims = [
            dict(
                edge_id=101,
                claim_id="wrong:subject",
                subject="Unrelated deployment setting",
                subject_aliases=["deploy target"],
                old=anchor_for(files[0], OLD),
                approved=anchor_for(files[1], APPROVED),
            ),
            dict(
                edge_id=106,
                claim_id="build:loadable",
                subject="Native build command",
                subject_aliases=["loadable build step"],
                old=anchor_for(files[0], OLD),
                approved=anchor_for(files[1], APPROVED),
            ),
        ]
        (tmp_path / "claims.json").write_text(json.dumps(claims))
        yield path, db, files


def test_intent_and_argument_validation(revision_index):
    config, _, _ = revision_index
    with closing(RustAdapter(config)) as adapter:
        def call(op, **args):
            return adapter.call(dict(op=op, corpus="demo", args=args))

        missing = call("search", text=QUERY, vector=[0, 0], preset="revision_repair")
        assert not missing["ok"] and missing["error"]["code"] == "invalid_input"

        invalid = call(
            "search",
            text=QUERY,
            vector=[0, 0],
            preset="revision_repair",
            revision_intent="latest",
        )
        assert not invalid["ok"] and invalid["error"]["code"] == "invalid_input"

        evict_in_current = call("search", **CURRENT_ARGS, evictable_span_ids=[4])
        assert (
            not evict_in_current["ok"]
            and evict_in_current["error"]["code"] == "invalid_input"
        )

        dup_evict = call("search", **COMPARE_ARGS, evictable_span_ids=[4, 4])
        assert not dup_evict["ok"] and dup_evict["error"]["code"] == "invalid_input"

        too_many_evict = call(
            "search", **COMPARE_ARGS, evictable_span_ids=[1, 2, 3, 4, 5]
        )
        assert (
            not too_many_evict["ok"]
            and too_many_evict["error"]["code"] == "invalid_input"
        )

        rrf_rejects = call("search", text=QUERY, vector=[0, 0], revision_intent="current")
        assert not rrf_rejects["ok"] and rrf_rejects["error"]["code"] == "invalid_input"

        invalid_signature = call("search", **CURRENT_ARGS, enrich_signature="yes")
        assert invalid_signature["error"]["code"] == "invalid_input"
        rrf_signature = call("search", text=QUERY, vector=[0, 0], enrich_signature=True)
        assert rrf_signature["error"]["code"] == "invalid_input"


@pytest.mark.parametrize("args,overflows", [
    (CURRENT_ARGS, False),
    (CURRENT_ARGS, True),
    ({**COMPARE_ARGS, "evictable_span_ids": [4]}, False),
])
def test_verified_signature_is_additive(revision_index, args, overflows):
    config, db, files = revision_index

    def request(**extra):
        return dict(op="search", corpus="demo", args={**args, **extra})

    with closing(RustAdapter(config)) as adapter:
        control = adapter.call(request())
        assert control["ok"], control
        no_anchor = adapter.call(request(enrich_signature=True))
        assert no_anchor["ok"] and no_anchor["packet"] == control["packet"]

    words = 128 - control["packet_tokens"] + int(overflows)
    signature = "def loadable(" + " a" * (words - 2) + "):"
    prefix = (signature + "\n").encode()
    file = (*files[1][:3], prefix + files[1][3])
    signature_range = {"byte_start": 0, "byte_end": len(prefix) - 1}
    with db:
        db.execute("update source_files set content=? where id=2", (file[3],))
        db.execute("update documents set byte_start=?,byte_end=? where id=9",
                   (len(prefix), len(file[3])))
    claims_path = config.parent / "claims.json"
    claims = json.loads(claims_path.read_text())
    for claim in claims:
        claim["approved"] = anchor_for(file, APPROVED)
        claim["approved_signature"] = signature_range
    claims_path.write_text(json.dumps(claims))
    with closing(RustAdapter(config)) as adapter:
        off = adapter.call(request(enrich_signature=False))
        on = adapter.call(request(enrich_signature=True))
        assert off["ok"] and on["ok"], (off, on)
        assert off["packet"] == control["packet"]
        for key in ("candidate_ids", "edge_hit_ids", "complete", "truncated"):
            assert on[key] == off[key]
        row = next(r for r in on["rows"] if r["id"] == 9)
        if overflows:
            assert on["packet"] == off["packet"]
            assert on["packet_tokens"] == off["packet_tokens"]
        else:
            assert row.pop("signature") == signature_range
            assert on["packet"].replace(signature + "\n", "", 1) == off["packet"]
            assert on["packet_tokens"] == 128 == len(on["packet"].split())
        assert on["rows"] == off["rows"]
        assert on["revision_repair"]["action"] == off["revision_repair"]["action"]
        fetched = adapter.call(dict(op="fetch", corpus="demo", args={"spans": [row["span"]]}))
        assert fetched["ok"] and fetched["rows"][0]["body"] == files[1][3].decode()

        if not overflows:
            with db:
                db.execute("update documents set body=?,byte_start=0 where id=9",
                           (file[3].decode(),))
            already = adapter.call(request(enrich_signature=False))
            duplicate = adapter.call(request(enrich_signature=True))
            assert already["ok"] and duplicate["ok"], (already, duplicate)
            assert signature in already["packet"]
            assert duplicate["packet"] == already["packet"]
            assert duplicate["rows"] == already["rows"]


def test_current_mode_rank6_full_replace_and_scope_checks(revision_index):
    config, db, _ = revision_index
    with closing(RustAdapter(config)) as adapter:
        def call(op, **args):
            return adapter.call(dict(op=op, corpus="demo", args=args))

        assert "revision_repair" in call("describe")["search_presets"]
        assert "packet" not in call("search", text=QUERY, vector=[0, 0])

        # Rank-1 wrong-subject edge (101) is ignored; rank-6 relevant edge (106) repairs.
        result = call("search", **CURRENT_ARGS)
        assert result["ok"], result
        assert result["candidate_ids"] == [1, 2, 3, 4]
        assert result["edge_hit_ids"] == [101, 102, 103, 104, 105, 106]
        status = result["revision_repair"]
        assert status["intent"] == "current"
        assert status["action"] == "replaced"
        assert status["approved_form"] == "full"
        assert status["claim_id"] == "build:loadable"
        assert status["supplemental_fetch"] is True
        assert status["bytes_hashed"] > 0
        assert status["packet_encodes"] >= 1
        assert [row["id"] for row in result["rows"]] == [9, 2, 3, 4]
        assert "excerpt" not in result["rows"][0]
        assert APPROVED in result["packet"]
        assert result["packet"].count(OLD) == 1  # only doc 2 (other.md) remains
        assert result["packet_tokens"] == len(result["packet"].split()) <= 128

        # Parent span is fetchable via public fetch.
        receipt = call("fetch", spans=[result["rows"][0]["span"]])
        assert receipt["ok"] and receipt["rows"][0]["body"] == "prefix\n" + APPROVED + "\n"

        # Alias matching works when query uses a frozen subject alias.
        alias_res = call(
            "search",
            text="loadable build step needle",
            vector=[0, 0],
            preset="revision_repair",
            revision_intent="current",
        )
        assert alias_res["ok"] and alias_res["revision_repair"]["action"] == "replaced"

        # Non-matching query leaves base packet byte-identical (edges never reserve slots).
        noop = call(
            "search",
            text="unrelated query",
            vector=[0, 0],
            preset="revision_repair",
            revision_intent="current",
        )
        assert noop["ok"]
        assert noop["revision_repair"]["action"] == "unchanged"
        assert noop["revision_repair"]["supplemental_fetch"] is False
        assert [row["id"] for row in noop["rows"]] == [1, 2, 3, 4]
        assert noop["packet"] == (
            f"[text:1] {OLD}\n\n[text:2] {OLD}\n\n"
            "[text:3] support three context\n\n[text:4] support four context"
        )

        # Out-of-scope approved doc fails with stale_span and no partial packet.
        with db:
            db.execute("update documents set tenant='other' where id=9")
        failure = call("search", **CURRENT_ARGS)
        assert not failure["ok"] and failure["error"]["code"] == "stale_span"
        assert "packet" not in failure
        with db:
            db.execute("update documents set tenant='ours' where id=9")

        # Post-commit mutation invalidates digest cache and returns stale_span.
        with db:
            db.execute(
                "update source_files set content=cast(content || 'footer' as blob) where id=2"
            )
        mutated = call("search", **CURRENT_ARGS)
        assert not mutated["ok"] and mutated["error"]["code"] == "stale_span"
        assert "packet" not in mutated


def test_current_mode_excerpt_fallback_and_overflow_drop(revision_index):
    config, db, _ = revision_index
    # Make full approved passage exceed 128 tokens, while registered anchor stays short.
    padded = ("prefix " + "pad " * 125 + "\n" + APPROVED + "\n").encode()
    with db:
        db.execute("update source_files set content=? where id=2", (padded,))
        db.execute(
            "update documents set body=?, byte_end=? where id=9",
            (padded.decode(), len(padded)),
        )
    claims_path = config.parent / "claims.json"
    claims = json.loads(claims_path.read_text())
    new_anchor = anchor_for((2, "build.md", "new", padded), APPROVED)
    claims[0]["approved"] = new_anchor
    claims[1]["approved"] = new_anchor
    claims_path.write_text(json.dumps(claims))

    with closing(RustAdapter(config)) as adapter:
        res = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
    assert res["ok"], res
    assert res["revision_repair"]["action"] == "replaced"
    assert res["revision_repair"]["approved_form"] == "excerpt"
    assert [row["id"] for row in res["rows"]] == [9, 2, 3, 4]
    assert res["rows"][0]["excerpt"] == {
        "byte_start": new_anchor["byte_start"],
        "byte_end": new_anchor["byte_end"],
    }
    assert APPROVED in res["packet"]
    assert res["packet_tokens"] == len(res["packet"].split()) <= 128

    # Now make even the registered approved anchor exceed 128 tokens -> dropped_old.
    huge_quote = APPROVED + " word" * 128
    huge_file = ("prefix\n" + huge_quote + "\n").encode()
    with db:
        db.execute("update source_files set content=? where id=2", (huge_file,))
        db.execute(
            "update documents set body=?, byte_end=? where id=9",
            (huge_file.decode(), len(huge_file)),
        )
    huge_anchor = anchor_for((2, "build.md", "new", huge_file), huge_quote)
    claims[0]["approved"] = huge_anchor
    claims[1]["approved"] = huge_anchor
    claims_path.write_text(json.dumps(claims))

    with closing(RustAdapter(config)) as adapter:
        dropped = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
    assert dropped["ok"], dropped
    assert dropped["revision_repair"]["action"] == "dropped_old"
    assert dropped["revision_repair"]["budget_outcome"] == "approved_overflow"
    assert [row["id"] for row in dropped["rows"]] == [2, 3, 4]
    assert dropped["truncated"] is True


def test_current_mode_duplicate_chunks_collapsed_and_approval_present_noop(revision_index):
    config, db, _ = revision_index
    duplicate = "before\n" + OLD
    with db:
        db.execute(
            "update documents set file_id=1, body=?, byte_start=0, byte_end=? where id=3",
            (duplicate, len(duplicate)),
        )
    with closing(RustAdapter(config)) as adapter:
        res = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
    assert res["ok"], res
    assert res["revision_repair"]["action"] == "replaced"
    # Doc 1 replaced by 9, duplicate doc 3 removed, docs 2 and 4 preserved in order.
    assert [row["id"] for row in res["rows"]] == [9, 2, 4]

    # When approval (doc 9) is already in top 4, current mode stays byte-identical.
    with db:
        db.execute("update vectors set embedding='[2,0]' where rowid=9")
        db.execute("update vectors set embedding='[50,0]' where rowid=3")
    with closing(RustAdapter(config)) as adapter:
        noop = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
    assert noop["ok"], noop
    assert noop["revision_repair"]["action"] == "unchanged"
    assert noop["revision_repair"]["supplemental_fetch"] is False
    assert 1 in [row["id"] for row in noop["rows"]]
    assert 9 in [row["id"] for row in noop["rows"]]


def test_compare_mode_full_packet_eviction_and_incomplete(revision_index):
    config, db, _ = revision_index
    with closing(RustAdapter(config)) as adapter:
        # 4 base spans packed -> without eviction hint, pair (5 spans) cannot fit.
        incomplete = adapter.call(dict(op="search", corpus="demo", args=COMPARE_ARGS))
        assert incomplete["ok"], incomplete
        assert incomplete["revision_repair"]["action"] == "comparison_incomplete"
        assert incomplete["revision_repair"]["budget_outcome"] == "comparison_incomplete"
        assert incomplete["revision_repair"]["evicted_span_ids"] == []
        assert [row["id"] for row in incomplete["rows"]] == [1, 2, 3, 4]
        assert incomplete["truncated"] is True

        # With eviction hints including out-of-packet (999) and protected pair (1),
        # lowest base rank marked span (4) is evicted first; order preserved.
        paired = adapter.call(
            dict(
                op="search",
                corpus="demo",
                args={**COMPARE_ARGS, "evictable_span_ids": [999, 1, 2, 4]},
            )
        )
        assert paired["ok"], paired
        assert paired["revision_repair"]["action"] == "paired"
        assert paired["revision_repair"]["evicted_span_ids"] == [4]
        assert [row["id"] for row in paired["rows"]] == [1, 9, 2, 3]
        assert paired["packet_tokens"] == len(paired["packet"].split()) <= 128

    # When both sides are already packed in compare mode, base packet stays unchanged.
    with db:
        db.execute("update vectors set embedding='[2,0]' where rowid=9")
        db.execute("update vectors set embedding='[50,0]' where rowid=3")
    with closing(RustAdapter(config)) as adapter:
        both = adapter.call(dict(op="search", corpus="demo", args=COMPARE_ARGS))
    assert both["ok"], both
    assert both["revision_repair"]["action"] == "unchanged"
    assert both["revision_repair"]["claim_id"] == "build:loadable"
    assert both["revision_repair"]["supplemental_fetch"] is False


    # When approved is already packed and old is missing, compare fetches old (link.src)
    # and places old followed by approved at the matched slot.
    with db:
        db.execute("update vectors set embedding='[0,0]' where rowid=9")
        db.execute("update vectors set embedding='[2,0]' where rowid=3")
        db.execute("update vectors set embedding='[50,0]' where rowid=1")
    with closing(RustAdapter(config)) as adapter:
        rev_compare = adapter.call(
            dict(
                op="search",
                corpus="demo",
                args={**COMPARE_ARGS, "evictable_span_ids": [4]},
            )
        )
    assert rev_compare["ok"], rev_compare
    assert rev_compare["revision_repair"]["action"] == "paired"
    assert rev_compare["revision_repair"]["supplemental_fetch"] is True
    assert rev_compare["revision_repair"]["evicted_span_ids"] == [4]
    assert [row["id"] for row in rev_compare["rows"]] == [8, 9, 2, 3]


def test_distinct_qualifying_claims_are_ambiguous(revision_index):
    config, db, files = revision_index
    with db:
        db.execute("update relation_links set src=2, dst=9 where id=105")
    claims_path = config.parent / "claims.json"
    claims = json.loads(claims_path.read_text())
    claims.append(
        dict(
            edge_id=105,
            claim_id="other:loadable",
            subject="Native build command",
            old=anchor_for(files[2], OLD),
            approved=anchor_for(files[1], APPROVED),
        )
    )
    claims_path.write_text(json.dumps(claims))

    with closing(RustAdapter(config)) as adapter:
        result = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
    assert result["ok"], result
    assert result["revision_repair"]["action"] == "ambiguous"
    assert result["revision_repair"]["supplemental_fetch"] is False
    assert [row["id"] for row in result["rows"]] == [1, 2, 3, 4]


def test_mcp_schema_and_parity(revision_index):
    config, _, _ = revision_index
    with closing(RustAdapter(config)) as adapter:
        cli_current = adapter.call(dict(op="search", corpus="demo", args=CURRENT_ARGS))
        cli_compare = adapter.call(
            dict(
                op="search",
                corpus="demo",
                args={**COMPARE_ARGS, "evictable_span_ids": [4]},
            )
        )

    async def run():
        exe, *args = command(config, "mcp")
        async with stdio_client(StdioServerParameters(command=exe, args=args)) as (rd, wr):
            async with ClientSession(rd, wr) as session:
                await session.initialize()
                search = next(
                    t for t in (await session.list_tools()).tools if t.name == "search"
                )
                props = search.inputSchema["properties"]["args"]["properties"]
                assert "revision_repair" in props["preset"]["enum"]
                assert props["revision_intent"]["enum"] == ["current", "compare"]
                assert "evictable_span_ids" in props
                assert props["enrich_signature"]["type"] == "boolean"

                mcp_current = await session.call_tool(
                    "search", {"corpus": "demo", "args": CURRENT_ARGS}
                )
                assert not mcp_current.isError
                assert {k: v for k, v in mcp_current.structuredContent.items() if k != "elapsed_ms"} == {
                    k: v for k, v in cli_current.items() if k != "elapsed_ms"
                }

                mcp_compare = await session.call_tool(
                    "search",
                    {
                        "corpus": "demo",
                        "args": {**COMPARE_ARGS, "evictable_span_ids": [4]},
                    },
                )
                assert not mcp_compare.isError
                assert {k: v for k, v in mcp_compare.structuredContent.items() if k != "elapsed_ms"} == {
                    k: v for k, v in cli_compare.items() if k != "elapsed_ms"
                }

    asyncio.run(run())
