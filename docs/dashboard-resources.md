# Dashboard resources and performance loading

Dashboard resources have a scope (task, run, or campaign children) and a kind
(estimates, observables, diagnostics, performance, or configuration). The backend
combines numerical inputs before rendering panels. Current node management is
separate from a task's recorded performance.

## Storage and validity

| Resource | Retained data | Refresh/invalidation |
| --- | --- | --- |
| Estimates and observables | Latest and committed-checkpoint publications; one additional campaign source reference per child task | Publication, child membership and coefficients |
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

## Result publication lifetime

Full scientific publications are immutable but bounded by references. Each task
retains its latest result and its most recent committed checkpoint. Identical
payloads share a publication, including final result/stage/checkpoint states.
A campaign child can additionally retain the exact old result represented in the
parent's inactive-child aggregate. This third slot references child-owned data;
the parent stores only source IDs, coefficients and its combined result.

Publication and reference changes are transactional. The parent subtracts its
exact old source, adds the new contribution, and moves the reference before the
old source can be collected. Failed checkpoint transactions retain the previous
recovery boundary. A resumed task's handoff record follows its committed
checkpoint; it is eligible for stage handoff only when no work remains pending.
Only the latest handoff record per task is retained.

`task_plot_history` uses the same two-second base and power-of-two time coarsening
as performance `All`: at most 600 occupied time buckets plus the first point.
Each bucket retains its latest actual cumulative estimate, never an average of
means or errors. Sampling plots do not retain an additional precise 300-second
tail; that tail belongs to task performance. Compaction changes the history cursor revision so browsers replace
obsolete points too. Checkpoint history shares the live rows until the first new
publication; then `task_plot_checkpoints` holds a bounded row-wise copy. Recovery
restores that copy exactly. Final checkpointing shares live history again.
Raster grids and custom output arrays never enter sampling progression history. Current/output references,
checkpoint references and campaign source references are the retention roots;
browser caches and old exports are not. Readers use consistent database snapshots
so collection cannot invalidate a request already reading its data. Requests with
already expired source IDs must refresh their view.

An active parent retains one inactive-child aggregate and at most one complete
derived observable publication. A completed parent releases its inactive baseline
and source pins, keeping only the complete observable publication. Later child
changes rebuild the closed campaign's baseline on demand. Superseded full publications and histogram rows are
collected in the transaction that moves their last reference. Deferred database
constraints enforce at most two scientific generations per standalone task/result
type, three per campaign child, and one complete derived generation. These limits
apply to the whole observable bundle, not separately to each histogram. Task/run deletion
also removes owned publications. See [publication retention](../src/stores/publications.rs)
and [campaign source replacement](../src/stores/campaign_resources/observables.rs).

Dashboard prebuilts have a unique `(task_id, kind)` key: one current response per
result type. Different observable selections or rendering options replace that
response. Composite unsectioned requests, empty unsupported sections, exports and
rebin requests do not create additional cache slots. Switching back to another
view can require reformatting, while the underlying scientific result is reused.

The ignored `server::resources::retention_tests` test exercises the real HTTP
router with native unit-evaluator publications, repeated/conditional requests,
changed inputs, completed tasks, lagging/active campaign children, all task-output
phases, performance ranges/worker selections, exports and rebinning. It crosses
multiple coarsening thresholds, restores checkpoint history, and deliberately
bypasses collection to verify the database rejects an over-budget transaction.
Run it alone against a fresh test database:

```sh
GAMMABOARD_TEST_DATABASE_URL=postgresql://postgres@127.0.0.1:6217/gammaboard_db \
  cargo test --locked --lib server::resources::retention_tests -- --ignored --test-threads=1
```

It writes `target/retention-audit.json` (override with `GAMMABOARD_RETENTION_REPORT`).
Timestamps are controlled for the retention soak; recorded HTTP timings are local
measurements on small synthetic histograms, not production performance forecasts.

The 2026-12-08 run completed 6,441 HTTP requests: 6,439 successful responses and
two expected refresh-required responses for expired export/rebin sources. It
published 2,433 successive evaluator results for the primary task, including
concurrent reads/writes, with no unexpected request errors.

