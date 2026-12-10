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
| Task performance | Additive bins (2 s for the last 300 s; at most 600 per role for all time) and fixed-size per-worker sums | Worker publication; recovery advances the report generation |
| Node management and controls | Latest reports, assignments, leases and task state | Current database state |

`dashboard_resources` is an expendable, versioned cache. The separate
`task_performance_*` and `campaign_performance_*` tables are authoritative; a
cache-version change must not discard them. The [resource contract](../src/server/resources/mod.rs)
rejects merging kinds such as configuration and scheduling. Performance adds
counters and divides the sums, never rounded displayed percentages. Scientific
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

The generation limits are database constraints, so they hold whatever the request mix.
The ignored `server::resources::retention_tests` cover the parts that are easy to break
from the server side: raster outputs keep no publication or plot history across
generations, the database rejects a publication transaction over its generation budget,
and export/rebin requests for a collected publication return 404 asking for a refresh.
Run them against a fresh test database:

```sh
GAMMABOARD_TEST_DATABASE_URL=postgresql://postgres@127.0.0.1:6217/gammaboard_db \
  cargo test --locked --lib server::resources::retention_tests -- --ignored
```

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
recovery generation. [Publication](../src/stores/performance.rs) turns the change
since the previous report of the same stream into one additive vector: busy-meter,
compute and I/O seconds, samples and their reporting seconds, payload traffic,
operation costs and the sampler's timing observations. One statement,
`record_task_performance`, adds that vector to three places:

- **Recent bins**: 2-second bins aligned to wall time, covering the task's last
  300 seconds (`task_performance_recent`).
- **All-time bins**: at most 600 per role (`task_performance_bins`). They start at
  2 seconds and double in width by merging exact pairs as the task runs.
- **Per-worker sums** (`task_performance_workers`): a lifetime total and a
  recent-weighted sum. At each report the recent-weighted sum decays by
  e^(−Δt / 60 s) before the new vector is added.

A reporting interval that spans several bins is shared among them by covered time.
Because every value is a sum, a selection is the sum of its bins. A displayed
number is a ratio of two sums, for example compute seconds / busy-meter seconds,
or bytes / reporting seconds. A selection edge inside a bin takes a uniform share
of that bin. Storage per task is bounded by the bin caps, whatever the number of
reports or workers; the per-worker rows have a fixed size.

The statement runs under a shared per-task lock. It checks the recovery generation,
the worker's lease and node identity, and the expected previous report (epoch,
generation and sequence). A mismatch returns the stored previous report, so the
worker retries with the right baseline. Duplicate and out-of-order reports are
ignored. A new epoch starts from its explicit counter baseline. Publications of one
task serialize briefly on its series row; different tasks do not contend. Brief
database failures retry the same report, and sampler operation measurements remain
pending until their publication succeeds.

The [reader](../src/server/resources/performance.rs) uses a repeatable-read
snapshot. A selection that starts within the task's last five minutes reads the
2-second bins; other selections read the all-time bins. Graph steps are those bins
clipped to the viewport. Panels read per-role sums and the per-worker rows, never
individual reports.

### Retention and interpretation

A regular run's Performance selector shares the Task queue's selected task. A
historical task displays its own counters and recorded worker resources, not the
currently running task's workers. Recent windows end at the selected task's last
report, so an inactive task retains meaningful 30-second and five-minute views.

Lifetime (`All`) sums are exact up to rounding; other selections are exact at the
disclosed bin width. A bin without a busy measurement is a gap, not zero, and
missing coverage is never replaced by invented measurements.

Per-worker tables show lifetime totals and recent-weighted values, independent of
the selected interval. In the recent-weighted values the last minute carries about
63% of the weight and the last three minutes about 95%. They change only when the
worker reports, so a stopped worker keeps its last values: read them together with
its report age. The dashboard explains this in the evaluator tables and in the
column help.

Result progression keeps sampler uptime on each scientific snapshot, independent of
performance bins. Allocated core-hours remain in the independent task CPU
accounting tables.

## Checkpoints and recovery

Telemetry describes what the workers did, so recovery does not roll it back.
Restore advances the task's performance generation, which rejects later reports
from the abandoned execution, and removes that generation's latest-report rows.
New intervals start from fresh baselines. Bins, per-worker sums and database
traffic remain. A checkpoint does not copy telemetry: it only reads the generation
under a shared row lock on the task, so a stale sampler cannot save one after
recovery has advanced the generation. Real allocated core-hours do not roll back.

## Campaigns

Campaign scalar Result aggregation and evaluation diagnostics use persisted
reductions in `campaign_resource_*`. The first request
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

