"""Drive the trace MCP server over stdio. MCP_SCHEMA enables independent JSON Schema validation."""

import base64
import hashlib
import html
from io import BytesIO
import json
import os
import queue
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "examples/traces"))
import citation_wire as wire
ENGINE = Path(os.environ.get("ENGINE_BIN", ROOT / "engine/target/debug"))
STORE = ENGINE / "trace-store"
VERSION = "2026-07-28"
META = {
    "io.modelcontextprotocol/protocolVersion": VERSION,
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "wire-test", "version": "1"},
}
SCHEMA = os.environ.get("MCP_SCHEMA")
if SCHEMA:
    from jsonschema import Draft202012Validator

    DEFINITIONS = json.loads(Path(SCHEMA).read_bytes())["$defs"]


class Peer:
    def __init__(self, proc, modern):
        self.proc = proc
        self.modern = modern
        self.seq = 0
        self.lines = queue.Queue()
        self.reader = threading.Thread(target=self.drain, daemon=True)
        self.reader.start()

    def drain(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, method, params, notify=False):
        if self.modern:
            params = {"_meta": META, **params}
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.seq += 1
            msg["id"] = self.seq
        print(json.dumps(msg), file=self.proc.stdin, flush=True)

    def rpc(self, method, params=None, fail=False):
        self.send(method, params or {})
        line = self.lines.get(timeout=15)
        if not line:
            raise RuntimeError("MCP server closed stdout")
        msg = json.loads(line)
        if msg["id"] != self.seq or msg["jsonrpc"] != "2.0":
            raise AssertionError(msg)
        if self.modern and SCHEMA:
            name = (
                "JSONRPCErrorResponse"
                if fail
                else {
                    "server/discover": "DiscoverResultResponse",
                    "tools/list": "ListToolsResultResponse",
                    "tools/call": "CallToolResultResponse",
                }[method]
            )
            Draft202012Validator(
                {"$defs": DEFINITIONS, "$ref": "#/$defs/" + name}
            ).validate(msg)
        if fail:
            return msg["error"]
        result = msg["result"]
        if self.modern and result["resultType"] != "complete":
            raise AssertionError(result)
        return result

    def call(self, name, **args):
        result = self.rpc("tools/call", {"name": name, "arguments": args})
        data = result["structuredContent"]
        if (
            name.startswith("trace_")
            and json.loads(result["content"][0]["text"]) != data
        ):
            raise AssertionError("Text fallback differs from structured output")
        if SCHEMA and name in self.schemas:
            Draft202012Validator(self.schemas[name]).validate(data)
        return result


def expand_index(item):
    run, harness, encoded = item["i1"]
    data = base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4))
    journal, stream = data[:32].hex(), BytesIO(data[64:])

    def unsigned():
        value = 0
        for shift in range(0, 70, 7):
            byte, = stream.read(1)
            value |= (byte & 127) << shift
            if byte < 128:
                return value
        raise ValueError("Invalid integer")

    def delta():
        value = unsigned()
        return (value >> 1) ^ -(value & 1)

    anchor = 0
    entries = []
    while stream.tell() < len(data) - 64:
        tag = unsigned()
        anchor += tag >> 2
        ids = [anchor] + [anchor + delta() for _ in range(tag & 3)]
        entries.append((anchor, sorted(ids)))
    return run, harness, journal, data[32:64], entries


def expand_finding(item, previous=None):
    run, anchor, harness, exit_code, parent, tool, records, hashes = item["f1"]
    digests = base64.urlsafe_b64decode(hashes+"="*(-len(hashes)%4))
    if previous and previous["run"] == run:
        digests = bytes.fromhex(previous["journal_sha256"]) + digests
    if len(digests) != 32 * (len(records)+1):
        raise ValueError("Wrong digest count")
    kinds = ["call", "result", "command", "command_completion", "mcp_completion"]
    citations = []
    for i, (line, offset, size, *events) in enumerate(records, 1):
        digest = digests[32*i:32*i+32].hex()
        for event, kind in zip(events[::2], events[1::2], strict=True):
            citations.append([event, kinds[kind], line, offset, size, digest])
    kind, = [row[1] for row in citations if row[0] == anchor]
    return dict(run=run, anchor=anchor, harness=["codex", "claude-code"][harness],
                kind=kind, exit_code=exit_code, parent_status=["unknown", "ok", "error"][parent],
                tool=tool, journal_sha256=digests[:32].hex(), citations=citations)


@contextmanager
def server(argv, modern=True):
    with subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        env={"PATH": ""} if argv[0] == ENGINE / "trace-mcp" else None,
    ) as proc:
        peer = Peer(proc, modern)
        peer.schemas = {}
        try:
            if not modern:
                peer.rpc(
                    "initialize",
                    {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "legacy-test", "version": "1"},
                    },
                )
                peer.send("notifications/initialized", {}, notify=True)
            yield peer
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            peer.reader.join(timeout=2)
    if proc.returncode:
        raise RuntimeError(f"Server exit {proc.returncode}")


