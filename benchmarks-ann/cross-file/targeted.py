"""Compare six cross-file hits with continuing the initial hybrid ranking."""
import json
import re
import statistics
import sys
import time
from collections import Counter
from contextlib import closing
from pathlib import Path

import expand_two
import packing_controls as pc

ARMS = ("one-shot", "targeted")
PROTOCOL = pc.ROOT / "benchmarks-ann/experiments/2026-11-26-cross-file/TARGETED-PROTOCOL.md"
PATH = re.compile(r"(?<![\w./-])(?:[\w.-]+/)+[\w.-]+|\b[\w-]+\.(?:rs|py|c|h|toml|json|sh|go|ts)\b")
SYMBOL = re.compile(r"\b[A-Za-z][A-Za-z0-9_]{2,63}\b")
STAGES = ("initial", "second", "pack", "total")


def references(question, seeds):
    from retrieve import words
    weights = Counter()
    known = words(question)
    for rank, row in enumerate(seeds, 1):
        paths = {p.strip("./") for p in PATH.findall(row["body"])}
        names = {s for s in SYMBOL.findall(row["body"]) if "_" in s or re.search(r"[a-z][A-Z]", s)}
        for term in paths | names:
            if words(term) and len(term) <= 100:
                weights[term] += (1 + len(words(term) & known) + 2 * (term in paths)) / rank
    return sorted(weights, key=lambda t: (-weights[t], t))[:8]


def query(terms):
    return " OR ".join('"' + t + '"' for t in terms)


def run(question, arm, adapter, model, tok):
    from retrieve import words
    def call(op, **args):
        response = adapter.call(dict(op=op, corpus="code", args=args))
        if not response["ok"]:
            raise RuntimeError(response)
        return response["rows"]

    def search(**args):
        return [r["span"] for r in call("search", **args)]

    def fetch(spans):
        rows = call("fetch", spans=spans)
        assert [r["span"] for r in rows] == spans
        return rows

    start = time.perf_counter_ns()
    handles = search(mode="hybrid", text=query(sorted(words(question))),
                     vector=model.encode([question])[0].astype(float).tolist(),
                     candidates=50, limit=12 if arm == "one-shot" else 6)
    seeds = fetch(handles[:6])
    split = time.perf_counter_ns()
    info = {}
    if arm == "one-shot":
        more = handles[6:]
    else:
        seed_paths = {s["span"]["path"] for s in seeds}
        terms = references(question, seeds)
        tail = sorted(words(question.split("? ", 1)[-1]))
        scores = Counter()
        matches = {}
        ref_ids = set()
        pools = []
        for name, terms_for_search in (("reference", terms), ("question", tail)):
            pool = search(mode="lexical", text=query(terms_for_search), candidates=50, limit=50) if terms_for_search else []
            pools.append([s["id"] for s in pool])
            for rank, span in enumerate(pool, 1):
                if span["path"] in seed_paths:
                    continue
                key = span["id"]
                matches[key] = span
                scores[key] += 1 / (60 + rank)
                if name == "reference":
                    ref_ids.add(key)
        chosen = sorted(scores, key=lambda key: (key not in ref_ids, -scores[key], key))[:6]
        more = [matches[key] for key in chosen]
        info = dict(terms=terms, pools=pools, backfills=[k for k in chosen if k not in ref_ids])
        assert all(s["path"] not in seed_paths for s in more)
    assert len(more) == 6
    rows = seeds + fetch(more)
    packed_start = time.perf_counter_ns()
    result = pc.pack(question, rows, "whole", model, tok)
    end = time.perf_counter_ns()
    assert len({r["id"] for r in rows}) == 12
    timings = [(split-start), (packed_start-split), (end-packed_start), (end-start)]
    return dict(**result, rows=rows, **info), {k: v / 1e6 for k,v in zip(STAGES, timings, strict=True)}


def prepare():
    from model2vec import StaticModel
    from tokenizers import Tokenizer
    from retrieve import RustAdapter
    from rust_test_client import BINARY
    expand_two.inputs()
    frozen = pc.read(pc.BASE/"freeze.json")
    config = pc.BASE/"config.json"
    for path in (config, BINARY, Path(pc.read(config)["extension"])):
        assert pc.file_sha(path) == frozen[str(path)], path
    traces = pc.windows()
    questions = pc.read(pc.HERE/"questions.json")
    assert len(questions) == len(traces) == 18
    model = StaticModel.from_pretrained(str(pc.EMBED), force_download=False)
    tok = Tokenizer.from_file(str(pc.MODEL/"tokenizer.json"))
    tok.no_padding()
    tok.no_truncation()
    packets = {}
    with closing(RustAdapter(config)) as adapter:
        for arm in ARMS:
            run(questions[0]["question"], arm, adapter, model, tok)
        for i,q in enumerate(questions):
            key = q["id"]
            arms = {}
            for rep in range(3):
                for arm in (ARMS if (i+rep)%2 == 0 else ARMS[::-1]):
                    result, timing = run(q["question"], arm, adapter, model, tok)
                    assert result["rows"][:6] == traces[key]["fetched"][:6]
                    if arm == "one-shot":
                        assert result["rows"] == traces[key]["fetched"]
                        assert result["packet"] == traces[key]["packet"]
                    if arm not in arms:
                        arms[arm] = dict(**result, samples=[])
                    assert all(arms[arm][k] == v for k,v in result.items())
                    arms[arm]["samples"].append(timing)
            packets[key] = arms
    pc.OUT.mkdir(exist_ok=False)
    pc.save(pc.OUT/"packets.json", packets)
    pc.save(pc.OUT/"freeze.json", {p.name: pc.file_sha(p) for p in
            (pc.OUT/"packets.json", Path(__file__), PROTOCOL, Path(expand_two.__file__))})


