# Retained observable receivers and upstream requests

Implementation follow-up: [observable upgrade and request pipeline](observables-upgrade.md).
The findings and proposals below describe the frozen pre-upgrade comparison unless
explicitly dated otherwise; the follow-up records implemented changes and new checks.

The follow-up pins GammaLoop/FeynKit to `9e4021da0e00b435b9158424297514adad891a9a`.
The preceding measurements used `2dcdaab67`; their files remain in
`artifacts/benchmarks/hepkit-pipeline-20261206/`.

## GammaBoard changes

Previously, merging a worker delta restored a receiver from a dense snapshot,
merged the delta, and reconstructed the snapshot. The next batch repeated that
work. Pooled and per-stratum receivers now retain their histogram allocations.
They use upstream's `prepare_merge_delta` to check additions before committing,
while GammaBoard stages the smaller estimate/stratum moments. Invalid results
must not partially update the scientific result.

Snapshots are made for publication, export and checkpoints. Loading an existing
snapshot restores the receiver once. Stratum receivers retain full-weight
moments; frozen allocation factors are applied to the published conditional
histograms, and reversed once when restoring those snapshots. Worker transport
continues to carry sparse deltas. Validation uses `ObservableBatchDelta::validate`
instead of constructing a temporary worker and merging into it.

Merging an already accumulated snapshot is still a separate compatibility path.
It retains the transactional snapshot merge because upstream's efficient prepared
merge currently accepts deltas. The normal worker-result path does not use it.

Publication still clones the live state for asynchronous I/O and serializes the
current-state and persistent-output forms separately. Consolidating those two
serializations is a remaining GammaBoard improvement; it should not be attributed
to the observables crate. This rerun leaves that publication workflow unchanged.

## Consolidated findings and requests

The maintained handoff is now [observables-crate-requirements.md](observables-crate-requirements.md).
It separates existing APIs from requested capabilities, includes measured boundaries,
and assigns priorities and acceptance checks. The
[campaign pipeline/cache audit](campaign-observable-pipeline-and-cache-audit.md)
contains the application-side proposals, HTTP/publication measurements and remote
transport limitations. Those proposals have not been implemented in this pass.

The [suite report](2026-12-07/observables/retained/report.md)
compares main with the updated migration; the
[receiver screen](2026-12-07/observables/retained/receiver-screen/report.md)
compares the preceding migration with the new dependency plus retained receivers.
These baselines must not be conflated. Dense synthetic worker timings include
GammaBoard's binary sample-construction workaround and single-sample combination;
they do not isolate a crate accumulation regression. Publication serialization and
the campaign JSONB bulk-write failure also remain GammaBoard costs.

## Comparison scope

The evaluator, synthetic, full-task, database and readout stages use the
same fixtures and sample budgets. NLO remains **GL02 only**, with its four channels.
The experiment records dependency revision, application patch and executable hashes
separately from the previous build. Original numerical tolerances and validation
statuses remain unchanged.
