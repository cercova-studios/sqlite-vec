# Experiments & Micro-Benchmarks

This directory consolidates the former `benchmarks/` and `benchmarks-ann/` trees into a single location for reusable benchmark harnesses.

- **`experiments/micro/`**: Rust Criterion micro-benchmarks compiling `../../sqlite-vec.c`.

## Where Results & Reports Go

Do **not** commit dated experiment markdown trees, datasets, databases, or raw outputs here.

- **Completed reports, protocols, and receipts:** Track in [GitHub Issues (`label:experiment`)](https://github.com/cercova-studios/sqlite-vec/issues?q=label%3Aexperiment) using `.github/ISSUE_TEMPLATE/experiment.yml` and attach documents via `gh issue artifact create`.
- **Experiment index & historical recovery:** See [Reproducing-Experiments](https://github.com/cercova-studios/sqlite-vec/wiki/Reproducing-Experiments) in the project wiki (historical ANN runners remain recoverable via `git checkout 5549df6 -- benchmarks-ann/`).
- **Workflow rules:** Follow [.agents/skills/experiment-hygiene/SKILL.md](../.agents/skills/experiment-hygiene/SKILL.md) and [.agents/skills/repo-hygiene/SKILL.md](../.agents/skills/repo-hygiene/SKILL.md).
