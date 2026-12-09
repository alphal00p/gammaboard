# Observable crate requirements: campaigns and result-pipeline costs

Implementation follow-up: [observable upgrade and request pipeline](observables-upgrade.md).
The findings and proposals below describe the frozen pre-upgrade comparison unless
explicitly dated otherwise; the follow-up records implemented changes and new checks.

Handoff, updated 2026-12-07. **Requested APIs below are proposals, not implementations.** Verified API coverage refers to FeynKit/GammaLoop revision `9e4021da0e00b435b9158424297514adad891a9a`. Measurements compare frozen main `7cfb6187` / GammaLoop `00d7f4c9` with GammaBoard `530278c2` plus the retained-receiver patch / GammaLoop `9e4021da`. The [suite report][report] records executable hashes, scope and individual checks. The [GammaBoard audit](campaign-observable-pipeline-and-cache-audit.md) covers application responsibilities.

## Current integration status (e12e44ee)

The original request and measurements below are retained as a record of the
`9e4021da` implementation. The following requests are now covered by the published
crate and used by GammaBoard:

| Original request | Current integration |
| --- | --- |
| Mutable independent-estimate aggregation | `IndependentEstimateAccumulator`, exact contribution add/remove/replace, covariance-aware rebinning and serialized compensation/availability. The parent retains source references outside the numerical aggregate. |
| Typed samples and separate validation | `ObservableSample::new`; normal accumulation validates accepted draws, with explicit validation before masking. |
| Borrowed snapshots and shared-definition recovery | Statistics-only borrowed receiver views, separately stored definitions and complete receiver restore. Selected display data is never recovery state. |
| Checked raw receiver merges | Prepared accumulator merges; dense snapshot imports use the owned conversion workaround described below. |
| Reusable binary encoding | `write_to` into reused queue-codec buffers. These tests retain the same wire payload size. |
| Receiver totals including pending work | Checked against scalar/stratum attempt counts without creating a snapshot. |

The scaled-delta API exists, but its update cannot participate in the prepared
pooled/stratum commit used here. GammaBoard therefore keeps full-weight stratum
receivers and applies conditional normalization on read. This avoids introducing a
partially committed cross-receiver update. Reusable prevalidated tokens, a new
canonical definition format and per-sample temporary-delta removal remain profiling
questions, rather than prerequisites. Python API parity is deferred by the user.

The [focused upgrade report](2026-12-07/observables/upgrade/report.md)
compares the retained-receiver version with this integration. It separates native
evaluation from receiving, snapshot conversion, JSON encoding and application reads.
The remaining concrete API requests are the P1/P2 items at the end of this document.

## Original problem and intended workflow

GammaBoard retains raw observable statistics, including second moments, in child results. Its current campaign cache instead stores derived bin estimates and errors in a reduction tree: one contribution per child, plus intermediate aggregates. The conversion discards raw covariance and rebinning information. On initial population, a bulk JSONB array of large child contributions exceeded PostgreSQL's approximately 256 MiB array-element limit. This is a GammaBoard storage/batching limitation, not an observable-crate limit.

The proposed replacement keeps one persistent aggregate of inactive-child estimates. To produce a campaign result, copy that baseline into a working aggregate and sequentially add current active-child estimates. Active contributions must not accumulate repeatedly into the persistent baseline.

When inactive contributions change, either rebuild the baseline sequentially or remove the exact old contribution and add its replacement. Retain small source-revision, coefficient, membership, and compatibility metadata. Old contributions can be reconstructed from referenced immutable child snapshots; the parent need not store a full copy of every child histogram.

Relevant GammaBoard code:

- `src/stores/campaign_resources/mod.rs`: current reduction tree and bulk JSONB writes.
- `src/stores/campaign_resources/results.rs`: child contributions and campaign aggregation.
- `src/services/results.rs`: independent-estimate conversion and discarded statistical fields.

## 1. Mutable independent-estimate accumulator

