# Benchmark evidence

Current reference numbers, and where each one comes from, are in
[the baseline](../baseline.md). To take new measurements, use the
[benchmark guide](../benchmarking.md).

Two things are kept here:

- [`2026-12-10/baseline`](2026-12-10/baseline): the figures of the current baseline
  run (process API overhead, amortization and throughput scaling), as the baseline
  page shows them.
- The [automatic scheduling comparison](automatic-scheduling-20261205.md), with
  compact summaries in
  [`2026-12-05/automatic-scheduling`](2026-12-05/automatic-scheduling/README.md). It
  is the evidence for `training_scheduling = "auto"`, and the selector has not changed
  since. It compares frozen builds from that time, so its timing ratios do not combine
  with other studies.

Earlier investigations, rejected approaches and raw data are in git history up
to `07ee365c`.
