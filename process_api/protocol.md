# Process wire protocol v10

This is the complete transport contract for `gammaboard-jsonrpc-v10`. The
[execution specification](../docs/execution-model.md) defines sampling, weighting,
feedback ordering, and recovery semantics. The [process guide](README.md) covers
SDK setup. The protocol has four roles: `evaluator`, `sampler`, `materializer`,
and `batch_transform`.

## Framing and RPC lifecycle

GammaBoard writes requests to a child process's stdin and reads responses from
stdout. Each process handles one synchronous request at a time. Every request has
`jsonrpc: "2.0"`, an `id`, a method name, and a `params` object. A response echoes
that `id` and contains exactly one of `result` or `error`:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":"gammaboard-jsonrpc-v10","role":"sampler","domain":{"rectangular":{"discrete_cardinalities":[],"continuous_dims":2}},"args":{},"evaluator_metadata":{},"initialization":{"kind":"fresh"}}}
```

```json
{"jsonrpc":"2.0","id":1,"result":{"ok":true}}
```

```json
{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"description","data":{}}}
```

Each message is framed as:

```text
Content-Length: <UTF-8 JSON byte length>\r\n
Binary-Length: <binary byte length>\r\n
\r\n
<JSON bytes><binary bytes>
```

`Binary-Length` is optional when zero. There is no newline delimiter after the
payload. Read exactly the declared byte lengths; a stream read can return a
partial frame. Binary arrays are little-endian and contiguous. JSON must contain
finite values. Binary floating-point values must also be finite where numerical
inputs/results are required. Stdout must not contain unframed logging.

The first method is `initialize`. Unsupported protocol strings and wrong roles
are errors. Requests for other methods before initialization are errors. Unknown
methods return errors; they are not optional-feature negotiation. A callback
error may be returned without exiting the worker; GammaBoard's batch/task failure
policy decides what to retry. A worker process exiting or truncating a frame is
an execution failure.

## Initialization

All roles receive:

| Parameter | Meaning |
| --- | --- |
| `protocol` | Exactly `gammaboard-jsonrpc-v10` |
| `role` | One of the four role strings above |
| `domain` | Structural domain; optional/null for descriptor-based evaluator discovery |
| `args` | User construction arguments, as a JSON object |

Additional parameters:

| Role | Parameters |
| --- | --- |
| Sampler | `evaluator_metadata`: JSON from the evaluator; `initialization`: tagged `fresh`, `restore`, or `from_stage` object |
| Materializer / transform | No additional initialization fields |

All roles return `{"ok":true}` without binary data. Evaluators also return the
required descriptor contract below and can additionally
return `metadata`, which GammaBoard forwards to sampler initialization. An absent
metadata field means `{}`. Evaluators can opt in to [input weights](#input-weights).
Evaluator components are ordered, unique names; their
order fixes the component axis in returned value arrays.

Sampler workers may additionally return `"checkpoint_committed": true` to opt in
to the checkpoint notification RPC below. Omitted or false means GammaBoard does
not send that RPC. This optional extension does not change the v10 version string.

Sampler initialization is exactly one of:

```json
{"kind":"fresh"}
{"kind":"restore","state":{"...":"private checkpoint"}}
{"kind":"from_stage","source_state":{"...":"trained model"},"source_args":{}}
```

`restore` preserves RNG state, counters and pending feedback. `from_stage` passes
an earlier sampler's private state and source arguments to the destination's
explicit handoff hook; destination `args` are passed separately, without merging
with `source_args`, and may be empty. The adapter transfers the learned proposal
into fresh counters/feedback state. An unsupported handoff fails explicitly.
The Python hooks are `from_snapshot` and `from_stage`.
Initialization requires the tagged form above; nullable `snapshot` fallbacks are unsupported.

For stratification the sampler/materializer receives the augmented domain; evaluator
and transform callbacks receive the integrand domain. Stratum axes form a left-bound
prefix on each path, with possibly different lengths. The partition maps each complete
prefix to one centre. `discrete_mass` queries fixing a complete prefix must return its
exact normalized selection probability for stratified inference. Other queries may
return unspecified entries. These probabilities agree with generated full weights;
they are neither observed frequencies nor Voronoi-region volumes. The frozen plan
is queried once and checkpointed. Independent frozen sampling is a documented
statistical assumption, not a capability flag.

## Selected-output evaluator contract

Evaluators return the descriptor contract during `initialize`:

```json
{"ok":true,"evaluation_protocol":"gammaboard-evaluation-v4",
 "descriptor":{"domain":{"rectangular":{"discrete_cardinalities":[],"continuous_dims":1}},
               "components":["real","imag"],"scalar_projection":"abs",
               "observables":true,"details":true,"diagnostics":true},
 "metadata":{}}