**Priority: high.** This is the primary campaign requirement. An ordinary raw-sample accumulator is not sufficient: children represent independent estimates that are summed, not samples that should be pooled.

For child estimate vector `mu_i`, covariance of that estimate `C_i`, and campaign coefficient `c_i`, accumulate:

```text
campaign mean       = sum_i c_i * mu_i
campaign covariance = sum_i c_i^2 * C_i
```

For independent bin errors, the diagonal is `sum_i c_i^2 * SE_i^2`. Children can have different sample counts. Do not assign a fictitious pooled sample count for computing campaign uncertainties.

Requested capabilities:

- Construct a reusable independent-estimate contribution from a child snapshot and coefficient, with the child's normalization already accounted for.
- Add and remove contributions without retaining every input contribution inside the aggregate.
- Retain additive means, variances, and supported cross-bin covariance/rebinning statistics rather than only displayed error bars.
- Produce estimates and serialize/restore the aggregate without reconstructing all child snapshots.
- Preserve observable identity by name, not display title; check relevant bin-layout and statistical compatibility.
- Support partial coverage: missing child observables are not measured zeros. Keep enough contributor/availability counts to recover correct status after removal.
- Preserve unknown uncertainty/covariance as unknown. Removing the last contribution with unavailable statistics should allow the aggregate's status to recover when the remaining inputs permit it.
- Allow GammaBoard to keep provenance and per-child source references outside the numerical aggregate.

Illustrative API only:

```rust
let contribution = snapshot.independent_contribution(coefficient)?;
campaign.add_contribution(&contribution)?;

campaign.remove_contribution(&old_contribution)?;
campaign.add_contribution(&new_contribution)?;
let estimates = campaign.estimates()?;
```

An atomic `replace_contribution(old, new)` or prepared remove/add operation would avoid partially updated state when replacement validation fails. The existing `sum_independent_estimates` is a useful semantic starting point, but its presentation output is not this mutable accumulator. It currently requires equal observable-name sets and compatible layouts, keeps each population's sample count, and returns means/errors without a reusable cross-bin covariance aggregate. Partial coverage and reversible availability status need an explicit contract.

## 2. Removal of raw observable deltas

**Priority: medium; not a prerequisite for the campaign design.** A separate useful capability is the inverse of applying an `ObservableBatchDelta` to a raw accumulator. This is distinct from removing a campaign's independent estimate. No measured speedup is claimed for this proposed operation.

Removal must subtract all recorded additive state consistently:

- Sample count, including attempts with empty fills.
- Per-bin weight sums and squared-weight sums.
- Recorded cross-product and dyadic moments, including flow/integral statistics.
- Entry, mitigation, and other additive diagnostic counters.

Negative weight scaling is not removal: multiplying weights by `-1` leaves their squared weights positive. Removal subtracts the original squared-weight sums as well as the first moments.

Requirements:

- Validate definition compatibility and count underflow before mutation; failure must leave the receiver unchanged.
- Account for pending/internal buffered contributions so removal has consistent semantics before and after flushing.
- Specify numerical tolerance for residual negative moments/variances caused by floating-point cancellation. Do not silently clamp materially invalid state.
- Preserve covariance recording policy and unknown-statistics status.
- Document that the caller must provide a contribution previously included exactly once. Aggregate moments alone cannot prove contribution membership; deduplication and ownership remain the caller's responsibility.

## 3. Ownership and update contracts

GammaBoard responsibilities:

- Retain or pin the exact child snapshot/revision represented in the inactive aggregate until its contribution can be removed.
- Remove old contributions before deleting their source, or rebuild the aggregate if the old source is unavailable.
- Handle active/inactive transitions, coefficient changes, child addition/removal, and observable-definition changes consistently.
- Ensure retries cannot apply a contribution twice and publish baseline/source-reference changes atomically.
- Keep the inactive baseline separate from the temporary complete campaign result.

Crate responsibilities:

- Provide checked numerical operations and explicit compatibility/status semantics.
- Avoid mandatory per-child histogram retention in the aggregate.
- Preserve all supported statistical information through serialization and contribution replacement.

