# Guided scheduling with a window-relative minimum — 4 December 2026

The 5% floor is implemented and tested in the experimental scheduler. It removes
the single-sample tail and reduces the measured NLO packet count from 74 to 49.
It did **not** improve NLO task time in these comparisons, so production defaults
remain unchanged.

The revised experimental rule sets a sample-count floor to 5% of one evaluator's
share of the **full training window**. It rounds up and retains the existing
time-based floor for very cheap work:

```text
share_floor = ceil(0.05 * full_training_window_samples / active_evaluators)
time_floor  = ceil(min(target_batch_eval_ms, 2 ms) / observed_ms_per_sample)
minimum     = max(share_floor, time_floor)
```

The guided factor remains 2. Packet caps, original draw boundaries, the startup
probe and a final remainder take precedence. Inference sizing is unchanged.
The percentage uses the full window rather than its remaining samples, so this
part of the floor does not shrink as the window drains. It is not based on the
entire multi-window task's sample budget.

The evaluator count is the current cached active count. With a fixed count, the
percentage floor is constant throughout the window; changing the fleet size
changes the per-worker share. The time-based part can still adapt to measured
costs. Explicit fixed-size overrides bypass this automatic policy.

Sizing examples, verified by tests, for work where the share floor dominates:

| Window | Evaluators | Minimum | Packets | Final packet |
|---|---:|---:|---:|---:|
| 1,000 samples | 8 | 7 | 49 | 7 |
| 5,000 samples | 10 | 25 | 65 | 12 |

The 1,000-sample example previously used 74 guided packets. The revised sequence
ends with fifteen packets of seven samples, with no single-sample tail. The
5,000-sample example has nineteen 25-sample tail packets and one final 12-sample
remainder.

The full window size is retained across partial sampler draws and new recovery
checkpoints. Between draws, incomplete-window metadata must not be omitted from
the checkpoint just because no samples remain locally buffered. Older snapshots
without this metadata use the available draw's remaining-window declaration.
Tests cover partial draws, checkpoint restoration, new windows and inference.

## Measurements

Each case has two repetitions per policy, reversing policy order for the second
repetition. All policies use the same frozen executable, compiler, CPU placement
and input data. Both guided variants disable training input prefetch; the
retained current policy keeps it. Only the minimum changes between the two
guided arms.

| Case | Current policy | Previous guided floor | Guided with 5% floor |
|---|---:|---:|---:|
| NLO, vector only, 40k samples | 67.803 s | 63.153 s | 70.314 s |
| NLO, full observables, 40k samples | 66.657 s | 66.239 s | 67.960 s |
| Uniform 1 ms/sample, 160k samples | 22.569 s | 22.914 s | 22.837 s |

All measured windows contain 1,000 samples, with eight evaluator processes.
Relative to the previous guided rule, the new floor averaged **11.3% slower for
vector NLO**, **2.6% slower for full-output NLO**, and essentially tied for the
short guard. Relative to the retained production policy, it was 3.7%, 2.0% and
1.2% slower respectively.

Those percentages include changing evaluator elapsed time as well as scheduling.
For example, the vector comparison's average evaluation work per worker rose
from 1,304.8 to 1,434.0 ms/window. Assignment, locality and other activity on the
shared host can affect that measurement. It would be incorrect to attribute the
entire 11.3% task-time change solely to the floor.

The load-balancing tradeoff is visible separately:

| Steady NLO measurement | Previous guided, vector | 5% floor, vector | Previous guided, full | 5% floor, full |
|---|---:|---:|---:|---:|
| Packets/window | 74 | 49 | 74 | 49 |
| Busiest worker / average evaluation work | 1.009 | 1.032 | 1.011 | 1.032 |
| Window time beyond average evaluation work | 37.7 ms | 73.0 ms | 41.0 ms | 72.2 ms |

The new floor saves **33.8% of packets versus the previous guided rule**, or
60.8% versus the measured 125-packet production policy. It also leaves larger
pieces of work at the end. The resulting increase in imbalance offsets the
saving in packet operations in these tests. The time beyond average evaluation
work includes scheduling and imbalance; it is not a pure CPU-overhead timer.

The short guard uses about 49 packets/window with the new floor instead of about
66 with the old guided floor. A few startup windows use 43 packets while the
cached evaluator count settles, so its reported average is slightly below 49.
The prior 100 µs/sample guard was not repeated: at that cost its approximately
20-sample time floor already exceeds the proposed seven-sample share floor.

The NLO process sampler replays the same captured points and weights and performs
no model update. These measurements concern packet allocation and protocol;
they do not measure neural optimization or convergence. Task times include
initialization/final publication; window statistics omit the first window.

[NLO raw comparisons](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/nlo/report.md),
[short-window guard](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/short/report.md),
[aggregated timings](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/analysis.json).

## Implementation and validation

The percentage is configurable in the experimental executable through
`GAMMABOARD_BENCH_GUIDED_MIN_PERCENT`; `5` selects this candidate and `0` retains
the preceding guided floor. It is not a production run-card setting. The test
runner selects it with the `guided2min5-demand` arm.

The implementation is saved as
[guided-floor-experiment.patch](/shared/codex-2/nfink/gammaboard/benchmarks/synthetic/guided-floor-experiment.patch).
It includes the earlier guided experiment and applies directly to `cf423e10`;
apply it instead of, rather than on top of, the earlier experiment patch.
The [runner](/shared/codex-2/nfink/gammaboard/benchmarks/synthetic/guided.py) and
[tests](/shared/codex-2/nfink/gammaboard/benchmarks/tests/test_guided.py) retain the
corrected counterbalanced ordering from the preceding study.

Validation passed:

- 483 Rust library tests, with three existing tests ignored; the release
  workspace build with all features; and 62 Python benchmark tests.
- All **18 trials, 1.44M samples and 2.25 allocated core-hours** passed sample,
  moment, histogram-layout, feedback-accounting and cleanup checks. Across
  cohorts, 94,165 moment comparisons had a largest scaled difference of
  **9.72e-15**.
- All 23,484 packets in the new-floor trials respected the sample floor or an
  allowed probe/final-remainder exception. The traces also preserve original
  window boundaries and exact sample totals.
- Frozen executable/source/migration hashes, the captured stream and all 160
  copied state files remained unchanged. Formatting and patch-application checks
  passed.

Production Rust files were restored after freezing the experimental build.
The live 8081/5401 instance and clean baseline worktree were preserved; all private
benchmark instances stopped. Nothing was pushed or deployed.

[Verification](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/verification.json),
[integrity and cleanup](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/integrity-cleanup.json),
[frozen manifest](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/inputs/experiment/manifest.json).

The rule now expresses the proposed minimum directly and avoids a shrinking
tail floor. These results do not justify making 5% the production default on
performance grounds. The [preceding study](/shared/codex-2/nfink/gammaboard/docs/benchmarks/guided-scheduling-20261204.md)
retains the earlier findings and limitations.

## Summed-function-map follow-up

The [paired evaluator-method comparison](summed-function-map-20261204.md) repeats
the NLO cases with both `SingleParametric` and `SummedFunctionMap`. The generated
state already contains both variants. The summed evaluator substantially reduces
evaluation cost; the 5% floor still reduces packet count but has mixed timing
results. That comparison also records a separate misbinning-mitigation histogram
discrepancy and a focused reproducer.
