"""Replay the frozen one-shot windows, answer four packets, and audit against Git."""
import hashlib
import json
import math
import os
import re
import statistics
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BASE = Path(sys.argv[2]).resolve()
OUT = Path(sys.argv[3]).resolve()
PIN = "f9c93dfb9b50edffe08f019b9ac840ef4dafe427"
ARMS = ("whole", "line", "empty", "gold")
TRACE = "a869a3c399e04cee4cc8fdb42ade2d3fba50860ecb4a021d66dc50bbe8dd09f8"
MODEL = Path(os.environ["CODE_ANSWER"])
EMBED = Path(os.environ["CODE_EMBED"])


def sha(b):
    return hashlib.sha256(b).hexdigest()


def file_sha(p):
    with p.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def read(path):
    return json.loads(path.read_text())


def save(path, data):
    with path.open("x") as f:
        json.dump(data, f, indent=2)
        f.write("\n")


def windows():
    p = BASE/"traces.jsonl"
    assert file_sha(p) == TRACE
    rows = [json.loads(s) for s in p.read_text().splitlines()]
    return {r["id"]:r for r in rows if r["arm"] == "one-shot"}


def verify_inputs():
    assert subprocess.check_output(["git","-C",ROOT,"rev-parse","HEAD"],text=True).strip() == PIN
    manifest = read(BASE/"freeze.json")
    for p in (HERE/"questions.json", HERE/"gold.json", BASE/"index.db", HERE/"answer.py",
              HERE/"retrieve.py", HERE/"score.py", *MODEL.glob("*.safetensors"), *MODEL.glob("*.json"),
              *MODEL.glob("*.jinja"), *[EMBED/n for n in ("model.safetensors","tokenizer.json","config.json")]):
        assert file_sha(p) == manifest[str(p)], p
    assert file_sha(HERE/"questions.json") == "a6d7da6302ecc3974e473d893325166061e69137e55852250bc58106d4683825"
    assert file_sha(HERE/"gold.json") == "192d6b6ce7820f44af4cc90d99a63a1cc97d13e2b22f51a7a29e303d591dde70"


def cited(path,a,b,body):
    return f"{path}:{a}-{b}\n{body}"


def source_lines(body):
    # The index uses LF boundaries. Preserve CR and the file's final newline.
    lines = body.split("\n")
    return [s+"\n" for s in lines[:-1]] + ([lines[-1]] if lines[-1] else [])


def render(ranges, lines):
    return "\n\n".join(cited(p,a,b,"".join(lines[p,i] for i in range(a,b+1))) for p,a,b in ranges)


def combined(selected):
    files = defaultdict(list)
    for path,line in selected:
        files[path].append(line)
    spans = []
    for path, nums in files.items():
        for n in sorted(nums):
            if spans and spans[-1][0]==path and spans[-1][2]+1==n:
                spans[-1][2]=n
            else:
                spans.append([path,n,n])
    return spans


def pack(q,rows,kind,model,tok):
    import numpy as np
    from retrieve import words

    lines = {}
    spans = []
    ids = []
    texts = []
    for row in rows:
        s = row["span"]
        p,a,b = s["path"],s["line_start"],s["line_end"]
        if kind=="whole":
            spans.append([p,a,b])
            ids.append(row["id"])
            texts.append(cited(p,a,b,row["body"]))
        for n,body in enumerate(source_lines(row["body"]),a):
            if (p,n) in lines:
                assert lines[p,n]==body
                continue
            lines[p,n]=body
            if kind=="line" and body.strip():
                spans.append([p,n,n])
                ids.append((row["id"],n))
                texts.append(cited(p,n,n,body))
    parts=q.split("? ",1)
    vectors=model.encode(texts).astype("float32")
    rankings=[]
    for part,v in zip(parts,model.encode(parts).astype("float32"),strict=True):
        terms=words(part)
        scores=vectors @ v + np.array([len(terms & words(t))/max(len(terms),1) for t in texts])
        rankings.append(sorted(range(len(texts)),key=lambda i:(-scores[i],ids[i])))
    kept=[]
    selected={}
    packet=""
    attempted=set()
    for pair in zip(*rankings,strict=True):
        for i in pair:
            if i in attempted:
                continue
            p,a,b=spans[i]
            if kind=="whole":
                if any(path==p and x<=b and a<=y for path,x,y in kept):
                    continue
                ranges=kept+[spans[i]]
            else:
                ranges=combined([*selected,(p,a)])
            candidate=render(ranges,lines)
            if len(tok.encode(candidate,add_special_tokens=False).ids)<=256:
                packet,kept=candidate,ranges
                selected[p,a]=None
                attempted.add(i)
    return dict(packet=packet,ranges=kept,tokens=len(tok.encode(packet,add_special_tokens=False).ids))


def read_blob(path):
    return subprocess.check_output(["git","-C",ROOT,"show",f"{PIN}:{path}"])


