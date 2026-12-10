# Performance baseline

Reference numbers for the current architecture: database model 22, FeynKit observable
protocol 5, additive task-performance series, cached campaign reductions and automatic
training-batch scheduling. Earlier experiments, raw data and superseded designs are in
git history (up to `07ee365c`).

Each number says where it comes from:

- **measured**: this build, with the command given, on a local workstation;
- **carried over**: an earlier commit whose code path is unchanged in this release.

## Measured on this build

<!-- Filled by the final re-measurement before the release commit. -->

| Measurement | Result | Reproduce |
| --- | --- | --- |
| Worker database traffic, 16 synthetic evaluators + 1 sampler | pending | `benchmarks/db_traffic/run.sh OUTPUT 16 120 120` ([how](../benchmarks/db_traffic/README.md#running-it)) |
| Traffic-meter coverage of the PostgreSQL wire bytes | pending | same run |
| Campaign controller tick and dashboard reads, 1,000 children / 2 active | pending | `campaign_scaling.py` `seed --cases 1000:2`, `serve`, `measure --repeats 3`, `summary` ([how](../benchmarks/dashboard/README.md#one-build)) |

Not yet measured on this build: the GL638 hybrid link (needs a deployment of this
release), protocol-5 observable payload costs, and a 128-evaluator scale run.

## Carried over

| Topic | Result | Source |
| --- | --- | --- |
| Automatic training scheduling (603 trials) | `auto` cut task time by 14.5% with one slow worker, 9.1% with 5k-window stragglers and 6.7% in the 19-worker straggler case versus `cf423e10`. Summed NLO with full observables and 1k windows: 231.1 s on `36bd97a9`, 64.0 s on `cf423e10`, 61.7 s with `auto`. | [Automatic scheduling](benchmarks/automatic-scheduling-20261205.md), `faf8dc73`; selector unchanged |
| Campaign reduction cache | 1,000 children, 2 active: changed controller tick 3,962 → 176 ms, unchanged tick 4,329 → 116 ms, Diagnostics 201 → 26 ms; all 105 saved comparisons equal. | [Campaign resources](campaign-incremental-resources.md), `93e39751` |
| Observable requests | Unchanged large-campaign Observables read 530 → 7.22 ms; a 64 × 1024-bin regular response 10.9 MB → 210 kB. | `e12e44ee` |
| Observable transport, protocol 3 (centered moments kept in protocol 5) | Queue payload per batch: large sparse 309 → 1,193 kB, dense 68 → 125 kB versus protocol 1. Evaluate + reduce: large 27.9 → 81.5 ms, dense 177 → 960 ms. Cold 2-child campaign read 12.2 s (5.3 s after a change); unchanged reads return 347 B. | `07ee365c` (protocol-3 run) |
| GammaLoop metadata-only loading | LO ~125 → 8 ms, gg→hhh 125 → 2.6 ms, NLO (GL02) 2.37 s → 9.3 ms per first lookup; 0.5–2 ms when repeated in one process. | `07ee365c` |
| SummedFunctionMap evaluator | NLO task time 4.23× faster with vector-only output, 3.45× with full observables. | `9300922d` |
| Generation size | 131,072 or 262,144 samples per generation instead of 2,097,152: +11.5% / +10.4% throughput with feedback, +5.1% / +6.0% without (16 cores, ~5 µs/sample). Basis of the 262,144 default. | `a2fe46a` |
| Hybrid scale | 128 UBELIX evaluators + 6 local samplers: 7,342 samples/s, 90.5% evaluator compute wall time. | `8d53b8dc`, model 8 |

## Harnesses

| Question | Entry point |
| --- | --- |
| Worker database traffic and meter accuracy | [`benchmarks/db_traffic`](../benchmarks/db_traffic/README.md) |
| Campaign and dashboard reads at scale | [`benchmarks/dashboard`](../benchmarks/dashboard/README.md) |
| Training scheduling, transport and throughput | [`python -m benchmarks`](benchmarking.md) and the [synthetic suite](../benchmarks/synthetic/README.md) |
| Evaluator correctness without a database | [synthetic evaluator kit](../benchmarks/synthetic/README.md#check-without-a-database) (runs in CI) |
| GammaLoop pipelines and result reads, two builds side by side (needs GammaLoop states) | [`benchmarks/hepkit`](../benchmarks/hepkit/README.md) |
