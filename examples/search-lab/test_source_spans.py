"""Exercise the public adapter against a detached Git checkout and a disposable index."""

import asyncio
from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from fixture import create
from rust_test_client import RustAdapter, command


ROOT = Path(__file__).resolve().parents[2]
TARGET = 'fn needle() {\r\n    println!("café");\r\n}\r\n'.encode()
SEARCH = {"mode": "lexical", "text": "needle"}


@pytest.fixture
def code_index(tmp_path):
    checkout = tmp_path / "checkout"
    checkout.mkdir()

    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
             "-c", "commit.gpgSign=false", "-c", "core.autocrlf=false",
             "-c", "core.hooksPath=/dev/null", *args], cwd=checkout, text=True
        ).strip()

    git("init", "-q")
    source = checkout / "entry.rs"
    source.write_bytes("// π\r\n".encode() + TARGET)
    git("add", "entry.rs")
    git("commit", "-qm", "pinned code fixture")
    revision = git("rev-parse", "HEAD")
    git("checkout", "--quiet", "--detach", revision)

    extension = ROOT / "dist/vec0.dylib"
    if not extension.exists():
        extension = ROOT / "dist/vec0.so"
    config = create(tmp_path / "index", extension)
    cfg = json.loads(config.read_text())
    cfg["corpora"]["demo"]["source_spans"] = {"repository": "fixture", "files": "source_files"}
    config.write_text(json.dumps(cfg))
    with closing(sqlite3.connect(cfg["database"])) as db:
        db.executescript("""
            create table source_files(id integer primary key, path text, revision text, content blob);
            alter table documents add column file_id integer;
            alter table documents add column byte_start integer;
            alter table documents add column byte_end integer;
        """)

        def index():
            content = source.read_bytes()
            start = content.index(TARGET)
            with db:
                db.execute("insert or replace into source_files values (1,?,?,?)",
                           (source.name, revision, content))
                db.execute("update documents set body=?,file_id=1,byte_start=?,byte_end=? where id=1",
                           (TARGET.decode(), start, start + len(TARGET)))
                db.execute("update lexical set body=? where rowid=1", (TARGET.decode(),))
        index()
        yield config, db, source, revision, index


def test_edit_between_search_and_fetch(code_index):
    config, db, source, revision, index = code_index
    with closing(RustAdapter(config)) as adapter:
        def call(op, **args):
            return adapter.call(dict(op=op, corpus="demo", args=args))

        def search():
            return call("search", **SEARCH)["rows"][0]["span"]

        original = source.read_bytes()
        span = search()
        assert span == dict(corpus="demo", id=1, repository="fixture", revision=revision,
                            path="entry.rs", file_sha256=hashlib.sha256(original).hexdigest(),
                            byte_start=len("// π\r\n".encode()), byte_end=len(original),
                            line_start=2, line_end=4)
        assert call("traverse", ids=[1], depth=0)["rows"][0]["span"] == span
        assert call("fetch", ids=[1])["error"]["code"] == "invalid_input"
        assert call("fetch", spans=[{"id": 1}])["error"]["code"] == "invalid_input"
        assert call("fetch", spans=[span, span])["error"]["code"] == "invalid_input"

        source.write_bytes(b"// inserted line\r\n" + original)
        assert source.read_bytes()[span["byte_start"]:span["byte_end"]] != TARGET
        # Before reindexing the old snapshot still owns the exact cited bytes.
        assert call("fetch", spans=[span])["rows"] == [dict(id=1, span=span, body=TARGET.decode())]
        index()
        stale = call("fetch", spans=[span])
        assert stale["error"]["code"] == "stale_span" and "rows" not in stale
        fresh = search()
        assert fresh["revision"] == revision
        assert (fresh["line_start"], fresh["line_end"]) == (3, 5)
        assert fresh["file_sha256"] == hashlib.sha256(source.read_bytes()).hexdigest()
        body = call("fetch", spans=[fresh])["rows"][0]["body"].encode()
        assert body == source.read_bytes()[fresh["byte_start"]:fresh["byte_end"]] == TARGET

        # Only the full-file digest changes. IDs, revision, bytes and coordinates match.
        source.write_bytes(source.read_bytes() + b"// footer")
        index()
        assert call("fetch", spans=[fresh])["error"]["code"] == "stale_span"
        fresh = search()
        for change in [dict(revision="other"), dict(path="other.rs"), dict(line_start=1),
                       dict(corpus="other"), dict(repository="other")]:
            assert call("fetch", spans=[fresh | change])["error"]["code"] == "stale_span"
        mixed = call("fetch", spans=[fresh, fresh | dict(id=999)])
        assert mixed["error"]["code"] == "stale_span" and "rows" not in mixed
        with db:
            db.execute("update documents set tenant='other' where id=1")
        assert call("fetch", spans=[fresh])["error"]["code"] == "stale_span"
        assert call("search", **SEARCH)["rows"] == []
        with db:
            db.execute("update documents set tenant='ours',byte_end=-1 where id=1")
        assert call("search", **SEARCH)["error"]["code"] == "stale_span"


def test_mcp_checked_fetch(code_index):
    config, db, _, _, _ = code_index

    async def run():
        exe, *args = command(config, "mcp")
        async with stdio_client(StdioServerParameters(command=exe, args=args)) as (reader, writer):
            async with ClientSession(reader, writer) as session:
                await session.initialize()
                tools = (await session.list_tools()).tools
                schema = next(t.inputSchema for t in tools if t.name == "fetch")
                assert "spans" in schema["properties"]["args"]["properties"]
                hit = await session.call_tool("search", {"corpus": "demo", "args": SEARCH})
                span = hit.structuredContent["rows"][0]["span"]
                fetch = {"corpus": "demo", "args": {"spans": [span]}}
                ok = await session.call_tool("fetch", fetch)
                assert not ok.isError and ok.structuredContent["rows"][0]["body"].encode() == TARGET
                with db:
                    db.execute("update documents set body='wrong lines' where id=1")
                stale = await session.call_tool("fetch", fetch)
                assert stale.isError and stale.structuredContent["error"]["code"] == "stale_span"
                assert "rows" not in stale.structuredContent

    asyncio.run(run())
