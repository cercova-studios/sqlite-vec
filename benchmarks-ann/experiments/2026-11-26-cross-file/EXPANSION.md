# Two-line expansion on the frozen one-shot hits

Adding up to two neighboring lines to each hit increased complete evidence delivery from 2/18 to 4/18 questions. Strict exact answers fell from 4/18 to 2/18. Keep original whole windows as the default for this packer. The expanded windows made four additional pairs reachable, but none of those four pairs survived the 256-token packer. [Frozen protocol](EXPANSION-PROTOCOL.md) · [Previous packing comparison](PACKING-CONTROLS.md)

| Measurement | Original windows | ±2 lines |
|---|---:|---:|
| Labeled ranges available | 23/36 | 27/36 |
| Questions with both ranges available | 7/18 | 11/18 |
| Labeled ranges delivered | 13/36 | 14/36 |
| Questions with both ranges delivered | 2/18 | 4/18 |
| Strict exact answers | 4/18 | 2/18 |
| Exact or equivalent under prior rule | 6/18 | 5/18 |
| Windows delivered, total | 46 | 34 |
| Mean / maximum evidence tokens | 232.7 / 254 | 222.1 / 247 |
| Expansion only, p50 / p95 | — | 0.21 / 0.40 ms |
| Packing only, p50 / p95 | 4.44 / 5.33 ms | 5.10 / 7.35 ms |
| Expansion and packing, p50 / p95 | 4.44 / 5.33 ms | 5.37 / 7.77 ms |
| Answering, p50 / p95 | 2.08 / 3.66 s | 1.64 / 3.05 s |

The same 12 original document IDs in the same order seeded each question. Each expanded hit stayed within its source file. The original whole-window packer ranked the actual text in each arm, skipped overlaps, and counted paths, line numbers, separators and code against 256 Qwen tokens. Larger windows changed both rank and fit. Five expanded windows among the 216 question-hit occurrences exceeded 256 tokens individually; every original window fit individually.

**What reached the answerer.** Expansion gained complete packets for the CLI initialization hook and the graph-oracle question. Both already had both labeled ranges among their original hits. For the CLI hook, the expanded packet contained the Makefile setting and the C registration call. Qwen changed the second field to the correct `sqlite3_auto_extension`, but enclosed the answer in a Markdown fence. The graph-oracle answer was already exact. None of the Rust link, bootstrap unit, MCP cancellation or stale-span questions with newly reachable pairs received both supports. For the bootstrap question, even the shortest pair of expanded windows individually covering the two labels required 340 tokens together.

**Answer accuracy.** Against original windows, expansion had zero exact-match wins, two losses and 16 ties. The Rust link and stale-span questions each lost a previously correct second field. The paired exact-accuracy difference was −11.1 percentage points (95% question-bootstrap interval −27.8 to 0). Complete delivery gained 11.1 points (interval 0 to +27.8). Under the prior secondary scoring rule, enclosing JSON fences and the known equivalent vendor header path are accepted. This small sample was already used to choose the expansion policy.

**Latency.** Expansion and packing cost an extra 1.08 ms at the median paired question. Generation was 13.3 ms faster at the median paired question. Comparing the two arm medians gives a different value because different questions determine the middle of each distribution. Both original and expanded packets ran in the same warm local Qwen session, with one timed answer per condition per question and alternating order. Two original answers reached the 48-token cap; expanded answers all stopped normally. Window preparation summarizes three warm measurements per question. Nearest-rank p95 is the maximum of the 18 question values. Search, original fetch, model startup, and disk writes are excluded from the stage timings.

## Per-question results

Each cell shows original → expanded. Availability and delivery count fully covered labeled ranges out of two. Exact answer uses 1 for correct and 0 for incorrect.

| Question | Supports available | Supports delivered | Exact answer |
|---|---:|---:|---:|
| cli-hook | 2 → 2 | 1 → 2 | 0 → 0 |
| rust-link | 1 → 2 | 1 → 1 | 1 → 0 |
| rust-amalgamate | 1 → 1 | 1 → 1 | 1 → 1 |
| lance-vendor | 2 → 2 | 2 → 2 | 0 → 0 |
| lance-vtab | 2 → 2 | 2 → 2 | 0 → 0 |
| lance-register | 2 → 2 | 1 → 0 | 0 → 0 |
| bundle-app | 2 → 2 | 0 → 0 | 0 → 0 |
| bootstrap-unit | 1 → 2 | 1 → 1 | 0 → 0 |
| mcp-cancel | 1 → 2 | 0 → 0 | 0 → 0 |
| jsonl-failure | 2 → 2 | 1 → 1 | 0 → 0 |
| graph-oracle | 2 → 2 | 1 → 2 | 1 → 1 |
| graph-fixture | 0 → 0 | 0 → 0 | 0 → 0 |
| span-fetch | 1 → 2 | 1 → 1 | 1 → 0 |
| span-digest | 1 → 1 | 1 → 0 | 0 → 0 |
| timing-search | 1 → 1 | 0 → 0 | 0 → 0 |
| span-limit | 1 → 1 | 0 → 0 | 0 → 0 |
| model-shape | 0 → 0 | 0 → 0 | 0 → 0 |
| cli-exits | 1 → 1 | 0 → 1 | 0 → 0 |

## Verification and replay

The run used pinned Git commit `f9c93dfb9b50edffe08f019b9ac840ef4dafe427` and the frozen one-shot trace `a869a3c399e04cee4cc8fdb42ade2d3fba50860ecb4a021d66dc50bbe8dd09f8`. All 216 original handles and expanded excerpts were checked against the pinned files, including file hashes, byte offsets and line boundaries. Both arms' delivered packets were reconstructed and counted with the answering tokenizer. All 18 original packets and predictions matched the earlier run. A separate check confirmed coverage, primary accuracy, and preparation and answer latency percentiles for all 36 cells. Raw predictions retain Markdown fences, abstentions and length-limited outputs.

Use the model paths and environment from the [original replay instructions](REPLAY.md). From the span-contract worktree, with a fresh output directory name, run:

```sh
export HF_HUB_OFFLINE=1 TOKENIZERS_PARALLELISM=false OPENBLAS_NUM_THREADS=1 VECLIB_MAXIMUM_THREADS=1
BASE=tmp/cross-file-20261126
OUT=tmp/cross-file-expand-two-replay
"$CODE_PY" benchmarks-ann/cross-file/expand_two.py prepare "$BASE" "$OUT"
"$MLX_PY" benchmarks-ann/cross-file/expand_two.py predict "$BASE" "$OUT"
"$CODE_PY" benchmarks-ann/cross-file/expand_two.py audit "$BASE" "$OUT"
```

The [driver](../../cross-file/expand_two.py) reads the disposable index in immutable read-only mode and verifies the original source hash before deriving expanded coordinates. Expansion is confined to this experiment. Predictions use the original Qwen3.8-27B-MLX-4bit checkpoint, prompt and greedy decoding. The measured local artifacts are in `tmp/cross-file-expand-two/`. The SHA-256 digests are `ea897350ba503ff7a90b45f55a5cde9bd479d175d01269b1ce030eec8598079b` for packets including timings, and `b9ea4b5abc192968ac240fd83e6866116d7f573173952a08095a6ace4ed0c2ab` for predictions including timings.
