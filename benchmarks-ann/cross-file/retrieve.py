"""Build a disposable code index or serve frozen retrieval policies over JSONL."""
import hashlib
import io
import json
import os
import re
import sqlite3
import subprocess
import sys
import tarfile
import time
from collections import Counter
from contextlib import closing
from pathlib import Path

import numpy as np
from model2vec import StaticModel
from tokenizers import Tokenizer

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PIN = "f9c93dfb9b50edffe08f019b9ac840ef4dafe427"
EMBED = Path(os.environ["CODE_EMBED"])
MODEL = Path(os.environ["CODE_ANSWER"])
WORK = Path(sys.argv[2]).resolve()
sys.path.insert(0, str(ROOT / "examples/search-lab"))
from rust_test_client import RustAdapter

STOP = set("which what the that this with does how from when and for its into use does what which does after before it that to the in of a an on is as at its each do does what".split())


def source_files():
    archive = subprocess.check_output(["git", "-C", ROOT, "archive", PIN, "Makefile", "examples",
                                       "bindings", "lance", "scripts"])
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        for obj in sorted(tar.getmembers(), key=lambda e: e.name):
            path = Path(obj.name)
            if not obj.isfile() or (path.name != "Makefile" and path.suffix not in
                {".c", ".h", ".py", ".rs", ".ts", ".js", ".sh", ".go", ".toml", ".rb", ".sql"}
                and obj.name != "examples/search-lab/src/tool-arguments.json"):
                continue
            if path.parent == Path("bindings/rust") and path.suffix in {".h", ".c"}:
                continue
            yield obj.name, tar.extractfile(obj).read()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write(path, data):
    with path.open("x") as file:
        json.dump(data, file, indent=2)
        file.write("\n")


def words(s):
    return set(re.findall(r"[a-z0-9]+", re.sub(r"([a-z])([A-Z])", r"\1 \2", s).lower())) - STOP


def build(encoder):
    assert subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip() == PIN
    dbpath = WORK / "index.db"
    dbpath.touch(exist_ok=False)
    extension = ROOT / "dist" / ("vec0.dylib" if sys.platform == "darwin" else "vec0.so")
    docs = []
    with closing(sqlite3.connect(dbpath)) as db:
        db.enable_load_extension(True)
        db.load_extension(str(extension))
        db.enable_load_extension(False)
        db.executescript("""
        create table files(id integer primary key, path text, revision text, content blob);
        create table documents(id integer primary key, source_id text, tenant text, valid_from integer,
          valid_to integer, invalidated_at integer, file_id integer, byte_start integer, byte_end integer, body text);
        create virtual table lexical using fts5(text);
        create virtual table vectors using vec0(embedding float[256]);
        create table edges(src integer, dst integer);
        """)
        for fid, (path, raw) in enumerate(source_files(), 1):
            db.execute("insert into files values (?,?,?,?)", (fid, path, PIN, raw))
            lines = raw.split(b"\n")
            offset = 0
            for pos in range(0, len(lines), 6):
                end = min(len(raw), offset + sum(len(line)+1 for line in lines[pos:pos+8]))
                body = raw[offset:end].decode()
                if body.strip():
                    key = len(docs)+1
                    text = f"{path}\n{body}"
                    db.execute("insert into documents values (?,?,'local',0,null,null,?,?,?,?)",
                               (key,path,fid,offset,end,body))
                    db.execute("insert into lexical(rowid,text) values (?,?)", (key,text))
                    docs.append(text)
                offset += sum(len(line)+1 for line in lines[pos:pos+6])
        vecs = encoder.encode(docs, use_multiprocessing=False).astype("<f4")
        assert vecs.shape == (len(docs),256) and np.isfinite(vecs).all()
        for key,v in enumerate(vecs,1):
            db.execute("insert into vectors(rowid,embedding) values (?,?)", (key,v.tobytes()))
        db.commit()
        assert db.execute("pragma integrity_check").fetchall() == [("ok",)]
        print(f"{fid} files, {len(docs)} spans, {dbpath.stat().st_size} bytes")
    write(WORK/"config.json",dict(database=str(dbpath),extension=str(extension),corpora=dict(code=dict(
        documents="documents",vectors="vectors",fts="lexical",edges="edges",tenant="local",as_of=0,
        dimensions=256,source_spans=dict(repository="cercova-studios/sqlite-vec",files="files")))))


