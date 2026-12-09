# FeynKit observable protocol 3 in GammaBoard

GammaBoard now pins `b683c1f9a98cee316c950450b2bd07cef3401e20`. It carries centered bin, flow and covariance moments from worker draws through retained receivers, checkpoints, and independent campaign estimates. The two-draw regression `[1e8, 1e8 + 1]` gives a standard error of **0.5** after restore and in HwU export. One draw supplies a mean with an unavailable error.

The bundled gg → HHH recipe imports the fixed pentagon DOT used by GammaLoop's own regression. It preserves the helicity/color projector and loop routing across generator renumbering. Both the bundled recipe and an isolated explicit-card generation produced format-27 states. External evaluators must advertise the v3 contract and encoding. Use matching workers and a fresh instance for this cutover. [Format matrix](../compatibility.md)

## Retained benchmark cases

Each row uses three release-process launches pinned to logical CPU 60. Each launch evaluates five batches of 1,024 fixed six-dimensional draws and encodes, decodes and merges five times. Times are medians in milliseconds. The sparse `large` case fills one of 1,024 bins in each of 64 histograms per draw. `dense` fills all 256 bins of 16 histograms with varying weights. Both use the synthetic unit evaluator and require no generated physics state. The baseline is the frozen protocol-1 benchmark executable built against `e12e44ee`, the upstream revision used for the December 7 results. Consequently these comparisons cover both the crate and intervening GammaBoard changes. [Trial data, revisions and executable hashes](2026-12-08/observable-protocol-3.json)

| Case | Protocol | Evaluate + reduce | Encode | Decode | Receiver merge | Snapshot | JSON encode | Queue payload, B |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| large | 1 | 27.91 | 4.69 | 2.88 | 0.78 | 73.04 | 32.19 | 309,306 |
| large | 3 | 81.48 | 12.29 | 11.76 | 8.81 | 127.84 | 58.40 | 1,192,507 |
| dense | 1 | 176.72 | 0.73 | 0.45 | 0.07 | 4.85 | 2.11 | 67,788 |
| dense | 3 | 960.07 | 1.38 | 1.28 | 0.86 | 8.41 | 4.76 | 124,785 |

The `large` v3 process worker returned 1,214,152 binary bytes per warmed batch. Median round-trip time was 7.30 ms.

The `dense` v3 process worker returned 46,513,152 binary bytes per warmed batch. Median round-trip time was 247.14 ms.

Process round-trip time includes computation, encoding, local pipes and reading the response. The queue measurements separately time PostgreSQL payload compression and decoding. The extra centered moments increase the cost of both occupancies, with the largest relative payload growth in the sparse case. These two occupancy points do not establish a general sparse/dense crossover.

## Publication and selected-histogram reads

One isolated release service served a standalone task and a two-child campaign with one active child. The campaign coefficients were −0.5 and +1. Each child initially published 1,024 samples. The changed request followed publication of the merged result for the active child. Cold/warm HTTP timings are individual local observations and include formatting, serialization and transfer. Publication timing comes from the helper calling `PgStore::publish_aggregation`. The payload size is the complete HTTP JSON body for a single selected observable, including its catalogue.

| Case | Initial publication median, ms | View | Cold, ms | Unchanged, ms | Changed, ms | Cold bytes | Unchanged bytes |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| large | 687.15 | regular | 58.6 | 5.1 | 38.2 | 245,666 | 347 |
| large | 687.15 | campaign | 12239.6 | 1.8 | 5307.0 | 272,794 | 347 |
| dense | 46.97 | regular | 83.3 | 4.8 | 25.2 | 69,589 | 347 |
| dense | 46.97 | campaign | 829.5 | 4.4 | 371.0 | 74,598 | 347 |

The large campaign took roughly 12 seconds on the cold request and 5 seconds after its active child changed. Unchanged requests returned 347-byte responses. The timings cover selected results on this machine. They do not measure a full integration campaign or remote network performance.

On a cold read the reducer visits both children once to discover compatible layouts and again to populate the inactive baseline and add active contributions. It normalizes the full set of histograms, combines their recorded uncertainties with the child coefficients, and publishes the complete parent result. For `large`, that is 65,536 in-range bins per child. Only then does it return the catalogue and the selected 1,024-bin histogram (272,794 response bytes). The request excludes worker evaluation, child publication and browser rendering. The timing is end to end and does not apportion time among database reads, conversion, reduction and parent publication.

The [December 7 readout comparison](2026-12-07/observables/upgrade/report.md) measured a median initial Observables HTTP time of 26.22 s for the same large layout with 10 children and four active, and 141.30 s with 50 children and four active. For the NLO GL02 fixture with 10 children and four active it measured 0.759 s. Those were three-trial medians with a 128-sample first publication and a controller tick before the HTTP requests. The protocol-3 2/1 figure is one observation with 1,024 samples per child. The earlier suite has no matched 2/1 trial, so these times establish the scale of cold reduction but cannot quantify a protocol-version regression.

Generate the synthetic inputs with the `Random(1729)` loop and `large`/`dense` configurations in `benchmarks/hepkit/extras.py`. Run each arm's `hepkit_pipeline --batch 1024 --calls 5 --full --fixture draws.json --config CASE.json --output TRIAL.json` three times on the same CPU. `queue_bytes` excludes the separately registered definition. The publication test uses `--database ... --publish` on each matching arm's own scientific output. Send `POST /api/runs/{run}/tasks/{task}/output` with `section=observables`, then repeat with the returned revision before and after the next publication.

## Verification and cutover

The Rust integration test `native_and_process_publications_restore_the_same_observables` sends the same points through each evaluator, submits the compressed results to PostgreSQL, publishes a retained receiver, opens a new store and compares both restored bundles. The dense Python producer and the sparse GammaLoop process API have separate integration tests. The Python codec also round-trips a one-draw fixture generated with the pinned FeynKit implementation.

The browser preserves explicit unavailable estimates and errors. Exact rebinning uses FeynKit's recorded coverage. Missing covariance enables the labelled approximation. Invalid input, expired source references, or arithmetic that requires finer data produce an error. During campaign replacement, a conditioning failure discards the derived baseline and rebuilds it from the exact child publications. Raw draws that have already been discarded cannot be reconstructed from a normalized publication.

For dense unbound producers, FeynKit's public consuming merge supplies a checked, cleared donor with the original recording policy. GammaBoard restores validated continuous bin edges after conversion to avoid changing an externally rounded edge. A public layout-preserving empty-receiver and empty-draw operation would simplify this path. The bound worker path constructs counted empty contributions directly from its definition. FeynKit requires event-group processing for legacy misbinning mitigation. Producers using that estimator should supply the bound definition when their draws can be masked.
