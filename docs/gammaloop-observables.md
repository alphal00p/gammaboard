# GammaLoop metadata and FeynKit observables

GammaBoard pins GammaLoop and FeynKit to `bedb753f596671ef2398985e8128b0eb2d0655f6`.
FeynKit observables belong to the `symbolica` feature, also enabled by `gammaloop`.
The base service and standalone management client remain independent of them.

## State preparation

Generate fresh format-27 states with the pinned helper. Copy `state_metadata.json`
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

The process evaluator contract and selected-output encoding are v3. Requests for
observables append one finite outer weight per draw to the coordinate binary block.
Python callbacks receive these in `request.weights`; numerical outputs remain
unweighted. FeynKit contributions already include the weights. The per-draw
snapshot channel remains unweighted and is reduced by the host. Sampler JSON-RPC
and feedback semantics remain v10.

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

The current database model is 21 and the saved-state envelope is 10. Each observable
crate transition so far used a fresh schema and omitted conversion from the preceding
observable formats; this is not a general restriction on future migrations.
Install matching service, workers, dashboard and evaluator SDK. Sampler JSON-RPC
remains v10. Existing deployments and their files are not reset by build or
validation commands. See [compatibility](compatibility.md) for upgrade requirements.