```

The descriptor declares available channels, not a fixed output mode. Components
are nonempty unique names. `scalar_projection` is optional (`real`, `imag`, `abs`,
`abs_sq`) and requires `real`/`imag`; the host expands synthetic `value` requests
and projects centrally. A declared real `value` component takes precedence.
Optional `observable_schema` is a FeynKit observable definition for sparse samples;
otherwise the first sparse response supplies it. Snapshot frames contain their
own layout and do not advertise a shared schema. Missing capability booleans
default to false.

The run card needs only `command` and `args`. Optional `domain` and `descriptor`
are assertions checked against the worker. Run validation discovers and caches the
descriptor by starting the executable on the service host. Supply an explicit
`descriptor` when that host cannot execute the worker; runtime initialization still
checks it. Discovery performs normal worker initialization, so use read-only state
loading and explicit paths. Fixed `output` configuration is not supported; the
accumulator and task select output channels per request.

Each `evaluate` request contains the usual `nr_samples` and coordinate offsets,
plus `outputs`. A flagged request appends `N` f64 outer weights
after the coordinates: each point's total weight, the product of its sampler weight
and later weight factors, copied bit for bit. Weights must be finite; zero and
signed weights are allowed. By default only observable requests carry them, flagged
`observable_weights=true`. The SDK exposes them as `request.weights`. Numerical
values remain unweighted; use the weights exactly once when preparing sparse
observables. Requests without a flag retain the coordinate-only layout:

```json
{"nr_samples":2,"outputs":{"components":["imag","real"],"observables":false,
                             "details":true,"diagnostics":true}}
