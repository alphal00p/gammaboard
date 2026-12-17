# Benchmarks

Two commands cover every kept harness:

- `python -m benchmarks smoke` runs each harness at toy size through its whole
  lifecycle: private deployment, run, measurement, report, teardown. It measures
  nothing; it checks that the harnesses still work. On a slow runner a toy window
  can be too short for sampler and evaluator progress to agree; `frontier` and
  `amortization` record such windows and fail only when none is adequate. Core CI
  runs it on every push, and the manual physics workflow runs the GammaLoop ones.
  It takes about 6 minutes, on 2 CPUs as on 128.
- `python -m benchmarks baseline` runs the full measurement once. It writes
  `summary.md` (the tables behind [the baseline](baseline.md)), the paper figures
  and a report per harness. It takes about 2.5 hours on 128 cores: 1.5 hours in
  the frontier and amortization sweeps and 25 minutes seeding the campaign fixture.

Both need Linux, the PostgreSQL server tools (`initdb`, `pg_ctl`, `psql`),
`taskset`, and a Python with the process SDK, matplotlib and psycopg. Each harness
owns its private database; no dashboard or running deployment is needed.

```bash
cargo build --release --locked --workspace --bins --features gammaloop \
  --example campaign_fixture --example campaign_tick --example campaign_publish \
  --example gammaloop_transport --example prepare_gammaloop --example synthetic_evaluator
target/release/examples/prepare_gammaloop "$PWD/results/gg_hhh"
python3 -m venv .venv
.venv/bin/pip install -e ./process_api/python matplotlib 'psycopg[binary]'
.venv/bin/python -m benchmarks smoke --binary target/release/gammaboard \
  --gammaloop-state "$PWD/results/gg_hhh" --output results/smoke
taskset -c 0-127 .venv/bin/python -m benchmarks baseline --binary target/release/gammaboard \
  --gammaloop-state "$PWD/results/gg_hhh" --cpu-limit 128 --output results/baseline
```

Examples are read from `examples/` next to `--binary` (`--examples DIR` to
override). Without `--gammaloop-state` the GammaLoop harnesses are skipped and
listed as such. The output directory holds `inputs/` (a copy of the binaries,
examples, harness sources and migrations it ran with, so a rebuild cannot change a
running suite), one directory per harness, `summary.md`/`summary.json` and a
`report.html` index. Harness code is imported when the run starts, but run cards,
proxies and `frontier.toml` are still read from the tree, so leave the checkout
alone until the run finishes. A failing harness does not stop the others; the
command exits non-zero and its directory keeps `failure.txt`. `--only NAME...`
reruns a subset into a fresh output directory.

| Harness | Baseline | Cores | Smoke |
| --- | --- | --- | --- |
| `protocol` | Process API overhead per call (paper Fig. 4): batches 16–131,072, 3 repetitions | 2 | 2 batches, 1 repetition |
| `io` | Sampler and evaluator database I/O, batches 256–131,072 | up to 32 | 2 batches, 1 thread |
| `amortization` | Extra runtime versus a direct pipeline (Fig. 5): 5 µs/sample and 164 ms/batch sweeps, 1/16 evaluators, batches 128/2,048/32,768, 3 repetitions | 25 | 1 evaluator, 1 batch per sweep |
| `frontier` | Accepted throughput (Fig. 6): 0/5/200 µs per sample, 1–128 evaluator processes on 16 cores, feedback off/on, 3 repetitions, 12 s windows (24 s from 64 evaluators) | 24 | 5 µs, 1–2 evaluators |
| `db_traffic` | Worker database bytes and meter coverage, 16 evaluators, 120 s window | 20 | 1 evaluator, 15 s |
| `campaign` | Campaign controller and dashboard reads, 1,000 children with 2 and 8 active | 8 | 2 children |
| `gammaloop_ab` | Native versus process GammaLoop (Table 1), 30 s stages, 3 repetitions | 4 | 2,048 samples |
| `gammaloop_transport` | In-process adapter costs, batches 128/512/1,024 | 1 | one batch |
| `synthetic` | Smoke only: native vs process-wrapper moments, traced fixed-stream replay | 4 | |
| `hepkit` | Smoke only: one GammaLoop task on a replayed stream ([README](../benchmarks/hepkit/README.md)) | 4 | 2,048 samples |

Smoke layouts may put several roles on one CPU so they fit a small CI runner.
The baseline pins roles to disjoint physical cores, but the host is not reserved:
on a shared machine, treat times as indicative and say so next to the numbers.
`CARGO_TARGET_DIR` is honored for the default `--binary`. `just benchmark` is
shorthand for `python3 -m benchmarks`.

## Other suites and recorded evidence

