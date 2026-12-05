# Focused pipeline improvements

The retained changes fix capped training-window partitioning, use completed
packet costs before the next draw, close an insert/completion wakeup race, remove
one result-submission SQL round trip, and wake evaluators once committed work
covers their active and prefetched slots.

The cap-limited control took **17.1% less time**. In the fixed-packet experiment, bypassing
automatic tuning, early wakeups reduced cheap W1k training time by **23.7% with
eight workers** and **21.4% with 32 workers**. Large-layout W1k time fell by 11.4%.
These are focused controls, not predicted gains for every NLO task. The NLO
variability-policy experiment was rejected, and an inference regression in the
first wakeup candidate led to the prefetch-aware adjustment described below.

This follows the [paired pipeline study](paired-pipeline-20261203.md). The baseline
worktree stays unchanged. Changes are made on `codex/training-pipeline-performance`;
comparisons use frozen binaries from successive revisions of that branch. The
`main`/`current` names in raw verification files mean **before/after**, not Git main.

## Changes and checks

1. **Complete worker rounds under the packet cap** (`8871422e`). For a 20,000-sample
   window, eight workers and a 1,024-sample cap, choose 24 packets of at most 834
   samples instead of 20 packets of at most 1,024. Keep fixed-size overrides and
   the useful-work floor. Retain the original window size while dispatching its
   tail; allow the target to grow after the initial probe. Queue tests pass. The following metadata/wakeup changes are in `4c3eb1e0`; all 102 runner tests pass.
2. **Use result timing before producing the next draw.** Evaluation metadata is
   already available when feedback arrives. Tuning need not wait for histogram
   decoding/merging. Completed-sample counts and checkpoint cursors still advance
   only after successful merging. A delayed-decoder test checks both boundaries
   and ensures timings are recorded once.
3. **Release fetched results when insert acknowledgements arrive.** A result
   may arrive while its insert still forms an ordering barrier. Consuming the
   notification in a fetch that excludes that row left the now-visible
   result waiting for the 50 ms fallback. The deterministic regression fails before the fix and passes afterward.
4. **Reduce result-submission SQL round trips.** Preserve the ownership row lock,
   claim-token fencing, idempotent retry and atomic result/status commit. Combine
   the status update and result insert instead of sending separate statements.

## Measurements

Use small, alternating before/after pairs on the same physical cores, with fresh
private databases and traces. No live deployment is modified. CPU placement,
frozen binaries/source/migrations, exact cards, scientific results and cleanup
receipts are saved under
[`artifacts/benchmarks/pipeline-iteration-20261204`](../../artifacts/benchmarks/pipeline-iteration-20261204).

The first comparison has only three cases: the cap-1,024 regression, cap-2,048
control, and a cheap 1,000-sample training-window control. Larger workloads will
follow only where they answer a specific question.

The preceding traces do **not** support moving input serialization to another
thread as a priority: it averages 9 µs per bundle for the cheap control and 40 µs
for the large-layout control, versus roughly 2–4 ms for the entire insert. The
large-layout result encoder/decoder averages about 0.8/1.0 ms per packet. These
numbers describe the measured shapes, not every possible high-dimensional draw.

### Packet-cap comparison

Two repeats per arm, 160k samples each, automatic batching, eight evaluators.
All 12 trials and 10,910 scientific moment comparisons pass, with zero numerical
difference. The cap-2,048 and cheap controls have unchanged steady behavior;
their short task totals include startup variation.

| Case | Before task seconds | After task seconds | Before/after steady window seconds |
|---|---:|---:|---:|
| 1 ms/sample, W20k, cap 1,024 | 25.46 | 21.10 | 3.140 / 2.564 |
| 1 ms/sample, W20k, cap 2,048 | 21.64 | 22.16 | 2.655 / 2.653 |
| 100 µs/sample, W1k | 5.04 | 4.66 | 0.0267 / 0.0270 |

The cap-limited task is **17.1% shorter** (1.207× throughput). Its busiest worker
falls from 3.108 to 2.531 seconds of work per steady window. This directly matches
the intended balancing change; it is not a sampler-compute improvement.

[Raw cap comparison](../../artifacts/benchmarks/pipeline-iteration-20261204/cap/report.md)
· [verification](../../artifacts/benchmarks/pipeline-iteration-20261204/cap/verification.json).

### Metadata and wakeup comparison

Two repeats of three focused cases compare `8871422e` with `4c3eb1e0`. All 12
trials pass, with identical scientific moments. These changes do not establish a
large average speedup: the cheap W1k control is unchanged; the W1k straggler case
is 7.02/5.99 s before and 6.45/6.10 s after, so the direction differs by repeat.
W20k stragglers average 3.01 versus 2.98 s. Steady windows are similarly close.

