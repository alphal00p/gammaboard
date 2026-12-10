# Performance baseline

Reference numbers for the current architecture: database model 22, FeynKit observable
protocol 5, additive task-performance series, cached campaign reductions and automatic
training-batch scheduling. Earlier experiments, raw data and superseded designs are in
git history (up to `07ee365c`).

Each number says where it comes from:

- **measured**: this build, with the command given;
- **carried over**: measured on the earlier commit named next to it. These do not
  describe the current repository or the current observables dependency, and need
  re-measuring later ([below](#carried-over)).

## Measured on this build

All numbers below except the image build come from one run of
`python -m benchmarks baseline` (the commands are in the
[benchmark guide](benchmarking.md)) on 10 December 2026, on the commit that follows
`461cc6a6`. Release binaries ran on itphlies, an AMD EPYC 9754 host, restricted to
physical cores 0–127. The host is shared: other users kept its 1-minute load average
between 140 and 610, mostly near 300, during the 2.4-hour run, so treat times as
indicative; byte counts are the stable numbers. Every role was pinned to its own
cores, but nothing was reserved. The figures are copied to
[`benchmarks/2026-12-10/baseline`](benchmarks/2026-12-10/baseline); the run also
writes PDF versions of them. The image was built on a UBELIX allocation.

The architectural work in this release went into small-batch work, stricter and
consistent storage, and above all fast feedback to the user. The campaign table shows
the last: with 1,000 children, every dashboard read after the one-time cache build
returns within 0.75 s and the controller tick takes about 0.2 s, with 2 or 8 children
active. The highest-throughput end (amortization with 16 evaluators and large batches,
throughput past 16 evaluators) came out lower than earlier runs on a quiet host. That
is plausible after these changes, but it needs confirming on a quiet host before it
counts as a regression.

### Process API overhead

What one sampler or evaluator call through the process API costs on top of the Python
callback: the adapter's wall time minus the matching callback time, which leaves
packing, validation, pipes, decoding or accumulation, cleanup and OS scheduling.
Medians over 3 repetitions, overhead per call cycle in µs and per sample in
parentheses.

| Samples per call | Sampler | Sampler + feedback | Evaluator | Evaluator + feedback |
|---:|---:|---:|---:|---:|
| 16 | 77 (4.8) | 169 (11) | 137 (8.6) | 132 (8.2) |
| 64 | 74 (1.2) | 139 (2.2) | 144 (2.2) | 143 (2.2) |
| 256 | 104 (0.41) | 167 (0.65) | 253 (0.99) | 245 (0.96) |
| 1,024 | 216 (0.21) | 282 (0.28) | 445 (0.43) | 367 (0.36) |
| 4,096 | 615 (0.15) | 784 (0.19) | 1,453 (0.35) | 1,384 (0.34) |
| 16,384 | 2,674 (0.16) | 2,515 (0.15) | 4,768 (0.29) | 4,969 (0.30) |
| 32,768 | 4,343 (0.13) | 4,752 (0.15) | 8,744 (0.27) | 9,404 (0.29) |
| 131,072 | 19,912 (0.15) | 22,057 (0.17) | 106,007 (0.81) | 98,703 (0.75) |

![Process API overhead per cycle and per sample](benchmarks/2026-12-10/baseline/overhead.png)

From about 1,000 samples per call the overhead stays below 0.5 µs per sample. The
evaluator's 131,072 point is the noisiest: its three repetitions span 0.25–0.9 µs per
sample.

### Database I/O

Workers against a private database with no evaluation cost, so only the database path
is measured. With 256 samples per batch the sampler moves 0.4–0.8 million samples/s
and the evaluator 0.3. From 4,096 per batch both sit at 2.4–4.5 million, apart from
three sampler readings (0.76, 1.60 and 1.63 million) that follow no setting. More
sampler I/O threads (up to 8) gave no consistent gain on this host. The full table is
in the run's `summary.md`.

### Amortization

How much longer GammaBoard takes than a direct in-memory pipeline that runs the same
calibrated CPU work in the same batches with the same number of evaluators
(`100 × (direct rate / GammaBoard rate − 1)`); median over 3 repetitions, with the
lowest and highest repetition in parentheses. Negative repetitions are noise and are
kept.

5 µs of work per sample:

| Evaluators | Feedback | 128 per batch | 2,048 per batch | 32,768 per batch |
| ---: | --- | ---: | ---: | ---: |
| 1 | off | 138% (129 to 166) | 12% (12 to 16) | 6.5% (−2.1 to 27) |
| 1 | on | 196% (138 to 279) | 7.8% (6.5 to 29) | 2.2% (2.2 to 2.3) |
| 16 | off | 940% (807 to 1,046) | 102% (73 to 105) | 27% (5.5 to 248) |
| 16 | on | 1,089% (904 to 1,112) | 122% (119 to 218) | 14% (−9.3 to 655) |

164 ms of work per batch, so the per-sample cost falls as the batch grows:

| Evaluators | Feedback | 128 per batch (1.25 ms/sample) | 2,048 (78 µs/sample) | 32,768 (5 µs/sample) |
| ---: | --- | ---: | ---: | ---: |
| 1 | off | 2.9% (2.7 to 8.9) | 5.0% (0.0 to 7.5) | 7.3% (4.2 to 27) |
| 1 | on | 6.7% (2.1 to 11) | 2.1% (0.1 to 6.9) | 4.9% (2.4 to 19) |
| 16 | off | 1.9% (−0.3 to 2.1) | 1.6% (0.4 to 3.6) | 19% (1.0 to 100) |
| 16 | on | 2.7% (0.5 to 3.8) | 7.4% (5.0 to 11) | 18% (2.7 to 78) |

![Extra runtime against a direct pipeline](benchmarks/2026-12-10/baseline/amortization.png)

What matters is the time per batch. A 128-sample batch at 5 µs/sample is 0.6 ms of
work, and the round trip through the database costs more than that. Once a batch holds
about 160 ms of work, the extra runtime drops to 2–7%. The exception is 16 evaluators
at 5 µs/sample, which still costs 14–27%: that fleet consumes 3.2 million samples/s,
which is where database I/O tops out on this host (above). Ranges at 32,768 are wide
because a single repetition on the busy host can be several times slower; the
large-batch end needs a quiet-host run before it is compared with earlier numbers.

### Throughput scaling

Accepted samples per second as the number of evaluator processes grows. The
evaluators simulate a fixed delay per sample (a sleep, not CPU work) and share 16
physical cores; the sampler (4 I/O threads) and the database have 4 cores each. Other
users' work already kept even the least busy of these cores 46–60% busy when the run
started. Million samples/s, median over 3 repetitions with the range in parentheses.

| Feedback | Delay | 1 | 4 | 16 | 64 | 128 |
|:---|---:|---:|---:|---:|---:|---:|
| off | zero | 1.42 (1.37–1.67) | 2.30 (2.19–2.45) | 3.28 (3.11–3.31) | 2.18 (1.79–2.27) | 1.12 (0.90–1.14) |
| off | 5 µs | 0.187 (0.178–0.190) | 0.743 (0.725–0.752) | 2.64 (1.92–2.91) | 2.35 (1.43–2.61) | 1.18 (0.70–1.54) |
| off | 200 µs | 0.0048 | 0.0194 | 0.0791 | 0.311 | 0.618 |
| on | zero | 0.962 (0.894–1.33) | 1.51 (1.42–2.01) | 2.44 (1.49–2.54) | 1.64 (1.36–2.04) | 1.16 (1.08–1.75) |
| on | 5 µs | 0.182 (0.172–0.189) | 0.732 (0.727–0.734) | 2.67 (1.88–2.69) | 1.53 (1.38–2.06) | 1.26 (one repetition) |
| on | 200 µs | 0.0049 | 0.0200 | 0.0794 | 0.316 | 0.627 |

![Accepted throughput against evaluator processes](benchmarks/2026-12-10/baseline/frontier.png)

At 200 µs, and at 5 µs up to 4 evaluators, throughput is what the delay allows (the
dotted lines), so the pipeline keeps up. The ceiling is 2.4–3.3 million samples/s at
16 evaluators, the same range as the database I/O above. Past 16 processes on 16
cores it falls, to 1.1–1.3 million at 128. Two of the three repetitions of the
feedback, 5 µs, 128-evaluator case were rejected because the sampler's accepted count
and the evaluators' completed count drifted more than 10% apart during the window,
so that cell rests on one repetition. The ceiling and the fall past 16 processes need
a quiet-host run to confirm.

### Worker database traffic

16 synthetic evaluators and 1 sampler at ~436 samples/s; 120 s measured after a 120 s
warmup ([details](../benchmarks/db_traffic/README.md)).

| Role | Wire up / down (KiB/s) | Meter coverage up / down | Largest items |
| --- | --- | --- | --- |
| Evaluator, per worker | 6.8 / 3.9 (109 / 63 for all 16) | 77% / 73% | Batch completion ~70 KiB/s up and claims ~47 KiB/s down, all evaluators together; a performance report sends 3.1 kB and gets 117 B back |
| Sampler | 317 / 85 | 96% / 82% | Histogram publication ~245 KiB/s up; queue window ~77 KiB/s down |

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
| Controller tick | 1,175 | 145 | 203 | — |
| Overview 30 s / 300 s / all | 2,401 / 1,254 / 452 | 579 / 147 / 57 | 89 / 115 / 86 | 6 kB |
| Diagnostics | 1,200 | 5.4 | 36 | 29 kB |
| Result and child table | 288 | 251 | 250 | 282 kB |
| Observables | 9,827 | 103 | 725 | 71 kB |
| Child catalog | 110 | 126 | 146 | 1.0 MB |
| **8 active** | | | | |
| Controller tick | 971 | 153 | 204 | — |
| Overview 30 s / 300 s / all | 1,604 / 1,142 / 508 | 601 / 290 / 166 | 161 / 203 / 124 | 6 kB |
| Diagnostics | 1,096 | 10 | 41 | 29 kB |
| Result and child table | 267 | 285 | 212 | 284 kB |
| Observables | 11,829 | 106 | 665 | 71 kB |
| Child catalog | 143 | 147 | 120 | 1.0 MB |

The controller tick is one `IntegrationCampaignRunner::tick()`: list the children,
read the cached result view (reducing only dirty children), plan the allocation and
write the controller output. Going from 2 to 8 active children barely moves the
unchanged and changed reads. The 30 s overview is still settling over its three
unchanged repeats. Seeding both fixtures (2,000 children) took 23.6 min.

### GammaLoop: native versus process evaluator

The gg → HHH state, evaluated natively and through the process API, with training and
inference stages of about 30 s each; mean ± standard deviation over 3 repetitions,
with the native and process runs alternating. The sampler, evaluator and database each
had their own cores.

| Stage | Samples | Native (s) | Process (s) | Process / native |
|---|---:|---:|---:|---:|
| Training | 75,776 | 21.06 ± 0.80 | 21.88 ± 3.28 | 1.04 |
| Inference | 120,832 | 30.36 ± 6.07 | 32.27 ± 3.94 | 1.06 |

The process path costs 4–6% here, which is inside the repetition spread. In all 6
native/process pairs (3 repetitions × 2 stages) the integral, the histograms and the
diagnostic counters came out identical.

### GammaLoop adapter transport

The same gg → HHH evaluator without a database: 8,192 samples per configuration, in
µs per sample, on one core.

| Batch | Values: native | Values: process | Ratio | Observables: native | Observables: process | Ratio |
|---:|---:|---:|---:|---:|---:|---:|
| 128 | 181.1 | 182.8 | 1.01 | 238.0 | 309.2 | 1.30 |
| 512 | 168.3 | 172.6 | 1.03 | 305.0 | 202.6 | 0.66 |
| 1,024 | 170.5 | 176.5 | 1.04 | 212.9 | 190.8 | 0.90 |

Values-only transport costs 1–4%. The observable columns swing both ways (0.66–1.30)
with the host load, so they set no ratio; a quiet machine is needed for that.

### Image build

`slurm.py build gammaboard` in a fresh workspace, so every cache was empty: one job on
UBELIX `epyc2` with 32 CPUs and 128 GB (peak RSS 6.8 GiB). Built from `461cc6a6`.

| Phase | Seconds |
| --- | --- |
| Builder base image | 53 |
| Runtime base image | 37 |
| Application image (of which `cargo build` 2,706) | 2,740 |
| Provider smoke image | 11 |
| Smoke test | 25 |
| Whole job | 2,878 (48 min) |

The image is 434 MiB. The smoke test generated and loaded a native GammaLoop state, ran
FORM, started the services, took 32 samples through a sampler and an evaluator, and ran
an external sampler image.

Not yet measured on this build: the GL638 hybrid link (needs a deployment of this
release), protocol-5 observable payload sizes, and a 128-evaluator run on separate
nodes.

## Carried over

These were measured on the commits named in the Source column, before this release's
changes and against the observables dependency (`feynkit-observables`) as it was at
the time. They record what each change did when it was made; they do not describe the
current repository or the current `feynkit-observables` revision, and each needs
re-investigating before it is cited as current.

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

The [benchmark guide](benchmarking.md) lists what each harness measures, its core
count and its smoke variant, plus the suites outside the baseline run.
