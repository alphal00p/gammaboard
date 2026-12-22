# Run and task configuration

Run cards use TOML 1.1. Start from [run/task templates](../resources/templates),
then validate with `gb run validate CARD`. Runner defaults are listed in
[run.toml](../src/config_defaults/run.toml); hosting settings are in
[deployment](deployment.md). Dashboard controls and imports/exports are in
[operations](operations.md#read-results-and-plots).

## Integration runs

Omitted `kind` means `integration`. Only integrations have a task queue.

```toml
name = "example"
target = { kind = "scalar", value = 1.0 }

[evaluator]
kind = "unit"
continuous_dims = 1

[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = { max_samples = 10000 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo", seed = 0 } }
```

The first evaluator establishes the run's domain; later evaluators must preserve
it. `evaluator_requirements` and `sampler_requirements` match worker capabilities
with `>=`, for example `sampler_requirements = { gpu = 1 }` at the run root.

Optional `target_error` gives independent, one-standard-deviation uncertainties
for the reference target. Use a number for a scalar target, or a partial map:

```toml
target = { kind = "vector", components = { real = 1.0, imag = 0.0 } }
target_error = { real = 0.02 }
```

Omitted errors are zero; supplied errors must be finite, nonnegative and refer to
target components. This also works for integration campaign targets. The signed
comparison pull is `(estimate − target) / sqrt(sampling_error² + target_error²)`;
target errors do not change sampling errors or stopping criteria. See
[reading results](operations.md#read-results-and-plots) for comparison details
and target bands in the dashboard.

### Evaluators and samplers

| Kind | Main settings |
| --- | --- |
| `unit` evaluator | Dimensions, delay/CPU work, optional synthetic histograms; [benchmark fixture](../benchmarks/synthetic/README.md) |
| `symbolica` evaluator | `args`, tagged `source` with expression/constants or compiled-library settings |
| `gammaloop` evaluator | `state_folder`, integrand selection; dimensions inferred from state |
| `process_evaluator` | `command`, `args`, optional `cwd`/`descriptor`; [process guide](../process_api/README.md) |
| `group_mean` evaluator | `views`, `child`. Pack correlated views of a draw into one point. [Layout, weights and examples](group-mean.md) |
| `naive_monte_carlo` sampler | Optional `seed` |
| `havana_training` sampler | `seed`, `bins`, `samples_for_update`, `initial_training_rate`, `final_training_rate` |
| `havana_inference` sampler | Trained source and optional `seed` |
| `process_sampler` | `command`, `args`; sampler defines its training windows |

For GammaLoop, regenerate states with the revision pinned by GammaBoard. Changing
channel definitions/order requires a new run and trained grid. `graph_groups`
selects/reorders groups after the saved named-group filter. `runtime_overrides`
accepts GammaLoop's supported data-only settings changes (for example sampling,
observables and stability). Unsupported physics changes or nonempty
`preprocessing.commands` require explicit state preparation; validation never
executes them. `use_f128 = true` skips double-precision stability levels. See the
[GammaLoop card](../resources/templates/runs/gammaloop-four-phases.toml) for field names.
With `reject_flagged_rows = true`, values-only and histogram requests fail on
the first row GammaLoop flags as NaN or unstable. The default is `false`,
which retains finite substitutes and emits warnings. With
`zero_flagged_rows = true`, every request, including named observable
components, replaces such a row by zero with a warning, counts it in
`count_nan_or_unstable` and gives histograms an empty draw. Nonfinite values
still fail. The two settings are mutually exclusive. See the
[numerical checks and limits](gammaloop-observables.md#invalid-native-results).

The evaluator's `training_projection` selects the per-draw value used for sampler
training, Voronoi stratification, training ESS and campaign allocation/stopping under the
`gammaloop` accumulator, and the synthetic `value` of scalar tasks; the cross-section
estimate does not depend on it. Choose `real`, `imag`, `abs` or `abs_sq` of the complex
integrand, or `{ component = "<name>" }` to train on one of the evaluator's observable
components. `vector` tasks ignore it and set their own; see
[`gammaloop` and `vector` tasks](#gammaloop-and-vector-tasks).

An observable component is an additional real output beside `real` and
`imag`. It combines weighted bins from one or more observables in a single draw.

```toml
[evaluator]
kind = "gammaloop"
# Only used by `gammaloop` accumulator tasks and the `value` of scalar tasks;
# vector tasks set their own training_projection.
training_projection = { component = "afb" }

[evaluator.observable_components]
# F − B of the two-bin CosTheta histogram "b_hemispheres". `projection = "real"` is the default.
afb = { observable = "b_hemispheres", bins = [[0, -1.0], [1, 1.0]], projection = "real" }
# A labelled discrete histogram can name its bins instead (or mix both forms).
channel_asymmetry = { observable = "channel", bins = [["forward", 1.0], ["backward", -1.0]] }
# The same combination squared, as a nonnegative training target.
afb_sq = { observable = "b_hemispheres", bins = [[0, -1.0], [1, 1.0]], projection = "abs_sq" }
# One bin as the training target (by label or index), e.g. `training_projection = { component = "signed" }`.
signed = { observable = "afb_electron", bins = [["signed", 1.0]] }
# This component subtracts 0.37 times bin 0 of denominator from the accepted bin.
residual = { observable = "numerator", bins = [["accepted", 1.0], [{ observable = "denominator", bin = 0 }, -0.37]] }
```

For sampler weight `w` and weighted bin contributions `hᵢ`, the component
returns `c = Σ λᵢ hᵢ / w`. The accumulator applies `w` once. Combinations
across observables use a compensated dot product to reduce roundoff in
cancellations. Single-observable combinations retain their original summation
order and arithmetic. An empty bin contributes zero. A reported invalid fill
in any selected histogram fails the evaluation, as does a draw that GammaLoop
flags as NaN or unstable ([invalid native results](gammaloop-observables.md#invalid-native-results)).

The optional `projection` acts on the complete combination. The default
`real` returns `c`, `abs` returns `|c|`, and `abs_sq` returns `c²`.
For example, the mean of `afb` estimates F − B, while `afb_sq` trains
on its squared contribution. Each histogram already selects a phase,
so a component cannot use `imag`. With [`group_mean`](group-mean.md),
all components must use `real` so the views average linearly.
Component names must differ from `real`, `imag` and `value`.

Each `[bin, weight]` pair needs a finite weight. A bin label or canonical
index selects a bin from the component's default `observable`. To select
another histogram, use `{ observable = "<other>", bin = … }` with exactly
those fields and a label or index for `bin`. Qualified selectors cannot nest.

* Continuous bins follow their numeric order. For `B` bins, index `B`
  selects underflow and `B + 1` selects overflow.
* A discrete bin's canonical index is `bin_id − min_bin_id`. Display order
  has no effect. Configured or inferred labels such as graph names must
  identify exactly one bin. Flow bins have no labels.
* Select each bin at most once per component, including aliases. GammaBoard
  checks the configuration against the saved definition, retains the labels
  in the task and binds them to canonical indices at worker startup.
  `reference_gaussian` cannot use native observables.

Check the event selection, normalization and phase of the contributing
histograms. For N − aD, the selections must be compatible and `a` must
convert D to the units of N.

#### `gammaloop` and `vector` tasks

A component is requested like `real` or `imag`. GammaLoop evaluates the full integrand
for every draw either way; the task's accumulator decides which outputs workers send back
and what gets estimated. A typical pair with the evaluator above:

```toml
# Training phase: workers send no histograms. "real", "imag" and "afb" each get their
# own scalar estimate; the sampler trains on "afb", one value per draw.
[[task_queue]]
kind = "sample"
accumulator = { config = { kind = "vector", components = ["real", "imag", "afb"], training_projection = { kind = "component", name = "afb" } } }

# Inference phase: workers also accumulate and send the histograms. Estimates are "real",
# "imag" and the histograms; "afb", the evaluator's training_projection, is the per-draw
# value and keeps its own mean and error.
[[task_queue]]
kind = "sample"
accumulator = { config = "gammaloop" }
```

| | `accumulator = { config = "gammaloop" }` | `kind = "vector"` |
| --- | --- | --- |
| Per-draw outputs | `real`, `imag`, plus the evaluator's training component if it names one | exactly the listed `components`; anything unlisted is not sent or estimated |
| Histograms | accumulated by workers and sent | none |
| Estimates | `real` and `imag`, plus separate statistics for an `abs_sq` or component training projection | one independent scalar estimate per listed component |
| Per-draw training value | the evaluator's `training_projection` | the task's `training_projection`: a listed component (reuses its estimate) or `{ kind = "norm" }`; defaults to the first component |
| Per-stratum estimates (stratified phases) | `real` and `imag` only | every listed component |

With `components = ["afb"]` alone, a vector task trains and stops on F − B but keeps no
cross-section estimate. `accumulator = { config = "scalar" }` is the one-component form:
its `value` is the evaluator's training projection.

Because `gammaloop` strata only estimate `real` and `imag`, stop conditions and scans on
the training projection's mean, error or RSD report a component projection as
unavailable per stratum there; per-stratum training ESS remains available.

For a precompiled Symbolica evaluator, provide a shared library and its exported
function name. Fixed bindings are separate from sampled arguments:

```toml
[evaluator]
kind = "symbolica"
args = ["x"]
[evaluator.source]
kind = "compiled"
path = "artifacts/eval.so"
name = "eval"
compiled_args = ["scale", "x"]
bindings = { scale = 2.0 }
```

The library must use Symbolica's complex evaluator ABI; it is not an arbitrary C
function. Generate it with the compatible Symbolica version. Relative paths are
resolved through resource roots. The compiled evaluator and fixed bindings have
an automated regression test; no generated physics evaluator is bundled.

## Task sources and training

Tasks have unique names within a run. For sampling, `evaluator`, `accumulator`,
and `sampler` accept:

| Source | Meaning |
| --- | --- |
| Omitted or `"latest"` | Continue from the preceding effective stage |
| `{ from_name = "earlier-task" }` | Restore that task's saved state/configuration |
| `{ config = ... }` | Start with explicit configuration; accumulator state is fresh |

Havana inference can import a selected trained grid:

```toml
[[task_queue]]
name = "inference"
kind = "sample"
stop_condition = { max_samples = 1000000 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "havana_inference" }, from_stage = "training" }
```

Without `from_stage`, Havana inference uses the latest compatible prior stage.
A new seed starts a new random stream; omitting it continues the source stream.
Use `publish_result = false` on training and a fresh inference accumulator to
exclude training samples from published estimates. Unsupported handoffs fail.

| Other tasks | Purpose |
| --- | --- |
| `set_accumulator` | Establish/reset accumulator state without generating work |
| `pause` | Stop at a deliberate queue boundary |
| `image`, `plot_line` | Evaluate plane/line raster geometry |
| `pdf_adaptation_image`, `pdf_adaptation_plot_line` | Inspect a saved sampler's PDF |

`batch_transforms` inherits when omitted; `[]` clears it. Clear inherited transforms
on raster tasks that use direct geometry coordinates. Raster `discrete` selects
the branch; its dimensionality must match the geometry. Task append files accept
`[task]`, `[[task_queue]]`, or both (single task first).

Raw `image` and `plot_line` tasks accept `accumulator = { components = ["x", "y", "z"] }`
for named vector outputs. The compact `"scalar"` form means `["value"]`; `"vector"`
means the complex pair `["real", "imag"]`. Images provide one selector for components
and the full vector magnitude; complex phase is offered only for real/imag output.
Use a task-local evaluator returning `real` and `imag` when a complex view is
wanted for part of a higher-dimensional output.

#### Integrand slices in momentum space

Raster points are `offset + t·direction` for lines and
`offset + t·u_vector + s·v_vector` for planes. They need not lie in the unit
cube: only the number of coordinates and the discrete branch must fit the run's
domain, which run creation checks. With `momentum_space = true`, GammaLoop reads
them as spatial loop momenta `(x, y, z)` in GeV, one triple per loop, and its values
contain no parameterization Jacobian. In a [`group_mean`](group-mean.md), the
triples of each view follow one another.

```toml
name = "threshold-slices"

[evaluator]
kind = "gammaloop"
state_folder = "states/my_process"
integrand_name = "default"
momentum_space = true
reject_flagged_rows = true

# Observables saved with the state; see "Evaluators and samplers" above.
[evaluator.observable_components]
M0 = { observable = "moments", bins = [["M0", 1.0]] }
M1 = { observable = "moments", bins = [["M1", 1.0]] }
M2 = { observable = "moments", bins = [["M2", 1.0]] }
residual = { observable = "moments", bins = [["M0", 1.0], ["M1", -1.0], ["M2", -1.0]] }

# A ray through one loop momentum, from -500 to 500 GeV along z.
[[task_queue]]
name = "ray"
kind = "plot_line"
display = "components"
accumulator = { components = ["real", "M0", "M1", "M2", "residual"] }
[task_queue.geometry]
offset = [0.0, 35.0, 0.0]
direction = [0.0, 0.0, 1.0]
linspace = { start = -500.0, stop = 500.0, count = 1001 }

# The x-z plane of the same momentum. t runs along u_vector, s along v_vector.
[[task_queue]]
name = "plane"
kind = "image"
accumulator = { components = ["real", "M0", "M1", "M2", "residual"] }
[task_queue.geometry]
offset = [0.0, 35.0, 0.0]
u_vector = [1.0, 0.0, 0.0]
v_vector = [0.0, 0.0, 1.0]
u_linspace = { start = -500.0, stop = 500.0, count = 201 }
v_linspace = { start = -500.0, stop = 500.0, count = 201 }
```

The example has one loop. Give three coordinates per loop and view otherwise.
A point that GammaLoop flags as NaN or unstable
[fails the task](gammaloop-observables.md#invalid-native-results) after its batch
retries, because named components and `reject_flagged_rows` never replace a value.
The failure reason identifies the point by `point_sha256`. Shift `offset` or the
range slightly to avoid a singular point, or use `use_f128 = true`. Replacing
`reject_flagged_rows` by `zero_flagged_rows = true` instead plots such a point as
zero, with a worker warning.

Dashboard line and image panels offer a
[signed log scale](operations.md#signed-log-scale-of-slices) for terms that
cancel. `gb run task raster` exports the grid with
[every component](local-cli.md#raster-slices).

### Checkpoint policy

Set periodic recovery triggers inside a sample task:

```toml
checkpoint = { interval_seconds = 3600.0, interval_samples = 0 }
```

The default saves hourly. Zero disables that trigger; either positive threshold
can trigger a save. For example, `interval_seconds = 0` and
`interval_samples = 10000000` saves after ten million newly completed task samples,
including zero contributions. Setting both to zero disables periodic saves but
retains activation, pause and completion checkpoints. Inherited accumulator samples
do not count toward the new task's sample interval. See [recovery semantics](execution-model.md#tasks-checkpoints-and-failures)
and [backup/restore commands](operations.md#backup-and-recovery).

## Accumulators and measurements

- `"scalar"` is shorthand for statistical vector component `value`.
- `vector` names components and a `training_projection`: `{ kind = "component",
  name = "real" }` or `{ kind = "norm" }`. Components must be nonempty, unique,
  and different from reserved `training_projection`.
- `moments = 2` is the default; `4` enables uncertainty estimates requiring fourth
  moments. Component projections reuse component statistics.
- `full_vector` retains every weighted value; size grows with sample count.
  Scalar collections can also return training feedback. Multi-component
  collections have no training projection and require feedback-free sampling.
- `gammaloop` retains native observable/histogram state and complex estimates.

Optional `discrete_projections` specifies `items` with `name`, `dims`, and
`fixed_dims`. `normalization` is `contribution` (default) or `conditional_mean`;
optional `streams` selects components. See the [projection example](../process_api/examples/python_evaluator/run.toml).

Sample stopping supports `max_samples`, `min_samples`, `absolute_error`, and
`relative_error`, with an optional metric selector.
Invalid values/overflow fail the entire batch and follow the retry policy;
they are never silently dropped or replaced with zeros.

Measurements default to every component's mean. To select one metric:

```toml
measurement = { selection = { kind = "metric", name = "variance", component = "real" } }
```

An omitted component selects the training projection. Scans/tuning also choose
`source_task`; tuning objectives use `mode = "minimize"` or `"maximize"`.

## Controllers

Controllers are root run kinds, each creating ordinary inspectable child runs.
They do not accept an integration task queue or a parent evaluator.

| Kind | Settings and example |
| --- | --- |
| `integration_campaign` | `children`, optional `child_run` / `child_replacements`, `allocation`, `stop_condition`, optional `target`; [card](../resources/templates/runs/tetrahedron-campaign.toml) |
| `parameter_scan` | `parameters`, `child`, `measurement`, `max_concurrent_runs`; [card](../resources/templates/runs/tetrahedron-scan.toml) |
| `hyperparameter_tuning` | `parameters`, `child`, `objective`, `optimizer`, `max_concurrent_trials`; [card](../resources/templates/runs/tetrahedron-tuning.toml) |

Child `run` is an inline TOML string or `{ file = "path.toml" }`. An integration
campaign can set a top-level `child_run` using the same syntax; children inherit it
when they omit `run`, and an explicit child `run` overrides it. Without `child_run`,
each child must supply `run`. Relative references are resolved and contents frozen
at submission, including the default source. Generated parameter values override
child `replacements`, which override the child card's defaults. Campaign-wide
`child_replacements` take precedence over both child layers; a child's optional
`override_replacements` takes highest priority (see [Replacements](#replacements)).

A scan/categorical source chooses exactly one of `values`, `linspace`, or `range`. Tuning supports
`grid_search` (no parameters), `random_search`, and `egobox` with typed `params`.

Campaigns sum independent child estimates with signed coefficients and combine
uncertainties in quadrature. Correlated estimates require covariance handling
outside this model. Campaigns follow each child's latest publishing sample stage;
error convergence waits for final publishing stages. Compatible histograms are
combined; incompatible layouts are reported as omitted.

`max_total_samples` is a hard cap on logical samples across every child stage,
including training and plotting. Error targets can finish earlier. A cap too small
for every final publishing stage fails explicitly. The [execution specification](execution-model.md#sample-budgets)
defines reservations, queued/buffered work, pilot grants, and retry accounting.

The default allocation favors expected variance reduction per second
(`weighted variance × throughput / samples`) after pilot coverage.
`largest_variance` ignores cost. Increase `min_samples_per_child` or
`allocation_window_samples` for steadier decisions. Displayed variance contribution
is not the allocation score.

```toml
[allocation]
max_active_runs = 4
min_evaluators_per_run = 2
allocation_window_samples = 100000
min_samples_per_child = 10000
algorithm = "variance_reduction_rate"
```

`max_active_runs` defaults to 1 and is a ceiling. `min_evaluators_per_run` defaults
to 2 and must be positive. An active child reserves one sampler and at least that
many evaluators. Automatic assignment chooses complete compatible worker bundles,
then distributes remaining evaluators. Six interchangeable free workers therefore
support two samplers and four evaluators, even with `max_active_runs = 4`. Existing
operator-assigned pool roles are preserved. Insufficient resources leave children
waiting; changing the ceiling does not launch workers or convert assigned roles.
The campaign summary shows the ceiling, assigned roles and available concurrency.

`allocation_window_samples` is a **per-child scheduling quantum**, counted across
all child stages, including training. Each child keeps its workers until its own
quantum drains. Only that slot is reconsidered; other children keep progressing.
Pilot coverage has priority, then the allocation score decides between the
incumbent and waiting children. Equal scores keep the incumbent. Continuing a
child renews its quantum without restarting its sampler. Switching checkpoints
its sampler/statistics and preserves the workers of other retained children.

Applying campaign scheduling settings immediately rechecks assignments using the
new concurrency, resource requirements and priorities, even during an unfinished
quantum. Workers checkpoint before switching. Existing grants remain reserved
and can resume later; changing the quantum size affects future grants. A changed
stopping condition is rechecked too, including whether draining is still needed.

Every campaign uses durable cumulative quantum grants, including campaigns with
only an error target. Grants also enforce `max_total_samples` when specified.
Error convergence stops granting new quanta, finishes outstanding grants, and
rechecks the target before publishing completion. Final publication waits for
worker checkpoints. Interrupted grants survive pause, worker loss and controller
recovery; they are not issued a second time.

## Batch and resource tuning

```toml
[sampler_aggregator_runner_params]
io_threads = 1
# Optional: publish full observables less often than lightweight progress.
frontend_sync_interval_ms = 2000
observable_sync_interval_ms = 10000

[sampler_aggregator_runner_params.queue]
training_scheduling = "auto"
min_training_batch_eval_ms = 2.0
target_batch_eval_ms = 2000
max_batch_size = 32768
max_generation_size = 262144
```

| Setting | Effect |
| --- | --- |
| `training_scheduling` | Training-window batch policy: `auto`, `uniform`, or `guided` |
| `min_training_batch_eval_ms` | Estimated useful-work floor for training batches, in ms; defaults to 2, zero disables it |
| `target_batch_eval_ms` | Adaptive evaluator batch duration; larger values amortize overhead |
| `max_batch_size` | Transport batch cap; larger batches can increase memory/database cost |
| `max_generation_size` | Sampler draw cap, independent of evaluator splitting; not a total memory cap |
| `fixed_batch_size` | Evaluator batch size, capped only by `max_batch_size` and the remaining draw; bypasses adaptive training splitting |
| `io_threads` | Sampler I/O threads per runner; requires allocated cores and a runner restart |
| `observable_sync_interval_ms` | Full observable publication cadence; defaults to `frontend_sync_interval_ms`. Progress updates keep their own cadence. |
| `max_batch_retries` | Failed evaluations at which a batch, and its task, fail (default 3) |
| `max_batch_reclaims` | Lost claims (expired evaluator leases) at which a batch, and its task, fail (default 10); counted apart from retries |

The six queue fields can be changed live through task `queue_tuning` or the
dashboard. Omitted fields inherit run defaults. Scheduling and the useful-work
floor live under **Queue tuning → Advanced**, also for campaign bulk edits. These
two settings can be saved before a training window starts, and are ignored during
inference or fixed batching. Generation changes apply to the next draw.

Training windows remain sampler-owned and can span multiple draws. `auto` selects
uniform sizing (approximately equal packets) or guided sizing (larger packets
first, then smaller tail packets). Both use the configured useful-work floor,
limited by the target evaluation time, draw and batch caps. The estimated minimum
samples are `ceil(effective_floor_ms / observed_ms_per_sample)`; this is a sizing
estimate, not a delay or guaranteed runtime. The initial probe and final remainder
can be smaller. A short window may use fewer evaluators.
Workers still claim work dynamically. Batch insertion and result preparation run
independently; checkpoints wait for ordered accumulator merges before saving.
See [the training pipeline comparison](training-pipeline.md) for draw/packet
boundaries, execution details, recovery guarantees and the complete tuning table.
Leave other queue settings at their defaults unless
[benchmarks](benchmarking.md) justify a change. Threads do not allocate CPU cores.

## Replacements

Run, task-append, and node-launch cards support `replacements`; server/runtime
configs do not. `$(name:default)` as an entire string becomes the selected TOML
value; inside a larger string it is interpolated as text.

```toml
replacements = { samples = 10000, center = 0.5 }
# Inside the relevant task/evaluator tables:
# stop_condition = { max_samples = "$(samples:1000)" }
# source = { kind = "expression", expr = "(x - $(center:0.0))^2" }
```

Integration campaigns also accept a top-level `child_replacements` table. These
shared values are merged into every child's `replacements` table and take
precedence over ordinary per-child bindings and defaults in the child card. To
make an explicit exception, set `override_replacements` on that child. Priority,
highest first:

1. `children.override_replacements`
2. Campaign `child_replacements`
3. `children.replacements`
4. The child card's own `replacements`
5. Placeholder fallback

Unused keys have no effect. Ordinary parent `replacements` keep their existing
scope; shared values and per-child bindings (including overrides) can reference
them with `$(name:default)`. A key may appear in both parent `replacements` and
`child_replacements`: the parent value applies to parent placeholders, and the
shared child value applies to children unless explicitly overridden. For example,
`child_replacements = { state_folder = "$(state_folder:states/fallback)" }`
explicitly forwards the regular parent replacement.

```toml
kind = "integration_campaign"
name = "campaign"
child_run = { file = "child.toml" }
child_replacements = { state_folder = "states/common" }
stop_condition = { max_total_samples = 100000 }

[[children]]
name = "first"
replacements = { graph_group = 0 }

[[children]]
name = "second"
replacements = { graph_group = 1 }
override_replacements = { state_folder = "states/alternative" }
```

The child card uses `$(state_folder:states/fallback)` and `$(graph_group:0)` where
needed. Shared bindings are resolved when the campaign definition is parsed; the
stored effective definition contains an explicit source and merged replacement
table for each child, while the original definition retains the separate tables.
Shared replacements also apply to children with an explicit `run` override.

## Stratified inference

Use `estimator = "pooled"` (default) while training a pipeline with
`sampler.config.stratification.kind = "voronoi"`. Set its stratum-only `domain`, prefix-keyed output-space `centers`
and optional positive component `scales`. The inference task selects
`estimator = "stratified"`, `from_stage = "train"`, and an explicit fresh
`accumulator = { config = ... }`. No user probability table is accepted.
The frozen sampler supplies it through `discrete_mass`. See the
[statistical specification](stratification.md) and the
[tetrahedron run](../resources/templates/runs/tetrahedron-native.toml).

Symbolica can evaluate named real vectors using
`source = { kind = "expressions", components = ["x", "y", "z"], exprs = ["t", "2*t", "-t"] }`.
The accumulator component order must agree. Existing `kind = "expression"`
retains scalar or complex real/imag output. Stratification requires a statistical
scalar/vector accumulator or a GammaLoop-compatible observable producer satisfying
the masking contract; `full_vector` is unsupported. Ordinary raster tasks do not
attach a sampling partition. PDF-inspection tasks inherit the source partition
and inspect all its complete prefixes automatically.

With `accumulator = { config = "gammaloop" }`, Voronoi centres are pairs of
`[real, imag]`. For example, `domain = { rectangular = { strata_dims = 1, discrete_cardinalities = [2], continuous_dims = 0 } },centers = { "0" = [-1, 0], "1" = [1, 0] }` splits by real-part sign.
The primary integral and every observable bin use conditional per-stratum statistics.
Process observable callbacks return unweighted per-sample contributions under protocol v10;
GammaBoard applies masking and weights centrally.

## PDF diagnostic tasks

Append a diagnostic task to a trained or frozen sampler:

```toml
[[task_queue]]
name = "stratum-pdf"
kind = "pdf_adaptation_plot_line"
sampler = { from_name = "inference" }
geometry = { offset = [0.0], direction = [1.0], linspace = { start = 0.0, stop = 1.0, count = 4097 } }
```

`geometry.discrete` specifies **integrand** discrete coordinates, excluding the
stratum prefix. Every complete prefix is inspected, including ragged/sparse labels.
The saved source determines the partition and training projection. Diagnostic
statistics start fresh and do not modify the source or publish a new integral.

The [native tetrahedron card](../resources/templates/runs/tetrahedron-native.toml)
contains a complete 1D PDF line task. For two-dimensional inputs, use the plane
geometry form above with matching two-entry coordinate vectors.
[PDF inspection](operations.md#stratum-plots-and-pdf-inspection) describes display
controls; the [probe contract](stratification.md#stratum-plot-data-and-pdf-probes)
defines densities, normalization and supported coordinate mappings.
