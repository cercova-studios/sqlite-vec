"""Restore the measured trace into a newly built, fingerprinted replay directory."""
import gzip
import hashlib
import json
import os
import sys
from pathlib import Path


def restore(work):
    here = Path(__file__).resolve().parent
    root = here.parents[1]
    expected = json.loads((here / "fingerprints.json").read_text())
    local = json.loads((work / "freeze.json").read_text())
    for key, digest in expected.items():
        prefix, _, name = key.partition("/")
        if prefix in ("answer-model", "embedding-model"):
            variable = "CODE_ANSWER" if prefix == "answer-model" else "CODE_EMBED"
            path = Path(os.environ[variable]) / name
        elif key.endswith("/index.db"):
            path = work / "index.db"
        elif key.endswith(("/config.json", "/sqlite-vec-search-lab", "/vec0.dylib")):
            # The local freeze covers absolute config paths and host-specific builds.
            continue
        else:
            path = root / key
        # The freeze records snapshot filenames, including symlinks into the model cache.
        if local.get(str(path)) != digest:
            raise ValueError(f"Replay fingerprint differs for {key}")
    trace = gzip.decompress((here / "traces.jsonl.gz").read_bytes())
    if hashlib.sha256(trace).hexdigest() != "a869a3c399e04cee4cc8fdb42ade2d3fba50860ecb4a021d66dc50bbe8dd09f8":
        raise ValueError("Frozen trace checksum differs")
    with (work / "traces.jsonl").open("xb") as out:
        out.write(trace)


if __name__ == "__main__":
    restore(Path(sys.argv[1]).resolve())
