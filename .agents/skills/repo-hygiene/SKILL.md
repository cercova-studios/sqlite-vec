---
name: repo-hygiene
description: "Enforce sqlite-vec fork repository hygiene: keep only code and contributor instructions in git, route granular docs to the GitHub Wiki, track experiments/TODOs/bugs in GitHub Issues with gh issue artifact, preserve multi-agent checkouts and personal-fork remotes, and guard architectural complexity with archgraph. Use before adding docs, finishing a feature/refactor, cleaning a branch, or auditing repo health."
---

# Repository Hygiene for `sqlite-vec`

Keep `cercova-studios/sqlite-vec` clean, navigable, and structurally sound. Every file committed to the codebase must be source code, tests, build/packaging configuration, or concise contributor instructions.

## 1. Where Every Artifact Belongs

| Content type | Destination | Rule |
| --- | --- | --- |
| Source code, tests, build scripts, package manifests | Repository (`cercova-studios/sqlite-vec`) | Keep C core SQLite-only (`sqlite-vec.c`, `sqlite-vec-*.c`). |
| Reusable micro-benchmarks / benchmark harnesses | Repository (`experiments/`) | Keep runnable benchmark code only; put reports in GitHub Issues and datasets in ignored scratch. |
| Contributor setup, architecture boundaries, skills | Repository (`README.md`, `AGENTS.md`, `ARCHITECTURE.md`, `docs/`, `.agents/skills/`, component `README.md`) | Update beside code when contracts change. |
| Granular docs, design rationales, roadmaps, handoff archives | [GitHub Wiki](https://github.com/cercova-studios/sqlite-vec/wiki) (`sqlite-vec.wiki.git`) | Never commit `HANDOFF.md`, `TODO.md`, or multi-file design logs into the repo. |
| Experiments, benchmarks, protocols, receipts, fuzzing/bug queues | [GitHub Issues](https://github.com/cercova-studios/sqlite-vec/issues) + `gh issue artifact` | Attach markdown/JSON/HTML reports to the issue; link from wiki `Reproducing-Experiments`. |
| Datasets, models, local DBs, build outputs, scratch scripts | Ignored local scratch (`/tmp/...` or agent scratch dir) | Never commit raw outputs or downloaded assets. |

## 2. GitHub Issues & `gh issue artifact` Contract

Use the repository's Issue Forms in `.github/ISSUE_TEMPLATE/` (`experiment.yml`, `bug-or-fuzz.yml`, `roadmap-slice.yml`) and labels `experiment`, `fuzzing`, `roadmap`, or `bug`.

```sh
# 1. Create a tracking issue (open for queues/bugs; close when experiment completes)
gh issue create -R cercova-studios/sqlite-vec \
  --title "[Experiment] YYYY-MM-DD-slug: concise title" \
  --label experiment \
  --body "Summary, pinned revision, reproduction pointer, and artifact list."

# 2. Attach reports, protocols, or JSON receipts
gh issue artifact create <issue-number-or-url> \
  path/to/REPORT.md#REPORT.md \
  path/to/recorded/guide.md#recorded-guide.md

# 3. Verify attachments and close completed experiments
gh issue artifact list <issue-number-or-url>
gh issue close <issue-number-or-url> --reason completed
```

**Artifact naming constraint (enforced by GitHub API):**
- Names after `#` must start and end with a letter or number and contain **only** letters, numbers, spaces, periods, hyphens, and underscores (`[A-Za-z0-9][A-Za-z0-9 ._-]*[A-Za-z0-9]`).
- Replace `/` with `-` and strip parentheses `()` or other punctuation before uploading.

## 3. Wiki Publication Contract

Wiki edits require explicit user authorization for the current task. When authorized:

1. Clone `https://github.com/cercova-studios/sqlite-vec.wiki.git` into a disposable `/tmp/` directory.
2. Inspect existing pages (`Home.md`, `_Sidebar.md`, `Roadmap.md`, `Reproducing-Experiments.md`, `Development-Handoff-Archive.md`) so new pages are linked and no links rot.
3. Pin repository links to exact commit SHAs when citing historical evidence.
4. Commit, push to `origin master` of the wiki repo, and delete the `/tmp/` clone.

## 4. Architectural & Code Quality Guardrails

### Architecture review

Use the existing ArchGraph MCP for nontrivial code changes. If unavailable,
report the gap and inspect dependencies and the source diff manually.

1. Pin the base revision and scope. For an unfamiliar area, use `analyze_repo`
   and `get_graph_view`. Run `inspect_module` on affected modules before editing.
   Check upstream callers against the source, including dynamic dependencies.
2. Before handoff or commit, run `diff_architecture` against the pinned base
   with the same scope. Verify alerts against changed code. If an unchanged
   symbol is flagged, compare identical inputs to isolate baseline noise.
   Fix regressions or document the evidence and tradeoff for each exception.
3. At integration milestones, use `get_trajectory(record=true)` on comparable
   snapshots of the same project. Review recurring cycles, clones and complexity
   growth for consolidation. Record the affected owner and next decision.

### Review signals

- **Scope:** Exclude non-core directories when measuring production health: `["experiments/**", "examples/**", "tests/**", "bindings/rust/sqlite-vec.c", "**/target/**", "**/node_modules/**"]`.
- **Zero Rust cycles:** Keep `engine/` module graphs acyclic (`0` Rust SCCs). Place integration tests that depend on higher layers (e.g., `Engine`) under `crates/<name>/tests/` rather than inside lower modules like `router.rs`.
- **Bounded complexity:** Keep new or extracted functions under `CC < 15`; decompose monolithic handlers and parsers into single-responsibility helpers.
- **No copy-paste clones:** Consolidate repeated parsing, SQL binding, vector dispatch, and CLI rendering logic into parameterized helpers.
- **Known intentional baselines (do not "fix" blindly):**
  - The 8-file C `#include` amalgamation cycle (`sqlite-vec.c <-> sqlite-vec-*.c`) is intentional for single-translation-unit builds.
  - `#[serde(default = "...")]` callbacks in `vecsearch-dsl` are live via attribute strings (static AST dead-symbol false positives).

## 5. Multi-Agent Checkout & Personal-Fork Git Hygiene

1. **Personal fork boundary:** `origin` is `cercova-studios/sqlite-vec`; `upstream` is `asg017/sqlite-vec`. Never push branches or open PRs against `upstream`.
2. **Concurrent worktrees/agents:** Always run `git status --short` before editing and before committing. Stage **explicit file paths only** (`git add <path1> <path2>`). Never run `git add -A`, `git clean`, or discard unrelated working-tree edits or untracked `.claude/` / `.codex/` / `.cursor/` directories.
3. **Verify before commit:** Run the suites covering touched layers (for example `python3 scripts/build_native.py --prefix /tmp/vec-verify test-unit && rm -rf /tmp/vec-verify`, `cargo test --manifest-path engine/Cargo.toml --offline`, `python3 tests/test-bootstrap.py -v`, and WASM worker parity when `vecsearch-query`/`vecsearch-wasm` change). Report any skipped checks honestly.

## Verification Checklist

- [ ] No granular markdown logs, handoff/TODO files, or experiment report directories staged in git.
- [ ] All experiment/bug artifacts verified with `gh issue artifact list <N>`.
- [ ] Wiki links updated and pushed (only if authorized), with `/tmp/` wiki clone removed.
- [ ] Only explicit task paths staged; unrelated dirty files preserved.
- [ ] Relevant test suites pass and `archgraph` `diff_architecture` shows no unaddressed complexity/cycle/clone regressions.
