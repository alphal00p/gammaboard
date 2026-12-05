# Synthetic pipeline measurements — 3 December 2026

Training windows still carry overhead with zero simulated sampler-update cost. The effect is large for very cheap evaluation, and much smaller at 1 ms/sample. A separate control shows that the evaluator packet cap explains part of the remaining large-window penalty. These measurements use the current branch after removing maintained counters and cleaning up controller discovery.

## Main findings

- No added evaluator delay: a 1,000-sample training window takes **4.3×** the inference time for values only and **7.5–8.5×** with the tested histograms. There is no simulated generation, feedback or update sleep in these cases. Histogram generation/reduction still consumes real CPU time.
- With 100 µs added delay, that penalty drops to **1.8–2.0×**. With 1 ms added delay it is **10–13%**, and the 5,000-sample window is only **2–4%** slower than inference.
- Binary subprocess execution adds **2–9%** to mean elapsed time in the matched 100 µs controls. JSON is **2.10×** slower than binary in inference and **2.13×** in training for the smaller transport-control layout. These include this Rust wrapper and the host adapters, not just pipe transfer.
- Explicit sampler updates behave approximately additively: 80 updates introduce about **0.81 s** or **8.01 s** of blocking at 10/100 ms per update.
- Raising only the batch cap from 1,024 to 2,048 reduces the mean 20,000-window penalty from **20.4% to 8.2%** in the 1 ms sparse-observable control.

## Training/inference elapsed-time ratios

Each ratio divides the mean training task duration by the mean inference duration for the same workload and fixed sample budget. Larger means slower training.

| Added delay/sample | Output | Inference samples/s | Window 1,000 | Window 5,000 | Window 20,000 |
|---|---|---:|---:|---:|---:|
| 0 µs | values | 683,281 | 4.32× | 2.04× | 1.22× |
| 0 µs | sparse | 477,302 | 7.46× | 2.69× | 1.44× |
| 0 µs | dense | 511,293 | 8.48× | 2.82× | 1.65× |
| 100 µs | values | 72,214 | 1.97× | 1.24× | 1.26× |
| 100 µs | sparse | 64,692 | 2.03× | 1.24× | 1.26× |
| 100 µs | dense | 59,574 | 1.81× | 1.16× | 1.15× |
| 1000 µs | values | 7,628 | 1.12× | 1.03× | 1.21× |
| 1000 µs | sparse | 7,525 | 1.13× | 1.02× | 1.20× |
| 1000 µs | dense | 7,545 | 1.10× | 1.04× | 1.21× |

## Packet-cap control

The main matrix caps evaluator packets at 1,024 samples to bound histogram memory. For a 20,000-sample window this permits 20 packets, which cannot divide into complete rounds across eight workers. Increasing the cap permits the automatic controller to choose about 1,250 samples per packet, giving 16 packets. Assignment remains dynamic; packet counts alone do not guarantee equal work on every worker.

| Maximum packet size | Inference mean | Training mean | Training trial range | Training/inference |
|---|---:|---:|---:|---:|
| 1,024 | 21.26 s | 25.59 s | 25.56–25.63 s | 1.204× |
| 2,048 | 21.22 s | 22.97 s | 22.13–23.81 s | 1.082× |

This supports making automatic sizing account for complete worker rounds when a maximum packet size binds. It does not establish the cause of the remaining 4–12% spread in the higher-cap trials. A per-batch claim/evaluation/submission timeline is needed before changing prefetch or scheduling further. Production defaults allow larger packets than this deliberately bounded matrix.

## Sampler-blocking control

These cases use values only, 100 µs added evaluator delay, a 5,000-sample training window and 400,000 samples.

| Simulated update delay | Mean task time | Added elapsed time versus zero update | Measured update blocking |
|---|---:|---:|---:|
| 0 ms | 6.894 s | — | 0 s |
| 10 ms | 7.550 s | 0.656 s | 0.808 s |
| 100 ms | 14.754 s | 7.860 s | 8.009 s |

## Method and limits

