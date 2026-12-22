"""Exercise the standalone native trace-report CLI."""

import hashlib
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REPORT = (
    Path(os.environ.get("ENGINE_BIN", ROOT / "engine/target/debug")) / "trace-report"
)


def event(seq, status, *, run=1, parent=None, tokens=1, kind="call", args=None):
    row = {
        "scope": "demo",
        "run": run,
        "seq": seq,
        "id": 100 - seq,
        "kind": kind,
        "status": status,
        "parent": parent,
        "tokens": tokens,
        "payload": "DO_NOT_DISPLAY",
    }
    if kind == "call":
        row.update(tool="lookup", args=args if args is not None else {"x": "secret"})
    return row


class TraceReport(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.source = Path(directory.name) / "events.jsonl"

    def write(self, rows):
        raw = b"\r\n".join(json.dumps(r, ensure_ascii=False).encode() for r in rows)
        self.source.write_bytes(raw)
        return raw

    def cli(self, *args, code=0, scope="demo"):
        p = subprocess.run(
            [REPORT, self.source, "--scope", scope, *args],
            check=False,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(p.returncode, code, (p.stdout, p.stderr))
        self.assertNotIn("DO_NOT_DISPLAY", p.stdout + p.stderr)
        self.assertNotIn("secret", p.stdout + p.stderr)
        return p.stdout if "--html" in args and not code else json.loads(p.stdout)

    def test_reordered_retries_and_snapshot(self):
        rows = [
            event(0, "error", tokens=None, args={"a": "α", "b": True}),
            event(1, "ok", parent=100, args={"a": "α", "b": 1}),
            event(2, "error", parent=100, args={"b": True, "a": "α"}),
            event(3, "ok", kind="think", tokens=7),
            event(4, "ok", parent=100, args={"b": True, "a": "α"}),
            event(5, "ok", parent=100, args={"b": True, "a": "α"}),
            dict(event(0, "error"), scope="elsewhere"),
        ]
        raw = self.write(rows[::-1])
        report = self.cli()
        self.assertEqual(report["events"], 6)
        self.assertEqual(report["recovery_tokens"], 10)
        self.assertEqual(report["outcomes"]["recovered"], 1)
        evidence = report["examples"]["recovered"]
        for label, uid in [("failure", 100), ("first_retry", 98), ("recovery", 96)]:
            ref = evidence[label]
            data = raw[ref["offset"] : ref["offset"] + ref["bytes"]]
            self.assertEqual(json.loads(data)["id"], uid)
            self.assertEqual(hashlib.sha256(data).hexdigest(), ref["sha256"])
        saved = self.source.with_suffix(".json")
        saved.write_text(json.dumps(report))
        self.assertTrue(self.cli("--verify", saved)["verified"])
        evidence["failure"]["offset"] += 1
        saved.write_text(json.dumps(report))
        self.assertIn("mismatch", self.cli("--verify", saved, code=1)["error"])
        saved.write_text(json.dumps(self.cli()))
        self.write(rows)
        self.assertIn("mismatch", self.cli("--verify", saved, code=1)["error"])

    def test_decimal_arguments_keep_precision(self):
        raw = self.write(
            [
                event(0, "error", args={"a": 0.1}),
                event(1, "ok", parent=100, args={"a": 0.1}),
            ]
        )
        self.assertEqual(self.cli()["repeated"], 1)
        self.source.write_bytes(raw.replace(b"0.1", b"0.100000000000000001", 1))
        self.assertEqual(self.cli()["repeated"], 0)

    def test_distinct_outcomes(self):
        rows = []
        for run in range(5):
            rows.append(event(0, "error", run=run))
            rows.append(
                event(
                    1,
                    "ok" if run == 0 else "error",
                    run=run,
                    parent=100,
                    tokens=None,
                    args={} if run == 1 else None,
                )
            )
            if run != 4:
                rows.append(
                    event(
                        2, "interrupted" if run == 3 else "closed", run=run, kind="end"
                    )
                )
        self.write(rows)
        result = self.cli()
        self.assertEqual(
            result["outcomes"],
            {
                "recovered": 1,
                "abandoned": 1,
                "unresolved": 1,
                "interrupted": 1,
                "unknown": 1,
            },
        )
        self.assertEqual(result["repeated"], 4)
        self.assertEqual(result["complete_recoveries"], 0)
        self.assertIn("N/A", self.cli("--html"))

    def test_overlapping_intervals_and_zero_tokens(self):
        self.write(
            [
                event(0, "error"),
                event(1, "error", tokens=2),
                event(2, "ok", parent=99, tokens=0),
                event(3, "ok", parent=100, tokens=3),
            ]
        )
        report = self.cli()
        self.assertEqual(report["complete_recoveries"], 2)
        self.assertEqual(report["recovery_tokens"], 5)

    def test_closed_input_validation(self):
        first = event(0, "error")
        for rows in (
            [first, first],
            [first, event(2, "ok")],
            [first, event(1, "ok", parent=9)],
            [dict(first, tokens=True)],
            [dict(first, tokens=-1)],
            [dict(first, args=None)],
            [first, event(1, "closed", kind="end"), event(2, "ok")],
            [first, event(1, "error", parent=100), event(2, "ok", parent=99)],
            [dict(first, seq=False)],
            [dict(first, kind="unsupported")],
        ):
            with self.subTest(rows=rows):
                self.write(rows)
                self.assertIn("error", self.cli(code=1))
        for raw in (b'{"scope":"demo","scope":"demo"}', b"\xff", b"x" * (1024**2 + 1)):
            self.source.write_bytes(raw)
            self.assertIn("error", self.cli(code=1))

    def test_no_failures_and_escaped_html(self):
        scope = "<script>alert(1)</script>"
        self.write([dict(event(0, "ok"), scope=scope)])
        self.assertIn("no events", self.cli(code=1)["error"])
        report = self.cli(scope=scope)
        self.assertEqual(report["failures"], 0)
        self.assertEqual(report["examples"], {})
        page = self.cli("--html", scope=scope)
        self.assertNotIn("<script>", page)
        self.assertIn("&lt;script&gt;", page)
        self.assertIn("default-src 'none'", page)
        self.assertIn("N/A", page)


if __name__ == "__main__":
    unittest.main()
