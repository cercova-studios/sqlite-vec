---
name: sqlite-vec-fast-path-review
description: Designs and reviews SQLite-vec query fast paths such as pruning, selective BLOB reads, distance kernels, and top-k selection. Use when a change skips work, selects a different execution path, or claims a query performance improvement.
---

<objective>
Show that the query still meets its contract, that the intended path runs, and
that the change saves work on the workloads it targets.
</objective>

<process>
1. **Define the selector.** Start with [the architecture](../../../ARCHITECTURE.md).
   State what the optimization skips, which facts make that safe, and when the
   ordinary path takes over. For pruning, skip a group only when the available
   bounds prove it cannot contribute. Exercise missing statistics and old
   databases where relevant. Check snapshot, read-your-writes, rollback and
   error propagation when the change touches storage.
2. **Check results through the public entry point.** Compare exact search with
   an independent reference that filters and computes distances before sorting
   and applying top-k. Compare IDs, distances, order and cutoff ties according
   to the contract. Use its numeric tolerances where applicable. For
   approximate nearest-neighbor search, use the exact reference to measure
   recall under the same eligibility rules. Check documented errors and
   eligibility directly. Reuse parameterized fixtures for cases that share
   an invariant. Keep generated cases bounded and turn failures into small,
   deterministic regressions.
3. **Check path selection independently.** Force one eligible case and one
   fallback case on disposable fixtures. Use an existing counter when it
   measures the relevant work, a native assertion for private mechanics, or
   an explain-plan check for behavior exposed at that layer. Keep internal
   branch checks out of the public API. A result comparison alone can still
   pass when the optimization never runs.
4. **Measure the tradeoff.** Put filtering and type dispatch before repeated
   payload work where the contract allows it. Share distance and ranking
   logic across access paths. Build baseline and candidate with the same
   optimization flags and run both on the same fixtures. Include the intended
   win and cases where the faster path may change. Compare sparse and dense
   matches, clustered and scattered hits, small and large k, or warm and
   first-touch reads when those conditions affect the selector. Measure work at the boundary that changed, such as BLOB calls or
   requested bytes, alongside latency and any added memory. Treat those bytes
   as API-level work. Physical I/O needs a separate measurement. Keep noisy
   timing comparisons in the [experiment workflow](../experiment-hygiene/SKILL.md).
</process>

<examples>
- For selective flat reads, use the [SQL regression](../../../tests/test-flat-read.py)
  for the distance oracle and transaction cases. The C harness in
  [test-unit.c](../../../tests/test-unit.c) checks which buffer ranges changed
  on sparse and dense paths and covers an expired BLOB handle. Run
  `just test-loadable` and `just test-unit` from the repository root for the
  respective suites after following [contributor setup](../../../docs/agent-onboarding.md).
- For native cold top-k, [the sharding integration test](../../../engine/crates/vecsearch-core/tests/sharding.rs)
  checks results and counter totals across reopen and subsequent queries. Read
  [the counter contract](../../../ARCHITECTURE.md#native-cold-search-counters)
  before interpreting those counts. They track a particular sparse fallback. Use
  another check when the hypothesis concerns filters, large k, or other
  reasons for switching paths.
</examples>

<provenance>
The paired result and path checks are adapted from the
[Polars streaming top-k tests](https://github.com/pola-rs/polars/blob/556a6415fe58ffd73f1721864ee40990f988a204/py-polars/tests/unit/streaming/test_top_k_row_group_skip.py#L35-L95).
The compact dispatch and kernel guidance is adapted from the
[Polars Rust style example](https://github.com/pola-rs/polars/blob/556a6415fe58ffd73f1721864ee40990f988a204/docs/source/development/contributing/code-style.md#L36-L87).
</provenance>