def prepare():
    from model2vec import StaticModel
    from tokenizers import Tokenizer
    verify_inputs()
    traces=windows()
    OUT.mkdir(exist_ok=False)
    model=StaticModel.from_pretrained(str(EMBED),force_download=False)
    tok=Tokenizer.from_file(str(MODEL/"tokenizer.json"))
    tok.no_padding()
    tok.no_truncation()
    qs=read(HERE/"questions.json")
    assert len(qs)==len(traces)==18
    for arm in ARMS[:2]:
        pack("Which example runs? What does it use?",traces[qs[0]["id"]]["fetched"],arm,model,tok)
    packets={}
    for i,q in enumerate(qs):
        key=q["id"]
        trace=traces[key]
        rows=trace["fetched"]
        assert len(rows)==12 and [r["span"] for r in rows]==trace["turns"][0]["hits"]
        arms={}
        for rep in range(3):
            for kind in (ARMS[:2] if (i+rep)%2==0 else ARMS[:2][::-1]):
                start=time.perf_counter_ns()
                result=pack(q["question"],rows,kind,model,tok)
                ms=(time.perf_counter_ns()-start)/1e6
                if kind not in arms:
                    arms[kind]=dict(**result,packing_ms=[])
                assert result["packet"]==arms[kind]["packet"] and result["ranges"]==arms[kind]["ranges"]
                arms[kind]["packing_ms"].append(ms)
        assert arms["whole"]["packet"]==trace["packet"]
        assert arms["whole"]["ranges"]==[[s["path"],s["line_start"],s["line_end"]] for s in trace["kept"]]
        packets[key]=arms
    # Labels enter only after both retrieval packers finish.
    for g in read(HERE/"gold.json"):
        ranges=g["support"]
        blocks=[]
        for p,a,b in ranges:
            lines=source_lines(read_blob(p).decode())
            assert 1<=a<=b<=len(lines)
            blocks.append(cited(p,a,b,"".join(lines[a-1:b])))
        gold="\n\n".join(blocks)
        count=len(tok.encode(gold,add_special_tokens=False).ids)
        assert count<=256
        packets[g["id"]].update(empty=dict(packet="",ranges=[],tokens=0),gold=dict(packet=gold,ranges=ranges,tokens=count))
    save(OUT/"packets.json",packets)
    save(OUT/"frozen.json",{"packets":file_sha(OUT/"packets.json"),"driver":file_sha(Path(__file__)),
         "protocol":file_sha(HERE.parent/"experiments/2026-11-26-cross-file/PACKING-CONTROLS-PROTOCOL.md"),
         "questions":file_sha(HERE/"questions.json")})


def predict():
    import mlx.core as mx
    from answer import SYSTEM, load, make_sampler, stream_generate
    frozen=read(OUT/"frozen.json")
    assert file_sha(OUT/"packets.json")==frozen["packets"] and file_sha(HERE/"questions.json")==frozen["questions"]
    packets=read(OUT/"packets.json")
    qs=read(HERE/"questions.json")
    model,tok=load(str(MODEL))
    sampler=make_sampler(temp=0)
    def generate(q,packet):
        start=time.perf_counter_ns()
        prompt=tok.apply_chat_template([dict(role="system",content=SYSTEM),
            dict(role="user",content=f"Question:\n{q}\n\nSource snippets:\n{packet}")],
            add_generation_prompt=True,enable_thinking=False,tokenize=False)
        encoded=tok.encode(prompt,add_special_tokens=False)
        parts=[]
        for part in stream_generate(model,tok,encoded,max_tokens=48,sampler=sampler):
            parts.append(part.text)
        mx.synchronize()
        ms=(time.perf_counter_ns()-start)/1e6
        return dict(prediction="".join(parts),ms=ms,finish=part.finish_reason,generated=part.generation_tokens,
                    prompt_sha=sha(prompt.encode()),packet_sha=sha(packet.encode()))
    assert json.loads(generate("Which colors are listed first and second?","COLORS = ['red', 'blue']")["prediction"])==["red","blue"]
    orders=["0132","1203","2310","3021"]
    with (OUT/"predictions.jsonl").open("x") as out:
        for i,q in enumerate(qs):
            for j in orders[i%4]:
                key=q["id"]
                arm=ARMS[int(j)]
                result=generate(q["question"],packets[key][arm]["packet"])
                out.write(json.dumps(dict(id=key,arm=arm,**result))+"\n")
                out.flush()
            print(f"Completed {i+1}/{len(qs)} quartets",flush=True)


def grade(pred,g,relaxed=False):
    from score import norm
    if relaxed:
        match=re.fullmatch(r"\x60{3}(?:json)?\s*(.*?)\s*\x60{3}",pred.strip(),re.S|re.I)
        if match:
            pred=match[1]
    try:
        fields=json.loads(pred)
    except ValueError:
        return 0
    if not isinstance(fields,list) or len(fields)!=2 or not all(isinstance(f,str) for f in fields):
        return 0
    strings=[norm(f) for f in fields]
    if relaxed and g["id"]=="lance-vendor" and strings[0]=="vendor/sqlite3ext.h":
        strings[0]="sqlite3ext.h"
    return int(strings==[norm(f) for f in g["answer"]])


