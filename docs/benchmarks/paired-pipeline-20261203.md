# Paired pipeline measurements — 3–4 December 2026

**Complete:** 396 trials, 352.64M samples and 37.51 allocated core-hours. Both
branches are committed locally. All planned scientific and cleanup checks pass.

The branch substantially reduces overhead for cheap training windows and large
observable payloads, but automatic allocation needs another pass. Fixed-input NLO
with eight workers and 1k windows is about 18% slower on current. With a 1,024-sample
packet cap, 20k windows and 1 ms/sample, current takes about 25.2–25.6 s where main
takes 21.1–21.6 s. Traces show much faster result return, with remaining time lost
to uneven work distribution. Fewer packets do not necessarily finish sooner.

No packet-allocation policy has changed during this measurement pass.

## What was compared

- Baseline: `codex/training-pipeline-main-baseline`, based on remote main
  `36bd97a9`; measured binary built from `ebd2abaf`.
- Current: `codex/training-pipeline-performance`, consolidated at `c6f45674`;
  measured binary built from `821db9f5`.
- Main receives the same unit-evaluator capabilities, process fixture and optional
  tracing. It retains its original scheduling, counters and JSON result storage.
- Both use release optimization, the same Rust/GammaLoop revisions and full
  features. Current adds its codec dependencies. Main's additions since the
  shared `f7f9328a` ancestor are a standalone FastSecDec example/workflow, which
  do not change the selected runtime paths.

Each trial starts a fresh private instance/database. In the primary matrix, two
physical cores serve infrastructure, one serves the sampler, and up to eight serve
evaluators. The focused NLO cohort extends the recorded allocation to 19 evaluators.
Branches alternate within each case; the second repetition reverses case order.
The CPU set remains fixed. This is a shared host: observed ranges describe these
runs, not confidence intervals. Timed benchmark jobs do not overlap each other.

Progress and observables publish together every 2 seconds; performance telemetry
uses 500 ms. Main cannot split progress and observable publication, so the
previous split-cadence results are historical context. All batching is automatic,
with explicit caps in the saved cards. The primary measure is task completion
minus task start, including initialization and final publication. Publication-based
interior rates are secondary, and only reported where coverage is sufficient.

The suite contains the original 52 cases plus larger layouts, fixed CPU work,
sample-keyed stragglers, worker-count/cap controls and trace-on/off controls.
Zero-delay cases use 8M samples for values and 4M for observables. Core histogram
cases contain 8 × 64 bins, with 1 or 32 filled bins per sample. The largest layout
contains 64 × 128 bins. The straggler selector hashes sample coordinates, so
packet splitting or reassignment cannot change the total requested work.

## Synthetic results

Speedup is mean(main elapsed time) / mean(current elapsed time). Above one favors
current. Each cell uses two matched repetitions; complete ranges are in the
[CSV](../../artifacts/benchmarks/paired-pipeline-20261203/comparison.csv) and
[full table](../../artifacts/benchmarks/paired-pipeline-20261203/report.md).

| Sleep µs / output | Inference | W1k | W5k | W20k |
|---|---:|---:|---:|---:|
| 0 / values | 1.373× | 12.896× | 4.965× | 2.556× |
| 0 / sparse | 2.322× | 9.630× | 6.792× | 2.766× |
| 0 / dense | 2.133× | 11.246× | 6.722× | 3.059× |
| 100 / values | 1.006× | 2.606× | 1.453× | 0.949× |
| 100 / sparse | 0.984× | 5.263× | 1.831× | 1.072× |
| 100 / dense | 1.065× | 4.317× | 1.935× | 0.986× |
| 1000 / values | 1.004× | 1.259× | 1.056× | 0.837× |
| 1000 / sparse | 1.015× | 1.463× | 1.076× | 0.846× |
| 1000 / dense | 1.008× | 1.407× | 1.069× | 0.852× |

Current's remaining training overhead, relative to its own inference run with the
same workload and sample budget:

