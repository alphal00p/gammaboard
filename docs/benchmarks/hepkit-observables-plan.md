# Evaluator and result-pipeline comparison

Implementation and execution: [suite](../../benchmarks/hepkit/README.md).

The [retained-receiver follow-up](hepkit-observables-followup.md) repeats this
matrix with GammaLoop `9e4021da` and persistent in-memory receiving accumulators.
The initial comparison below and its completed measurements remain available.

Compare main `7cfb6187` (GammaLoop `00d7f4c9`) with the migration
`530278c2` (GammaLoop `2dcdaab6`). Both use release builds with GammaLoop and
Symbolica, Rust 1.99.0, and the same toolchain/runtime settings. The subsequent
gg-card corrections are common scientific inputs, recorded separately from the
application revisions. Freeze every measured executable, helper, source patch,
dependency lock, state and input stream.

The question is how much time and memory each stage costs, and whether its
improvement survives in the complete pipeline. Faster worker output can move work
to the receiver, publication or dashboard; all those boundaries must be measured.

## 1. Inputs and correctness

Use the [prepared states](../../artifacts/validation/hepkit-states-20261206/README.md):

| Fixture | Integrand | Observables |
| --- | --- | --- |
| LO, first contribution | `epem_a_ttxh@LO_GL0` | 19 |
| LO, second contribution | `epem_a_ttxh@LO_GL1` | 19 |
| OS NLO, GL02 only | `epem_a_tth@NLO`, `graph_groups = [1]` | 19 |
| One-loop gg → HHH | `gg_hhh@1L`, graph GL60 | 6 |

Each gets two output modes: real/imaginary vector statistics, and the full
GammaLoop accumulator with all observables. Match component moment order and
projection: the GammaLoop accumulator tracks fourth moments, whereas an ordinary
vector configuration can default to second moments. Production full mode also
requests details/diagnostics that vector mode omits. Preserve that behavior in
complete-task tests and report its combined cost. For isolated evaluator tests,
use explicit requests that hold those channels fixed while toggling observables,
so their cost can be distinguished. Vector mode must request no observable output,
construct no host histogram accumulator, and transmit no observable payload.
This does not by itself establish that GammaLoop avoids all event construction;
record upstream event counters and call this the **values-only path**, not bare
integrand arithmetic.

The NLO scope was narrowed to one graph at the user's request. It retains all four
channels of GL02. Generate one deterministic input stream per fixture and replay identical points,
discrete choices, weights and ordering in both versions. Cover every selected
graph group and its valid channels. Respect conditional dimensions and cardinalities;
do not pad invalid selections into a rectangular domain. First use a fixed uniform
proposal. A shared captured importance-sampled stream is a follow-up if evaluation
costs depend strongly on the sampled region. Proposal preparation is untimed.

Repeated streams are acceptable for throughput, with their repetition recorded.
Their reported Monte Carlo errors are not convergence measurements. Training
controls request feedback at fixed windows and perform no model adaptation.

Before timing, and after every trial, verify:

- Exact attempted/completed counts, feedback accounting and per-stratum misses.
- Component moments, histogram names, bin edges, flow bins, entry counts and
  common marginal moments. Match observables by **name**, including duplicate titles.
- Scientific agreement across packet boundaries and merge ordering. Establish
  tolerances before timing, using contribution scale for cancellation-sensitive
  sums; investigate discrepancies instead of loosening tolerances after a failure.
- Correct outer weighting, same-draw coalescing and independent-batch reduction.
- Agreement between accepted results, final accumulator and saved publication.

Compare scientific fields rather than serialized bytes: formats and additional
statistics differ. Keep new-only covariance tests separate; main cannot supply
the corresponding measurements. Existing framing, retry and recovery regressions
remain correctness gates, rather than being repeated inside every timed case.

## 2. Measurement layers

| Layer | Measurement boundary | Main outputs |
| --- | --- | --- |
| Discovery/startup | Metadata lookup, evaluator construction/warmup, first result | Wall/CPU time, RSS, first-schema bytes |
| Evaluator | Fixed inputs to a complete worker `BatchResult`, without DB | Samples/s, CPU/sample, peak memory, values-only/full-observable difference |
| Result handling | Prepared worker results through codecs, DB and receiver merge | Encode/decode/merge time, compressed bytes, DB/WAL traffic, receiver capacity |
| Complete task | Replay generation through final accepted/published results | Task time, steady throughput, role CPU, allocated core-time, backlogs |
| Publication/readout | Snapshot/checkpoint creation and Result/Observables responses | CPU, latency, retained bytes, cache behavior |

Report initialization, first batch/schema and warmed steady state separately.
“Cold” means a fresh process/application cache unless explicitly stated otherwise;
do not claim a cold filesystem cache or flush the shared host's caches.

