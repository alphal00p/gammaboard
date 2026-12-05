# Training pipeline changes and comparisons

**Scope:** the timings below were collected with model-10 writer lanes. The current implementation removes maintained counters entirely in model 11; see [the follow-up measurements](queue-counts-on-demand.md). Historical results below are unchanged.

Implemented byte-blob encoding and layout reuse, faster scheduling for cheap training windows, and independent queue-counter writer lanes. The strongest additional gains are in the cheap Symbolica case: automatic training is 3.7–4.2× faster and inference 1.46–1.58× faster than `aa7b0af2`. NLO improvements are smaller and sensitive to host load. A recovery test also exposed and helped fix a missing-result handoff bug.

This report includes the original investigation, commit `aa7b0af2`, and the follow-up implementation on 3 December 2026. All measurements use private databases and separate sampler checkpoint paths. The live deployment and its model files are unchanged. The follow-up was consolidated in `c6f45674` on `codex/training-pipeline-performance`.

## Original finding

Run #82 used 19 evaluators, 5,000-sample training windows and a requested evaluator batch size of 200. Training 10M samples took 37.9 allocated core-hours; inference took 10.86. The old training cap silently reduced the requested batch size to approximately 66. Evaluator utilization was about 32% during training versus 91% during inference. Steady sampler feedback accounted for only about 4% of elapsed time.

The large asynchronous database timers overlap, so adding them does not give a wall-time breakdown. They nevertheless exposed excessive queue polling, JSON transfer and snapshot work. A full observable accumulator occupied about 1.27 MB of JSON per evaluator packet.

## First implementation: `aa7b0af2`

1. Honor fixed evaluator packet sizes; automatically split training windows across workers.
2. Run bounded insertion jobs independently and notify evaluators as work commits.
3. Move result serialization and accumulator decoding to blocking workers. Input COPY-buffer serialization still runs in the sampler I/O job.
4. Wake on result notifications, cache queue counts, and avoid redundant sampler calls when a declared training window is exhausted.
5. Store lossless compressed accumulator payloads and share histogram layouts by task and layout hash.
6. Prefetch finished results beyond a slow packet while retaining ordered feedback and merging.
7. Deliver feedback before heavy merging, join both paths before checkpointing, and allow full-observable publication to have a separate cadence.

The additive database model 9 migration preserves legacy JSON results and checkpoint format 6. A private model 8 database was upgraded without changing four saved checkpoints, and its old process-sampler training stage resumed successfully.

### Measurements

These are short tests based on run #82, not extrapolations of an entire 10M-sample training run. NIS uses compiled execution; the first two training windows are excluded from throughput measurements.

| Case | Before, samples/s | After, samples/s |
|---|---:|---:|
| NIS NLO training, fixed packets | 2,000–2,070 | 3,710–3,795 |
| NIS NLO training, automatic packets | about 2,000 | 4,690 |
| Havana NLO training | 2,118 | 4,018–4,326 |
| Small Symbolica training | 57,661 | 149,454–170,095 |
| NIS NLO inference | 6,330 | 6,261–6,442 |

Result payloads fell to about 19–21 kB. The compressed histogram layout was stored once per task. Scientific outputs agreed within floating-point roundoff; inference outputs were identical, and training differences were below 7e-14 relative in those comparisons. Names, layouts and integer counts agreed exactly, including duplicate observable titles.

The complete CI workflow was run locally before the commit: full, minimal and Symbolica Rust configurations; PostgreSQL 16 integration/read-model tests; 44 end-to-end workflows and recovery sequences; process API tests; Python packaging/tests; Node 20 frontend checks; and UBELIX tests on Python 3.11.8 and 3.13. Clean builds exposed a missing `gb` executable; CI and the end-to-end script now explicitly build both workspace binaries.

## Follow-up findings before this implementation

