# Incremental campaign resources — 6 December 2026

Comparison against the immediately preceding commit, `11d4b2a2ef36dc7a2ce2dbcdb1def3c2bc9c0698`.
Measured before the campaign implementation was committed. The retained evidence
identifies the exact source and binary hashes; the [resource guide](dashboard-resources.md)
is the current architecture reference.

**Repeated work now follows changed children much more closely.** At 1,000 total
children with two active, changed-data controller ticks are **22.5× faster**,
Overview is **14.5× faster**, and Diagnostics is **7.7× faster**. With eight active,
the corresponding gains are **22.5×**, **9.2×**, **5.2×**. All 105 saved numerical/panel
comparisons match, allowing normal floating-point summation differences.

The tradeoff is a slower first cache build and additional publication bookkeeping.
The full child table and scheduling metadata still scale with total children.

## What changed

Previously, campaign requests revisited every child even when almost all children
were inactive. The controller also reconstructed the scientific combination from
all child accumulators on every tick.

The backend now persists each child's contribution and intermediate combinations.
A refresh replaces contributions only for children with new data or a relevant
edit. Unchanged inactive children require no accumulator loading or decoding.
The same rule applies to an active child that has not published anything new.

| Resource | Stored parent contribution | Refresh trigger |
| --- | --- | --- |
| Result / Observables | Independent component estimates and compatible histograms | Scientific publication, publishing-task change, coefficient/measurement edit, membership change |
| Evaluation diagnostics | Compatible-group totals, timing statistics, bounded extreme points | Accumulator/stage publication, task/configuration/membership change |
| Performance Overview | Lifetime totals, CPU/sample accounting, exact recent interval integrals | Worker report, task state, CPU accounting, membership or checkpoint recovery |

The contributions form a sixteen-way replacement tree. Replacing or deleting a
child recomputes its ancestor path instead of resumming the entire campaign.
This also handles checkpoint rollback and noninvertible statistics such as maxima.
A coefficient-only edit invalidates only the affected scientific contributions;
performance accounting is independent of coefficients.

Workers continue publishing their own task-bound performance records. Database
triggers mark independent publisher revisions; workers do not update a shared
campaign total. The next reader combines those revisions. A consistent database
snapshot prevents mixing old and new contributions. Acknowledgement happens after
cache commit and removes only the consumed revisions, so concurrent publications
remain pending. A crash in that gap causes an idempotent replay. Scientific publication uses a
content/provenance hash, so a telemetry-only refresh does not create a duplicate
result snapshot.

Performance's 30-second and 300-second views use a common end at the campaign's
latest recorded report. Recently stopped children continue contributing until their
work ages out of that recorded interval. The parent stores additive interval
integrals, not rounded percentages. Full task graph bins remain in their existing
task tables; custom historical ranges read them on demand. Copying those bins into
Overview's mirror was tested and removed because it made cold loads unnecessarily
expensive. Graphs and worker diagnostics still use the selected child/task.

Overview and aggregate Diagnostics no longer include the complete child catalog.
Selectors and editing controls request it separately. Browser polling, refresh
intervals and cached-display behavior are unchanged.

## What still scales with total children

- The first build of each persisted resource visits every existing child. Backend
  restarts reuse these resources; calculation-version changes rebuild them.
- The controller still reads per-child scheduling and provenance metadata.
  Provenance is projected from cached JSONB contributions, so PostgreSQL may also
  decompress those payloads. Larger histograms can increase this residual cost.
  The benchmark uses modest histograms, not a full production NLO observable set.
- The Result Sub-runs table, child selectors, and scientific coverage lists contain
  every child. Rendering or transferring those lists necessarily grows with them.
- Compatibility groups and distinct observable layouts can grow with campaign
  diversity. Recent interval storage grows with recent reporting activity.

The improvement concerns repeated numerical reduction and loading inactive
accumulators. It does not make every campaign operation independent of campaign size.

## Measurements

### Reload after active children publish

Milliseconds, **previous commit → current**, median of three distinct updates.
Overview here is the 30-second view and pays the cost of refreshing the mirror.