### Evaluator and process transport

Start with all four real fixtures, both outputs, native evaluation, and batches
of 128, 1,024 and 8,192 points. Calibrate the repetition count to a useful duration
and enforce a memory limit; retain a slow largest-batch call as a measured result.
Include a partial final batch in correctness checks.

For the process boundary, use LO_GL0 and NLO first, at the same batch sizes and
both output modes. Run each version's actual negotiated production binary codec.
Measure sender preparation, pipe/adapter work, host decoding and worker reduction.
Separate the first definition exchange from reuse. JSON is a small diagnostic
subset when needed, with its frame-size limit respected.

Instrument batch boundaries, not every sample or bin. Record direct phase timings
where available. The native/process difference includes framing, copies, validation
and scheduling, so it is not a pure pipe-latency number.

### Synthetic controls

Use the existing unit evaluator with zero artificial delay and deterministic,
nonconstant values. These are matched mathematical workloads, not equal-sized
compressed blobs.

| Control | Histograms × bins | Filled bins per histogram/draw | Purpose |
| --- | ---: | ---: | --- |
| Values only | None | — | Protocol floor |
| Small sparse | 8 × 64 | 1 | Ordinary sparse case |
| Large sparse | 64 × 1,024 | 1 | Dense allocation/layout scaling |
| Higher occupancy | 64 × 1,024 | 16 | Sparse payload growth |
| Dense | 16 × 256 | 256 | Case where sparsity offers little benefit |

Use varying deterministic weights for the occupancy/dense cases, plus a repeated-
weight control to expose compression sensitivity. Duplicate titles remain enabled.
Sweep these controls at the evaluator/result layers first; promote only informative
cases to complete-task scaling tests.

### Result codecs, database and receiver

Prepare equivalent batch results from fixed inputs outside the timed region.
Each version retains its native result representation. Replay through the real
production submission, schema-cache, fetch, decode and ordered-merge paths.

Measure three boundaries independently:

1. Encode/compress, decode and merge in memory, including their production copies
   and allocation work. Record raw and compressed result bytes and shared-definition
   bytes separately.
2. Storage/fetch with already encoded results, isolating database work from codecs.
   Record transactions, rows, WAL bytes, waits and read/write volume.
3. Submission-to-merge with one and eight producers and one receiver. Include
   normal asynchronous submission and out-of-order completion. Record arrival
   rate, accepted rate, result backlog and time to drain after producers stop.

Use real NLO/vector, NLO/full and the synthetic sparse/dense controls. Begin at
batch size 1,024; expand to 128 and 8,192 where the evaluator sweep shows sensitivity.
Do not add fixture-cloning overhead that production does not incur. Conversely,
do not pre-encode results in a measurement advertised as including serialization.

## 3. Complete-task matrix

The primary matrix has **22 conditions per version**. Use eight evaluator workers,
one sampler/aggregator and the same fixed input stream in each paired condition.

| Group | Conditions | Count |
| --- | --- | ---: |
| Pooled inference, fixed packets | Four real integrands × vector/full, packet size 1,024 | 8 |
| Stratified inference, fixed packets | gg and NLO, full observables, frozen four-stratum plan | 2 |
| Process evaluator confirmation | LO_GL0 and NLO, full observables, production binary transport, fixed packets | 2 |
| Production automatic batching | LO_GL0 and NLO × vector/full, inference | 4 |
| Feedback barriers | NLO × vector/full × windows 1k, 5k, 20k; automatic batching | 6 |

Freeze the stratified proposal probabilities, labels and partition along with the
points. The replay adapter must supply valid prefix masses and preserve weights;
saved sampler envelopes are not exchanged between database/model versions.

Fixed packets distinguish implementation changes from different queue decisions.
Automatic cases measure their combined production effect. Keep all queue caps,
generation limits and time targets equal, and record actual packet sizes, packet
counts, guided/uniform decisions and end-of-window tails. Feedback processing in
the fixture has no optimizer work; its own CPU/wall time is still measured.

Use normal, equal publication/performance-report intervals. Disable periodic
checkpoints for these short primary trials; retain normal initial/final checkpoints
and report their time separately. Dashboard polling is absent from throughput
trials and introduced explicitly in readout tests.

Run worker-count sweeps of 1, 4, 8 and 16 only for selected bottleneck cases after
the primary screen. Typical candidates are NLO/full and the large sparse control.
An additional real Havana or neural-sampler run is a later confirmation once the
evaluator/result costs are understood.

## 4. Publication, checkpoint and dashboard checks

Use NLO/full and the large sparse control to measure:

- Complete snapshot creation/serialization and checkpoint persistence at known
  sample counts; then repeat one representative task with a fixed sample-based
  checkpoint interval. Every version checkpoints at the same draw boundary.