| Experiment | Result | Interpretation |
|---|---|---|
| NLO automatic sizing repeated | 3,717 versus 4,612 samples/s | Host/control variation was too large to claim a tuning improvement. |
| NLO packets of 66 / 100 | 4,297 / 4,119 samples/s | Neither establishes a reliable improvement over automatic sizing. |
| NLO observable publication every 10 seconds | 3,959 samples/s | No demonstrated reason to slow dashboard publication by default. |
| Cheap Symbolica training / inference, packets 200 | 239k / 567k samples/s | Significant overhead remains for cheap training windows. |
| Cheap training, packets 5,000 only | 234k samples/s | Larger packets alone did not remove the scheduling limit. |
| Cheap training, packets 200 and 1 ms tick | 252k samples/s | A shorter tick alone gave a modest improvement. |
| Cheap training, packets 5,000 and 1 ms tick | 420k samples/s | Packet size and scheduling latency interact. |
| Byte-buffer codec microbenchmark | 3.34 → 0.98 ms compressed round trip | Actual MessagePack byte blobs avoid integer-array overhead. This is not an end-to-end speedup claim. |

The codec probe used a 206,880-byte buffer derived from saved histogram numbers. Both old-reader/new-data and new-reader/old-data compatibility passed. Separately, source inspection found repeated accumulator copying and layout compression/hashing despite the database layout cache.

During cheap inference, 1,367 of 2,489 sampled active database-backend observations were lock waits, mostly during commit or work claims. Every queue transition updated one shared counter row per run. The samples identify contention but do not prove that every observed wait came from that row. Lock waits were much less visible in the NLO cases.

## Follow-up implementation

### Encoding and copies

Histogram values now use MessagePack byte blobs. The existing `GBAC` version stays readable in both directions: old readers accept the new blobs, and new readers accept legacy integer arrays. Each evaluator store retains one recent layout set, including conditional stratum layouts. Numeric updates reuse the encoder and compressed schema; changes to names, bin edges, labels or other immutable fields rebuild it. Duplicate titles remain distinct by histogram name.

Evaluator retries share the result through `Arc`, and queue encoding copies only the accumulator's non-histogram fields. Binary submissions validate scientific values directly, removing a redundant full JSON encode/decode. The 74-histogram NLO case reduced measured evaluator submission time from about 27 ms to about 3 ms per packet in the latest completed comparison. That timer includes serialization and database submission; it is not pure codec CPU time.

### Scheduling and packet size

Background jobs publish their completed result before waking the sampler. Previously, a notification could arrive before `JoinHandle::is_finished()` became true, leaving work waiting for the next tick. Evaluators also retry their claim directly when a work notification arrives. Multi-packet waves retain a short coalescing interval; single-packet windows notify immediately.

Automatic training packets target at least 2 ms of evaluation, or the smaller configured target, subject to existing batch/draw/window limits. Cheap windows can therefore use fewer workers instead of spending more time distributing tiny packets than evaluating them. Expensive windows retain the two/four-round balancing policy. Explicit fixed batch sizes still override automatic sizing, and training windows remain sampler-owned.

Completed-row cleanup continues in bounded 2,048-row chunks when saturated, rather than falling behind at a hard limit of 2,048 rows per second.

### Queue counters

Database model 10 replaces each shared per-run counter row with up to 256 writer lanes. A PostgreSQL backend updates its lane using the same deferred commit-time trigger semantics. Individual lane contributions can be negative; their sum is the exact committed queue state. The existing `run_batch_queue_counters` name becomes a summed read view, so existing counter readers keep the same result shape. Lane collisions remain possible, but unrelated writers no longer all serialize on one row.

The migration preserves existing totals, including empty runs. No sampler checkpoint or process protocol version changes. The service and workers must run the same revision after the normal migration/restart.

### Recovery correction

The expanded recovery tests exposed an existing result-handoff bug in `aa7b0af2`: a queue tick removed fetched results and advanced its volatile fetch cursor before a fallible housekeeping query. If that query failed, the owner never received those results. The reproducer lost two 17-sample packets.

