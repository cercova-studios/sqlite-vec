"""Run a warm paired comparison with one local answering model and offline retrieval worker."""
import json
import os
import subprocess
import sys
import time
from pathlib import Path

import mlx.core as mx
from mlx_lm import load, stream_generate
from mlx_lm.sample_utils import make_sampler

HERE = Path(__file__).resolve().parent
SYSTEM = ("Answer using only the supplied source snippets. The question asks for two facts in order. "
          "Return only a JSON array of two short strings, preserving code spelling. "
          "If the evidence is insufficient for either fact, return exactly noanswer.")


def main(work):
    questions = json.loads((HERE/"questions.json").read_text())
    model, tok = load(os.environ["CODE_ANSWER"])
    sampler = make_sampler(temp=0)
    def answer(question, packet):
        start = time.perf_counter_ns()
        prompt = tok.apply_chat_template([
            {"role":"system","content":SYSTEM},
            {"role":"user","content":f"Question:\n{question}\n\nSource snippets:\n{packet}"}],
            add_generation_prompt=True,enable_thinking=False,tokenize=False)
        encoded = tok.encode(prompt, add_special_tokens=False)
        output = []
        for part in stream_generate(model,tok,encoded,max_tokens=48,sampler=sampler):
            output.append(part.text)
        mx.synchronize()
        return dict(prediction="".join(output),generated_tokens=part.generation_tokens,
                    finish=part.finish_reason,answer_ms=(time.perf_counter_ns()-start)/1e6)

    assert json.loads(answer("Which colors are listed first and second?","COLORS = ['red', 'blue']")["prediction"]) == ["red","blue"]
    proc = subprocess.Popen([os.environ["CODE_PY"],str(HERE/"retrieve.py"),"serve",str(work)],
                            stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
    def retrieve(question,arm):
        proc.stdin.write(json.dumps(dict(question=question,arm=arm))+"\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(f"retrieval worker exited with {proc.poll()}")
        return json.loads(line)
    try:
        for arm in ("one-shot","iterative"):
            retrieve("Which license header is used? Which language is the file written in?",arm)
        with (work/"traces.jsonl").open("x") as out:
            for i,q in enumerate(questions):
                arms = ["one-shot","iterative"] if i%2==0 else ["iterative","one-shot"]
                for arm in arms:
                    start = time.perf_counter_ns()
                    result = retrieve(q["question"],arm)
                    gen = answer(q["question"],result["packet"])
                    result["elapsed_ms"] = (time.perf_counter_ns()-start)/1e6
                    out.write(json.dumps(dict(id=q["id"],arm=arm,**result,**gen))+"\n")
                    out.flush()
                print(f"Completed {i+1}/{len(questions)} pairs",flush=True)
    finally:
        proc.stdin.close()
        if proc.wait(timeout=10):
            raise RuntimeError("retrieval worker failed")


if __name__=="__main__":
    main(Path(sys.argv[1]).resolve())
