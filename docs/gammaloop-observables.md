# GammaLoop metadata and FeynKit observables

GammaBoard pins GammaLoop and FeynKit to `0871704c0688c7ca170f97d638a6ac7943351414`.
FeynKit observables belong to the `symbolica` feature, also enabled by `gammaloop`.
The base service and standalone management client remain independent of them.

## State preparation

Generate fresh format-28 states with the pinned helper. Copy `state_metadata.json`
with the state. On Unix a read-only deployment can use a directory lease when
`state_metadata.lock` is absent.

Validation and sampler initialization use `StateMetadataReader`; they do not load
models, integrands or native libraries. Worker construction uses
`State::load_at_revision`. Conditional dimensions and local/evaluation/original
group indices come from the same upstream selection resolver. `runtime_overrides`
contains supported data-only settings changes. Arbitrary preprocessing and frozen
physics changes require explicit preparation before submission.

Keep deployed states immutable. Managed saves invalidate cached descriptions by
revision. After manual edits or an untrusted transfer, explicitly use GammaLoop's
`StateMetadataReader::verify_integrity()` before deployment; normal metadata
queries intentionally do not hash the full artifact inventory.

### Compiler provenance and the floating-point environment

GCC before 13 links `crtfastmath.o` into shared libraries compiled with
`-ffast-math`, `-Ofast` or `-funsafe-math-optimizations`. Loading such a library
sets flush-to-zero (FTZ) and denormals-are-zero (DAZ) in the loading thread, and
threads it creates inherit them. GammaLoop's C++ and assembly compilation modes
enable `-ffast-math` by default (the default SymJIT mode does not use a C++
compiler). Under FTZ, subnormal squares of NLO weights (|w| ≈ 1e-155) become
zero and FeynKit rejects the moments. Evaluator builds and GammaLoop calls restore
the thread's MXCSR afterwards. The first time this happens at each call site, the
process logs a warning naming the bits that changed and the MXCSR values before
and after.

The guard covers only x86-64's MXCSR. On aarch64, `crtfastmath.o` from GCC before
13 sets FPCR.FZ the same way, and nothing restores it. Native GammaLoop and
Symbolica evaluators therefore refuse to build on other architectures. The unit
and process evaluators are unaffected, though a process host that embeds a native
evaluator refuses it the same way. Supporting aarch64 needs an FPCR guard and
testing on that hardware.

The pinned helper writes `gammaboard.provenance` (JSON, provenance schema 1) next
to the saved state. It records the compiler's name and version from
`<compiler> --version`, each integrand's compile command from its frozen
compilation mode, and whether any integrand library contains `crtfastmath.o`. The
`.provenance` extension keeps the file out of GammaLoop's artifact inventory, so
`verify_integrity()` still passes. The file is bound to the metadata revision: if
the state is saved again, it applies to the old revision and the provenance
counts as unknown.

Evaluator builds and `gb local run validate` (with or without `--probe`) warn when:

- the recorded flags enable fast-math and the compiler is GCC before 13, or a
  library contains `crtfastmath.o`;
- the provenance is unknown (missing, another schema, or another revision) and
  the build changed the floating-point environment;
- the recorded provenance shows no risk but the build changed the environment
  anyway.

Run validation lists these under `warnings`; they do not fail it. States without
the file remain readable and are treated as unknown provenance. To add the file to
an existing state, prepare it again with the current helper. Copying an old file
does not work, because the revision would not match.

When FeynKit rejects moments, its `InconsistentMoments` error names the histogram
entry, the failed check and its numbers, and whether the validating thread had
gradual underflow. GammaBoard reports that message unchanged. Symbolica does not
restore MXCSR after loading a library, so the guard above stays.

The metadata schema is 5. Observable definitions, samples, deltas
and statistics checkpoints carry FeynKit protocol 5; independently normalized
campaign aggregates use their separate protocol 3. Bin and flow uncertainties
use the recorded centered moments. A single draw provides a mean and leaves its
statistical error unavailable.

Continuous histograms publish the edges `(max − min)·(i/B) + min`, and a value on an
interior edge fills the bin starting there. `include_upper_edge` (required in
snapshots) also places a value equal to `max` in the last bin. Producers that build
dense snapshots or samples directly must use those edges, give zero-entry bins zero
weight, moments and mitigated count, and keep full-covariance totals consistent with
their bins. Mitigation is configured only by `misbinning_max_normalized_distance`;
diagnostics report `mitigated_cluster_count`. The removed `afb` quantity is expressed as a
two-bin `CosTheta` histogram over `[-1, 1]` with `beam_pdg` and `include_upper_edge = true`;
train on its forward − backward difference with an [observable
component](config.md).

## Observable data flow

- Resolve a standalone definition once. Observable names identify entries; titles
  may repeat.
- Native evaluators prepare fully weighted sparse contributions for each draw.
  The host masks stratum misses before forming moments. Conditional stratum
  receivers retain full weights; conditional estimator views apply their fixed allocation.