| Check | Observed retention |
| --- | --- |
| Standalone scientific results | At most 2 generations; 1 after the final checkpoint |
| Child whose parent has not refreshed | 3 generations; 2 after final checkpoint; 1 after parent refresh |
| Dashboard prebuilts | 1 per task/section despite 20 observable/limit variants |
| Sampling history | Maximum 601 points; 302 at each of the 600/1,200/2,400-publication milestones |
| Performance at two-second cadence | 152 recent reports per worker; compact history remained below 600 bins |
| Completed campaign | No inactive baseline, 1 complete observable publication |

The test also verified exact checkpoint-history restoration, 12 browser-history
reset responses after compaction, and rejection of an over-budget publication
transaction. These are API/storage checks, not browser rendering or a live scheduler
performance benchmark.
The associated validation passed 512 library tests, 12 ignored database tests,
three additional repetitions of the campaign publication/read race, and the
checkpoint recovery E2E with seed 17. Formatting and all-target/all-feature Clippy
checks passed. The private test database was removed; the live deployment was not
changed.

The generation limits do not mean two database rows for every subsystem:

- A bundle is split into histogram rows; these share one publication ID and are
  not separate result types. Bounded history bins similarly represent one series.
- Active campaigns need an inactive baseline and a complete live sum. Scalar and
  max/top-k diagnostic reducers keep bounded per-child/tree summaries; maxima
  cannot be updated by subtracting a lost winner without retaining alternatives.
- Uncheckpointed evaluator batches and in-flight work remain until recovery no
  longer needs replay. Their lifetime is separate from published aggregates.
- Full-vector data, scan results and fixed raster grids have an intrinsic size;
  limiting their versions does not discard the samples/points requested by the
  task. User exports, backups and sampler-owned files have separate lifecycles.
- PostgreSQL retains old physical row versions for in-flight readers until vacuum
  can reclaim them. Slot limits constrain committed live publications, not the
  database file's allocated size at each instant.

Expired source IDs produce a refresh-required response instead of pinning more
history for exports. Failed/paused tasks keep a distinct checkpoint when it is
older than latest; terminal status alone does not prove those states are equal.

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
Completed tasks release the telemetry recovery copy; their task-bound totals,
recent reports and compact history remain available for browsing.

## Campaigns

Campaign scalar Result aggregation, evaluation diagnostics and Performance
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

Observable bundles use the separate inactive baseline described above: one
FeynKit `IndependentEstimateAccumulator` per histogram name, so a child without
a histogram leaves that sum partial rather than unknown. Each changed child moves
in one transaction across those accumulators. A new inactive child is added, one
that became active or left is removed exactly, and a changed source or
coefficient is replaced in a single step. Every accumulator preflights its part
with `prepare_update` before any commits, so a refused update changes nothing.
Incompatible layouts, missing old sources and refused updates require
rebuilding. The reducer also rebuilds after 256 contribution changes (a
replacement counts as two) or when its arithmetic roundoff budget is exceeded.
Warm requests still inspect small metadata for all children, but avoid loading
the unchanged inactive histogram payloads. This is a bound on expensive source
retrieval and combination, not a claim of strictly active-child-only request work.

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
scheduled after the previous request completes. Custom graph range changes debounce for
150 ms; activation and preset buttons fetch immediately. Searchable dropdowns preserve highlight, input and scroll while polling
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

Successful response hints are authoritative; frontend defaults cannot override them.
Failures retry after at least five seconds (or the normal cadence if longer), doubling
to a 60-second cap. Success restores the normal cadence. Manual actions and tab
activation bypass the pending timer. Saved task panel selections enter the first
request, avoiding a second request solely to restore a selection.

Unchanged or completed measurements remain valid while displayed. Staleness of
worker reports is described by backend coverage/age fields, not elapsed time since
a numerical panel last changed. Failed requests still warn while retaining data.

Graph requests use revision validators to avoid rebuilding/transferring unchanged
arrays. Past viewports reuse context for up to 30 seconds. Overview and Diagnostics
request only their respective panels. Loading indicators occupy a stable position.

