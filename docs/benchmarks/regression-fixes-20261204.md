# Pipeline regression fixes — 4 December 2026

The targeted regressions against main are removed in the paired reruns. The
retained change uses finer evaluator packets when training windows contain enough
expensive, variable work to justify them. Cheap windows retain coarse packets;
fixed-size overrides and inference sizing are unchanged.

For the same 40k captured NLO points, 1,000-sample windows and eight evaluators:

| Output | Main mean | Fine-allocation mean | Runtime reduction |
|---|---:|---:|---:|
| Vector only | 96.54 s | 78.89 s | 18.3% |
| Full observables | 106.71 s | 83.77 s | 21.5% |

Both pairs favor the candidate for each output type. The exact final executable
was checked again for vector output: **98.44 → 82.57 s**, a 16.1% reduction.
The seven targeted synthetic regression cases also match or beat main.
These are fixed-input protocol/allocation measurements, not a prediction of
neural-model learning time or a universal percentage improvement.

## What changed

Automatic training uses estimated evaluator work per worker in the **whole**
window, retaining the original window size while its tail is dispatched:

- Two packet rounds for cheap windows.
- Four rounds above 200 ms of work per worker, or under the existing high-variation
  rule (packet-cost coefficient of variation above 0.5).
- Up to 16 rounds above one second per worker when packet-cost variation exceeds
  5%. This tier can use fewer than 16 samples per packet; the existing 2 ms
  useful-work floor still applies. Integer sample counts and configured caps
  determine the actual packet count.

The NLO case typically changes from 16 to 125 packets per window—eight samples
per packet instead of roughly 63. The sampler still draws and receives feedback
in its original groups. It does not receive one feedback call per evaluator
packet. The initial 16-sample probe, explicit fixed sizes, maximum sizes and
recovery ordering remain intact. No database migration or process-API change is
introduced.

## Reproduction and iterations

The first direct comparison reproduced the vector regression: **70.90 s on main
versus 88.42 s** on the preceding performance branch. The full-observable pair
was close, at 106.40 versus 103.44 s. Its faster result transport almost canceled
its worse worker balance.

Initially restoring four rounds for expensive windows helped but was insufficient:

| Output | Main, two repeats | Previous branch | Four-round candidate |
|---|---:|---:|---:|
| Vector | 73.44 s | 89.20 s | 83.09 s |
| Full observables | 101.17 s | 94.72 s | 84.09 s |

The previous executable with fixed 32-sample packets took 83.00 s, and the new
executable with fixed 16-sample packets took 79.54 s. These single-run diagnostics
supported trying finer allocation; rebuilding alone did not explain the gap.
The final rule also raises the four-round threshold from the initial 100 ms to
200 ms, preserving the existing policy for short, inexpensive windows.

The finer candidate's paired NLO times were:

| Output | Main repeats | Candidate repeats |
|---|---:|---:|
| Vector | 88.92, 104.16 s | 74.06, 83.71 s |
| Full observables | 105.66, 107.76 s | 82.28, 85.25 s |

Main's timings vary substantially between cohorts. Compare matched repetitions,
not a candidate from one cohort with the fastest historical baseline. All earlier
measurements remain available; no completed run was excluded as a timing outlier.

## What the traces show

After excluding the initial window, the first paired vector runs show:

| Metric | Main | Fine allocation |
|---|---:|---:|
| Packets per window | 32 | 125 |
| Mean window duration | 1.979 s | 1.574 s |
| Total evaluation time / 8 | 1.581 s | 1.443 s |
| Busiest worker's evaluation time | 1.919 s | 1.547 s |
| Busiest worker / average work | 1.214 | 1.072 |
| Last evaluation to feedback | 21.2 ms | 2.6 ms |

Finer packets reduce the tail left on the busiest worker. The mean evaluation
cost itself also varies with assignment, locality and shared-host conditions;
the complete wall-time difference cannot be attributed solely to queue overhead.
An auxiliary process-CPU collector started partway through the confirmation;
its records report coverage and are not complete for the initial trials.

## Synthetic regression checks

All batching below is automatic. Each scenario was checked with two pairs on the
four-round candidate and one additional pair on the fine-allocation candidate.
Uniform expensive work retains four rounds in the final rule.