- Evaluator workers send FeynKit binary deltas, with definitions stored separately
  by hash. Only receivers allocate dense histogram/covariance storage.
- The queue uses `GBAC` v3 (MessagePack/zlib framing around upstream deltas).
  Definition metadata is buffered as JSON: upstream default-field display settings
  must not change MessagePack map lengths during concurrent metadata inspection.
- Checkpoints reuse shared definitions and retain complete recorded moments. Retry IDs and
  ordered, exactly-once merging remain GammaBoard's responsibility.

The process evaluator contract is `gammaboard-evaluation-v4`. The GammaLoop
process worker negotiates [input weights](../process_api/protocol.md#input-weights)
on all evaluations, including scalar training. Other workers can opt in, or
continue receiving weights only on observable requests. Each weight follows the
coordinates in a single binary block. Python callbacks receive them in
`request.weights`. Numerical outputs remain unweighted. FeynKit contributions
already include the weights. The per-draw
snapshot channel remains unweighted and is reduced by the host. Sampler JSON-RPC
and feedback semantics remain v10.

For [correlated views](group-mean.md), the child receives a share of the
outer weight on each view. The group combines sparse fills before computing
moments so each independent draw contributes once to each bin's uncertainty.

## Smooth-reference moments

GammaBoard prepares each draw's contribution with GammaLoop's
`EvaluationResult::prepare_observable_sample`, which needs GammaLoop
`91c6ffaca5b90fa70519e24feb191a938982c402` or later. A state prepared with
`[subtraction.smooth_reference]` reports per-bin integrands of one discrete
observable, typically all moments of a `computation = "moments"` quantity with
`domain = { type = "moments" }` and `covariance = { type = "full" }`. That
observable is filled from these bins in a single pass, never also from the
events. Other observables keep their event fills. Quad and Arb evaluations
(for example `use_f128 = true`) sum events and bins at their own precision and
round once per bin and draw.

Smooth reference subtraction must be part of the prepared state:
`runtime_overrides` cannot add or change `subtraction`. Moments fill every
selected object, so their `entry_selection` must remain `all`.

[Observable components](config.md) select the moments by canonical index, for
example with `M0`, `M1`, `M2` in bins 0, 1, 2:

```toml
[evaluator.observable_components.sigma_T]
observable = "moments"
bins = [[0, -1.0], [2, 5.0]]

[evaluator.observable_components.residual_afb]
observable = "moments"
bins = [[1, 1.5], [0, -0.42]]
```

Like other components, they divide out the sampler weight, so accumulators
apply it once. They work in `sample`, `plot_line`, `image` and `group_mean` tasks.
The `gammaloop` accumulator records the full covariance of all moments. GammaLoop
checks the stability of every smooth bin, not only the primary integrand, and
sets `is_nan` if any bin is nonfinite, so a draw with an unstable non-primary moment is
[flagged](#invalid-native-results) like any other.

## Invalid native results

GammaLoop sets `is_nan` when it replaces a NaN or infinite part of a value by
zero and clears the draw's events and smooth bins. It also reports whether the
final stability level failed (which may keep the draw's events, so histogram
checks alone cannot detect an unstable substitute). Diagnostics count both cases
in `count_nan_or_unstable`. The evaluator uses the same rule.

- A request for a named [observable component](config.md) fails at the first such
  row, before observable preparation. This covers scalar, vector and `gammaloop`
  tasks and [grouped views](group-mean.md).
- Values-only and histogram requests keep the returned value. The worker logs a
  warning with `row`, `point_sha256` and `failure` (`nan` or `unstable`), even
  without requested diagnostics. A call logs the first eight affected rows.
  If more occur, it also logs the total. The limit resets with each call.
  `group_mean` still fails the batch for such a view.
- With `reject_flagged_rows = true` in the evaluator parameters, values-only and
  histogram requests fail at the first such row too, before its value or events are
  used and without a warning. The error ends with `; reject_flagged_rows is set`
  for a request without named components. Named components keep their
  usual rejection reason. The native evaluator and the
  [process wrapper](../process_api/examples/rust_gammaloop/README.md) share the
  setting, which run metadata then records as `reject_flagged_rows: true`.
  The default keeps the behaviour above, and stored default
  configurations and metadata omit the field.
- With `zero_flagged_rows = true` instead, every request, including named
  observable components, replaces such a row by zero rather than failing.
  Every requested component (`real`, `imag` and each named component) is
  `0.0`, raw details report a zero integrand value beside the returned
  parameterization Jacobian, and a histogram request receives an empty draw:
  the row counts as one draw of weight zero, so it is never dropped from the
  estimate's sample count, but none of its events or smooth bins reach a bin.
  The flagged result is never prepared, because an unstable row may keep
  inaccurate events and smooth bins. Diagnostics still count the row in
  `count_nan_or_unstable` (and `count_nan` for `nan`), and the worker logs
  `zeroed a GammaLoop result flagged as NaN or unstable` with the same `row`,
  `point_sha256` and `failure` fields and the same per-call limit. A
  nonfinite value or smooth bin still fails, and `group_mean` still fails the
  batch for a zeroed view, because the diagnostics still report it. The
  setting cannot be combined with `reject_flagged_rows`: validation rejects
  configurations that set both. Run metadata records `zero_flagged_rows: true`
  only when set. Zeroing biases the estimate by the omitted contributions of
  flagged rows; compare `count_nan_or_unstable` with the sample count to judge
  their share.
- A nonfinite value, for example from the parameterization Jacobian, always fails.
  This error and the component rejection contain `row=… point_sha256=…`.
- A nonfinite [smooth-reference bin](#smooth-reference-moments) also always fails
  (`non-finite GammaLoop smooth-reference bin`). GammaLoop itself flags such a draw
  as NaN and drops its bins, so this only guards that contract.
- Other evaluation errors of a row, such as a failed GammaLoop evaluation, observable
  preparation or component value, start with `row=… point_sha256=…: ` followed by the
  original message. Other error kinds are unchanged.

The locator appears in diagnostics only. It does not change result data,
checkpoints or the wire format. Log delivery is best effort. The warnings
and the locator omit coordinates. A propagated GammaLoop error retains its
original message, which can include numerical details.

GammaBoard discards a failed batch before reduction or sampler feedback.
Direct callers using streaming callbacks such as `eval_samples` may already
have seen earlier rows. Buffer them until the call succeeds and discard
them all on failure.

A retry evaluates the same points with the same weights. Repeating the work
up to the first flagged row takes time and consumes a retry. A deterministic
failure can exhaust `max_batch_retries`. Use the locator to check the point
and its precision settings. Failed attempts do not contribute to the completed
stage's numerical counters. Check the evaluator metadata and failure logs
alongside those counters.

The setting covers GammaLoop's row status. A histogram can separately report
dropped fills through `nan_value_count`. Check that count for each histogram
used in an estimate. A finite but inaccurate row that passes GammaLoop's own
stability checks still needs independent numerical controls.

`row` is zero-based within one call of the GammaLoop evaluator. `point_sha256` is the
lowercase hexadecimal SHA-256 of the point as that evaluator receives it.
Materialization, stratification and transforms have already run. GammaLoop
has yet to map graph groups. Hash these little-endian fields in order,
without separators.

1. The number of continuous coordinates as `u64`
2. Each coordinate's binary64 bits, so `-0.0` differs from `0.0`
3. The number of discrete indices as `u64`
4. Each index as a signed `i64`
5. The binary64 bits of the total weight, the product of the point's weight factors
   from left to right, starting at 1.

Use the same calculation when replaying the sampler.

```python
import hashlib
import struct


def point_sha256(continuous, discrete, total_weight):
    data = struct.pack(f"<Q{len(continuous)}d", len(continuous), *continuous)
    data += struct.pack(f"<Q{len(discrete)}q", len(discrete), *discrete)
    data += struct.pack("<d", total_weight)
    return hashlib.sha256(data).hexdigest()
```

Equal points have equal hashes. A native call covers one claimed batch, and a retry
repeats its rows. The warning does not identify the batch. In a `group_mean` of `n`
views, view `v` of draw `d` is row `d·n + v` of the child call. Its point has the view's
coordinates, no discrete indices and total weight `W * (1/n)` in binary64, where `W`
is the draw's total weight.

The Rust [GammaLoop process wrapper](../process_api/examples/rust_gammaloop/README.md)
receives one request per host call and each total weight as a single factor, so rows
and hashes agree with native evaluation. Its errors reach the host after a
`process worker error:` prefix. The wrapper writes both warnings, with the same
fields, as plain lines on stderr. The host logs each as a worker warning prefixed by
`[<label> stderr]`. Other events still reach only GammaLoop's own logging. Rust code
embedding `gammaboard_gammaloop::GammaLoopEvaluator` obtains the same copies with
`set_warning_sink`. Other process
evaluators do not compute the locator.

## Results and deployment

Campaigns add independent child estimates with signed coefficients; they do not
pool their samples. Partial coverage and failed children's last valid results are
preserved. Aggregate JSON exports contain explicit estimates, not invented raw
moments. Original child snapshots can be included separately.

Recorded covariance is opt-in. Display rebinning uses FeynKit when the source
snapshot contains the needed moments, and otherwise retains the labelled
uncorrelated-bin approximation. Comparison-only and combined independent-estimate
views preserve available within-histogram covariance but cannot infer missing moments. Rebinning
changes display data, never recovery statistics.

The current database model is 22 and the saved-state envelope is 10. Each observable
crate transition so far used a fresh schema and omitted conversion from the preceding
observable formats; this is not a general restriction on future migrations.
Install matching service, workers, dashboard and evaluator SDK. Sampler JSON-RPC
remains v10. Existing deployments and their files are not reset by build or
validation commands. See [compatibility](compatibility.md) for upgrade requirements.
