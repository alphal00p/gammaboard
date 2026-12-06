# Synthetic evaluator kit

The `unit` evaluator provides a controlled workload without a physics state.
It returns `1`, or `x[value_coordinate]`. Their integrals over the unit cube
are `1` and `0.5`. Optional histograms use distinct names with the same title;
each histogram's bin contributions sum to that sample's integrand value.
GammaBoard applies sampling weights once, in the usual reduction path.
The first coordinate chooses a starting bin; histogram and fill offsets wrap
cyclically. These are synthetic fills for measuring the pipeline, not physical
distributions. Second moments are the squared contribution of each independent
sample in each bin.

## Controls

| Setting under `[evaluator]` | Effect |
| --- | --- |
| `continuous_dims`, `discrete_dims` | Input coordinate payload size |
| `value_coordinate = 0` | Nonconstant feedback with known integral; omit for constant one |
| `timing.per_sample_seconds` | Requested delay per sample, combined into one sleep per batch |
| `timing.overhead_seconds` | Fixed delay per evaluation call |
| `timing.sigma_per_sample_seconds`, `timing.sigma_overhead_seconds`, `timing.seed` | Reproducible batch-duration jitter; zero by default |
| `cpu_iterations_per_sample` | Fixed arithmetic work, independently of sleep |
| `observables.histograms` | Number of histograms |
| `observables.bins` | Bins per histogram; primarily controls layout/reduction size |
| `observables.filled_bins_per_sample` | Occupied bins per histogram/sample; controls sparse output size |
| `observables.vary_weights`, `observables.seed` | Deterministic variation of relative bin contributions, useful for compression comparisons |
| `fail_on_batch_nrs`, `fail_on_build` | Existing failure injection; batch numbers are local to each evaluator instance |

Omit `observables` to disable them. Histogram counts must be positive, occupancy
must be between one and the bin count, and the total layout is limited to one
million bins. Configured size means a histogram layout and occupancy, **not an
exact number of compressed bytes**. Values vary with compression and batch size.
`vary_weights` changes the split only when more than one bin is filled.

Observable accumulation currently requires the `gammaloop` build feature, but
does not load GammaLoop or require a generated state. Values-only builds work
without that feature and reject histogram configurations explicitly. Selecting
a scalar/vector accumulator on a histogram-capable evaluator skips histogram
construction and transmission entirely.

Sleep simulates latency, not CPU consumption. Short per-sample sleeps are combined
to avoid one OS timer call per sample. Diagnostics expose requested and actual
sleep time and the number of samples that constructed observables. Jitter is
stable for identical batches; changing packet boundaries can change it. Values
and histogram contributions remain stable across packet boundaries and workers.

## Native and subprocess execution

[run-native.toml](run-native.toml) and [run-process.toml](run-process.toml) use the
same workload, with a short synthetic training stage and an inference stage.
Build the subprocess wrapper with:

```bash
cargo build --locked --profile dev-optim --example synthetic_evaluator
```

The process card points to `target/dev-optim/examples/synthetic_evaluator` relative
to the repository's resource folder. Adjust `command` for another build directory
or remote worker installation. The wrapper uses the production evaluator contract
and codecs. It defaults to binary transport; append `--format json` to its command
for a JSON comparison. Use `fixed_batch_size = 16` under
`[sampler_aggregator_runner_params.queue]` with the supplied JSON workload to stay
below the protocol's 16 MiB JSON frame limit. It writes no sampler artifacts.

For vector-only comparisons, replace each task's accumulator with
`accumulator = { config = "scalar" }` in either card. For full observables, use
`accumulator = { config = { kind = "gammaloop" } }` as supplied.

## Check without a database

```bash
target/dev-optim/examples/synthetic_evaluator --describe benchmarks/synthetic/args.json
target/dev-optim/examples/synthetic_evaluator --check benchmarks/synthetic/args.json \
  --samples 16 --repetitions 5 > synthetic-binary.json
target/dev-optim/examples/synthetic_evaluator --check benchmarks/synthetic/args.json \
  --format json --samples 16 --repetitions 5 > synthetic-json.json
```

The check compares native and subprocess accumulated results and feedback, using
both values-only and observable requests. It reports warmed batch timings after
three unmeasured calls, and fails on any result mismatch. Timings include host
reduction and, for the process path, encoding/adapters. They exclude startup,
sampler work, database submission and result serialization. Keep batch sizes small
when using large histogram layouts, especially with JSON. This check is a local
baseline, not an end-to-end throughput measurement.

