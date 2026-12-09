# Observable upgrade and result requests

For the subsequent protocol-3 cutover and measured costs, see [protocol-3 results](observables-protocol-3-results.md).

This implementation follows the [crate requirements](observables-crate-requirements.md)
and [pipeline audit](campaign-observable-pipeline-and-cache-audit.md). Those documents
record the previous implementation and measurements. This file describes the new code.
All GammaLoop/FeynKit dependencies now use the published squash
`e2cd9a8356c0b25d91fd899d3932fbbca446800e`. It includes upstream internal integration
changes and requires regenerated GammaLoop states (format 26). GammaBoard's
evaluation calls are unchanged. The measurements below used `e12e44ee`; the newer
pin receives a release build check only, not another performance comparison.

The observable-format transition was developed against fresh instances. Its initial
schema replaced the old migration chain, without a converter or reader for the
retired batch-result JSON column. This project-specific choice does not restrict
database migrations for later changes.

## From evaluator to publication

1. Native workers create sparse observable samples through `ObservableSample::new`.
   Accepted samples are checked by accumulation; masked samples are checked before
   replacing their contribution with an empty draw. Same-draw event contributions
   are combined before second moments. Outer sampling weights are applied once.
2. The queue codec writes versioned delta frames into reusable buffers. Definitions
   remain shared through the schema cache. Queue results use compressed binary
   `bytea` exclusively. Decoders reject unsupported versions and trailing data.
   This does not remove the existing clone of the non-wire worker result.
3. Aggregators retain receiving accumulators and use prepared checked merges.
   Importing another receiver uses its prepared merge API. Dense incoming snapshots
   are consumed into a native accumulator before that check: the current direct
   snapshot preflight rejects equivalent regular-bin edges rounded differently
   (for example `3 * 0.05` versus `3 / 20`). Sparse merges do not take this path.
   No snapshot is reconstructed for every sparse batch merge.
4. A publication serializes the retained receiver through a borrowed statistics
   view. Source definitions are stored separately. The resulting immutable
   generation owns its data before asynchronous database operations begin; a
   borrowed view is not treated as an immutable generation.
5. Current state and the default saved output share one publication. Scalar plot
   and diagnostic projections travel in the small reference. Histogram rows are
   separate, written in bounded batches of at most 64 rows/about 8 MiB, with each
   histogram its own bound JSONB value. Full-vector raster data is not copied into
   these projections; its consumers resolve the original publication.
6. Checkpoints restore complete statistics against a shared definition. Missing
   histograms, wrong definition identities and unsupported versions are rejected.
   Definition restoration uses a bounded cache. Stratum checkpoints store the
   full-weight receivers directly, avoiding an extra publication/recovery scale
   round trip. Conditional scaling remains a read-only operation.

Borrowed serialization removes intermediate owned histogram snapshots. It still
allocates the final JSON value required by the storage boundary. Prepared scaled
merges across pooled and stratum receivers are not provided by the crate, so the
atomic full-weight receiver arrangement is retained.

The native values-only path already suppresses observable construction/output at
GammaBoard's boundary. This upgrade does not claim to suppress upstream event
processing, and does not re-investigate the separately tracked evaluation mismatch.

Implementation: [queue codec](../../src/evaluation/accumulator_payload.rs),
[receiver](../../src/evaluation/accumulator/gammaloop.rs),
[strata](../../src/evaluation/accumulator/stratified.rs),
[checkpoint views](../../src/evaluation/observable_checkpoint.rs),
[publication storage](../../src/stores/publications.rs),
[aggregation transactions](../../src/stores/pg_store.rs).

## Campaign observables

The controller maintains scheduling and small scalar results without reducing
histograms. Selecting Observables requests its own derived resource.

The parent owns one logical inactive-child baseline, represented by one numerical
accumulator per observable, plus small source/coefficient/membership metadata.
It stores no full histogram copy per child and no histogram reduction tree.
Per-observable accumulators are necessary because a missing observable should
produce a labelled partial sum of available children, rather than making all
available bins unknown or treating the missing child as measured zero.

