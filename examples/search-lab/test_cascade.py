"""Public CLI and MCP coverage for the opt-in cascade."""
import asyncio
import json
from pathlib import Path
import sqlite3
import subprocess
import sys

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from fixture import create
from rust_test_client import RustAdapter, command
from test_adapter import EXTENSION, clean, request


def make_config(tmp_path, helper):
    config = create(tmp_path, EXTENSION)
    settings = json.loads(config.read_text())
    db_path = settings["database"]
    with sqlite3.connect(db_path) as db:
        db.execute("ALTER TABLE documents ADD COLUMN title TEXT")
        db.execute("UPDATE documents SET title = 'fixture title'")
        db.enable_load_extension(True)
        db.load_extension(str(EXTENSION))
        db.enable_load_extension(False)
        for pid in range(11, 38):
            db.execute("INSERT INTO documents VALUES (?,?, 'ours',0,NULL,NULL,?,'deploy fixture',0,1,'fixture title')",
                       (pid, str(pid), str(pid)))
            db.execute("INSERT INTO lexical(rowid,body) VALUES (?, 'deploy fixture')", (pid,))
            db.execute("INSERT INTO vectors(rowid,embedding) VALUES (?, '[1,0]')", (pid,))
    settings["corpora"]["demo"]["cascade"] = {"title_column": "title", "command": helper}
    settings["corpora"]["empty"] = {**settings["corpora"]["demo"], "tenant": "missing"}
    config.write_text(json.dumps(settings))
    return config, db_path


def test_public_cascade(tmp_path):
    helper = tmp_path / "score.py"
    helper.write_text("""
import json, sqlite3, sys
text = json.load(sys.stdin)
if text["query"] == "exit":
    raise SystemExit(1)
if text["query"] == "oversize":
    print("x" * 4097)
    raise SystemExit(0)
with sqlite3.connect(sys.argv[1], isolation_level=None, timeout=0) as db:
    db.execute("BEGIN EXCLUSIVE")
    db.execute("ROLLBACK")
candidates = text["candidates"]
assert len(candidates) == 25 and all(row["title"] == "fixture title" for row in candidates)
assert all(row["id"] not in {6, 7, 8, 9} and "source_id" not in row for row in candidates)
selected = [{"id": row["id"], "score": row["id"]} for row in candidates[-15:]]
if text["query"] == "foreign":
    selected[0]["id"] = 6
if text["query"] == "duplicate":
    selected[0]["id"] = selected[1]["id"]
json.dump(selected, sys.stdout)
""")
    db_path = tmp_path / "fixture.db"
    config, _ = make_config(tmp_path, [sys.executable, str(helper), str(db_path)])
    args = {"text": "deploy", "vector": [1, 0], "candidates": 25, "limit": 15}
    cascade = {**args, "preset": "cascade15", "rerank_query": "how to deploy"}
    empty = {**request("search", cascade), "corpus": "empty"}
    cli = RustAdapter(config)
    try:
        assert cli.call(request("describe"))["search_presets"] == ["rrf", "cascade15"]
        baseline = cli.call(request("search", {**args, "limit": 25, "preset": "rrf"}))
        assert clean(baseline) == clean(cli.call(request("search", {**args, "limit": 25})))
        successful = cli.call(request("search", cascade))
        assert successful["ok"], successful
        assert (successful["shortlist_count"], successful["reranked_count"]) == (25, 15)
        assert successful["candidate_union"] == baseline["candidate_union"]
        expected = sorted(baseline["rows"][-15:], key=lambda row: -row["id"])
        assert [row["id"] for row in successful["rows"]] == [row["id"] for row in expected]
        assert all(row["score"] == old["id"] and row["rrf_score"] == old["score"]
                   for row, old in zip(successful["rows"], expected, strict=True))
        assert successful["truncated"] and not successful["complete"]
        result = cli.call(empty)
        assert result["ok"] and result["returned"] == 0 and result["complete"]
        cases = [
            ({**cascade, "candidates": 24}, "invalid_input"),
            ({**cascade, "limit": 16}, "invalid_input"),
            ({**cascade, "mode": "dense"}, "invalid_input"),
            ({**cascade, "rerank_query": " "}, "invalid_input"),
            ({**cascade, "rerank_query": "exit"}, "reranker_failed"),
            ({**cascade, "rerank_query": "oversize"}, "reranker_response"),
            ({**cascade, "rerank_query": "foreign"}, "reranker_response"),
            ({**cascade, "rerank_query": "duplicate"}, "reranker_response"),
        ]
        for inputs, code in cases:
            assert cli.call(request("search", inputs))["error"]["code"] == code
        assert clean(cli.call(request("search", cascade))) == clean(successful)
    finally:
        cli.close()

    async def mcp():
        cmd = command(config, "mcp")
        async with stdio_client(StdioServerParameters(command=cmd[0], args=cmd[1:])) as (reader, writer):
            async with ClientSession(reader, writer) as session:
                await session.initialize()
                search = next(tool for tool in (await session.list_tools()).tools if tool.name == "search")
                props = search.inputSchema["properties"]["args"]["properties"]
                assert props["preset"]["enum"] == ["rrf", "cascade15"]
                result = await session.call_tool("search", {"corpus": "demo", "args": cascade})
                assert not result.isError
                assert clean(result.structuredContent) == clean(successful)
                result = await session.call_tool("search", {"corpus": "demo",
                    "args": {**cascade, "rerank_query": "foreign"}})
                assert result.isError
                assert result.structuredContent["error"]["code"] == "reranker_response"
    asyncio.run(mcp())

    settings = json.loads(config.read_text())
    del settings["corpora"]["demo"]["cascade"]
    config.write_text(json.dumps(settings))
    process = subprocess.run(command(config), input=json.dumps(request("search", cascade)) + "\n",
                             text=True, capture_output=True, timeout=5)
    assert process.returncode == 1 and not process.stderr
    assert json.loads(process.stdout)["error"]["code"] == "preset_unavailable"