Campaign Performance does not use those reductions. Each child task's series records
its campaign. When a child task completes or fails, its bins are added once to the
campaign's frozen series (`campaign_performance_*`). A later report of that child,
such as an evaluator's final flush, adds the same parts to both series. Reopening a
child, deleting it or moving it to another campaign subtracts it again. A campaign
view is the frozen series plus the series of children that have not finished, so
its cost grows with active children rather than with finished ones. Subtraction is
floating-point, so a reopened or deleted child can leave rounding residue.

Campaign counters (children, completed and failed children, samples and CPU time)
are aggregated in SQL on each request. Current worker assignments and freshness are
queried separately.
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

Database model 22 contains additive task and campaign telemetry, bounded
publications/history and rebuildable campaign reductions. Install matching backend, workers and dashboard; see
[compatibility](compatibility.md).

The database regression covers two tasks, exact lifetime and windowed sums, the
600-bin cap, recovery keeping telemetry, stale generation rejection and Result plot
timestamps. The campaign regression covers folding finished children, a late report
of a folded child, reopening and deleting children. Worker tests check retry accounting and distinguish run progress
from task performance counters.

Measured numbers are in [the baseline](baseline.md); reproduction commands are in the
[dashboard benchmark guide](../benchmarks/dashboard/README.md).

## Database payload traffic

Performance Overview and graphs expose **encoded database payload estimates** for
evaluators and sampler/aggregators. They are not SSH/TCP byte measurements. Overview
keeps the two roles separate, shows individual workers where available, and lets
the user select workers and a payload category. For a hybrid estimate, explicitly
select remote workers; names do not determine placement. Do not automatically add
both roles: include only the database legs crossing the network boundary of interest.
If both roles are remote from the database, both legs are real transfers. Campaign
Overview sums child accounting by role from the campaign's frozen and active child
series; inspect a child for individual workers.

| Category | Counted payloads |
| --- | --- |
| Inputs | Encoded generated batches written by samplers and received by evaluators |
| Results / feedback | Compressed accumulator results and encoded feedback |
| Definitions / configuration | Transmitted observable definitions, run/task configuration and task TOML |
| Publications / checkpoints | Scientific publications, checkpoint/stage payloads and their retrieval |
| Telemetry / monitoring | The worker's own performance reports, their additive contributions and the server's reply |

Binary measurements reuse the input `payload_bytes` calculation and existing result
buffers. JSON is measured in SQLx's existing encode/decode buffers, excluding its
JSONB version byte. Measurement never serializes scientific objects a second time.
Definition cache hits and server-side publication reuse add no payload bytes; actual
repeat reads and retries do. An outgoing payload is counted when its operation is
issued, so failed or cancelled operations can overestimate delivered bytes.
Operation counts cover the instrumented queue, configuration, publication and
report-publication SQL statements, including empty polls and retries, plus COPY.
They are not row counts or network-round-trip counts. Transaction framing,
connection setup, heartbeats, leases and unrelated management statements are not
included. A report's own publication appears in the next report.

Counters belong to a worker assignment, with separate task totals shared only by
its own asynchronous store clones. Each report adds the meter's change since the
previous report of the same meter epoch, spread uniformly over that interval; a new
epoch starts from zero. Resource usage survives scientific checkpoint rollback.
Counters not reported before abrupt worker loss cannot be recovered. Usage is part
of the same additive vectors as the other performance metrics, so there is no
separate ledger, per-transfer row or publication slot, and requesting metrics does
not append history.

`All` role rows divide the selected interval's bytes by its wall time, not by
summed worker time. Bytes/sample uses that role's processed samples in the same
interval, including work reported before a rollback; zero samples give no ratio.
Worker rows show lifetime totals and recent-weighted rates (bytes, operations,
samples and covered seconds all decay with τ = 60 s), so they ignore the selected
interval. Choosing workers adds their own rates. Lifetime totals include transfers
beyond a restored scientific checkpoint.

The estimate excludes SQL/row/protocol framing, lease and control polling, SSH/TLS
overhead, TCP retransmissions, local subprocess pipes, dashboard HTTP, and external
artifact or state-file transfers. Small-batch workloads can have substantial
additional communication overhead. Database-operation counts help reveal that cost
even when the scientific payload is small. No OS/socket instrumentation is involved.

Measured against a byte-counting PostgreSQL proxy (16 synthetic evaluators and
one sampler, 20-sample batches, about 430 samples/s), the evaluator connections
carried 110 KiB/s up and 58 KiB/s down while the five categories reported 86 and
45 KiB/s. Each category agrees with the wire bytes of its own statements to within
5%; the remainder is protocol framing, leases and control polling, a share that
shrinks with larger batches. Performance reports are 20 KiB/s of that upload: about
3 KB per report, with a reply of about 120 bytes.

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