| Sleep µs / output | Inference | W1k | W5k | W20k |
|---|---:|---:|---:|---:|
| 0 / values | 1.000× | 4.331× | 2.174× | 1.140× |
| 0 / sparse | 1.000× | 9.169× | 2.608× | 1.556× |
| 0 / dense | 1.000× | 8.544× | 2.922× | 1.883× |
| 100 / values | 1.000× | 1.986× | 1.245× | 1.253× |
| 100 / sparse | 1.000× | 1.849× | 1.165× | 1.197× |
| 100 / dense | 1.000× | 2.262× | 1.184× | 1.279× |
| 1000 / values | 1.000× | 1.104× | 1.006× | 1.201× |
| 1000 / sparse | 1.000× | 1.100× | 1.055× | 1.211× |
| 1000 / dense | 1.000× | 1.120× | 1.033× | 1.192× |

![Training versus inference](../../artifacts/benchmarks/paired-pipeline-20261203/training-overhead.png)

These core cases perform no model-update work. At 1 ms/sample, 1k windows retain
about 10–12% overhead and 5k windows about 1–6%. At 20k, the cap-related allocation
loss raises the overhead back to about 19–21%.

### Larger payloads and service-cost controls

| Control | Main time | Current time | Speedup |
|---|---:|---:|---:|
| 2,048 bins, 100 µs/sample, W1k, 400k samples | 142.28 s | 13.29 s | 10.70× |
| 8,192 bins, 100 µs/sample, W1k, 160k samples | 216.72 s | 9.42 s | 23.00× |
| 8,192 bins, 100 µs/sample, W5k, 160k samples | 43.26 s | 7.17 s | 6.03× |
| Fixed CPU work, W1k, 800k samples | 59.15 s | 27.68 s | 2.14× |
| Fixed CPU work, inference, 800k samples | 17.25 s | 17.08 s | 1.01× |
| 2% × 5 ms sample stragglers, W1k, 160k samples | 12.35 s | 5.93 s | 2.08× |
| Same stragglers, W20k, 160k samples | 3.11 s | 3.12 s | 1.00× |

Fixed CPU work is 100,000 arithmetic iterations/sample, not a wall-clock spin.
The straggler timings include different sample costs but identical scientific
values. The large-layout gains must not be extrapolated directly to NLO: the
real integrand has substantial and variable evaluation work.

In the matched small-layout transport control, current's JSON inference takes
12.97 s versus 5.78 s with binary output; training takes 16.10 s versus 7.62 s.
The baseline/current difference for JSON inference is inconclusive across the
two pairs. Variable-weight payloads also improve: dense W5k takes 7.54 s current
versus 13.93 s main natively, and 8.67 versus 14.97 s through binary process output.

The sampler-blocking control behaves as expected. With 80 updates, a 10 ms delay
adds 0.805 s of measured blocking and changes current's task time from 6.76 to
7.56 s. A 100 ms delay adds about 8.013 s and produces 14.86 s total. This separates
known model blocking from the protocol overhead present with no-op feedback.

## Where the window time goes

Traces use buffered per-process files and the host monotonic clock, not database
writes. Missing core events or dropped events reject a trace. The matched
trace-on/off controls show no consistent slowdown beyond the observed spread;
small percentage overhead remains unresolved. Primary comparisons are untraced.

For uniform values-only work at 100 µs/sample and W1k, the first traced repetition
has this mean timeline after excluding the initial window:

| Last-finishing evaluator's timeline | Main | Current |
|---|---:|---:|
| Generation | 0.033 ms | 0.028 ms |
| Dispatch before its first evaluation | 24.29 ms | 7.15 ms |
| Its evaluation work | 13.81 ms | 12.78 ms |
| Gaps between its packets | 1.44 ms | 0.99 ms |
| Last evaluation to feedback | 26.28 ms | 2.86 ms |
| Feedback callback | 0.001 ms | 0.001 ms |

These columns partition a window; they do not add overlapping asynchronous
timers. Prefetched-tail holding is negligible here. This uniform case therefore
does not justify a general prefetch restriction. The older
[prefetch study](2026-10-01/prefetch-removal/README.md) found that a blanket
peer-fairness restriction hurt inference.

The dashboard compute timer is also not total process CPU. In one complete
current sparse W1k run, it reports 1.9% compute busy, while `/proc` reports about
26% of one CPU across the sampler's threads, with 97.9% task coverage. Serialization
and decoding can consume CPU inside paths classified as I/O. Process CPU, elapsed
operation time and time blocked on model feedback answer different questions.