- Regular-task Result and Observables responses, separately: initial load after publication,
  unchanged reload, reload after a publication, and an inactive task after restart.
- Campaigns with `(total, active)` children `(10,0)`, `(10,4)`, `(50,0)`, `(50,4)`:
  the same cache cases, changing only the four active children's publications.
- One active-to-inactive transition, to detect excessive rebuilding of the stored
  inactive-child reduction.

Create the campaign/readout fixtures directly in private databases using each
version's scientific serialization; this does not require 50 physics integrations.
Check aggregate estimates and coverage as well as latency. Measure response size,
backend CPU, query work and rows/bytes read. Treat browser rendering as a separate
follow-up if API timings leave an unexplained user-visible delay.

For unchanged-cache timing, record cache/revision behavior explicitly. Use a fresh private service/database for each trial. Initial controller publication
builds durable reductions; preserve that state for subsequent updates. Regular
fixtures are independent runs, so campaign reads cannot warm them. These output
endpoints render published data rather than caching entire HTTP responses. The
new-only exact-rebin/covariance path gets its own cost/correctness section, not a
speedup against main's uncorrelated-bin approximation.

## 5. Fair execution and reporting

The prepared deployments currently use different connection limits: main has 128,
instance-1 has 512. Use their frozen binaries and states with **private trial
databases** and identical settings (including connection limits, shared buffers,
WAL and synchronous-commit settings). Keep the same PostgreSQL version and storage
filesystem. Do not change the running instances to conduct the comparison.

Use disjoint physical CPU sets for evaluators, sampler/aggregator, database and
controller. Process evaluator children inherit their worker's CPU allowance.
Control library thread counts and record affinity, NUMA placement and host load.
CPU pinning does not reserve the shared host. Select quiet cores before each
complete-task pair, retain them for both arms, and save the selection. Run the two versions serially and
alternate pair order; perform no concurrent owned builds or benchmark trials.

Pilot both arms to choose a shared, fixed sample budget: target roughly 30–60 s
for the slower arm and at least 20 complete training windows where applicable.
Keep warmup input separate and reset accumulators before measurement. Record total
task time as well as a steady-state interval; neither substitutes for the other.

Start with three paired repetitions. Extend headline results, apparent regressions
and noisy cases to at least six balanced-order pairs, up to ten if needed. Report
paired ratios, absolute values and spread/uncertainty. Keep failed and noisy trials
visible; unresolved differences remain unresolved. A 5% wall-time regression is
an investigation trigger, not an automatic failure based on one short trial.

For every condition report:

- Accepted samples/s and full task wall time.
- Actual user+system CPU seconds per accepted sample for evaluator process trees,
  sampler/aggregator, service and database separately.
- Allocated evaluator core-time separately from actual CPU time.
- Encode/decode/merge latency, batch p50/p95/p99, backlog and drain time.
- Result/definition bytes, compression ratio, database/WAL volume and snapshot size.
- Per-process peak RSS and appropriately labelled process-tree memory measurements;
  do not sum PostgreSQL shared-page RSS as physical memory.

Concurrent span durations overlap and cannot be added to reconstruct wall time.
Trace-heavy profiling is a labelled diagnostic rerun. Preserve raw data, inputs,
hashes, versions, settings, host-load samples, failures and cleanup receipts.

The report opens with per-case main/candidate comparisons and regressions, then
attributes changes by measurement layer. It must make clear when work moved from
workers into the receiver or readout rather than disappearing.

## 6. Implementation sequence

1. Add a shared fixture/manifest and scientific-result normalizer. Extend replay
   to conditional domains and frozen strata; the current fixed sampler explicitly
   accepts only pooled rectangular inputs. Add focused fixture/protocol checks.
2. Generalize `benchmarks/gammaloop_transport/main.rs`: its current decomposition
   is JSON-only, hard-coded to continuous 3D, and caps batches at 1,024. Retain
   production binary and values-only paths, add batch-boundary measurements and
   compare common scientific outputs across versions.
3. Extend the production I/O benchmark with real prepared observable results and
   receiver consumption. Its current scalar workload cannot measure the new
   sparse result path. Use thin version-specific adapters where types differ.
4. Reuse the lifecycle, CPU accounting and reporting in `benchmarks/common.py`,
   `benchmarks/synthetic/suite.py` and `consolidated.py` with the matrix above.
   Avoid independently adaptive samplers changing the workload in each version.
5. Adapt the dashboard/campaign fixture harnesses to each saved-result format.
   Run the short screen first; use its measurements to select longer/scaling tests.

Any required instrumentation changes are recorded separately from the application
commits and applied equivalently to both arms. The existing live deployments and
their workers are outside the benchmark lifecycle.