A cold build discovers compatible schemas and constructs the baseline sequentially.
The normal path removes exact old contributions for changed inactive membership,
then adds their replacements. It clones the baseline once and loads active child
publications sequentially into that temporary complete aggregate. A first build or
layout change still visits all contributing children; provenance remains O(children).
A changed active child normally does not require reading inactive histograms.

Children contribute independent **normalized estimates**. Each child uses its own
sample count; campaign coefficients multiply means and their squares multiply
covariances. Stratified children contribute their primary conditional estimator.
Names identify observables, so duplicate titles remain independent. Incompatible
same-name definitions omit that observable with an explanation. Failed children
retain their latest valid publishing result. Coverage distinguishes absent children
from measured zeros and reports partial results as soon as one child contributes.

Source references, coefficients and the baseline conversion version are retained
for exact removal. A deleted source invalidates the baseline before deletion.
Missing old data, changed layouts or arithmetic precision loss trigger a sequential
rebuild. Compensated-arithmetic bounds are separate from Monte Carlo errors; the
current guard checks bin means and marginal variances and also resets after 256
inactive updates. At most one rebuild is attempted per request. A fresh aggregate
can itself have nonzero arithmetic bounds, which are exposed in the bin payload.
The crate does not yet expose roundoff bounds for every recorded range statistic;
that limitation should not be described as full precision certification.

A per-resource application lock is acquired before the repeatable-read snapshot;
a database advisory lock also fences other server processes. Numbers, source pins,
coverage and the completed-publication pointer commit together. Serialization and
deadlock failures retry a bounded number of times. Source changes during formatting
prevent that response from being cached under an obsolete validator.

