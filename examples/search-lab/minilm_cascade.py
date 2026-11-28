"""Local WANDS-fitted linear-25/MiniLM-15 command for the search adapter."""
import argparse
import hashlib
import json
from math import log1p
from pathlib import Path
import re
import sys

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

WORDS = re.compile(r"[^\W_]+")
WEIGHTS = (
    0.06817565701620244, 0.11127288874344365, 0.23152136004985274,
    0.06425507746071465, 0.511374526985553, 0.18881391395632247,
    0.30728329697624773, 0.39378562583040444,
)
ASSETS = {
    "model.onnx": "c623d0bcb99f4622beb413eaef00cfbe5db20df9f1dd982da4b4f26022881870",
    "tokenizer.json": "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66",
}


def shortlist(query, candidates):
    if not candidates:
        return []
    tokens = WORDS.findall(query.casefold())
    terms = set(tokens)
    count = max(1, len(terms))
    phrase = " " + " ".join(tokens) + " "
    features = []
    for rank, item in enumerate(candidates, 1):
        title = WORDS.findall(item["title"].casefold())
        body = set(WORDS.findall(item["body"].casefold()))
        lexical, dense = item["keyword_rank"], item["vector_rank"]
        distance = item["vector_distance"]
        features.append((
            (26 - rank) / 25, 1 / lexical if lexical else 0, 1 / dense if dense else 0,
            log1p(-item["keyword_bm25"]) if lexical else 0,
            1 - distance * distance / 2 if dense else 0,
            len(terms.intersection(title)) / count, len(terms & body) / count,
            len(tokens) > 1 and phrase in (" " + " ".join(title) + " "),
        ))
    scores = np.asarray(features, dtype=np.float64) @ WEIGHTS
    return [item for item, _ in sorted(zip(candidates, scores, strict=True),
                                      key=lambda pair: (-pair[1], pair[0]["id"]))[:15]]


class MiniLM:
    def __init__(self, directory):
        for name, expected in ASSETS.items():
            with (directory / name).open("rb") as stream:
                if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                    raise ValueError(f"unexpected MiniLM asset: {name}")
        self.tokenizer = Tokenizer.from_file(str(directory / "tokenizer.json"))
        self.tokenizer.enable_truncation(max_length=128)
        self.tokenizer.enable_padding(pad_id=0, pad_token="[PAD]")
        options = ort.SessionOptions()
        options.intra_op_num_threads = 4
        options.inter_op_num_threads = 1
        self.session = ort.InferenceSession(str(directory / "model.onnx"), sess_options=options,
                                            providers=["CPUExecutionProvider"])
        self.input_names = [item.name for item in self.session.get_inputs()]

    def score(self, query, selected):
        if not selected:
            return []
        tokens = self.tokenizer.encode_batch([
            (query, f"{item['title']} {item['body']}".strip()) for item in selected
        ])
        inputs = {
            "input_ids": [item.ids for item in tokens],
            "attention_mask": [item.attention_mask for item in tokens],
            "token_type_ids": [item.type_ids for item in tokens],
        }
        scores = self.session.run(["logits"], {
            name: np.asarray(inputs[name], dtype=np.int64) for name in self.input_names
        })[0].reshape(len(selected))
        return [{"id": item["id"], "score": float(score)}
                for item, score in zip(selected, scores, strict=True)]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serve", action="store_true", help="keep MiniLM warm and serve JSON Lines")
    parser.add_argument("model", type=Path, help="directory with pinned model.onnx and tokenizer.json")
    args = parser.parse_args()
    model = MiniLM(args.model)
    requests = map(json.loads, sys.stdin) if args.serve else [json.load(sys.stdin)]
    for request in requests:
        query, candidates = request["query"], request["candidates"]
        scores = model.score(query, shortlist(query, candidates))
        print(json.dumps(scores, allow_nan=False), flush=True)
