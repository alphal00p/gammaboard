# Task performance: bounded storage and loading measurements

Historical model-13 measurement; campaign aggregation has since changed. See
[campaign scaling](campaign-incremental-resources.md) and the current
[resource guide](dashboard-resources.md).

Measured on 2026-12-05. **Only the new implementation was rerun.** Main numbers
come from the [previous matched comparison](dashboard-loading-measurements.md),
using `origin/main` at `36bd97a9`. The new build uses
`codex/training-pipeline-performance` at `9300922d` plus the then-uncommitted implementation later included in `11d4b2a2`. Binary/source hashes and all 72 new responses are recorded under
`artifacts/benchmarks/task-performance-20261205/`.

## Findings

All 72 requests completed without errors or timeouts. On first access:

- Regular task `All`: **36.9 s → 6.25 ms**.
- Regular graphs (full context + 30-second detail): **31.8 s → 199 ms**.
- Campaign 30-second overview: **7.9 s → 215 ms**.
- Campaign `All`: **over 180 s → 13.9 ms**.

After new data, regular/campaign `All` took 6.28/16.2 ms, and regular/selected-child
graphs took 166/104 ms. Unchanged graphs returned revision-only responses in
8.79/2.07 ms. The campaign five-minute overview remains the slowest performance
view at 479–588 ms: it still reduces the retained interval reports.

The previous persistent-cache approach had a cold campaign 30-second request
exceed 180 seconds while it prepared lifetime summaries. That preparation no longer
exists on the request path. Compared with that previous implementation:

| View | Initial: previous → new | Changed: previous → new |
| --- | ---: | ---: |
| regular: overview all | 36.2 s → 6.25 ms | 24.8 ms → 6.28 ms |
| regular: graphs 30 | 4.25 s → 199 ms | 5.59 s → 166 ms |
| campaign: overview 30 | >180 s → 215 ms | 707 ms → 167 ms |
| campaign: overview all | 300 ms → 13.9 ms | 421 ms → 16.2 ms |
| campaign: graphs 30 | 5 s → 107 ms | 5.31 s → 104 ms |

The previous warm five-minute overview for a regular run was about 44–67 ms;
the new version takes about 91–93 ms. This small absolute regression is the cost
of reducing retained reports rather than the prior fine-grained summary hierarchy.
The much larger initial-load and storage gains do not depend on that hierarchy.

## Conditions and limitations

The same frozen fixture contains one regular run and a campaign with ten children,
four active and six inactive. It includes real NLO results, two publishing campaign
contributors, simulated assignments and empty work queues. No compute workers were
started. Changed-data requests follow new publications for the regular run and
exactly four children (73, 74, 81, 82). Stored revisions confirm the other six did
not change.

Each cell is one serial local HTTP measurement, including computation, serialization
and body transfer, excluding browser rendering. A fresh session first visits every
resource in table order; this is not a separate OS-cold database per resource. The
new test starts after the mandatory legacy conversion. Reloads respect the prior
five-/ten-second intervals. Unchanged graphs send validators. These are shared-host
measurements, not medians or a live evaluator-throughput benchmark. Ordinary Result
and Observables continue to read scientific snapshots; small millisecond differences
should not be interpreted as meaningful speedups.

**Scope changed intentionally:** main aggregated performance across a regular run;
the new regular and selected-child views show their selected task. Campaign lifetime
statistics still cover all child tasks. Therefore the figures compare the old and
new user-visible workloads, rather than identical numerical outputs for every panel.
Campaign recent overviews also include the inexpensive all-child lifetime summary.

## Conversion and storage

The one-time startup conversion took **115.2 seconds** for 1,179,510 raw reports.
That cost is separate from every HTTP timing below. It runs before the API accepts
requests, can resume after interruption, and removes converted raw rows only after
their durable summaries are committed. Subsequent starts reuse those summaries.
For a large upgrade, use foreground startup or an appropriately long startup timeout.

After conversion and the changed-data round:

| Stored performance data | Count |
| --- | ---: |
| Task/worker summaries | 280 across 13 tasks |
| Retained recent reports | 32,378 (largest publisher: 148) |
| Compact graph bins | 109,758 (largest publisher: 600) |
| Remaining legacy report rows | 0 |

Raw-history relations in the saved seed occupied **2.58 GB**, including indexes.
The new summary/report/bin relations occupy **170.5 MB**, about **93% less**.
This excludes scientific results, current node records, and recovery copies. The
benchmark fixture has no sampler checkpoints; recovery-copy correctness is covered
by the separate PostgreSQL tests. Byte counts are allocated relation sizes, including
indexes and publication churn, not serialized payload estimates.

The changed-data replay published 120 reports through the new storage path in
0.554 s (4.61 ms/report serially), including fixture staging-row deletion. This is
not a native concurrent-worker throughput comparison or a measurement of additional
overhead versus main.

## Reproducing the comparison

Use a private database restored from the saved fixture and converted to model 13.
The `measure` command accepts `--only-current --publisher /path/to/task_performance`
to issue the same 72 requests without starting or querying main. The publisher is
built with `cargo build --release --example task_performance`; it uses the normal
report-writing path with the fixture timestamps. The benchmark refuses writes to
databases outside the loopback `dashboard_bench_*` namespace.

Generate the comparison using saved baseline measurements:

```bash
python benchmarks/dashboard_loading.py report \
  artifacts/benchmarks/task-performance-20261205/http \
  --baseline artifacts/benchmarks/dashboard-resources-20261205/http/requests.jsonl
```

## Implementation and validation

See [dashboard resources](dashboard-resources.md) for the storage, task selection,
window, browser cache and recovery contracts. Task publication uses independent
worker rows; checkpoint capture/restore coordinates them through task-scoped locks.
Result plot timestamps are stored with results before old performance data is pruned.

Validation passed: 515 Rust tests/doctests, 73 PostgreSQL store cases, three database
resource regressions, 44 core end-to-end cases (including four seeded crash/recovery
scenarios), four process API cases, foreground shell shutdown, and 396 dashboard
tests. Clippy, formatting, frontend lint and the isolated frontend build also passed.
The end-to-end matrix initially had one environment failure: its fixture replaced
Nix's Python module path and hid NumPy. That case passed with the path preserved;
the other 43 did not need rerunning.

Validation details and logs are under
`artifacts/validation/task-performance-20261205/`. The existing deployment was not
migrated or restarted. Database model 13 requires a coordinated upgrade of backend,
workers and dashboard.

<!-- measurement-tables -->

## Measurements

Each cell is **main → current**. Initial visits follow a fixed order; one-time conversion is excluded, as described above.

### Regular run

| Resource | Initial | Unchanged reload | Changed reload |
| --- | ---: | ---: | ---: |
| Task queue | 51 ms → 87.3 ms | 21.1 ms → 2.98 ms | 25.4 ms → 3.05 ms |
| Run Summary / Settings | 29.4 ms → 29.8 ms | 36.2 ms → 8.17 ms | 25.2 ms → 16.7 ms |
| Task Result | 25.3 ms → 38.3 ms | 25.1 ms → 15.7 ms | 23.5 ms → 12.4 ms |
| Task Observables | 116 ms → 113 ms | 150 ms → 127 ms | 110 ms → 125 ms |
| Task Diagnostics | 70.9 ms → 76.8 ms | 57.9 ms → 63.6 ms | 70.2 ms → 59.2 ms |
| Task summary | 12.2 ms → 13.8 ms | 13.8 ms → 11.5 ms | 10.1 ms → 12.5 ms |
| Sampling progression | 79.3 ms → 82.8 ms | 63.2 ms → 8.51 ms | 41.3 ms → 9.72 ms |
| Performance Overview — 30 s | 3.3 s → 41.9 ms | 3.5 s → 31.8 ms | 3.61 s → 27.8 ms |
| Performance Overview — 5 min | 2.34 s → 93.2 ms | 2.34 s → 93.2 ms | 3.75 s → 90.6 ms |
| Performance Overview — All | 36.9 s → 6.25 ms | 40.2 s → 5.57 ms | 50.2 s → 6.28 ms |
| Performance Diagnostics — 30 s | 2.72 s → 24.6 ms | 3.9 s → 22.5 ms | 4.25 s → 23.1 ms |
| Performance Graphs — context + 30 s | 31.8 s → 199 ms | 59.8 s → 8.79 ms | 41.2 s → 166 ms |

### Campaign: ten children, four active

| Resource | Initial | Unchanged reload | Changed reload |
| --- | ---: | ---: | ---: |
| Task queue | 13 ms → 4.45 ms | 35.4 ms → 3.59 ms | 18.1 ms → 4.59 ms |
| Run Summary / Settings | 19.6 ms → 17.5 ms | 31 ms → 8.78 ms | 19.9 ms → 11.4 ms |
| Task Result | 44.7 ms → 36.8 ms | 60.7 ms → 35.9 ms | 67.4 ms → 34.5 ms |
| Task Observables | 76.1 ms → 69.7 ms | 107 ms → 60.9 ms | 59 ms → 65.9 ms |
| Task Diagnostics | 32.9 ms → 35.3 ms | 43.9 ms → 8.49 ms | 36.7 ms → 33.6 ms |
| Task summary | 30.6 ms → 31.7 ms | 31 ms → 29.5 ms | 30.6 ms → 29.9 ms |
| Campaign controls / child list | 5.78 ms → 5.89 ms | 6.44 ms → 4.62 ms | 5.5 ms → 4.95 ms |
| Performance Overview — 30 s | 7.9 s → 215 ms | 10.1 s → 197 ms | 8.95 s → 167 ms |
| Performance Overview — 5 min | 9.64 s → 588 ms | 11.1 s → 494 ms | 9.31 s → 479 ms |
| Performance Overview — All | >180 s (timeout) → 13.9 ms | >180 s (timeout) → 16.5 ms | >180 s (timeout) → 16.2 ms |
| Performance Diagnostics — 30 s | 1.62 s → 25.2 ms | 1.59 s → 34.6 ms | 1.52 s → 30.4 ms |
| Performance Graphs — context + 30 s | 10 s → 107 ms | 12.9 s → 2.07 ms | 10.3 s → 104 ms |

Campaign Performance Diagnostics and Graphs above are the selected child’s views; Task Diagnostics combines compatible publishing children.
Unchanged graph reloads returned a small `not_modified` response in the current version. Main still sent the context and selected graph arrays.

<!-- measurement-tables-end -->
