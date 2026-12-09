# Campaign observable pipeline revision and dashboard cache audit

Implementation follow-up: [observable upgrade and request pipeline](observables-upgrade.md).
The findings and proposals below describe the frozen pre-upgrade comparison unless
explicitly dated otherwise; the follow-up records implemented changes and new checks.

Updated 2026-12-07 against `gammaloop-hepkit-observables`, based on `530278c2` with retained observable receivers and GammaLoop/FeynKit `9e4021da`. **Current behavior** below is source-verified; **measurements** are from the frozen evaluator/result-pipeline suite; **proposals** are not implemented by this documentation task. Approximate source locations refer to this working tree.

Related handoff: [observable-crate requirements](observables-crate-requirements.md). The [receiver followup](hepkit-observables-followup.md) describes the already implemented integration changes; the [full report][report] contains the measurements and raw-data links.

## Implemented follow-up (e12e44ee)

The [implementation account](observables-upgrade.md) supersedes the historical
source audit below. The [focused comparison](2026-12-07/observables/upgrade/report.md)
compares the retained-receiver implementation with the new API and request pipeline,
using frozen release binaries and private databases. It does not rerun the Python
process-sampler performance suite.

The parent now stores one logical inactive-child aggregate, small exact source pins
and one complete derived publication. Active contributions enter a temporary clone
sequentially. Source histograms remain authoritative child publications; the parent
has no per-child histogram copies or observable reduction tree. Independent-estimate
statistics retain covariance and availability. Maxima/top-k diagnostics keep their
separate candidate reduction.

The measurements support reusing the baseline for active-child refreshes and using
stable validators for unchanged requests. They also expose the limitation: cold
generation still visits every child. It now occurs in the Observables request, so
the first HTTP wait can increase even when total controller-plus-request work is
similar. The report therefore includes both timings. The last large-fixture trial
hit the 180-second cold-request timeout; its evidence is retained, with only that
trial repeated at a 600-second harness timeout. This is a latency failure, not a
successful timing to omit silently.

Final medians across three completed trials per arm/fixture, previous retained
receivers → upgraded pipeline:

| Boundary | Previous → upgraded |
| --- | ---: |
| Large regular Observables, first request | 1,050 → 31 ms |
| Large regular Observables, unchanged | 721 → 6.17 ms |
| Large campaign 10/4, unchanged Observables | 530 → 7.22 ms |
| Large campaign 10/4, changed controller + Result + Observables | 22.0 → 8.99 s |
| NLO campaign 10/4, same changed work | 512 → 306 ms |
| NLO campaign 50/4, same changed work | 654 → 316 ms |

The upgraded large 50/4 case takes 7.47 s for changed work; its previous writer
fails before producing a timing. Upgraded cold Observables medians are 132 s
(50/0) and 141 s (50/4). This supports activity-proportional *refresh* work, not a
claim that first load is solved. All 1,260 successful requests were checked by the
harness, all 14 attempt cleanup receipts pass, and the ten executable hashes match.

Remaining costs and scope:

- **Publication:** borrowed receiver serialization removes intermediate owned
  histogram arrays, but still constructs the owned JSON values required by async
  storage. Bounded histogram writes remove the previous 50-child JSONB bulk-array
  failure. No end-to-end publication gain is inferred from the snapshot microbenchmarks.
- **Reduction/source retrieval:** decoding active sources, restoring/cloning the
  inactive aggregate, normalization and writing a complete derived publication
  remain. Their individual shares have not been isolated. Cold discovery remains
  proportional to all contributors; provenance checks still scale with membership.
- **Formatting/transport:** scalar Result reads omit histogram arrays; Observables
  sends a catalog and selected histogram. Unchanged requests return small validator
  responses and preserve browser panel objects. Export resolves the full source
  explicitly; this is less interactive data, not loss of scientific export data.
- **Restart:** the measured restart retains unchanged, fully inactive campaign data
  after the transition phase. Campaign Result and all Observables validate unchanged.
  Regular Result receives a new task revision because the harness repeats its
  completed-state UPDATE before restarting; its full response does not demonstrate
  a cache loss on process restart. Active publication across restart is not timed here.
- **Browser/network:** HTTP byte counts and local latency are measured. Browser
  parsing/rendering, remote RTT and contended bandwidth are not. Worker delta bytes
  are unchanged in these controls, so the native evaluation gain is not evidence
  of improved small-training-batch network throughput. Smaller dashboard responses
  reduce bytes on that separate connection; they do not change worker packet counts.

Recovery data, durable performance summaries, rebuildable campaign publications and
disposable response/browser caches retain separate ownership and deletion rules.
An empty catalog caused by incompatible child definitions keeps its explanation
visible; this final display correction is tested separately from the compatible
benchmark cases.

## Historical conclusions (9e4021da)