| Total / active children | Controller tick | Performance Overview | Evaluation Diagnostics |
| --- | ---: | ---: | ---: |
| 10 / 2 | 56.7 → 56.3 | 10.4 → 9.1 | 10.8 → 14.0 |
| 100 / 2 | 394.4 → 65.6 | 20.9 → 11.0 | 27.4 → 26.7 |
| 1,000 / 2 | 3962.3 → 176.2 | 163.7 → 11.3 | 201.1 → 26.2 |
| 100 / 8 | 371.0 → 105.3 | 24.8 → 17.9 | 32.1 → 32.1 |
| 1,000 / 8 | 4263.9 → 189.9 | 162.8 → 17.6 | 182.2 → 35.1 |

Each Diagnostics and Overview refresh processed exactly **two or eight changed
children**, respectively. All unchanged reloads reported **zero** refreshed
children. At two active children, increasing the total from 100 to 1,000 changes
Overview from 11.0 to 11.3 ms and Diagnostics from 26.7 to 26.2 ms.
Controller time still grows because scheduling and publication provenance retain
the full child list.

Small campaigns do not uniformly improve: at ten children the controller is
roughly unchanged and Diagnostics is a few milliseconds slower. Cache bookkeeping
has a fixed cost.

### Reload with unchanged data

Milliseconds, **previous commit → current**, median of three requests.

| Total / active children | Controller tick | Performance Overview | Evaluation Diagnostics |
| --- | ---: | ---: | ---: |
| 10 / 2 | 83.0 → 17.5 | 13.6 → 4.3 | 12.7 → 1.7 |
| 100 / 2 | 633.1 → 23.7 | 28.0 → 3.7 | 26.1 → 2.8 |
| 1,000 / 2 | 4329.0 → 116.0 | 153.9 → 3.8 | 174.7 → 2.9 |
| 100 / 8 | 401.5 → 24.8 | 25.6 → 4.0 | 21.2 → 2.8 |
| 1,000 / 8 | 3497.3 → 103.1 | 207.4 → 3.6 | 196.3 → 2.7 |

After the 30-second request refreshes the mirror, the 300-second and `All` views
reuse it. At 1,000 children / two active, their changed-phase medians are **3.0 ms**, **2.6 ms** respectively.

### First persisted-cache build

Milliseconds, **previous commit → current**, one cold observation. These figures
include writing the new contributions and ancestor nodes.

| Total / active children | Controller tick | Performance Overview | Evaluation Diagnostics |
| --- | ---: | ---: | ---: |
| 10 / 2 | 137.7 → 141.8 | 126.7 → 76.4 | 33.0 → 67.3 |
| 100 / 2 | 463.2 → 598.6 | 30.2 → 93.8 | 125.8 → 355.5 |
| 1,000 / 2 | 3905.6 → 6263.5 | 203.8 → 964.7 | 1346.4 → 3562.0 |
| 100 / 8 | 579.7 → 609.0 | 33.0 → 95.8 | 124.6 → 376.0 |
| 1,000 / 8 | 6449.5 → 6240.7 | 225.0 → 826.5 | 1469.9 → 3398.6 |

**Cold builds are the principal regression.** At 1,000 children / two active,
Overview takes 203.8 → 964.7 ms and Diagnostics 1346.4 → 3562.0 ms.
The cache survives process restarts, so these costs recur on initial construction
or a cache-version rebuild, rather than every visit. Initial service/query warmup
and shared host variation affect these single observations.

### Responses and remaining work

For 1,000 children / two active, Overview shrinks from **1,029,091 to 3,883 bytes**.
For 1,000 children / two active, Diagnostics shrinks from **1,058,788 to 28,658 bytes**.
These views no longer transfer child definitions and controller state.

| Other HTTP responses, 1,000 / 2 | Previous → current (ms) | Current response (KiB) |
| --- | ---: | ---: |
| Result and Sub-runs table | 78.1 → 76.9 | 276.8 |
| Observables | 73.0 → 66.7 | 76.4 |
| Child catalog | 82.5 → 78.4 | 997.4 |

