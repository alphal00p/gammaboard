<!-- Historical report; revisions and timings are unchanged. Detailed raw files are archived locally. -->
# Observable upgrade: focused comparison

**Complete.**

Previous: the frozen retained-receiver implementation with GammaLoop `9e4021da`. Current: GammaLoop `e12e44ee` plus the publication/cache redesign. Both are release builds; binary hashes and the working-tree patch are in [manifest.json](manifest.json) and [source.patch](source.patch.gz).

The main measured changes:

- Native evaluation: **1.64× faster** for large sparse and **2.74× faster** for dense synthetic output; NLO GL02 is approximately unchanged. Receiver merges and queue byte counts change little.
- Unchanged large-campaign Observables: **530 → 7.22 ms**. Regular interactive response size falls from **10.9 MB to 210 kB** by fetching the catalog and selected histogram.
- Refreshing four active children has similar cost at 10 and 50 total children; the table below includes controller work and both dashboard requests.
- Cold construction remains expensive. The current 50-child fixture completes where the previous writer hits its JSONB-array limit, but one current attempt exceeded 180 seconds. The first HTTP wait includes on-demand generation and can be longer than before.

All 12 fresh readout trials completed, with the setup failure and cold-timeout attempt retained separately. Reproduction details and local correctness logs are in [REPRODUCE.md](REPRODUCE.md) and `validation/`.

## Native evaluator and receiver

Three paired fresh processes per case, 1,024 samples/batch and five timed evaluation calls per process. Table entries are medians of per-process medians. No Python process-sampler performance tests were rerun.