| Previously regressing case | Main | Fine candidate |
|---|---:|---:|
| 1 ms/sample, W20k, cap 1,024, values | 21.07 s | 21.02 s |
| Same, sparse observables | 21.71 s | 21.00 s |
| Same, dense observables | 21.65 s | 21.16 s |
| 100 µs/sample, W20k, values, tracing enabled | 6.77 s | 6.11 s |
| Same, tracing disabled | 6.69 s | 5.88 s |
| CPU-bound, W20k, values | 19.70 s | 17.98 s |
| 1 ms/sample, W20k, cap 2,048, sparse observables | 21.90 s | 21.10 s |

Sample budgets are 160k for the 1 ms cases, 400k for the 100 µs cases and 800k for
the CPU-bound case. The CPU fixture performs 100,000 arithmetic iterations per
sample rather than spinning for a wall-clock duration.

Short-window guards compare against the preceding performance branch, rather
than main. The 100 µs W1k guard took 4.42 → 4.13 s. The 1 ms W1k guard initially
showed a small slowdown, averaging 22.77 → 23.31 s across two pairs, with the same
16 packets per window. The exact final executable averaged **22.96 → 23.16 s**, 0.9% slower than
the preceding branch (22.82/23.10 s before and 23.12/23.20 s after). This small
short-window difference remains a limitation; it is not one of the original
regressions against main and is not represented as a gain.

## Rejected fetch-stall hypothesis

The suspected completed-result-window stall was a test-setup error. Existing code
already marks the next read overdue whenever it hands off ready results. The
initial test overwrote that timestamp, manufacturing a 50 ms wait. The redundant
production change was removed; the final result-fetch methods match the starting
revision exactly. **No result-refill optimization is claimed.**

The corrected test preserves the scheduling state and verifies full-window
refill, empty responses and unfinished holes. Its recording store now honors the
requested fetch limit. The discarded failure log is labeled accordingly.

## Validation and evidence

The comparison uses release builds with the same Rust compiler, GammaLoop
revision, saved input stream and physical CPU allocation within each pair.
Each run owns a fresh private database. Measured jobs are serialized; builds and
database correctness tests do not run concurrently with them. The first four
reproduction trials are explicitly reused in the three-arm confirmation and
counted only once. Shared-host activity remains outside the experiment's control.

All **84 distinct trials** passed sample-count, integral, moment, histogram-layout
and cleanup checks: **17.28M samples**, **7.61 allocated core-hours** and 172,622
moment comparisons. The largest scaled difference was 1.17e-14. The 160 original
state files, saved stream, frozen binaries, source archives and migrations retained
their hashes. Validation also passed the Rust workspace tests, all-feature/
all-target Clippy, PostgreSQL pipeline checks, core end-to-end/recovery tests and
process-API tests. The final 27 queue tests passed after removing the redundant
fetch code, and all 59 benchmark Python tests passed. Exact counts, input hashes and cleanup status are recorded in the
combined verification file.

- [Initial three-arm confirmation](../../artifacts/benchmarks/regression-fixes-20261204/nlo-confirm/report.md)
- [Paired fine-allocation NLO comparison](../../artifacts/benchmarks/regression-fixes-20261204/fine-check/nlo-replay/report.md)
- [Exact final executable: vector NLO](../../artifacts/benchmarks/regression-fixes-20261204/release-nlo/report.md)
- [Synthetic regression checks](../../artifacts/benchmarks/regression-fixes-20261204/final-synthetic-main/report.md)
- [Short-window guard](../../artifacts/benchmarks/regression-fixes-20261204/final-short-window-guard/report.md)
- [Exact final executable: short-window guard](../../artifacts/benchmarks/regression-fixes-20261204/release-short/report.md)
- [Combined verification](../../artifacts/benchmarks/regression-fixes-20261204/final-verification.json)
- [Frozen binaries/source/migrations](../../artifacts/benchmarks/regression-fixes-20261204/inputs)
- [Validation logs](../../artifacts/benchmarks/regression-fixes-20261204/validation)

Changes are local to `codex/training-pipeline-performance`; the baseline worktree
and live deployment remain untouched. Private ports 4450/5850/5541 and benchmark
workers are stopped; the deployment on 8081/5401 remains running. The earlier
[paired study](paired-pipeline-20261203.md) and
[first follow-up](pipeline-iteration-20261204.md) retain the preceding findings.
