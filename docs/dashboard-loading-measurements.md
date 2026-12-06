# Dashboard loading: main versus persistent resources

Historical comparison retained as the baseline. See the subsequent
[task-performance measurements](task-performance-measurements.md) and
[campaign scaling measurements](campaign-incremental-resources.md) for subsequent changes.
The [resource guide](dashboard-resources.md) describes current behavior.

Measured on 2026-12-05. The comparison uses `origin/main` at `36bd97a9` and
`codex/training-pipeline-performance` at `9300922d` with the uncommitted dashboard
resource implementation. Both HTTP servers use optimized builds with GammaLoop
and Symbolica enabled. Binary hashes, source-file hashes, fixture hashes and raw
HTTP measurements are retained under
`artifacts/benchmarks/dashboard-resources-20261205/`.

## Findings

**Prepared performance reads are substantially faster; first access to old history
is still a problem.** The new campaign Overview makes this worse on a cold cache:
its recent-window request also waits for all-history activity totals. In this
fixture that request exceeded the 180-second client deadline, versus approximately
8 seconds for main's recent-window-only view. This is a real regression, not a
polling delay. Background preparation and the foreground scan duplicate work.

The raw campaign pagination also has an unfavorable query plan: PostgreSQL uses
a parallel sequential scan and sorts by `(created_at, id)` to return each 4,096-row
page across several runs. Repeating that for the remaining history is expensive.
The recorded plan is `raw-campaign-plan.txt` in the artifacts directory. Across the
whole comparison, PostgreSQL reported 81 GB of temporary-file writes for main and
58 GB for current; these totals include cold work and are not per-request figures.

Ordinary Result/Observables responses still have approximately the same costs.
They already read persisted scientific snapshots on main. The new resource layer
does not make serialization or transfer of a megabyte of histogram data disappear.
Unchanged performance graphs benefit additionally from revision validation, which
avoids rebuilding and sending the graph arrays.

## When requests start

- Activating a mounted tab issues its request immediately; it does not wait for
  the 3-, 5- or 10-second polling interval. The next periodic request starts one
  interval **after the previous request completes**.
- Graphs debounce a selected time range by **150 ms**. The loading indicator also
  has a separate 150 ms display delay to avoid flashing on fast reads.
- Initial component code loading/mounting can precede the request. A campaign's
  child Diagnostics/Graphs first need its child list if unavailable. Sampling
  progression waits for the current-result response to declare its history panels.
- Returning to a cached view can display retained data before its HTTP request
  finishes. That is different from reducing server response time.
- A campaign performance request reads and prepares reusable **backend child
  resources**. It does not issue browser requests for every child tab. Consequently
  a later child performance request can be fast despite the initial parent being
  slow. Parent task Result generally reads an already combined result snapshot;
  it does not populate every child's browser Result/Observable cache.

Relevant implementation: [polling](../dashboard/src/hooks/usePolling.js),
[graph loading](../dashboard/src/hooks/usePerformanceHistory.js),
[task output](../dashboard/src/hooks/useTaskOutput.js),
[campaign overview](../src/server/campaign/overview.rs), and
[performance preparation](../src/server/resources/performance.rs).

Searchable dropdowns now preserve selected-option identity and avoid the UI
library's automatic highlight reset on an unchanged refresh. Polling continues
while they are open. Tests exercise mouse hover, keyboard selection, input text,
list scroll, in-flight responses, run-search pagination and template folders.
Inactive workspaces and hidden browser pages still pause their polling.

## Fixture and interpretation

The isolated databases contain one regular run and a campaign with ten children,
using copied real NLO data. A nonpublishing child was separated from an existing
11-child campaign to form the standalone comparison. Both publishing contributors
remain in the campaign; its results are therefore partial, with two contributing
children. Four children are active (two training and two inference); six are
inactive. No evaluator or sampler processes are launched.

| History | Regular run | Ten-child campaign |
| --- | ---: | ---: |
| Evaluator reports | 148,105 | 962,449 |
| Sampler reports | 10,556 | 58,400 |
| Publisher streams | 40 | 200 |

Report payloads and timestamps within each publisher's history are retained.
The active runs' history ends are aligned to one fixed time. Older result rows
retain their compact progression statistics; latest full observable payloads and
stage snapshots are retained. Queues are empty. Live assignment counts are simulated;
these tests do not reproduce evaluator compute, continuous concurrent publication,
or a large work-queue backlog.

The three conditions are:

1. **Initial:** first visit to each resource in a fresh browser-equivalent session,
   beginning with no derived performance/diagnostic caches. Resources are visited
   in table order. Earlier visits may prepare data reused by later ones; this is
   deliberately not a separate cold database for every row.
2. **Unchanged:** revisit after preparation, with no new publications. Client
   history cursors and graph revision validators are sent as the dashboard sends
   them. Wall-clock lease/age fields can still change.
3. **Changed:** append reports and result publications for the regular run and
   exactly four campaign children. The other six children's sources stay fixed.
   Result updates repeat the existing measured population: sums/counts increase,
   means stay fixed and standard errors change. This tests loading/invalidation,
   not scientific convergence. Parent derived results are published too, as they
   would be by the campaign controller.

Numbers measure local HTTP response time through complete body receipt, including
server computation and serialization. They exclude browser rendering and network
latency to the user's computer. JSON parsing time and response sizes are in the raw
records. Graph timings include the two sequential context/detail requests used by
main, versus the combined request now. Campaign Diagnostics/Graphs select one child;
they are not ten-child graph aggregation. The child-list request is listed separately
as Campaign controls.

Campaign reloads are at least ten seconds apart, beyond main's eight-second response
cache. Ordinary reloads are at least five seconds apart. Each table cell is one
measurement; large scans and timeouts make a long repeated matrix expensive.
These are matched, serial requests on a shared host, not exclusive-host medians.
Small differences between inexpensive requests should not be treated as regressions
or gains. A timeout is a lower bound, not a completed response.

<!-- measurement-tables -->

## Measurements

Each cell is **main → current**. Initial visits share background preparation; see the conditions above.

### Regular run

| Resource | Initial | Unchanged reload | Changed reload |
| --- | ---: | ---: | ---: |
| Task queue | 51 ms → 37.2 ms | 21.1 ms → 20.1 ms | 25.4 ms → 15.4 ms |
| Run Summary / Settings | 29.4 ms → 28.2 ms | 36.2 ms → 34.1 ms | 25.2 ms → 35.2 ms |
| Task Result | 25.3 ms → 20.7 ms | 25.1 ms → 47.6 ms | 23.5 ms → 24.4 ms |
| Task Observables | 116 ms → 123 ms | 150 ms → 104 ms | 110 ms → 228 ms |
| Task Diagnostics | 70.9 ms → 74.9 ms | 57.9 ms → 82.8 ms | 70.2 ms → 102 ms |
| Task summary | 12.2 ms → 8.82 ms | 13.8 ms → 11.8 ms | 10.1 ms → 10.3 ms |
| Sampling progression | 79.3 ms → 84.9 ms | 63.2 ms → 70.9 ms | 41.3 ms → 38.9 ms |
| Performance Overview — 30 s | 3.3 s → 3.02 s | 3.5 s → 33.8 ms | 3.61 s → 230 ms |
| Performance Overview — 5 min | 2.34 s → 2.57 s | 2.34 s → 44 ms | 3.75 s → 66.9 ms |
| Performance Overview — All | 36.9 s → 36.2 s | 40.2 s → 35.6 ms | 50.2 s → 24.8 ms |
| Performance Diagnostics — 30 s | 2.72 s → 47.1 ms | 3.9 s → 109 ms | 4.25 s → 127 ms |
| Performance Graphs — context + 30 s | 31.8 s → 4.25 s | 59.8 s → 7.25 ms | 41.2 s → 5.59 s |

### Campaign: ten children, four active

| Resource | Initial | Unchanged reload | Changed reload |
| --- | ---: | ---: | ---: |
| Task queue | 13 ms → 14.8 ms | 35.4 ms → 83.4 ms | 18.1 ms → 21.6 ms |
| Run Summary / Settings | 19.6 ms → 22.8 ms | 31 ms → 57.7 ms | 19.9 ms → 25.5 ms |
| Task Result | 44.7 ms → 40.3 ms | 60.7 ms → 99.4 ms | 67.4 ms → 53.1 ms |
| Task Observables | 76.1 ms → 65.9 ms | 107 ms → 125 ms | 59 ms → 69.4 ms |
| Task Diagnostics | 32.9 ms → 48.8 ms | 43.9 ms → 46.1 ms | 36.7 ms → 55.6 ms |
| Task summary | 30.6 ms → 30.1 ms | 31 ms → 46.3 ms | 30.6 ms → 47.9 ms |
| Campaign controls / child list | 5.78 ms → 5.76 ms | 6.44 ms → 13.5 ms | 5.5 ms → 7.34 ms |
| Performance Overview — 30 s | 7.9 s → >180 s (timeout) | 10.1 s → 639 ms | 8.95 s → 707 ms |
| Performance Overview — 5 min | 9.64 s → 280 ms | 11.1 s → 167 ms | 9.31 s → 137 ms |
| Performance Overview — All | >180 s (timeout) → 300 ms | >180 s (timeout) → 361 ms | >180 s (timeout) → 421 ms |
| Performance Diagnostics — 30 s | 1.62 s → 64.9 ms | 1.59 s → 84.3 ms | 1.52 s → 87.4 ms |
| Performance Graphs — context + 30 s | 10 s → 5 s | 12.9 s → 11.5 ms | 10.3 s → 5.31 s |