| Question | Entry point | Recorded comparison |
| --- | --- | --- |
| Training barriers, uniform/guided scheduling and transport costs | Removed; the consolidated synthetic/physics suite is in git history up to `f553f6bd` | None kept; the 5 December study is in git history up to `b7d368c5` |
| Native/process evaluator correctness without a database | [Synthetic evaluator kit](../benchmarks/synthetic/README.md#check-without-a-database) | Tests run in CI |
| GammaLoop metadata, FeynKit observables and result pipelines, two builds side by side | Removed; the paired GammaLoop pipeline suite is in git history up to `f553f6bd` | None kept; the protocol-3 figures are in git history up to `b7d368c5` |

[The baseline](baseline.md) separates numbers measured on the current build from
ones carried over from earlier commits. Recorded numbers are tied to their
source/fixture hashes; they are not claims about whatever `main` contains today.

## Choose a measurement

For a controlled workload without a physics state, use the [synthetic evaluator kit](../benchmarks/synthetic/README.md). It runs the same evaluator natively or through the process API, with configurable delay, CPU work, histogram size and occupancy.

For a real GammaLoop workload, the [Rust process wrapper example](../process_api/examples/rust_gammaloop/README.md#compare-the-execution-paths)
provides matched native/process run cards and numerical parity checks. Its
values-only mode also runs on a GammaBoard host built without GammaLoop.

For a real-instance A/B measurement with observable accumulation in **both**
training and inference:

```bash
cargo build --release --locked --workspace --bins --features gammaloop
python -m benchmarks.gammaloop_ab \
  --binary target/release/gammaboard \
  --worker target/release/gammaloop_process \
  --args /absolute/path/gammaloop-args.json \
  --seconds 30 --repetitions 3 --output /absolute/path/fresh-ab-results
```

The argument JSON is the same as the wrapper's `--describe` input. The harness
copies the state and executables, calibrates identical fixed sample budgets,
then alternates native/process order. Every trial uses a fresh managed PostgreSQL
instance, API service, one pinned sampler and one pinned evaluator. The external
GammaLoop child shares its evaluator's core. Both stages use GammaLoop
observables; inference restores the grid produced by Havana training. This
comparison requires the host's `gammaloop` feature for its native arm.

`--seconds` targets each stage, so a training-plus-inference trial is about twice
that duration, plus instance setup/teardown. Task timestamps measure the whole
pipeline, including initialization and finalization; calibration and deployment
startup are excluded from the stage comparison. Raw cards, results, logs,
checksums, cleanup receipts, CSV measurements and an HTML report are retained.
Explicit `--cpus INFRA1,INFRA2,SAMPLER,EVALUATOR` and `--port-offset` are optional.
To compare a new implementation against saved measurements, pass both
`--train-samples N --inference-samples N` to reuse fixed budgets and skip
calibration.

The [GammaLoop transport diagnostic](../benchmarks/gammaloop_transport/README.md)
isolates the production adapters: warmed native and process calls for values and
observables, without a database.

| Command | What it measures |
| --- | --- |
| `plan` | Planned cases and measurement budget |
| `frontier` | Accepted throughput through the actual sampler/evaluator pipeline |
| `sampler-io` | Inserts and result collection with lightweight consumers |
| `evaluator-io` | Claim/decode/submit against a prefilled queue |
| `protocol` | Rust/Python adapter time minus callback time; no database |
| `amortization` | Extra steady-state runtime versus a matched in-memory pipeline |
| `smoke` / `baseline` | Every kept harness, as above |

```bash
python -m benchmarks frontier --output results/frontier
python -m benchmarks sampler-io --io-threads 1 4 --output results/sampler
python -m benchmarks evaluator-io --output results/evaluator
python -m benchmarks protocol --batch-sizes 16 1024 32768 131072 --output results/protocol
python -m benchmarks amortization --workers 1 --wait 16 --target-batch-seconds 0.16384 --output results/amortization
```

`--quick` reduces counts/repetitions; `--max-evaluators`, `--cpu-limit`,
`--memory-mib`, `--duration`, and `--repetitions` bound resources/runtime.
`--memory-mib` covers estimated I/O payloads, not PostgreSQL cache or worker memory.
CPU groups are disjoint but the host is not reserved exclusively. Use `--help`
for targeted overrides; explicit settings must fit the machine.

## Two-node scaling

The frontier on one host stops at the cores the evaluators share. To show where
the pipeline itself saturates, `--evaluator-launcher` starts the evaluators on
another machine and leaves this one to PostgreSQL, the service and the sampler:

```bash
sbatch --account=... --export=ALL,GAMMABOARD_BINARY=/path/to/gammaboard benchmarks/scaling.sbatch
```

[scaling.sbatch](../benchmarks/scaling.sbatch) asks for two exclusive nodes and
runs the dense frontier of [scaling.toml](../benchmarks/scaling.toml): 16 to 2048
mock evaluators at 5 µs, 200 µs and 5 ms per sample, feedback off and on, three
repetitions. The database is created on the first node's local scratch and
discarded; results go to `results/scaling-<job>` on the shared filesystem. The
evaluators only sleep, so one machine holds all of them; the report lists the
busiest evaluator machine's CPU use per configuration (`evaluator_host_cpu_busy`)
to confirm it. `--nodes=3` splits the evaluators over two machines as a
cross-check. The curves measure pipeline capacity, not parallel CPU efficiency.

All evaluators of a task write their telemetry to the same database rows, so the
reports of a large fleet queue on one another: at 2048 evaluators reporting every
2 s no window was valid. `max_evaluator_reports_per_second` (256) therefore
lengthens the evaluators' report interval above 512 evaluators, to 4 s at 1024 and
8 s at 2048, and stretches the window to hold six reports. The manifest records
the interval per fleet size (`evaluator_telemetry_interval_ms`).

Without SLURM, an empty launcher runs the evaluators on this host over TCP:

```bash
python -m benchmarks frontier --dense --suite benchmarks/scaling.toml --workers 16 64 \
    --database-host 127.0.0.1 --evaluator-launcher '' --output results/scaling-local
```

## Interpret results

**Frontier:** the standalone command runs zero-delay evaluator doublings from 1
to 512, with sparse 5 µs, 200 µs, and 5 ms curves. The baseline runs the dense
paper grid instead: every evaluator count at 0, 5 and 200 µs, evaluator processes
sharing 16 cores (`evaluator_cores`), three repetitions that rotate the point order
and reverse every other one (`repetitions`). Each point is a fresh run; figures
show medians with the full range across repetitions shaded. Delays use batch
sleeps with seeded 10% jitter, not CPU work. Default modes transmit six-dimensional materialized samples with feedback
off/on; `--include-rng` adds compact inference. Batch defaults and exact points
are in [frontier.toml](../benchmarks/frontier.toml). These are selected scaling
curves, not an optimization search over every configuration. Readiness, stable
coverage, complete generation intervals, and accepted progress determine validity.

Each measurement window lasts at least `measurement_seconds` (12 s), or
`large_fleet_measurement.seconds` (24 s) from `large_fleet_measurement.workers` (64)
evaluators up; slow batches and generations lengthen it further. Every worker reports
every 2 s (`telemetry_interval_ms`), so 12 s holds only about six reports, and
windows at 64–128 evaluators were rejected for drift between the sampler's accepted
and the evaluators' evaluated counts. The manifest records each fleet size's floor
(`base_measurement_seconds`) and each result row its actual window
(`measurement_seconds`). Rows also keep the host's load average at the window's start
and end (`window_load_average`); the report table shows the 1-minute range per
configuration (**host load 1m**), so windows taken while the shared host was busy
stand out. Results saved before these fields existed show — there.

**I/O:** warmed database-path capacities, including serialization, with sampler
arithmetic or evaluator arithmetic bypassed. Default batches span 256–131,072;
sampler threads default to 1, 2, 4, 8 within the CPU budget. Reports include batches/s
and encoded MiB/s (excluding WAL/network framing). I/O busy at or below 90% prints
an unsaturated warning. High busy includes database waits; it does not prove
hardware saturation. `--profile` records database waits for diagnosis.

**Protocol:** production adapters and writable callback arrays, including packing,
validation, conversion/accumulation, cleanup, pipes, and scheduling. Subtracts
paired callback time; this is adapter overhead, not pure IPC latency. Sampler
measurements retain native generations; training includes feedback. Ordinary
evaluators return values in both modes, so similar curves are expected. Each
repetition (`--repetitions`, default 3) is a separate helper process; every other
one runs the batch sizes in reverse.

**Amortization:** real calibrated CPU work, paired with a direct in-memory reference.
Defaults: 1/16 evaluators, five batches from 128 to 32,768, three repeats, feedback
off/on. Requires 25 physical cores at default allocation; reduce workers on smaller
machines. `--target-batch-seconds` varies work/sample with batch size, plotting
measured cost/sample; otherwise cost/sample stays fixed. Extra runtime is
`100 × (direct_rate / gammaboard_rate − 1)`; negative observations are retained.
Warmup/draining are excluded. This excludes adaptive-model optimization, GPUs,
large histogram payloads, and multi-host networking.

Large batches can reduce throughput through memory/copy/database pressure; queue
limits may also change under a memory budget. Start with the production **32,768**
transport cap and **262,144** generation cap, then remeasure the intended workload.
Compare matching CPU allocations, batch/generation settings, and cache conditions;
protocol or isolated I/O improvements alone do not establish end-to-end gains.

[Saved measurements](benchmarks/README.md) keep their original settings and
source provenance; use current runs to judge current code. The Python harnesses
live in [benchmarks/](../benchmarks/). [src/benchmark/](../src/benchmark/) is the
Rust side: the I/O, protocol and amortization measurements behind
`gammaboard benchmark`, and `record_performance`,
which the campaign fixture uses to publish worker reports through the production
path.

Use `--keep-instance /absolute/path` to retain stopped benchmark deployments for
later dashboard inspection. Each case writes `retained-instance.json` with its
instance path and restart command. Retention does not leave workers or services
running. See the [CLI guide](local-cli.md#inspecting-retained-or-imported-results).