## Request paths and refresh policy

Intervals below start after the preceding response completes. Activation reads
immediately; hidden browser pages and inactive workspaces pause periodic requests.

| View | Generation / processing | Browser retention and refresh |
| --- | --- | --- |
| Run catalog and task queue | Current indexed database rows | 5 s; pagination retained until discard |
| Run Summary / live queue measurements | Lightweight run panels; no engine configuration resolution | 5 s |
| Run Settings | Effective engine configuration | On activation, task transitions and edits; no periodic request |
| Task Result / task summary | Current numerical response | 10 s, regular and campaign |
| Task Observables | Selected histogram from the authoritative bundle | 30 s, regular and campaign |
| Task Diagnostics | Numerical diagnostics / campaign reduction | 10 s regular; 30 s combined campaign |
| Sampling progression | Separate compact history cursor | 10 s regular; 30 s campaign |
| Performance Overview / Diagnostics / Graphs | Recorded task summaries and bounded graph data | **2 s**, including campaign overview and selected child views |
| Campaign configuration | Scheduling and queue tuning definitions | On activation, edits and a changed definition revision |
| Campaign activity / child editor | Status, eligibility, assignments and reservations | 10 s; separate from full configuration |
| Workers / instance health | Current leases, assignments and latest reports | 5 s; node-request controls retain their own refresh cycle |
| Logs | Filtered, cursor-paginated log rows | Explicit refresh; revisiting preserves loaded older pages |
| Run search / templates | On-demand list/content requests | Search debounces 200 ms; template catalogs load on opening and update after edits |

Task panels use a POST because their request includes panel values/actions. Identical
read-only POSTs share in-flight work; action POSTs are never coalesced. Panel
preferences may be stored locally, but numerical results are never in localStorage.


## Sampling convergence plots

Regular and campaign Result views expose component means/errors, RSD and normalized
training ESS. Campaign statistics are compact fields in the existing scalar
reduction: only changed child sources are read. Controller result publications
append the small projection to the same bounded history as regular tasks; they do
not retain child histogram copies or another series of full scientific publications.

For campaign coefficients c_i and child estimates I_i with standard errors e_i,
the displayed mean is sum(c_i I_i), variance is sum(c_i² e_i²), and RSD is
sqrt(sum N_i) × combined error / |combined mean|. Campaign training ESS is
sum(N_i ESS_i) / sum N_i. Each child retains its stratum-aware training ESS; campaign
coefficients do not alter the sampler's own efficiency. Only children with usable
statistics contribute, so partial coverage and changing child populations affect
the interpretation. The Result disclosure states this explicitly.

RSD and ESS bands are first-order, one-standard-error delta-method estimates,
including covariance terms. RSD uses signed third/fourth moments. Mixed-sign ESS
also needs E|X|³; fourth-order scalar accumulators now record this additional sum.
Second-order accumulators and stratified conditional summaries without higher moments show curves without those bands. Pooled fourth
moments are not substituted for missing conditional moments. Zero means and
insufficient coverage remain unavailable, not artificially precise.

Independent-child propagation includes coefficient powers through fourth order
for RSD uncertainty and squared sample-count weights for ESS uncertainty. Campaign
history is recorded at controller publications; reads do not fabricate
points for snapshots without statistics. Component matching uses names rather than
assuming array order.

The convergence/refresh change was checked with 517 library tests (including the
additional moment transport test), 13 database tests, 422 frontend tests, Clippy,
the frontend production build and a base-feature build check. The 6,441-request
retention audit also checks all three campaign curves and their available bands;
repeated reads do not append parent history. Checkpoint recovery passed with seed
17. Validation used an isolated database; it did not deploy the changes.

## Deployment and validation

Database model 20 contains task telemetry, bounded publications/history and
rebuildable campaign reductions. Install matching backend, workers and dashboard; see
[compatibility](compatibility.md).

