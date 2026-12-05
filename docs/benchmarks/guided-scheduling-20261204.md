# Guided training scheduling — 4 December 2026

**Guided scheduling improves worker balance, but this version is not a reliable
replacement for the current policy.** The selected candidate uses guided factor
2 and disables speculative input prefetch for training. In the final
counterbalanced pairs it was 2.3% slower for vector-only NLO output and averaged
2.9% faster with full observables, with the two full-output pairs favoring
opposite policies. Cheap training regressed substantially.

The experiment completed **48 trials, 4.8M samples and 5.64 allocated core-hours**.
Scientific-output, draw/feedback accounting and cleanup checks passed. Production
Rust sources and defaults remain unchanged at `cf423e10` on
`codex/training-pipeline-performance`. The experimental implementation is saved
as a patch and a frozen executable.

## Final comparisons

“Current” is the retained performance branch's automatic 2/4/16-round policy,
with input prefetch. “Guided” is factor 2 without speculative training input
claims. Both arms use the same executable and instrumentation. Every row below
has two repetitions of each arm, with policy order reversed for the second
repetition.

| Workload | Current task time | Guided task time | Guided change |
|---|---:|---:|---:|
| NLO, vector only, 40k samples | 62.799 s | 64.235 s | 2.3% slower |
| NLO, full observables, 40k samples | 70.914 s | 68.842 s | 2.9% faster; mixed pair directions |
| Uniform 100 µs/sample, 160k samples | 3.641 s | 4.281 s | 17.6% slower |
| Uniform 1 ms/sample, 160k samples | 22.467 s | 22.992 s | 2.3% slower on average |
| Variable cost: 2% of samples cost 5 ms, 160k samples | 5.231 s | 5.022 s | 4.0% faster |
| Inference control, 100 µs/sample, 400k samples | 5.513 s | 5.455 s | Approximately unchanged |

Training windows contain 1,000 samples; all trials use eight evaluators. Inference
does not activate either experimental policy change, so its small mixed-direction
difference is measurement variation, not an inference optimization.

The NLO vector pairs were **65.355 → 66.747 s** and **60.242 → 61.723 s**: both
favored current. The full-output pairs were **68.487 → 70.577 s** and
**73.342 → 67.108 s**. Their average is encouraging, but two pairs with this spread
do not establish a dependable full-output speedup.

Task time includes initialization and final publication. Excluding the first
window, NLO vector windows averaged **1,331.6 → 1,342.2 ms** and full-output
windows **1,528.8 → 1,489.0 ms**. Startup alone therefore does not explain the
final vector regression.

Raw reports: [counterbalanced NLO pairs](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/balanced/report.md),
[synthetic and inference guards](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/controls/report.md).

## What improved, despite the mixed task times

The NLO candidate creates **74 packets per steady window instead of 125**, a
40.8% reduction. Larger packets appear first and their sizes decrease toward the
end of the window. Sampler draw and feedback groups remain unchanged.

| Steady NLO measurement | Current, vector | Guided, vector | Current, full | Guided, full |
|---|---:|---:|---:|---:|
| Packets/window | 125 | 74 | 125 | 74 |
| Busiest worker / worker-average evaluation time | 1.046 | 1.007 | 1.048 | 1.007 |
| Total evaluation time / 8 | 1,244.4 ms | 1,308.4 ms | 1,419.2 ms | 1,448.2 ms |
| Window time beyond that average | 87.2 ms | 33.8 ms | 109.5 ms | 40.8 ms |

The reduction in imbalance is consistent. However, **window time minus average
evaluation work is not a direct measurement of protocol CPU overhead**. It
includes uneven allocation, dispatch, publication and feedback waits. Evaluation
elapsed time also changes with assignment, locality and shared-host conditions.
In the vector comparison, higher observed evaluation work offsets the smaller
scheduling gap. We should not translate the entire gap reduction into an
equivalent throughput gain.

For cheap work, guided sizing produced about **34 packets/window instead of 16**
at 100 µs/sample, and **66 instead of 16** at 1 ms/sample. Current already balances
these uniform short windows well. Additional claims, evaluator invocations and
result submissions cost more than the declining sizes save.

The variable-cost synthetic case benefited: its busiest/average ratio fell from
**1.757 to 1.504**, and steady window duration fell from **30.42 to 28.00 ms**.
Its total-task improvement was smaller because startup/publication are included.

## Prefetch and coarse guided packets

The concern about reserving large early packets was borne out. With guided factor
2, prefetch let a worker hold an active coarse packet and another coarse packet
behind it.

| Two-repeat measurement | Uniform + prefetch | Uniform, demand only | Guided 2 + prefetch | Guided 2, demand only |
|---|---:|---:|---:|---:|
| Vector task time | 67.736 s | 66.401 s | 75.385 s | 70.315 s |
| Full-output task time | 72.551 s | 71.737 s | 74.186 s | 70.255 s |
| Vector tail with unstarted reserved work | 20.9 ms | <0.01 ms | 96.3 ms | <0.01 ms |
| Full-output tail with unstarted reserved work | 13.6 ms | <0.01 ms | 108.4 ms | <0.01 ms |
| Full-output busiest/average work | 1.047 | 1.035 | 1.103 | 1.007 |

The initial guided-2/prefetch screen had about 152 ms/window of tail reservation.
Finer guided factors 4 and 8 had little such holding in that screen. This supports
treating packet sizing and reservations together; it does not establish that
prefetch should be disabled for all training workloads.

“Demand only” retains claims when idle, asynchronous submission of the previous
result, and sampler-side result fetching/decoding. Its training work-notification
readiness target is one packet per evaluator instead of two. Inference retains
prefetch.

The four-arm cohort repeated each case in the same policy order; its timing
comparisons have the order limitation described below. The reservation traces
provide the direct evidence for this mechanism.

