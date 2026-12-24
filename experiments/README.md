# Experiments & Micro-Benchmarks

Reusable benchmark harnesses for `sqlite-vec`.

- **`experiments/micro/`**: Rust Criterion micro-benchmarks compiling `../../sqlite-vec.c`.

## Model requirements

Use only models already downloaded through LM Studio. Follow the
[project model policy](../AGENTS.md#use-existing-lm-studio-models-only)
before running or replaying an experiment. If the pinned model is unavailable,
pause the run without downloading or substituting weights.

## Reporting & Tracking

- **Reports, protocols, and receipts:** Open a [GitHub Issue (`label:experiment`)](https://github.com/cercova-studios/sqlite-vec/issues?q=label%3Aexperiment) using `.github/ISSUE_TEMPLATE/experiment.yml` and attach documents via `gh issue artifact create`.
- **Experiment index & replay:** See [Reproducing-Experiments](https://github.com/cercova-studios/sqlite-vec/wiki/Reproducing-Experiments) in the project wiki.
- **Workflow rules:** Follow [.agents/skills/experiment-hygiene/SKILL.md](../.agents/skills/experiment-hygiene/SKILL.md) and [.agents/skills/repo-hygiene/SKILL.md](../.agents/skills/repo-hygiene/SKILL.md).