## Acceptance cases

- Incremental independent-estimate addition matches a fresh batch sum, including unequal child sample counts and signed/zero coefficients.
- Remove then replace matches a fresh sum of the remaining/new children within a documented floating-point tolerance.
- Covariance-aware rebinned uncertainties survive aggregation and removal where the input recording policy supports them.
- Missing observables, unavailable errors, empty inputs, and removal of the last contributor produce correct coverage/status.
- Incompatible definitions, underflow, and invalid replacement fail without partial mutation.
- Serialize/restore followed by removal gives the same result as uninterrupted operation.
- Raw-delta add/remove restores counts and moments, including cross/dyadic moments and buffered state.
- Aggregate histogram storage stays proportional to the combined observable layout and recorded covariance, rather than the number of children times that layout. Small provenance metadata may scale with child count.

## Verified API coverage and integration

GammaBoard now retains one receiver for pooled results and each stratum, merges worker deltas through `prepare_merge_delta(...).commit()`, and constructs snapshots at publication/checkpoint boundaries. Loading a saved snapshot restores the receiver once. The normal worker path no longer restores and recreates a dense snapshot on every merge. An already accumulated-state compatibility path still uses snapshot merging.

The pinned crate already provides:

- Definition-bound sparse samples/deltas, versioned binary transport, public delta validation, adaptive sparse/dense pending storage, and transactional prepared delta merges. These are **used**, not missing features.
- Same-draw combination before moments are accumulated. Independent draws must instead be merged as independent batches; neither operation is a campaign sum of normalized estimates.
- Snapshot/restore, rescaling, per-histogram owned snapshots, statistical status, rebinning descriptors and explicit covariance policies. Covariance is not enabled automatically.
- `sum_independent_estimates`, with the limitations described above.
- Worker pending sample/moment counts and static `estimate_memory`. That estimate excludes pending buffers, unused capacity and allocator overhead. Receiver histogram `sample_count` excludes buffered additions; its total-count helper is private.

Native vector-only evaluation already skips GammaBoard observable construction/output. Modern process requests select outputs before transmission; legacy adapters can only discard some output after receipt. This is not a new crate requirement. Upstream event processing may still be necessary for evaluation; see the [verified suppression and transport evidence][audit].

## Measured costs and attribution

Three paired repetitions unless stated otherwise. Main and migration use the same input samples. Synthetic controls use batch size 1,024; timings are medians. These measurements identify boundaries, not a complete allocation/CPU profile.

| Boundary | Main → migration | Interpretation |
|---|---:|---|
| Large sparse receiver merge, 64 × 1,024 bins | 2.248 → 0.958 ms | Prepared deltas exclude producer construction. This boundary includes GammaBoard's receiver wrapper and crate checks/merge. |
| Dense receiver merge, 16 × 256 bins | 0.084 → 0.084 ms | Dense receiving is near parity with main; it does not explain the worker slowdown. |
| Large sparse full synthetic evaluator | 1,742 → 44.2 ms | Large benefit, including producer, conversion and host reduction. Not a crate-only timing. |
| Dense full synthetic evaluator | 82.2 → 496 ms | Regression includes GammaBoard's binary Serde construction workaround and single-sample `combine_same_draw` validation. Do not label the full difference a crate accumulation regression. |
| Dense producer alone | 46.2 → 182 ms | Confirms substantial cost before host accumulation; still includes sample construction. Independently timed, so not an exact subtraction from the preceding row. |
| Large snapshot → JSON value | 69.8 → 80.2 ms | Includes crate snapshot materialization **and GammaBoard conversion**. |
| Encode that JSON value | 26.9 → 29.5 ms | GammaBoard/Serde presentation cost; payload is 11.39 → 11.62 MB. Not the crate's binary codec. |