The completed aggregate is a rebuildable display publication. It retains the exact
small child-source list for optional child exports. Only the latest complete
observable publication is retained. Scientific task results retain latest and
checkpoint references, plus a child-owned source pinned by the inactive baseline;
identical payloads share storage. Replacing a reference collects unneeded full
publications in the same transaction. Compact plot history is stored separately.
A stale export/rebin reference, including an active child source that has since
been replaced, gives an explicit refresh error. See the
[result lifetime contract](../dashboard-resources.md#result-publication-lifetime).

Maxima/top-k diagnostics still use candidate/tree reduction. Histogram subtraction
is not applied to extrema. Task performance lifetime/window/history summaries keep
their existing durability and checkpoint-recovery semantics.

Implementation: [campaign observables](../../src/stores/campaign_resources/observables.rs),
[normalized estimates](../../src/evaluation/observable_estimates.rs),
[source selection](../../src/stores/campaign_resources/source.rs),
[initial schema](../../migrations/202612060001_initial_schema.sql).

## Dashboard request lifecycle

| Boundary | New behavior |
| --- | --- |
| Task section selection | Fetch immediately; show the browser's cached result while revalidating. |
| Source validation | Read small source/status revisions before decoding scientific payloads. Control/progress changes do not invalidate histogram statistics. |
| Unchanged result | Return `not_modified`; retain panel objects, disclosures and selection in the browser. |
| Changed regular Observables | Fetch a small catalog plus the selected histogram, including its relevant stratum statistics. |
| Changed campaign Observables | Update/reuse the numerical reduction, then fetch the catalog and selected histogram. |
| Different observable | Request that selection immediately; keep catalog search choices stable across count refreshes. |
| Rebin | Send an exact publication reference; backend uses raw covariance or `IndependentHistogram::rebin_at`. |
| Export | Fetch the full immutable publication explicitly; optional child exports use its captured source list. PDF rendering waits for recorded-covariance rebinning. |
| Repeat formatted request | Reuse bounded serialized response bytes. Task caches retain one current response per task/section, reject entries above 32 MiB, and expire after 30 minutes. |
| Restart | Stable version/source validators and database-backed reductions/response caches remain reusable. |
| Terminal scientific data | Server refresh hint stops scheduled polling; reopening, relevant edits or recovery revalidate it. |

Pure task-output POSTs deduplicate by complete request identity. Actions never
participate in that deduplication. Browser cache size estimation no longer serializes
whole histogram payloads merely to account for their size. Error/abort fencing and
stale display remain in place. Control settings and compatibility previews stay
fresh rather than becoming authoritative cached mutations.

Portable result exports resolve campaign observables on demand. Imports store them
through the same publication writer; archived campaigns display their saved aggregate
without requiring the original child runs.

Raw statistics and independent estimates have distinct representations. Selected
views are explicitly incomplete and never accepted as recovery state. Campaign
errors and rebinning never normalize by the sum of children's diagnostic sample
counts or invent raw second moments. HwU keeps names as well as titles and refuses
unknown errors rather than writing zero uncertainties.

Implementation: [task validators/cache](../../src/server/resources/task.rs),
[selected observables](../../src/server/resources/observables.rs),
[rebinning](../../src/server/histogram_analysis.rs),
[exports](../../src/server/histogram_export.rs),
[panel hook](../../dashboard/src/hooks/usePanelSource.js),
[request deduplication](../../dashboard/src/services/api.js).

## Validation and measurements

The focused comparison driver is [upgrade.py](../../benchmarks/hepkit/upgrade.py).
It uses copied release binaries and independent private databases, with frozen NLO
GL02 scientific outputs and a 64 × 1024-bin synthetic fixture. It covers regular
views and campaigns with 10/50 total and 0/4 active children: initial, unchanged,
changed, active-to-inactive transition and restart. Unchanged/restart current-arm
requests send validators, matching the new browser behavior; previous-arm requests
use its existing API. Controller work and HTTP requests are recorded separately.

Evaluator/codec/merge/publication microbenchmarks replay identical frozen inputs
for NLO GL02, large sparse and dense synthetic outputs. Timings are local; no remote
network or browser-rendering speedup is inferred from them. Reduced HTTP payload
bytes and fewer child reads are relevant to remote deployment, but latency under
real network contention remains unmeasured.

The [focused report](2026-12-07/observables/upgrade/report.md)
contains the paired results, cold-load failures and reproduction material. Native
evaluation improved 1.64× for the large sparse control and 2.74× for the dense
control; NLO GL02 evaluation was approximately unchanged. Receiving was already
persistent in the preceding version and changed little. These are end-to-end
native evaluator measurements, not isolated crate-kernel timings.

The request changes substantially reduce unchanged work and interactive response
size. The 64 × 1024-bin regular response falls from 10.9 MB to 210 kB; its unchanged
response is only a small validator result. The final large 10/4 campaign median
falls from 530 to 7.22 ms unchanged, and 22.0 to 8.99 s for changed controller plus
Result/Observables work. Four-active-child refresh costs remain similar with 10
versus 50 total children (8.99 versus 7.47 s). Cold construction still visits every
child and remains expensive: one 50-child synthetic trial exceeded the harness's
180-second limit. The failed attempt is retained alongside its longer-timeout
repetition. The earlier implementation instead fails to publish this fixture
because of its combined JSONB-array size. These are different limitations.

Local CI-equivalent validation passed:

- Workspace tests; final library pass: 510 library tests and 12 CLI tests.
- PostgreSQL store (72), cluster (6), dashboard/read-model regressions (6), followed
  by the three observable resource regressions after the final empty-catalog fix.
- Full backend workflows (44), seeded checkpoint recovery and process protocol
  correctness (4). This includes dense Python histogram merging and archived
  campaign export/import without the original children.
- All-feature Clippy; minimal and Symbolica builds, Clippy, workspace tests,
  process checks and synthetic evaluator parity; full release build.
- Dashboard: 414 tests, lint, production build and zero audit vulnerabilities.
- Python/Slurm: 161 tests; wrapper (11), benchmark contracts (78), FastSecDec (4),
  CLI documentation and template parsing checks.

Logs are retained in the experiment's `validation/` folder. The final display
correction preserves an empty Observables panel when all names are incompatible,
so its explanation stays visible. It has a separate database regression and
`post-benchmark.patch`; frozen compatible-fixture binaries were not replaced.
No Python process-sampler performance tests were rerun.
