# Dashboard resources and performance loading

Dashboard resources have a scope (task, run, or campaign children) and a kind
(estimates, observables, diagnostics, performance, or configuration). The backend
combines numerical inputs before rendering panels. Current node management is
separate from a task's recorded performance.

## Storage and validity

| Resource | Retained data | Refresh/invalidation |
| --- | --- | --- |
| Estimates and observables | Scientific result snapshots and campaign derived results | Publication, child membership and coefficients |
| Sampling plots | Compact plot snapshots and incremental history cursor | Publication; cursor reset after recovery or a long gap |
| Campaign reductions | Replaceable child contributions and parent totals in `campaign_resource_*` | Independent publication notices, configuration, membership and recovery |
| Task performance | Durable totals, recent reports and compact history | Worker publication and checkpoint recovery |
| Node management and controls | Latest reports, assignments, leases and task state | Current database state |

`dashboard_resources` is an expendable, versioned cache. The separate
`task_performance_*` tables are authoritative after old reports are pruned; a
cache-version change must not discard them. The [resource contract](../src/server/resources/mod.rs)
rejects merging kinds such as configuration and scheduling. Performance combines
weighted measurements and counts, not rounded displayed percentages. Scientific
campaign reducers retain their coefficient, uncertainty and compatibility rules.

## Task performance

Every worker report identifies its task, execution epoch, publication sequence and
recovery generation. [Publication](../src/stores/performance.rs) updates three
bounded structures for that task and worker:

- Exact lifetime numerical totals, including weighted activity, sample counts,
  operation counts and timing moments. `All` reads these accumulators.
- The latest 300 seconds of reports plus one predecessor for interval clipping.
  A worker's final five minutes remain available after it stops.
- At most 600 compact graph bins, starting at two-second resolution and coarsening
  by powers of two. Bins retain weighted values, extrema and coverage. The display
  combines them into at most 600 bins across the selected task.

The storage cap is **per worker/task**, rather than one shared task accumulator.
This keeps report writers independent and avoids a hot row shared by evaluators.
Storage scales with participating workers and tasks, not the number of two-second
reports produced over a task's lifetime. Node retirement does not delete history.
The current node-management tables still retain each publisher's latest report.

Publication is transactional. Duplicate sequences are ignored; a new epoch begins
with explicit counter baselines. Reports from old node identities or recovery
generations are rejected. Brief database failures retry the same report. Sampler
operation measurements remain pending until their publication succeeds.

The [reader](../src/server/resources/performance.rs) uses a repeatable-read snapshot
and indexed bounded queries. Recent reports and compact bins are fetched in batches,
rather than one database round trip per worker. Numerical panels do not allocate or
build plot series. There is no raw full-history scan or deferred history
construction on the request path. Graph validators include task, source revisions,
recovery generation and time selection. Context and detail can share one request.

### Retention and interpretation

A regular run's Performance selector shares the Task queue's selected task. A
historical task displays its own counters and recorded worker resources, not the
currently running task's workers. Recent windows end at the selected task's last
report, so an inactive task retains meaningful 30-second and five-minute views.

`All` numerical statistics remain exact reductions of recorded intervals. Recent
windows use retained reports. Older graph ranges are approximate at their disclosed
resolution; fine-grained operation diagnostics cannot be reconstructed outside the
retained window. Missing coverage is not replaced by invented measurements. Legacy
reports lacking an initial baseline cannot recover work before their first report.

Result progression keeps sampler uptime on each scientific snapshot. Pruning
performance reports therefore does not remove or shift the Result plot's time axis.
Allocated core-hours remain in the independent task CPU accounting tables.

## Checkpoints and recovery

A sampler checkpoint atomically replaces its performance recovery copy in the same
database transaction. Shared task locks permit concurrent worker publications;
checkpoint capture and restore briefly take an exclusive task lock. A failed
checkpoint transaction changes neither copy. A stale sampler cannot overwrite a
checkpoint after recovery has advanced the task generation.

Restore replaces task performance with the saved copy and advances the generation,
rejecting later reports from the abandoned execution. Real allocated core-hours do
not roll back. There is one working performance set per task and at most the latest
checkpoint copy for that task, not a separate copy for every historical checkpoint.

## Campaigns

Campaign Result/Observable aggregation, evaluation diagnostics and Performance
Overview use persisted reductions in `campaign_resource_*`. The first request
builds contributions for existing children. Later requests replace only children
with a changed publication, task state, definition, membership or recovery
generation. Inactive and failed children retain their last valid contribution.

A sixteen-way reduction tree bounds how many intermediate aggregates change when
one child changes. This permits deletion and checkpoint rollback without trying
to subtract extrema or other noninvertible statistics. A changed leaf is replaced;
its ancestor groups are recombined from cached children. This is not arithmetic
subtraction of the old campaign result. Scientific coefficients and observable
names/layout compatibility retain their existing meaning.

Performance mirrors lifetime totals and exact recent interval
integrals at the parent. Recent windows use one common end: the latest recorded
report anywhere in the campaign. Recently stopped children contribute until their
recorded work falls outside that interval. The standard 30/300-second views read
the parent mirror; custom past selections can read indexed worker tails or compact
bins. Current worker assignments and freshness are still queried separately.