```

Evaluators that need the weights on every request use [input weights](#input-weights).

The response carries one row per input in its binary block, laid out as described
under [Sample rows](#sample-rows). Omit unrequested channels. There must be exactly
one finite value row per input, in original input order and requested component order. Unsupported channels fail explicitly. Different calls
on the same initialized evaluator may select different components/channels.

`details` contains `integrand_value_re`, `integrand_value_im` and optional/null
`parameterization_jacobian`. Values already include any evaluator parameterization
Jacobian; details describe the raw integrand and do not trigger another multiplication.
GammaBoard applies outer weights to numerical values and feedback, then masks
stratum mismatches before forming observable moments. A sparse observable sample
is one already-weighted FeynKit contribution that shares the response's definition.
An observable snapshot remains unweighted and has `sample_count=1`.
Return exactly one representation. Empty draws count. Correlated fills sum within each draw before squaring. Dense snapshots carry FeynKit protocol-5 centered moments for bins, flows, inclusive totals and the configured covariance layout, and an explicit `include_upper_edge`. Continuous bins must use FeynKit's edges `(x_max - x_min) * (i / n_bins) + x_min` and classify values by them; the host rejects any other grid. Bins without entries carry zero weight, moments and mitigated count. An evaluator using the Python SDK can use `continuous_edge`, `continuous_bin` and `one_draw_moment` for a single coalesced observation. The host validates the complete snapshot before applying weights or masking a miss.

`diagnostics` is the per-sample GammaLoopDiagnostics record below: `count_total=1`,
nonnegative counters and finite nonnegative timings. Missing diagnostics are
unavailable, not measured zero. The two optional canonical preparation timings
may individually be absent/null; an explicit zero means measured zero.

### Sample rows

The JSON result is `{}`, with `observable_schema` on the first sparse observable
response. The samples are the frame's binary block. All numbers are little
endian, rows are concatenated without padding, and each row has:

1. `C` f64 values in requested component order.
2. If observables: a u8 representation tag, u32 byte length, then exactly that many
   bytes. Tag `1` contains upstream `ObservableSample::to_bytes()` data, with the
   shared definition in `observable_schema`. Tag `0` contains a complete JSON
   snapshot bundle, preserving covariance and provenance. The latter is the
   unweighted snapshot channel.
3. If details: two f64 raw integrand components, then optional Jacobian.
4. If diagnostics: nine i64 counters in this order: `count_total`,
   `count_double_precision`, `count_quad_precision`, `count_arb_precision`,
   `count_nan`, `count_nan_or_unstable`, `count_loop_momenta_escalated`,
   `total_generated_events`, `total_accepted_events`; five f64 timings:
   `total_eval_time_ms`, `total_integrand_eval_time_ms`, `total_evaluator_eval_time_ms`,
   `total_parameterization_time_ms`, `total_event_processing_time_ms`; then optional
   `total_canonical_sampling_preparation_time_ms` and
   `total_canonical_physical_preparation_time_ms`.

Each optional f64 uses a u8 tag (`0` absent, `1` followed by f64 present).
No extra bytes are permitted. Schema is retained across changes in output selection;
empty batches need no schema. Sparse responses require a stable definition. Snapshot
frames include their complete layout; the receiving accumulator checks merge
compatibility.

Evaluators must implement this descriptor-based contract. Samplers, materializers
and transforms use their role-specific v10 methods. Python evaluator providers
implement `descriptor()` and `evaluate(...)`; `eval_batch` and `eval` are not accepted.

### Input weights

An evaluator whose numerical evaluation depends on the weights, for example to
choose its precision, returns `"input_weights": true` from `initialize`. GammaBoard
then flags every `evaluate` request, including value-only and empty batches, with
`input_weights=true` and appends the same weight block. It never also sends
`observable_weights`, so a request carries at most one weight block. An omitted or
false capability keeps the default requests unchanged; any other value fails
initialization. This optional extension does not change the v10 version string.
Hosts that predate it ignore the capability, so an evaluator that advertises it must
reject requests without `input_weights=true` instead of assuming unit weights.

The weights are inputs only. Values, details and dense snapshots remain unweighted,
and sparse observable contributions include their weight exactly once, as above.
GammaBoard applies each outer weight to values, feedback and snapshots exactly once.
The [GammaLoop wrapper](examples/rust_gammaloop/README.md) advertises this
capability. Python SDK evaluators advertise it only when they set `input_weights = True`,
and Rust SDK evaluators when they set `const INPUT_WEIGHTS: bool = true`. The SDKs then
expose the weights on every request, as `request.weights` and `batch.weights()`, and
reject requests without them.

## Domains and sample arrays

A rectangular domain is:

```json
{"rectangular":{"strata_dims":0,"discrete_cardinalities":[3,2],"continuous_dims":4}}
```

A branching domain is:

```json
{"discrete":{"axis_label":"channel","axis_role":"integrand","branches":[{"index":0,"domain":{"rectangular":{"discrete_cardinalities":[],"continuous_dims":2}}},{"index":1,"domain":{"rectangular":{"discrete_cardinalities":[],"continuous_dims":3}}}]}}
```

A branch's `index` contributes the next discrete coordinate. Labels are increasing,
unique, nonnegative integers; gaps are allowed. `axis_role` is `"stratum"` or
`"integrand"` (default). A rectangular node marks its first `strata_dims` axes as
strata (default zero). Along every path, strata must precede integrand axes.
Different paths may have different stratum-prefix lengths. A rectangular leaf
adds its discrete coordinates, each in `[0, cardinality)`, and fixes the number
of continuous coordinates. The example therefore has one discrete coordinate
per sample and either two or three continuous coordinates. Continuous coordinates
must be finite. The domain specifies structure; it does not impose continuous
numerical integration bounds.

For `N = nr_samples`:

- Discrete coordinates are flat sample-major `i64` values.
- Continuous coordinates are flat sample-major `f64` values.
- Weights and training feedback are `N` `f64` values.
- Ordinary evaluator values are sample-major `N × C` `f64` values, with components
  ordered as declared at initialization.

`xs_discrete_offsets` and `xs_continuous_offsets`, when present, are JSON arrays
of `N+1` nonnegative integer offsets. They start at zero, are nondecreasing, and
end at the corresponding flat coordinate length. Consecutive offsets delimit a
sample's row. An offsets array may be omitted only when that coordinate width is
fixed by the initialized domain; the length is then `N × fixed_width`. A zero-width
coordinate array is empty. Explicit fixed-width offsets must match that layout.

The Python SDK passes the full typed `Domain` to constructors, `from_snapshot`,
and `from_stage`. Fixed-width coordinate blocks use NumPy matrices; variable-width
blocks use tuples of 1D NumPy arrays. Every callback input array owns writable storage.
All roles use the same codec and domain validation.

## Binary methods

Here `D` is the total number of discrete coordinates in the message and `X` the
total number of continuous coordinates, determined by offsets or fixed widths.
There is no binary padding between blocks. The response must have exactly the
specified byte length; extra/truncated data is invalid.

| Role / method | Request JSON parameters | Request binary blocks, in order | Result JSON | Result binary blocks |
| --- | --- | --- | --- | --- |
| Sampler / `generate` | Positive integer `max_samples` | Empty | See generation results below | For a batch: `D` i64 discrete, `X` f64 continuous, `N` f64 weights |
| Sampler / `feedback` | `nr_values`, `stratum_prefixes` (array of complete integer tuples or null) | `N` unmasked weighted f64 values; when prefixes are present, `N` requested u64 table indices followed by `N` actual u64 table indices | `{"ok":true}` | Empty |

Sampler feedback prefix tables are sorted in numeric lexicographic order, nonempty,
and prefix-free. Both index arrays have exactly `N` entries in range. The SDK exposes
one `Feedback` object: `.values` is masked by requested/actual index equality;
`.unmasked_values` preserves misses; `.strata` exposes both assignments. Without a
partition, `stratum_prefixes` is null and only the value block is present. Splitting
and recovery preserve the complete feedback object and original draw boundaries.

Evaluator `evaluate` requests and responses follow the selected-output contract
above. Current FeynKit snapshot producers return one unweighted draw per sample;
sparse producers receive outer weights and return already-weighted contributions.
Both must sum correlated fills before forming moments and count empty draws.
See the [observable example](examples/python_observables/src/demo_evaluator.py)
and [typed output](python/src/gammaboard_process/evaluation.py).

Generation results are one of:

```json
{"kind":"batch","nr_samples":3,"training_remaining":6}
```

```json
{"kind":"waiting"}
```

```json
{"kind":"finished"}
```

A batch has `1 <= nr_samples <= max_samples`, positive finite weights, valid
coordinates, and optional coordinate offsets. `training_remaining` is null or
omitted for inference; otherwise it is an integer at least `nr_samples`, counting
the remaining training window before this draw. Waiting/finished results have no
binary payload. The runtime reassembles weighted feedback for each original draw;
feedback never combines draws or crosses draw boundaries. See
[generation and training windows](../docs/execution-model.md#generation-splitting-and-training-windows).

## JSON-only methods

These methods carry no binary request or response. A concrete batch has:

```text
xs_discrete_row_major: [i64, ...]
xs_continuous_row_major: [f64, ...]
xs_discrete_offsets: [integer, ...]     # optional for fixed-width discrete rows
xs_continuous_offsets: [integer, ...]   # optional for fixed-width continuous rows
weights: [f64, ...]
```

The same row-count, offsets, and domain rules apply. Materializer/transform output
weights are positive and finite. Transforms return replacement total weights,
including the input weight and any new Jacobian factors.

| Role / method | Parameters | Result |
| --- | --- | --- |
| Transform / `transform_batch` | `nr_samples` and all concrete batch fields | Concrete batch fields, preserving sample count/order |
| Materializer / `materialize_batch` | `nr_samples`, `latent_batch` | Concrete batch fields, preserving sample count/order |
| Sampler / `pdf` | `nr_samples`, coordinate row-major arrays, optional coordinate offsets; no weights | `{"values":[number-or-null,...]}` with one entry per point, or `{"values":null}` |
| Sampler / `discrete_mass` | `subspaces:[{"fixed_dims":[{"dim":0,"value":2},...]} , ...]` | The same values form, one entry per subspace |
| Sampler / `snapshot` | `{}` | `{"snapshot": <non-null JSON>}` |
| Sampler / `checkpoint_committed` (advertised at initialization) | `{"snapshot": <exact committed snapshot state>}` | `{"ok":true}` |
| Sampler / `persisted_output` | `{}` | `{"output":null}` by default |
| Evaluator or sampler / `diagnostics` | `{}` | `{"diagnostics":{}}` by default |

For unavailable PDF information, return null or null entries. Default optional
methods still have successful responses; an unknown-method error is not a default.
`persisted_output` is display/task output, distinct from recoverable private state.
`snapshot` must preserve all state needed to process pending feedback after restore.
`checkpoint_committed` is sent only after the database save succeeds. Its payload
is the opaque state returned by `snapshot`, not the enclosing GammaBoard checkpoint.
Notification errors leave that checkpoint committed and are retried after 30 seconds
while the runner is active. A newer save attempt supersedes an older pending notice;
after an uncertain commit, an old notice could incorrectly authorize cleanup.
Delivery is best effort and may repeat; implementations must be idempotent.
On restore, the supplied snapshot is authoritative even if no notification arrived.
Acknowledgement does not release artifacts referenced by other stages or backups.
Materializers and transforms have no snapshot method.

`latent_batch` is `{nr_samples, payload}`; its count agrees with the outer count.
The payload is one of the current
[latent representations](../docs/execution-model.md#samples-domains-and-queue-payloads).
For example:

```json
{"nr_samples":2,"payload":{"kind":"indexed_batch","discrete_signatures":[[0]],"discrete_map":[0,0],"continuous_layouts":[2,2],"continuous_values":[0.1,0.2,0.3,0.4],"weights":[1.0,1.0]}}
```

An external sampler's binary coordinate output is encoded into this indexed form
by GammaBoard. Arbitrary new latent payload variants are not a process extension
point. `havana_inference` RNG state is internal serialized state tied to its saved
frozen grid and matching GammaBoard version.

## Notifications, logs, and shutdown

A worker may emit this framed notification before its response:

```json
{"jsonrpc":"2.0","method":"progress","params":{"activity":"phase description"}}
```

It has no response `id` and does not complete the outstanding request. Send logs
to stderr; `@gblog\t<level>\t<message>` records a structured log. The Python SDK
provides `gammaboard_process.log` and redirects `print` safely.

EOF on stdin initiates shutdown. GammaBoard waits `shutdown_grace_seconds`
(default 30), then sends SIGTERM to the process group; after another five seconds
it uses SIGKILL if needed. Do not rely on an extra shutdown RPC. Callback execution
and feedback can repeat after recovery; the
[replay contract](../docs/execution-model.md#tasks-checkpoints-and-failures) applies
to every process role.