def followup(question, rows):
    known = words(question)
    candidates = Counter()
    for rank, row in enumerate(rows,1):
        for symbol in set(re.findall(r"\b[A-Za-z][A-Za-z0-9_]{3,63}\b", row["body"])):
            if "_" not in symbol and not re.search(r"[a-z][A-Z]",symbol):
                continue
            parts = words(symbol)
            novel = parts - known
            if novel:
                candidates[symbol] += (1 + len(parts & known)) * (1 + min(len(novel),3)/4) / rank
    symbols = sorted(candidates, key=lambda s:(-candidates[s],s))[:3]
    return " ".join([question.split("? ")[-1], *symbols])


def block(row):
    s = row["span"]
    return f'{s["path"]}:{s["line_start"]}-{s["line_end"]}\n{row["body"]}'


def run(q, arm, adapter, encoder, tok):
    start = time.perf_counter_ns()
    def call(op, args):
        response = adapter.call(dict(op=op,corpus="code",args=args))
        if not response["ok"]:
            raise RuntimeError(response)
        return response["rows"]

    def turn(query, n):
        terms = sorted(words(query))
        lexical = " OR ".join('"'+word+'"' for word in terms)
        vector = encoder.encode([query])[0].astype(float).tolist()
        hits = call("search", dict(mode="hybrid",text=lexical,vector=vector,candidates=50,limit=n))
        spans = [row["span"] for row in hits]
        rows = call("fetch", dict(spans=spans))
        assert [r["span"] for r in rows] == spans and len(rows) == n
        return dict(query=query,hits=spans), rows

    initial, rows = turn(q, 12 if arm=="one-shot" else 6)
    turns = [initial]
    if arm=="iterative":
        second, more = turn(followup(q,rows),6)
        turns.append(second)
        rows.extend(more)
    distinct = list({r["id"]: r for r in rows}.values())
    parts = q.split("? ",1)
    texts = [block(r) for r in distinct]
    vectors = encoder.encode(texts).astype("float32")
    ranked = []
    for part,v in zip(parts,encoder.encode(parts).astype("float32"),strict=True):
        terms = words(part)
        scores = vectors @ v + np.array([len(terms & words(t))/max(len(terms),1) for t in texts])
        ranked.append(sorted(range(len(texts)), key=lambda i:(-scores[i], distinct[i]["id"])))
    kept = []
    packet = ""
    for pair in zip(*ranked,strict=True):
        for i in pair:
            span = distinct[i]["span"]
            if any(s["path"]==span["path"] and s["byte_start"]<span["byte_end"] and span["byte_start"]<s["byte_end"] for s in kept):
                continue
            candidate = "\n\n".join(filter(None,[packet,texts[i]]))
            if len(tok.encode(candidate,add_special_tokens=False).ids)<=256:
                packet = candidate
                kept.append(span)
    tokens = len(tok.encode(packet,add_special_tokens=False).ids)
    ms = (time.perf_counter_ns()-start)/1e6
    return dict(turns=turns,fetched=distinct,kept=kept,packet=packet,tokens=tokens,retrieval_ms=ms)


if __name__ == "__main__":
    encoder = StaticModel.from_pretrained(str(EMBED), force_download=False)
    if sys.argv[1]=="build":
        build(encoder)
    elif sys.argv[1]=="serve":
        tok = Tokenizer.from_file(str(MODEL/"tokenizer.json"))
        tok.no_padding()
        tok.no_truncation()
        with closing(RustAdapter(WORK/"config.json")) as adapter:
            for line in sys.stdin:
                args = json.loads(line)
                print(json.dumps(run(args["question"],args["arm"],adapter,encoder,tok)), flush=True)
    else:
        raise ValueError("expected build or serve")