## Fixed-input NLO replay

A native Havana capture evaluated and saved 40,000 points, discrete choices and
integration weights from the copied NLO state. The state has 74 histograms and
6,243 bins. Replay uses those exact points through a process sampler, with
inference or explicit training barriers and no model updates. The selected child
is pooled; the fixture rejects stratified input rather than discarding assignments.

The vector control creates no histogram accumulator and returns no observable
bundle. It retains the same real training projection. Its default moment order is
two; the full accumulator keeps four. Mean, absolute sum, squared sum and counts
are compared across output modes; higher moments are compared within like modes.
The integral is also checked against the independent capture's feedback sum.

Eight-worker comparisons cover inference and W1k/W5k/W20k. A focused 19-worker
comparison covers inference and W5k, matching the original concurrency.
These are Havana-generated fixed inputs, not the original neural proposal's
training trajectory. They test protocol/allocation effects for a fixed physical
workload, not learning quality or heavy model checkpoints.

The eight-worker cohort is complete: two repetitions per case, all with the same 40k inputs.

| Output / mode | Main time | Current time | Speedup |
|---|---:|---:|---:|
| values / inference | 85.08 s | 86.00 s | 0.989× |
| values / w1000 | 121.29 s | 143.01 s | 0.848× |
| values / w5000 | 111.57 s | 110.85 s | 1.006× |
| values / w20000 | 112.98 s | 95.25 s | 1.186× |
| full / inference | 110.20 s | 99.04 s | 1.113× |
| full / w1000 | 131.62 s | 155.66 s | 0.846× |
| full / w5000 | 127.05 s | 116.14 s | 1.094× |
| full / w20000 | 109.85 s | 96.63 s | 1.137× |

The W1k regression repeats with both output types. In the first values-only pair,
current produced 641 packets versus main’s 1,277. Its reported evaluator time
was lower (647 versus 686 summed seconds), yet wall time was longer (136 versus
116 seconds). Main’s evaluator telemetry covers 39,936/40,000 samples; current
covers all samples. This points toward work distribution and window tails rather
than extra sampler computation.

Identical points do not guarantee identical evaluation elapsed time: assignment,
locality and host scheduling still matter. Main’s full-inference repetitions used
742 and 324 packets and took 128 and 93 seconds. Automatic sizing therefore needs
to be reported alongside the timings; these differences cannot all be assigned
to external load. Full-minus-vector time is not an isolated serialization timer.

The 19-worker cohort is also complete. These trials include tracing on both arms;
they use the same saved stream, with a separate fixed CPU allocation.

| Output / mode | Main time | Current time | Speedup |
|---|---:|---:|---:|
| values / inference | 44.81 s | 45.79 s | 0.979× |
| values / w5000 | 44.92 s | 44.75 s | 1.004× |
| full / inference | 48.34 s | 43.53 s | 1.110× |
| full / w5000 | 62.38 s | 58.92 s | 1.059× |

Values-only training is effectively tied at 19 workers. Full-output training
improves modestly, about 6% in the two-pair mean. Inference ranges are broad; the
full-output inference pairs disagree on the direction of change, so the mean
alone does not establish a reliable gain.

After excluding each initial window, the traced NLO windows show:

| W5k, 19 workers | Main values | Current values | Main full | Current full |
|---|---:|---:|---:|---:|
| Packets/window | 76 | 38.6 | 76 | 44.6 |
| Window time | 4.192 s | 4.089 s | 6.100 s | 5.576 s |
| Total evaluation time / 19 | 3.347 s | 3.257 s | 4.381 s | 4.200 s |
| Busiest worker’s evaluation time | 4.100 s | 4.044 s | 5.305 s | 5.517 s |
| Last evaluation to feedback | 18.8 ms | 3.7 ms | 473.3 ms | 4.7 ms |

The result path is substantially faster, especially with observables. Current
nevertheless leaves about 1.32 s between average and busiest-worker evaluation
work in the full-output case. No single packet exceeds 85% of the average work
share in these measured current windows. That supports finer distribution as a
candidate; it does not promise that perfect balance is attainable.