## Isolating other costs

Pair this evaluator with the existing `naive_monte_carlo` sampler controls:
`training_window_samples = 0` means inference; a positive value creates a feedback
barrier. `generation_timing`, `ingest_timing` and `update_timing` independently
simulate generation, feedback ingestion and a completed training update. These
exercise the protocol without model optimization. Use Havana or the real process
sampler afterwards to measure their additional work.

Useful comparisons, changing one axis at a time:

1. Zero delay/no observables, then sleep, then fixed CPU work: scheduling versus
   computational limits. Keep requested and actual sleep time separate.
2. Fixed layout with varying occupancy, then fixed occupancy with varying bin
   count: transport volume versus layout copying/merging. Include repeated and
   varying weights to expose compression sensitivity.
3. Native, process binary, process JSON; first call versus warmed calls: startup,
   schema transfer and steady-state adapter costs.
4. Inference, training with zero feedback cost, then delayed feedback/update:
   protocol overhead versus unavoidable sampler blocking.
5. Batch size, generation size, training window and worker count independently:
   database round trips, load balancing and end-of-window stragglers.
6. Checkpoint/publication cadence, retained completed history, and injected worker
   failures: maintenance overhead and recovery behavior.

Use the existing [I/O and full-pipeline benchmarks](../../docs/benchmarking.md) for
database/runner measurements. Record actual payload bytes, database wait events,
accepted samples, queue occupancy and latency distributions alongside throughput.
Fixed CPU placement, warmup, repeated trials and identical sample budgets remain
necessary; sleep-based results alone cannot establish CPU efficiency.

The consolidated suite below adds per-batch traces through insertion, claim,
evaluation, submission, feedback and merge, plus controlled stragglers and a slow
worker. Network fault injection and complete before/after-codec byte accounting
remain separate work. Host-monotonic trace times can be compared within these
single-host trials; do not subtract unsynchronized clocks across remote workers.

## Consolidated fixed-work comparison

`consolidated` combines the real-integrand replays, synthetic protocol controls,
and automatic-selector tests. It runs inference and declared feedback windows
without sampler adaptation. Native unit cases retain their deterministic sampler;
real integrands and changing-cost cases use `fixed_sampler.py`, which can repeat
a frozen stream and restore partial draws without changing point order or weights.

Prepare fixtures with `prepare_consolidated --help`. Supply an existing NLO
capture, a gg → HHH run card, the `capture_replay` executable and the process SDK's
Python interpreter. NLO uses `SummedFunctionMap`; the generated libraries must
already exist. The capture example accepts `--uniform` and `--components` for
untrained proposals. Prepare from an unrestricted shell or pass 22 physical CPUs
explicitly. The fixture manifest hashes states, streams and external scripts.

Build each desired revision with identical release/features/compiler settings.
`freeze_versions ROOT --version NAME REPOSITORY RELEASE_DIRECTORY` copies the
executable, client, process evaluator, migrations and source archive. Repeat
`--version` for `main`, `regular` and `automatic`. It rejects dirty tracked sources
and executable revision mismatches. Set `GAMMABOARD_GIT_REVISION` to the verified
source commit when building detached worktrees if their Git metadata is not
observed by Cargo's build-script cache.

```sh
python -m benchmarks.synthetic.consolidated OUTPUT --plan-only
python -m benchmarks.synthetic.consolidated OUTPUT --name comparison --repeats 3
```

`--group core|regression|selector` and `--filter TEXT` select subsets. Use a fresh
cohort name when inputs change. Three repetitions rotate version positions for
each case. Forced-policy controls use
`--arms automatic:regular,automatic:guided,automatic` on a selected subset.
`--sample-multiplier N` extends the fixed sample budget for longer controls while
preserving windows, packet caps, seeds and inputs; give these a separate cohort name.

After a complete cohort, validate and summarize its saved measurements without
running the workloads again:

```sh
python -m benchmarks.synthetic.analyze OUTPUT/comparison
python -m benchmarks.synthetic.report_tables OUTPUT
```

`analyze --partial` reports incomplete work explicitly; use the default for a final
comparison. `report_tables` expects the complete primary `comparison` cohort and
also includes any saved `forced-*` and known longer controls. For a filtered cohort,
use its own `report.md` and `analysis.json`. The helpers are tracked modules; they
no longer need scripts copied from an old artifacts directory.

