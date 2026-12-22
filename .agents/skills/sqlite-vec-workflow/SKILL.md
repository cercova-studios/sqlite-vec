---
name: sqlite-vec-workflow
description: Set up this sqlite-vec fork as a project dependency or contributor checkout; find portable project context via the wiki and GitHub Issues, fix issues, run research, and prepare authorized wiki or fork updates.
---

# Work with this sqlite-vec fork

Run from the repository root. Read `AGENTS.md` and
`docs/agent-onboarding.md` first; they provide the supported commands and context
map. This skill works across agent hosts and does not require private chat access.

## Choose the smallest route

1. **Consume the fork:** follow `docs/local-bundle.md`. Build committed HEAD with
   `python3 scripts/local_bundle.py build --output /absolute/new/project/.sqlite-vec`,
   then verify the installed bundle. Keep application databases outside it. Do not
   substitute upstream registry packages when the task requires fork features.
2. **Contribute:** run `python3 scripts/bootstrap.py` for read-only prerequisites,
   then `python3 scripts/bootstrap.py dev --output /tmp/sqlite-vec-dev` with a fresh
   destination. Read the reported log on failure; fix the cause and use a new
   destination. Install tools or download vendor inputs only through explicit setup.
3. **Orient:** read `ARCHITECTURE.md` and the project wiki's current decisions,
   results, [Roadmap](https://github.com/cercova-studios/sqlite-vec/wiki/Roadmap),
   and [Development handoff archive](https://github.com/cercova-studios/sqlite-vec/wiki/Development-Handoff-Archive).

## Check work in progress

1. **Find related work.** Look up the capability and its owner in the
   [integration roadmap](https://github.com/cercova-studios/sqlite-vec/wiki/Integration-Roadmap).
   Search [issues](https://github.com/cercova-studios/sqlite-vec/issues) and
   [pull requests](https://github.com/cercova-studios/sqlite-vec/pulls) by
   problem or behavior. Include closed experiments and merged changes.
2. **Check local progress.** Run `git status --short --branch` and
   `git worktree list`. Inspect recent changes in the relevant branch with
   `git log -5 --oneline <branch> -- <path>`. Coordinate any overlap before editing.
   A worktree alone does not establish activity. If remote checks are
   unavailable, report the gap and use local evidence.
3. **Choose what to reuse.** Read the implementation, callers and tests.
   Check prior protocols and results with
   `gh issue artifact list <N> -R cercova-studios/sqlite-vec`. Identify what
   you can extend, what remains unanswered and which check will settle it.

## Review a structural change

1. **Before editing**, trace callers, dependencies and the source of truth.
   Compare the smallest extension with the proposed design. Which files and
   consumers would each of two likely follow-ups affect?
2. **Before handoff**, run the [architecture review](../repo-hygiene/SKILL.md#architecture-review)
   and test the affected behavior. Check for duplicate interfaces, stale
   adapters and complexity shifted to callers.
3. **Summarize briefly** what you reused or retired, why any new complexity
   is justified, which guarantees you verified and what remains uncertain.
   Name the evidence that would change the decision.

## Fix an issue or investigate a strategy

Isolate builds from another contributor's dirty sources. Reproduce a defect
with a focused regression. For research, state a question, fixed inputs and
an independent oracle.
Read callers and transaction behavior before changing the implementation. Preserve
the SQLite-only C dependency boundary and existing CLI/MCP/read-only contracts.

For query pruning, selective reads, kernel changes or top-k optimization,
use the [fast-path review](../sqlite-vec-fast-path-review/SKILL.md) to check
results, path selection, and performance separately.

Run relevant baseline/candidate checks. The bootstrap is a starting check, not
the full profile-specific suite. Keep reusable micro-benchmarks under `experiments/`. Record experiment
protocols, hashes, measurements, counterexamples, and limitations on a GitHub
Issue (`label:experiment`, `.github/ISSUE_TEMPLATE/experiment.yml`) with
documents attached via `gh issue artifact create`; distinguish negative outcomes from
failed verification. Do not alter gates to make a result pass.

## Leave portable context

Keep the repository focused on code and contributor instructions; follow
[repo hygiene](../repo-hygiene/SKILL.md) for documentation placement, `archgraph`
structural checks, and multi-agent Git hygiene. Update interface/setup docs and
`ARCHITECTURE.md` with changed behavior. Keep historical decisions,
alternatives, handoffs, and roadmap changes in the
[wiki](https://github.com/cercova-studios/sqlite-vec/wiki), and track
experiments, protocols, receipts, and bug queues in
[GitHub Issues](https://github.com/cercova-studios/sqlite-vec/issues) via
`gh issue artifact`. Use current code links and exact revisions; label
implemented behavior, prototypes, plans and unverified assumptions. Do not
publish private conversations or local data.

Publication requires authorization. This is a personal fork: push only to
`origin` (`cercova-studios/sqlite-vec`), never `upstream` (`asg017/sqlite-vec`).
For wiki updates, clone `https://github.com/cercova-studios/sqlite-vec.wiki.git`
into a temporary directory, inspect its current pages and concurrent changes,
commit/push only reviewed updates, and remove the temporary clone. Otherwise
prepare a local patch. End the handoff with changed paths, revision, checks
actually run, remaining risks and one next action. Do not infer remote-write
authority from this skill.
