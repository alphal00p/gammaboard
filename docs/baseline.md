# Performance baseline

Reference numbers for the current architecture: database model 22, FeynKit observable
protocol 5, additive task-performance series, cached campaign reductions, automatic
training-batch scheduling and per-evaluator queue views. Earlier experiments, raw data
and superseded designs are in git history (up to `07ee365c`).

Each number says where it comes from:

- **measured**: this build, with the command given;
- **carried over**: measured on the earlier commit named next to it. These do not
  describe the current repository or the current observables dependency, and need
  re-measuring later ([below](#carried-over)).

## Measured on this build

All numbers below come from one run of `python -m benchmarks baseline` (the commands
are in the [benchmark guide](benchmarking.md)) on 12 December 2026, on the commit that
follows `2481b16c`. Release binaries ran on itphlies, an AMD EPYC 9754 host,
restricted to physical cores 0–127. The host is shared: other users kept its 1-minute
load average between 183 and 603 during the 2.6-hour run, so treat times as
indicative; byte counts are the stable numbers. Every role was pinned to its own
cores, but nothing was reserved. The figures are copied to
[`benchmarks/2026-12-12/baseline`](benchmarks/2026-12-12/baseline); the run also
writes PDF versions of them.

This round went into the work queue: each evaluator process claims from its own view
of the ledger, work notifications say how many claims they are for, and the sampler
is told about finished results only while it is waiting for them. The throughput
table shows the effect: past 16 evaluator processes, throughput now stays at 2.3–3.0
million samples/s with 128 evaluators in three of the four configurations, where the
previous baseline fell to 1.1–1.3 million. Campaign reads stay fast: with 1,000
children, every dashboard read after the one-time cache build returns within 0.6 s
and the controller tick takes 0.11–0.17 s, with 2 or 8 children active. Amortization
with 16 evaluators and large batches is the noisiest corner and needs a quiet host.

### Process API overhead

What one sampler or evaluator call through the process API costs on top of the Python
callback: the adapter's wall time minus the matching callback time, which leaves
packing, validation, pipes, decoding or accumulation, cleanup and OS scheduling.
Medians over 3 repetitions, overhead per call cycle in µs and per sample in
parentheses.

| Samples per call | Sampler | Sampler + feedback | Evaluator | Evaluator + feedback |
|---:|---:|---:|---:|---:|
| 16 | 57 (3.6) | 119 (7.4) | 108 (6.7) | 106 (6.6) |
| 64 | 70 (1.1) | 115 (1.8) | 129 (2.0) | 121 (1.9) |
| 256 | 66 (0.26) | 101 (0.39) | 162 (0.63) | 173 (0.68) |
| 1,024 | 116 (0.11) | 164 (0.16) | 327 (0.32) | 337 (0.33) |
| 4,096 | 472 (0.12) | 537 (0.13) | 896 (0.22) | 1,190 (0.29) |
| 16,384 | 2,132 (0.13) | 2,524 (0.15) | 3,444 (0.21) | 3,495 (0.21) |
| 32,768 | 4,616 (0.14) | 4,886 (0.15) | 7,799 (0.24) | 7,874 (0.24) |
| 131,072 | 19,294 (0.15) | 19,631 (0.15) | 34,045 (0.26) | 42,531 (0.32) |

![Process API overhead per cycle and per sample](benchmarks/2026-12-12/baseline/overhead.png)

From about 1,000 samples per call the overhead stays below 0.35 µs per sample.

### Database I/O

Workers against a private database with no evaluation cost, so only the database path
is measured. With 256 samples per batch the sampler moves 0.56–0.91 million samples/s
and the evaluator 0.4. From 4,096 per batch the sampler sits at 2.0–4.7 million, apart
from one reading of 0.84 million (feedback, 2 I/O threads), and the evaluator at
3.0–4.3 million. More sampler I/O threads (up to 8) gave no consistent gain on this
host. The sampler's I/O lane was 96–100% busy in every configuration. The full table
is in the run's `summary.md`.

### Amortization

How much longer GammaBoard takes than a direct in-memory pipeline that runs the same
calibrated CPU work in the same batches with the same number of evaluators
(`100 × (direct rate / GammaBoard rate − 1)`); median over 3 repetitions, with the
lowest and highest repetition in parentheses. Negative repetitions are noise and are
kept.

5 µs of work per sample:

| Evaluators | Feedback | 128 per batch | 2,048 per batch | 32,768 per batch |
| ---: | --- | ---: | ---: | ---: |
| 1 | off | 98% (90 to 169) | 5.7% (0.4 to 8.2) | 1.6% (1.2 to 2.6) |
| 1 | on | 116% (104 to 158) | 5.3% (4.2 to 11) | −0.7% (−0.7 to −0.5) |
| 16 | off | 923% (838 to 940) | 93% (34 to 224) | 51% (12 to 90) |
| 16 | on | 1,213% (877 to 1,963) | 73% (38 to 106) | 42% (1.0 to 89) |

164 ms of work per batch, so the per-sample cost falls as the batch grows:

| Evaluators | Feedback | 128 per batch (1.2 ms/sample) | 2,048 (78 µs/sample) | 32,768 (4.9 µs/sample) |
| ---: | --- | ---: | ---: | ---: |
| 1 | off | 1.2% (1.1 to 2.6) | 1.9% (−1.7 to 6.7) | 4.2% (2.2 to 22) |
| 1 | on | 2.6% (1.0 to 3.5) | 2.7% (1.5 to 7.9) | 3.9% (1.4 to 7.4) |
| 16 | off | −0.2% (−2.3 to 4.0) | 0.0% (−3.7 to 0.5) | 16% (2.4 to 56) |
| 16 | on | 0.4% (−3.9 to 3.1) | 1.8% (1.0 to 2.1) | 11% (8.4 to 26) |

![Extra runtime against a direct pipeline](benchmarks/2026-12-12/baseline/amortization.png)

What matters is the time per batch. A 128-sample batch at 5 µs/sample is 0.6 ms of
work, and the round trip through the database costs more than that. Once a batch holds
about 160 ms of work, the extra runtime drops to 1–4% with one evaluator and to within
±2% with 16 evaluators up to 2,048 samples per batch. The exception is 16 evaluators
at 5 µs/sample, which still costs 11–16% at 164 ms per batch and 42–51% with 32,768
samples per batch: that fleet consumes 3.2 million samples/s, which is where database
I/O tops out on this host (above). Those 16-evaluator, large-batch ranges are wide
(1–90%) because a single repetition on the busy host can be several times slower;
that end needs a quiet-host run before it is compared with other numbers.

### Throughput scaling

Accepted samples per second as the number of evaluator processes grows. The
evaluators simulate a fixed delay per sample (a sleep, not CPU work) and share 16
physical cores; the sampler (4 I/O threads) and the database have 4 cores each. The
host's 1-minute load average stayed between 183 and 603 across the measured windows.
Million samples/s, median over 3 repetitions with the range in parentheses.

| Feedback | Delay | 1 | 4 | 16 | 64 | 128 |
|:---|---:|---:|---:|---:|---:|---:|
| off | zero | 1.49 (1.08–1.60) | 2.69 (1.73–2.97) | 4.30 (1.68–5.08) | 4.08 (1.59–4.33) | 3.00 (1.62–3.03) |
| off | 5 µs | 0.185 (0.182–0.191) | 0.751 (0.729–0.760) | 2.48 (1.46–2.80) | 3.33 (1.71–3.50) | 2.44 (2.28–3.38) |
| off | 200 µs | 0.0049 | 0.0202 | 0.0796 | 0.319 | 0.632 |
| on | zero | 1.66 (1.38–1.67) | 2.74 (2.27–2.97) | 3.17 (2.83–3.46) | 2.73 (2.02–2.99) | 1.16 (0.58–3.38) |
| on | 5 µs | 0.185 (0.174–0.189) | 0.740 (0.736–0.749) | 2.66 (2.50–2.76) | 2.24 (1.99–3.45) | 2.29 (1.43–3.93) |
| on | 200 µs | 0.0049 | 0.0208 | 0.0783 | 0.320 | 0.619 |

![Accepted throughput against evaluator processes](benchmarks/2026-12-12/baseline/frontier.png)

At 200 µs, and at 5 µs up to 4 evaluators, throughput is what the delay allows (the
dotted lines), so the pipeline keeps up. The ceiling is 2.7–4.3 million samples/s,
reached at 16 or 64 evaluators. With 128 processes on 16 cores, three of the four
configurations keep 2.3–3.0 million. Feedback with zero delay drops to 1.16 million
there, but its repetitions span 0.58–3.38 million, so that cell says little. Every
window passed the drift check (the sampler's accepted count and the evaluators'
completed count stayed within 10% of each other). The ceiling needs a quiet-host run
to confirm.

### Worker database traffic

16 synthetic evaluators and 1 sampler at ~440 samples/s; 120 s measured after a 120 s
warmup ([details](../benchmarks/db_traffic/README.md)).

| Role | Wire up / down (KiB/s) | Meter coverage up / down | Largest items |
| --- | --- | --- | --- |
| Evaluator, per worker | 6.6 / 3.8 (106 / 60 for all 16) | 81% / 77% | Batch completion ~72 KiB/s up and claims ~47 KiB/s down, all evaluators together; a performance report sends 3.1 kB and gets 117 B back |
| Sampler | 315 / 85 | 96% / 83% | Histogram publication ~243 KiB/s up; queue window ~77 KiB/s down |

The meter counts encoded payloads only. SQL text, protocol framing, leases and control
polling are not in it, so it undercounts.

### Campaign controller and dashboard reads

1,000 children with 2 or 8 of them active, and no worker processes
([details](../benchmarks/dashboard/README.md)). "Cold" means the campaign reduction
cache has never been built and is measured once; the other columns are medians of 3
repeats.

| Resource | Cold (ms) | Unchanged (ms) | After a change (ms) | Response |
| --- | --- | --- | --- | --- |
| **2 active** | | | | |
| Controller tick | 1,169 | 108 | 168 | — |
| Overview 30 s / 300 s / all | 1,886 / 1,057 / 435 | 71 / 82 / 54 | 81 / 98 / 69 | 6 kB |
| Diagnostics | 1,141 | 6.8 | 29 | 29 kB |
| Result and child table | 349 | 211 | 195 | 282 kB |
| Observables | 10,327 | 94 | 526 | 71 kB |
| Child catalog | 114 | 97 | 96 | 1.0 MB |
| **8 active** | | | | |
| Controller tick | 1,216 | 119 | 174 | — |
| Overview 30 s / 300 s / all | 1,228 / 368 / 140 | 125 / 192 / 112 | 136 / 203 / 116 | 6 kB |
| Diagnostics | 1,093 | 5.7 | 30 | 29 kB |
| Result and child table | 256 | 176 | 174 | 284 kB |
| Observables | 9,972 | 95 | 568 | 71 kB |
| Child catalog | 120 | 100 | 108 | 1.0 MB |

The controller tick is one `IntegrationCampaignRunner::tick()`: list the children,
read the cached result view (reducing only dirty children), plan the allocation and
write the controller output. Going from 2 to 8 active children barely moves the tick,
the diagnostics, the tables and the observables; the overview reads grow from
54–98 ms to 112–203 ms. Seeding both fixtures (2,000 children) took 23.2 min.

### GammaLoop: native versus process evaluator

The gg → HHH state, evaluated natively and through the process API, with training and
inference stages of about 30 s each; mean ± standard deviation over 3 repetitions,
with the native and process runs alternating. The sampler, evaluator and database each
had their own cores.

| Stage | Samples | Native (s) | Process (s) | Process / native |
|---|---:|---:|---:|---:|
| Training | 126,976 | 31.68 ± 1.94 | 29.23 ± 3.51 | 0.92 |
| Inference | 114,688 | 25.04 ± 2.59 | 25.54 ± 2.00 | 1.02 |

The two paths are within the repetition spread of each other (0.92–1.02). In all 6
native/process pairs (3 repetitions × 2 stages) the integral, the histograms and the
diagnostic counters came out identical.

### GammaLoop adapter transport

The same gg → HHH evaluator without a database: 8,192 samples per configuration, in
µs per sample, on one core.

| Batch | Values: native | Values: process | Ratio | Observables: native | Observables: process | Ratio |
|---:|---:|---:|---:|---:|---:|---:|
| 128 | 167.1 | 160.9 | 0.96 | 255.8 | 264.0 | 1.03 |
| 512 | 240.5 | 242.6 | 1.01 | 186.1 | 186.4 | 1.00 |
| 1,024 | 166.1 | 161.2 | 0.97 | 186.7 | 189.2 | 1.01 |

Both payload kinds stay within 4% of native. The 512-sample values row is slower for
both paths alike, which points at host load rather than transport; a quiet machine is
needed before these ratios are quoted more precisely.

Not yet measured on this build: the image build (carried over below), the GL638
hybrid link (needs a deployment of this release), protocol-5 observable payload sizes,
and a 128-evaluator run on separate nodes.

## Carried over

These were measured on the commits named in the Source column, before this release's
changes and against the observables dependency (`feynkit-observables`) as it was at
the time. They record what each change did when it was made; they do not describe the
current repository or the current `feynkit-observables` revision, and each needs
re-investigating before it is cited as current.

| Topic | Result | Source |
| --- | --- | --- |
| Image build | `slurm.py build gammaboard` with every cache empty, one UBELIX `epyc2` job with 32 CPUs and 128 GB (peak RSS 6.8 GiB): 48 min in total, of which `cargo build` 45 min. The image is 434 MiB; its smoke test generated and loaded a native GammaLoop state, ran FORM and took 32 samples through a sampler and an evaluator. | `461cc6a6` |
| Automatic training scheduling (603 trials) | `auto` cut task time by 14.5% with one slow worker, 9.1% with 5k-window stragglers and 6.7% in the 19-worker straggler case versus `cf423e10`. Summed NLO with full observables and 1k windows: 231.1 s on `36bd97a9`, 64.0 s on `cf423e10`, 61.7 s with `auto`. | [Automatic scheduling](benchmarks/automatic-scheduling-20261205.md), `faf8dc73`; selector unchanged |
| Campaign reduction cache | 1,000 children, 2 active: changed controller tick 3,962 → 176 ms, unchanged tick 4,329 → 116 ms, Diagnostics 201 → 26 ms; all 105 saved comparisons equal. | [Campaign resources](campaign-incremental-resources.md), `93e39751` |
| Observable requests | Unchanged large-campaign Observables read 530 → 7.22 ms; a 64 × 1024-bin regular response 10.9 MB → 210 kB. | `e12e44ee` |
| Observable transport, protocol 3 (centered moments kept in protocol 5) | Queue payload per batch: large sparse 309 → 1,193 kB, dense 68 → 125 kB versus protocol 1. Evaluate + reduce: large 27.9 → 81.5 ms, dense 177 → 960 ms. Cold 2-child campaign read 12.2 s (5.3 s after a change); unchanged reads return 347 B. | `07ee365c` (protocol-3 run) |
| GammaLoop metadata-only loading | LO ~125 → 8 ms, gg→hhh 125 → 2.6 ms, NLO (GL02) 2.37 s → 9.3 ms per first lookup; 0.5–2 ms when repeated in one process. | `07ee365c` |
| SummedFunctionMap evaluator | NLO task time 4.23× faster with vector-only output, 3.45× with full observables. | `9300922d` |
| Generation size | 131,072 or 262,144 samples per generation instead of 2,097,152: +11.5% / +10.4% throughput with feedback, +5.1% / +6.0% without (16 cores, ~5 µs/sample). Basis of the 262,144 default. | `a2fe46a` |
| Hybrid scale | 128 UBELIX evaluators + 6 local samplers: 7,342 samples/s, 90.5% evaluator compute wall time. | `8d53b8dc`, model 8 |

## Harnesses

The [benchmark guide](benchmarking.md) lists what each harness measures, its core
count and its smoke variant, plus the suites outside the baseline run.