Results now remain queued until every fallible operation in the tick succeeds. Only then are they handed to the sampler. A deterministic regression test covers the failed query and exact ordered retry. The refreshed count cache is retained across handoff, avoiding a redundant query on the next pass. Checkpoint ordering, feedback ordering and durable merge cursors remain unchanged.

### Progress and rejected approaches

1. Implemented the codec/cache, notification and packet-sizing changes, then compared them with `aa7b0af2` on isolated instances.
2. Rejected a transaction-local counter-aggregation prototype: it passed correctness checks but slowed cheap inference from 429k to 354k samples/s. The measured model-10 migration used direct deferred updates to writer lanes instead.
3. Repeated recovery testing found the result-handoff bug. Added a deterministic failure/retry regression, then extended end-to-end recovery from seeds 17/41 to 17/41/73/113 in both training and inference.
4. Removed an extra count query introduced while correcting handoff. Tests cover both retaining results after a query failure and retaining freshly queried counts after a successful handoff.
5. Rechecked model-9 migration, saved-checkpoint preservation and stage resumption. Compared all seven final benchmark accumulators against the baseline.
6. Completed the CI-equivalent checks and repeated NLO controls after the build jobs finished. Stopped all private services and workers. Intermediate artifacts remain available; final comparisons use the final runtime.

## Final comparisons

The baseline is the implementation in `aa7b0af2`. Both sides use private databases, separate model paths, the same CPU affinity and 19 evaluators. NLO cases use all 74 observables from the run-82 configuration. NIS uses compiled execution; its first two training windows are excluded. Training windows contain 5,000 samples, fixed evaluator packets contain 200 samples, and automatic cases remove that fixed override. NIS cases contain 200k measured samples, Havana NLO 100k, and Symbolica 5M. Throughput excludes startup where indicated by the measurement scripts. Periodic checkpoints are disabled for these short throughput runs; recovery/checkpoint tests run separately.

### Cheap Symbolica workload

| Case | Baseline runs, samples/s | Final implementation, samples/s | Ratio versus baseline range |
|---|---:|---:|---:|
| Training, fixed 200 | 132,182–189,020 | 226,131 | 1.20–1.71× |
| Training, automatic | 116,653–130,301 | 484,645 | 3.72–4.15× |
| Inference, fixed 200 | 394,500–429,184 | 624,733 | 1.46–1.58× |

Automatic training now puts roughly one 5,000-sample window in a packet once timings stabilize. For such a cheap integrand, distributing each window across all 19 workers costs more than evaluating it. Fixed-size training also improves, but retains the extra database traffic requested by that configuration.

### NLO workload

The final repeated pair ran after our build jobs finished:

| Case | Baseline, samples/s | Final implementation, samples/s | Change |
|---|---:|---:|---:|
| NIS training, fixed 200 | 3,008 | 3,380 | +12.4% |
| NIS training, automatic | 3,942 | 3,929 | −0.3% |

The preceding complete seven-case pass measured 2,574 samples/s for NIS fixed training, 3,717 for automatic training, 3,826 for Havana training and 6,274 for NIS inference. The earlier baseline measured 4,011 for Havana and 6,565 for NIS inference. Those small differences do not establish a reliable gain for these cases. Across baseline NIS controls, fixed training ranged from 3,008 to 3,613 and automatic training from 3,942 to 4,419 samples/s.

The slow final-source fixed-training interval had unusually slow database operations: input-write timers summed to 11.75 s, versus 0.24–0.38 s in earlier controls, and full-result publication summed to 14.0 s versus 2.1–2.6 s. In the last repeated candidate, input writes returned to 0.374 s and result submission averaged 3.32 ms per packet. This supports a substantial shared-host contribution to the outlier, without proving that every difference is external. These asynchronous timers overlap; their sum is not a wall-time decomposition. The slow run is retained in the evidence, not silently dropped.