The wakeup fix addresses a specific avoidable 50 ms wait, demonstrated by a
regression that fails on the preceding implementation. It does not imply that
every window previously incurred that wait. The metadata change removes stale
cost information from a scheduling decision without moving the durable recovery
boundary. These are implementation fixes independent of the packet-size policy.

[Raw metadata comparison](../../artifacts/benchmarks/pipeline-iteration-20261204/metadata/report.md)
· [verification](../../artifacts/benchmarks/pipeline-iteration-20261204/metadata/verification.json).

### Result submission

The normal accepted-result path previously sent `BEGIN`, an ownership-locking
`SELECT`, `UPDATE batches`, `INSERT batch_results`, and `COMMIT`. It now combines
the update and insert with a data-modifying CTE: **four rather than five SQL round
trips**. First registration of an observable layout still needs its schema insert.

The ownership lock and claim token remain authoritative. A retry after a lost
commit acknowledgement still returns the already accepted result without
replacing it. A deliberately rejected result insert must leave the batch claimed
and no result published; the same claim can then retry successfully. Notifications
are delivered only after the transaction commits. No schema or wire-format change
is needed.

### SQL-only guard

The first fixed-packet comparisons were too short to distinguish startup and host
variation: values-only inference averaged 1.21/1.29 s before/after, W1k training
2.92/2.94 s, and large-layout W1k training 5.21/5.36 s. All 12 trials pass.

A focused inference guard increased only the sample budget to 1.6M, retaining
fixed 128-sample packets. Both pairs favored the combined statement:
**11.33 → 7.87 s** and **8.64 → 8.49 s**. The mean is 9.99 → 8.18 s, but the wide
spread is not evidence for a predictable 22% throughput gain. The defensible
implementation claim is one fewer SQL round trip, with no regression in this
longer control. All four trials and scientific comparisons pass.

[SQL short controls](../../artifacts/benchmarks/pipeline-iteration-20261204/protocol/report.md)
· [longer guard](../../artifacts/benchmarks/pipeline-iteration-20261204/sql-guard/report.md).

### Rejected: lowering the packet-cost variation threshold

`365254bd` tested four rather than two worker rounds at 10% packet-cost variation,
instead of the existing 50% threshold. Eight paired NLO replays used the same
40k captured points, W1k, eight workers and both vector/full output. The capture
uses an adapting native Havana proposal; the replay process sampler performs no
model updates. It isolates pipeline/allocation effects, not neural-model training.

| Output | Before seconds, two repeats | Candidate seconds, two repeats |
|---|---:|---:|
| Vector | 90.86, 88.49 | 87.13, 92.54 |
| Full observables | 88.89, 88.63 | 89.66, 91.85 |

Vector throughput was neutral on average, and full output regressed in both
pairs. More packets did not consistently improve normalized worker balance.
The candidate was reverted in `695b7ac9`; the threshold remains 0.5. Do not compare
these wall times directly with the preceding day's NLO study: CPU placement and
shared-host conditions differ. All eight replays preserve the captured integral,
shared moments and observable layouts (largest scaled difference 2.67e-15).

[NLO comparison](../../artifacts/benchmarks/pipeline-iteration-20261204/nlo-policy/nlo-replay/report.md)
· [verification](../../artifacts/benchmarks/pipeline-iteration-20261204/nlo-policy/nlo-replay/verification.json).

### Evaluator wakeups: retain early training dispatch and cover prefetch

`d618a0bf` tested waking when a committed worker round was ready instead of always
waiting 2 ms. It retained a 2 ms incomplete-wave fallback and broadcast rate limit,
and skipped empty broadcasts caused by stale notification permits. A paused-clock
test covers these rules, single-packet work and an incomplete 128-worker round.
The committed-packet counter lives only in notifier memory; there is no maintained
database queue count.

With fixed packets of 128, so automatic tuning is bypassed:

| Case | Before mean seconds | Candidate mean seconds |
|---|---:|---:|
| 8 workers, values, W1k, 160k samples | 3.07 | 2.34 |
| 8 workers, 8,192-bin output, W1k, 80k samples | 6.15 | 5.45 |
| 32 workers, values, W1k, 160k samples | 5.81 | 4.57 |

