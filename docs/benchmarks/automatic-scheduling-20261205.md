# Automatic training scheduling — 5 December 2026

The selector is committed as **`faf8dc73`**. The consolidated suite and focused
controls completed **603 trials**, all passing numerical and protocol checks.
The primary matrix contains 486 trials; the other 117 are focused controls.

The selector helps uneven training work, while the much larger improvement over
main comes from the preceding pipeline changes. In the primary matrix, automatic
selection reduced task time by **14.5% with one slow worker**, **9.1% for 5k-window
stragglers**, and **6.7% for the 19-worker straggler case**, relative to `cf423e10`.
These are means of three repetitions, not guaranteed speedups for arbitrary runs.

For summed NLO with full observables and 1k windows, the means were **231.1 s on
main, 64.0 s on `cf423e10`, and 61.7 s with automatic selection**. Auto's measured
difference from `cf423e10` is 3.6%; the full change from main is 73.3%. NLO inference took 52.2 s
with the new build, so the training/inference ratio for this fixed-work case is
1.18, compared with 4.33 on main. Same-binary policy controls tied at about
62.8 s, so the incremental NLO selector benefit is within the measured variation.
No model optimization occurs in these tests.

Short tests also showed slower cases. The larger apparent regressions for dense
observables and uniform 5k training shrank to **0.4% and 0.9%** with longer budgets.
Symbolica inference changed direction when version order was reversed: +16.4%
in the first set, −26.5% in the second. The combined mean was 5.3% lower, but the
large spread prevents a stable performance conclusion. Every trial is retained.

## What was implemented

Set the run-level queue option under `[sampler_aggregator_runner_params.queue]`:

```toml
training_scheduling = "auto" # default; "regular" and "guided" are controls
```

Automatic selection begins with regular scheduling. After one warmup window,
three consecutive complete windows must satisfy all of these conditions:

- Average evaluation time is at least 4 ms per evaluator.
- The busiest evaluator spends more than 10% longer evaluating than the average.
- That excess is at least 5 ms.

The next window uses guided packets, starting at
`ceil(remaining_samples / (2 * active_evaluators))` and shrinking as work is
dispatched. The existing time floor remains:
`ceil(min(target_batch_eval_ms, 2 ms) / observed_ms_per_sample)`. Packet caps and
original generation boundaries still apply. There is **no percentage floor**.

Guided packets suppress speculative claims of the next input packet. Async result
submission and result preparation remain enabled. After twelve complete guided
windows, two regular windows probe whether imbalance has fallen below 5% or 5 ms,
or average useful work is below 4 ms. Both probes must be low to stay regular.
Successful balancing under guided scheduling alone does not switch it off.

Policy remains fixed across partial draws within a window. Changing queue settings,
window size or worker count restarts learning. Missing timings and incomplete
windows cannot establish a switch. The advisory history is bounded to 64 windows
and worker-count-sized timing maps; it is not checkpointed. Recovery starts learning
again without changing feedback ordering or checkpoint ownership.

The implementation reads the existing worker UUID with accepted results. It adds
no database query, counter, table or migration. Regular packets retain `GBQ4`;
guided packets use `GBQ5` with the same body and a no-prefetch meaning. Readers
accept both, but workers must use matching executables when guided packets exist.

Inference and explicit fixed evaluator batch sizes bypass the selector. Inference
continues using the existing batch-time target and size caps. Historical guided
patches remain archived for reproducibility; their rejected percentage-floor
experiment is not used here.

