"""Freeze experiment inputs, then audit exact Git byte spans and score all paired answers."""
import hashlib
import json
import math
import os
import random
import re
import sqlite3
import statistics
import subprocess
import sys
from collections import Counter
from pathlib import Path
from tokenizers import Tokenizer

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PIN = "f9c93dfb9b50edffe08f019b9ac840ef4dafe427"
WORK = Path(sys.argv[2]).resolve()
MODEL = Path(os.environ["CODE_ANSWER"])
EMBED = Path(os.environ["CODE_EMBED"])


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f,"sha256").hexdigest()


def freeze():
    files = [HERE/x for x in ["questions.json","gold.json","retrieve.py","answer.py","score.py"]]
    files += [HERE.parent/"experiments/2026-11-26-cross-file/README.md",WORK/"index.db",WORK/"config.json",
              ROOT/"examples/search-lab/target/release/sqlite-vec-search-lab",Path(json.loads((WORK/"config.json").read_text())["extension"])]
    files += list(MODEL.glob("*.safetensors")) + list(MODEL.glob("*.json")) + list(MODEL.glob("*.jinja"))
    files += [EMBED/x for x in ["config.json","model.safetensors","tokenizer.json"]]
    return {str(p):digest(p) for p in files}


def norm(item):
    value = str(item).strip().strip("\x60'\"").casefold()
    return {"sha-256":"sha256","floyd–warshall":"floyd-warshall"}.get(value,value)


def stats(values):
    return dict(p50=statistics.median(values),p95=sorted(values)[math.ceil(.95*len(values))-1])


def paired(diffs):
    rng = random.Random(20261126)
    samples = sorted(statistics.mean(rng.choices(diffs,k=len(diffs))) for _ in range(10000))
    return dict(delta=statistics.mean(diffs),ci=[samples[249],samples[9749]],wins=diffs.count(1),
                losses=diffs.count(-1),ties=diffs.count(0))


def score():
    qmap = {x["id"]:x for x in json.loads((HERE/"questions.json").read_text())}
    gold = {x["id"]:x for x in json.loads((HERE/"gold.json").read_text())}
    tok = Tokenizer.from_file(str(MODEL/"tokenizer.json"))
    tok.no_truncation()
    tok.no_padding()
    db = sqlite3.connect((WORK/"index.db").as_uri()+"?mode=ro",uri=True)
    sources = {}
    for path,rev,raw in db.execute("select path,revision,content from files"):
        git = subprocess.check_output(["git","-C",ROOT,"show",f"{PIN}:{path}"])
        assert raw==git and rev==PIN
        sources[path]=(raw,hashlib.sha256(raw).hexdigest())
    db.close()
    def byte_range(path,a,b):
        data=sources[path][0].splitlines(keepends=True)
        assert 1<=a<=b<=len(data)
        return len(b"".join(data[:a-1])),len(b"".join(data[:b]))
    def covers(spans,label):
        path,a,b = label
        lo,hi = byte_range(path,a,b)
        for s in sorted((s for s in spans if s["path"]==path),key=lambda s:s["byte_start"]):
            if s["byte_start"]<=lo<s["byte_end"]:
                lo=s["byte_end"]
        return lo>=hi
    cells = {}
    for line in (WORK/"traces.jsonl").read_text().splitlines():
        d = json.loads(line)
        key = (d["id"],d["arm"])
        assert key not in cells
        turns = d["turns"]
        assert [len(t["hits"]) for t in turns] == ([12] if key[1]=="one-shot" else [6,6])
        found = {s["id"]:s for t in turns for s in t["hits"]}
        rows = {r["id"]:r for r in d["fetched"]}
        assert {i:r["span"] for i,r in rows.items()} == found
        for r in d["fetched"]:
            s=r["span"]
            blob,h = sources[s["path"]]
            assert s["revision"]==PIN and s["repository"]=="cercova-studios/sqlite-vec" and s["file_sha256"]==h
            assert blob[s["byte_start"]:s["byte_end"]]==r["body"].encode()
            assert byte_range(s["path"],s["line_start"],s["line_end"])==(s["byte_start"],s["byte_end"])
        parts=[]
        for s in d["kept"]:
            assert found[s["id"]]==s
            parts.append(f'{s["path"]}:{s["line_start"]}-{s["line_end"]}\n{rows[s["id"]]["body"]}')
        assert "\n\n".join(parts)==d["packet"]
        assert len(tok.encode(d["packet"],add_special_tokens=False).ids)==d["tokens"]<=256
        assert all(0<d[x]<float("inf") for x in ["retrieval_ms","answer_ms","elapsed_ms"])
        assert d["elapsed_ms"]>=d["retrieval_ms"]+d["answer_ms"]
        label=gold[key[0]]
        assert len(set(x[0] for x in label["support"]))==2
        try:
            pred=json.loads(d["prediction"])
        except ValueError:
            pred=None
        valid=isinstance(pred,list) and len(pred)==2 and all(isinstance(x,str) for x in pred)
        components=sum(norm(x)==norm(y) for x,y in zip(pred,label["answer"])) if valid else 0
        cell=dict(id=key[0],arm=key[1],found=sum(covers(found.values(),s) for s in label["support"]),
                  returned=sum(covers(d["kept"],s) for s in label["support"]),em=int(components==2),
                  components=components,prediction=d["prediction"],unique=len(found),kept=len(parts),
                  **{k:d[k] for k in ["retrieval_ms","answer_ms","elapsed_ms","tokens","finish"]})
        cell["first"]=turns[0]["hits"][:6]
        cell["first_support"]=sum(covers(cell["first"],s) for s in label["support"])
        cells[key]=cell
    assert set(qmap)==set(gold) and set(cells)=={(q,a) for q in qmap for a in ["one-shot","iterative"]}
    for q in qmap:
        assert cells[q,"one-shot"]["first"]==cells[q,"iterative"]["first"]
    summary={}
    for arm in ["one-shot","iterative"]:
        rows=[cells[q,arm] for q in qmap]
        summary[arm]={k:sum(r[k] for r in rows) for k in ["found","returned","em","components","unique","kept","tokens","first_support"]}
        summary[arm].update(both_found=sum(r["found"]==2 for r in rows),both_returned=sum(r["returned"]==2 for r in rows),
                            noanswer=sum(r["prediction"].strip()=="noanswer" for r in rows),
                            finish=dict(Counter(r["finish"] for r in rows)),max_tokens=max(r["tokens"] for r in rows))
        for k in ["retrieval_ms","answer_ms","elapsed_ms"]:
            summary[arm][k]=stats([r[k] for r in rows])
    for k in ["returned","em","found"]:
        cast = (lambda x:int(x==2)) if k!="em" else int
        summary[k+"_paired"]=paired([cast(cells[q,"iterative"][k])-cast(cells[q,"one-shot"][k]) for q in qmap])
    summary["paired_ms"]={k:statistics.median(cells[q,"iterative"][k]-cells[q,"one-shot"][k] for q in qmap)
                           for k in ["retrieval_ms","answer_ms","elapsed_ms"]}
    for cell in cells.values():
        del cell["first"]
    (WORK/"per-question.json").write_text(json.dumps(list(cells.values()),indent=2)+"\n")
    (WORK/"summary.json").write_text(json.dumps(summary,indent=2)+"\n")
    print(json.dumps(summary,indent=2))


if __name__=="__main__":
    manifest=WORK/"freeze.json"
    if sys.argv[1]=="freeze":
        with manifest.open("x") as out:
            json.dump(freeze(),out,indent=2)
    elif sys.argv[1]=="score":
        assert freeze()==json.loads(manifest.read_text())
        score()
