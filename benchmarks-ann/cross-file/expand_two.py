"""Compare frozen one-shot windows with two neighboring lines at each boundary."""
import json
import math
import sqlite3
import statistics
import sys
import time
from contextlib import closing
from itertools import accumulate
from pathlib import Path

import packing_controls as pc

ARMS = ("original", "expanded")
PROTOCOL = pc.ROOT / "benchmarks-ann/experiments/2026-11-26-cross-file/EXPANSION-PROTOCOL.md"


def expand(rows, db):
    files = {}
    result = []
    for row in rows:
        s = row["span"]
        p = s["path"]
        if p not in files:
            rev, raw = db.execute("select revision,content from files where path=?", (p,)).fetchone()
            assert rev == pc.PIN
            raw_lines = pc.source_lines(raw.decode())
            offsets = list(accumulate((len(line.encode()) for line in raw_lines), initial=0))
            files[p] = (pc.sha(raw), raw, offsets)
        digest, raw, offsets = files[p]
        assert s["revision"] == pc.PIN and digest == s["file_sha256"]
        a, b = s["line_start"], s["line_end"]
        assert [offsets[a-1], offsets[b]] == [s["byte_start"], s["byte_end"]]
        assert raw[offsets[a-1]:offsets[b]].decode() == row["body"]
        a, b = max(1,a-2), min(len(offsets)-1,b+2)
        bounds = dict(line_start=a,line_end=b,byte_start=offsets[a-1],byte_end=offsets[b])
        result.append(dict(id=row["id"],span=s | bounds,body=raw[offsets[a-1]:offsets[b]].decode()))
    return result


def inputs():
    pc.verify_inputs()
    assert pc.file_sha(pc.HERE/"packing_controls.py") == "1b0d3817cd8333e619f945551bf445736b1164323de1dc0fbcbfa8648c77d3e1"


def prepare():
    from model2vec import StaticModel
    from tokenizers import Tokenizer
    inputs()
    traces = pc.windows()
    questions = pc.read(pc.HERE/"questions.json")
    assert len(questions)==len(traces)==18
    encoder = StaticModel.from_pretrained(str(pc.EMBED),force_download=False)
    tok = Tokenizer.from_file(str(pc.MODEL/"tokenizer.json"))
    tok.no_padding()
    tok.no_truncation()
    pc.OUT.mkdir(exist_ok=False)
    packets={}
    uri=(pc.BASE/"index.db").as_uri()+"?mode=ro&immutable=1"
    with closing(sqlite3.connect(uri,uri=True)) as db:
        warm=traces[questions[0]["id"]]["fetched"]
        for rows in (warm,expand(warm,db)):
            pc.pack("Which file is referenced? Which tool is used?",rows,"whole",encoder,tok)
        for i,q in enumerate(questions):
            key=q["id"]
            trace=traces[key]
            rows=trace["fetched"]
            assert len(rows)==len({r["id"] for r in rows})==12
            assert [r["span"] for r in rows]==trace["turns"][0]["hits"]
            arms={}
            for rep in range(3):
                for arm in (ARMS if (rep+i)%2==0 else ARMS[::-1]):
                    start=time.perf_counter_ns()
                    candidates=expand(rows,db) if arm=="expanded" else rows
                    packed_start=time.perf_counter_ns() if arm=="expanded" else start
                    result=pc.pack(q["question"],candidates,"whole",encoder,tok)
                    end=time.perf_counter_ns()
                    result["candidates"]=[c["span"] for c in candidates]
                    if arm not in arms:
                        arms[arm]=dict(**result,samples=[])
                    assert all(arms[arm][k]==v for k,v in result.items())
                    arms[arm]["samples"].append(dict(expand=(packed_start-start)/1e6,
                        pack=(end-packed_start)/1e6,prep=(end-start)/1e6))
            assert arms["original"]["packet"]==trace["packet"]
            packets[key]=arms
    pc.save(pc.OUT/"packets.json",packets)
    pc.save(pc.OUT/"freeze.json",{p.name:pc.file_sha(p) for p in [
        pc.OUT/"packets.json",Path(__file__),pc.HERE/"questions.json",PROTOCOL]})


def predict():
    import mlx.core as mx
    from answer import SYSTEM, load, make_sampler, stream_generate
    assert pc.file_sha(pc.OUT/"packets.json")==pc.read(pc.OUT/"freeze.json")["packets.json"]
    packets=pc.read(pc.OUT/"packets.json")
    model,tok=load(str(pc.MODEL))
    sampler=make_sampler(temp=0)
    def answer(q,packet):
        start=time.perf_counter_ns()
        prompt=tok.apply_chat_template([dict(role="system",content=SYSTEM),
            dict(role="user",content=f"Question:\n{q}\n\nSource snippets:\n{packet}")],
            add_generation_prompt=True,enable_thinking=False,tokenize=False)
        ids=tok.encode(prompt,add_special_tokens=False)
        output=[]
        for part in stream_generate(model,tok,ids,max_tokens=48,sampler=sampler):
            output.append(part.text)
        mx.synchronize()
        ms=(time.perf_counter_ns()-start)/1e6
        return dict(prediction="".join(output),ms=ms,finish=part.finish_reason,
                    generated=part.generation_tokens,packet_sha=pc.sha(packet.encode()))
    assert json.loads(answer("Which colors are listed first and second?","COLORS = ['red', 'blue']")["prediction"])==["red","blue"]
    with (pc.OUT/"predictions.jsonl").open("x") as out:
        for i,q in enumerate(pc.read(pc.HERE/"questions.json")):
            for arm in (ARMS if i%2==0 else ARMS[::-1]):
                r=answer(q["question"],packets[q["id"]][arm]["packet"])
                out.write(json.dumps(dict(id=q["id"],arm=arm,**r))+"\n")
                out.flush()
            print(f"Completed {i+1}/18 pairs",flush=True)