class Stdio(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.db = self.root / "demo.db"
        self.source = self.root / "events.jsonl"
        self.source.write_bytes((ROOT / "examples/retries.ndjson").read_bytes())
        self.ingest()
        self.trace = [ENGINE / "trace-mcp", self.db, "demo"]

    def ingest(self):
        subprocess.run(
            [
                STORE,
                "ingest",
                self.source,
                "--scope",
                "demo",
                "--db",
                self.db,
            ],
            check=True,
            stdout=subprocess.PIPE,
        )

    def check_server(self, argv, name, args):
        for modern in [True, False]:
            with self.subTest(server=name, modern=modern), server(argv, modern) as peer:
                if modern:
                    info = peer.rpc("server/discover")
                    self.assertIn(VERSION, info["supportedVersions"])
                    self.assertIn("tools", info["capabilities"])
                    self.assertEqual(info["cacheScope"], "private")
                    self.assertIn("io.modelcontextprotocol/serverInfo", info["_meta"])
                listing = peer.rpc("tools/list")
                if modern:
                    self.assertEqual(listing["cacheScope"], "private")
                    self.assertGreaterEqual(listing["ttlMs"], 0)
                for tool in listing["tools"]:
                    if SCHEMA:
                        Draft202012Validator.check_schema(tool["inputSchema"])
                        Draft202012Validator.check_schema(tool["outputSchema"])
                    peer.schemas[tool["name"]] = tool["outputSchema"]
                self.assertIn(name, peer.schemas)
                result = peer.call(name, **args)
                self.assertFalse(result["isError"])
                self.assertNotIn("See structuredContent", result["content"][0]["text"])
                if modern:
                    err = peer.rpc(
                        "tools/call", {"name": "not_a_tool", "arguments": {}}, fail=True
                    )
                    self.assertEqual(err["code"], -32602)
        with server(argv) as peer:
            self.assertIn("tools", peer.rpc("tools/list"))
            err = peer.rpc(
                "tools/list",
                {
                    "_meta": {
                        **META,
                        "io.modelcontextprotocol/protocolVersion": "2099-01-01",
                    }
                },
                fail=True,
            )
            self.assertIn(VERSION, json.dumps(err))

    def test_legacy_window_invalidates_positions_on_wal_commit(self):
        db = self.root / "old.db"
        source = ROOT / "examples/traces/claude.ndjson"
        subprocess.check_output([STORE, "ingest", source, "--db", db, "--scope", "demo",
                                 "--format", "claude-code"])
        writer = sqlite3.connect(db)
        self.addCleanup(writer.close)
        writer.execute("DROP INDEX event_line")
        writer.commit()
        self.assertEqual(writer.execute("PRAGMA journal_mode=WAL").fetchone(), ("wal",))
        with server([ENGINE / "trace-mcp", db, "demo"]) as p:
            pin = p.call("trace_describe")["structuredContent"]["source_sha256"]
            def window():
                return p.call("trace_window", run=1, id=4, budget=1024, snapshot=pin)["structuredContent"]
            expected = window()
            self.assertEqual(expected["linked_ids"], [3,4])
            self.assertEqual(expected, window())
            # Same manifest, same inode. A noncontiguous duplicate line must
            # invalidate the cached boundaries even outside the selected IDs.
            writer.execute("UPDATE events SET line=3 WHERE id=1")
            writer.commit()
            self.assertEqual(window()["error"], "invalid_evidence")
            writer.execute("UPDATE events SET line=1 WHERE id=1")
            writer.commit()
            self.assertEqual(expected, window())
            self.assertNotIn("event_line", [r[1] for r in writer.execute("PRAGMA index_list(events)")])

    def test_canonical_route_is_selected_before_io(self):
        db = self.root / "exact.db"
        info = json.loads(subprocess.check_output([
            STORE, "ingest", ROOT / "examples/traces/child.ndjson", "--db", db,
            "--scope", "study", "--format", "codex"]))
        q = dict(snapshot=info["source_sha256"], scope="study", run=1,
                 ids=[1, 2, 3, 4], anchor=2, budget=1024)
        config = dict(store=STORE, db=db, scope="study")
        outer = wire.encode(q)
        tx = BytesIO()
        client = wire.Client(tx, BytesIO(), 100000, META)
        body, route, spent = client.cite_or_direct(outer, **config)
        self.assertEqual(route, "direct")
        self.assertEqual(hashlib.sha256(body).hexdigest(),
                         "5bd8bd0fb0923310593a69e8d35d08c253f16147753c3b609d19694fcaaa812c")
        argv = [STORE, "cite", "--db", db, "--scope", "study", "--exact-ids"]
        self.assertEqual(spent, len(outer)+len(body)+1+sum(len(os.fsencode(x))+1 for x in argv))
        for bad in [outer+b" ", wire.encode(dict(q, snapshot="0"*64)),
                    wire.encode(dict(q, scope="other")), wire.encode(dict(q, ids=[1,2,3])),
                    outer.replace(b'"run":1', b'"run":true,"run":1')]:
            with self.assertRaises(ValueError):
                client.cite_or_direct(bad, **config)
        self.assertEqual((tx.getvalue(),client.last_id), (b"",100000))
        large = wire.encode(dict(q, budget=4096))
        # No reply. A second attempt against the working store would succeed.
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            client.cite_or_direct(large, **config)
        self.assertEqual(tx.getvalue().count(b"\n"), 1)
        with subprocess.Popen([ENGINE/"trace-mcp",db,"study"],
                              stdin=subprocess.PIPE,stdout=subprocess.PIPE) as proc:
            peer = wire.Client(proc.stdin, proc.stdout, 100000, META)
            remote, route, total = peer.cite_or_direct(large, **config)
            self.assertEqual((remote,route), (body,"mcp"))
            self.assertLessEqual(total,4096)

    def test_citation_budget(self):
        db = self.root / "child.db"
        source = ROOT / "examples/traces/child.ndjson"
        info = json.loads(subprocess.check_output([
            STORE, "ingest", source, "--db", db, "--scope", "study", "--format", "codex"]))
        q = dict(snapshot=info["source_sha256"], scope="study", run=1,
                 ids=[1, 2, 3, 4], anchor=2, budget=1024)
        argv = [ENGINE / "trace-mcp", db, "study"]
        def exchange(peer, request, extra=b""):
            params = dict(name="trace_cite", arguments=wire.arguments(request))
            if peer.modern:
                params["_meta"] = META
            peer.seq += 1
            raw = wire.encode(dict(jsonrpc="2.0", id=peer.seq, method="tools/call", params=params))
            line = raw + extra + b"\n"
            peer.proc.stdin.write(line.decode())
            peer.proc.stdin.flush()
            answer = peer.lines.get(timeout=15).encode()
            msg = json.loads(answer)
            self.assertEqual(peer.seq, msg["id"])
            return msg, len(line), len(answer)

        with server(argv, modern=False) as p:
            p.seq = 100001
            msg, tx, rx = exchange(p, q)
            self.assertEqual((len(wire.encode(q)), tx, rx), (144, 159, 234))
            text = msg["result"]["structuredContent"]["v1"]
            packet = wire.unpack(text)
            args = dict(name="trace_cite", arguments=wire.arguments(q))
            request = wire.encode(dict(jsonrpc="2.0",id=100002,method="tools/call",params=args))+b"\n"
            response = wire.encode(msg)+b"\n"
            stdin = BytesIO()
            client = wire.Client(stdin, BytesIO(response), 100001)
            body, decoded, total = client.cite(wire.encode(q))
            self.assertEqual((decoded, total, stdin.getvalue()), (packet, 1024, request))
            self.assertEqual(len(body), 487)
            self.assertEqual(hashlib.sha256(body).hexdigest(),
                             "5bd8bd0fb0923310593a69e8d35d08c253f16147753c3b609d19694fcaaa812c")
            for bad in (dict(q,ids=[True,2,3,4]),dict(q,ids=[1.0,2,3,4]),
                        dict(q,anchor=True),dict(q,run=1.0)):
                with self.assertRaises(ValueError):
                    client.cite(wire.encode(bad))
            for bad in (dict(q,run=2),dict(q,snapshot="0"*64)):
                with self.assertRaisesRegex(ValueError, "Mismatched"):
                    wire.Client(BytesIO(),BytesIO(response),100002).cite(wire.encode(bad))
            for padding in [1, 550, 1024]:
                sink = BytesIO()
                with self.assertRaisesRegex(ValueError, "budget"):
                    wire.Client(sink,BytesIO(response),100001).cite(wire.encode(q)+b" "*padding)
                self.assertEqual(sink.getvalue(), b"")
            busy = dict(jsonrpc="2.0",id=100001,error=dict(code=-32603,message="Trace reader busy"))
            retry = BytesIO(wire.encode(busy)+b"\n"+response)
            with self.assertRaisesRegex(ValueError, "budget"):
                wire.Client(BytesIO(),retry,100000).cite(wire.encode(q),attempts=2)
            full = p.call("trace_window", run=1, id=2, snapshot=q["snapshot"],
                          budget=1024)["structuredContent"]
            self.assertEqual(packet, {k: full[k] for k in packet})
            self.assertIn("error", exchange(p, q, b" ")[0])
            self.assertIn("result", exchange(p, dict(q, budget=1025), b" ")[0])
            stale = exchange(p, dict(q, snapshot="0"*64))[0]
            self.assertEqual(stale["result"]["structuredContent"]["error"], "stale_snapshot")
            self.assertIn("error", exchange(p, dict(q, scope="wrong"))[0])
            valid = wire.arguments(q)
            for bad in [{}, {"v1":True}, {"v1":1}, {"v1":"AA"}, valid | {"_frame":0},
                        valid | {"snapshot":q["snapshot"]}, valid | {"compact":True}]:
                self.assertEqual(p.rpc("tools/call", dict(name="trace_cite", arguments=bad),
                                       fail=True)["code"], -32602)
            for first, second in [(True, valid["v1"]), (valid["v1"], True)]:
                p.seq += 1
                raw = wire.encode(dict(jsonrpc="2.0",id=p.seq,method="tools/call",
                                       params=dict(name="trace_cite",arguments={"v1":first})))
                p.proc.stdin.write((raw[:-3]+b',"v\\u0031":'+wire.encode(second)+b'}}}\n').decode())
                p.proc.stdin.flush()
                self.assertEqual(json.loads(p.lines.get(timeout=15))["error"]["code"], -32602)
            self.assertIn("result", exchange(p, q)[0])

        with subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            client = wire.Client(proc.stdin, proc.stdout, 100001, META)
            for cap in (1024, 4096, 16384):
                request = dict(q, budget=cap)
                outer = wire.pack_request(request)
                self.assertEqual(wire.unpack_request(outer), request)
                self.assertEqual(wire.encode(wire.unpack_request(outer)), wire.encode(request))
                delivery, spent = client.cite_packed(outer)
                self.assertLessEqual(spent, cap)
                self.assertEqual(wire.decode_delivery(delivery), (body, packet))
                with self.assertRaises(ValueError):
                    wire.decode_delivery(delivery[:-1])
            for bad in (dict(q, ids=[1,2,3]), dict(q, scope="wrong"), dict(q, snapshot="0"*64)):
                with self.assertRaises(ValueError):
                    client.cite_packed(wire.pack_request(bad))
            outer = wire.pack_request(q)
            args = {"v2": wire._b64(outer[2:])}
            params = dict(name="trace_cite", arguments=args, _meta=META)
            frame = wire.encode(dict(jsonrpc="2.0", id=200001, method="tools/call", params=params))
            def send(raw):
                proc.stdin.write(raw + b"\n")
                proc.stdin.flush()
                return proc.stdout.readline()
            for raw in (frame.replace(b'"v2":', b'"v\\u0032":false,"v2":'),
                        frame.replace(b'"v2":', b'"_frame":0,"v2":'),
                        frame.replace(b'"v2":', b'"v1":"AA","v2":')):
                self.assertEqual(json.loads(send(raw))["error"]["code"], -32602)
            reply = send(frame)
            self.assertIn("result", json.loads(reply))
            delivery, _ = client.cite_packed(outer)
            remaining = 1024 - len(outer) - len(frame) - 1 - len(reply) - len(delivery)
            self.assertGreaterEqual(remaining, 0)
            self.assertEqual(send(frame + b" " * remaining), reply)
            self.assertIn("error", json.loads(send(frame + b" " * (remaining + 1))))
            proc.stdin.close()
        with server(argv) as p:
            self.assertIn("error", exchange(p, q)[0])
            larger = dict(q, budget=4096)
            msg, tx, rx = exchange(p, larger)
            self.assertEqual(msg["result"]["resultType"], "complete")
            self.assertEqual(wire.unpack(msg["result"]["structuredContent"]["v1"]), packet)
            with sqlite3.connect(db) as writer:
                writer.execute("UPDATE nested_calls SET receipt_id=3")
            bad = exchange(p, larger)[0]["result"]["structuredContent"]
            self.assertEqual(bad["error"], "invalid_evidence")
            self.assertNotIn("v1", bad)

    def test_standalone_json_envelopes(self):
        db = self.root / "envelopes.db"
        info = json.loads(subprocess.check_output([
            STORE, "ingest", ROOT / "examples/traces/child.ndjson", "--db", db,
            "--scope", "study", "--format", "codex"]))
        q = dict(snapshot=info["source_sha256"], scope="study", run=1,
                 ids=[1, 2, 3, 4], anchor=2, budget=1024)
        outer = wire.encode_envelope(q)
        argv = [ENGINE / "trace-mcp", db, "study"]
        sink = BytesIO()
        blocked = wire.Client(sink, BytesIO(), 100000, dict(META, pad="x"*600))
        for bad in (outer+b" ", outer[:-1], b'{"v3":"AA","v3":"AA"}', outer):
            with self.assertRaises(ValueError):
                blocked.cite_envelope(bad)
        self.assertEqual((sink.getvalue(), blocked.last_id), (b"", 100000))
        with server(argv) as peer:
            tool = next(t for t in peer.rpc("tools/list")["tools"] if t["name"] == "trace_cite")
            if SCHEMA:
                Draft202012Validator(tool["inputSchema"]).validate(json.loads(outer))
        with subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            client = wire.Client(proc.stdin, proc.stdout, 100000, META)
            delivery, spent = client.cite_envelope(outer)
            restored, body, packet = wire.decode_envelope(delivery)
            self.assertEqual(restored, wire.encode(q))
            self.assertEqual(hashlib.sha256(body).hexdigest(),
                             "5bd8bd0fb0923310593a69e8d35d08c253f16147753c3b609d19694fcaaa812c")
            self.assertEqual(packet["linked_ids"], q["ids"])
            for bad in (delivery+b" ", delivery[:-1], outer, b'{"v3":"!"}'):
                with self.assertRaises(ValueError):
                    wire.decode_envelope(bad)
            for change in (dict(ids=[1,2,3]), dict(snapshot="0"*64), dict(scope="other")):
                with self.assertRaises(ValueError):
                    client.cite_envelope(wire.encode_envelope(q | change))
            params = dict(name="trace_cite", arguments=json.loads(outer), _meta=META)
            frame = wire.encode(dict(jsonrpc="2.0", id=200001, method="tools/call", params=params))
            def send(raw):
                proc.stdin.write(raw + b"\n")
                proc.stdin.flush()
                return proc.stdout.readline()
            reply = send(frame)
            content = json.loads(reply)["result"]["structuredContent"]
            if SCHEMA:
                Draft202012Validator(tool["outputSchema"]).validate(content)
            self.assertEqual(wire.unpack(content["v3"]), packet)
            self.assertEqual(spent, len(outer)+len(frame)+1+len(reply)+len(delivery))
            room = 1024 - spent
            self.assertGreaterEqual(room, 0)
            self.assertEqual(send(frame+b" "*room), reply)
            self.assertIn("error", json.loads(send(frame+b" "*(room+1))))
            for extra in (b'"v\\u0033":false,', b'"_frame":0,', b'"v2":"AA",'):
                bad = frame.replace(b'"v3":', extra+b'"v3":')
                self.assertEqual(json.loads(send(bad))["error"]["code"], -32602)
            with sqlite3.connect(db) as writer:
                writer.execute("UPDATE nested_calls SET receipt_id=3")
            with self.assertRaises(ValueError):
                client.cite_envelope(outer)

    def test_citation_cap_is_independent_of_window_size(self):
        # The verbose checked window can exceed the cap while the packed
        # exchange fits. Only the client-visible transfer may spend the cap.
        db, source = self.root / "wide.db", self.root / "wide.ndjson"
        def journal(n):
            calls = [dict(type="tool_use", id=f"t{i}", name="Read") for i in range(n)]
            rows = [dict(type="user", sessionId="w", message=dict(content="p")),
                    dict(type="assistant", sessionId="w", message=dict(id="m", model="d", content=calls)),
                    dict(type="user", sessionId="w", message=dict(content=[dict(type="tool_result", tool_use_id="t0")]))]
            source.write_text("".join(json.dumps(r) + "\n" for r in rows))
            db.unlink(missing_ok=True)
            info = json.loads(subprocess.check_output([
                STORE, "ingest", source, "--db", db, "--scope", "w", "--format", "claude-code"]))
            window = json.loads(subprocess.check_output([
                STORE, "window", "--db", db, "--scope", "w", "--snapshot", info["source_sha256"],
                "--run", "1", "--id", "3", "--budget", "16384"]))
            ids = [o[0] for m in window["members"] for o in m[4]]
            return dict(snapshot=info["source_sha256"], scope="w", run=1, ids=ids, anchor=3, budget=1024)
        def cite(q):
            with subprocess.Popen([ENGINE / "trace-mcp", db, "w"], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, env={"PATH": ""}) as proc:
                try:
                    return wire.Client(proc.stdin, proc.stdout, 100001, META).cite_packed(wire.pack_request(q))
                finally:
                    proc.stdin.close()
        q = journal(16)
        verbose = subprocess.run([STORE, "window", "--db", db, "--scope", "w", "--snapshot", q["snapshot"],
                                  "--run", "1", "--id", "3", "--budget", "1024"], capture_output=True)
        self.assertEqual(json.loads(verbose.stdout)["coverage"], "truncated")
        delivery, spent = cite(q)
        self.assertLessEqual(spent, 1024)
        citations, _ = wire.decode_delivery(delivery)
        self.assertEqual([c[0] for c in json.loads(citations)["citations"]], q["ids"])
        # A genuinely oversized exchange still fails on the transfer cap.
        with self.assertRaisesRegex(ValueError, "budget"):
            cite(journal(400))

    def test_citation_gaps(self):
        db = self.root / "separated.db"
        source = self.root / "separated.ndjson"
        records = (ROOT / "examples/traces/child.ndjson").read_bytes().splitlines(True)
        skipped = wire.encode(dict(type="response_item", payload=dict(
            type="function_call", call_id="other", name="test"))) + b"\n"
        source.write_bytes(records[0]+records[1]+skipped+records[2]+records[3])
        info = json.loads(subprocess.check_output([
            STORE, "ingest", source, "--db", db, "--scope", "study", "--format", "codex"]))
        with server([ENGINE / "trace-mcp", db, "study"]) as p:
            pin = info["source_sha256"]
            q = dict(snapshot=pin,scope="study",run=1,ids=[1,3,4,5],anchor=3,budget=4096)
            full = p.call("trace_window",run=1,id=3,snapshot=pin,budget=4096)["structuredContent"]
            reply = p.rpc("tools/call",dict(name="trace_cite",arguments=wire.arguments(q)))
            data = wire.unpack(reply["structuredContent"]["v1"])
            self.assertEqual(data, {k:full[k] for k in data})
            self.assertEqual([m[0] for m in data["members"]], [2,4,5])
            missing = dict(q,ids=[2],anchor=2)
            p.rpc("tools/call",dict(name="trace_cite",arguments=wire.arguments(missing)),fail=True)

    def test_agent_investigation(self):
        db = self.root / "agents.db"
        cli = [STORE, "ingest", "--db", db, "--scope", "demo", "--format"]
        demo = ROOT / "examples/traces"
        for harness, source in [("codex", "codex.ndjson"), ("claude-code", "claude.ndjson")]:
            subprocess.check_output([*cli, harness, demo / source])
        with server([ENGINE / "trace-mcp", db, "demo"]) as p:
            p.schemas = {t["name"]: t["outputSchema"] for t in p.rpc("tools/list")["tools"]}
            info = p.call("trace_describe")["structuredContent"]
            pin = info["source_sha256"]
            queries = info["investigations"]
            def run(name):
                return p.call("trace_query", sql=queries[name], snapshot=pin)["structuredContent"]["rows"]

            self.assertEqual(run("tool_health"), [
                ["claude-code", "Read", 1, 1, 0, 0], ["codex", "exec", 2, 0, 2, 1]
            ])
            missing, = run("missing_results")
            self.assertEqual([r[3:8] for r in run("session_health")], [[2,0,0,1,1],[1,0,1,0,0]])
            self.assertEqual(len(run("session_usage")), 2)
            self.assertEqual(run("completion_health"), [])
            self.assertEqual(run("nested_calls"), [])
            self.assertEqual(info["nested_calls"], 0)
            self.assertEqual(run("completion_failures"), [])
            self.assertEqual(run("command_failures")[0][-1], 2)
            failure, = run("tool_failures")
            harness, session, _, tool, call, result = failure
            self.assertEqual((harness, tool), ("claude-code", "Read"))
            journal = (demo / "claude.ndjson").read_bytes()
            args = dict(snapshot=pin, run=session, id=result, budget=1024)
            packet = p.call("trace_window", **args)["structuredContent"]
            cli_packet = subprocess.check_output([
                STORE, "window", "--db", db, "--scope", "demo", "--snapshot", pin,
                "--run", str(session), "--id", str(result), "--budget", "1024"])
            self.assertEqual(json.loads(cli_packet), packet)
            self.assertEqual(packet["linked_ids"], [call, result])
            self.assertEqual(packet["parent_status"], "error")
            compact = dict(args, compact=True)
            wire = p.rpc("tools/call", dict(name="trace_window", arguments=compact))
            self.assertEqual(wire["content"], [])
            short = wire["structuredContent"]
            if SCHEMA:
                Draft202012Validator(p.schemas["trace_window"]).validate(short)
            self.assertEqual(short, json.loads(subprocess.check_output([
                STORE, "window", "--db", db, "--scope", "demo", "--snapshot", pin,
                "--run", str(session), "--id", str(result), "--budget", "1024", "--compact"])))
            self.assertEqual(short["v1"][0:6], ["demo",pin,session,result,1024,1])
            self.assertEqual(short["v1"][8:10], [0,2])
            self.assertEqual([m[5] for m in short["v1"][10]], [[15,32],[37]])
            # Same ID width and packet on both sides of the exact transfer limit.
            def exchange(seq, padding):
                frame = json.dumps(dict(jsonrpc="2.0", id=seq, method="tools/call",
                    params=dict(_meta=META, name="trace_window", arguments=compact)),
                    separators=(",", ":")) + " " * padding + "\n"
                p.proc.stdin.write(frame)
                p.proc.stdin.flush()
                reply = p.lines.get(timeout=5)
                return len(frame.encode()) + len(reply.encode()), json.loads(reply)
            used, response = exchange(800, 0)
            self.assertEqual(response["result"], wire)
            self.assertLess(used, 1024)
            used_exact, response = exchange(801, 1024-used)
            self.assertEqual(used_exact, 1024)
            self.assertEqual(response["result"], wire)
            self.assertEqual(exchange(802, 1025-used)[1]["error"]["code"], -32602)
            for pair in (f'"id":true,"id":{result}', f'"id":{result},"id":true',
                         f'"id":{result},"compact":1,"compact":true',
                         f'"id":{result},"compact":true,"compact":false'):
                p.seq += 1
                frame = json.dumps(dict(jsonrpc="2.0", id=p.seq, method="tools/call",
                                        params=dict(_meta=META, name="trace_window", arguments=args)))
                print(frame.replace(f'"id": {result}, "budget"', pair + ', "budget"'),
                      file=p.proc.stdin, flush=True)
                reply = json.loads(p.lines.get(timeout=5))
                self.assertEqual(reply["id"], p.seq)
                self.assertEqual(reply.get("error", {}).get("code"), -32602)
            for bad in (dict(id=True), dict(id=1.0), dict(budget=1024.0), dict(run=True),
                        dict(checked=False), dict(policy="unchecked"), dict(members=[]),
                        dict(compact=1), dict(compact="true"), dict(compact=True, id=True)):
                self.assertEqual(p.rpc("tools/call", {"name":"trace_window","arguments":args | bad},
                                       fail=True)["code"], -32602)
            for event_id in (call, result):
                event = p.call("trace_fetch", run=session, id=event_id, snapshot=pin)["structuredContent"]["event"]
                start = event["offset"]
                self.assertEqual(hashlib.sha256(journal[start:start + event["size"]]).hexdigest(),
                                 event["digest"])
            sql = queries["tool_health"]
            report = p.call("trace_query", sql=sql, snapshot=pin, html=True)["structuredContent"]
            self.assertNotIn("private-demo", report["html"])
            actual = subprocess.check_output([STORE, "query", "--scope", "demo", "--db", db,
                                              "--snapshot", pin, "--sql", sql, "--html"], text=True)
            self.assertEqual(actual, report["html"])

            # A warm reader must see both a committed append and file replacement.
            self.assertEqual(p.call("trace_window", **args)["structuredContent"], packet)
            changed = self.root / "changed.ndjson"
            changed.write_bytes(journal + journal.splitlines(keepends=True)[-1])
            subprocess.check_output([*cli, "claude-code", changed])
            self.assertEqual(p.call("trace_window", **args)["structuredContent"]["error"],
                             "stale_snapshot")
            replacement = self.root / "other.db"
            subprocess.check_output([STORE, "ingest", "--db", replacement, "--scope", "demo",
                                     "--format", "claude-code", demo / "claude.ndjson"])
            fresh = p.call("trace_describe")["structuredContent"]["source_sha256"]
            warm = dict(run=missing[0], id=missing[1], snapshot=fresh, budget=1024)
            self.assertIn("members", p.call("trace_window", **warm)["structuredContent"])
            replacement.replace(db)
            self.assertEqual(p.call("trace_window", **warm)["structuredContent"]["error"],
                             "stale_snapshot")

    def test_pinned_local_delivery(self):
        db = self.root / "local.db"
        args = ["--db", db, "--scope", "demo"]
        info = json.loads(subprocess.check_output([
            STORE, "ingest", *args, "--format", "codex", ROOT / "examples/traces/child.ndjson"]))
        pin = info["source_sha256"]
        cli = [STORE, "investigate", *args, "--budget", "1024", "--snapshot", pin, "--selection", "local"]
        rx = subprocess.check_output(cli)
        raw = base64.urlsafe_b64decode(json.loads(rx)["i2"] + "===")
        self.assertEqual(raw[:2], b"i2")
        self.assertEqual(raw[4:6], bytes([0, 1]))
        self.assertEqual(int.from_bytes(raw[2:4], "big"),
                         42 + sum(len(os.fsencode(x))+1 for x in cli) + len(rx) + len(raw))
        for modern in (True, False):
            with server([ENGINE / "trace-mcp", db, "demo"], modern) as p:
                params = dict(name="trace_investigate", arguments=dict(
                    selection="local", budget=1024, snapshot=pin))
                reply = p.rpc("tools/call", params)
                binary = base64.urlsafe_b64decode(reply["structuredContent"]["i2"] + "===")
                frame = dict(jsonrpc="2.0", id=p.seq, method="tools/call",
                             params=dict(_meta=META, **params) if modern else params)
                answer = dict(jsonrpc="2.0", id=p.seq, result=reply)
                total = 42 + len(binary) + len(json.dumps(frame).encode()) + 2
                total += len(json.dumps(answer, separators=(",", ":")).encode())
                self.assertEqual(int.from_bytes(binary[2:4], "big"), total)
                self.assertLessEqual(total, 1024)
                self.assertEqual(binary[4:], raw[4:])
                stale = p.call("trace_investigate", selection="local", budget=1024, snapshot="0"*64)
                self.assertEqual(stale["structuredContent"]["error"], "stale_snapshot")

    def test_discover_failures(self):
        db = self.root / "agents.db"
        args = ["--db", db, "--scope", "demo"]
        demo = ROOT / "examples/traces"
        for harness, name in [("codex", "child"), ("claude-code", "claude")]:
            subprocess.check_output([STORE, "ingest", *args, "--format", harness, demo / (name + ".ndjson")])
        cli = [STORE, "investigate", *args, "--budget", "1024"]
        page = json.loads(subprocess.check_output(cli))
        self.assertLessEqual(len(json.dumps(page, separators=(",", ":")).encode()), 1024)
        self.assertEqual(page["coverage"], "budget")
        self.assertEqual(page["findings"][0]["kind"], "command_completion")
        self.assertEqual(len(page["findings"][0]["citations"]), 4)
        self.assertEqual(page["findings"][0]["parent_status"], "unknown")
        pin, cursor = page["source_sha256"], page["next_cursor"]
        tail = json.loads(subprocess.check_output([*cli, "--snapshot", pin, "--cursor", cursor]))
        self.assertEqual(tail["coverage"], "complete")
        self.assertIsNone(tail["next_cursor"])
        self.assertEqual(tail["findings"][0]["kind"], "result")
        self.assertNotIn("private-demo", json.dumps(tail))
        full = subprocess.check_output([*cli[:-1], "4096"])
        exact = len(full.rstrip(b"\n"))
        self.assertEqual(json.loads(full)["findings"], page["findings"] + tail["findings"])
        index_cli = [*cli, "--selection", "index", "--total-budget", "1024"]
        multi = subprocess.run([*cli, "--selection", "local", "--snapshot", pin], capture_output=True)
        self.assertEqual(json.loads(multi.stdout)["error"], "invalid_input")
        packet_cli = [*cli, "--selection", "packet"]
        response = subprocess.check_output(packet_cli)
        binary = base64.urlsafe_b64decode(json.loads(response)["p1"] + "===")
        self.assertEqual(binary[:2], b"p1")
        charge = 10 + sum(len(os.fsencode(x))+1 for x in packet_cli) + len(response) + len(binary)
        self.assertEqual(int.from_bytes(binary[2:4], "big"), charge)
        self.assertLessEqual(charge, 1024)
        self.assertGreater(binary[4] >> 2, 0)
        for extra in [["--snapshot", "0"*64], ["--compact"], ["--total-budget", "4096"]]:
            self.assertNotEqual(subprocess.run(packet_cli + extra, capture_output=True).returncode, 0)
        for selection in ("oldest", "chains"):
            cmd = [*cli, "--selection", selection]
            response = subprocess.check_output(cmd)
            binary = base64.urlsafe_b64decode(json.loads(response)["p1"] + "===")
            self.assertEqual(int.from_bytes(binary[2:4], "big"),
                             10 + sum(len(os.fsencode(x))+1 for x in cmd) + len(response) + len(binary))
            stale = subprocess.run([*cmd, "--snapshot", "0"*64], capture_output=True)
            self.assertEqual(json.loads(stale.stdout)["error"], "stale_snapshot")
        raw_index = subprocess.check_output(index_cli)
        index = json.loads(raw_index)
        self.assertEqual(index["spent"], len(raw_index) + sum(len(os.fsencode(x))+1 for x in index_cli))
        self.assertEqual(index["coverage"], "complete")
        for code, (item, f) in enumerate(zip(index["findings"], json.loads(full)["findings"], strict=True)):
            digest = hashlib.sha256(json.dumps(f, separators=(",", ":")).encode()).digest()
            self.assertEqual(expand_index(item), (f["run"], code, f["journal_sha256"], digest,
                             [(f["anchor"], [r[0] for r in f["citations"]])]))
        compact_cli = [*cli, "--snapshot", pin, "--compact", "--total-budget", "1024"]
        raw = subprocess.check_output(compact_cli)
        small = json.loads(raw)
        self.assertEqual(small["spent"], len(raw) + sum(len(os.fsencode(x))+1 for x in compact_cli))
        self.assertLessEqual(small["spent"], 1024)
        self.assertEqual(expand_finding(small["findings"][0]), page["findings"][0])
        packed = json.loads(subprocess.check_output([*cli, "--compact"]))
        self.assertEqual([expand_finding(f) for f in packed["findings"]], json.loads(full)["findings"])
        self.assertEqual(subprocess.check_output([*cli[:-1], str(exact)]), full)
        self.assertEqual(json.loads(subprocess.check_output([*cli[:-1], str(exact-1)])), page)
        for modern in (True, False):
            with server([ENGINE / "trace-mcp", db, "demo"], modern) as p:
                p.schemas = {t["name"]: t["outputSchema"] for t in p.rpc("tools/list")["tools"]}
                def read(**kw):
                    return p.call("trace_investigate", budget=1024, **kw)["structuredContent"]
                self.assertEqual(read(selection="local", snapshot=pin)["error"], "invalid_input")
                for selection in ("packet", "oldest", "chains"):
                    params = dict(name="trace_investigate", arguments=dict(selection=selection, budget=1024))
                    reply = p.rpc("tools/call", params)
                    value = reply["structuredContent"]
                    if SCHEMA:
                        Draft202012Validator(p.schemas["trace_investigate"]).validate(value)
                    raw = base64.urlsafe_b64decode(value["p1"] + "===")
                    self.assertEqual(raw[:2], b"p1")
                    frame = dict(jsonrpc="2.0", id=p.seq, method="tools/call",
                                 params=dict(_meta=META, **params) if modern else params)
                    answer = dict(jsonrpc="2.0", id=p.seq, result=reply)
                    total = 10 + len(raw) + len(json.dumps(frame).encode()) + 2
                    total += len(json.dumps(answer, separators=(",", ":")).encode())
                    self.assertEqual(int.from_bytes(raw[2:4], "big"), total)
                    self.assertLessEqual(total, 1024)
                    self.assertEqual(read(selection=selection, snapshot="0"*64)["error"], "stale_snapshot")
                for selection in ("index", "linked"):
                    params = dict(name="trace_investigate", arguments=dict(
                        selection=selection, total_budget=4096, budget=1024))
                    reply = p.rpc("tools/call", params)
                    self.assertEqual(reply["content"], [])
                    chosen = reply["structuredContent"]
                    if SCHEMA:
                        Draft202012Validator(p.schemas["trace_investigate"]).validate(chosen)
                    self.assertIsNone(chosen["next_cursor"])
                    self.assertEqual(chosen["coverage"], "complete")
                    if selection == "index":
                        self.assertEqual(chosen["findings"], index["findings"])
                    else:
                        self.assertEqual([expand_finding(x) for x in chosen["findings"]],
                                         json.loads(full)["findings"])
                self.assertEqual(read(), page)
                self.assertEqual(read(snapshot=pin, cursor=cursor), tail)
                self.assertEqual(read(snapshot="0"*64)["error"], "stale_snapshot")
                self.assertEqual(read(snapshot=pin, cursor=cursor+"0")["error"], "invalid_cursor")
                self.assertIn("error", read(cursor=cursor))
                self.assertEqual(read(limit=1)["coverage"], "limit")
                self.assertEqual(read(snapshot=pin, compact=True, cursor=cursor)["error"], "invalid_cursor")
                args = dict(snapshot=pin, compact=True, budget=1024, total_budget=1024)
                params = dict(name="trace_investigate", arguments=args)
                if modern:
                    params["_meta"] = META
                tx = json.dumps(dict(jsonrpc="2.0", id=97, method="tools/call", params=params),
                                separators=(",", ":"))+"\n"
                p.proc.stdin.write(tx)
                p.proc.stdin.flush()
                rx = p.lines.get(timeout=5)
                result = json.loads(rx)["result"]["structuredContent"]
                self.assertEqual(result["spent"], len(tx.encode())+len(rx.encode()))
                self.assertLessEqual(result["spent"], 1024)
                self.assertEqual(expand_finding(result["findings"][0]), page["findings"][0])
                self.assertEqual(result["recovery"], "unknown")
                self.assertIsNone(result["next_cursor"])
        with sqlite3.connect(db) as con:
            con.execute("UPDATE nested_calls SET receipt_id=parent_id")
        failed = subprocess.run(cli, capture_output=True)
        self.assertEqual(failed.returncode, 1)
        self.assertEqual(json.loads(failed.stdout)["error"], "invalid_evidence")
        denied = subprocess.run(compact_cli, capture_output=True)
        self.assertEqual(json.loads(denied.stdout)["error"], "invalid_evidence")
        for selection in ("index", "linked", "packet", "oldest", "chains"):
            denied = subprocess.run([*cli, "--selection", selection, "--total-budget", "1024"],
                                    capture_output=True)
            self.assertEqual(json.loads(denied.stdout)["error"], "invalid_evidence")

    def test_investigate_latest_command_and_empty_scope(self):
        db = self.root / "commands.db"
        base = ["--db", db, "--scope", "demo"]
        source = self.root / "commands.ndjson"
        source.write_bytes((ROOT / "examples/traces/codex.ndjson").read_bytes())
        def ingest():
            subprocess.check_output([STORE, "ingest", source, "--format", "codex", *base])
        def read(*args):
            return json.loads(subprocess.check_output([STORE, "investigate", "--budget", "4096", *base, *args]))
        ingest()
        # A nonzero receipt and a missing result alone establish no failure.
        first = read()
        self.assertEqual((first["coverage"], first["findings"]), ("complete", []))
        def append(status):
            item = dict(type="CommandExecution", id="x", status=status)
            with source.open("a") as out:
                print(json.dumps(dict(type="event_msg", payload=dict(type="item_completed", item=item))), file=out)
            ingest()
        append("failed")
        page = read()
        finding, = page["findings"]
        self.assertEqual((finding["parent_status"], len(finding["citations"])), ("unknown", 1))
        append("completed")
        self.assertEqual(read()["findings"], [])
        with server([ENGINE / "trace-mcp", db, "demo"]) as p:
            def check(**args):
                return p.call("trace_investigate", **args)["structuredContent"]
            self.assertEqual(check(budget=1024, snapshot=page["source_sha256"])["error"], "stale_snapshot")
            for args in (dict(budget=1023), dict(budget=16385), dict(budget=4096, limit=0), dict(budget=4096, limit=33)):
                self.assertIn("error", check(**args))

    def test_repeat_groups_and_metered_continuation(self):
        db = self.root / "groups.db"
        src = self.root / "journal"
        manifest = self.root / "manifest"
        manifest.write_text(json.dumps([[1, str(src)]]))
        rows = [dict(type="session_meta", payload=dict(id="session"))]
        def add(command, text=None):
            i = len(rows)
            item = dict(type="CommandExecution", id=str(i), source="tool", cwd="file:///private",
                        command=[command, "file"], status="failed" if text is None else "completed",
                        exit_code=int(text is None), aggregated_output=text or "",
                        parsed_cmd=[dict(type="read", path="/private/file")])
            rows.append(dict(type="event_msg", payload=dict(thread_id="session", type="item_completed",
                        started_at_ms=2*i, completed_at_ms=2*i+1, item=item)))
        add("check")
        for text in ["secret-A", "secret-A", "secret-B"]:
            add("cat", text)
            add("check")
        add("second")
        add("second")
        src.write_text("".join(json.dumps(row)+"\n" for row in rows))
        base = ["--db", db, "--scope", "demo"]
        subprocess.check_output([STORE, "ingest", src, "--format", "codex", *base])
        plain = [STORE, "investigate", *base, "--budget", "4096"]
        expected = json.loads(subprocess.check_output(plain))["findings"]
        grouped_page = json.loads(subprocess.check_output([*plain, "--compact"]))
        restored = []
        for item in grouped_page["findings"]:
            restored.append(expand_finding(item, restored[-1] if restored else None))
        self.assertGreater(len(restored), 1)
        self.assertEqual(restored, expected)
        single = [*plain, "--compact", "--limit", "1"]
        first = json.loads(subprocess.check_output(single))
        second = json.loads(subprocess.check_output([
            *single, "--snapshot", first["source_sha256"], "--cursor", first["next_cursor"]]))
        self.assertEqual(expand_finding(second["findings"][0]), expected[1])
        cli = [STORE, "investigate", *base, "--journals", manifest, "--budget", "4096", "--limit", "1"]
        def run(*args):
            cmd = [*cli, *args]
            raw = subprocess.check_output(cmd)
            return json.loads(raw), len(raw)+sum(len(os.fsencode(a))+1 for a in cmd)
        page, cost = run("--total-budget", "4096")
        self.assertEqual(page["spent"], cost)
        pin, cursor = page["source_sha256"], page["next_cursor"]
        group, = page["findings"]
        self.assertEqual(group["failures"], 4)
        self.assertEqual([r["comparison"] for a in group["attempts"] for r in a["reads"]],
                         ["first_observed", "repeated", "changed"])
        self.assertNotIn("secret", json.dumps(page))
        packed, used = run("--compact", "--total-budget", "4096")
        self.assertEqual(packed["spent"], used)
        self.assertEqual(packed["g1"], [page["observed"][k] for k in
                         ("sessions", "failures", "without_verified_repeat", "groups")])
        def line(loc):
            return loc[0] if loc else None
        attempts = [[line(a["request"]), line(a["failure"]), line(a["next"]),
                     a["status"], a["target"],
                     [[line(r["request"]), line(r["result"]), r["comparison"],
                       line(r["prior"]), r["target"]] for r in a["reads"]]]
                    for a in group["attempts"]]
        self.assertEqual(packed["findings"], [dict(g=[group["run"], group["harness"],
                         group["journal_sha256"], attempts])])
        self.assertLess(used, cost)
        cont = ["--snapshot", pin, "--cursor", cursor]
        last, extra = run("--total-budget", "4096", *cont)
        self.assertEqual(last["spent"], cost+extra)
        self.assertEqual(last["findings"][0]["failures"], 2)
        self.assertEqual(last["coverage"], "complete")
        self.assertEqual(last["observed"], dict(sessions=1, failures=6, without_verified_repeat=2, groups=2))
        # Compare a terminal single-page exchange at its exact serialized
        # cost and one byte below, including the length of the CLI arguments.
        cli[-1] = "2"
        full, exact = run("--total-budget", "4096")
        self.assertEqual(full["coverage"], "complete")
        self.assertEqual(full["spent"], exact)
        self.assertEqual(run("--total-budget", str(exact))[0], full)
        partial, used = run("--total-budget", str(exact-1))
        self.assertEqual(partial["coverage"], "budget")
        self.assertEqual(partial["spent"], used)
        self.assertLess(used, exact)
        self.assertIsNone(partial["next_cursor"])
        cli[-1] = "1"
        for options in [[], ["--total-budget", "8192"], ["--compact", "--total-budget", "4096"]]:
            self.assertEqual(subprocess.run([*cli, *options, *cont], capture_output=True).returncode, 1)
        for modern in [True, False]:
            with server([ENGINE/"trace-mcp", db, "demo", "--journals", manifest], modern) as p:
                def exchange(i, **args):
                    params = dict(name="trace_investigate", arguments=dict(
                        budget=4096, group_repeats=True, limit=1, **args))
                    if modern:
                        params["_meta"] = META
                    frame = json.dumps(dict(jsonrpc="2.0", id=i, method="tools/call", params=params))+"   \n"
                    p.proc.stdin.write(frame)
                    p.proc.stdin.flush()
                    reply = p.lines.get(timeout=5)
                    return json.loads(reply), len(frame.encode())+len(reply.encode())
                msg, used = exchange(10, total_budget=4096)
                item = msg["result"]["structuredContent"]
                self.assertEqual(item["spent"], used)
                self.assertEqual(item["findings"], [group])
                msg, extra = exchange(11, total_budget=4096, snapshot=pin, cursor=item["next_cursor"])
                self.assertEqual(msg["result"]["structuredContent"]["spent"], used+extra)
                msg, used = exchange(12, total_budget=1024)
                short = msg["result"]["structuredContent"]
                self.assertEqual((short["findings"], short["coverage"], short["spent"]), ([], "budget", used))
                self.assertLessEqual(used, 1024)
                self.assertIn("error", exchange(13, total_budget=4096, _frame=0)[0])
                self.assertIn("error", exchange(14, journals=str(src))[0])
                msg, used = exchange(15, compact=True, total_budget=4096)
                result = msg["result"]["structuredContent"]
                self.assertEqual(result["spent"], used)
                self.assertEqual(result["findings"], packed["findings"])
                self.assertIn("error", exchange(16, compact=1)[0])
                msg, used = exchange(17, compact=True, total_budget=1024)
                result = msg["result"]["structuredContent"]
                self.assertEqual(result["spent"], used)
                self.assertLessEqual(used, 1024)
                self.assertIsNone(result["next_cursor"])
                self.assertEqual(result["findings"], packed["findings"][:len(result["findings"])])
        with src.open("ab") as out:
            out.write(b"unfinished tail")
        self.assertEqual(run("--total-budget", "4096")[0], page)
        src.write_bytes(src.read_bytes().replace(b"secret-A", b"secret-Z"))
        result = subprocess.run(cli, capture_output=True)
        self.assertEqual(json.loads(result.stdout)["error"], "stale_snapshot")

    def test_trace(self):
        self.check_server(self.trace, "trace_describe", {})
        with server(self.trace) as p:
            for tool in p.rpc("tools/list")["tools"]:
                self.assertTrue(tool["annotations"]["readOnlyHint"])
                self.assertFalse(tool["annotations"]["openWorldHint"])
                p.schemas[tool["name"]] = tool["outputSchema"]
            self.assertEqual(
                set(p.schemas),
                {"trace_describe", "trace_query", "trace_fetch", "trace_window", "trace_cite", "trace_report", "trace_investigate"},
            )
            info = p.call("trace_describe")["structuredContent"]
            self.assertEqual((info["runs"], info["events"]), (2, 7))
            pin = info["source_sha256"]
            args = {
                "sql": "SELECT id FROM events WHERE run=:r ORDER BY seq",
                "params": {"r": 1},
                "snapshot": pin,
                "limit": 2,
            }
            page = p.call("trace_query", **args)["structuredContent"]
            self.assertEqual(page["rows"], [[10], [11]])
            compact = p.rpc("tools/call", dict(name="trace_query", arguments=dict(args, compact=True)))
            self.assertEqual(compact["structuredContent"], page)
            self.assertEqual(compact["content"], [])
            self.assertTrue(p.call("trace_query", **args, compact=False)["content"])
            for invalid in [1, "true", None]:
                self.assertEqual(p.rpc("tools/call", dict(name="trace_query",
                    arguments=dict(args, compact=invalid)), fail=True)["code"], -32602)
            cursor = page["next_cursor"]
            export = p.call("trace_query", **args, html=True)["structuredContent"]
            self.assertEqual(export["next_cursor"], cursor)
            packed = p.rpc("tools/call", dict(name="trace_query", arguments=dict(args, compact=True, html=True)))
            self.assertEqual(packed["structuredContent"], export)
            self.assertEqual(packed["content"], [])
            self.assertNotIn("rows", export)
            replay = json.loads(html.unescape(export["html"].split("<pre>")[1].split("</pre>")[0]))
            self.assertEqual(replay, args)
            self.assertEqual(p.call("trace_query", **replay)["structuredContent"], page)
            self.assertEqual(
                p.rpc("tools/call", {"name": "trace_query", "arguments": dict(args, html="yes")},
                      fail=True)["code"], -32602)
            page = p.call("trace_query", **args, cursor=cursor)["structuredContent"]
            self.assertEqual(page["rows"], [[12], [13]])
            self.assertFalse(page["truncated"])
            self.assertEqual(
                p.call("trace_fetch", run=1, id=12)["structuredContent"]["event"][
                    "parent"
                ],
                10,
            )
            self.assertEqual(
                p.call("trace_fetch", run=1, id=99)["structuredContent"]["returned"], 0
            )
            self.assertEqual(
                p.call("trace_report")["structuredContent"]["recovery_tokens"], 18
            )
            self.assertIn(
                "<html", p.call("trace_report", html=True)["structuredContent"]["html"]
            )
            for bad in ({"db": "other"}, {"scope": "other"}, {"snapshot": "bad"}):
                self.assertEqual(
                    p.rpc(
                        "tools/call",
                        {"name": "trace_describe", "arguments": bad},
                        fail=True,
                    )["code"],
                    -32602,
                )
            for sql in (
                "DELETE FROM events",
                "SELECT * FROM checkpoint",
                "ATTACH ':memory:' AS x",
            ):
                self.assertTrue(p.call("trace_query", sql=sql)["isError"])
            self.assertEqual(
                p.call("trace_query", sql="SELECT count(*) FROM events")[
                    "structuredContent"
                ]["rows"],
                [[7]],
            )
            with self.source.open("ab") as f:
                f.write(b'{"scope":"foreign"}\n')
            self.ingest()
            self.assertEqual(
                p.call("trace_query", **replay, html=True)["structuredContent"]["error"],
                "stale_snapshot",
            )
            self.assertEqual(
                p.call("trace_query", **args)["structuredContent"]["error"],
                "stale_snapshot",
            )
            del args["snapshot"]
            self.assertEqual(
                p.call("trace_query", **args, cursor=cursor)["structuredContent"][
                    "error"
                ],
                "invalid_cursor",
            )

    def test_cancel(self):
        with server(self.trace) as p:
            sql = "WITH RECURSIVE t(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM t) SELECT sum(n) FROM t"
            p.send("tools/call", {"name": "trace_query", "arguments": {"sql": sql}})
            time.sleep(0.15)
            p.send("notifications/cancelled", {"requestId": p.seq}, notify=True)
            time.sleep(0.15)
            self.assertFalse(p.call("trace_describe")["isError"])
            self.assertTrue(p.lines.empty())


if __name__ == "__main__":
    unittest.main()