def audit():
    from tokenizers import Tokenizer
    from score import paired,stats
    verify_inputs()
    traces=windows()
    gold={g["id"]:g for g in read(HERE/"gold.json")}
    packets=read(OUT/"packets.json")
    tok=Tokenizer.from_file(str(MODEL/"tokenizer.json"))
    tok.no_truncation()
    tok.no_padding()
    frozen=read(OUT/"frozen.json")
    assert file_sha(OUT/"packets.json")==frozen["packets"] and file_sha(Path(__file__))==frozen["driver"]
    result={}
    sources={}
    def source(path):
        if path not in sources:
            raw=read_blob(path)
            sources[path]=(raw,raw.decode().splitlines(keepends=True),sha(raw))
        return sources[path]
    for line in (OUT/"predictions.jsonl").read_text().splitlines():
        r=json.loads(line)
        key,arm=r["id"],r["arm"]
        packet=packets[key][arm]
        assert (key,arm) not in result and r["ms"]>0 and math.isfinite(r["ms"])
        assert r["finish"] in ("stop","length") and 0<r["generated"]<=48
        trace=traces[key]
        found=set()
        for row in trace["fetched"]:
            s=row["span"]
            raw,lines,digest=source(s["path"])
            assert s["revision"]==PIN and s["file_sha256"]==digest and s["repository"]=="cercova-studios/sqlite-vec"
            assert raw[s["byte_start"]:s["byte_end"]]==row["body"].encode()
            assert "".join(lines[s["line_start"]-1:s["line_end"]])==row["body"]
            found.update((s["path"],n) for n in range(s["line_start"],s["line_end"]+1))
        delivered=set()
        blocks=[]
        for p,a,b in packet["ranges"]:
            raw,lines,_=source(p)
            assert 1<=a<=b<=len(lines)
            blocks.append(f'{p}:{a}-{b}\n'+"".join(lines[a-1:b]))
            excerpt={(p,n) for n in range(a,b+1)}
            assert not delivered & excerpt
            delivered.update(excerpt)
        assert "\n\n".join(blocks)==packet["packet"]
        assert sha(packet["packet"].encode())==r["packet_sha"]
        assert len(tok.encode(packet["packet"],add_special_tokens=False).ids)==packet["tokens"]<=256
        if arm in ("whole","line"):
            assert delivered<=found
        labels=[{(p,n) for n in range(a,b+1)} for p,a,b in gold[key]["support"]]
        coverage=sum(label<=delivered for label in labels)
        if arm in ("empty","gold"):
            assert delivered==(set.union(*labels) if arm=="gold" else set())
        result[key,arm]=dict(id=key,arm=arm,found=sum(label<=found for label in labels),coverage=coverage,
            em=grade(r["prediction"],gold[key]),relaxed=grade(r["prediction"],gold[key],True),
            same_prior=r["prediction"]==trace["prediction"] if arm=="whole" else None,
            ms=r["ms"],length=r["finish"]=="length",tokens=packet["tokens"],prediction=r["prediction"],
            pack=statistics.median(packet["packing_ms"]) if "packing_ms" in packet else None)
    assert set(result)=={(q,a) for q in gold for a in ARMS} and len(result)==72
    summary={}
    for arm in ARMS:
        rows=[result[q,arm] for q in gold]
        summary[arm]={k:sum(r[k] for r in rows) for k in ["coverage","em","relaxed","length"]}
        summary[arm].update(both=sum(r["coverage"]==2 for r in rows),tokens=statistics.mean(r["tokens"] for r in rows),
            max_tokens=max(r["tokens"] for r in rows),answer_ms=stats([r["ms"] for r in rows]),
            abstentions=sum(r["prediction"].strip()=="noanswer" for r in rows))
        if arm in ARMS[:2]:
            summary[arm]["pack_ms"]=stats([r["pack"] for r in rows])
    for base,candidate in [("whole","line"),("empty","whole"),("empty","line"),("line","gold"),("empty","gold"),("whole","gold")]:
        pairs=[(result[q,base],result[q,candidate]) for q in gold]
        entry=dict(em=paired([b["em"]-a["em"] for a,b in pairs]),
            both=paired([int(b["coverage"]==2)-int(a["coverage"]==2) for a,b in pairs]),
            delta_ms=statistics.median(b["ms"]-a["ms"] for a,b in pairs))
        if base=="whole" and candidate=="line":
            entry["delta_pack_ms"]=statistics.median(b["pack"]-a["pack"] for a,b in pairs)
        summary[f"{candidate}-{base}"]=entry
    summary["prior_whole_predictions_matched"]=sum(result[q,"whole"]["same_prior"] for q in gold)
    save(OUT/"score.json",summary)
    save(OUT/"per-question.json",list(result.values()))
    print(json.dumps(summary,indent=2))


if __name__=="__main__":
    {"prepare":prepare,"predict":predict,"audit":audit}[sys.argv[1]]()