def audit():
    from score import stats,paired
    from tokenizers import Tokenizer
    inputs()
    freeze=pc.read(pc.OUT/"freeze.json")
    for p in [pc.OUT/"packets.json", Path(__file__), pc.HERE/"questions.json", PROTOCOL]:
        assert pc.file_sha(p)==freeze[p.name]
    tok=Tokenizer.from_file(str(pc.MODEL/"tokenizer.json"))
    tok.no_padding()
    tok.no_truncation()
    traces=pc.windows()
    gold={r["id"]:r for r in pc.read(pc.HERE/"gold.json")}
    packets=pc.read(pc.OUT/"packets.json")
    seen={}
    sources={}
    for row in map(json.loads,(pc.OUT/"predictions.jsonl").read_text().splitlines()):
        key,arm=row["id"],row["arm"]
        assert (key,arm) not in seen
        assert row["ms"]>0 and math.isfinite(row["ms"]) and row["finish"] in ("stop","length") and 0<row["generated"]<=48
        packet=packets[key][arm]
        pad=2 if arm=="expanded" else 0
        available=set()
        permitted=set()
        for actual,r in zip(packet["candidates"],traces[key]["fetched"],strict=True):
            s=r["span"]
            p=s["path"]
            if p not in sources:
                blob=pc.read_blob(p)
                sources[p]=(blob.splitlines(keepends=True),pc.sha(blob))
            lines,digest=sources[p]
            assert s["repository"]=="cercova-studios/sqlite-vec" and s["revision"]==pc.PIN and s["file_sha256"]==digest
            assert s["byte_start"]==sum(map(len,lines[:s["line_start"]-1])) and s["byte_end"]==sum(map(len,lines[:s["line_end"]]))
            assert b"".join(lines[s["line_start"]-1:s["line_end"]]).decode()==r["body"]
            a,b=max(1,s["line_start"]-pad),min(len(lines),s["line_end"]+pad)
            assert actual==s | dict(line_start=a,line_end=b,byte_start=sum(map(len,lines[:a-1])),byte_end=sum(map(len,lines[:b])))
            permitted.add((p,a,b))
            available.update((p,n) for n in range(a,b+1))
        delivered=set()
        blocks=[]
        for p,a,b in packet["ranges"]:
            assert (p,a,b) in permitted
            lines=sources[p][0]
            blocks.append(f"{p}:{a}-{b}\n"+b"".join(lines[a-1:b]).decode())
            span={(p,n) for n in range(a,b+1)}
            assert not span & delivered
            delivered.update(span)
        text="\n\n".join(blocks)
        assert text==packet["packet"] and pc.sha(text.encode())==row["packet_sha"]
        assert len(tok.encode(text,add_special_tokens=False).ids)==packet["tokens"]<=256
        assert len(packet["samples"])==3 and all(s["pack"]>0 and s["prep"]>=s["pack"] and math.isclose(s["expand"]+s["pack"],s["prep"]) for s in packet["samples"])
        def hits(points):
            return sum(all((p,n) in points for n in range(a,b+1)) for p,a,b in gold[key]["support"])
        seen[key,arm]=dict(**row,found=hits(available),returned=hits(delivered),blocks=len(blocks),tokens=packet["tokens"],
            em=pc.grade(row["prediction"],gold[key]),relaxed=pc.grade(row["prediction"],gold[key],True),
            **{k:statistics.median(s[k] for s in packet["samples"]) for k in ("expand","pack","prep")})
    assert set(seen)=={(q,a) for q in gold for a in ARMS} and len(seen)==36
    summary={}
    for arm in ARMS:
        rs=[seen[q,arm] for q in gold]
        s={k:sum(r[k] for r in rs) for k in ("found","returned","em","relaxed","tokens","blocks")}
        s.update(both_found=sum(r["found"]==2 for r in rs),both_returned=sum(r["returned"]==2 for r in rs),
                 capped=sum(r["finish"]=="length" for r in rs),max_tokens=max(r["tokens"] for r in rs))
        s.update({k:stats([r[k] for r in rs]) for k in ("expand","pack","prep","ms")})
        summary[arm]=s
    pairs=[(seen[q,"original"],seen[q,"expanded"]) for q in gold]
    summary["paired"]={k:paired([int(b[k]==target)-int(a[k]==target) for a,b in pairs]) for k,target in [("em",1),("found",2),("returned",2)]}
    summary["paired_ms"]={k:statistics.median(b[k]-a[k] for a,b in pairs) for k in ("prep","ms")}
    summary["prior_matches"]=sum(seen[q,"original"]["prediction"]==traces[q]["prediction"] for q in gold)
    pc.save(pc.OUT/"per-question.json",list(seen.values()))
    pc.save(pc.OUT/"summary.json",summary)
    print(json.dumps(summary,indent=2))


if __name__=="__main__":
    {"prepare":prepare,"predict":predict,"audit":audit}[sys.argv[1]]()