## Input decoding

New trace spans separate SQL claim/transfer from Rust input decoding. In the
final NLO pairs, binary input decoding averaged **8–10 µs per successful packet**.
SQL claim/transfer averaged approximately **0.56 ms per attempt without training
prefetch**, versus **1.31–1.34 ms with it**.

SQL averages include empty claims and query/transfer waits; they are not pure
database CPU measurements or matched successful-claim latencies. Timings can
overlap evaluation. Nevertheless, decoding is much smaller than the claim path
here. A shared decoded-input cache would not remove the main exposed claim delay.
A remote database link was not tested.

## Candidate implementation

For automatic training, each new packet is approximately:

```text
ceil(remaining_unpacketized_window_samples / (factor * active_evaluators))
```

The current duration-based target remains the upper bound. The useful-work floor
is `ceil(min(target_batch_eval_ms, 2 ms) / observed_ms_per_sample)`, with a
16-sample fallback before a timing estimate exists. Packets are clipped to the
remaining original draw. In the expensive NLO case the useful-work floor is one
sample.

Size is recalculated for every slice, but slices are collected before one queue
ingestion, preserving insertion bundles. The existing 100-packets-per-tick limit
remains. This prepares the descending sequence ahead of claims; it does not move
slicing into PostgreSQL or introduce a shallow-backlog limit. Workers still claim
available packets dynamically.

Initial probing, explicit fixed sizes, draw/feedback boundaries and inference
sizing are unchanged. There is no database schema or process API change.
Environment switches select the experimental policies only in the frozen test
executable; they are not production settings.

- [Experimental Rust patch](/shared/codex-2/nfink/gammaboard/benchmarks/synthetic/guided-experiment.patch)
- [Comparison runner](/shared/codex-2/nfink/gammaboard/benchmarks/synthetic/guided.py)
- [Runner-order regression tests](/shared/codex-2/nfink/gammaboard/benchmarks/tests/test_guided.py)
- [Current pipeline explanation](/shared/codex-2/nfink/gammaboard/docs/sampler-to-evaluator-pipeline.md)

## Screening and the ordering correction

The initial screen used one vector-only NLO trial per policy:

| Policy | Prefetch task time | Demand-only task time | Steady packets/window |
|---|---:|---:|---:|
| Current uniform policy | 68.440 s | 63.912 s | 125 |
| Guided factor 2 | 71.674 s | 61.764 s | 74 |
| Guided factor 4 | 68.925 s | 67.449 s | 128 |
| Guided factor 8 | 63.818 s | 73.176 s | 214 |

Factor 2 without prefetch was selected for fewer packets and good load balance.
Its initial approximately 10% task-time improvement did **not** reproduce in the
subsequent vector comparisons. Factors 4 and 8 remain screening observations,
not ruled-out alternatives or confirmed winners.

The first 16-trial confirmation driver reversed both the case list and the arm
list using the traversal index. With two cases, those reversals canceled for
each case, leaving its policy order unchanged across repetitions. Sample/results
checks remained valid, but the intended counterbalancing was missing.

The corrected driver uses the original case index and has a regression test for
odd and even case counts. The final eight NLO trials and sixteen guards use that
corrected ordering. No completed trial was discarded as an outlier. The original
driver is preserved with the frozen executable; the corrected driver and its
hashes are recorded separately.

Evidence: [screen](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/screen/report.md),
[four-arm confirmation](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/confirmation/report.md),
[aggregated measurements](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/analysis.json).

## Scope and validation

NLO trials replay the same 40,000 captured points and weights, using the existing
copied state with 74 observables. The process sampler performs no model updates;
these tests isolate allocation and protocol, not neural training convergence or
optimizer time. Synthetic guards use the unit evaluator and native synthetic
sampler.

Each trial owns a fresh private database and uses the same pinned physical CPUs.
Measurements are serial, without overlapping builds or database tests from this
study. Other users' activity on the shared host remains outside our control.
Task times include startup and final publication; steady-window statistics
exclude the first draw/window.

Validation passed:

- 108 Rust runner tests and an all-feature release workspace build for the
  experimental executable.
- 61 Python benchmark tests, including the counterbalancing regression tests.
- All 48 trial sample-count, moment, histogram-layout, feedback-accounting and
  cleanup checks. Across cohorts, 207,277 moment comparisons had a largest scaled
  difference of **8.10e-15**.
- Frozen input/executable/source hashes, the captured stream, and all 160 files in
  the copied benchmark state remained unchanged.
- Formatting/whitespace checks. Production Rust, Cargo manifests and migrations
  match the starting revision; the frozen main-baseline worktree remains clean.

All private instances stopped. The live 8081/5401 instance remained running.
Nothing was pushed or deployed.

[Combined verification](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/verification.json),
[input integrity](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/integrity.json),
[frozen build manifest](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-scheduling-20261204/inputs/experiment/manifest.json).

## Recommendation

Keep the current production policy for now. Declining packet sizes help
distribute variable work, and long speculative reservations can defeat coarse
guided sizing. But applying this candidate to every training window adds
avoidable work for cheap integrands and has not improved the expensive
vector-only case.

A next candidate should preserve the existing cheap/uniform-window policy and
choose a tail size using measured packet overhead, rather than assuming the
current 2 ms useful-work floor is sufficient. Gating would avoid the cheap-case
regressions; it would not by itself resolve the NLO vector regression. A focused
comparison is needed before replacing the retained implementation.

The [5% window-relative floor follow-up](/shared/codex-2/nfink/gammaboard/docs/benchmarks/guided-floor-20261204.md)
tests a minimum based on a worker's share of the full training window. It removes
the single-sample tail but does not improve NLO task time in those comparisons.
