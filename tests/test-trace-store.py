"""Exercise the persistent CLI across processes and compare the standalone report."""

import base64
import hashlib
from html import unescape
import json
import os
import sqlite3
import subprocess
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STORE = Path(os.environ.get("ENGINE_BIN", ROOT / "engine/target/debug")) / "trace-store"
REPORT = STORE.with_name("trace-report")
EXAMPLE = (ROOT / "examples" / "retries.ndjson").read_bytes().splitlines(keepends=True)


class TraceStore(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.db = Path(directory.name) / "investigation #1?.db"
        self.source = Path(directory.name) / "source.jsonl"
        self.source.write_bytes(b"".join(EXAMPLE))

    def test_local_question_coverage(self):
        demo = (ROOT / "examples/traces/child.ndjson").read_bytes().splitlines()
        items = [demo[0]]
        for i, service in enumerate(("api", "worker", "api")):
            event = json.loads(demo[2])
            event["payload"]["item"].update(
                id=f"failure-{i}", service=service, exit_code=i + 1, aggregated_output="")
            items.append(json.dumps(event).encode())
        self.source.write_bytes(b"\n".join(items) + b"\n")
        pin = self.invoke("ingest", self.source, "--format", "codex")["source_sha256"]
        packet = self.invoke("investigate", "--selection", "local", "--snapshot", pin, "--budget", "1024")
        raw = base64.urlsafe_b64decode(packet["i2"] + "===")

        def focus(text, snapshot=pin, status=0):
            proc = subprocess.run([STORE, "focus", "--scope", "demo", "--snapshot", snapshot,
                                   "--journal", self.source, "--question", text],
                                  input=raw, capture_output=True)
            self.assertEqual(proc.returncode, status, proc.stdout)
            return json.loads(proc.stdout)

        page = focus("Report the exit code for worker as a JSON map from service to code.")
        self.assertEqual((page["available"], page["question_coverage"], page["coverage"]),
                         (3, "covered", "complete"))
        item, = page["findings"]
        self.assertEqual((item["service"], item["exit_code"]), ("worker", 2))
        self.assertEqual(focus("anchor:" + str(item["anchor"]))["findings"][0]["citations"],
                         item["citations"])
        self.assertEqual(focus("service:api")["question_coverage"], "ambiguous")
        self.assertEqual(focus("service:worker and api")["question_coverage"], "ambiguous")
        self.assertEqual(focus("service:worker and missing")["question_coverage"], "partial")
        self.assertEqual(focus("tool:worker")["findings"], [])
        for text in ("service:worker and worker", "Why did worker fail?", "anchor:02"):
            unfiltered = focus(text)
            self.assertEqual(unfiltered["question_coverage"], "unsupported")
            self.assertEqual(len(unfiltered["findings"]), 3)
        self.assertEqual(focus("service:api", snapshot="0"*64, status=1)["error"], "stale_snapshot")
        self.source.write_bytes(self.source.read_bytes()+b"\n")
        self.assertIn("error", focus("service:api", status=1))

    def test_incomplete_local_page_cannot_prove_unique_service(self):
        demo = (ROOT / "examples/traces/child.ndjson").read_bytes().splitlines()
        items = [demo[0]]
        for i in range(129):
            event = json.loads(demo[2])
            event["payload"]["item"].update(id=str(i), aggregated_output="",
                                             service="api" if i in (0, 128) else "worker")
            items.append(json.dumps(event).encode())
        self.source.write_bytes(b"\n".join(items) + b"\n")
        pin = self.invoke("ingest", self.source, "--format", "codex")["source_sha256"]
        packet = self.invoke("investigate", "--selection", "local", "--snapshot", pin, "--budget", "4096")
        page = json.loads(subprocess.check_output(
            [STORE, "focus", "--scope", "demo", "--snapshot", pin, "--journal", self.source,
             "--question", "service:api"], input=base64.urlsafe_b64decode(packet["i2"] + "===")))
        self.assertEqual((page["coverage"], page["question_coverage"]), ("limit", "partial"))
        self.assertEqual((page["available"], len(page["findings"])), (128, 1))

    def invoke(self, command, *options, scope="demo", code=0, stdin=None):
        result = subprocess.run(
            [
                STORE,
                command,
                "--db",
                self.db,
                "--scope",
                scope,
                *options,
            ],
            capture_output=True,
            text=True,
            input=stdin,
            check=False,
            timeout=12,
        )
        self.assertEqual(result.returncode, code, (result.stdout, result.stderr))
        self.assertLessEqual(len(result.stdout.encode()), 65536)
        if "--html" in options and not code:
            return result.stdout
        return json.loads(result.stdout)

    def ingest(self, **kw):
        return self.invoke("ingest", self.source, **kw)

    def test_watch_checkpoint(self):
        def poll(code=0):
            return self.invoke("watch", self.source, "--format", "codex", "--polls", "1", code=code)

        start = b'{"type":"session_meta","payload":{"id":"one"}}\n{"type":"event_msg","payload":{"type":"task_started"}}\n'
        end = b'{"type":"event_msg","payload":{"type":"task_complete"}}\n'
        self.source.write_bytes(start + end[:15])
        first = poll()
        self.assertEqual((first["inserted"], first["pending"]), (1, True))
        self.source.write_bytes(start + end)
        second = poll()
        self.assertEqual((second["inserted"], second["pending"]), (1, False))
        self.assertEqual(poll()["inserted"], 0)
        self.assertEqual(self.invoke("describe", "--snapshot", first["source_sha256"], code=1)["error"], "stale_snapshot")
        self.source.write_bytes(start + end + end + b'invalid\n')
        self.assertEqual(poll(1)["error"], "invalid_input")
        self.assertEqual(self.invoke("describe")["source_sha256"], second["source_sha256"])
        self.source.write_bytes(start)
        self.assertEqual(poll(1)["error"], "source_changed")
        self.source.write_bytes(start.replace(b'one', b'two'))
        self.assertEqual(poll()["run"], 2)

    def query(self, sql, *opts, **kw):
        return self.invoke("query", "--sql", sql, *opts, **kw)

    def test_session_evidence(self):
        def write(harness, rows):
            self.source.write_text("".join(json.dumps(row) + "\n" for row in rows))
            self.invoke("ingest", self.source, "--format", harness)

        def event(kind, **fields):
            return {"type":"event_msg","payload":{"type":kind, **fields}}

        def item(status, code):
            return event("item_completed", item=dict(type="CommandExecution", id="secret-id",
                         status=status, exit_code=code, command="secret-command"))

        write("codex", [
            {"type":"session_meta","payload":{"id":"demo"}},
            event("token_count", info={"total_token_usage":{"input_tokens":100}}),
            item("completed", 0), item("failed", 2), item("failed", 2),
            event("token_count", info={"total_token_usage":{"input_tokens":20}}),
        ])
        call = {"type":"tool_use","name":"Read","id":"a"}
        write("claude-code", [
            *[{"type":"assistant","sessionId":"demo","message":{"id":"m","content":[call],
               "usage":{"input_tokens":n}}} for n in [2,7]],
            {"type":"user","sessionId":"demo","toolUseResult":{"interrupted":True},
             "message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":False}]}}
        ])
        info = self.invoke("describe")
        def run(name):
            return self.query(info["investigations"][name])["rows"]
        self.assertEqual(run("completion_health"), [[1,"command_completion",1,1,0,1]])
        self.assertEqual(run("completion_failures"), [[1,4,0,"command_completion","error",2]])
        self.assertEqual([r[3:8] for r in run("session_usage")], [[1,1,0,20,None],[1,1,0,7,None]])
        self.assertEqual([r[3:10] for r in run("session_health")],
                         [[0,0,0,0,0,0,0],[1,0,0,1,0,0,1]])
        self.assertNotIn(b"secret-", self.db.read_bytes())

    def test_watch_waits_for_records(self):
        self.source.write_bytes(b'{"type":"session_meta","payload":{"id":"one"}}\n')
        opts = [self.source, "--format","codex", "--polls", "1"]
        self.assertEqual(self.invoke("watch", *opts, code=1)["error"], "waiting_events")
        self.assertEqual(self.invoke("watch", *opts, "--interval-ms", "0", code=1)["error"], "invalid_input")
        self.source.write_bytes(b'{"type":')
        self.assertEqual(self.invoke("watch", *opts, code=1)["error"], "waiting_identity")

    def test_codex_boundary(self):
        cmd = [STORE, "boundary"]
        env = {**os.environ, "CODEX_TOOL_CALL_ID":"child"}
        marker = subprocess.check_output(cmd, env=env, text=True)
        self.assertEqual(json.loads(marker), {"trace_child_v1": hashlib.sha256(b"child").hexdigest()})
        declared = subprocess.check_output(cmd + ["--target", "/demo"], env=env, text=True)
        first, second = declared.splitlines()
        self.assertEqual(first + "\n", marker)
        self.assertEqual(json.loads(second), {"trace_target_v1": [
            hashlib.sha256(b"child").hexdigest(), hashlib.sha256(b"/demo").hexdigest()]})
        invalid = subprocess.run(cmd + ["--target", "relative"], env=env, capture_output=True, text=True)
        self.assertEqual(invalid.returncode, 1)
        self.assertEqual(json.loads(invalid.stdout)["error"], "invalid_input")
        env.pop("CODEX_TOOL_CALL_ID")
        absent = subprocess.run(cmd, env=env, capture_output=True, text=True)
        self.assertEqual(absent.returncode, 1)
        self.assertEqual(json.loads(absent.stdout)["error"], "invalid_input")
        self.assertFalse(self.db.exists())

    def test_direct_citations(self):
        source = ROOT / "examples/traces/claude.ndjson"
        pin = self.invoke("ingest", source, "--format", "claude-code")["source_sha256"]
        query = dict(snapshot=pin, scope="demo", run=1, ids=[3,4], anchor=4, budget=1024)
        raw = json.dumps(query, separators=(",", ":")).encode()
        cmd = [STORE, "cite", "--db", self.db, "--scope", "demo"]
        delivered = subprocess.check_output(cmd, input=raw + b"\n" + raw)
        first, second = delivered.splitlines(keepends=True)
        self.assertEqual(first, second)
        body = json.loads(first)
        self.assertEqual(body["snapshot"], pin)
        self.assertEqual([r[:3] for r in body["citations"]],
                         [[2,"model",2],[3,"call",2],[4,"result",3]])
        exact = [*cmd, "--exact-ids"]
        all_ids = json.dumps(query | {"ids": [2,3,4]}, separators=(",", ":")).encode()
        self.assertEqual(subprocess.check_output(exact, input=all_ids), first)
        room = 1024 - len(first) - len(all_ids) - sum(len(os.fsencode(x))+1 for x in exact)
        self.assertGreaterEqual(room, 0)
        self.assertEqual(subprocess.check_output(exact, input=all_ids+b" "*room), first)
        for invalid in [raw, all_ids+b" "*(room+1), all_ids.replace(b"1024",b"1023")]:
            refused = subprocess.run(exact, input=invalid, capture_output=True)
            self.assertEqual(refused.returncode, 1)
            self.assertNotIn("citations", json.loads(refused.stdout))
        for _, _, _, start, length, digest in body["citations"]:
            self.assertEqual(hashlib.sha256(source.read_bytes()[start:start+length]).hexdigest(), digest)
        pad = 1024 - len(first) - len(raw) - sum(len(os.fsencode(arg))+1 for arg in cmd)
        self.assertGreater(pad, 0)
        self.assertEqual(subprocess.check_output(cmd, input=raw+b" "*pad), first)
        for bad in [raw+b" "*(pad+1), raw.replace(b'"anchor":4', b'"anchor":true,"anchor":4'),
                    *(json.dumps(query | patch).encode() for patch in [
                        dict(ids=[4,3]), dict(ids=[4]), dict(ids=[3,4.0]), dict(ids=[True,4]),
                        dict(scope="elsewhere"), dict(snapshot="0"*64), dict(budget=1024.0),
                        dict(unchecked=True)])]:
            failure = subprocess.run(cmd,input=bad,capture_output=True)
            self.assertEqual(failure.returncode,1)
            self.assertNotIn("citations",json.loads(failure.stdout))

    def test_window_record_budget_and_missing_result(self):
        call = dict(type="tool_use", id="a", name="Read")
        calls = [dict(call, id=str(i)) for i in range(32)] + [call]
        request = dict(sessionId="session", type="assistant", message=dict(content=calls))
        result = dict(type="tool_result", tool_use_id="a", is_error=True)
        response = dict(sessionId="session", type="user", message=dict(content=[result]))

        def append(record):
            with self.source.open("a") as journal:
                print(json.dumps(record), file=journal)
            return self.invoke("ingest", self.source, "--format", "claude-code")["source_sha256"]

        def read(anchor, budget, *extra, code=0):
            return self.invoke("window", "--run", "1", "--id", str(anchor),
                               "--budget", str(budget), *extra, code=code)

        self.source.write_bytes(b"")
        pin = append(request)
        self.assertEqual(read(33, 4096, code=1)["error"], "invalid_input")
        self.assertEqual(read(33, 4096, "--snapshot", pin)["coverage"], "missing")
        pin = append(response)
        small = read(34, 1024, "--snapshot", pin)
        self.assertLessEqual(len(json.dumps(small, separators=(",", ":")).encode()), 1024)
        self.assertEqual(small["coverage"], "truncated")
        self.assertEqual(small["linked_ids"], [])
        self.assertEqual(small["parent_status"], "unknown")
        self.assertEqual([m[0] for m in small["members"]], [2])
        self.assertEqual(small["omitted"], [[1, 0, small["members"][0][1], "budget"]])
        short = read(34, 1024, "--snapshot", pin, "--compact")["v1"]
        self.assertEqual(short[8:10], [2, 0])
        self.assertEqual(short[10][0][4:], [34, [5]])
        self.assertEqual(short[11], small["omitted"])
        full = read(34, 4096, "--snapshot", pin)
        self.assertEqual(full["parent_status"], "error")
        self.assertEqual(full["linked_ids"], [33, 34])
        self.assertEqual([len(m[4]) for m in full["members"]], [33, 1])

    def test_window_refuses_unwitnessed_chain_and_oversized_anchor(self):
        # A Codex file change has no independent completion witness, so its
        # well-formed chain is unsupported rather than inconsistent.
        rows = [dict(type="session_meta", payload=dict(id="session")),
                dict(type="response_item", payload=dict(type="function_call", call_id="f", name="apply_patch")),
                dict(type="event_msg", payload=dict(type="item_completed",
                     item=dict(type="FileChange", id="f", status="completed"))),
                dict(type="response_item", payload=dict(type="function_call_output", call_id="f"))]
        self.source.write_text("".join(json.dumps(r) + "\n" for r in rows))
        pin = self.invoke("ingest", self.source, "--format", "codex")["source_sha256"]
        anchors = self.query("SELECT id FROM events WHERE kind IN ('call','result') ORDER BY id")["rows"]
        self.assertEqual(len(anchors), 2)
        for (anchor,) in anchors:
            failure = self.invoke("window", "--snapshot", pin, "--run", "1", "--id", str(anchor),
                                  "--budget", "4096", code=1)
            self.assertEqual(failure["error"], "unsupported_evidence")

        # When only the anchor's own record remains over budget, fail instead
        # of returning a window without its anchor.
        self.db = self.db.with_name("wide.db")
        calls = [dict(type="tool_use", id=str(i), name="Read") for i in range(120)]
        result = dict(type="tool_result", tool_use_id="0")
        rows = [dict(sessionId="s", type="assistant", message=dict(content=calls)),
                dict(sessionId="s", type="user", message=dict(content=[result]))]
        self.source.write_text("".join(json.dumps(r) + "\n" for r in rows))
        pin = self.invoke("ingest", self.source, "--format", "claude-code")["source_sha256"]
        (anchor,), = self.query("SELECT min(id) FROM events WHERE kind='call'")["rows"]
        for extra in ([], ["--compact"]):
            failure = self.invoke("window", "--snapshot", pin, "--run", "1", "--id", str(anchor),
                                  "--budget", "1024", *extra, code=1)
            self.assertEqual(failure["error"], "result_too_large")
        full = self.invoke("window", "--snapshot", pin, "--run", "1", "--id", str(anchor), "--budget", "16384")
        self.assertEqual(full["coverage"], "complete")

    def test_nested_commands_require_independent_matching_evidence(self):
        meta = dict(type="session_meta", payload=dict(id="session"))
        turn = dict(internal_chat_message_metadata_passthrough={"turn_id":"turn"})
        call = dict(type="response_item", payload=dict(type="custom_tool_call", name="exec",
                                                       call_id="parent", **turn))
        def marker(child):
            return json.dumps({"trace_child_v1":hashlib.sha256(child.encode()).hexdigest()},
                              separators=(",", ":")) + "\n"
        def child(key, thread_id="session", turn_id="turn"):
            item = dict(type="CommandExecution", id=key, status="failed", exit_code=7,
                        aggregated_output=marker(key)+"private-output")
            return dict(type="event_msg",payload=dict(type="item_completed",item=item,
                                                       thread_id=thread_id,turn_id=turn_id))
        def receipt(key, code=7):
            data = dict(chunk_id="chunk",wall_time_seconds=1,output=marker(key),exit_code=code)
            return dict(type="input_text",text=json.dumps(data))
        def returned(*parts):
            return dict(type="response_item", payload=dict(type="custom_tool_call_output",
                        call_id="parent", output=parts, **turn))
        def write(rows):
            self.source.write_text("".join(json.dumps(r)+"\n" for r in [meta,*rows]))
            self.invoke("ingest", self.source, "--format", "codex")
            return self.query("SELECT parent_id,child_id,result_id,receipt_id FROM nested_calls ORDER BY child_id")["rows"]

        a, b = child("a"), child("b")
        output = returned(receipt("b"), receipt("a"))
        self.assertEqual(write([call,a,b]), [])
        self.assertEqual(write([call,a,b,output]), [[1,2,4,6],[1,3,4,5]])
        pin = self.invoke("describe")["source_sha256"]
        def window(budget="1024", code=0, compact=False):
            return self.invoke("window","--run","1","--id","2","--budget",budget,
                               "--snapshot",pin,*(["--compact"] if compact else []),code=code)
        packet = window()
        compact = window(compact=True)["v1"]
        self.assertEqual([m[:4] for m in compact[10]], [m[:4] for m in packet["members"]])
        self.assertEqual([m[4:] for m in compact[10]],
                         [[1,[32]], [2,[[43,7]]], [4,[35,[8,7],[40,7]]]])
        self.assertEqual(packet["coverage"], "complete")
        self.assertEqual(packet["linked_ids"], [1,2,4,6])
        self.assertEqual([v[0] for m in packet["members"] for v in m[4]], [1,2,4,5,6])
        self.assertEqual(packet["parent_status"], "unknown")
        self.assertEqual(packet["recovery"], "unknown")
        self.assertEqual(packet["source_bytes"], sum(m[2] for m in packet["members"]))
        for bad in ["1023","16385","true","1024.0"]:
            self.assertEqual(window(bad,1)["error"], "invalid_input")
        original = self.db
        for index, mutation in enumerate(["UPDATE nested_calls SET receipt_id=5 WHERE child_id=2",
                             "UPDATE events SET offset=0 WHERE id=6",
                             "UPDATE events SET status='ok' WHERE id=2",
                             "UPDATE events SET kind='retry:2' WHERE id=1"]):
            self.db = original.with_name(f"mutation-{index}.db")
            write([call,a,b,output])
            with closing(sqlite3.connect(self.db)) as db:
                db.execute(mutation)
                db.commit()
            self.assertEqual(window(code=1)["error"], "invalid_evidence")
            self.assertEqual(window(code=1, compact=True)["error"], "invalid_evidence")
        self.db = original
        self.assertEqual(self.query("SELECT status FROM spans")["rows"], [["unknown"]])
        self.assertNotIn(b"private-output",self.db.read_bytes())
        self.assertEqual(self.query("SELECT * FROM boundary_keys",code=1)["error"], "SQLITE_AUTH")
        self.assertEqual(write([call,a,b,output,a]), [[1,3,4,5]])
        self.assertEqual(window(code=1)["error"], "stale_snapshot")
        self.assertEqual(write([call,a,b,output,a,call]), [])
        one = returned(receipt("a"))
        for i,rows in enumerate([
            [call,child("a",thread_id="wrong"),one], [call,child("a",turn_id="wrong"),one],
            [call,a,returned(receipt("a",0))], [call,a,returned(receipt("b"))],
            [call,a,returned(receipt("a"),receipt("a"))], [call,one,a], [a,call,one],
            [call,a,one,one], [call,a,returned()], [call,a,returned(dict(text=marker("a")))],
        ]):
            with self.subTest(case=i):
                self.db = self.db.with_name(f"nested-{i}.db")
                self.assertEqual(write(rows), [])

    def test_codex_direct_mcp_evidence(self):
        meta = dict(type="session_meta", payload=dict(id="session"))
        turn = dict(internal_chat_message_metadata_passthrough={"turn_id":"turn"})
        call = dict(type="response_item", payload=dict(type="function_call", call_id="x",
                    name="read", namespace="mcp__demo", arguments='{"key":"private-arg"}', **turn))
        item = dict(type="McpToolCall", id="x", server="demo", tool="read",
                    arguments={"key":"private-arg"}, status="failed")
        def completion(**changes):
            return dict(type="event_msg",payload=dict(type="item_completed", thread_id="session",
                        turn_id="turn", item={**item, **changes}))
        output = dict(type="response_item",payload=dict(type="function_call_output", call_id="x", **turn))
        def write(rows):
            self.source.write_text("".join(json.dumps(r)+"\n" for r in [meta,*rows]))
            return self.invoke("ingest", self.source, "--format", "codex")
        def status():
            return self.query("SELECT status,completion_id,result_id FROM spans")["rows"]

        write([call,completion()])
        self.assertEqual(status(), [["unknown",None,None]])
        self.assertEqual(self.invoke("investigate", "--budget", "1024")["findings"], [])
        rows = [call,completion(),output]
        write(rows)
        self.assertEqual(status(), [["error",2,3]])
        failure, = self.invoke("investigate", "--budget", "1024")["findings"]
        self.assertEqual((failure["kind"], failure["anchor"], failure["tool"]), ("mcp_completion", 2, "read"))
        self.assertEqual([c[0] for c in failure["citations"]], [1, 2, 3])
        self.assertNotIn("private-arg", json.dumps(failure))
        info = self.invoke("describe")
        self.assertEqual(self.query(info["investigations"]["tool_failures"])["rows"][0][-2:], [1,2])
        self.assertEqual(self.query(info["investigations"]["linked_completions"])["rows"], [[1,1,2,3,"error"]])
        def mcp_window(code=0):
            return self.invoke("window","--snapshot",self.invoke("describe")["source_sha256"],
                               "--run","1","--id","2","--budget","4096",code=code)
        self.assertEqual(mcp_window()["parent_status"], "error")
        self.assertNotIn(b"private-arg", self.db.read_bytes())
        for sql in ["SELECT * FROM mcp_keys",
                    "WITH spans AS (SELECT signature FROM mcp_keys) SELECT * FROM spans"]:
            self.assertEqual(self.query(sql, code=1)["error"], "SQLITE_AUTH")
        write(rows+[completion(status="completed")])
        self.assertEqual(mcp_window(1)["error"], "invalid_evidence")
        self.assertEqual(status(), [["unknown",None,3]])
        wrong_turn = {**output,"payload":{**output["payload"],"internal_chat_message_metadata_passthrough":{"turn_id":"other"}}}
        cases = [[call,completion(**change),output] for change in [
            dict(id="nested"),dict(tool="other"),dict(server="other"),dict(status="pending"),
            dict(arguments={}),dict(type="CommandExecution")]]
        cases += [[call,call,completion(),output],[call,completion(),output,output],
                  [call,output,completion()],[completion(),call,output],[call,completion(),wrong_turn]]
        for i,case in enumerate(cases):
            with self.subTest(case=i):
                self.db = self.db.with_name(f"case{i}.db")
                write(case)
                self.assertEqual(status()[0][:2], ["unknown",None])

    def same_report(self):
        output = subprocess.check_output(
            [REPORT, self.source, "--scope", "demo"]
        )
        self.assertEqual(self.invoke("report"), json.loads(output))

    def test_query_report(self):
        self.ingest()
        pin = self.invoke("describe")["source_sha256"]
        sql = 'SELECT id, ? AS "<img>", NULL AS missing FROM events ORDER BY run,seq'
        options = ("--params", '["</pre><script>bad()</script>"]', "--limit", "2")
        page = self.query(sql, *options)
        html = self.query(sql, *options, "--html")
        self.assertIn(pin, html)
        self.assertIn(page["next_cursor"], html)
        self.assertIn("More rows available", html)
        self.assertIn("&lt;img&gt;", html)
        self.assertNotIn("<script>", html)
        self.assertIn("NULL", html)
        self.assertIn("default-src 'none'", html)
        self.assertEqual(html, self.query(sql, *options, "--html-json")["html"])
        later = self.query(sql, *options, "--cursor", page["next_cursor"], "--html")
        self.assertIn(page["next_cursor"], later)
        self.assertNotEqual(html, later)
        replay = unescape(later.split("<pre>")[1].split("</pre>")[0])
        self.assertEqual(self.invoke("query", "--input-json", "--html", stdin=replay), later)
        for flag, value in [("--snapshot", pin), ("--limit", "2"), ("--cursor", page["next_cursor"])]:
            self.assertEqual(self.invoke("query", "--input-json", flag, value, stdin=replay,
                                         code=1)["error"], "invalid_input")
        self.source.write_bytes(self.source.read_bytes() + b'{"scope":"other"}\n')
        self.ingest()
        self.assertEqual(self.invoke("query", "--input-json", stdin=replay, code=1)["error"],
                         "stale_snapshot")
        self.assertIn("No matching rows", self.query("SELECT id FROM events WHERE 0", "--html"))
        self.assertEqual(self.query("SELECT 1", "--html", "--snapshot", "0"*64, code=1)["error"],
                         "stale_snapshot")
        self.assertEqual(self.query("SELECT * FROM checkpoint", "--html", code=1)["error"], "SQLITE_AUTH")
        large = "SELECT ?"
        self.assertEqual(self.query(large, "--params", json.dumps(["&"*9000]), "--html", code=1)["error"],
                         "result_too_large")

    def test_incremental_replay_and_snapshot_pinning(self):
        self.source.write_bytes(EXAMPLE[0].rstrip())
        first = self.ingest()
        self.assertEqual(first["inserted"], 1)
        self.same_report()
        self.assertEqual(self.invoke("report")["outcomes"]["unknown"], 1)
        self.assertEqual(self.ingest()["inserted"], 0)
        with self.source.open("ab") as out:
            out.write(b"\r\n" + b"".join(EXAMPLE[1:4]))
        second = self.ingest()
        self.assertEqual(second["inserted"], 3)
        self.same_report()
        self.assertEqual(self.invoke("report")["recovery_tokens"], 18)
        self.assertEqual(
            self.query("select 1", "--snapshot", first["source_sha256"], code=1)[
                "error"
            ],
            "stale_snapshot",
        )
        self.assertEqual(
            self.query(
                "select count(*) from events", "--snapshot", second["source_sha256"]
            )["rows"],
            [[4]],
        )
        with self.source.open("ab") as out:
            out.write(b"".join(EXAMPLE[4:]))
        self.assertEqual(self.ingest()["inserted"], 3)
        before = self.db.read_bytes()
        self.assertEqual(self.ingest()["inserted"], 0)
        self.assertEqual(self.db.read_bytes(), before)
        self.same_report()
        page = subprocess.check_output(
            [REPORT, self.source, "--scope", "demo", "--html"],
            text=True,
        )
        self.source.unlink()
        self.assertEqual(self.invoke("report", "--html"), page)
        self.assertEqual(self.query("select count(*) from runs")["rows"], [[2]])

    def test_rollback_and_repair(self):
        prefix = EXAMPLE[0]
        self.source.write_bytes(prefix)
        self.ingest()
        report = self.invoke("report")
        for tail in (
            EXAMPLE[1] + b"{",
            EXAMPLE[1] + EXAMPLE[0],
            EXAMPLE[2],
            EXAMPLE[1] + EXAMPLE[2].replace(b'"parent":10', b'"parent":99'),
        ):
            self.source.write_bytes(prefix + tail)
            self.assertIn("error", self.ingest(code=1))
            self.assertEqual(self.invoke("report"), report)
        for changed in (
            prefix[:-1],
            prefix.replace(b"fetch", b"other"),
            prefix.replace(b"fetch", b"other") + EXAMPLE[1],
        ):
            self.source.write_bytes(changed)
            self.assertEqual(self.ingest(code=1)["error"], "source_changed")
            self.assertEqual(self.invoke("report"), report)
        self.source.write_bytes(prefix + EXAMPLE[1] + EXAMPLE[2])
        self.assertEqual(self.ingest()["inserted"], 2)
        self.same_report()

    def test_scope_and_provenance(self):
        foreign = EXAMPLE[0].replace(b"demo", b"else").replace(b"fetch", b"PRIVATE")
        self.source.write_bytes(foreign + b"".join(reversed(EXAMPLE)))
        receipt = self.ingest()
        self.assertEqual(receipt["events"], 7)
        self.assertEqual(
            receipt["source_sha256"],
            hashlib.sha256(self.source.read_bytes()).hexdigest(),
        )
        self.assertNotIn(b"PRIVATE", self.db.read_bytes())
        self.assertNotIn(b'"page"', self.db.read_bytes())
        self.same_report()
        for action in ("describe", "query", "report"):
            self.assertEqual(
                self.invoke(action, scope="else", code=1)["error"], "wrong_scope"
            )
        self.assertEqual(self.ingest(scope="else", code=1)["error"], "wrong_scope")
        with self.source.open("ab") as f:
            f.write(foreign)
        new = self.ingest()
        self.assertNotEqual(new["source_sha256"], receipt["source_sha256"])
        self.assertEqual(new["inserted"], 0)
        self.same_report()

    def test_discovery_queries_and_limits(self):
        self.ingest()
        info = self.invoke("describe")
        self.assertEqual(set(info["tables"]), {"runs", "events", "outcomes"})
        self.assertEqual(
            self.query(info["example"])["rows"], [["interrupted", 1], ["recovered", 1]]
        )
        sql = """SELECT e.tool,o.cost,e.id,s.id FROM outcomes o
               JOIN events e ON e.run=o.run AND e.seq=o.seq
               JOIN events s ON s.run=o.run AND s.seq=o.win WHERE o.run=:run"""
        result = self.invoke("query", "--params", '{"run":1}', stdin=sql)
        self.assertEqual(result["rows"], [["fetch", 18, 10, 12]])
        self.assertFalse(result["truncated"])
        self.assertEqual(
            self.query("SELECT id FROM events WHERE run=?", "--params", "[999]")[
                "rows"
            ],
            [],
        )
        self.assertTrue(
            self.query("SELECT run FROM runs ORDER BY run", "--limit", "1")["truncated"]
        )
        self.assertFalse(
            self.query("SELECT run FROM runs", "--limit", "2")["truncated"]
        )
        self.assertIn("error", self.query("SELECT 1", "--limit", "201", code=1))
        self.assertTrue(
            self.query(
                "SELECT ? FROM events",
                "--params",
                json.dumps(["x" * 12000]),
                "--limit",
                "7",
            )["truncated"]
        )

    def test_continuation_and_fetch(self):
        digest = self.ingest()["source_sha256"]
        sql = "SELECT id FROM events WHERE run=? ORDER BY seq"
        page = self.query(sql, "--params", "[1]", "--limit", "1")
        self.assertEqual(page["returned"], 1)
        token = page["next_cursor"]
        rest = self.invoke(
            "query",
            "--input-json",
            "--cursor",
            token,
            stdin=json.dumps({"sql": sql, "params": [1]}),
        )
        self.assertEqual(page["rows"] + rest["rows"], [[10], [11], [12], [13]])
        self.assertNotIn("next_cursor", rest)
        for changed, binding in [(sql, "[2]"), (sql + " DESC", "[1]")]:
            self.assertEqual(
                self.query(changed, "--params", binding, "--cursor", token, code=1)[
                    "error"
                ],
                "invalid_cursor",
            )
        event = self.invoke("fetch", "--run", "1", "--id", "10", "--snapshot", digest)[
            "event"
        ]
        self.assertEqual(event["digest"], hashlib.sha256(EXAMPLE[0]).hexdigest())
        self.assertNotIn("args", event)
        empty = self.invoke("fetch", "--run", "1", "--id", "90")
        self.assertEqual(
            (empty["returned"], empty["event"], empty["scope"]), (0, None, "demo")
        )

    def test_byte_continuation_and_recovery(self):
        self.ingest()
        sql = "SELECT id,? FROM events ORDER BY run,seq"
        args = ("--params", json.dumps(["x" * 12000]))
        page = self.query(sql, *args)
        self.assertTrue(page["truncated"])
        rest = self.query(sql, *args, "--cursor", page["next_cursor"])
        self.assertEqual(
            [r[0] for r in page["rows"] + rest["rows"]], [10, 11, 12, 13, 20, 21, 22]
        )
        self.assertIn(
            "describe", self.query("SELECT tools FROM events", code=1)["next"]
        )
        self.assertEqual(self.query("SELECT tool FROM events WHERE 0")["returned"], 0)

    def test_parameter_errors_and_empty_pin(self):
        self.ingest()
        for raw in ('{"a":1,"a":2}', "[NaN]", "[1e999]", "[[1]]", "{}[]"):
            with self.subTest(raw=raw):
                result = self.query("SELECT :a", "--params", raw, code=1)
                self.assertEqual(result["error"], "invalid_input")
        self.assertEqual(
            self.invoke("describe", "--snapshot", "", code=1)["error"], "stale_snapshot"
        )

    def test_failed_append_preserves_unterminated_citation(self):
        prefix = EXAMPLE[0].rstrip()
        self.source.write_bytes(prefix)
        snapshot = self.ingest()["source_sha256"]
        original = self.invoke("report")
        self.source.write_bytes(prefix + b"\n" + EXAMPLE[1] + b"{")
        self.ingest(code=1)
        self.assertEqual(self.invoke("report", "--snapshot", snapshot), original)
        self.source.write_bytes(prefix + b"\n" + EXAMPLE[1])
        self.assertEqual(self.ingest()["inserted"], 1)
        self.same_report()

    def test_read_only_boundary(self):
        self.invoke("describe", code=1)
        self.assertFalse(self.db.exists())
        self.ingest()
        before = self.db.read_bytes()
        for sql in (
            "DELETE FROM events",
            "PRAGMA user_version=12",
            "SELECT * FROM sqlite_master",
            "SELECT count(*) FROM checkpoint",
            "ATTACH ':memory:' AS other",
            "SELECT load_extension('none')",
            "SELECT 1; SELECT 2",
            "SELECT * FROM pragma_database_list",
            "WITH x AS (SELECT 1) UPDATE events SET tokens=0",
            "SELECT zeroblob(1000)",
        ):
            with self.subTest(sql=sql):
                self.assertIn("error", self.query(sql, code=1))
        self.assertEqual(self.db.read_bytes(), before)

    def test_unrelated_database_untouched(self):
        with closing(sqlite3.connect(self.db)) as db:
            db.execute("CREATE TABLE keep(id)")
        before = self.db.read_bytes()
        self.assertEqual(self.ingest(code=1)["error"], "wrong_store")
        self.assertEqual(before, self.db.read_bytes())


if __name__ == "__main__":
    unittest.main()
