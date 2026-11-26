# Replay the cross-file comparison

The baseline searches once with hybrid RRF, fetches 12 checked spans, and packs whole windows into 256 Qwen tokens. On these 18 questions it fetched 23 of 36 labeled ranges, delivered 13, delivered both on 2 questions, and produced 4 strict exact answers. See the [original paired results](REPORT.md), [packing and evidence controls](PACKING-CONTROLS.md), [window expansion](EXPANSION.md), and [targeted search](TARGETED.md).

The [questions, gold labels, model fingerprints, and compressed measured trace](../../cross-file/) travel with the harness. Replay uses the historical source and adapter at `f9c93dfb9b50edffe08f019b9ac840ef4dafe427`. From the repository root at the revision containing this guide, create a fresh checkout and export the benchmark files into it:

```sh
REPLAY_DIR=$(mktemp -d)
git worktree add --detach "$REPLAY_DIR/source" f9c93dfb9b50edffe08f019b9ac840ef4dafe427
git archive HEAD benchmarks-ann/cross-file benchmarks-ann/experiments/2026-11-26-cross-file | tar -x -C "$REPLAY_DIR/source"
cd "$REPLAY_DIR/source"
```

Supply the project's vendored SQLite 3.45.3 files in `vendor/` (see `scripts/vendor.sh`) and cached locked Rust dependencies. The historical environment and digests are in the [original report](REPORT.md). Fresh Qwen generation used macOS arm64 with Metal. Rescoring the saved answers requires the tokenizer and local model files for fingerprint checks and runs on the CPU.

Set `CODE_EMBED` to the installed minishlab/potion-code-16M-v2 directory at revision `e9d2a44ca6a05ac6685f3b23709ea57eb7352d5b`. Set `CODE_ANSWER` to the installed lmstudio-community/Qwen3.8-27B-MLX-4bit directory. `CODE_PY` is the absolute path to a Python interpreter with model2vec, tokenizers, NumPy and a loadable SQLite. `MLX_PY` is the Python interpreter with mlx-lm and Metal access. Export these four shell variables.

```sh
export HF_HUB_OFFLINE=1 TOKENIZERS_PARALLELISM=false OPENBLAS_NUM_THREADS=1 VECLIB_MAXIMUM_THREADS=1
make loadable
cargo build --offline --locked --release --manifest-path examples/search-lab/Cargo.toml
mkdir -p tmp
W="$PWD/tmp/cross-file-20261126"
mkdir "$W"
"$CODE_PY" benchmarks-ann/cross-file/retrieve.py build "$W"
"$CODE_PY" benchmarks-ann/cross-file/score.py freeze "$W"
"$CODE_PY" benchmarks-ann/cross-file/restore_trace.py "$W"
"$CODE_PY" benchmarks-ann/cross-file/score.py score "$W"
```

This restores the byte-identical trace for the packing, expansion and targeted replay commands. The scorer checks the indexed source against pinned Git blobs, reconstructs the packets and rescores the recorded predictions. To make **fresh measurements**, use a fresh output directory, repeat build and freeze, then run `"$MLX_PY" benchmarks-ann/cross-file/answer.py "$W"` in place of the restore command before scoring. Fresh timings change the trace checksum. Use the restored trace for follow-ups that require the original checksum.

The freeze manifest includes source inputs, the built binaries, the disposable database and both models. Use a fresh workspace for each run. The answering process reads only questions and the model-facing packet. The scorer reads gold labels after inference. All per-turn span handles, fetched bytes, exact packets, predictions and timings are in `traces.jsonl`. The scorer checks each handle against the Git blob and reconstructs every packet and token count. It writes `per-question.json` and `summary.json`. The checked-in questions and gold files must match the [measured results](REPORT.md) digests to compare with that run. Different native build times or absolute paths may change binary or config hashes.

To reproduce the query policy, use both subquestions together for the initial query. The follow-up uses the second subquestion and at most three underscore-separated or mixed-case identifiers seen in the first fetch. It weights identifiers by shared and novel query terms and first-round rank. Both arms rank their union by embedding similarity plus query-term coverage for each subquestion separately. They alternate the two rankings when selecting whole windows. Repeated or overlapping spans cannot consume the packet twice. Labels, filenames from the gold set, and question-specific candidate lists play no role in retrieval.