These paths retain their lists and did not show a consistent improvement. The
expensive scientific combination happens in the controller before these requests.
Across all five fixtures, the parent caches and indexes occupy about **27 MiB**
after the trials, including database page overhead and dead tuples. Storage includes
2,210 child contributions per resource and their intermediate nodes; no full-history
graph bins are copied into these caches.

The serial performance-publication replay processed 44 reports per changed trial.
Its median was **132 → 129 ms**, a difference of
**-0.06 ms per report**. End-to-end publication, including
scientific writes and process startup, was **324 → 281 ms**. This short test
does **not** establish concurrent worker write throughput and did not resolve a
clear publication penalty. The triggers still perform additional writes.

## Method and limits

Five matched synthetic campaigns contain **10/2, 100/2, 1,000/2, 100/8 and 1,000/8**
total/active children. Each child has a publishing sample task, an evaluator
publisher and a sampler publisher. The native unit evaluator produces four
32-bin histograms with identical titles and distinct names. Coefficients include
both positive and negative contributions.

Inactive children retain their last valid scientific and performance state. Their
reports end an hour before the active children. Initial worker streams have a
baseline and one report spanning 400 seconds. Each changed-data trial adds a new
scientific result and a four-second performance interval to every active child;
inactive sources remain unchanged. Scientific sample counts progress through
32, 64, 96 and 128 samples. This is a controlled request/controller benchmark,
not an integration throughput or realistic two-second-report-density benchmark.

Both versions use release binaries, PostgreSQL 17.9, four Tokio threads, private
local databases and the same fixture/timestamps. No evaluators, sampler jobs or
production workers run for these fixtures. The old revision is built from an exact
source archive, with only the identical controller timing harness added. Current
fixtures are regenerated from the same manifest after the cold-load adjustment.

“Cold” means the campaign reduction cache has never been built, not a cold OS or
PostgreSQL page cache. It is measured once. Unchanged and changed reloads each use
three repetitions; the tables report medians. Each changed repetition publishes
new data first. Controller timing excludes executable startup and the harness's
initial task load. HTTP timing includes response transfer. Requests are ordered
controller, Overview 30s/300s/All, Diagnostics, Result, Observables, and child catalog;
therefore 300s/All reuse the mirror already refreshed by the 30s request.

The host is shared. No own builds/tests overlap the measurement runs. Small
millisecond differences should not be treated as precise universal speedups.
Publication timing is reported separately because the new invalidation triggers
add work to the write path.

Compact evidence is checked in under
[`docs/benchmarks/2026-12-06/campaign-resources`](benchmarks/2026-12-06/campaign-resources/README.md).
The [dashboard reproduction guide](../benchmarks/dashboard/README.md) covers fresh
fixtures, baseline builds, API startup, measurements and comparison. Larger local
artifacts and rejected prototypes remain under `artifacts/benchmarks/campaign-scaling-20261206/`.

## Validation and implementation references

All 105 saved response comparisons match numerically. Changed-source counts were
checked in every measured Overview/Diagnostics response. A backend restart reused
the persisted cache, and telemetry-only invalidation left the scientific snapshot
count unchanged. The [current CI record](validation/2026-12-06-branch-consolidation.md)
lists correctness, recovery, migration and frontend checks separately from timings.

- [Migration and invalidation triggers](../migrations/202612060001_campaign_resources.sql).
- [Reduction tree and publication acknowledgement](../src/stores/campaign_resources/mod.rs).
- [Scientific contribution selection](../src/stores/campaign_resources/source.rs),
  [result combination](../src/stores/campaign_resources/results.rs), and
  [controller integration](../src/runners/integration_campaign.rs).
- [Performance mirror](../src/stores/campaign_resources/performance.rs),
  [recent interval integrals](../src/stores/campaign_resources/recent.rs), and
  [historical request path](../src/server/resources/performance.rs).
- [Diagnostic reduction](../src/stores/campaign_resources/diagnostics.rs).
- [Fixture generator](../benchmarks/campaign_fixture.rs),
  [HTTP/publication harness](../benchmarks/campaign_scaling.py), and
  [controller timer](../benchmarks/campaign_tick.rs).

Database model 14 is required. The migration preserves existing results and
performance data and builds campaign caches lazily. The live deployment and its
database were not changed during this work.