Against the *preceding migration* (`2dcdaab67`), rather than main, the [receiver screen][receiver] measured median paired improvements of **9.13×** for large sparse and **4.50×** for dense merges. Both the dependency and receiver lifecycle changed: this does not isolate an upstream-only gain.

The [new-only covariance control][report] provides a more direct crate measurement: for 1,024 bins and 65,536 prepared draws, a full-covariance snapshot took **6.62 ms** and serialized to **13.83 MB**, versus **0.091 ms / 155 kB** without covariance. Full covariance also took **4.41 ms** to rebin, versus **0.441 ms** for dyadic recording in this fixture. These layouts hold different information; the size difference is not evidence of waste by itself. Exact rebinned moments were checked where supported, and unsupported exact rebinning was rejected.

Remaining crate-internal work visible in source includes converting each prepared sample to a temporary delta before accumulation, definition recompilation on deserialization, and owned snapshot materialization. **Their individual shares have not been isolated.** Request focused measurements before choosing a new internal representation.

## Additional capabilities, priority and acceptance

This consolidates the earlier [retained-receiver followup](hepkit-observables-followup.md); it is the primary requirements list.

| Priority | Missing capability / proposed change | Focused acceptance check |
|---|---|---|
| High | Typed constructor for definition-bound prepared bin contributions, plus allocation-free `ObservableSample::validate`. Public readers and Serde exist, but not this construction/validation interface. | Replace GammaBoard's synthetic binary round trip; test invalid order/indices, nonfinite weights, wrong definition, counters and empty draws. Benchmark construction, validation and accumulation separately for sparse, high-occupancy, dense and repeated-weight inputs. |
| High | Borrowed snapshot/serialization views, including selected histograms. Owned individual snapshots already exist. | Complete recovery output matches owned snapshots, including pending additions and covariance; selected display output visits only requested histograms. Report allocations, peak memory and latency. Mark partial views as unsuitable for recovery. |
| Medium | Prepared accumulator/snapshot-to-accumulator merge for compatible **raw draws**. | Failure in a later histogram leaves all earlier histograms unchanged; compare counts/moments against delta merging. Avoid a snapshot copy on the successful path. This does not replace the independent-estimate API. |
| Medium | Reusable definition-bound validated deltas. | Validate structure once, retain receiver-specific overflow checks, and reject use with another definition. Measure actual savings before introducing additional public types. |
| Medium | Checked scaled-delta merge. | Scale first moments by `c`, second/cross moments by `c²`, and preserve draw/entry counts; test signed/zero factors and failure atomicity. This is weighting, **not removal**. Compare stratum restore/publication costs with today's rescaled snapshots. |
| Medium | Decode statistical snapshots using a supplied validated/shared definition, or a read-only statistical layout independent of worker compilation. | Reject incompatible definitions; reproduce current snapshots and recovery results. Separately time definition compilation and statistics decoding. Cloning an existing definition already shares its compiled program. |
| Medium | Writer-based versioned binary encoding / reusable output buffers. | Byte-compatible round trips, truncated/error handling and bounded allocations; measure encode-plus-compression rather than encoding alone. Optional storage metrics should include pending/capacity costs missing from the static estimate. |
| Low | Public receiver totals including pending counts/moments. | Agree with a full snapshot before/after flush and restore, without flushing or allocating a snapshot merely to inspect counts. Worker pending counts already exist. |
| Low | Compact canonical definition serialization. | Encode/decode/encode remains stable for resolved defaults and keeps the same definition identity; do not change physics or compatibility to obtain stable bytes. |

Maintain a small upstream benchmark suite with empty attempts, signed weights, varying/repeated weights, low/high occupancy, large layouts and each covariance mode. Report producer construction, accumulation, delta validation/merge, snapshot and codec costs separately. GammaBoard's end-to-end measurements cannot supply that attribution alone.

## GammaBoard work, not crate requirements

