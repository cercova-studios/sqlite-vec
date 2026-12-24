# Working on sqlite-vec

Start with [the portable onboarding guide](docs/agent-onboarding.md). It covers
dependency use, contributor setup and project context for any agent host.
Run `python3 scripts/bootstrap.py` for a read-only prerequisite report.

## Find the contract

- Read [ARCHITECTURE.md](ARCHITECTURE.md) before design or nontrivial edits.
- Read the [wiki](https://github.com/cercova-studios/sqlite-vec/wiki) for decisions,
  rationale, research outcomes, the [roadmap](https://github.com/cercova-studios/sqlite-vec/wiki/Roadmap),
  and the [handoff archive](https://github.com/cercova-studios/sqlite-vec/wiki/Development-Handoff-Archive).
  Track open work queues, bugs, and completed experiments in
  [GitHub Issues](https://github.com/cercova-studios/sqlite-vec/issues) using
  `gh issue artifact` for reports, protocols, and receipts rather than adding
  granular markdown logs to the codebase. Recheck current source and revision
  before relying on historical results.
- For guided workflows, read
  [.agents/skills/sqlite-vec-workflow/SKILL.md](.agents/skills/sqlite-vec-workflow/SKILL.md),
  [.agents/skills/repo-hygiene/SKILL.md](.agents/skills/repo-hygiene/SKILL.md),
  and [.agents/skills/experiment-hygiene/SKILL.md](.agents/skills/experiment-hygiene/SKILL.md).
  No Codex account, private memory, global skill installation or chat access is
  required to follow the repository guidance.

## Check work in progress before building

Before starting a feature, experiment or substantial refactor, check who is
already solving the problem, even in other files. Use the
[integration roadmap](https://github.com/cercova-studios/sqlite-vec/wiki/Integration-Roadmap)
and the [workflow checklist](.agents/skills/sqlite-vec-workflow/SKILL.md#check-work-in-progress).
For a small fix, limit the check to the affected area.

1. Coordinate overlapping work with its owner. Identify the component that
   should own the change and the consumers that depend on it.
2. Reuse tests and experiment harnesses. Reuse results only when the revision,
   workload and acceptance criteria still apply.

## Use existing LM Studio models only

For all project work, including tests, benchmarks, experiments and replays,
use only models already downloaded through LM Studio. Before inference,
verify that the local model matches the required ID, revision, quantization
and any pinned hashes. Record the model identity in the run receipt.

Use LM Studio’s local endpoint or read its files in place with an offline
loader. Disable automatic downloads in scripts, libraries and delegated jobs.
Never fetch or resume model downloads, even through LM Studio. Do not copy
weights into worktrees, scratch directories or separate caches.

If the required model is missing or cannot be verified, pause the affected
run, preserve its inputs and report the missing model or mismatch. Do not
substitute another model or fall back to a remote service.

## Keep the architecture cohesive

Choose the simplest design that preserves correctness and existing guarantees.
First remove unnecessary work. Prefer reusing, composing or extending existing
capabilities, in that order. Explain the gap before adding a dependency,
interface or primitive. Introduce a subsystem only when the existing boundaries
cannot support the requirement.

For structural changes, walk through two plausible follow-ups. Favor a design
that keeps each change local without building speculative features. Identify
what can be consolidated or retired. For parallel implementations, state why
they need to be independent and when to retire them.

## Preserve the boundaries

Keep the C core dependent only on SQLite. Optional Rust adapters, Lance storage,
model runners and experiments must not become native-core dependencies. Preserve
SQLite transactions, savepoint rollback, read-your-writes and explicit error
propagation. Treat ordinary application data as canonical; derived indexes must
match it. Keep `vecsearch mcp` read-only by default. Only a trusted host may
enable writes with `--allow-writes`. CLI data commands can write directly.

Inspect `git status` before editing and before committing. Other agents may work
in this checkout. Coordinate overlapping files, preserve unrelated edits and stage
explicit paths. Use an isolated checkout when another agent is changing sources
needed for your baseline. Never discard their work to make a build pass.

## Finish with evidence

At handoff, record the revision, results, blockers and next owner on the
relevant issue when authorized. Otherwise include them in the local handoff.

Reproduce issues before fixes and test the affected public interface. The native
bootstrap runs C unit and disposable in-memory vector/FTS checks; it does not
replace profile-specific Python, Rust, packaging or hybrid regressions. Report
failures and skips as such. Never claim an old receipt as a fresh check.

Update current contracts beside code. Keep plans and historical decisions in the
wiki. Make that context usable
without private conversations. Link exact sources and distinguish implemented
behavior, prototypes, negative results and planned work. Wiki publication, remote
writes, important-data migrations and destructive operations require authorization;
guidance and suggested commands do not grant it.

Keep the codebase focused on code and contributor instructions. Keep reusable
micro-benchmarks under [experiments/](experiments/README.md). Store granular
documentation, plans, and historical decisions in the
[wiki](https://github.com/cercova-studios/sqlite-vec/wiki), and track
experiments, protocols, receipts, and artifacts in
[GitHub Issues](https://github.com/cercova-studios/sqlite-vec/issues) with
`gh issue artifact`. Use
[Reproducing experiments](https://github.com/cercova-studios/sqlite-vec/wiki/Reproducing-Experiments)
to find experiment issues or recover historical harnesses from pinned Git
revisions. Keep active inputs in separate ignored scratch space and coordinate
before cleanup. Before starting or retiring an experiment, follow
[experiment hygiene](.agents/skills/experiment-hygiene/SKILL.md) for ownership,
issue/artifact recording, authorized teardown and recovery checks.