def test_persistent_cascade_reuses_and_reaps_worker(tmp_path):
    import os

    helper = tmp_path / "serve.py"
    starts = tmp_path / "starts"
    helper.write_text("""
import json, os, sys
with open(sys.argv[1], "a") as log:
    print(os.getpid(), file=log)
for line in sys.stdin:
    request = json.loads(line)
    if request["query"] == "quit":
        raise SystemExit(1)
    if request["query"] == "malformed":
        print("bad response", flush=True)
        continue
    print(json.dumps([{"id": row["id"], "score": 1}
                      for row in request["candidates"][:15]]), flush=True)
""")
    config, _ = make_config(tmp_path, [sys.executable, str(helper), str(starts)])
    settings = json.loads(config.read_text())
    for corpus in settings["corpora"].values():
        corpus["cascade"]["persistent"] = True
    config.write_text(json.dumps(settings))

    def pids():
        return list(map(int, starts.read_text().splitlines()))

    def reaped(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        return False

    args = {"text": "deploy", "vector": [1, 0], "preset": "cascade15",
            "rerank_query": "deploy"}
    cli = RustAdapter(config)
    try:
        assert cli.call({**request("search", args), "corpus": "empty"})["returned"] == 0
        assert not starts.exists()
        first = cli.call(request("search", args))
        assert first["ok"]
        assert clean(cli.call(request("search", args))) == clean(first)
        assert len(pids()) == 1
        for question, code in (("quit", "reranker_failed"), ("malformed", "reranker_response")):
            old = pids()[-1]
            failed = cli.call(request("search", {**args, "rerank_query": question}))
            assert failed["error"]["code"] == code
            assert reaped(old)
            assert clean(cli.call(request("search", args))) == clean(first)
        assert len(pids()) == 3
    finally:
        cli.close()
    assert all(reaped(pid) for pid in pids())
