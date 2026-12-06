# Automatic scheduling: compact evidence

These saved summaries support the [5 December report](../../automatic-scheduling-20261205.md).
`versions.json` identifies the frozen main, preceding performance and automatic
builds. `regular` is the historical arm label, not the current UI spelling `uniform`.

`cases.json` freezes the measured case definitions instead of using a future
version of the suite plan. `comparison/analysis.json` retains every trial time
and the per-case aggregates.
Other cohort directories retain forced-policy and longer-control analyses.
`primary-tables.csv`, `forced-summary.json` and `long-summary.json` contain the
reported derived comparisons. This is a compact evidence set, not a replacement
for the full scientific validation records, process traces, source archives or
external physics fixtures retained in the original local artifacts.

Regenerate tables in a writable copy:

```sh
replay=$(mktemp -d)
cp -R docs/benchmarks/2026-12-05/automatic-scheduling/. "$replay/"
python -m benchmarks.synthetic.report_tables "$replay"
diff -u docs/benchmarks/2026-12-05/automatic-scheduling/primary-tables.csv "$replay/primary-tables.csv"
```

To validate raw trials and regenerate `analysis.json`, use
`python -m benchmarks.synthetic.analyze COHORT_DIRECTORY` with the full cohort.
The [consolidated suite guide](../../../../benchmarks/synthetic/README.md#consolidated-fixed-work-comparison)
describes preparing inputs and freezing builds for a new comparison. Real-integrand
replays require the original captures and compatible generated states; these are
not checked in. The current synthetic unit cases require neither.

CSV line endings are normalized to LF; recorded numerical values are unchanged.
