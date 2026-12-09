# Observable migration evidence

Two completed comparisons are retained; they have different baselines:

| Comparison | Report | Meaning |
| --- | --- | --- |
| Main → retained receivers, GammaLoop `00d7f4c9` → `9e4021da` | [Complete suite](retained/report.md), [evaluator detail](retained/evaluator-results.md) | Native/process evaluation, full tasks, database controls, checkpoints and dashboard reads. Existing numerical-review exclusions remain recorded. |
| Retained receivers → publication/request redesign, `9e4021da` → `e12e44ee` | [Focused upgrade](upgrade/report.md) | Native microbenchmarks and saved-data requests; no new Python sampler performance tests. Includes the cold-request timeout and previous JSONB write failures. |

The current dependency is the published squash `e2cd9a835`. Its evaluation API is
unchanged, but it includes upstream integration changes and state format 26.
**The timings here were not measured at that revision.** That update is build-checked
only. Do not relabel these measurements as results of the latest pin.

The [latest validation record](latest-validation.json) records the successful
release build, bundled-card syntax check, formatting and 98 targeted Slurm/hybrid
checks. No benchmark or complete backend suite was rerun.
[Retention accounting](retention.json) records approximately 1.8 GiB reclaimed.

## What is kept

- Reports, individual timing/accounting tables, input/configuration manifests,
  validation exclusions, failure records and per-trial cleanup receipts. Each
  comparison stores request records once in `readout-trials.json.gz`, keyed by
  original path; readable receipts are in `trial-receipts.json`. CSV copies use
  LF line endings without changing their values.
- The repository's `benchmarks/hepkit/` drivers, producer/codec/receiver helpers and
  focused reproduction instructions. These also retain the historical full-task
  matrix; historical defaults are identified in its README.
- The focused comparison's exact source patch, lockfile and new-file overlay (patch/lock files are gzipped).
  `upgrade/migration-base.bundle` preserves the original local `530278c2` source
  commit, whose history is now squashed. It requires main `7cfb6187` as a base.
- Detailed raw output and historical source snapshots in each local experiment's
  `raw-evidence.tar.gz`. They are not added to Git. Binary hashes remain recorded,
  but redundant copied executables and installed Python dependencies were removed.

The initial 6 December experiment is superseded by these comparisons. Its report,
manifest and compressed raw evidence remain local for historical checks. Older
training-protocol investigations and the separately prepared main installation
were outside this cleanup.

## Reproduce or inspect

The [harness README](../../../../benchmarks/hepkit/README.md) describes new runs.
For historical inspection, unpack the corresponding raw archive into a fresh
scratch directory. To rebuild the original migration source:

```sh
git fetch /path/to/migration-base.bundle \
  refs/codex-backups/observables-before-squash
# In a separate checkout at FETCH_HEAD, decompress/apply source.patch.gz and
# overlay source-new/ from upgrade/source-overlay.tar.gz for the e12e44ee arm.
```

Use the recorded dependency locks, external state/card hashes and matching runtime;
compiled native states are not portable across arbitrary installations. Historical
states require the historical GammaLoop build. New-version measurements require
fresh format-26 states. Run comparisons in isolated temporary databases; never use
an active deployment. Detailed raw-output links in historical reports refer to the
local archives when those files have been removed from their expanded directories.