The first implementation remains responsible for the large NLO improvement over original main. This follow-up substantially reduces observable submission cost; it should not be described as another uniform NLO speedup. With 5,000-sample windows, fixed packets of 200 produce 25 packets for 19 evaluators, so the final wave cannot occupy every worker. Feedback and the next draw also remain serial training barriers.

## Validation

- Full-feature Rust check, Clippy, workspace builds/tests and documentation tests pass, including 466 library tests. Minimal and Symbolica-only configurations pass, including 419 and 440 library tests respectively, client dependency checks and explicit process API tests.
- PostgreSQL 16: all 69 store tests, six cluster-store tests and both database-backed dashboard read-model regressions pass. Tests include independent counter lanes, transaction visibility/rollback, commit-time lock failures, idempotent retries and cascade deletion.
- All 44 end-to-end workflows pass on the final release runtime, including recovery seeds 17, 41, 73 and 113 in training and inference, periodic checkpoints, process samplers, stratified recovery and campaign workflows.
- A model-9 database fixture upgrades to model 10 without changing pending/claimed/completed/failed totals or empty-run counters. Subsequent transitions and run deletion remain exact.
- An actual model-9 benchmark instance upgrades with all seven saved checkpoints unchanged, then resumes the old process-sampler training stage for 5,000 inference samples using a new save path.
- All seven final benchmark cases and both repeated NLO cases match their baseline accumulators: all NLO values and fixed/inference Symbolica values are identical; automatic Symbolica differs by at most 6.3e-15 relative from grouping/summation order. Histogram names/layouts and integer counts agree exactly. Runtime diagnostics are excluded from the scientific comparison.
- Node 20: install, production dependency audit, lint, all 379 tests and production build pass.
- Python: clean wheel build/install and protocol import, dependency check, 76 SDK tests, 11 startup-wrapper tests and 47 benchmark-contract tests pass. All 75 UBELIX tests pass on both Python 3.11.8 and 3.13; shell/Python entry points validate.
- Tracked TOML and maintained CLI documentation validate. The initial documentation scan also found an obsolete command in a personal untracked card; the fresh-checkout-equivalent check excludes that card, leaving it unchanged.

## Local evidence

The [main-versus-branch implementation comparison](../training-pipeline.md) explains the consolidated pipeline, process API encoding, checkpoint barriers and tuning settings. It also distinguishes existing asynchronous behavior from the changes introduced here.

The generated artifacts below are local evidence; the tables and findings above are self-contained. In the CSV, `baseline-a` through `baseline-d` are controls using the `aa7b0af2` implementation. `candidate-d` and `candidate-e` use the final runtime; earlier candidate labels are intermediate revisions.

- [Final and repeated measurements (CSV)](../../artifacts/benchmarks/training-pipeline-phase2-20261203/comparison.csv)
- [Scientific comparisons](../../artifacts/benchmarks/training-pipeline-phase2-20261203/scientific-checks.json)
- [Final Rust validation](../../artifacts/validation/training-pipeline-phase2-20261203/rust-final-v4.log)
- [Optional Rust configurations](../../artifacts/validation/training-pipeline-phase2-20261203/features.log)
- [Recovery workflows](../../artifacts/benchmarks/training-pipeline-phase2-20261203/e2e-v4-workflows.log)
- [Migration and stage resumption](../../artifacts/benchmarks/training-pipeline-phase2-20261203/upgrade-check/result.json)

- [First implementation measurements](../../artifacts/benchmarks/training-pipeline-20261202-204819/report.html)
- [Full CI results and progress](../../artifacts/validation/training-pipeline-ci-20261202-224453/progress.html)
- [Follow-up measurements and codec probe](../../artifacts/benchmarks/training-pipeline-followup-20261202-230155/report.html)

These comparisons measure the combined implementation, not a separate speedup attributed to each change. The machine and GPUs are shared. Evaluator “busy” time is elapsed time inside operations, including possible host descheduling; it is not a hardware CPU-cycle measurement. Configuration-only tests and isolated codec tests are distinguished from changes measured end to end.

