# GammaLoop as a process worker

GammaBoard's default build does not contain GammaLoop. This crate,
`gammaboard-gammaloop`, is how it runs GammaLoop integrations: the
`gammaloop_process` worker loads a saved GammaLoop state and serves it over the
process protocol. It depends on GammaLoop and the [Rust SDK](../../rust/README.md),
not on GammaBoard. One initialized evaluator is retained for the process lifetime.

| Part | Contents |
| --- | --- |
| `src/config.rs` | The evaluator settings, as in run cards and worker `args` |
| `src/metadata.rs` | Domain, outputs and metadata read from a saved state |
| `src/evaluator.rs` | The loaded integrand, evaluated point by point |
| `src/worker.rs`, `src/main.rs` | The SDK evaluator role and the executable |

Without features the crate is only the settings, which GammaBoard always reads.
GammaBoard's optional in-process backend (`--features gammaloop`) uses the same
evaluator, so both paths share the pinned GammaLoop, state loading,
preprocessing, parameterization, precision settings and evaluation code.

## Build and inspect

From the repository root:

```bash
cargo build --release --locked -p gammaboard-gammaloop --features gammaloop
```

The binary is `target/release/gammaloop_process`. Copy it to an explicit
path accessible to every evaluation worker. It needs the same runtime libraries,
Symbolica licensing setup and generated GammaLoop state as the native evaluator.
This example uses Unix descriptor redirection: native stdout is sent to stderr,
leaving the protocol stream clean even during native compilation and warm-up.

For the bundled gg → HHH run cards, generate a fresh state if necessary:

```bash
cargo run --release --locked --features gammaloop --example prepare_gammaloop -- /absolute/path/gg_hhh
```

Copy `args.json` and set `state_folder` to that absolute path on the worker host.
All other fields follow the native GammaLoop evaluator parameters, including
`process_id`, `integrand_name`, `graph_groups`, `momentum_space`, `use_f128`,
`reference_gaussian` and `preprocessing`. Preprocessing defaults to read-only.

```bash
/absolute/path/gammaloop_process --describe /absolute/path/args.json
```