The database regression covers two tasks, exact lifetime/recent measurements,
bounded storage, checkpoint atomicity/restore, stale generation rejection and Result
plot timestamps. Worker tests check retry accounting and distinguish run progress
from task performance counters. See [the measurements](task-performance-measurements.md)
for the new-only HTTP rerun and retained main comparison.

Current checks and reproduction commands are recorded in the
[branch validation report](validation/2026-12-06-branch-consolidation.md) and the
[dashboard benchmark guide](../benchmarks/dashboard/README.md).

## Database payload traffic

Performance Overview and graphs expose **encoded database payload estimates** for
evaluators and sampler/aggregators. They are not SSH/TCP byte measurements. Overview
keeps the two roles separate, shows individual workers where available, and lets
the user select workers and a payload category. For a hybrid estimate, explicitly
select remote workers; names do not determine placement. Do not automatically add
both roles: include only the database legs crossing the network boundary of interest.
If both roles are remote from the database, both legs are real transfers. Campaign
Overview sums child accounting by role through the
existing campaign performance reduction; inspect a child for individual workers.

| Category | Counted payloads |
| --- | --- |
| Inputs | Encoded generated batches written by samplers and received by evaluators |
| Results / feedback | Compressed accumulator results and encoded feedback |
| Definitions / configuration | Transmitted observable definitions, run/task configuration and task TOML |
| Publications / checkpoints | Scientific publications, checkpoint/stage payloads and their retrieval |

Binary measurements reuse the input `payload_bytes` calculation and existing result
buffers. JSON is measured in SQLx's existing encode/decode buffers, excluding its
JSONB version byte. Measurement never serializes scientific objects a second time.
Definition cache hits and server-side publication reuse add no payload bytes; actual
repeat reads and retries do. An outgoing payload is counted when its operation is
issued, so failed or cancelled operations can overestimate delivered bytes.
Operation counts cover the instrumented queue, configuration and publication SQL
statements, including empty polls and retries, plus COPY. They are not row counts
or network-round-trip counts. Transaction framing, connection setup, heartbeats,
performance-report storage and unrelated management statements are not included.

Counters belong to a worker assignment, with separate task totals shared only by
its own asynchronous store clones. Performance publication deduplicates report
sequences; traffic additionally retains its assignment-epoch high-water mark.
Resource usage survives scientific checkpoint rollback. Counters not reported
before abrupt worker loss cannot be recovered. The denominator of bytes/sample
is that role's processed samples in the selected interval, including work reported
before rollback; zero samples give no ratio. Lifetime totals remain visible when a
worker has no recent activity. Rates use recorded wall time, not summed worker time.
`All` traffic uses the resource ledger’s full time span. The 30s/300s windows end at
the last recorded resource report; custom selections use the chosen recorded interval.
Rates interpolate cumulative counters between reports. Lifetime totals include
transfers beyond a restored scientific checkpoint.

The ledger lives in the existing task-performance worker row, compressed to avoid
rewriting a large JSON histogram at each report. It retains at most 600 recent
intervals and approximately 600 coarsened full-task bins; unusually frequent forced
reports coalesce the oldest recent intervals. Checkpoints omit this independent
ledger; recovery preserves the live copy. No per-transfer rows or new publication
slots are created. Requesting metrics does not append history.

The estimate excludes SQL/row/protocol framing, SSH/TLS overhead, TCP
retransmissions, local subprocess pipes, dashboard HTTP, and external artifact or
state-file transfers. Small-batch workloads can have substantial additional
communication overhead. Database-operation counts help reveal that cost even when
the scientific payload is small. No OS/socket instrumentation is involved.

Focused regression commands (use an isolated database initialized with the current
schema, never a deployment database):

```bash
cargo test --lib traffic
cargo test --lib stores::traffic_tests -- --ignored
cargo build --workspace --bins
GAMMABOARD_TEST_PROFILE=dev cargo test --test full_stack_cli database_payload_traffic_small_training_run -- --ignored
npm --prefix dashboard test -- --run src/components/panels/databaseTraffic.test.js
```

The database tests require `GAMMABOARD_TEST_DATABASE_URL`; the end-to-end harness
also needs CREATE DATABASE privilege and matching workspace service/client builds.