| Case | Evaluation, previous → current (ms) | Speedup | Receiver merge (ms) | Snapshot construction (ms) | JSON encoding (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| NLO GL02 | 1.65e+03 → 1.63e+03 | 1.01× | 0.0376 → 0.0367 | 2 → 1.98 | 0.834 → 0.837 |
| Sparse: 64 × 1,024 bins | 41.6 → 25.4 | 1.64× | 0.725 → 0.704 | 77.3 → 67.8 | 26.3 → 27.3 |
| Dense: 16 × 256 bins | 465 → 170 | 2.74× | 0.0595 → 0.0565 | 4.82 → 4.37 | 1.74 → 1.74 |

NLO evaluation is approximately unchanged within the observed spread. The synthetic cases benefit much more from removing sample construction/validation overhead. Sparse receiver merging was already retained in the previous implementation and changes little. Queue payload byte counts are unchanged in these cases; this is not a worker-transport compression gain. Large snapshot conversion/JSON encoding remains materially more expensive than a receiver merge.

## Result and Observables requests

All times below are milliseconds. Each cell uses only trials present for both arms. Unchanged requests have three repetitions per trial, first reduced to a per-trial median. Current unchanged/restart requests send the source validator; the previous service does not support it. Changed requests omit the validator in both arms.

Regular rows use one independently seeded regular run per trial (the 10/4 fixture); the other regular copies remain in the raw checks. Complete scientific data remains available through explicit exports; current interactive requests carry the catalog and one selected histogram.

| Fixture | Paired trials | Initial Observables | Changed Observables | Unchanged Observables | Restart Observables | Initial response bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| nlo-os | 3 | 30.3 → 14.4 | 26.2 → 12.8 | 25.3 → 2.7 | 21 → 4.72 | 306,127 → 25,899 |
| large | 3 | 1.05e+03 → 31 | 882 → 38.9 | 721 → 6.17 | 714 → 5.16 | 10,896,325 → 209,587 |

| Result tab | Initial HTTP | Changed HTTP | Unchanged HTTP |
| --- | ---: | ---: | ---: |
| nlo-os, regular (10/4) | 8.05 → 10.8 | 6.31 → 9.68 | 6.96 → 3.43 |
| nlo-os, campaign (10/4) | 14.8 → 14.8 | 14.1 → 10.8 | 14.8 → 3.73 |
| large, regular (10/4) | 15.9 → 13.8 | 9.48 → 12.9 | 10 → 5.59 |
| large, campaign (10/4) | 253 → 16.2 | 266 → 14.3 | 246 → 5.84 |

Fresh/changed NLO regular Result reads add a few milliseconds of validator/cache bookkeeping. The large regular case has greater timing variation. Unchanged reads improve. Campaign Result no longer loads histogram arrays, which matters especially for the large fixture.

For campaigns, cold and changed **work** includes controller time plus the corresponding Result and Observables requests. This matters: the previous controller precomputes histograms, whereas the current implementation builds them when Observables is requested. Comparing only the first HTTP request would hide that relocation of work.

| Fixture | Total / active | Cold work | Changed work | Unchanged Observables | First Observables HTTP | Paired trials |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| nlo-os | 10/0 | 827 → 872 | 70.6 → 34.4 | 18.7 → 5.21 | 27.3 → 785 | 3 |
| nlo-os | 10/4 | 783 → 812 | 512 → 306 | 17.4 → 3.02 | 23.4 → 759 | 3 |
| nlo-os | 50/0 | 3.18e+03 → 3.54e+03 | 83.3 → 44.8 | 22.8 → 4.23 | 22.3 → 3.46e+03 | 3 |
| nlo-os | 50/4 | 3.2e+03 → 3.58e+03 | 654 → 316 | 23.7 → 5.12 | 24 → 3.46e+03 | 3 |
| large | 10/0 | 3.09e+04 → 2.8e+04 | 1.63e+03 → 52.1 | 519 → 7.46 | 805 → 2.79e+04 | 3 |
| large | 10/4 | 3.04e+04 → 2.63e+04 | 2.2e+04 → 8.99e+03 | 530 → 7.22 | 544 → 2.62e+04 | 3 |
| large | 50/0 | — | — | — | previous capacity failure; current 1.32e+05 | 0 |
| large | 50/4 | — | — | — | previous capacity failure; current 1.41e+05 | 0 |

Cold reduction still visits all contributing children. Changed active-child work should be compared across 10/4 and 50/4; it includes loading/cloning the inactive baseline and one complete publication. The initial HTTP wait can increase because generation is now on demand. Unchanged validation avoids both reduction and large responses. The 50-child failure, where present, is the previous GammaBoard JSONB bulk-array construction limit, not an observable-crate limitation.

### Current-arm large campaigns

These rows include the 50-child cases without successful previous-arm timings. Changed work includes controller, Result and Observables; the other columns time Observables HTTP alone. Transition and restart are inactive-child cases.

| Total / initially active | Changed work (ms) | Unchanged HTTP (ms) | Transition HTTP (ms) | Restart HTTP (ms) |
| --- | ---: | ---: | ---: | ---: |
| 10/0 | 52.1 | 7.46 | 6.65 | 9.23 |
| 10/4 | 8.99e+03 | 7.22 | 7.22e+03 | 9.08 |
| 50/0 | 55.1 | 8.09 | 6.17 | 7.87 |
| 50/4 | 7.47e+03 | 6.47 | 8.68e+03 | 6.84 |

### Publication instrumentation (current only)

Initial fixture seeding times the production publication method after restoring one retained receiver. These are medians of per-trial medians over 124 publications. The helper is not CPU-pinned, and the benchmark database uses synchronous_commit=off; these numbers describe this local setup, not durable production checkpoint latency or a paired speedup.

| Fixture | Borrowed receiver → owned JSON value (ms) | Publication storage call (ms) |
| --- | ---: | ---: |
| nlo-os | 1.43 | 10.8 |
| large | 43.8 | 253 |

## Reproduction and limits

- Driver: [upgrade.py](../../../../../benchmarks/hepkit/upgrade.py); report generator: [upgrade_report.py](../../../../../benchmarks/hepkit/upgrade_report.py). Use the copied `previous`/`current` binaries and migrations. Run `python -m benchmarks.hepkit.upgrade OUTPUT PREVIOUS_EXPERIMENT micro` and then `readout`, passing the CPUs from the manifest.
- Readout uses the same frozen scientific payloads in both versions. Cloned child payloads test the declared independent-sum formula and throughput; they do not constitute an independently sampled physics ensemble. Every full response is checked against those inputs, including signed coefficients and unequal sample counts after updates.
- Three fresh service/database pairs per fixture/arm; cases share that service within a trial. “Initial” means a cold resource, not a cold filesystem or an independent process for every campaign. Definitions and OS pages can be reused between cases. No shared-host cache flushing.
- Private PostgreSQL uses 128 MiB shared_buffers and synchronous_commit=off, consistently with the reference fixture suite. Publication instrumentation therefore excludes durable-commit guarantees.
- Transition makes every child inactive. Restart measures reuse of that unchanged inactive state, not continued active publication across restart.
- The harness repeats its completed-state UPDATE immediately before restart. That advances task resource revisions even though the state value is unchanged. Consequently all 24 current regular Result restart requests return full responses; campaign Result and all Observables restart requests validate unchanged. Do not interpret the regular Result outcome as a process-restart cache failure.
- HTTP times stop after receiving bytes, before the driver parses/checks JSON. Controller helper times exclude process startup. Raw request records include service CPU and cumulative SQL counters. SQL execution totals include nested statements and are not disjoint wall-time components. Service CPU has OS tick granularity, so very short responses may record zero CPU.
- Large-fixture 50-child capacity failures in the previous arm are retained and excluded from speedup ratios. A setup attempt initially lacked the prior suite’s empty legacy performance fixture tables; it was cleaned up and retained under `r0-setup-failure`, then rerun with the same fixture tables as the completed suite.
- Current large trial 2 first hit the 180-second HTTP timeout during cold 50/4 aggregation. That attempt and cleanup are preserved under `r2-cold-timeout`; only this trial was repeated with a 600-second HTTP timeout. Completed-trial medians exclude the interrupted attempt. Cold latency remains a reported limitation.
- The current publication helper uses production storage and records serialization/store times separately. Setup and artifact writing are outside request timings. Private-instance cleanup receipts are stored with each trial.
- The final checkout also includes an empty-catalog display correction, tested separately after timing: campaigns with only incompatible observable definitions retain the explanation panel. It does not change these compatible-fixture paths. The measured source/binaries remain frozen; see `post-benchmark.patch` for that correction.
- These are local measurements. Smaller response bytes plausibly reduce network work, but remote RTT, bandwidth contention and browser parse/render time were not measured. No remote speedup is claimed.

Implementation, ownership, remaining costs and validation: [observables-upgrade.md](../../../observables-upgrade.md).