- Regular/child tasks retain scientific observable statistics, including second moments. The campaign result cache instead stores derived independent estimates in a persistent reduction tree, duplicating histogram contributions at leaves and intermediate nodes.
- The proposed campaign path should retain one inactive-child aggregate, then sequentially add active children into a temporary complete result. Small child/source metadata remains necessary; full per-child histogram copies under the parent are not.
- Persistent scientific data, derived numerical caches, rendered response reuse, browser caching, and request deduplication are different mechanisms. They currently have uneven coverage across dashboard resources.
- Task Result/Observables responses are rebuilt on requests even when their scientific input is unchanged. Performance graphs have an explicit unchanged-revision path. Campaign reductions persist numerical work, but their HTTP responses are still formatted on requests.
- The existing `dashboard_resources` table is not used by current Rust source. Its presence does not mean all request types have persistent response caching.

## Measurements and what they establish

Baseline: main `7cfb6187` / GammaLoop `00d7f4c9`. Migration: the revision and patch above. Both use release builds, identical deterministic inputs and sample budgets, and paired CPU assignments on a shared host. NLO uses **one graph, GL02**, four channels and 19 observables. The large synthetic fixture has **64 histograms × 1,024 bins**. These are local measurements; repeated streams test throughput, not convergence or representative network compression for every integrand.

All six suite stages finished, including 120 primary and 33 followup complete-task pairs. Final verification passed 752 supplementary cross-path/accounting/cleanup checks and 468 frozen-file hash checks. Eleven trials have excluded role CPU counters. Completion includes recorded validation exclusions and capacity failures; it is not an all-cases-passed claim. The benchmark instances are stopped and the baseline checkout is clean.

Reproduction and evidence:

- [Full report][report], [evaluator detail][evaluator], [paired comparisons][comparisons] and [readout request counters][requests].
- [Harness instructions][harness], [frozen manifest][manifest], [receiver comparison][receiver] and [capacity-failure records][capacity]. The manifest and trial folders identify inputs, binaries, cards, logs, CPU assignments and cleanup receipts.
- `benchmarks/hepkit/core.rs` measures evaluator/codec/merge/snapshot boundaries; `extras.py` drives private database, campaign readout, scaling and checkpoint controls. `verify.py` checks retained outputs, boundaries, cleanup and final frozen-input integrity.

### Evaluation, reduction and publication are separate costs

Native NLO full-output tasks improved by **1.294×** with fixed packets and **1.303×** with automatic batching (six pairs each). Fixed-packet total medians were **32.59 → 24.92 s**, but interior throughput was **4,148 → 4,175 samples/s**. Startup/early packet savings are substantial; the total ratio must not be described as a steady integration or crate-merge speedup. Full-output process NLO was near parity (**0.983×**, paired range **0.874–1.123×**), as was gg → HHH (**1.009×**, **0.966–1.037×**).

