# Benchmarks

One CLI produces separate PNG/SVG plots, CSV summaries, raw JSON, and a local
HTML index. Feedback off/on is paired by default. Use Linux, an optimized binary,
PostgreSQL tools, `taskset`, and Python with NumPy/matplotlib. The suite owns a
private database; no dashboard or running deployment is needed.

```bash
cargo build --locked --profile dev-optim --bin gammaboard
python3 -m venv .venv
.venv/bin/pip install numpy matplotlib
.venv/bin/python -m benchmarks all --quick --output results/quick
```

Open `results/quick/report.html`, or individual plots directly. Reports include
failed/unmeasured coverage rather than converting failures to zero throughput.
Use `--binary PATH` for another executable and `--python PATH` for its process
worker interpreter. `CARGO_TARGET_DIR` is honored. `just benchmark` is shorthand.

## Current suites and recorded evidence

| Question | Entry point | Recorded comparison |
| --- | --- | --- |
| Training barriers, uniform/guided scheduling and transport costs | [Consolidated synthetic/physics suite](../benchmarks/synthetic/README.md#consolidated-fixed-work-comparison) | [Automatic scheduling](benchmarks/automatic-scheduling-20261205.md) |
| Campaign controller and dashboard reads versus number of children | [Campaign dashboard reproduction](../benchmarks/dashboard/README.md) | [Baseline](baseline.md), [campaign scaling](campaign-incremental-resources.md) |
| Worker database bytes and how much of them the traffic meter sees | [Database traffic proxies](../benchmarks/db_traffic/README.md) | [Baseline](baseline.md) |
| Native/process evaluator correctness without a database | [Synthetic evaluator kit](../benchmarks/synthetic/README.md#check-without-a-database) | Tests run in CI |
| GammaLoop metadata, FeynKit observables and result pipelines | [Paired GammaLoop pipeline suite](../benchmarks/hepkit/README.md) | [Baseline](baseline.md) (protocol-3 figures, carried over) |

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
cargo build --release --locked --workspace --bins --example gammaloop_process
python -m benchmarks.gammaloop_ab \
  --binary target/release/gammaboard \
  --worker target/release/examples/gammaloop_process \
  --args /absolute/path/gammaloop-args.json \
  --seconds 30 --repetitions 3 --output /absolute/path/fresh-ab-results
```

The argument JSON is the same as the wrapper's `--describe` input. The harness
copies the state and executables, calibrates identical fixed sample budgets,
then alternates native/process order. Every trial uses a fresh managed PostgreSQL
instance, API service, one pinned sampler and one pinned evaluator. The external
GammaLoop child shares its evaluator's core. Both stages use GammaLoop
observables; inference restores the grid produced by Havana training. This
comparison requires the host's `gammaloop` feature until observables are decoupled.

`--seconds` targets each stage, so a training-plus-inference trial is about twice
that duration, plus instance setup/teardown. Task timestamps measure the whole
pipeline, including initialization and finalization; calibration and deployment
startup are excluded from the stage comparison. Raw cards, results, logs,
checksums, cleanup receipts, CSV measurements and an HTML report are retained.
Explicit `--cpus INFRA1,INFRA2,SAMPLER,EVALUATOR` and `--port-offset` are optional.
To compare a new implementation against saved measurements, pass both
`--train-samples N --inference-samples N` to reuse fixed budgets and skip
calibration. `--observable-format json` forces the Rust wrapper's JSON fallback;
`--observable-format binary` advertises compact transport (also the new default).

The [GammaLoop transport diagnostic](../benchmarks/gammaloop_transport/README.md)
isolates the production adapters and measures JSON conversion/copying costs,
payload sizes, and a typed-JSON alternative using the saved A/B inputs.

| Command | What it measures |
| --- | --- |
| `plan` | Planned cases and measurement budget |
| `frontier` | Accepted throughput through the actual sampler/evaluator pipeline |
| `sampler-io` | Inserts and result collection with lightweight consumers |
| `evaluator-io` | Claim/decode/submit against a prefilled queue |
| `protocol` | Rust/Python adapter time minus callback time; no database |
| `amortization` | Extra steady-state runtime versus a matched in-memory pipeline |
| `all` | Frontier, both I/O sweeps, and protocol; amortization is separate |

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

## Interpret results

**Frontier:** zero-delay evaluator doublings from 1 to 512, with sparse 5 µs,
200 µs, and 5 ms curves. Delays use batch sleeps with seeded 10% jitter, not CPU
work. Default modes transmit six-dimensional materialized samples with feedback
off/on; `--include-rng` adds compact inference. Batch defaults and exact points
are in [frontier.toml](../benchmarks/frontier.toml). These are selected scaling
curves, not an optimization search over every configuration. Readiness, stable
coverage, complete generation intervals, and accepted progress determine validity.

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
evaluators return values in both modes, so similar curves are expected.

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
`gammaboard benchmark`, the GammaLoop pipeline kit that the
[paired suite](../benchmarks/hepkit/README.md) builds on, and `record_performance`,
which the campaign fixture uses to publish worker reports through the production
path.

Use `--keep-instance /absolute/path` to retain stopped benchmark deployments for
later dashboard inspection. Each case writes `retained-instance.json` with its
instance path and restart command. Retention does not leave workers or services
running. See the [CLI guide](local-cli.md#inspecting-retained-or-imported-results).
