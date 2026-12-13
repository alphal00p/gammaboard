# External process workers

This is the setup and implementation guide for external evaluators, samplers,
materializers and transforms. Commands below run from the repository root. Install
the SDK into the worker environment from the same revision as GammaBoard:

```bash
python -m pip install ./process_api/python
```

The package compiles the Rust SDK's codecs, so this needs a Rust toolchain; see
[the compiled module](python/README.md#the-compiled-module) for wheels and for
working from this checkout.

| Reference | Contents |
| --- | --- |
| [Integration guide and evaluator checker](integration.md) | Weight ownership, discrete measure, component order, padding, constants and conformance checks |
| [Execution model](../docs/execution-model.md) | Full sampler → materializer → transforms → evaluator → feedback contract, ownership, weights, budgets, and recovery |
| [Wire protocol](protocol.md) | Current JSON-RPC framing, every role/method, binary arrays, and errors |
| [Python interfaces](python/src/gammaboard_process/abc.py) | Typed callbacks and their defaults |
| [Rust SDK](rust/README.md) | The `gammaboard-process` crate: role traits, runners and the transport |
| [Batch types](python/src/gammaboard_process/batches.py) | `Batch`, `SampleBatch`, `WAITING`, and `FINISHED` |

## Configure a worker

```toml
[evaluator]
kind = "process_evaluator"
command = ["/path/to/venv/bin/python", "-m", "my_worker"]
cwd = "/shared/project"
args = { scale = 2.0 }
```

All process roles share `command`, optional `cwd`, `args`, and
`shutdown_grace_seconds` (30 by default). Process samplers inherit the run domain.
Evaluators declare their domain and available channels. Tasks select components
through their accumulators, including `gammaloop` for observable integration.
Optional explicit `domain`/`descriptor` assertions support deployment validation.
Commands may launch a local executable or an explicit container invocation.

## Entrypoints

A worker module imports its class and calls the matching runner:

```python
from gammaboard_process import run_evaluator
from my_evaluator import MyEvaluator

if __name__ == "__main__":
    run_evaluator(MyEvaluator)
```

Use `run_sampler`, `run_materializer`, or `run_batch_transform` for the other roles.
Rust workers implement a role trait from the [`gammaboard-process` crate](rust/README.md)
and call the runner of the same name.
The SDK owns framing and NumPy conversion; subclasses of the SDK base classes are
optional. The callback contract is described below; the [execution model](../docs/execution-model.md)
defines behavior shared with native implementations.

## Python callbacks

Matching methods are sufficient; SDK base classes are optional. Fresh evaluator,
materializer and transform classes are constructed as
`ClassName(domain=domain, **args)`, using the role-specific typed `Domain`.
Samplers are constructed as `ClassName(domain=domain, evaluator_metadata=metadata, **args)`.
Pass a class to `run_*`, not an already constructed instance. `args` cannot define
the reserved keys `domain` or `evaluator_metadata`.

| Role | Python callback | Result |
| --- | --- | --- |
| Evaluator discovery | `descriptor()` | `EvaluatorDescriptor(domain, components, observables=False, details=False, diagnostics=False, scalar_projection=None)` |
| Evaluator | `evaluate(xs_discrete, xs_continuous, request)` | `EvaluationBatch(values, observables=None, details=None, diagnostics=None, observable_samples=None)` |
| Sampler | `generate(max_samples)` | `SampleBatch(xs_discrete, xs_continuous, weights, training_remaining=None)` or `WAITING` / `FINISHED` |
| Sampler feedback | `feedback(feedback)` | Complete draw with masked `.values`, `.unmasked_values`, and optional `.strata` |
| Materializer | `materialize_batch(latent_batch)` | `Batch(xs_discrete, xs_continuous, weights)` |
| Transform | `transform_batch(xs_discrete, xs_continuous, weights)` | The same `Batch` type, with replacement total weights |

Fixed-width discrete and continuous coordinates are NumPy arrays with shapes
`(N,D_d)` and `(N,D_c)` respectively; `C` in the output table is the evaluator's
component count. Variable-width coordinates are tuples of one-dimensional arrays. Weights and
feedback value arrays have shape `(N,)`. SDK callback input arrays own writable
storage and can be retained without corrupting later requests. All output arrays
must have the required shape and finite values. Values may be an `(N,C)` array in
`request.components` order, `(N,)` for one component, or a mapping keyed by component
name. Optional channels are lists of N per-sample dictionaries, computed only when
requested. `None` means unavailable. `request` has `components`, `observables`,
`details`, `diagnostics` and `weights` fields; `weights` holds each point's exact
outer weight for observable requests (unit weights from hosts that predate them) and
is otherwise `None`. An evaluator whose numerical evaluation depends on the weights,
for example to choose its precision, sets the class attribute `input_weights = True`.
It then advertises [input weights](protocol.md#input-weights), receives `weights` on
every request, including value-only and empty ones, and rejects requests without them.
Values stay unweighted either way.

Evaluator construction receives `domain=None` during automatic discovery. The
provider derives its domain from its arguments/state and returns it in the descriptor.
A supplied domain is an assertion. New run cards can omit both `domain` and `output`;
select integration/plot outputs through the task accumulator. Explicit descriptors
avoid starting a probe on the service host. See the [selected-output contract](protocol.md#selected-output-evaluator-contract)
for validation, binary encoding, sidecar fields and discovery deployment constraints.

Observable output can use `observable_samples=[ObservableContribution(definition,
sample), ...]`, where `sample` is a FeynKit `ObservableSample` with `to_bytes()`
(or those binary bytes). Include `request.weights[i]` when preparing each sample.
The definition is sent once and upstream sample bytes pass through without a
GammaLoop dependency in the SDK.
Legacy `observables=[snapshot, ...]` stays unweighted and is sent losslessly as
JSON within the binary row. The receiver validates and reduces both forms
using FeynKit. The host needs the `symbolica` feature for observables.

Selected-output evaluators use `gammaboard-evaluation-v4`, which returns samples
only as binary rows; update the SDK and worker together. Sampler JSON-RPC remains v10. Queue deltas use a separate
versioned format; see [observable transport](../docs/gammaloop-observables.md).

Evaluators implement `descriptor()` and one `evaluate(xs_discrete, xs_continuous,
request)` hook for every output, returning an `EvaluationBatch`.

Samplers/materializers receive the augmented domain, including stratum prefixes;
evaluators/transforms receive the integrand domain. Use
`domain.require_rectangular_shape()` only if the algorithm needs a rectangular
layout; otherwise inspect branching nodes, axis roles and rectangular `strata_dims`.
See [Domain](../docs/execution-model.md#samples-domains-and-queue-payloads).

`feedback` receives one original draw in generation order, even when evaluation
was split across workers. Both `.values` and `.unmasked_values` are weighted;
`.values` additionally masks stratum mismatches. Optional `.strata.requested` and
`.strata.actual` are prefix tuples. The sampler adapts its proposal and never
aggregates the reported integral or observables.

### Snapshots and stage handoff

Every sampler class must implement `snapshot()` and this restoration entry point:

```python
@classmethod
def from_snapshot(cls, *, snapshot, domain,
                  init_args, evaluator_metadata=None):
    ...  # Return a fully restored sampler instance.
```

`snapshot()` returns non-null, JSON-safe state (use `{}` for empty state), including
private RNG/adaptation state and draws waiting for feedback. `init_args` is the
construction dictionary, not expanded keywords on restoration. To transfer a
trained proposal into a fresh stage, optionally implement:

```python
@classmethod
def from_stage(cls, *, source_state, source_args, init_args,
               domain, evaluator_metadata=None):
    ...  # Return a fresh instance initialized from the trained proposal.
```

This is not recovery: reset stage-local progress and pending feedback. If it is
not implemented, handoff fails explicitly. For a successful database save, the
optional notification hook is:

```python
def checkpoint_committed(self, *, snapshot) -> None:
    ...  # Mark this exact artifact/state as committed; cleanup follows retention policy.
```

The SDK ABC provides a no-op default; duck-typed samplers may omit it entirely.
The payload is exactly the opaque value returned by `snapshot()`. Delivery is
best effort and may repeat, so the hook must be idempotent and `from_snapshot`
must also establish committed state. It does not authorize deleting artifacts
still referenced by stages or backups. The [recovery contract](../docs/execution-model.md#tasks-checkpoints-and-failures)
defines save ordering, retries and notification supersession.

### Optional queries

Evaluators may implement `metadata()` (default `{}`), whose JSON value is forwarded
to sampler initialization, and `diagnostics()` (default `{}`). For samplers,
`diagnostics()` returns a JSON object (default `{}`); `persisted_output()` returns
optional display/task output (default `None`), separate from recovery state.
Sampler probability queries are `pdf(xs_discrete, xs_continuous)` and `discrete_mass(subspaces)`; the latter receives
a list of dictionaries mapping discrete dimension indices to fixed values. Both
return a sequence or one-dimensional NumPy array, with one entry per query in the
same order, or `None` for a wholly unavailable response. Entries may independently
be `None`; known zero is `0.0`. PDF values are normalized joint densities and may
exceed one. Discrete masses marginalize unspecified discrete dimensions and
integrate continuous coordinates, and must lie in `[0,1]`. Negative or non-finite
values are errors. There is no global PDF normalization hook.

## Check a sampler

[check_sampler.py](check_sampler.py) checks the process protocol and checkpoint
lifecycle without a GammaBoard server or database. Install NumPy and the SDK in
the checker environment (`pip install -e ./process_api/python`; the checkers import this checkout, and `-e` builds the compiled module into it). Executable workers
use their own interpreter and dependencies.

```bash
python -B process_api/check_sampler.py /path/to/sampler --init-args @source.json

# Optional stage handoff; {} enables it without destination arguments.
python -B process_api/check_sampler.py /path/to/sampler --init-args @source.json \
  --stage-init-args @destination.json
```

Use `--command '["/path/to/python", "worker.py"]'` for an argument array and
`--cwd` for the worker directory. Python `module:Class` and `/path/module.py:Class`
are also accepted, using the checker's interpreter and SDK.

Arguments and snapshots are passed unchanged. Only one fresh source is created;
subsequent processes restore checkpoints, sequentially. Stage handoff receives the
checkpoint's original arguments as `source_args` and exactly `--stage-init-args`
as `init_args`, without merging them. The sampler decides how to inherit settings.

Checks cover generation, synthetic FIFO training feedback, restoration (including
pending feedback), failed saves, missed/duplicate commit notices, and available
probability/output callbacks. Commit events are simulated, not database tests.
No unit-cube support, sampling algorithm, batch size, or training quality is assumed.

| Option | Purpose |
| --- | --- |
| `--init-args`, `--domain`, `--evaluator-metadata` | JSON or `@file`; defaults are `{}`, two continuous dimensions, and `{}` |
| `--stage-init-args` | Enable handoff with exact destination arguments; omitted means skip |
| `--compare-replay`, `--rtol`, `--atol` | Opt into numerical continuation comparisons; tolerances default to zero |
| `--require-stratified` | Require complete prefix masses in an explicitly supplied stratum domain |
| `--feedback` | Synthetic `positive` (default), `zero`, or `signed` training values |
| `--max-samples`, `--max-calls`, `--batch-sizes` | Bound each trajectory; defaults are 128, 64, and `1,7,3,16` |
| `--timeout`, `--time-limit` | Per-RPC and total seconds; defaults are 60 and 300 |

The summary separates required, conditional, and optional checks. Unavailable
optional features are `SKIP`; unexercised checks are `INCONCLUSIVE`, not passes.
Without `--compare-replay`, recovery checks establish that checkpoints load and
continuations obey the protocol, not that numerical samples match. The checker
does not test normalization or statistical independence.

The checker creates no GammaBoard records or persistent reports. **Your sampler
may create or modify artifacts.** Supply appropriate source/destination paths in
your own arguments and clean up those artifacts yourself; the checker never
rewrites paths or manages files referenced by snapshots.

Exit codes: `0` required checks passed, `1` a check failed, `2` invalid setup or an
inconclusive required check, `130` interrupted.

## Working examples

- [FastSecDec reference integration](../studies/fastsecdec/README.md): a standalone,
  Git-pinned Rust adapter with both sector coordinate modes, analytic numerical
  checks, and a reproduction script that owns and cleans up its instance.

- [NumPy evaluator](examples/python_evaluator/README.md): ordinary scalar/vector values.
- [NumPy sampler](examples/python_sampler/README.md): uniform draws, feedback,
  exact PDFs/masses, snapshots and inference, without Symbolica.
- [Synthetic observable evaluator](examples/python_observables/README.md):
  a polynomial and one GammaLoop-format histogram bundle per input draw. Its
  [stratified observable run card](examples/python_observables/run-stratified.toml)
  uses stratified statistics for the integral and histogram bins.
- [Rust/Apptainer evaluator](examples/rust_evaluator/README.md): the Rust SDK,
  including ragged coordinate layouts.
- [Rust GammaLoop wrapper](examples/rust_gammaloop/README.md): the native
  evaluator behind the process API, with matching native/process run cards and
  a values-only mode usable by hosts built with `--no-default-features`.

See the [tutorial index and shared setup](examples/README.md). These tutorials are
separate from the default dashboard run catalog.

## Logs and lifecycle

Stdout belongs to the protocol. The SDK redirects `print` to logs; use
`gammaboard_process.log(message, level="info")` for structured levels.
`GAMMABOARD_LOG_LEVEL` filters worker messages; runtime `tracing.db_gammaboard_level`
filters persistence. Direct stderr is recorded at warning level.

Each role runs in a separate subprocess with synchronous RPC. EOF closes a worker;
the host waits the configured grace period before terminating its process group.
A process can be restarted or receive replayed work. Keep numerical behavior
independent of prior evaluator/materializer/transform calls, and include all
sampler-private pending state in snapshots. See [failure and recovery semantics](../docs/execution-model.md#tasks-checkpoints-and-failures).