Every trial owns a fresh private instance. Results include task and true training
window timing, packet traces, policy decisions and worker/process-tree CPU with
coverage. Partial draws are grouped into complete training windows. Validation
checks exact counts, component moments, normal/underflow/overflow histogram
moments, mitigation counters, frozen references and feedback completion. Repeated
input streams are a protocol fixture, not independent samples for convergence
studies. Actual adaptive Havana/neural training is outside this suite.

## Earlier full-pipeline matrix

Use the consolidated suite below for new scheduling comparisons. These older
entry points remain available to reproduce the preceding reports.

```bash
cargo build --locked --release --workspace --bins --example synthetic_evaluator
python -m benchmarks.synthetic.suite \
  --binary target/release/gammaboard \
  --worker target/release/examples/synthetic_evaluator \
  --output /absolute/path/to/new-results
```

The suite uses 11 physical cores: two for database/service work, one sampler and
8 evaluators. It runs 52 cases twice, reversing case order for the second pass.
Each trial has a fresh private PostgreSQL instance and records cleanup. `--pilot
--repetitions 1` checks three shorter cases before the full matrix. The default
port offset is 450; use `--port-offset` if ports 4450/5850 are occupied.

The main matrix crosses 0/100/1000 µs evaluation delay, values/sparse/dense output,
and inference/training windows of 1000/5000/20000. Additional cases isolate binary
and JSON subprocess transport, payload entropy, and 10/100 ms sampler updates.
All evaluator batching is automatic, with explicit memory-conscious caps recorded
in the report. The synthetic sampler isolates protocol overhead; these are not
Havana or neural-model training measurements. Raw results, telemetry, source and
binary hashes, Markdown/HTML summaries and CSV are saved under the output folder.

### Paired main/current measurements

`python -m benchmarks.synthetic.paired --help` runs identical automatic-batching
cases against two committed builds, alternating branch order on fixed physical
CPUs. It saves binaries, source archives, migrations, hashes, per-trial load and
scientific checks. Both branches use a 2-second progress/observable publication
interval. The extended cases add larger layouts, fixed CPU work, worker-count
and packet-cap controls, and trace overhead controls.

`sample_cost = { slow_fraction = 0.02, slow_seconds = 0.005, seed = 17 }`
adds a deterministic delay to selected sample coordinates. Unlike batch-level
`timing` jitter, its total requested work is invariant under packet splitting.

Set `GAMMABOARD_PIPELINE_TRACE_DIR` only for instrumented trials. Per-process
JSONL files record monotonic host-clock spans and task/batch IDs; `generate` and
`feedback` IDs denote sample offsets. Files flush every 100 ms. The bounded
writer never waits for disk on a worker thread; dropped events are reported.
A forcibly killed process can lose its unflushed tail. Compare trace-on/off
controls and reject incomplete traces before attributing small delays.

After a paired run, `trace_report OUTPUT` validates instrumented timelines,
`verify OUTPUT` compares scientific moments and checks cleanup, and `plots OUTPUT`
creates static training/inference figures (NumPy/Matplotlib required). These are
modules under `benchmarks.synthetic`. `targeted OUTPUT` adds matched packet-cap,
straggler and large-layout traces using the already frozen binaries.

`process_usage OUTPUT` optionally samples owned worker/process-tree CPU use on
Linux; stop it by creating `OUTPUT/stop-process-usage`. Run `usage_report OUTPUT`
afterward. It reports coverage and trims measurements to each task's interval,
so incomplete earlier attempts do not enter the result. Process CPU includes work
on asynchronous codec threads that the dashboard's compute timer may not count.

`report_data OUTPUT` writes paired-only CSV and compact Markdown tables.
`verify OUTPUT --allow-incomplete` checks finished trials while explicitly reporting
missing planned runs. Final verification requires the whole planned cohort.

The `capture_replay` Rust example captures a pooled Havana stream for an evaluator
with `real`/`imag` components. `replay_suite --help` describes the fixed-input NLO
comparison; `--workers`, `--windows`, `--name` and `--trace` select a separate
cohort. The runner freezes the replay script and checks the input hash. Vector
output keeps its default two moments; full output keeps four. Shared moments are
compared across modes and the real sum is checked against the capture.
