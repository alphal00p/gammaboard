# Branch consolidation — 6 December 2026

This pass completes the incremental campaign reduction work based on `11d4b2a2`
and consolidates the documentation/reproduction material for the current branch.

## Scope

- Persisted campaign reductions replace changed child contributions and recompute
  their ancestor groups, with consistent reads and publication/recovery fencing.
- The current references are [Training pipeline](../training-pipeline.md), its
  [packet source map](../sampler-to-evaluator-pipeline.md), and
  [Dashboard resources](../dashboard-resources.md). They agree on guided scheduling,
  queue format v5, database model 14 and task-bound performance retention.
- The [benchmark index](../benchmarks/README.md) separates current comparisons from
  historical investigations. Current reproduction helpers use explicit directories;
  the old raw-history exporter rejects sources whose history has already been pruned.
- Compact campaign and scheduling evidence is checked in. Generated binaries,
  database dumps, physics states and full local runs remain outside Git.

## Checks

All automatic checks in [CI](../../.github/workflows/ci.yml) passed locally against
the working tree committed with this report. This was a local rerun, not a hosted
GitHub Actions run. It used the Nix build environment, Node 20.20.2, Python 3.13,
and Python 3.11.8 for the minimum-version Slurm check. The private database was
PostgreSQL 17.9; the hosted workflow declares PostgreSQL 16.

| Check | Result |
| --- | --- |
| Rust workspace: default / minimal / Symbolica-only | 529 / 470 / 495 tests and doctests passed |
| PostgreSQL store / cluster / dashboard read models | 73 / 6 / 4 passed |
| Core end-to-end workflows / foreground signal shutdown | 44 / 1 passed |
| Process API: default / minimal / Symbolica-only | 4 / 2 / 2 passed |
| Frontend | 403 tests; lint, production dependency audit and isolated build passed |
| Python SDK | 85 tests; wheel build, clean wheel import/install and dependency check passed |
| Startup / benchmark helpers / FastSecDec reproduction helper | 11 / 78 / 4 passed |
| Slurm/UBELIX, Python 3.11.8 and 3.13 | 75 tests in each environment passed |

Formatting, workspace checks, all-feature and feature-specific Clippy, dependency
isolation, native/process evaluator parity, CLI documentation, tracked TOML and
Slurm shell syntax also passed. Recovery workflows used seeds 17 and 41. The new
campaign publication-race regression is included in CI's database checks.

## Reproduction verification

- The checked-in campaign response archive regenerates all 105 numerical comparisons
  and the exact timing CSV without a database.
- The tracked scheduling analyzer reproduces the saved primary cohort's analysis
  and comparisons; the table helper regenerates the exact primary CSV from the
  compact evidence and frozen case definitions.
- Fresh synthetic campaigns with 2/1 and 4/2 total/active children passed 42 response
  comparisons, including both new API helper lifecycles and process cleanup. This
  smoke test verifies the recipe; its timings are not additional performance claims.
- The historical exporter rejects model 13+ sources instead of silently exporting
  an incomplete performance history after pruning.

Logs, commands and the machine-readable summary are retained locally under
`artifacts/validation/branch-consolidation-20261206/`. The benchmark guides describe
new measurements without depending on this local directory. Large throughput
matrices, external physics/container workflows and the opt-in FastSecDec scientific
reproduction were not rerun; they are outside automatic CI. The live deployment and
its database were not modified. Generated frontend output used an isolated folder.