However, the longer 1.6M-sample inference guard regressed in both pairs:
8.27 → 9.04 s and 8.97 → 11.56 s. One packet per worker does not cover the worker's
active and prefetched slots. The next iteration waits for **two packets per worker**
before waking early, capped by the number queued, with the same 2 ms fallback.
The W1k fixed-packet controls queue only eight packets, so their readiness target
stays eight; the change affects larger waves. The four-trial guard for this adjustment (`7eefda2f`) used the same 1.6M-sample
inference workload: **9.75 → 8.51 s** and **7.93 → 8.36 s**, averaging
8.84 → 8.44 s. This removed the large, consistent slowdown in the one-slot
candidate. The mixed pair directions do not establish a reliable inference gain.
With the full pool active, the fixed W1k training controls still require all
eight queued packets to commit. Their steady-state readiness condition is
unchanged. The published whole-task training timings belong to the first
coalescer revision; the final revision was measured in the inference guard.
The paused-clock and queue tests cover the final implementation.

[Training controls](../../artifacts/benchmarks/pipeline-iteration-20261204/dispatch/report.md)
· [32-worker control](../../artifacts/benchmarks/pipeline-iteration-20261204/dispatch-pool/report.md)
· [inference guard](../../artifacts/benchmarks/pipeline-iteration-20261204/hints-guard/report.md).


[Prefetch-aware inference guard](../../artifacts/benchmarks/pipeline-iteration-20261204/prefetch-guard/report.md)
· [verification](../../artifacts/benchmarks/pipeline-iteration-20261204/prefetch-guard/verification.json).

## What to investigate next

- **Worker-level imbalance.** Packet-average variability alone was not a useful
  universal trigger for more packets. Compare deliberately unequal worker speeds
  with uniform work and inspect each worker's completed cost and unstarted claims.
  This separates slow workers from intrinsic variation between samples.
- **Completed-window refill.** The [follow-up](regression-fixes-20261204.md) checked
  this hypothesis: existing code already refetches immediately after ready results.
  The initial failing test overwrote that scheduling state; no production refill
  change was retained.
- **Startup context and prefetch.** Currently a worker can reserve a second packet
  while initializing its task context. Compare delaying that second reservation
  until initialization finishes, preserving normal overlap afterward. Earlier
  blanket prefetch restrictions hurt inference, so this should stay a narrow test.
- **Dispatch from large buffered draws.** Bound how much is packetized ahead of
  observed completion without reducing the sampler draw size. Measure peak queued
  bytes, responsiveness to updated costs and throughput; retain the recoverable
  buffered remainder and ordered feedback.

Input serialization is not a priority for the measured shapes: its 9–40 µs per
bundle is small beside millisecond database operations. High-dimensional draws
could justify a separate size-controlled profile before changing that path.

## Validation and reproduction

All **72 focused trials**, totaling **27.2M samples** and **3.01 allocated
core-hours**, passed scientific and cleanup checks. There were 215,525 moment
comparisons; the largest scaled difference was 2.67e-15 in NLO accumulation.
The 160 original copied state files, replay stream, and frozen binaries/source/
migrations retained their hashes. The state directory's only additional file is
its already-existing capture log from the preceding study.

Validation passed: Rust workspace tests, all-feature/all-target Clippy, all 71
PostgreSQL integration tests, six subsequent focused PostgreSQL checks, 44 core
end-to-end/recovery tests, four process-API tests, the final 25 queue tests,
formatting, and all 59 benchmark Python tests. The first workspace invocation
missed the separate `gb` binary build prerequisite; rebuilding workspace binaries
and rerunning resolved those harness failures without a source change.

The benchmark cohorts ran sequentially with matching physical-core placement
within each pair and reversed order on repeat. Builds/correctness checks used
separate cores, but shared-host and storage activity can still affect timings;
two repeats do not provide narrow confidence intervals. This is why the report
retains ranges, paired directions and trace evidence rather than treating every
mean difference as a proven speedup. No full matrix was repeated.

The frozen `rounds`/`hints` builds contain the subsequently rejected variation
threshold. Their wakeup comparisons explicitly use fixed-size packets, which
bypass that policy. The retained branch uses the original 0.5 threshold.

- [Combined verification and immutable inputs](../../artifacts/benchmarks/pipeline-iteration-20261204/final-verification.json)
- [Focused comparison driver](../../artifacts/benchmarks/pipeline-iteration-20261204/compare.py),
  with exact `run.toml`, task output, traces and cleanup receipts in each trial
- [Builds and source snapshots](../../artifacts/benchmarks/pipeline-iteration-20261204/inputs)
- [Validation logs and recovery artifacts](../../artifacts/benchmarks/pipeline-iteration-20261204/validation)

All changes and experiment commits are local to
`codex/training-pipeline-performance`. The main-baseline worktree is unchanged.
Private services stopped; the existing deployment on ports 8081/5401 stayed running.
These follow-up changes add no database migration or process-API version change.