Campaign Performance Diagnostics and Graphs above are the selected child’s views; Task Diagnostics combines compatible publishing children.
Unchanged graph reloads returned a small `not_modified` response (roughly 250 bytes) in the current version. Main still sent the context and selected graph arrays.

<!-- measurement-tables-end -->

A focused follow-up repeated Observable reads five times per version after the
matrix. Median regular-run latency was **102 ms on main / 89 ms now**; campaign
latency was **67.6 ms / 66.4 ms**. The isolated 228 ms current-version result in
the main table did not reproduce as a sustained regression. Payloads were about
1.08 MB for the regular run and 1.3 MB for the campaign in both versions.

The changed-data audit confirmed that exactly four campaign children updated
their performance resources and the other six retained their prepared resources.
Unchanged graphs returned `not_modified`; new publications invalidated those
validators. There were 140 successful requests and the four timeouts shown above.

Frontend validation passed 394 tests, lint and the production build; focused
dropdown tests also passed after the final keyboard-close adjustment.

## Why there are so many reports

The live installation had approximately two million evaluator report rows, with
its evaluator history and indexes occupying about 4.2 GB. Reports contain cumulative
counters, but every snapshot is appended to history. The default publication interval
is two seconds per evaluator: twenty evaluators produce about 36,000 rows per hour.

The persistent resource implementation accumulates exact interval summaries for
reading, while retaining raw reports. It does not perform age-based downsampling or
retention. Graph boundary intervals may still need original report pairs. Storage
compaction therefore needs an explicit precision/retention policy; it is separate
from caching numerical responses.

## Follow-up priorities

1. Do not make a recent campaign view wait for uncached lifetime activity. Return
   recent activity and the available sample/core-hour totals, with historical
   activity explicitly marked as preparing. Refresh it when preparation finishes.
   Avoid a concurrent full raw scan just to fill that optional part of the view.
2. Treat cold All/Graphs preparation as visible background work, with an explicit
   progress state and bounded foreground work. A raw scan that takes minutes is
   not a useful fallback for an interactive request. Where raw reading remains
   necessary, paginate indexed per-run/publisher streams rather than repeatedly
   sorting the remaining campaign history. Numerical-only requests should also
   avoid constructing graph bins in the raw reader.
3. Reuse graph navigation context more broadly. A rolling-window reload currently
   requests all-history context too; changed sources can still make this costly
   even when the selected interval is short. Keep fresh selected detail separate
   from less frequently refreshed historical context.
4. Consider numeric response/revision reuse for Result and Observables, and avoid
   sending all histogram payloads when only one is displayed. These endpoints do
   not receive the same speedup as prepared performance summaries.
5. Define raw telemetry retention/downsampling after deciding which historical
   zoom precision must remain available. Keep this independent of scientific
   accumulators and recovery checkpoints.

The cold-loading backend changes above are recommendations, not implemented as
part of this measurement pass. No source database was migrated or stopped.

## Reproduction

[`benchmarks/dashboard_loading.py`](../benchmarks/dashboard_loading.py) provides
`export`, `restore`, `measure`, and `report` commands. Export uses a read-only,
repeatable-read transaction. Restore and simulated publications require explicitly
named loopback `dashboard_bench_*` databases. Apply each revision's migrations to
its private copy, run its API with the same build profile, then measure the two
URLs. The archived fixture manifest, instance configurations and launch script
record the exact setup used here. `report` regenerates the tables from JSONL.

The benchmark does not cover raster/PDF tasks, stratified task output, deployment
management, or log browsing; those need fixtures appropriate to their payloads.