Relevant code: [selector](../../src/runners/training_schedule.rs),
[queue sizing](../../src/runners/queue.rs),
[dispatch and accepted results](../../src/runners/sampler_aggregator.rs),
[worker prefetch](../../src/runners/evaluator.rs), and
[queue wire format](../../src/compatibility.rs).
The [pipeline documentation](../training-pipeline.md#selecting-regular-or-guided-training-scheduling)
describes the settings alongside the earlier protocol changes.

## Versions and experimental controls

| Label | Measured source commit | Meaning |
|---|---|---|
| Main | `9725cc337b98775b6e4596da35f82bd0f054d65a` | Main at `36bd97a9`, plus the previously committed unit evaluator, tracing and measurement helpers |
| cf423e10 | `cf423e10a66b5db9c89228debb116f998643cc52` | Previous performance-branch implementation |
| Auto | `faf8dc73ae177d167854b24247238be328e535cf` | Automatic selector and guided packet support |

The main baseline is an instrumented main checkout, not the unmodified upstream
binary. Its extra commits supply equivalent workloads and timing evidence; they
do not backport the performance branch's scheduling or result pipeline. The main
advance to `36bd97a9` added the separate FastSecDec workflow.

All three application builds use release optimization, Rust 1.99.0, both backend
features, and GammaLoop revision `00d7f4c9bb39c17f9cf95a122c3219e55daccb98`.
Executables, worker binaries, clients, migrations and source archives are frozen
and hashed. Each trial uses its version's migrations in a fresh private database.
The benchmark framework is separately committed in `61e20451`, with the analysis
correction in `b148e46a` and longer-budget option in `bd8edbc5`.

The consolidated suite contains 54 cases: 32 core, 15 regression controls and seven
selector controls. All use automatic batch sizing. Core modes are inference and
fixed feedback windows of 1k, 5k and 20k samples. There is no adaptive training,
optimizer work or variable feedback-window policy.

| Fixture | Samples per primary trial | Input and output |
|---|---:|---|
| Summed NLO, vector/full | 200,000 each | Same frozen 40k-point stream repeated five times; `SummedFunctionMap`; vector mode requests no observable data |
| gg → HHH | 400,000 | Frozen 40k-point uniform stream repeated ten times; no observables |
| Symbolica | 1,000,000 | `1 + x*y + z²`; frozen 10k-point stream repeated 100 times |
| Uniform synthetic, 0/100/1000 µs | 2M / 400k / 160k | Native deterministic unit sampler and evaluator |
| Sample stragglers | 160,000 | Sample-keyed 2% probability of a 5 ms delay; invariant under packet splitting |
| CPU/large layout/entropy controls | 400k / 80k / 160k | Arithmetic work; 64 × 128 sparse bins; dense varying-weight payloads |
| Selector controls | 40,127–180,000 | 2/19 evaluators, one worker 4× slower, changing costs, partial draws/final windows |

Real-integrand fixtures use the fixed replay process sampler. The NLO source
stream was originally captured from Havana; neither live Havana adaptation nor
neural model training is measured. Repeated streams isolate protocol costs and
are not independent samples for convergence studies. NLO states are copied and
read-only; observable mitigation settings are identical across versions. The
separate evaluator-method discrepancy remains in the
[summed-function-map report](summed-function-map-20261204.md).

Each normal trial reserves eight evaluator CPUs, one sampler CPU and two CPUs for
infrastructure. Worker-count controls use the recorded subset of the same 22
physical CPUs. The 19-worker cases get the same larger database connection budget
on all versions. The host is an AMD EPYC 9754 shared machine: CPU placement is fixed,
but other users' work is not controlled. Load snapshots are retained.

Trials run serially. Three repetitions rotate version order; no simultaneous
builds or other owned measurements run on the trial CPUs. Task time includes
initialization and final publication. Steady-window time spans generation through
feedback, excludes the first window and a short final window, and groups partial
draws into their actual feedback window. Periodic checkpoints are disabled;
ordinary initial/final recovery work remains included. Publication intervals are
identical across versions.

## What the primary results establish

The previous pipeline improvements remain the dominant gain for short windows and
large observable layouts. With 1k NLO/full windows, sampler process-tree CPU time
fell from 128.8 s on main to 14.1 s on `cf423e10` and 14.8 s on Auto. Evaluator CPU
time was 557.6, 409.9 and 391.5 s respectively. These counters include owned
subprocesses and async threads, but exclude database/server CPU.

The selector's strongest incremental gains are load-balancing cases. It does not
enable guided scheduling just because an integrand is expensive. NLO/vector,
gg → HHH, Symbolica, uniform work and the packet-cap controls stayed regular in
the primary matrix. NLO/full with 1k windows used guided for 156 of 600 windows;
the 5k and 20k NLO/full cases stayed regular. Small time changes in those regular
cases cannot be attributed to a guided policy switch.

The transition fixture changes at samples 60k and 120k while maintaining 100 µs
mean requested work. In all three 1k-window trials, guided began at 63k and the
last return to regular occurred at 131k. The variable-phase window mean fell from
33.98 ms on `cf423e10` to 31.69 ms, but the following uniform phase rose from 23.27
to 24.34 ms while the selector waited for its next probe. Total task time was 7.9%
higher in this short case despite slightly faster overall steady windows. Time
outside those windows varied substantially; the full task result is retained.

The hold/probe design trades responsiveness for avoiding oscillation. It uses
imbalance as a proxy for likely benefit and does not directly measure the cost of
all extra queue operations. Guided scheduling is therefore selected conservatively.

## Forced-policy controls

These 72 trials use the **same `faf8dc73` executable**: three repetitions each of
forced regular, forced guided and automatic. Times are means; guided-window counts
sum all three automatic trials. This separates policy choice from build changes.

| Control | Regular (s) | Guided (s) | Auto (s) | Auto vs regular | Auto guided windows |
|---|---:|---:|---:|---:|---:|
| Uniform 100 µs, 1k | 8.705 | 9.908 | 8.629 | -0.9% | 0/1200 |
| Stragglers, 1k | 5.606 | 4.966 | 5.123 | -8.6% | 353/480 |
| Stragglers, 5k | 3.500 | 3.102 | 3.232 | -7.7% | 66/96 |
| Changing costs, 1k | 6.734 | 6.696 | 6.339 | -5.9% | 180/540 |
| One slow worker, 1k | 6.285 | 5.747 | 5.680 | -9.6% | 381/480 |
| NLO vector, 1k | 45.351 | 45.266 | 43.744 | -3.5% | 0/600 |
| NLO full observables, 1k | 62.864 | 62.892 | 62.671 | -0.3% | 259/600 |
| NLO full observables, 5k | 59.054 | 54.187 | 55.526 | -6.0% | 0/120 |

The uniform control shows why guided should be selective: it increased packets
from about 16 to 34 per window and task time by 14% relative to forced regular.
Automatic stayed regular. For stragglers and one slow worker, automatic reduced
task time by 8–10% relative to the same binary's regular override.

For 5k stragglers, forced guided reduced the busiest-worker/average evaluation
ratio from 1.39 to 1.11, and window time from 98 to 83 ms. Automatic averaged 89 ms
because it includes warmup and probes. This is an identifiable balancing gain.
It costs some CPU: sampler/evaluator CPU totals rose from 0.31/0.52 s to 0.60/0.89 s
under forced guided. Lower allocated time does not imply lower consumed CPU.

For NLO/vector, regular was already balanced at a ratio of 1.04. Forced guided
used 66 rather than 16 packets/window, raised sampler CPU from 7.0 to 11.4 s, and
increased steady-window time from 173 to 179 ms. Automatic stayed regular. NLO/full
at 1k was effectively tied across policies; automatic used guided for 259/600
windows in this cohort, versus 156/600 in the primary cohort. Decisions depend on
observed worker timings, which vary even with fixed inputs.

NLO/full at 5k exposes a limitation. Forced guided used 91 packets/window versus
125 under forced regular. Automatic stayed regular, averaging 115 packets/window
through the existing tuner, and was 2.5% slower than forced guided. Its 6% lower
task time than the regular override is **not a guided-selection gain**: both used
regular policy. Packet granularity and observed evaluation costs differed. A
balanced regular schedule can still be over-fragmented, which an imbalance-only
selector does not detect.

The changing-cost control had lower mean task time with automatic but slightly
higher steady-window time than forced regular (25.1 versus 24.0 ms). Together with
the opposite task-time direction in the primary cohort, this supports the
transition behavior but not a clear throughput win for this short fixture.

The next supported refinement is to stabilize the existing regular fine-packet
tier and make policy comparisons account for packet overhead as well as imbalance.
The data does not support switching all expensive training to guided scheduling.
No further threshold changes were made after looking at this matrix.

## Longer controls and inference variability

The first four longer cohorts add 36 trials; reversing the three-version order for
Symbolica adds nine more. Inputs, windows and caps remain fixed; only sample budgets
increase. Both Symbolica sets are shown, with all six repetitions combined below.

| Control | Samples/trial | Repeats/version | Main (s) | cf423e10 (s) | Auto (s) | Auto vs cf423e10 |
|---|---:|---:|---:|---:|---:|---:|
| Zero-cost inference | 20M | 3 | 26.642 | 17.170 | 17.161 | -0.05% |
| Uniform 100 µs, 5k window | 4M | 3 | 93.161 | 59.408 | 59.917 | +0.86% |
| Dense observables, 20k window | 3.2M | 3 | 57.430 | 48.132 | 48.341 | +0.43% |
| Symbolica inference, first order set | 20M | 3 | 11.921 | 11.631 | 13.535 | +16.37% |
| Symbolica inference, reversed order set | 20M | 3 | 8.116 | 11.857 | 8.715 | -26.50% |
| Symbolica inference, both sets | 20M | 6 | 10.019 | 11.744 | 11.125 | -5.27% |

The short dense-observable +11.1% and uniform-5k +4.0% differences did not persist
at longer budgets. The longer differences are +0.4% and +0.9%, with regular policy
selected throughout. Zero-cost inference is effectively tied with `cf423e10`.

Symbolica task ranges across six repetitions were 6.52–14.08 s on main,
6.30–15.42 s on `cf423e10`, and 6.03–16.19 s on Auto. Every trial used 77 generation
calls and 612 evaluator packets; inference never entered the selector. Generation/
IPC timings and sampler CPU time varied widely. The sign reversal and overlapping
ranges prevent attributing the combined 5.3% difference to a stable build effect.
The first, slower automatic set remains included in every combined statistic.

## Validation and limitations

The primary matrix completed **486 trials, 200,161,143 samples and 21.706 allocated
core-hours**. It checked 1,741,424 scientific moments with maximum scaled difference
`1.015e-14`, defined as `|a-b| / max(1, |b|)`. Counts must match exactly; floating
moments use `rtol=1e-10`, `atol=1e-9`. Checks cover component moments, histogram layouts and normal/underflow/
overflow bins, mitigation counters, replay positions and completed feedback.
Independent input sums are checked per original source-stream pass.

One primary trial's process-tree CPU counter went backwards when observed; its CPU
measurement is excluded. Its task timing, traces and scientific result remain.
All other 485 primary trials have valid worker CPU coverage. Allocated core-hours
are reserved cores multiplied by task time, not measured CPU consumption. Synthetic
sleep measures latency and balancing, not arithmetic efficiency.

The analyzer initially rejected repeated `fetched` events in main. Inspection
showed legitimate rereads before an insertion barrier: eight extra fetch/decode
events across three primary trials, with one evaluation, handoff and merge per
batch. The corrected analyzer counts every read/decode attempt, retains the first
availability timestamp and still rejects duplicate consumption. The successful
timed trial that exposed this was finalized without rerunning it. The old analyzer,
input manifest and stop log are retained with the correction record.

Validation of the implementation passed:

- Rust workspace tests, including 482 library tests (three existing ignored), and
  all-feature/all-target Clippy.
- 72 PostgreSQL integration tests, including worker identity and guided queue flags.
- 44 core end-to-end tests and four process-API tests, including recovery/checkpoints.
- 73 benchmark Python tests, including partial draws, replay accounting, CPU
  coverage, version-order rotation, repeated-read analysis and budget scaling.
- Six pilot trials and 18 cross-version smoke trials before the primary matrix.

Three repetitions and a shared host do not establish statistical equivalence for
differences of a few percent. Means and ranges are retained rather than selecting
the fastest run. These results do not measure optimizer stalls, GPU contention,
cross-machine clock differences, remote-network latency or periodic checkpoint
cost. They compare the scheduling and transport of identical evaluation work.

The final uncached audit covers **603 trials**, **819,901,143
samples**, **29.513 allocated core-hours** and
**2,173,152 numerical comparisons**. Maximum scaled difference
is `1.186e-14`. All 594 instrumented
traces passed; nine primary trials deliberately disabled tracing. Worker CPU data
is valid for 602 trials, with the one counter
sequence described above excluded from CPU summaries only.

All 45 frozen build/source/migration files and
193 fixture files matched their hashes. Every trial's
private instance was removed; no benchmark processes remained. Ports 4450, 5850
and 5541 were free. The live deployment on 8081/5401 remained running. The two
temporary build worktrees and the stopped validation database were removed after
their evidence was saved; the main baseline checkout was preserved.

The final evidence is in `final-audit.json`, `final-audit.log` and
`cleanup-final.json` under the artifact directory below.

## Reproduction and evidence

Use the [consolidated suite instructions](../../benchmarks/synthetic/README.md#consolidated-fixed-work-comparison).
The runner, fixed sampler, fixture preparation and version freezer are in
[`benchmarks/synthetic`](../../benchmarks/synthetic/). For the frozen local inputs:

```sh
python -m benchmarks.synthetic.consolidated \
  artifacts/benchmarks/automatic-scheduling-20261205 --name new-comparison --repeats 3
```

Select forced controls with
`--arms automatic:regular,automatic:guided,automatic --filter CASE`.
Use `--sample-multiplier N` with a new cohort name to lengthen a control while
keeping the window, caps, seeds and inputs fixed.

Raw artifacts live under
[`artifacts/benchmarks/automatic-scheduling-20261205`](../../artifacts/benchmarks/automatic-scheduling-20261205/):
`versions.json`, `fixture-manifest.json`, each cohort's `inputs.json`,
`expected-cohort.json`, `report.md`, `analysis.json`, `verification.json`, and each
trial's measurement, results, process-usage, traces and cleanup record. The source
and binaries are retained under `inputs/versions/`. The tracked `benchmarks.synthetic.analyze` and
`benchmarks.synthetic.report_tables` modules reproduce the derived tables.
Compact summaries are retained in
[`2026-12-05/automatic-scheduling`](2026-12-05/automatic-scheduling/README.md). Earlier findings remain in the
[regression report](regression-fixes-20261204.md) and
[guided-scheduling study](guided-scheduling-20261204.md).

## Complete primary matrix

Entries are arithmetic mean task seconds over all three repetitions. Negative
percentages mean less time with Auto. The earlier `cf423e10` implementation is
called “regular” in raw artifacts. Every individual time and range is available
in the raw cohort report; none was dropped.

### Core cases

| Workload | Window | Main (s) | cf423e10 (s) | Auto (s) | vs main | vs cf423e10 |
|---|---:|---:|---:|---:|---:|---:|
| gg → HHH | Inference | 10.182 | 10.205 | 10.466 | +2.8% | +2.6% |
| gg → HHH | 1k | 31.388 | 13.589 | 13.348 | -57.5% | -1.8% |
| gg → HHH | 5k | 13.549 | 11.002 | 10.539 | -22.2% | -4.2% |
| gg → HHH | 20k | 10.573 | 9.650 | 9.930 | -6.1% | +2.9% |
| NLO full observables | Inference | 53.343 | 52.769 | 52.198 | -2.1% | -1.1% |
| NLO full observables | 1k | 231.076 | 63.964 | 61.686 | -73.3% | -3.6% |
| NLO full observables | 5k | 74.663 | 56.498 | 58.820 | -21.2% | +4.1% |
| NLO full observables | 20k | 60.751 | 56.349 | 56.321 | -7.3% | -0.0% |
| NLO vector | Inference | 40.638 | 39.943 | 39.510 | -2.8% | -1.1% |
| NLO vector | 1k | 50.352 | 44.515 | 43.073 | -14.5% | -3.2% |
| NLO vector | 5k | 42.377 | 41.076 | 41.708 | -1.6% | +1.5% |
| NLO vector | 20k | 41.818 | 41.733 | 41.506 | -0.7% | -0.5% |
| Sample stragglers | Inference | 2.525 | 2.496 | 2.445 | -3.1% | -2.0% |
| Sample stragglers | 1k | 12.017 | 5.670 | 5.341 | -55.6% | -5.8% |
| Sample stragglers | 5k | 4.528 | 3.538 | 3.217 | -29.0% | -9.1% |
| Sample stragglers | 20k | 3.155 | 2.952 | 2.739 | -13.2% | -7.2% |
| Symbolica | Inference | 2.407 | 1.628 | 1.700 | -29.4% | +4.4% |
| Symbolica | 1k | 65.892 | 5.312 | 5.389 | -91.8% | +1.5% |
| Symbolica | 5k | 14.175 | 2.537 | 2.424 | -82.9% | -4.5% |
| Symbolica | 20k | 4.329 | 1.725 | 1.730 | -60.0% | +0.3% |
| Uniform 0 µs | Inference | 3.044 | 2.070 | 2.102 | -31.0% | +1.6% |
| Uniform 0 µs | 1k | 128.653 | 8.120 | 7.797 | -93.9% | -4.0% |
| Uniform 0 µs | 5k | 26.692 | 3.762 | 3.799 | -85.8% | +1.0% |
| Uniform 0 µs | 20k | 7.397 | 2.711 | 2.526 | -65.9% | -6.8% |
| Uniform 100 µs | Inference | 5.579 | 5.542 | 5.390 | -3.4% | -2.7% |
| Uniform 100 µs | 1k | 27.240 | 8.758 | 8.957 | -67.1% | +2.3% |
| Uniform 100 µs | 5k | 9.558 | 6.413 | 6.671 | -30.2% | +4.0% |
| Uniform 100 µs | 20k | 6.885 | 5.903 | 6.210 | -9.8% | +5.2% |
| Uniform 1000 µs | Inference | 21.045 | 20.997 | 20.990 | -0.3% | -0.0% |
| Uniform 1000 µs | 1k | 29.658 | 22.380 | 22.572 | -23.9% | +0.9% |
| Uniform 1000 µs | 5k | 22.390 | 21.251 | 21.169 | -5.5% | -0.4% |
| Uniform 1000 µs | 20k | 21.029 | 20.777 | 20.703 | -1.5% | -0.4% |

### Regression cases

| Workload | Window | Main (s) | cf423e10 (s) | Auto (s) | vs main | vs cf423e10 |
|---|---:|---:|---:|---:|---:|---:|
| 1024 cap, dense | 20k | 21.590 | 20.912 | 20.805 | -3.6% | -0.5% |
| 1024 cap, sparse | 20k | 21.475 | 20.872 | 21.011 | -2.2% | +0.7% |
| 2048 cap, sparse | 20k | 21.512 | 20.908 | 21.152 | -1.7% | +1.2% |
| CPU arithmetic | Inference | 9.069 | 8.862 | 8.813 | -2.8% | -0.6% |
| CPU arithmetic | 1k | 29.270 | 12.281 | 12.274 | -58.1% | -0.1% |
| CPU arithmetic | 20k | 10.009 | 9.172 | 9.243 | -7.6% | +0.8% |
| Dense, varying weights | Inference | 2.798 | 2.703 | 2.694 | -3.7% | -0.3% |
| Dense, varying weights | 1k | 23.322 | 4.461 | 4.599 | -80.3% | +3.1% |
| Dense, varying weights | 20k | 3.463 | 2.778 | 3.087 | -10.8% | +11.1% |
| 64 × 128 sparse bins | Inference | 4.146 | 3.317 | 3.423 | -17.4% | +3.2% |
| 64 × 128 sparse bins | 1k | 97.334 | 4.606 | 4.847 | -95.0% | +5.2% |
| 64 × 128 sparse bins | 20k | 7.153 | 3.583 | 3.518 | -50.8% | -1.8% |
| Binary process evaluator | Inference | 2.702 | 2.662 | 2.615 | -3.2% | -1.7% |
| Binary process evaluator | 1k | 11.787 | 4.062 | 4.045 | -65.7% | -0.4% |
| 100 µs, trace off | 1k | 27.185 | 8.562 | 8.631 | -68.3% | +0.8% |

### Selector cases

| Workload | Window | Main (s) | cf423e10 (s) | Auto (s) | vs main | vs cf423e10 |
|---|---:|---:|---:|---:|---:|---:|
| 2k draw cap | 5k | 5.205 | 4.493 | 4.237 | -18.6% | -5.7% |
| Short final window | 1.003k | 3.551 | 1.785 | 1.752 | -50.7% | -1.8% |
| One slow worker | 1k | 12.869 | 7.020 | 6.005 | -53.3% | -14.5% |
| Uniform → variable → uniform | 1k | 14.942 | 6.562 | 7.079 | -52.6% | +7.9% |
| Uniform → variable → uniform | 5k | 6.297 | 5.240 | 5.083 | -19.3% | -3.0% |
| Stragglers, 19 workers | 1k | 16.366 | 7.443 | 6.945 | -57.6% | -6.7% |
| Stragglers, 2 workers | 1k | 15.597 | 10.768 | 10.698 | -31.4% | -0.6% |