This reads the state's metadata without loading the integrand and prints `domain`,
`descriptor` and `metadata`. The run card can omit `domain` and `output`: GammaBoard discovers the
contract at validation and caches it. Explicit `domain`/`descriptor` assertions are
also supported. An explicit descriptor is useful when the service host cannot run
the worker executable; see [discovery deployment details](../../protocol.md#selected-output-evaluator-contract).
Discrete and ragged domains are supported.

The JSON file is only an input to `--describe` and the acceptance tests. During a
run, GammaBoard sends the run card's `[evaluator.args]` over the protocol.

## Run without GammaLoop in the host

Edit `run.toml` to set the absolute executable and state paths. It returns
`[real, imag]` values and uses uniform sampling with ordinary vector accumulation:

```bash
./gb run create process_api/examples/rust_gammaloop/run.toml --start
```

An already running instance and available workers are required. The service and
worker hosts use the default build, or even `--no-default-features` for this
values-only card; only the worker contains GammaLoop. The wrapper and host use the evaluator v4 contract; sampler JSON-RPC stays v10. The host applies sampling weights,
stratification and statistical reduction. The wrapper returns numerical integrands including their parameterization
Jacobian but excluding outer weights.

The wrapper advertises [input weights](../../protocol.md#input-weights): every
request, including value-only training requests, carries each point's exact total
weight. GammaLoop uses it, as in native evaluation, for its stability checks and
precision selection, and to weight FeynKit sparse contributions once. The wrapper
never multiplies values by it and rejects requests without it, so hosts that do
not send input weights fail explicitly instead of evaluating with unit weights.

For a scalar projection, request `value` with a scalar accumulator and set `args.training_projection` to `real`, `imag`, `abs` or `abs_sq`, with a
matching scalar accumulator on the host. `args.observable_components` adds real outputs computed from observable bins
([configuration](../../../docs/config.md)); request them as vector components, or set `args.training_projection = { "component": name }` so
that `value` is that component. Neither transfers observable data.

## Observable output

To collect histogram bundles as well as complex values, select the task accumulator:

```toml
# In [[task_queue]]:
accumulator = { config = "gammaloop" }
```

The host needs its `symbolica` feature (in the default build) for the FeynKit
observable model, not GammaLoop. Each response contains one sparse contribution per
original sample, already weighted and including empty fills; the host performs the
reduction. Stability counters, timings
and extreme-point evaluation details are transported by the selected-output contract.

Observables travel as compact binary: the host receives the schema once, followed
by per-sample sparse numeric bin data.
See the [selected-output wire contract](../../protocol.md#selected-output-evaluator-contract).

## Compare the execution paths

For an automated real-instance benchmark with **observable training and
inference**, use `python -m benchmarks.gammaloop_ab`. It calibrates fixed sample
budgets, starts fresh instances, alternates backend order, and writes an HTML
report with raw results. See the [benchmark instructions](../../../docs/benchmarking.md#choose-a-measurement).

`run.toml` and `run-native.toml` have matching seeds, sampling budgets, queue sizes,
GammaLoop settings and accumulation. Change the state path in both cards and the
wrapper path in the process card. Run them sequentially on the same workers:

```bash
./gb run create process_api/examples/rust_gammaloop/run-native.toml --start
./gb run wait gammaloop-native --until completed
./gb run create process_api/examples/rust_gammaloop/run.toml --start
./gb run wait gammaloop-process --until completed
```

Use a release build for both executable paths. Keep worker count, CPU allocation,
batch sizes and state identical. Compare task results and worker throughput;
separate process startup/state loading from sustained evaluation. Repeat with
different `fixed_batch_size` values to see IPC amortization. Both cards use
values-only output and the same native per-sample evaluation path. Observable
construction is skipped when not requested. For a comparison including observable
transport, diagnostics and reduction, enable the GammaLoop accumulator on both cards.

First compare the two paths with the same full-featured host. Then repeat the
process card with the minimal host to measure the separate build configuration.
The minimal host cannot run the native card. These cards provide a reproducible
comparison workload, not a claim about the size of the performance difference.

## Acceptance checks

Build the wrapper first, then point the tests at it and an explicit parameter file:

```bash
export GAMMABOARD_TEST_GAMMALOOP_PROCESS=/absolute/path/gammaloop_process
export GAMMABOARD_TEST_GAMMALOOP_ARGS=/absolute/path/args.json
# Wrapper against the native evaluator:
cargo test --locked --features gammaloop --test rust_gammaloop_process -- --ignored
# Wrapper from a default, GammaLoop-free host:
cargo test --locked --test rust_gammaloop_process -- --ignored
```

The full-featured checks use distinct per-point weights and compare native and
process scalar/complex values, diagnostics and per-sample observable bundles, then
compare weighted histogram reduction. The
minimal-host check exercises the actual process adapter, repeated/empty batches,
recovery after an invalid batch, clean metadata discovery and host-side weights.
Only the publication round trip needs PostgreSQL: set `GAMMABOARD_TEST_DATABASE_URL`
to a migrated database. Use a nonzero saved integrand; a state with histograms
exercises the observable checks most fully. The bundled gg → HHH state does both.
The manual [physics workflow](../../../.github/workflows/physics.yml) generates it
and runs these checks.

The workflow also prepares a rotated state and checks that both paths reject
the same marked row with `reject_flagged_rows = true`, and that both replace
exactly the marked rows by zero with `zero_flagged_rows = true`. To repeat it locally, use
the generated parameter file and the wrapper built above.

```bash
export GAMMABOARD_TEST_GAMMALOOP_STRICT_ARGS=/absolute/path/strict-args.json
cargo test --locked --features gammaloop --test rust_gammaloop_strict -- --ignored
```

The argument file omits `reject_flagged_rows` and `zero_flagged_rows` and names a state with fixed
dimensions and observables. Its stability settings must flag some but not all of
the test's scanned rows. For example, generate the state with a `rotation_axis`,
then set a single Double stability level with relative tolerances of `1e-12`
through `runtime_overrides`. The test finds the flagged rows from diagnostics. It
fails instead of skipping without such a fixture.

## Unified requests and diagnostics

The wrapper advertises `gammaboard-evaluation-v4` and accepts per-call component,
observable, raw-evaluation-detail and diagnostic selections. One configuration can
serve training, inference, images and lines. Values already include the mapping
Jacobian; raw integrand/Jacobian details are informational. Process diagnostics now
include the same counters and timings as native evaluation. Hosts must support the
selected-output contract.

When a request accepts a row that GammaLoop flags as NaN or unstable,
the native evaluator logs a warning. The wrapper uses
`GammaLoopEvaluator::set_warning_sink` to copy it to stderr. A warning
includes the row number, the SHA-256 digest and the failure type.

```text
WARN accepted a GammaLoop result flagged as NaN or unstable row=3 point_sha256=0f1e… failure=nan
```

The host logs them as worker warnings. Neither `RUST_LOG` nor GammaLoop's log
settings affect these copies. The warnings and all other events still reach
GammaLoop's own logging unchanged. See
[invalid native results](../../../docs/gammaloop-observables.md#invalid-native-results).

Set `args.reject_flagged_rows = true` to fail such a request instead, as
the native evaluator does. The worker then returns the row's locator in its
evaluation error, and the host fails the whole call. Older wrappers and native evaluators reject the unknown argument during
initialization. Use compatible binaries on all workers.

Set `args.zero_flagged_rows = true` to replace such a row by zero in every
request instead, including named observable components, as the native
evaluator does. Histograms receive an empty draw, the diagnostics still count
the row, and the warning reads

```text
WARN zeroed a GammaLoop result flagged as NaN or unstable row=3 point_sha256=0f1e… failure=unstable
```

The two settings are mutually exclusive, and initialization rejects both.
Older wrappers reject the unknown argument during initialization.

`evaluation::observables` re-exports the standalone FeynKit crate. The host needs
the `symbolica` feature for observable reduction; only the native wrapper needs
`gammaloop`. Value-only process evaluation also works in the minimal host.
