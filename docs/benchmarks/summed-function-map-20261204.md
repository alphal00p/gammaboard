# NLO evaluator method and guided scheduling — 4 December 2026

Switching the existing NLO state to `SummedFunctionMap` improved task time by
**4.23× with vector-only output** and **3.45× with full observables** under the
current batching policy. No state regeneration was necessary.

Guided scheduling also helped steady-window time with the faster evaluator.
The 5% floor reduced guided packet counts from about 66 to 49, but its timing
benefit remained mixed: it was slower than the earlier guided floor with full
observables. Production scheduling defaults are unchanged.

The comparison exposed a reproducible histogram discrepancy when misbinning
mitigation is enabled. Disabling mitigation for the five affected histograms
removed it. This finding is preserved separately below; no GammaLoop code was
changed or further GammaLoop tracing performed.

## Task timings

Each entry is the mean of two repetitions, with reversed order. Every task has
40,000 identical points, 1,000-sample training windows and eight evaluators.
These are NLO_OS graph-group-5 measurements, not a complete campaign benchmark.

| Output | Allocation policy | SingleParametric | SummedFunctionMap | Speedup |
|---|---|---:|---:|---:|
| Vector only | Current uniform + prefetch | 75.529 s | 17.875 s | 4.23× |
| Vector only | Guided, earlier floor | 72.769 s | 17.787 s | 4.09× |
| Vector only | Guided, 5% floor | 75.771 s | 17.183 s | 4.41× |
| Full observables | Current uniform + prefetch | 74.365 s | 21.586 s | 3.45× |
| Full observables | Guided, earlier floor | 67.666 s | 19.768 s | 3.42× |
| Full observables | Guided, 5% floor | 70.304 s | 20.894 s | 3.36× |

The corresponding steady-window speedups from changing evaluator method were
7.44–9.16× for vector output and 5.18–5.52× for full output. Task times include
about 4.5–5.7 seconds outside the first-generation-to-last-feedback interval,
plus warmup inside the first window. Steady-window statistics omit that first
window. This explains why the whole-task speedups are smaller.

The host is shared and only two repetitions were taken. For example, the vector
single-parametric/earlier-guided trials took 67.58 and 77.96 seconds. Raw records
retain every repetition; these differences are not treated as outliers.

## Scheduling with the summed evaluator

| Output | Allocation policy | Packets/window | Window time | Busiest/average evaluation work | Time beyond average evaluation work |
|---|---|---:|---:|---:|---:|
| Vector only | Current uniform + prefetch | 17.2 | 222.3 ms | 1.240 | 56.8 ms |
| Vector only | Guided, earlier floor | 66.0 | 195.1 ms | 1.034 | 29.7 ms |
| Vector only | Guided, 5% floor | 49.0 | 182.1 ms | 1.034 | 23.0 ms |
| Full observables | Current uniform + prefetch | 32.0 | 311.5 ms | 1.192 | 68.6 ms |
| Full observables | Guided, earlier floor | 66.1 | 266.4 ms | 1.026 | 33.0 ms |
| Full observables | Guided, 5% floor | 49.0 | 276.2 ms | 1.036 | 32.0 ms |

Automatic batching changes when evaluation becomes cheaper. The retained uniform
policy used 125 packets/window with single-parametric evaluation, but about
17 with summed/vector evaluation and 32 with summed/full evaluation. This is an
automatic-policy comparison, not a fixed-packet-size microbenchmark.

For summed/full output, the earlier guided rule improved task time by **8.4%**
and steady-window time by **14.5%** versus the current policy. Its task-time
improvement appeared in both repetitions. The average measured tail reservation
fell from 17.1 ms to approximately zero when training prefetch was disabled.
These arms change both allocation and prefetch; this comparison cannot separate
their individual contributions.

Adding the 5% floor reduced the guided packet count by about **26%** for the summed
evaluator. Compared with the earlier guided floor, it made full-output task time
**5.7% slower** and steady windows **3.7% slower**. For vector output it averaged
3.4% faster overall, but the direction of that task-time difference reversed
between repetitions. Its vector steady windows averaged 6.6% faster.

The time beyond average evaluation work includes both scheduling and imbalance;
it is not a pure protocol-overhead measurement. Evaluator elapsed work itself
also varies between arms on this shared host. Fewer packets remain a useful
property, but these results do not establish the 5% floor as the fastest choice
across workloads. The [earlier floor study](guided-floor-20261204.md) remains part
of that assessment.

## What changes between the methods

The NLO card already enables `generation.evaluator.summed_function_map = true`,
but selects `general.evaluator_method = "SingleParametric"` at runtime. The frozen
state contains both sets of compiled libraries. Regeneration is unnecessary for
this comparison.

Each arm loads the same frozen state and applies a read-only preprocessing command:

```toml
[evaluator.preprocessing]
read_only = true
commands = ["""set process string '[general]
evaluator_method = "SummedFunctionMap"'"""]
```

The control applies the identical command with `SingleParametric`. These are
benchmark-card overrides; the user's source card, deployed state and GammaLoop
code are unchanged. The state sums orientations, which permits both methods.
GammaLoop's summed-function-map path evaluates the generated orientation-sum
program; single-parametric evaluation handles the selected orientations through
its parametric program.

## Comparison design

- The same 40,000 captured points, discrete choices and sampler weights, replayed
  in 1,000-sample feedback windows with eight pinned evaluator workers.
- The same NLO_OS graph group 5 used in the preceding NLO tests. This is not a
  timing of every graph in the campaign.
- Vector-only output, with observable accumulation disabled, and full output
  with 74 histograms and 6,243 bins.