- **104 main trials:** 52 cases, twice each, with the second repetition in reverse order. Four additional paired trials check the packet cap. Every trial uses a fresh PostgreSQL 16 database, one synthetic sampler and eight evaluators. Fixed physical CPU placement separates two service/database cores, one sampler core and eight evaluator cores.
- **Release binaries are frozen.** Source, migrations, binary hashes, settings, CPU placement and build provenance are retained. The live deployment was not changed. Pilot and short-budget calibration data are excluded.
- **Identical sampling:** constant integrand `f=1`, six continuous dimensions and fixed seed. The synthetic sampler emits materialized samples, with configurable training barriers but no model optimization. This is not a Havana or neural-sampler benchmark.
- **Output controls:** values-only requests retain histogram capability but construct/send no histograms. Main observable cases use 8 histograms × 64 bins, with 1 or 32 occupied bins per sample. Separate controls vary dense weights; transport comparisons use 2 × 16 bins. These are smaller than some real NLO layouts.
- **Automatic batching:** main cap 1,024, generation cap 20,000; transport-control cap 256. No fixed evaluator batch size is set. Sample budgets per mode are equal within each workload: 4M for zero-delay values, 1M for zero-delay observables, 400k at 100 µs, and 160k at 1 ms.
- **Timing:** task timestamps include initialization, the first probe, draining and final publication, but exclude private-instance setup/cleanup. Optional interior publication-based rates are secondary. Some zero-delay inference trials still last only about two seconds; initialization is material there.
- **Shared host:** other jobs were active. Before/after CPU load and both trial durations are recorded. The zero-delay values/1,000-window trials varied from 18.0 to 32.6 s. Two repetitions support identifying large effects, not precise claims about small percentage changes.
- **Diagnostics:** evaluator cumulative counters may be published before final completion, and asynchronous timers overlap. They are not an additive wall-time breakdown. Sleep-based workloads measure latency and scheduling, not CPU efficiency.

## Correctness and cleanup

All 108 measured trials passed integral, histogram-total and sample-count checks and stopped their private instances cleanly. The main matrix processed 74.24M samples. Matched constant-fill histogram bundles are identical across training windows, repetitions and native/binary/JSON paths. The varying-weight controls also had zero observed bin-moment difference. These checks complement the ordinary correctness/recovery tests; a constant integrand alone cannot prove arbitrary numerical correctness.

The controller change uses a dedicated `(spawn_label, run_id)` query. Campaigns, scans, tuning and campaign histogram export no longer load full run summaries during child discovery. A regression holds an exclusive lock on `batches` while discovery succeeds, verifies parent/task/kind filtering, and excludes unlabeled children. Clippy, that regression, ten campaign database tests and the end-to-end child-source workflow across campaigns/scans/tuning pass. The Python benchmark suite also passes.

## Next measurements

1. Trace packet claim, start, completion, submission, feedback and merge times, correlated by batch/draw ID. This can distinguish queued work held by a worker from database waits, uneven waves and delayed feedback delivery.
2. Sweep larger histogram layouts and reproducible evaluation-time variation. The current fixed-delay tests do not reproduce a several-fold penalty at 1 ms when work is well balanced.
3. Replay the same real NLO sample stream with feedback enabled/disabled. Training and inference can sample different regions with different evaluator costs; a fixed stream removes that confound.

## Saved evidence

- [Full matrix and case timings](../../artifacts/benchmarks/synthetic-pipeline-20261203/report.md) · [HTML table](../../artifacts/benchmarks/synthetic-pipeline-20261203/report.html) · [CSV](../../artifacts/benchmarks/synthetic-pipeline-20261203/summary.csv)
- [Manifest](../../artifacts/benchmarks/synthetic-pipeline-20261203/inputs/manifest.json) · [Scientific/cleanup verification](../../artifacts/benchmarks/synthetic-pipeline-20261203/verification.json)
- [Packet-cap control](../../artifacts/benchmarks/synthetic-pipeline-20261203/balanced-cap/measurements.json)
- [Reusable suite](../../benchmarks/synthetic/suite.py) · [Evaluator kit](../../benchmarks/synthetic/README.md)
