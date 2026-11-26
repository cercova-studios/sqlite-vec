# Packing code lines and measuring the value of gold evidence

On the 18 frozen cross-file questions, line-level and whole-window packing each produced four exact answers and delivered both labeled ranges on the same two questions. With the two gold ranges, the same model answered 14 exactly. With empty evidence, it abstained on all 18. Keep whole-window packing as the baseline for this policy and corpus. [Protocol](PACKING-CONTROLS-PROTOCOL.md) · [Original search results](REPORT.md)

| Evidence condition | Labeled ranges delivered / 36 | Questions with both / 18 | Exact answers / 18 | Equivalent answers including exact / 18 | Mean / max evidence tokens | Packing p50 / p95, ms | Answer p50 / p95, s |
|---|---:|---:|---:|---:|---:|---:|---:|
| Whole windows | 13 | 2 | 4 | 6 | 232.7 / 254 | 4.7 / 7.2 | 2.03 / 3.79 |
| Ranked lines | 14 | 2 | 4 | 6 | 254.1 / 256 | 21.7 / 35.3 | 1.83 / 3.00 |
| Empty | 0 | 0 | 0 | 0 | 0 / 0 | Prebuilt | 0.53 / 0.59 |
| Gold lines | 36 | 18 | 14 | 16 | 104.3 / 171 | Prebuilt | 1.36 / 2.01 |

**What packing changed.** Both packers received the same 216 fetched windows, covering 23 of 36 labeled ranges. Both ranges were available on seven questions. Neither packer recovered the five complete pairs that the original whole-window packets lost. Ranking individual lines gained a complete range on four questions and lost one on three, for a net gain of one. For example, line packing recovered the transport benchmark’s query text but still omitted its configured FTS table. On Rust amalgamation it retained the line that uses the separator while losing the line that sets its width. The average packet grew from 2.6 contiguous excerpts to 6.8.

**What the answer changes mean.** Line packing won two exact answers and lost two relative to whole windows (14 ties, paired accuracy change 0 percentage points, 95% question-bootstrap interval −22.2 to +22.2). A correct response can occur with partial designated evidence. Both complete-support successes were the Lance vendor and Lance constraint questions. Relative to line packing, gold turned ten misses into exact answers, with zero losses (net +55.6 points, interval +33.3 to +77.8). Gold versus empty gained 14 exact answers (+77.8 points, interval +55.6 to +94.4). Empty results reflect an evidence-only instruction.

**Scoring matters.** Strict scoring requires a two-string JSON array with both normalized fields correct and in order. The declared secondary score permits an enclosing Markdown JSON fence and the previously documented equivalent vendor header path. On gold evidence two factually matching answers were fenced. The remaining two misses had substantive field differences: Qwen selected the local ZIP filename instead of the downloaded archive name, and the bundle starter’s source path instead of its install destination. The secondary score checks only those specified equivalences.

**Time.** Relative to whole windows, line-level packing added 17.3 ms at the median paired question. Median paired answer time fell 38.4 ms. Gold answers took 359 ms less than line-packed answers at the median paired question. Packing times summarize three warm CPU repetitions per question; answer times are one fresh-context observation per condition after a model warm-up. Two whole-window predictions reached the 48-token output limit; all other predictions stopped normally. Retrieval, model loading and control-packet preparation are outside the timers. No live end-to-end timing is inferred. With 18 observations the nearest-rank p95 is the slowest question.

## Per-question outcomes

The first numeric column counts labeled ranges among the original one-shot hits. The next two count complete ranges delivered by each packer. Empty and gold delivered zero and two respectively for every question. An “equivalent” answer failed the primary rule and passed the secondary rule.