The same input stream removes proposal-distribution differences, but automatic
packetization, locality, startup and host scheduling still affect elapsed time.
These short-task ratios should not be extrapolated directly to the original
10M-sample neural-model run.

[Eight-worker ranges](../../artifacts/benchmarks/paired-pipeline-20261203/nlo-replay/report.md) ·
[19-worker ranges](../../artifacts/benchmarks/paired-pipeline-20261203/nlo-replay-19/report.md).

## Further changes to evaluate

### 1. Choose complete worker rounds under the effective packet cap

This has the clearest evidence. In the traced 1 ms/sample, W20k control, current
uses 20 packets at cap 1,024 and takes 3.140 s per steady window. Average work per
worker is 2.530 s, but the busiest worker receives 3.111 s. Raising the cap to
2,048 permits 16 packets and reduces steady windows to 2.566 s, with busiest-worker
work of 2.536 s. Main uses 32 packets and takes about 2.65 s at either cap.

A candidate policy would choose a whole number of worker rounds while honoring
the cap—for example 24 packets of about 834 samples under a 1,024 cap. It should
also honor explicit fixed-size overrides and the useful-work floor. More packets
add overhead, so this is a candidate to test, not an instruction to maximize count.

### 2. Size variable-cost windows for completion time, not just packet count

The existing policy already chooses two or four rounds using normalized timing
variability. The NLO regression shows that this decision is insufficient: fewer
packets can reduce serialization work while increasing the last worker’s load.
Test more balancing opportunities for expensive variable work, while retaining
large packets for cheap work where dispatch dominates. Use observed window tails
and packet overhead in addition to the current variability threshold.

The synthetic straggler trace supports this distinction. For W1k, current has
12.8 ms of average evaluation work per worker but 22.8 ms on its busiest worker;
windows take 37.3 ms. Unlike the uniform case, some prefetched work is also held
at the tail. A general prefetch restriction is not justified by these data.

### 3. Feed timing information into tuning before producing the next draw

This is a source-based candidate, not a measured ablation. Current delivers
feedback and calls `produce` before `merge_ready_accumulators`, where evaluation
cost observations are currently applied. The slow final packet—or an ordered
suffix behind it—can therefore close a window before its timing enters the next
sizing decision. `PreparedBatch` already carries size and evaluation time; those
observations could be applied once before production without waiting for heavy
accumulator decoding. Completion counts must still follow successful merging,
and checkpoint ordering must remain unchanged.

Also test limiting how much of an already generated draw is assigned to packets
at once. This can retain efficient large sampler draws while allowing later
packets to use newer cost estimates. It trades database backlog for a retained
generation buffer and must preserve feedback order and checkpoint recovery.

### 4. Address startup distribution separately from steady scheduling

At cap 2,048, current’s first traced windows took 3.55–3.94 s while later windows
averaged 2.566 s. In one first window, unstarted prefetched work overlapped idle
workers for 1.26 s; later windows had none. This explains much of the apparent
residual in the short whole-task cap control.

Evaluate earlier evaluator-context preparation or a bounded initial-distribution
rule. Do not block indefinitely on an unavailable peer. Preserve notification
coalescing and test large pools: the earlier wakeup study found a broadcast herd
when every bundle notified every evaluator. Startup improvements matter most for
short tasks and newly assigned workers, not a whole long-running training job.

### 5. Keep cost attribution and output controls explicit

Expose callback busy time separately from codec work, database waits, process CPU
and evaluator imbalance. The measured 1.9% compute/26% process-CPU example shows why
one sampler percentage cannot settle the bottleneck question.

Where training histograms are unnecessary, the existing vector accumulator avoids
their construction and transport. Preserve the training projection when selecting
it, and choose the required moment order explicitly. This is a workload choice,
not a replacement for fixing allocation or a promise of a particular speedup.

I would implement the cap-aware partition first, then test timing-update placement
and variable-cost round selection against both the synthetic matrix and fixed-input
NLO. Prefetch and startup changes should follow the specific traced failure mode.

## Earlier findings and validation