Worker reports write independent invalidation records, not a shared parent total.
A reader refreshes the mirror in a consistent database snapshot and acknowledges
only the revisions it consumed after committing. Reports published during that
refresh survive for the next request. Restarting the backend preserves the cache;
a cache calculation-version change rebuilds it from authoritative child data.
Scientific publication compares a hash of numerical content and provenance, so telemetry-only refreshes do not create
duplicate result snapshots.

Overview and aggregate Diagnostics responses omit the full child catalog. Child
selectors and editing controls request it separately. The controller still reads
small per-child scheduling/provenance metadata, and the Result Sub-runs table still
contains every child. These parts retain a cost proportional to total children.
See [implementation and scaling measurements](campaign-incremental-resources.md).

## Browser behavior

Plain-value readers (`usePolledResource`) and cursor/panel readers (`usePanelSource`)
share one polling scheduler, cache revision boundary and invalidation subscription.
Panel-specific reconciliation preserves stable object identities for unchanged
values and retains persisted UI choices separately from fetched numerical data.

[Polling](../dashboard/src/hooks/usePolling.js) runs only for active tabs and visible
browser pages. Activating a mounted tab fetches immediately; subsequent polls are
scheduled after the previous request completes. Graph range changes debounce for
150 ms. Searchable dropdowns preserve highlight, input and scroll while polling
continues. Campaign child views first obtain their child list if it is not cached.

The page-session cache holds at most 64 entries / approximately 64 MiB, with a
30-minute lifetime after the last write. Returning to a view shows cached data while
revalidating. Cache keys include the task. Identical GETs share in-flight work;
canceling one reader does not cancel another. Mutations are not coalesced.
Successful management edits invalidate in-flight reads and immediately revalidate
mounted active resources. Their previous display remains visible. Preview/status
requests do not invalidate anything. An explicit refresh joins that revalidation
instead of canceling it. Authentication changes and deletion discard cached data,
including retained log/run-list pages. Request generations fence late responses even
when a transport ignores abort. Authentication fences apply before and after the
credential change. Task history honors explicit null/reset cursors after recovery.

Graph requests use revision validators to avoid rebuilding/transferring unchanged
arrays. Past viewports reuse context for up to 30 seconds. Overview and Diagnostics
request only their respective panels. Loading indicators occupy a stable position.

## Request paths and refresh policy

Intervals below start after the preceding response completes. Activation reads
immediately; hidden browser pages and inactive workspaces pause periodic requests.

| View | Generation / processing | Browser retention and refresh |
| --- | --- | --- |
| Run catalog and task queue | Current indexed database rows | Mounted state; normally 2 s; pagination retained until discard |
| Run Summary / Settings | Run panel producer | Session cache; normally 2 s |
| Task Result / Observables / Diagnostics | Section-specific current response; history fetched separately when declared | Session cache keyed by task, section and phase; normally 3 s; cursor updates merged by sample coordinate |
| Performance Overview / Diagnostics | Durable numeric reductions plus recorded task context | Session cache keyed by task, window, worker and view; 5 s, or 10 s for a campaign child |
| Performance Graphs | Bounded recent reports / compact bins; combined context and detail | Session cache and revision validation; 5 s / 10 s; 150 ms range debounce |
| Campaign Overview / Diagnostics | Incremental parent reduction; separate current fleet query | Session cache; 10 s; current fleet fields remain fresh |
| Campaign controls / child editor | Fresh definitions, eligibility and controller state | Mounted state only; 10 s and explicit awaited refresh after edits |
| Workers / node requests / instance health | Current leases, assignments and latest reports | Mounted state only; normally 3 s |
| Logs | Filtered, cursor-paginated log rows | Explicit refresh; revisiting preserves loaded older pages |
| Run search / templates | On-demand list/content requests | Search debounces 200 ms; template catalogs load on opening and update after edits |

Task panels use a POST because their request includes panel values/actions; these
requests are not coalesced. GET sharing is separate from response retention. Panel
preferences may be stored locally, but numerical results are never in localStorage.

## Upgrade and validation

Database model 14 follows model 13 and adds rebuildable campaign reductions.
Stop the old service and workers before migrating
and install matching backend, workers and dashboard. Before serving requests, the
model-13 startup conversion handles known legacy task histories once, preserves
checkpoint-time performance copies and Result time coordinates, then removes converted raw history.
Each publisher conversion is transactional and resumable after interruption. Unknown
non-null task references are retained rather than guessed. Empty legacy history
tables are truncated to reclaim space. No production database was changed during
development of this implementation.

The database regression covers two tasks, exact lifetime/recent measurements,
bounded storage, checkpoint atomicity/restore, stale generation rejection and Result
plot timestamps. Worker tests check retry accounting and distinguish run progress
from task performance counters. See [the measurements](task-performance-measurements.md)
for the new-only HTTP rerun and retained main comparison.

Current checks and reproduction commands are recorded in the
[branch validation report](validation/2026-12-06-branch-consolidation.md) and the
[dashboard benchmark guide](../benchmarks/dashboard/README.md).