| Question ID | Found / 2 | Whole / 2 | Lines / 2 | Whole answer | Line answer | Empty answer | Gold answer |
|---|---:|---:|---:|---|---|---|---|
| cli-hook | 2 | 1 | 1 | miss | equivalent | miss | equivalent |
| rust-link | 1 | 1 | 1 | exact | miss | miss | equivalent |
| rust-amalgamate | 1 | 1 | 0 | exact | miss | miss | exact |
| lance-vendor | 2 | 2 | 2 | equivalent | equivalent | miss | miss |
| lance-vtab | 2 | 2 | 2 | equivalent | exact | miss | exact |
| lance-register | 2 | 1 | 0 | miss | miss | miss | exact |
| bundle-app | 2 | 0 | 1 | miss | miss | miss | miss |
| bootstrap-unit | 1 | 1 | 1 | miss | miss | miss | exact |
| mcp-cancel | 1 | 0 | 1 | miss | miss | miss | exact |
| jsonl-failure | 2 | 1 | 1 | miss | exact | miss | exact |
| graph-oracle | 2 | 1 | 1 | exact | exact | miss | exact |
| graph-fixture | 0 | 0 | 0 | miss | miss | miss | exact |
| span-fetch | 1 | 1 | 0 | exact | exact | miss | exact |
| span-digest | 1 | 1 | 1 | miss | miss | miss | exact |
| timing-search | 1 | 0 | 1 | miss | miss | miss | exact |
| span-limit | 1 | 0 | 0 | miss | miss | miss | exact |
| model-shape | 0 | 0 | 0 | miss | miss | miss | exact |
| cli-exits | 1 | 0 | 1 | miss | miss | miss | exact |

## Audit and replay

The one-shot source trace hash, 18 questions, 36 labels, original index, model files, tokenizer and upstream drivers matched the frozen artifacts. The two packers consumed only checked fetch results. The audit verified the file hashes, byte slices and line numbers against pinned Git blobs and reconstructed the four packet types. All 72 packets fit the 256-token cap, including headers and separators. All 18 whole-window packets and model predictions matched the original run byte for byte. A separate check confirmed all 72 coverage and accuracy outcomes and the reported latency percentiles.

The comparison uses the feature checkout at `f9c93dfb9b50edffe08f019b9ac840ef4dafe427` and the original local models. Use the environment and model paths in the [original replay instructions](REPLAY.md). Keep the original `tmp/cross-file-20261126/` receipts, including the exact trace required by the frozen protocol. From the same worktree run these commands with a fresh output directory name. The prepare phase creates that directory.

```sh
export HF_HUB_OFFLINE=1 TOKENIZERS_PARALLELISM=false OPENBLAS_NUM_THREADS=1 VECLIB_MAXIMUM_THREADS=1
BASE=tmp/cross-file-20261126
OUT=tmp/cross-file-line-controls-replay
"$CODE_PY" benchmarks-ann/cross-file/packing_controls.py prepare "$BASE" "$OUT"
"$MLX_PY" benchmarks-ann/cross-file/packing_controls.py predict "$BASE" "$OUT"
"$CODE_PY" benchmarks-ann/cross-file/packing_controls.py audit "$BASE" "$OUT"
```

The [driver](../../cross-file/packing_controls.py) uses the original system prompt, Qwen3.8-27B-MLX-4bit checkpoint, greedy decoding, thinking disabled and 48-token answer cap. The local MLX runtime used mlx-lm 0.31.4.dev132 and MLX 0.32.4. Both model and input fingerprints were checked before packing and after generation. The two controls serve as comparisons for evidence supplied under this exact prompt. The findings apply to the frozen one-repository convenience sample and the tested packers.

| Local receipt in `tmp/cross-file-line-controls-20261126/` | SHA-256 |
|---|---|
| Measured packets and packing times, `packets.json` | `130245b303008fbfa03005ee4099386e9bdc91f5a51400085fabea8272007b55` |
| Measured answers and generation times, `predictions.jsonl` | `701c07b0d6e38959612a99e605e621f207ee3e782f1bc38b8fe2669b0b2b9f5c` |
