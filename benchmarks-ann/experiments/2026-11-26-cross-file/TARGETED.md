# Targeted cross-file search after six shared hits

Keep one-shot hybrid search as the baseline on this corpus. Targeting other files delivered 10 of 36 labeled ranges versus 13 for continuing the initial ranking. Both approaches delivered both ranges on the same two questions and produced four strict exact answers. [Frozen targeting rule](TARGETED-PROTOCOL.md)

| Measurement | One-shot ranks 7–12 | Six targeted hits |
|---|---:|---:|
| New labeled ranges beyond the shared six | 6 | 2 |
| Labeled ranges found across 12 hits | 23/36 | 19/36 |
| Questions with both ranges found | 7/18 | 4/18 |
| Labeled ranges delivered within 256 tokens | 13/36 | 10/36 |
| Questions with both ranges delivered | 2/18 | 2/18 |
| Strict two-field exact answers | 4/18 | 4/18 |
| Answers accepted under the earlier equivalence rule | 6/18 | 4/18 |
| Mean / maximum packet tokens | 232.7 / 254 | 236.3 / 255 |
| Second-stage selection and fetch, p50 / p95 | 1.09 / 1.29 ms | 15.63 / 19.16 ms |
| All search, fetch and packing, p50 / p95 | 11.30 / 13.55 ms | 25.21 / 29.79 ms |
| Qwen answering, p50 / p95 | 1.98 / 3.69 s | 1.82 / 3.72 s |
| Estimated total, p50 / p95 | 1.99 / 3.70 s | 1.85 / 3.75 s |

The 18 frozen pairs all shared the same first six hits, which already contained 17 labeled ranges and four complete support pairs. One-shot found three more complete pairs. Targeting added two individual ranges and completed zero new pairs. Of seven labels whose file was absent from the original 12 hits, targeting reached two files and fetched the labeled lines in one. On the Rust amalgamation question it found the Makefile rule but lost the Python lines that supplied the other fact. Neither newly found range reached Qwen.

Treatment ran two FTS5 queries per question using the existing read-only adapter. It received 1,725 ranked metadata hits over 36 queries before filtering. All 108 selected windows were outside the first six hits’ files. Of those, 103 matched the reference query and five came only from the second-subquestion query. Both arms fetched exactly 12 bodies per question. The one-shot ranking included ranks 7–12 in its initial search, so its second-stage time mostly measures fetching those windows.

The strict accuracy tie comprises two wins, two losses and 14 ties. Both wins involved answers the one-shot arm had already given in equivalent form. For the Lance vendor question, the one-shot answer included the header directory. For the Lance virtual-table question, it wrapped otherwise correct JSON in a Markdown fence. The two losses were Rust linking and Rust amalgamation. One answer in each arm was an explicit abstention. The paired 95% question-bootstrap interval for the strict accuracy difference spans −22.2 to +22.2 percentage points.

The source and adapter were pinned at `f9c93dfb9b50edffe08f019b9ac840ef4dafe427`. The audit checked candidate byte ranges, file hashes and packed text against pinned Git blobs, verified token counts and scored all 36 predictions. All 18 original packets and raw Qwen predictions matched the earlier run. Search latency uses the median of three warm repetitions per question. Generation used the same warmed Qwen3.8-27B-MLX-4bit session and one answer per packet. Estimated total adds each question's measured retrieval and generation stages. With 18 questions, nearest-rank p95 is the slowest question. Model loading and writing artifacts are excluded.

## Reproduce

Use the model and interpreter paths in the [original replay instructions](REPLAY.md). From the pinned worktree, point BASE at the measured frozen input directory and choose a fresh OUT name.

```sh
export HF_HUB_OFFLINE=1 TOKENIZERS_PARALLELISM=false OPENBLAS_NUM_THREADS=1 VECLIB_MAXIMUM_THREADS=1
BASE=tmp/cross-file-20261126
OUT=tmp/cross-file-targeted-replay
"$CODE_PY" benchmarks-ann/cross-file/targeted.py prepare "$BASE" "$OUT"
"$MLX_PY" benchmarks-ann/cross-file/targeted.py predict "$BASE" "$OUT"
"$CODE_PY" benchmarks-ann/cross-file/targeted.py audit "$BASE" "$OUT"
```

The [driver](../../cross-file/targeted.py) uses the original control packer and answering code. The measured local receipts are in `tmp/cross-file-targeted/`. SHA-256 is `0af7b5a53fd1bfde4c6a580ca4f324251d614b8dd00c8dc3623052b8689ca676` for packets with timings and `6fadf3702e8383f84e0da991ad81d24d85b43bc14eda1bfcc7af62b6e1bb99a3` for predictions with timings. The question set informed the choice of experiment. Generalization to unseen questions and repositories remains unmeasured.

## Per-question results

Each pair gives one-shot then targeted. Supports count fully covered labeled ranges.

| Question | Found | Delivered | Strict exact |
|---|---:|---:|---:|
| cli-hook | 2 → 2 | 1 → 1 | 0 → 0 |
| rust-link | 1 → 1 | 1 → 1 | 1 → 0 |
| rust-amalgamate | 1 → 1 | 1 → 0 | 1 → 0 |
| lance-vendor | 2 → 2 | 2 → 2 | 0 → 1 |
| lance-vtab | 2 → 2 | 2 → 2 | 0 → 1 |
| lance-register | 2 → 1 | 1 → 1 | 0 → 0 |
| bundle-app | 2 → 1 | 0 → 0 | 0 → 0 |
| bootstrap-unit | 1 → 1 | 1 → 1 | 0 → 0 |
| mcp-cancel | 1 → 1 | 0 → 0 | 0 → 0 |
| jsonl-failure | 2 → 1 | 1 → 0 | 0 → 0 |
| graph-oracle | 2 → 2 | 1 → 1 | 1 → 1 |
| graph-fixture | 0 → 0 | 0 → 0 | 0 → 0 |
| span-fetch | 1 → 1 | 1 → 1 | 1 → 1 |
| span-digest | 1 → 0 | 1 → 0 | 0 → 0 |
| timing-search | 1 → 1 | 0 → 0 | 0 → 0 |
| span-limit | 1 → 1 | 0 → 0 | 0 → 0 |
| model-shape | 0 → 0 | 0 → 0 | 0 → 0 |
| cli-exits | 1 → 1 | 0 → 0 | 0 → 0 |
