# One-shot and iterative code search on 18 cross-file questions

One-shot hybrid search found more labeled source ranges. Both strategies delivered both ranges on the same two questions and produced four exact answers apiece. The extra search cost a median 2.48 ms per question for retrieval and packing. This run supports keeping one-shot as the baseline for this corpus and controller. [Frozen protocol](README.md) · [Replay](REPLAY.md)

| Outcome | One-shot, 12 slots | Iterative, 6 + 6 |
|---|---:|---:|
| Labeled ranges fetched | 23/36 (63.9%) | 18/36 (50.0%) |
| Questions with both ranges fetched | 7/18 | 4/18 |
| Labeled ranges in the final evidence | 13/36 (36.1%) | 11/36 (30.6%) |
| Questions with both ranges in the final evidence | 2/18 | 2/18 |
| Exact ordered two-field answers | 4/18 (22.2%) | 4/18 (22.2%) |
| Unique fetched windows across all question runs | 216 | 173 |
| Mean windows in final packet | 2.56 | 2.50 |
| Final evidence tokens, mean / max | 232.7 / 254 | 225.6 / 255 |
| Retrieval through packing, p50 / p95 | 13.0 / 15.4 ms | 15.0 / 20.5 ms |
| Answer generation, p50 / p95 | 1.954 / 3.726 s | 1.762 / 3.726 s |
| Live end to end, p50 / p95 | 1.968 / 3.740 s | 1.778 / 3.744 s |

**Discovery.** The shared first six results covered 17 labeled ranges. One-shot’s next six added six. The iterative follow-up added one. It spent 43 of 108 second-round slots on windows already fetched for that question. For fetching both ranges, iterative won zero questions, lost three and tied 15. The paired difference was −16.7 percentage points (95% question-bootstrap interval −33.3 to 0).

**Packing.** Five of the seven complete one-shot candidate sets lost a required range during packing. Two of the four complete iterative sets did too. For the standalone CLI hook, both fetched the Makefile flag and the C registration call. Both retained the flag and dropped the call. A post-run check found a pair of whole windows covering both labels within 256 tokens on 15 of 18 questions. The bootstrap and graph-journey questions needed at least 264 and 287 tokens respectively in the tested label order. For the stale-span question, one label straddled overlapping windows that the packer could not select together. On the 18 observed pairs, both-support delivery tied every time. A bootstrap that resamples only those ties gives [0, 0] and supplies no population-equivalence guarantee.

**Answers.** Iterative had one exact-match win, one loss and 16 ties. The difference was 0 percentage points (95% paired interval −16.7 to +16.7). One-shot answered the Rust binding question with the correct C filename; the iterative packet contained the Lance build script and the model answered with a library name. Iterative’s sole win was a scoring distinction. It returned `sqlite3ext.h`, while one-shot gave `vendor/sqlite3ext.h` for the same missing header. Both answered the Lance constraint question correctly inside a Markdown fence and failed the frozen JSON-only score. A post-run sensitivity check that removed enclosing JSON fences yielded **5/18 each**. Also accepting the equivalent vendor path yielded **6/18 vs 5/18**. These checks leave the primary score intact. Some exact answers lacked both designated ranges, so exact match alone cannot establish that a model used both sources.

**Latency.** The median *within-question* change from iteration was +2.48 ms for retrieval and packing, +2.69 ms for generation and +6.03 ms end to end. Medians across arms can move in a different direction from the median paired change. Generation dominated both pipelines. The model generated 352 and 346 output tokens respectively. In each arm 16 outputs ended at a stop token and two reached the 48-token cap. This is one warm run per question and strategy on one machine. With 18 questions the nearest-rank p95 is the slowest observation.

## Per-question results

Each cell gives labeled ranges fetched out of two, labeled ranges delivered out of two, and exact answer success. [Question text](../../cross-file/questions.json) · [Frozen answers and source ranges](../../cross-file/gold.json)

| Question ID | One-shot | Iterative |
|---|---|---|
| cli-hook | 2 / 1 / no | 2 / 1 / no |
| rust-link | 1 / 1 / yes | 1 / 1 / no |
| rust-amalgamate | 1 / 1 / yes | 1 / 1 / yes |
| lance-vendor | 2 / 2 / no | 2 / 2 / yes |
| lance-vtab | 2 / 2 / no | 2 / 2 / no |
| lance-register | 2 / 1 / no | 1 / 1 / no |
| bundle-app | 2 / 0 / no | 1 / 0 / no |
| bootstrap-unit | 1 / 1 / no | 1 / 1 / no |
| mcp-cancel | 1 / 0 / no | 1 / 0 / no |
| jsonl-failure | 2 / 1 / no | 1 / 0 / no |
| graph-oracle | 2 / 1 / yes | 2 / 1 / yes |
| graph-fixture | 0 / 0 / no | 0 / 0 / no |
| span-fetch | 1 / 1 / yes | 1 / 1 / yes |
| span-digest | 1 / 1 / no | 0 / 0 / no |
| timing-search | 1 / 0 / no | 1 / 0 / no |
| span-limit | 1 / 0 / no | 0 / 0 / no |
| model-shape | 0 / 0 / no | 0 / 0 / no |
| cli-exits | 1 / 0 / no | 1 / 0 / no |

## Scope and verification

The disposable index contained 1,545 windows from 58 committed files (3,874,816 database bytes). This sample focuses on build, binding, adapter and fixture questions in one fork. It uses explicit two-part questions and a deterministic identifier-based follow-up. It does not measure general agentic search, whole-repository recall or production latency.

The replay audit checked the 58 file blobs against pinned Git objects, the citations and fetched bytes for all 36 runs, all 36 serialized packet budgets, identical first-six hits per pair, positive timing records and unchanged input hashes. A separate line-set count reproduced all fetched and delivered support scores. No generation was repeated for accuracy.

| Artifact | Digest |
|---|---|
| Checkout (Git commit) | `f9c93dfb9b50edffe08f019b9ac840ef4dafe427` (Git object ID) |
| Frozen questions | `a6d7da6302ecc3974e473d893325166061e69137e55852250bc58106d4683825` |
| Frozen labels | `192d6b6ce7820f44af4cc90d99a63a1cc97d13e2b22f51a7a29e303d591dde70` |
| Disposable SQLite index | `a9548e837dcac8990128e6914a7d9820d849b801107f583861020b391723e006` |
| Measured traces, packets and predictions | `a869a3c399e04cee4cc8fdb42ade2d3fba50860ecb4a021d66dc50bbe8dd09f8` |

The warm run used macOS arm64, CPython 3.14.6 for retrieval, model2vec 0.10.0, NumPy 2.5.4 and tokenizers 0.23.3. Answering used MLX 0.32.4, mlx-lm 0.31.4.dev132 and Transformers 5.22.1. The Qwen model was available locally and the earlier GPT-OSS checkpoint was absent. Direct cross-model comparisons to the previous HotpotQA run would confound the workload and the answerer. The experimental harness and reports live in the span-contract worktree. The raw manifest, disposable index and traces are in `tmp/cross-file-20261126/` in that worktree.