For large synthetic sparse results, prepared receiver merging fell from **2.248 → 0.958 ms**, while snapshot-to-JSON-value construction rose from **69.8 → 80.2 ms** and final JSON encoding from **26.9 → 29.5 ms**. The latter boundaries include GammaBoard conversion/serialization. Full synthetic dense evaluation regressed, but includes GammaBoard's prepared-sample Serde workaround and single-sample combination; the crate kernel's share is not isolated. See the [requirements handoff](observables-crate-requirements.md#measured-costs-and-attribution).

The prepared-result database loop, with eight producers and ordered merging, improved **1.665×** for the large sparse payload and **1.023×** for NLO full output. This is a warm prepared-payload capacity control with fixed synthetic queue inputs, not full physics or the runner's asynchronous scheduling loop. Database capacity and integration throughput must remain separate claims.

The NLO checkpoint control used 5,000-sample feedback windows and saved at 20k, 40k, 60k and 80k samples, in addition to initial/final saves. Across three trials per arm, periodic save duration was **176 → 169 ms** median (main range **152–304 ms**, migration **102–199 ms**). These status timestamps include preparation and persistence. The enabled/disabled total-time difference is not a pure checkpoint cost because automatic packet plans varied; no recovery rollback was injected.

### Initial, unchanged, changed and restart HTTP reads

There are **1,176 successful HTTP requests** across three paired trials for NLO and large fixtures. Each campaign has 10 or 50 total children and 0 or 4 active children; standalone fixtures are independent of the children. Three unchanged requests per trial are summarized before combining trials. The large 50-child publication failures below have **no successful campaign readout timings**.

Initial HTTP reads follow the first publication in a fresh private service/database. They are **not** an end-to-end cold campaign build: controller reduction is timed separately. Unchanged reads retain durable reductions; changed reads follow new active-child publications. The transition phase marks active fixtures inactive, then restart preserves database/reduction state. Consequently, the row labeled "active" describes the original fixture; after transition/restart it is inactive. Filesystem caches are not flushed, so these are not cold-disk tests.

Medians in milliseconds, main → migration; see the full report for Result, transition and inactive rows:

| Observables view | Initial | Unchanged | Changed | Restart |
|---|---:|---:|---:|---:|
| NLO regular, initially active | 26.2 → 35.6 | 23.3 → 29.4 | 24.2 → 29.4 | 22.5 → 26.0 |
| NLO campaign, 10 total / 4 active | 21.1 → 24.3 | 18.1 → 20.2 | 18.1 → 23.3 | 22.7 → 23.5 |
| NLO campaign, 50 total / 4 active | 21.8 → 25.1 | 20.6 → 22.0 | 20.8 → 23.0 | 21.8 → 22.7 |
| Large regular, initially active | 975 → 814 | 742 → 698 | 741 → 812 | 653 → 644 |
| Large campaign, 10 total / 4 active | 620 → 543 | 567 → 520 | 502 → 602 | 762 → 586 |

These timings include response transfer but exclude client JSON parsing, browser rendering and the separate counter queries. In the migration's unchanged large campaign case, the response is **11.68 MB**; median service CPU is about **0.44 s**, with roughly **122 ms** of database statement execution. Those counters are not disjoint components to add: they have different scope and CPU tick resolution. RSS is observed before/after requests, not measured as a peak.

The same campaign's scalar Result response is only **5.7 kB**, yet takes **237 ms** unchanged, versus **8.9 ms** for the large regular Result path. Source inspection confirms that campaign task/controller output still carries histogram data through a scalar-oriented request. This supports selective source retrieval, not an inference that transferring 5.7 kB is expensive.

**Evidence for response reuse:** unchanged requests remain near changed-request cost and resend full panels. A valid persistent reduction survives restart but does not bypass loading and formatting its response. **Unmeasured:** browser cache hit latency, JSON parse/render time, selected-histogram requests, cold filesystem behavior, and remote-network latency. No claim of a measured browser speedup is made.

### Campaign controller publication

Each timed tick creates a fresh controller runner in a separate helper process. The tick excludes helper startup, but retains durable reduction state between calls. These are not measurements of a continuously warm controller. Medians of three paired trials, seconds, main → migration:

| Fixture / total / initially active | Initial reduction | Changed publication | Active → inactive |
|---|---:|---:|---:|
| NLO / 10 / 4 | 0.809 → 0.831 | 0.463 → 0.520 | 0.513 → 0.565 |
| NLO / 50 / 4 | 3.229 → 3.583 | 0.427 → 0.490 | 0.490 → 0.522 |
| Large / 10 / 4 | 31.919 → 30.555 | 20.478 → 19.975 | 21.406 → 25.809 |
| Large / 10 / 0 | 34.117 → 32.240 | 0.695 → 1.014 | 0.716 → 0.835 |

For zero-active fixtures the "changed" tick does not introduce new child data. Even that no-change tick has work; it is not evidence that every child's histogram was reloaded. The NLO changed-data comparison already scales much better than total children: increasing 10 to 50 while keeping four active does not multiply update time by five. The current tree is doing useful incremental work. The inactive-baseline proposal should be justified by fewer large copies, bounded memory and preserved statistical information, **not by claiming the existing implementation always merges every child on refresh**. Its speed and memory benefits remain to be measured.

Both versions fail the large 50-child initial publication at 0 and 4 active children. `campaign_resource_nodes` is populated with one large `jsonb_to_recordset` input array; PostgreSQL rejects its elements' combined size above **268,435,455 bytes**. This is **GammaBoard bulk-write construction**, not an observables-crate limitation or proof that one combined histogram is too large. Identical later attempts were recorded as capacity-limited rather than repeatedly retried. Smaller campaigns and independent regular views completed.

### Remaining costs and ownership

| Layer | Current evidence | Proposed direction; not implemented |
|---|---|---|
| Publication | Retained receivers eliminate per-delta snapshot restoration, but async publication clones state and separately serializes current/persistent forms. | Share an immutable publication representation where recovery semantics allow it. |
| Campaign reduction | Durable tree stores leaves/intermediate histogram copies; large changed ticks still take about 20 s. | One inactive aggregate plus sequential active inputs; measure before claiming a gain. |
| Source retrieval | Active ordinary views load saved and current data before source selection; campaign scalar reads include heavy controller output. | Lightweight source heads and section-specific retrieval. |
| Formatting | Unchanged HTTP requests repeat conversion/panel construction. | Cheap revision validation before decoding/formatting; bounded rendered caches where useful. |
| Transport | Sparse queue payloads shrink, but large dashboard JSON remains about 11.7 MB. | Separate observable catalog/selected data from full export; validate unchanged responses. |
| Browser reuse | Source-verified session LRU and immediate stale display; browser timings were not measured. | Preserve that behavior; measure parsing, cache accounting and rendering independently. |

## Intended parent observable pipeline

### Ownership and representation

Children remain the owners of their scientific snapshots and raw observable statistics. A campaign contribution is a coefficient-weighted independent estimate derived from a specific child source revision, not a pooled batch of raw samples.

For each bin, combine `sum(c_i * mean_i)` and `sum(c_i^2 * variance_of_estimate_i)`. Preserve supported covariance/rebinning information through the new crate abstraction. Do not calculate campaign error using a pooled child sample count.

The parent stores:

1. One numerical aggregate representing inactive children with usable published results.
2. A small inclusion catalog: child identity, represented source/task/revision, coefficient, compatibility/coverage information, and activity membership.
3. A baseline revision and format version.

The complete result is a temporary accumulator initialized from that baseline. A published result or response cache can retain the completed output, but this is distinct from the baseline and must have an explicit lifetime. This design removes parent-owned full histogram copies for every child; it does not eliminate child storage or O(children) provenance metadata.

### Refresh sequence

1. Inspect small membership/source revisions and dirty notices under a consistent view of campaign settings and child publications.
2. Bring the inactive baseline up to date. If an old contribution is available, remove that exact contribution and add its replacement. Otherwise rebuild the baseline sequentially from inactive children. A first load necessarily visits all contributing inactive children.
3. Copy the baseline into a temporary complete aggregate.
4. Resolve each active child's latest usable published source, sequentially load its contribution, and merge it into the temporary aggregate. Release the child payload before fetching the next one. Reuse an unchanged child revision if a suitable child-side cache is available.
5. Produce the combined result, partial coverage, and source revision. Publish/cache it without storing another catalog of full child histogram contributions under the parent.
6. Acknowledge only the dirty revisions actually included. Changes arriving during computation must remain dirty for the next refresh.

Normal observable work should scale approximately with active children times observable size, plus reading/copying the baseline. Initial builds and fallback baseline rebuilds still scale with all included inactive children. Catalog/table generation may still scale with total child count; do not claim the whole campaign request is O(active children).

### State transitions and edits

| Change | Required handling |
|---|---|
| Inactive child starts producing updates | Remove its represented contribution from the baseline; include it through the active path. |
| Active child becomes inactive or fails | Insert its latest usable contribution into the baseline; retain failed status separately. |
| Inactive child acquires a newer usable result | Replace the represented contribution, even if activity did not change. |
| Child coefficient changes | Remove using the old coefficient; add using the new coefficient. |
| Child deleted/detached | Remove before deleting its represented source, or rebuild the baseline. |
| Child added | Include according to its activity and available publication; missing data is not zero. |
| Recovery rolls data back | Invalidate source generations and replace/rebuild affected contributions. |
| Observable definition changes | Revalidate compatibility and coverage; rebuild when an incremental update cannot preserve semantics. |

Define activity by whether a child can still publish changing data, including queue draining, rather than assuming a scheduler selection list is a complete publication fence. Keep membership changes and baseline updates consistent so a child cannot be included twice or omitted during transitions.

Removal needs the exact old contribution. Keep an immutable child snapshot pinned until replacement commits, or store the reusable contribution at the child level. A mutable pointer to "latest" is not enough. Crate add/remove operations do not solve snapshot retention, retry deduplication, or database atomicity.

### Storage and publication

- Do not build an array containing every child's large histogram payload before writing. Sequential aggregation should keep memory bounded by the baseline, working aggregate, and one child contribution.
- The observed 50-child failure was the JSONB bulk-array representation, not proof that a single campaign aggregate was too large. Byte-bounded SQL batches are an immediate containment option if the old tree remains temporarily.
- A single enormous observable layout can still exceed practical storage/response limits. Consider per-observable payload partitioning and definition sharing separately; "one logical accumulator" need not require one giant JSONB value.
- Store scientific and display revisions separately from status/throughput revisions. A worker-rate change should not rebuild every histogram.
- Compute from a consistent source set and commit with revision checks. Preserve the current protection against acknowledging notices newer than the reduction.

## Audit: verified current cache layers

### Child and regular-run task requests

Child sample tasks use the same output route and panel construction as regular sample tasks.

| Request | Current backend behavior | Frontend reuse and refresh |
|---|---|---|
| Result, Summary, Stratum output | Sample tasks use compact plot projections for latest/current data. Build selected panels on each request. No current-response revision validator. | Page-session cache per run/task/section/current. Ordinary pending/active task polling is 3 s; terminal task output stops scheduled polling. Reopening revalidates. |
| Mean/RSD/ESS and stratum histories | Separate history phase uses snapshot-ID cursor. Returns new compact snapshots or resets/downsamples across available history when cursor is missing, invalid, or too far behind. | Separate history cache; append/replace processing. Starts after current specs establish that history is needed. Browser series/frames are bounded to about 1024 points. |
| Observables | Loads full relevant saved output and, for an active task, current accumulator data; builds the bundle/panels again. No unchanged-response shortcut. | Same section cache, showing previous data while refreshing. Entire requested panel data is fetched again, not only changed histograms. |
| Task Diagnostics | Same output pipeline, with full rather than compact source reads. Selected panel projection does not imply source retrieval excluded histogram payloads. | Same section cache and task polling policy. |
| Performance Overview/Diagnostics | Reads durable task-bound numerical worker summaries plus bounded reports/bins as required. Formats panels again; no graph-style unchanged response for these views. | Cached by run/task/range/node/view. Normally 5 s; 10 s for selected-child views within campaign performance. |
| Performance Graphs | Checks a revision derived from source generations/revisions and selection before loading full detail. Can return `not_modified`. Reads bounded durable history otherwise. | Cached viewport/context and detail, explicit revision validator. Fixed past view refreshes navigation context at most every 30 s; selected view changes have a 150 ms initial delay. |

Important source-policy detail: ordinary active tasks prefer a usable live accumulator even where a projector is named `PersistedFirst`. That policy controls fallback order after the live choice. Campaign projectors using `PersistedAlways` prefer published campaign output. Do not infer inactive/live selection from the policy name alone.

The task endpoint eagerly obtains latest saved output and then current data for active tasks before projector selection. This can read/decode large redundant payloads. Source choice should be made from lightweight metadata first where possible. Its `load_run_task` helper also lists a run's tasks and finds the requested one rather than fetching just the selected task.

Compact plot data is a real persistent projection: `runs.current_plot_observable` and `persisted_observable_snapshots.plot_observable`, populated by database functions/triggers. It strips histograms, diagnostics, and heavy extrema. It is not a serialized dashboard response. History selection bounds payload reads, but still examines snapshot IDs across the task; this is different from the bounded task-performance history.

Task performance is already accumulated durably: lifetime numerical summaries, roughly 300 s of reports plus a boundary predecessor, and compact full-task bins. Recovery captures/restores performance state and advances `performance_generation`. These records are not safe to discard as ordinary display-cache entries: older raw reports have already been pruned.

### Campaign-parent requests

| Request | Current source and caching behavior |
|---|---|
| Result and Observables | Controller calls the durable `Results` reducer and publishes derived campaign output. Dashboard task panels consume the published output; they do not perform a fresh all-child merge directly on every HTTP request. Panel responses are regenerated. Scalar and observable results share the reducer and published payload, so a scalar-oriented read can carry histogram data through the backend. |
| Result provenance/Sub-runs | Reducer reads per-child publication metadata from leaf rows to build coverage and provenance. The resulting scientific revision hashes combined content and provenance, requiring work proportional to serialized output even when content is unchanged. |
| Task Diagnostics | On-demand durable `Diagnostics` tree. Dirty children are refreshed, compatible evaluator groups combined, and retained extrema/top points bounded. Response is formatted each request; exposes a revision but the campaign client does not submit an unchanged validator. |
| Performance Overview | Durable parent performance mirror implemented through the same dirty-child/tree mechanism. Contains child totals and recent interval integrals. Standard recent windows use the mirror; custom past selections can read indexed task worker histories. It is not direct per-worker push accumulation into one parent row. |
| Performance Diagnostics/Graphs | UI chooses a child and task and uses that child's ordinary performance endpoints. These are not merged campaign graph/diagnostic responses. |
| Scheduling, Queue tuning, Edit children | Fresh metadata/control reads. Campaign settings/children responses deliberately have no shared page-session result cache. Selected-child performance also loads settings to populate child/task choices. |

The generic reduction engine stores all children, not a separate inactive baseline. Dirty notices drive leaf replacement; affected ancestors are recomputed, without subtraction. Results, Diagnostics, and Performance have separate resource kinds but share this mechanism. Cold rebuilds load all children; unchanged requests reuse the root but still read/format metadata and output.

Campaign Result/Observables responses are forced to a 10 s polling interval by the endpoint, even when the ordinary terminal-task policy would stop. Campaign Overview/Diagnostics and settings hooks also poll at 10 s. This is an explicit policy inconsistency to review rather than assume terminal campaigns are frozen in the browser.

Performance recent windows are anchored to the latest recorded end. The campaign mirror combines reporting intervals overlapping that window, not merely children currently marked active. A recently stopped child's overlapping interval can contribute. Lifetime totals include all relevant children. Preserve or deliberately revise these semantics; do not accidentally change them as part of observable caching.

### Browser and request infrastructure

- A shared in-memory page-session LRU retains up to 64 entries and an estimated 64 MiB, with a 30-minute TTL. Byte accounting uses `JSON.stringify(value).length * 2`, so it is approximate and performs serialization work on each cache write. Oversized individual entries are not cached.
- Cached panels/data appear immediately while a selected view revalidates. The TTL is retention, not permission to skip fetching for 30 minutes.
- GET requests share concurrent in-flight work by URL. Task-output reads use POST and do not use that GET deduplication path.
- The common polling loop pauses for hidden pages/inactive workspaces, aborts obsolete requests, and normally starts immediately on activation. Intervals are scheduled after completion, so a 10 s interval means request duration plus 10 s between starts.
- Successful management mutations generally invalidate the entire cache generation, abort in-flight GETs, and fence stale responses. Saved entries remain available unless explicitly discarded. This is safe but can trigger unrelated refetching.
- HTTP 401/403/404 responses discard affected saved data; transient failures retain stale data with an error.
- Panel input values are stored separately in localStorage. This is user-view state, not durable scientific/result caching.
- Run/task lists and node management mainly use live component state rather than the shared retained result cache. Logs use their own paginated state; templates load on opening/reload. These should not be forced into scientific accumulation semantics.

### Shared backend contract: present but incomplete

`server/resources` defines resource kinds, scope, revision, and coverage metadata. It permits merging Performance, Observables, Estimates, and Diagnostics and rejects Configuration/Scheduling merging. This is not yet a universal generation/cache pipeline for all those kinds.

The `dashboard_resources(run_id, kind, variant, version, revision, payload, computed_at)` table exists in the schema, but a search of current `src` finds no readers or writers. Either remove this unused schema concept in a separate cleanup or replace it with an intentionally designed resource store; do not treat it as functioning cache infrastructure.

## Training tasks: suppress unused observables at the evaluator

### Accumulator meaning and current implementation

The `gammaloop` accumulator contains a `VectorAccumulatorState` for the real/imaginary integral estimates, an observable accumulator/snapshot representation, and additional training-projection moments and evaluation diagnostics. It is therefore approximately "vector plus observables", but also bundles other statistics. Its historical name should not imply that every GammaLoop evaluator task needs this accumulator.

The vector-only behavior already exists in the current native path and was exercised by the suite:

- `EvaluatorDescriptor::plan` requests observables only for `AccumulatorConfig::Gammaloop`. An ordinary vector accumulator requests its configured numerical components with `observables = false`.
- Native `GammaLoopEvaluator::evaluate` creates the observable receiver and prepares observable samples only when that flag is true. Vector-only evaluation therefore does not construct or return GammaBoard observable samples/deltas, rather than merely dropping them at the parent.
- The modern process-evaluator protocol sends the requested outputs to the process. A conforming implementation should avoid creating and transmitting unrequested observable data at its source.
- The legacy process-evaluator path can obtain observable output and discard it after receipt. That path does not guarantee the same process-boundary transport savings.

This source inspection establishes the GammaBoard observable-processing gate. It does not establish that GammaLoop avoids every internal event/kinematics allocation during values-only evaluation: the native call still returns evaluation results with event-group machinery. Any deeper suppression must use a supported upstream evaluation option and preserve cuts, cancellation, stability behavior, and numerical results. Do not disable required physics processing just because histogram output is unwanted.

The [72 recorded native vector-only checks](2026-12-07/observables/retained/vector-only-output-verification.json) confirm values-only output has no observable bundle/schema. Modern process wire checks likewise contain no observable payload. A separate 16-point NLO values-only diagnostic request still reports **64 generated and 64 accepted events**: output suppression must not be confused with suppressing upstream internal event processing.

There is another coupling to review: the default request planner currently enables evaluation details/diagnostics together with observables. Choosing vector-only accumulation consequently also stops requesting those fields. If useful training diagnostics should remain available, make those output requirements independently selectable without re-enabling histogram production.

### Intended policy and remote-worker motivation

Prefer an explicitly configured vector-only accumulator for training tasks that need integral estimates and sampler feedback but do not need observable histograms. Enable observable accumulation for inference or other tasks that require those results. The task's actual output requirements should determine this choice; training mode alone should not silently disable requested scientific output.

Enforce the choice before observable construction in each evaluator implementation, and carry it through evaluator result encoding, transport, database storage, and sampler-side reduction. Suppressing display or dropping received deltas is too late to recover worker CPU, serialization, or network cost. Preserve the intended numerical components, training projection, feedback weights, and required moments when changing accumulator configuration.

This is particularly relevant to hybrid deployments with a local control process and HPC evaluator workers, communicating over an SSH tunnel or a future direct transport. Small training windows limit how far batches can be enlarged without changing feedback cadence. Observable payloads can then consume significant bandwidth and serialization time relative to useful evaluation, including fixed per-batch schema/framing overhead.

Inference can generally use larger batches selected by target evaluation time, amortizing per-batch overhead and potentially improving compression. This is a useful mitigation, not a guarantee against network bottlenecks: bandwidth per evaluated sample, histogram occupancy, and total worker count still matter. Keep observable transport independently efficient for inference.

**Measured transport boundaries:** the process-evaluator pipe and the evaluator-worker/database link carry different representations. For 1,024 NLO samples, the reused-definition process response is **2,271,994 → 787,208 bytes** for full output and **16,508 bytes** for values-only in both arms; the migration's first full response is **811,303 bytes**. These are negotiated frame byte counts, not network timings. Worker reduction then produces a compressed queue result, so the process response size must not be used as the remote database-transfer estimate.

| NLO native packet | Compressed full result, main → migration | Compressed values-only, main → migration |
|---|---:|---:|
| 128 samples | 12,708 → 10,842 B | 2,477 → 2,388 B |
| 1,024 samples | 19,274 → 16,356 B | 2,596 → 2,460 B |

Shared schema payloads are recorded separately (**13,188 → 24,073 B**), rather than charged to every reused queue result. The repeated deterministic fixture compresses unusually well; do not extrapolate these byte rates to arbitrary production draws. Full/vector tasks also select different details/diagnostics; the evaluator screen includes a separate output toggle with those fields held off.

**Untested remote expectations:** fewer bytes should reduce bandwidth demand, but small training packets still pay fixed request/transaction latency and cannot always be enlarged without changing feedback cadence. A process evaluator usually communicates with its worker locally; the remote path is then worker-to-database traffic, not that local pipe. No WAN, SSH-tunnel, bandwidth cap or injected latency was used here. A remote test should hold sample streams/window sizes fixed, record bytes at each boundary and compare barrier tail latency, serialization CPU and evaluator idle time. Neither the local byte reduction nor the prepared-result database capacity proves a remote speedup.

### Followup and acceptance checks

- Treat vector-only suppression as existing behavior to preserve and verify end to end, not as an entirely new native feature.
- Compare the same integrand with full and vector-only accumulation; verify equal requested numerical estimates and correct feedback semantics, with no observable sample/delta/definition payload in vector-only worker results.
- Verify modern process implementations honor `outputs.observables = false` before computation/encoding. Identify legacy implementations that cannot provide that guarantee rather than silently assuming transport savings.
- Measure evaluator observable-processing CPU, serialization CPU, encoded/compressed bytes per batch and per sample, database write volume, and training-window latency. Include small training batches and a bandwidth/latency-constrained transport comparison before drawing conclusions about remote deployments.
- Check transitions between vector-only training and observable-producing inference, including stage initialization and recovery: observable coverage must start at the appropriate task, not imply that training samples populated absent histograms.
- Consider separating the historical `gammaloop` accumulator configuration into explicit numerical, observable, and diagnostic requirements if this reduces coupling. Keep that as a configuration/API proposal, not a prerequisite for using today's vector-only path.

Relevant sources: [accumulator/gammaloop.rs](../../src/evaluation/accumulator/gammaloop.rs#L13), [contract.rs](../../src/evaluation/contract.rs#L71), [reduction.rs](../../src/evaluation/reduction.rs#L38), [evaluator/gammaloop.rs](../../src/evaluation/evaluator/gammaloop.rs#L389), and [evaluator/process.rs](../../src/evaluation/evaluator/process.rs#L131).

## Consolidation avenues

### 1. One resource identity/revision contract, separate payloads

Use task-scoped resource keys with kind, format version, source generation, and view parameters. Run-level selection resolves to a task explicitly. Split large Observables from scalar Estimates, Diagnostics, history, and control metadata. Keep a small shared publication head so consumers can select the same scientific revision across resources.

A common contract should cover `revision`, `recorded_until`, coverage, `not_modified`, terminal/live refresh hints, and history reset/continuation. Resource-specific reducers remain necessary; one generic raw accumulator would be statistically incorrect.

### 2. Resolve sources before fetching heavy data

Read a lightweight publication head first, choose live/persisted/recovery fallback once, and load only the requested resource. Reuse that resolver for child views and campaign contribution construction. A single immutable publication revision should identify both scalar and observable outputs without loading both payloads.

Avoid reading full histogram data for scalar Result or diagnostics-only views. The existing compact plot projection is a useful precedent. Keep last-valid failed-task behavior explicit.

### 3. Add revision-aware reuse where it is missing

Extend the performance-graph unchanged-response pattern to task current output and campaign Overview/Diagnostics. Calculate validators from cheap source revisions before decoding, formatting, or hashing large payloads. Include targets, coefficients, compatibility state, view inputs, and recovery generations when they affect output.

Cache normalized resource data once per scientific revision. Add bounded rendered-response caching only where formatting is measured as expensive; key it by all relevant view parameters and prevent an unbounded cache entry for every viewport. Existing performance source revisions include a process epoch, so restart forces client revalidation; a persistent cache contract must account for code/format changes explicitly.

### 4. Implement the inactive observable aggregate without forcing it onto everything

Use the new independent-estimate add/remove API described above. Split scalar results from large histogram payloads and invalidate them only for their actual dependencies. Sampler telemetry currently dirties the result resource; move rate/status updates to a small metadata path.

Keep the proven incremental history and performance representations unless measurements justify replacing them. Maxima/top-k diagnostics are not invertible from a truncated aggregate: removing its maximum does not reveal the discarded runner-up. They require retained candidate structure, a tree, or rebuilding. This is a reason for a shared cache contract with resource-specific reduction strategies.

### 5. Preserve publication and recovery ownership

Label records as authoritative scientific/recovery state, durable numerical summaries, rebuildable derived data, or disposable presentation cache. Do not delete task performance summaries or child snapshots merely because a display cache can be rebuilt. If campaign subtraction pins old child snapshots, retention/cleanup must respect those references.

Avoid duplicating unchanged large output in controller metadata, derived publication, numerical cache, and rendered cache. Before consolidating these copies, audit consumers and snapshot/recovery semantics separately.

### 6. Consolidate frontend lifecycle without disrupting controls

Retain immediate cached display, visibility-aware polling, cancellation, and generation fencing. Standardize revision validators and server refresh hints across panel and plain-data hooks. Stop automatic polling for immutable terminal scientific resources while revalidating on reopening, relevant edits, or recovery.

Use resource-scoped invalidation after edits where dependencies are known. Deduplicate pure task-output reads by a stable request identity only when there are no panel actions; never coalesce side-effecting actions as reads. Consider separate observable catalog/selected-histogram resources to avoid resending and storing every histogram when one is displayed; full export can remain a separate operation.

Keep operational lists/settings fresh and separately validated. Cache presentation data without making a stale browser cache authoritative for mutation compatibility checks.

## Suggested implementation order and checks

1. Establish typed publication/source revisions and separate scalar, observable, diagnostic, and control payload dependencies.
2. Add the crate's independent-estimate contribution abstraction and inactive-baseline storage, with sequential cold rebuild as the correctness fallback.
3. Implement transactional membership/replacement and exact old-source retention; verify failure/recovery and edits before optimizing removals.
4. Add unchanged validators and selective child resource reads; only then add measured rendering caches.
5. Consolidate frontend polling/invalidation and remove unused cache infrastructure deliberately.

Compare cold load, unchanged refresh, active-child update, inactive-child update, activity transition, deletion/coefficient edit, and restart/recovery. Record child payload reads, bytes fetched/written, conversion/serialization CPU, response size, memory high-water mark, and latency. Vary total and active children independently, including the large 50-child fixture. Verify partial coverage, same-title/different-name observables, unequal sample counts, signed coefficients, covariance-aware rebinning, and source revision consistency. Reuse the ongoing suite rather than inventing unrelated measurements.

## Unresolved questions and measurement gaps

- Which immutable child snapshot or child-side contribution will be pinned for exact removal, and how will retention interact with task deletion/recovery? The current benchmark does not validate the proposed lifetime protocol.
- Which covariance layouts and partial-coverage statuses can the independent-estimate aggregate combine? These semantics must precede numerical subtraction; raw-delta removal is a different API.
- Does copying one inactive baseline beat the current reduction tree for small active updates, large covariance layouts and frequent status transitions? Measure both time and peak memory. Existing NLO incremental behavior sets a useful baseline to beat.
- How much of readout cost is source decoding versus definition compilation, conversion, JSON encoding and browser work? Current endpoint totals/counters do not provide a disjoint profile.
- Do unchanged validators and selected-histogram retrieval give the expected browser and remote benefits? Neither has been implemented or timed in this suite.
- Snapshot deletion, coefficient edits, retry races and recovery rollback require targeted correctness tests for the proposal. Service restart with retained data was measured; it is not a recovery/fault-injection test.

No universal subtraction contract is proposed. Maxima/top-k diagnostics need retained candidates, a tree or rebuilding, and durable performance summaries remain distinct from rebuildable campaign reductions and disposable presentation caches.

## Source map (approximate locations)

| Area | Source |
|---|---|
| Live-state publication clone/serialization | [sampler_aggregator.rs](../../src/runners/sampler_aggregator.rs#L1186), approximately 1186–1235 |
| Task output orchestration, compact/full reads, campaign polling | [server/mod.rs](../../src/server/mod.rs#L940), approximately 940–1250 |
| Panel current-source policies and terminal polling | [task_panels/mod.rs](../../src/server/task_panels/mod.rs#L815), approximately 815–945 |
| Compact history/cursors | [plot_history.rs](../../src/stores/plot_history.rs#L33), approximately 33–90 |
| Task performance publication and recovery | [stores/performance.rs](../../src/stores/performance.rs), approximately 1–265 |
| Performance validators and campaign mirror | [resources/performance.rs](../../src/server/resources/performance.rs#L117), approximately 117–270 and 484–590 |
| Campaign reduction tree and bulk save | [campaign_resources/mod.rs](../../src/stores/campaign_resources/mod.rs#L94), approximately 94–226 |
| Campaign result conversion/provenance | [campaign_resources/results.rs](../../src/stores/campaign_resources/results.rs), approximately 1–292 |
| Child last-usable-source selection | [campaign_resources/source.rs](../../src/stores/campaign_resources/source.rs), approximately 38–185 |
| Campaign performance/diagnostic summaries | [performance.rs](../../src/stores/campaign_resources/performance.rs), [diagnostics.rs](../../src/stores/campaign_resources/diagnostics.rs), [recent.rs](../../src/stores/campaign_resources/recent.rs) |
| Browser cache, GET deduplication, mutation invalidation | [resourceCache.js](../../dashboard/src/services/resourceCache.js), [api.js](../../dashboard/src/services/api.js#L78) |
| Polling and cached panel state | [usePolling.js](../../dashboard/src/hooks/usePolling.js), [usePanelSource.js](../../dashboard/src/hooks/usePanelSource.js), [usePolledResource.js](../../dashboard/src/hooks/usePolledResource.js) |
| Task, campaign, performance hooks | [useTaskOutput.js](../../dashboard/src/hooks/useTaskOutput.js), [useCampaign.js](../../dashboard/src/hooks/useCampaign.js), [usePerformanceHistory.js](../../dashboard/src/hooks/usePerformanceHistory.js), [useRunPerformancePanels.js](../../dashboard/src/hooks/useRunPerformancePanels.js) |

[report]: 2026-12-07/observables/retained/report.md
[evaluator]: 2026-12-07/observables/retained/evaluator-results.md
[comparisons]: 2026-12-07/observables/retained/comparisons.csv
[requests]: 2026-12-07/observables/retained/readout-requests.csv
[manifest]: 2026-12-07/observables/retained/manifest.json
[receiver]: 2026-12-07/observables/retained/receiver-screen/report.md
[capacity]: 2026-12-07/observables/retained/readout-capacity-failures.json
[harness]: ../../benchmarks/hepkit/README.md