- Three allocation policies: current uniform policy with prefetch; guided factor
  2 with the preceding time floor and no training prefetch; guided factor 2 with
  the additional 5% per-worker share floor and no training prefetch.
- Two repetitions of every combination. Methods are adjacent within each policy;
  the second repetition reverses the order for each payload. All use the same
  frozen executable and CPU placement on the shared host.
- A fresh private database per trial. Task timings include initialization and
  final publication; steady-window summaries omit the first window.
- The sampler replays points and acknowledges feedback without training a model.
  These tests isolate evaluator and allocation behaviour, not training convergence.

Numerical comparisons check accumulator moments and histogram contents/layouts,
as well as the original captured integral. Input hashes, completed sample counts,
feedback completion and private-instance cleanup are checked separately.
The initial strict cross-method check stopped the run after eight trials because
of the histogram difference below. The comparison then resumed with unchanged
timed inputs and strict checks **within each method**, reporting the cross-method
failure separately. No tolerance was widened or failed observation excluded.
The original input manifest, failed check and verification-procedure change are
retained in the cohort directory.

## Observable discrepancy

The original full-output comparison differed in 15 of 18,815 checked moments,
confined to five histograms with misbinning mitigation enabled. Counts and layouts
agree. Changes transfer weight between neighbouring bins; each histogram total
agrees to the original comparison tolerance.

| Histogram | Largest absolute bin-sum change | Largest change / bin SE | Mitigated pairs: single / summed |
|---|---:|---:|---:|
| higgs_log_energy_050 | 1.421e-5 | 0.0660 | 1281 / 1272 |
| top_eta_050 | 2.269e-5 | 0.000724 | 1016 / 1013 |
| top_log_energy_050 | 2.286e-5 | 0.0000333 | 1801 / 1796 |
| top_pt_050 | 8.433e-6 | 0.0000824 | 537 / 536 |
| top_y_050 | 2.269e-5 | 0.000374 | 2849 / 2839 |

The SE comparison uses the bin's sample variance from the single-parametric run;
it describes the size of the difference relative to integration uncertainty, not
an independent statistical test between these highly correlated replays. Values
above are bin **sums**, before dividing by the 40,000 samples. The most affected
Higgs-energy bin changes by approximately 4.5% relative to its single-parametric
value, despite being only 0.066 SE apart.

Single-parametric evaluation escalated three points to quadruple precision;
summed-function-map escalated five. Neither reported NaNs or rejected unstable
points. Different escalation is expected for different evaluation programs.

A focused additional pair changed only `misbinning_max_normalized_distance` to
`0.0` for these five histograms. **All 18,815 checked moments then agreed** at the
original `rtol=1e-10, atol=1e-9` tolerance. This ties the observed discrepancy to
the mitigation path; it does not establish its underlying bug. No GammaLoop
tracing or code modification was performed. The main timing cohort retains the
original mitigation settings.

[Original bin differences](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/evaluator-methods/histogram-mismatches.json),
[mitigation-disabled check](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/misbinning-diagnostic/verification.json).

## Validation and artifacts

The main comparison completed 24 trials / 960,000 samples / 2.568 allocated
core-hours. The mitigation diagnostic added two trials / 80,000 samples / 0.211
allocated core-hours.

- All policies/repetitions agree strictly **within each evaluator method**:
  94,135 accumulator/histogram moment comparisons per method, plus the replay
  integral and full/vector common-moment checks. The largest scaled within-method
  difference was below 8.1e-15.
- Cross-method histogram equivalence remains explicitly failed with mitigation
  enabled. The extra mitigation-disabled pair passed all 18,815 checked moments
  using the original tolerance.
- Every trace covers the full sample budget. Every replay returned all 40,000
  feedback samples and finished without pending feedback.
- All 15,688 packets in the eight 5%-floor trials passed floor and window-boundary
  checks, covering 320 complete windows. Startup probes and final remainders are
  permitted exceptions; the nominal share floor is seven samples.
- All 64 Python benchmark tests passed, including checks that a cross-method
  failure stays visible and a within-method failure still stops validation.
- All 25 frozen build files, all 160 files in the original state manifest and
  the captured stream match their recorded hashes. A pre-existing capture log
  from December 3 lies outside the original state manifest and was retained.
- Private instances were removed and ports 4450/5850 released. The live
  8081/5401 instance remained available. Production Rust/Cargo/migrations and
  the frozen main-baseline checkout are unchanged.

The same frozen experimental executable was already built and validated in the
[5% floor study](guided-floor-20261204.md). This pass changed the comparison
harness and documentation, not production defaults or deployment cards.

[Detailed measurements](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/evaluator-methods/report.md),
[aggregated timing data](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/evaluator-methods/analysis.json),
[validation results](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/evaluator-methods/verification.json),
[input integrity and cleanup](/shared/codex-2/nfink/gammaboard/artifacts/benchmarks/guided-floor-20261204/evaluator-methods-integrity.json).

For another cohort with the same frozen inputs and environment:

```sh
python -m benchmarks.synthetic.guided \
  --output artifacts/benchmarks/guided-floor-20261204 \
  --name evaluator-methods-repeat \
  --arms uniform-prefetch,guided2-demand,guided2min5-demand \
  --evaluator-methods SingleParametric,SummedFunctionMap \
  --separate-method-references --payloads values,full --repeats 2
```

`--separate-method-references` preserves strict checks within each method and
reports cross-method differences separately. Without it, the runner stops on the
known cross-method histogram mismatch. The original stopped cohort manifest/log
and the subsequent verification-procedure change are retained for review.