- Stop using single-input `combine_same_draw` merely for validation where the existing accumulation operation already validates accepted samples. Separate pre-mask/reuse validation would still benefit from the requested API.
- Consolidate live-state cloning and separate current/persistent JSON serialization at publication; resolve the source before fetching redundant large payloads; split scalar and observable reads.
- Bound/chunk reduction-node SQL writes. The 50-child failure is GammaBoard's `jsonb_to_recordset` bulk-array construction, not a crate histogram or merge limit.
- Add source revisions, response reuse and selected-observable fetching where justified. Browser rendering and network policy remain application concerns.
- Retain exact old child contributions, fence retries, handle membership/recovery and publish atomically. No numerical API can infer whether a caller already applied a contribution.

## Open decisions

1. What covariance/statistical layouts can an independent-estimate aggregate preserve across partially compatible children, and when must it report unavailable exact rebinning?
2. What are the zero-coefficient and missing-contributor availability rules? Keep absence distinct from a measured zero and specify how removal recovers status.
3. What tolerance and rebuild policy bounds cancellation after many add/remove cycles? A fresh sequential rebuild must remain a correctness fallback.
4. Can snapshot views expose pending state without mutating/flushing the receiver, and can read-only decoding avoid worker compilation?
5. Which dense costs remain after removing GammaBoard's construction/validation intermediates? No pure-crate attribution is claimed yet.

[report]: 2026-12-07/observables/retained/report.md
[receiver]: 2026-12-07/observables/retained/receiver-screen/report.md
[audit]: campaign-observable-pipeline-and-cache-audit.md#training-tasks-suppress-unused-observables-at-the-evaluator


## Upgrade integration findings (e12e44ee)

The [upgrade comparison](2026-12-07/observables/upgrade/report.md)
records three paired native repetitions against the retained-receiver version.
Large sparse evaluation improves **41.6 → 25.4 ms** and dense evaluation
**465 → 170 ms**, after replacing the construction/validation intermediates.
NLO GL02 evaluation is approximately unchanged. Receiving is also approximately
unchanged (large sparse **0.725 → 0.704 ms**), and queue payload bytes are identical.
Thus these measurements support the typed-construction integration; they do not
establish a new receiving or transport speedup. Dense evaluation is still above
the historical main measurement; those are different runs, not a fresh three-arm
comparison.

Large snapshot materialization remains **67.8 ms**, followed by **27.3 ms** of
GammaBoard/Serde JSON encoding. This helper explicitly measures an owned snapshot;
it does not isolate production borrowed-view publication savings. Likewise the
large campaign cold-load cost includes source retrieval, conversion, reduction and
SQL writes; it is not attributed entirely to the crate. The paired HTTP results
primarily establish GammaBoard request/reuse improvements.

Two remaining concrete integration points are worth carrying forward:

- **P1 — direct snapshot merge and equivalent bin edges.** Verified with the current
  Python observable evaluator and the new GammaBoard regression
  `dense_process_grids_merge_despite_equivalent_edge_rounding` in
  `src/evaluation/accumulator/gammaloop.rs`. `prepare_merge_snapshot` checks continuous
  edges against `(span * i) / bins`; a producer using `i * (span / bins)` can differ
  by an ULP and be rejected despite identical declared regular grids. This caused
  an actual multi-batch training task to fail after its initial 16 samples.
  GammaBoard currently consumes incoming dense snapshots into native accumulators
  and uses `prepare_merge_accumulator`. Sparse merges remain unchanged. Acceptance:
  direct checked imports accept both operation orders for the same regular grid,
  retain all moments/covariance, and still reject genuinely different geometry.
  This is a correctness/coverage finding, not a measured crate latency claim.
- **P2 — inexpensive range roundoff queries.** Means and covariance expose arithmetic
  bounds; `integral` returns mean/error without their bounds. GammaBoard guards bin
  means/marginal variances and periodically rebuilds after update churn. A checked
  query returning `EstimateValue` for a recorded range variance or flow-inclusive
  variance would allow guarding those statistics without constructing a rebinned
  histogram. Acceptance: bounds/availability survive add/remove/restore and remain
  distinct from Monte Carlo uncertainty.
