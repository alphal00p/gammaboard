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
| `observables.weight_scale` | Finite positive factor on every bin weight (default 1); about 1e-155 gives subnormal squares, as in NLO tails |
| `emulate_fast_math_library` | The build sets FTZ/DAZ on the building thread, as loading a library linked with `crtfastmath.o` does |
| `fail_on_batch_nrs`, `fail_on_build` | Existing failure injection; batch numbers are local to each evaluator instance |

Omit `observables` to disable them. Histogram counts must be positive, occupancy
must be between one and the bin count, and the total layout is limited to one
million bins. Configured size means a histogram layout and occupancy, **not an
exact number of compressed bytes**. Values vary with compression and batch size.
`vary_weights` changes the split only when more than one bin is filled.

Observable accumulation requires the default `symbolica` build feature; it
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
Build the subprocess wrapper with any profile, for example:

```bash
cargo build --locked --release --example synthetic_evaluator
```

It ends up in `target/<profile>/examples/` (under `$CARGO_TARGET_DIR` if you set
one). The process card runs `synthetic_evaluator` from the workers' `PATH`, so put
that directory on the `PATH` of whatever starts the workers, or replace `command`
with an absolute path (also the way to go for remote workers). The wrapper uses the
production evaluator contract and codecs. It writes no sampler artifacts.

For vector-only comparisons, replace each task's accumulator with
`accumulator = { config = "scalar" }` in either card. For full observables, use
`accumulator = { config = { kind = "gammaloop" } }` as supplied.

## Check without a database

```bash
examples=target/release/examples  # wherever your profile put it
$examples/synthetic_evaluator --describe benchmarks/synthetic/args.json
$examples/synthetic_evaluator --check benchmarks/synthetic/args.json \
  --samples 16 --repetitions 5 > synthetic.json
```

The check compares native and subprocess accumulated results and feedback, using
both values-only and observable requests. It reports warmed batch timings after
three unmeasured calls, and fails on any result mismatch. Timings include host
reduction and, for the process path, encoding/adapters. They exclude startup,
sampler work, database submission and result serialization. Keep batch sizes small
when using large histogram layouts. This check is a local
baseline, not an end-to-end throughput measurement.

## Smoke test

`python -m benchmarks smoke` runs this harness end to end at toy size
([smoke.py](smoke.py)), alongside the other kept harnesses. It needs the
`gammaboard` executable with `gb` next to it, the `synthetic_evaluator` example,
PostgreSQL's `initdb`/`pg_ctl`/`psql` on `PATH` (`nix develop` has them),
and a Python with NumPy and the `gammaboard_process` SDK for the process workers.
It uses four CPUs (two for database/service, one sampler, one evaluator) and takes
about half a minute.

Four single trials, each on its own fresh private deployment via `suite.run_case`:

- scalar inference with the native unit evaluator;
- 8 × 64 sparse histograms with 1000-sample feedback windows, once natively and
  once through the `synthetic_evaluator` process wrapper; `verify` checks that both
  give identical moments;
- a frozen stream replayed by `fixed_sampler.py` into `fixed_cost_evaluator.py`,
  with a partial last window and pipeline tracing, checked by
  `consolidated.validate` (reference sum, feedback accounting, complete trace).

Results go to `suite/` and `consolidated/` in the output directory. The timings only
tell you the pipeline still works.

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
3. Native and process; first call versus warmed calls: startup,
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

## Per-sample cost and pipeline traces

`sample_cost = { slow_fraction = 0.02, slow_seconds = 0.005, seed = 17 }`
adds a deterministic delay to selected sample coordinates. Unlike batch-level
`timing` jitter, its total requested work is invariant under packet splitting.

Set `GAMMABOARD_PIPELINE_TRACE_DIR` only for instrumented trials. Per-process
JSONL files record monotonic host-clock spans and task/batch IDs through
insertion, claim, evaluation, submission, feedback and merge; `generate` and
`feedback` IDs denote sample offsets. Files flush every 100 ms. The bounded
writer never waits for disk on a worker thread; dropped events are reported.
A forcibly killed process can lose its unflushed tail. Host-monotonic trace times
can be compared within single-host trials; do not subtract unsynchronized clocks
across remote workers. [`trace_report.py`](trace_report.py) summarises a traced
trial.

Every harness trial also samples its own workers' process-tree CPU use from `/proc`
(`process-usage.jsonl`, summarised as `process_cpu` in `measurement.json`). Process
CPU includes work on asynchronous codec threads that the dashboard's compute timer
may not count.

## Removed studies

The 52-case full-pipeline matrix, the paired main/current runs, the consolidated
three-version comparison and the captured-NLO replay needed frozen builds and
fixtures that are not in the repository. Their drivers and reports are removed
(git history up to `f553f6bd`); [`suite.py`](suite.py),
[`consolidated.py`](consolidated.py) and [`verify.py`](verify.py) keep only what
the smoke test runs.