def audit():
    from score import stats, paired
    from tokenizers import Tokenizer
    expand_two.inputs()
    freeze = pc.read(pc.OUT/"freeze.json")
    for p in (pc.OUT/"packets.json", Path(__file__), PROTOCOL, Path(expand_two.__file__)):
        assert pc.file_sha(p) == freeze[p.name]
    packets = pc.read(pc.OUT/"packets.json")
    labels = {g["id"]:g for g in pc.read(pc.HERE/"gold.json")}
    tok = Tokenizer.from_file(str(pc.MODEL/"tokenizer.json"))
    tok.no_padding()
    tok.no_truncation()
    blobs, cells = {}, {}
    for prediction in map(json.loads, (pc.OUT/"predictions.jsonl").read_text().splitlines()):
        q,arm = prediction["id"],prediction["arm"]
        p = packets[q][arm]
        ranges = []
        bodies = {}
        for row in p["rows"]:
            s = row["span"]
            path,a,b = s["path"],s["line_start"],s["line_end"]
            if path not in blobs:
                data = pc.read_blob(path)
                blobs[path] = pc.sha(data), data.splitlines(keepends=True)
            digest, lines = blobs[path]
            assert s["revision"] == pc.PIN and s["file_sha256"] == digest and row["id"] == s["id"]
            assert (s["byte_start"],s["byte_end"]) == (sum(map(len, lines[:a-1])),sum(map(len, lines[:b])))
            body = b"".join(lines[a-1:b]).decode()
            assert body == row["body"]
            ranges.append((path,a,b))
            bodies[path,a,b] = body
        blocks = [pc.cited(*r, bodies[tuple(r)]) for r in p["ranges"]]
        packet = "\n\n".join(blocks)
        assert packet == p["packet"] and pc.sha(packet.encode()) == prediction["packet_sha"]
        assert len(tok.encode(packet,add_special_tokens=False).ids) == p["tokens"] <= 256
        assert prediction["ms"] > 0 and 0 < prediction["generated"] <= 48 and prediction["finish"] in ("stop","length")
        def covered(ranges):
            points = {(path,n) for path,a,b in ranges for n in range(a,b+1)}
            return [all((path,n) in points for n in range(a,b+1)) for path,a,b in labels[q]["support"]]
        assert (q,arm) not in cells and len(p["samples"]) == 3
        cells[q,arm] = dict(id=q, arm=arm, first=covered(ranges[:6]), found=covered(ranges),
            delivered=covered(p["ranges"]), exact=pc.grade(prediction["prediction"],labels[q]),
            backfills=len(p.get("backfills",[])), tokens=p["tokens"], answer=prediction["ms"],
            **{stage:statistics.median(s[stage] for s in p["samples"]) for stage in STAGES})
    assert set(cells) == {(q,a) for q in labels for a in ARMS} and len(cells) == 36
    summary = {}
    for arm in ARMS:
        rows = [cells[q,arm] for q in labels]
        sums = {k:sum(sum(r[k]) for r in rows) for k in ("first","found","delivered")}
        both = {"both_"+k:sum(all(r[k]) for r in rows) for k in ("first","found","delivered")}
        summary[arm] = dict(**sums, **both, exact=sum(r["exact"] for r in rows), backfills=sum(r["backfills"] for r in rows),
            max_tokens=max(r["tokens"] for r in rows), **{k:stats([r[k] for r in rows]) for k in (*STAGES,"answer")},
            estimated_total=stats([r["total"]+r["answer"] for r in rows]))
    summary["paired"] = {}
    for k in ("found","delivered","exact"):
        def value(q,arm):
            r = cells[q,arm][k]
            return int(r if k=="exact" else all(r))
        summary["paired"][k] = paired([value(q,ARMS[1])-value(q,ARMS[0]) for q in labels])
    pc.save(pc.OUT/"per-question.json",list(cells.values()))
    pc.save(pc.OUT/"summary.json",summary)
    print(json.dumps(summary,indent=2))


if __name__ == "__main__":
    expand_two.ARMS = ARMS
    {"prepare":prepare, "predict":expand_two.predict, "audit":audit}[sys.argv[1]]()