The [original investigation](training-pipeline.md) found that run #82 used 19
evaluators, 5k windows and requested fixed packets of 200, which the old training
cap reduced to about 66. Evaluator utilization was about 32% in training versus
91% in inference, while steady feedback occupied about 4% of elapsed time.
A full result occupied about 1.27 MB of JSON per packet.

The first implementation (`aa7b0af2`) improved NLO training from roughly 2k to
3.7–4.7k samples/s, with inference around 6.3k unchanged. The subsequent comparison
against `aa7b0af2` established large cheap-Symbolica gains but not a uniform
additional NLO gain. Model-10 counter lanes were then replaced by on-demand
counts in model 11. The [first synthetic pass](synthetic-pipeline-20261203.md)
identified cheap-window overhead and the cap-sensitive partial worker round.
This report compares the consolidated branch with main, not just that last change.

The complete synthetic cohort contains 347.52M accepted samples and 23.87
allocated core-hours. All 328 trials passed sample/integral checks and cleanup;
654,006 cross-run moment comparisons and histogram layouts pass. The largest
scaled numerical difference is 5.83e-15. All 48 traced trials have complete core events with no dropped-event reports.
The additional 48 NLO and 20 targeted trials also passed their planned checks.
Shared NLO moments match across full/vector modes and the real integral matches
the standalone capture. The 160 original copied state files retain their hashes;
the only addition is a log created during capture. Runtime binaries, migrations
and the replay stream retain their frozen hashes.

Both builds passed all-feature/all-target Clippy. Current passed 470 library
tests and baseline 454, with three existing ignored tests each. All 59 benchmark
Python tests pass. The broader pre-existing CI/recovery results are linked from
the earlier implementation report; this pass adds no scheduling policy changes.

One in-progress baseline sparse W1k attempt was interrupted to increase the
observer timeout from 10 to 30 minutes. Both arms of that pair were excluded and
restarted together. Its stopped private instance and the completed counterpart
are preserved in `excluded/`; no incomplete result enters the comparison.
Calibration pilots are separate. Shared-host outliers in completed trials remain
in the tables. Two repetitions do not provide narrow confidence intervals.

## Evidence and reproduction

The complete verification records 396 accepted trials, 352.64M samples and 37.51
allocated core-hours. Pilots, capture and the interrupted attempt are excluded
from those totals. All private services and workers stopped; the process-CPU
observer also stopped.

- [All paired comparisons](../../artifacts/benchmarks/paired-pipeline-20261203/analysis-tables.md)
  and [CSV](../../artifacts/benchmarks/paired-pipeline-20261203/comparison.csv).
- [Frozen baseline](../../artifacts/benchmarks/paired-pipeline-20261203/inputs/main/manifest.json)
  and [current](../../artifacts/benchmarks/paired-pipeline-20261203/inputs/current/manifest.json)
  binaries, source archives, migrations and hashes.
- [Combined verification](../../artifacts/benchmarks/paired-pipeline-20261203/verification-all.json)
  and [final input hashes](../../artifacts/benchmarks/paired-pipeline-20261203/final-input-verification.json).
- [Scientific/cleanup verification](../../artifacts/benchmarks/paired-pipeline-20261203/verification.json),
  [trace records](../../artifacts/benchmarks/paired-pipeline-20261203/traces.json),
  [CPU-use coverage](../../artifacts/benchmarks/paired-pipeline-20261203/process-usage-summary.json).
- [Replay capture](../../artifacts/benchmarks/paired-pipeline-20261203/replay-inputs/capture-verification.json)
  and [excluded calibration attempt](../../artifacts/benchmarks/paired-pipeline-20261203/excluded/timeout-calibration.json).
- [Testing kit](../../benchmarks/synthetic/README.md),
  [paired runner](../../benchmarks/synthetic/paired.py),
  [replay runner](../../benchmarks/synthetic/replay_suite.py),
  [trace analysis](../../benchmarks/synthetic/trace_report.py).

The [targeted trace comparisons](../../artifacts/benchmarks/paired-pipeline-20261203/targeted-traces/report.md)
retain the cap, straggler and large-layout controls.

All branches and results are local. Saved cards describe the actual caps and
worker allocations; the manifests identify the measured revisions even though
reporting helpers were refined during collection.
