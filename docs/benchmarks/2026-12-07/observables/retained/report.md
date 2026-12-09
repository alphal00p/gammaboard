<!-- Historical report; revisions and timings are unchanged. Detailed raw files are archived locally. -->
# GammaLoop / FeynKit evaluator and result pipeline

**Unresolved numerical checks:** 6 task pair(s) are flagged for review. Their timings are retained as diagnostics, not accepted speedup claims. The original tolerances remain unchanged; see [details](validation-issues.jsonl).

Updated 2026-12-07 13:52 UTC. Completed stages: micro, pipeline, synthetic, database, readout, followup. All six stages are complete.

Main `7cfb6187` / GammaLoop `00d7f4c9` versus migration `530278c2 + retained receivers` / GammaLoop `9e4021da`. Release builds; frozen states, binaries and deterministic inputs. NLO uses **GL02 only**, with its four channels and 19 observables. No sampler adaptation. The live deployments are untouched.

The [evaluator results](evaluator-results.md) contain all completed conditions, paired ranges, startup, payloads, codecs, merging and snapshot costs. The full screen has 36 conditions; the completed-condition count is listed below. [Paired data CSV](evaluator-pairs.csv).

The [short predecessor/current receiver comparison](receiver-screen/report.md) isolates sparse/dense merge costs from the long main/current task suite.

See [receiver changes and observables-crate requests](../../../../../artifacts/benchmarks/hepkit-pipeline-20261207-retained/observables-crate-wishlist.md).

## Findings

All six stages are complete: 108 real-evaluator pairs, 120 primary complete-task pairs, 36 synthetic pairs, 84 prepared-result database pairs, 21 byte-storage pairs, 12 readout trials and 33 followup task pairs. The readout trials contain 1,176 successful HTTP requests. Completion includes the documented validation exclusions and four large-campaign capacity failures; it does not mean every case passed.

- Native NLO full output improved by a median paired **1.29× with fixed packets** and **1.30× with automatic batching**. These are complete-task gains, including startup. Fixed-packet interior throughput was nearly unchanged (**4,148 → 4,175 samples/s**); startup and the early packet timeline account for substantial savings.
- LO full-output tasks improved modestly; gg → HHH was near parity (**1.009×**, range **0.966–1.037×**). NLO process full output was also near parity after six pairs (**0.983×**, **0.874–1.123×**). Isolated LO_GL1 values-only evaluation still regressed roughly 6–8%, while complete tasks were near parity.
- Against the preceding migration, the combined upstream update and retained-receiver change gave **9.13× faster large-sparse merges** and **4.50× faster dense merges**. That baseline differs from main. Against main, large-sparse receiver merging was **2.25 → 0.96 ms** and dense merging was near parity.
- Dense synthetic worker evaluation regressed, including GammaBoard's binary sample-construction workaround and single-sample validation through combination. The crate accumulation kernel's share is not isolated. Large sparse full synthetic evaluation improved strongly; snapshot/JSON publication remains expensive.
- The eight-producer prepared-result database loop improved **1.665×** for large sparse results and **1.023×** for NLO full output. These are store-capacity controls, not physics throughput.
- Dashboard readout did not gain uniformly. Migration NLO regular active Observables took **29.4 ms unchanged** versus **23.3 ms** on main. Large campaign Observables took **520 ms unchanged** and sent **11.68 MB**. Even a **5.7 kB** campaign Result response took **237 ms**, supporting source separation and revision-aware reuse.
- Current campaign reductions already reuse inactive children: NLO changed ticks with four active children cost **0.52 s for 10 children** and **0.49 s for 50**. Large 10-child changed ticks still cost **20 s**. Both arms failed large 50-child publication at PostgreSQL's bulk JSONB array limit; this is GammaBoard write construction, not a crate limit.
- In the followup scaling controls, large-observable task medians changed from **64.79 → 6.26 s** at one evaluator and **12.56 → 5.65 s** at sixteen. The current short task does not benefit from more workers at the high end; startup and fixed-budget effects prevent attributing that solely to a central pipeline bottleneck. Shared-host paired ranges are retained below.
- Periodic checkpoint saves occurred at all four intended boundaries per trial. Median direct save duration was **176 → 169 ms**. Total enabled/disabled task time is not a pure checkpoint-cost comparison because automatic packet plans varied.
- Fresh-process NLO metadata lookup fell from **2.37 s to 9.34 ms**. Filesystem caches were not flushed.

Final verification passed **752 supplementary cross-path, repeated-merge, accounting and cleanup checks**, plus **468 frozen-file hash checks**. Eleven trials have excluded role CPU counters; their valid wall times remain. Six Python harness tests passed. Existing numerical review flags remain separate and unchanged.

The [crate requirements](../../../../../artifacts/benchmarks/hepkit-pipeline-20261207-retained/observables-crate-wishlist.md) distinguish existing API coverage, measured boundaries and proposed capabilities. The [campaign pipeline/cache audit](../../../../../artifacts/benchmarks/hepkit-pipeline-20261207-retained/campaign-observable-pipeline-and-cache-audit.md) covers current behavior, measured initial/unchanged/changed/restart costs and the unimplemented consolidation proposal. No browser-rendering or remote-network speedup was measured.

## Completed evaluator results

36 real-evaluator conditions have 108 paired observations. Metadata lookup is measured separately. These measurements exclude the database. The full detail tables and raw CSVs are linked above.

| Full output, batch 1,024 | Median paired throughput ratio | Paired range |
|---|---:|---:|
| gg-hhh-native | 0.997× | 0.995–1.007 |
| lo-gl0-binary | 1.183× | 1.162–1.189 |
| lo-gl0-native | 1.109× | 1.045–1.126 |
| lo-gl1-native | 1.177× | 1.116–1.178 |
| nlo-os-binary | 1.076× | 0.983–1.210 |
| nlo-os-native | 1.014× | 0.991–1.016 |

The detailed evaluator report separates metadata discovery from full evaluator construction, and lists each condition that triggers the 5% regression screen.

Queue payloads, shared definitions, receiver merging and publication snapshots are separate costs. Smaller queue traffic does not by itself imply cheaper publication or readout.

## Complete tasks

Times include task initialization, generation, evaluation, drain and final publication. Private database startup/cleanup is excluded. A speedup above 1 favors the migration. Ranges are paired observed ranges, not confidence intervals.

The queue/scheduling implementation is unchanged between these application commits. Automatic cases can still choose different packet plans in response to measured timing and variability; their ratios include that effect. Fixed-packet cases provide the corresponding implementation control.

| Stage / case | Samples | Pairs | Main (s) | Migration (s) | Speedup | Paired range | Science check |
|---|---:|---:|---:|---:|---:|---:|---|
| pipeline / gg-hhh-full-native-fixed-w0-s0-e8-cp0 | 1,033,216 | 6 | 28.207 | 28.006 | 1.009× | 0.966–1.037 | pass |
| pipeline / gg-hhh-full-native-fixed-w0-s1-e8-cp0 | 1,033,216 | 6 | 25.370 | 24.667 | 1.038× | 1.012–1.059 | pass |
| pipeline / gg-hhh-values-native-fixed-w0-s0-e8-cp0 | 1,213,440 | 3 | 26.664 | 26.010 | 0.975× | 0.959–1.029 | pass |
| pipeline / lo-gl0-full-binary-fixed-w0-s0-e8-cp0 | 343,040 | 6 | 28.245 | 23.651 | 1.154× | 1.019–1.285 | pass |
| pipeline / lo-gl0-full-native-auto-w0-s0-e8-cp0 | 353,280 | 6 | 26.463 | 23.782 | 1.116× | 1.100–1.183 | pass |
| pipeline / lo-gl0-full-native-fixed-w0-s0-e8-cp0 | 353,280 | 6 | 27.141 | 24.986 | 1.110× | 1.040–1.151 | pass |
| pipeline / lo-gl0-values-native-auto-w0-s0-e8-cp0 | 410,624 | 3 | 25.261 | 24.873 | 1.014× | 1.014–1.026 | pass |
| pipeline / lo-gl0-values-native-fixed-w0-s0-e8-cp0 | 410,624 | 3 | 25.171 | 25.250 | 1.020× | 0.990–1.024 | pass |
| pipeline / lo-gl1-full-native-fixed-w0-s0-e8-cp0 | 489,472 | 6 | 26.725 | 23.419 | 1.141× | 1.126–1.168 | pass |
| pipeline / lo-gl1-values-native-fixed-w0-s0-e8-cp0 | 577,536 | 3 | 26.055 | 24.971 | 1.034× | 0.995–1.052 | pass |
| pipeline / nlo-os-full-binary-fixed-w0-s0-e8-cp0 | 98,304 | 6 | 38.123 | 38.352 | 0.983× | 0.874–1.123 | pass |
| pipeline / nlo-os-full-native-auto-w0-s0-e8-cp0 | 96,256 | 6 | 31.528 | 24.899 | 1.303× | 1.247–1.482 | pass |
| pipeline / nlo-os-full-native-auto-w1000-s0-e8-cp0 | 100,000 | 6 | 38.165 | 29.215 | 1.300× | 1.144–1.430 | pass |
| pipeline / nlo-os-full-native-auto-w20000-s0-e8-cp0 | 400,000 | 6 | 106.257 | 96.824 | 1.113× | 1.059–1.143 | pass |
| pipeline / nlo-os-full-native-auto-w5000-s0-e8-cp0 | 100,000 | 6 | 34.130 | 27.352 | 1.284× | 1.242–1.369 | pass |
| pipeline / nlo-os-full-native-fixed-w0-s0-e8-cp0 | 96,256 | 6 | 32.594 | 24.919 | 1.294× | 1.247–1.461 | pass |
| pipeline / nlo-os-full-native-fixed-w0-s1-e8-cp0 | 96,256 | 6 | 30.099 | 23.188 | 1.262× | 1.215–1.384 | review |
| pipeline / nlo-os-values-native-auto-w0-s0-e8-cp0 | 110,592 | 6 | 33.787 | 26.851 | 1.269× | 1.163–1.505 | pass |
| pipeline / nlo-os-values-native-auto-w1000-s0-e8-cp0 | 100,000 | 6 | 39.648 | 29.659 | 1.304× | 1.181–1.380 | pass |
| pipeline / nlo-os-values-native-auto-w20000-s0-e8-cp0 | 400,000 | 6 | 100.339 | 87.922 | 1.156× | 1.051–1.190 | pass |
| pipeline / nlo-os-values-native-auto-w5000-s0-e8-cp0 | 100,000 | 6 | 33.650 | 25.697 | 1.306× | 1.211–1.380 | pass |
| pipeline / nlo-os-values-native-fixed-w0-s0-e8-cp0 | 110,592 | 6 | 33.356 | 26.052 | 1.265× | 1.196–1.325 | pass |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp0 | 100,000 | 3 | 40.377 | 31.607 | 1.263× | 1.204–1.277 | pass |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp20000 | 100,000 | 3 | 37.271 | 26.740 | 1.307× | 1.276–1.515 | pass |
| followup / nlo-os-full-native-fixed-b625-w5000-s0-e8-cp0 | 100,000 | 3 | 51.741 | 44.237 | 1.312× | 1.170–1.400 | pass |
| followup / nlo-os-full-native-fixed-w0-s0-e1-cp0 | 96,256 | 3 | 171.467 | 163.137 | 1.059× | 1.043–1.163 | pass |
| followup / nlo-os-full-native-fixed-w0-s0-e16-cp0 | 96,256 | 3 | 20.706 | 14.267 | 1.451× | 1.312–1.457 | pass |
| followup / nlo-os-full-native-fixed-w0-s0-e4-cp0 | 96,256 | 3 | 50.343 | 42.927 | 1.144× | 1.055–1.181 | pass |
| followup / nlo-os-full-native-fixed-w0-s0-e8-cp0 | 96,256 | 3 | 32.723 | 25.456 | 1.338× | 1.285–1.354 | pass |
| followup / unit-large-full-native-fixed-w0-s0-e1-cp0 | 38,912 | 3 | 64.792 | 6.258 | 10.462× | 9.086–10.565 | pass |
| followup / unit-large-full-native-fixed-w0-s0-e16-cp0 | 38,912 | 3 | 12.557 | 5.653 | 2.259× | 2.221–2.315 | pass |
| followup / unit-large-full-native-fixed-w0-s0-e4-cp0 | 38,912 | 3 | 21.364 | 4.902 | 4.108× | 3.819–9.248 | pass |
| followup / unit-large-full-native-fixed-w0-s0-e8-cp0 | 38,912 | 3 | 14.543 | 4.755 | 2.609× | 2.465–6.547 | pass |

## Interior accepted throughput

Secondary rates from published progress between 10% and 90% of the task budget, requiring at least three observations and one second. These reduce startup/final-drain effects but retain publication granularity and feedback barriers.

| Case | Main samples/s | Migration samples/s | Ratio of median rates |
|---|---:|---:|---:|
| pipeline / gg-hhh-full-native-fixed-w0-s0-e8-cp0 | 36,155.2 | 36,076.2 | 0.998× |
| pipeline / gg-hhh-full-native-fixed-w0-s1-e8-cp0 | 39,280.3 | 40,138.0 | 1.022× |
| pipeline / gg-hhh-values-native-fixed-w0-s0-e8-cp0 | 45,058.8 | 45,423.7 | 1.008× |
| pipeline / lo-gl0-full-binary-fixed-w0-s0-e8-cp0 | 12,123.0 | 14,631.7 | 1.207× |
| pipeline / lo-gl0-full-native-auto-w0-s0-e8-cp0 | 13,317.0 | 14,594.8 | 1.096× |
| pipeline / lo-gl0-full-native-fixed-w0-s0-e8-cp0 | 12,852.9 | 14,114.2 | 1.098× |
| pipeline / lo-gl0-values-native-auto-w0-s0-e8-cp0 | 15,741.2 | 15,651.7 | 0.994× |
| pipeline / lo-gl0-values-native-fixed-w0-s0-e8-cp0 | 16,027.9 | 16,050.5 | 1.001× |
| pipeline / lo-gl1-full-native-fixed-w0-s0-e8-cp0 | 17,714.3 | 19,717.2 | 1.113× |
| pipeline / lo-gl1-values-native-fixed-w0-s0-e8-cp0 | 22,123.2 | 22,339.6 | 1.010× |
| pipeline / nlo-os-full-binary-fixed-w0-s0-e8-cp0 | 3,873.4 | 3,908.0 | 1.009× |
| pipeline / nlo-os-full-native-auto-w0-s0-e8-cp0 | 4,173.3 | 4,257.7 | 1.020× |
| pipeline / nlo-os-full-native-auto-w1000-s0-e8-cp0 | 3,406.6 | 3,561.4 | 1.045× |
| pipeline / nlo-os-full-native-auto-w20000-s0-e8-cp0 | 4,086.7 | 4,139.2 | 1.013× |
| pipeline / nlo-os-full-native-auto-w5000-s0-e8-cp0 | 3,899.3 | 3,876.4 | 0.994× |
| pipeline / nlo-os-full-native-fixed-w0-s0-e8-cp0 | 4,148.2 | 4,174.7 | 1.006× |
| pipeline / nlo-os-full-native-fixed-w0-s1-e8-cp0 | 3,959.4 | 3,978.6 | 1.005× |
| pipeline / nlo-os-values-native-auto-w0-s0-e8-cp0 | 4,267.5 | 4,351.7 | 1.020× |
| pipeline / nlo-os-values-native-auto-w1000-s0-e8-cp0 | 3,363.9 | 3,472.7 | 1.032× |
| pipeline / nlo-os-values-native-auto-w20000-s0-e8-cp0 | 4,441.8 | 4,637.1 | 1.044× |
| pipeline / nlo-os-values-native-auto-w5000-s0-e8-cp0 | 3,895.8 | 4,015.4 | 1.031× |
| pipeline / nlo-os-values-native-fixed-w0-s0-e8-cp0 | 4,523.4 | 4,716.5 | 1.043× |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp0 | 3,225.6 | 3,456.8 | 1.072× |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp20000 | 3,449.8 | 4,025.8 | 1.167× |
| followup / nlo-os-full-native-fixed-b625-w5000-s0-e8-cp0 | 2,418.3 | 2,357.9 | 0.975× |
| followup / nlo-os-full-native-fixed-w0-s0-e1-cp0 | 572.1 | 554.1 | 0.969× |
| followup / nlo-os-full-native-fixed-w0-s0-e16-cp0 | 8,836.7 | 8,425.1 | 0.953× |
| followup / nlo-os-full-native-fixed-w0-s0-e4-cp0 | 2,006.6 | 2,339.7 | 1.166× |
| followup / nlo-os-full-native-fixed-w0-s0-e8-cp0 | 3,868.4 | 4,504.2 | 1.164× |

## Packet timeline

Medians of timestamp intervals, in seconds. These are lifecycle boundaries, not isolated function timings: evaluator startup, generation and processing can overlap. The first packet may be a small probe. Remaining-packet span runs from first to last completed packet; finalization runs from last packet completion to task completion. These intervals explain why total task speedup can differ from interior throughput. Full per-trial values are in packet-summary.csv.

| Stage / case / arm | Trials | Before first packet | First packet completion | Remaining packet span | Finalization |
|---|---:|---:|---:|---:|---:|
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp0 / main | 3 | 5.272 | 2.327 | 31.510 | 0.224 |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp0 / candidate | 3 | 2.639 | 0.065 | 28.500 | 0.238 |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp20000 / main | 3 | 5.243 | 1.939 | 29.377 | 0.189 |
| followup / nlo-os-full-native-auto-w5000-s0-e8-cp20000 / candidate | 3 | 2.651 | 0.071 | 23.980 | 0.168 |
| followup / nlo-os-full-native-fixed-b625-w5000-s0-e8-cp0 / main | 3 | 6.024 | 2.455 | 44.449 | 0.255 |
| followup / nlo-os-full-native-fixed-b625-w5000-s0-e8-cp0 / candidate | 3 | 2.690 | 0.076 | 41.234 | 0.237 |
| followup / nlo-os-full-native-fixed-w0-s0-e1-cp0 / main | 3 | 4.848 | 2.021 | 164.708 | 0.256 |
| followup / nlo-os-full-native-fixed-w0-s0-e1-cp0 / candidate | 3 | 2.893 | 0.052 | 159.292 | 0.296 |
| followup / nlo-os-full-native-fixed-w0-s0-e16-cp0 / main | 3 | 4.592 | 1.976 | 13.755 | 0.153 |
| followup / nlo-os-full-native-fixed-w0-s0-e16-cp0 / candidate | 3 | 2.908 | 0.055 | 10.872 | 0.124 |
| followup / nlo-os-full-native-fixed-w0-s0-e4-cp0 / main | 3 | 4.397 | 1.958 | 43.692 | 0.133 |
| followup / nlo-os-full-native-fixed-w0-s0-e4-cp0 / candidate | 3 | 2.648 | 0.049 | 40.101 | 0.135 |
| followup / nlo-os-full-native-fixed-w0-s0-e8-cp0 / main | 3 | 4.929 | 2.286 | 25.142 | 0.158 |
| followup / nlo-os-full-native-fixed-w0-s0-e8-cp0 / candidate | 3 | 2.979 | 0.061 | 22.236 | 0.135 |
| followup / unit-large-full-native-fixed-w0-s0-e1-cp0 / main | 3 | 0.566 | 0.092 | 60.397 | 2.853 |
| followup / unit-large-full-native-fixed-w0-s0-e1-cp0 / candidate | 3 | 0.517 | 0.013 | 2.109 | 3.703 |
| followup / unit-large-full-native-fixed-w0-s0-e16-cp0 / main | 3 | 0.641 | 0.088 | 9.314 | 2.519 |
| followup / unit-large-full-native-fixed-w0-s0-e16-cp0 / candidate | 3 | 0.554 | 0.063 | 0.777 | 4.316 |
| followup / unit-large-full-native-fixed-w0-s0-e4-cp0 / main | 3 | 0.585 | 0.082 | 17.984 | 2.054 |
| followup / unit-large-full-native-fixed-w0-s0-e4-cp0 / candidate | 3 | 0.597 | 0.015 | 0.691 | 3.530 |
| followup / unit-large-full-native-fixed-w0-s0-e8-cp0 / main | 3 | 0.564 | 0.071 | 10.397 | 2.361 |
| followup / unit-large-full-native-fixed-w0-s0-e8-cp0 / candidate | 3 | 0.533 | 0.035 | 0.534 | 3.731 |
| pipeline / gg-hhh-full-native-fixed-w0-s0-e8-cp0 / main | 6 | 0.782 | 0.138 | 26.780 | 0.138 |
| pipeline / gg-hhh-full-native-fixed-w0-s0-e8-cp0 / candidate | 6 | 0.663 | 0.036 | 26.877 | 0.148 |
| pipeline / gg-hhh-full-native-fixed-w0-s1-e8-cp0 / main | 6 | 0.569 | 0.130 | 24.566 | 0.163 |
| pipeline / gg-hhh-full-native-fixed-w0-s1-e8-cp0 / candidate | 6 | 0.404 | 0.025 | 24.072 | 0.148 |
| pipeline / gg-hhh-values-native-fixed-w0-s0-e8-cp0 / main | 3 | 0.871 | 0.126 | 25.519 | 0.121 |
| pipeline / gg-hhh-values-native-fixed-w0-s0-e8-cp0 / candidate | 3 | 0.835 | 0.023 | 24.964 | 0.126 |
| pipeline / lo-gl0-full-binary-fixed-w0-s0-e8-cp0 / main | 6 | 1.163 | 0.219 | 26.375 | 0.143 |
| pipeline / lo-gl0-full-binary-fixed-w0-s0-e8-cp0 / candidate | 6 | 1.229 | 0.202 | 22.098 | 0.146 |
| pipeline / lo-gl0-full-native-auto-w0-s0-e8-cp0 / main | 6 | 0.998 | 0.128 | 25.043 | 0.116 |
| pipeline / lo-gl0-full-native-auto-w0-s0-e8-cp0 / candidate | 6 | 0.750 | 0.046 | 22.958 | 0.128 |
| pipeline / lo-gl0-full-native-fixed-w0-s0-e8-cp0 / main | 6 | 0.987 | 0.131 | 25.977 | 0.137 |
| pipeline / lo-gl0-full-native-fixed-w0-s0-e8-cp0 / candidate | 6 | 0.764 | 0.049 | 23.999 | 0.175 |
| pipeline / lo-gl0-values-native-auto-w0-s0-e8-cp0 / main | 3 | 0.782 | 0.125 | 24.240 | 0.083 |
| pipeline / lo-gl0-values-native-auto-w0-s0-e8-cp0 / candidate | 3 | 0.694 | 0.034 | 24.166 | 0.073 |
| pipeline / lo-gl0-values-native-fixed-w0-s0-e8-cp0 / main | 3 | 0.900 | 0.136 | 23.831 | 0.081 |
| pipeline / lo-gl0-values-native-fixed-w0-s0-e8-cp0 / candidate | 3 | 0.582 | 0.045 | 23.867 | 0.080 |
| pipeline / lo-gl1-full-native-fixed-w0-s0-e8-cp0 / main | 6 | 0.811 | 0.134 | 25.704 | 0.135 |
| pipeline / lo-gl1-full-native-fixed-w0-s0-e8-cp0 / candidate | 6 | 0.595 | 0.040 | 22.685 | 0.133 |
| pipeline / lo-gl1-values-native-fixed-w0-s0-e8-cp0 / main | 3 | 0.709 | 0.126 | 25.084 | 0.085 |
| pipeline / lo-gl1-values-native-fixed-w0-s0-e8-cp0 / candidate | 3 | 0.597 | 0.039 | 24.160 | 0.090 |
| pipeline / nlo-os-full-binary-fixed-w0-s0-e8-cp0 / main | 6 | 8.673 | 2.733 | 25.191 | 0.165 |
| pipeline / nlo-os-full-binary-fixed-w0-s0-e8-cp0 / candidate | 6 | 9.746 | 2.743 | 25.380 | 0.192 |
| pipeline / nlo-os-full-native-auto-w0-s0-e8-cp0 / main | 6 | 5.617 | 1.983 | 24.241 | 0.153 |
| pipeline / nlo-os-full-native-auto-w0-s0-e8-cp0 / candidate | 6 | 2.813 | 0.058 | 21.653 | 0.180 |
| pipeline / nlo-os-full-native-auto-w1000-s0-e8-cp0 / main | 6 | 4.831 | 2.260 | 30.779 | 0.227 |
| pipeline / nlo-os-full-native-auto-w1000-s0-e8-cp0 / candidate | 6 | 2.630 | 0.061 | 26.375 | 0.208 |
| pipeline / nlo-os-full-native-auto-w20000-s0-e8-cp0 / main | 6 | 5.333 | 2.137 | 97.996 | 0.326 |
| pipeline / nlo-os-full-native-auto-w20000-s0-e8-cp0 / candidate | 6 | 2.743 | 0.067 | 93.740 | 0.370 |
| pipeline / nlo-os-full-native-auto-w5000-s0-e8-cp0 / main | 6 | 5.332 | 2.049 | 26.396 | 0.210 |
| pipeline / nlo-os-full-native-auto-w5000-s0-e8-cp0 / candidate | 6 | 2.862 | 0.072 | 23.745 | 0.181 |
| pipeline / nlo-os-full-native-fixed-w0-s0-e8-cp0 / main | 6 | 4.929 | 2.169 | 24.796 | 0.127 |
| pipeline / nlo-os-full-native-fixed-w0-s0-e8-cp0 / candidate | 6 | 2.957 | 0.062 | 21.705 | 0.151 |
| pipeline / nlo-os-full-native-fixed-w0-s1-e8-cp0 / main | 6 | 2.582 | 1.077 | 26.181 | 0.429 |
| pipeline / nlo-os-full-native-fixed-w0-s1-e8-cp0 / candidate | 6 | 0.741 | 0.082 | 21.865 | 0.408 |
| pipeline / nlo-os-values-native-auto-w0-s0-e8-cp0 / main | 6 | 5.507 | 2.175 | 26.686 | 0.111 |
| pipeline / nlo-os-values-native-auto-w0-s0-e8-cp0 / candidate | 6 | 2.762 | 0.063 | 23.851 | 0.115 |
| pipeline / nlo-os-values-native-auto-w1000-s0-e8-cp0 / main | 6 | 5.048 | 2.345 | 31.096 | 0.316 |
| pipeline / nlo-os-values-native-auto-w1000-s0-e8-cp0 / candidate | 6 | 3.004 | 0.063 | 26.791 | 0.127 |
| pipeline / nlo-os-values-native-auto-w20000-s0-e8-cp0 / main | 6 | 6.153 | 2.245 | 91.580 | 0.438 |
| pipeline / nlo-os-values-native-auto-w20000-s0-e8-cp0 / candidate | 6 | 2.840 | 0.065 | 84.577 | 0.243 |
| pipeline / nlo-os-values-native-auto-w5000-s0-e8-cp0 / main | 6 | 5.422 | 1.994 | 25.902 | 0.140 |
| pipeline / nlo-os-values-native-auto-w5000-s0-e8-cp0 / candidate | 6 | 2.636 | 0.071 | 22.756 | 0.116 |
| pipeline / nlo-os-values-native-fixed-w0-s0-e8-cp0 / main | 6 | 5.052 | 2.037 | 26.199 | 0.091 |
| pipeline / nlo-os-values-native-fixed-w0-s0-e8-cp0 / candidate | 6 | 2.687 | 0.072 | 23.191 | 0.084 |

## Actual CPU time for complete tasks

Medians in CPU-seconds, summed across each role’s process trees. These are distinct from elapsed time and GammaBoard’s allocated worker core-time, which includes the sampler.

| Case / arm | Evaluators | Sampler | Service | PostgreSQL | Minimum counter coverage |
|---|---:|---:|---:|---:|---:|
| gg-hhh-full-native-fixed-w0-s0-e8-cp0 / main | 204.271 | 2.766 | 1.560 | 4.835 | 100.0% |
| gg-hhh-full-native-fixed-w0-s0-e8-cp0 / candidate | 205.638 | 2.908 | 1.491 | 5.023 | 100.0% |
| gg-hhh-full-native-fixed-w0-s1-e8-cp0 / main | 190.592 | 2.922 | 1.260 | 4.234 | 100.0% |
| gg-hhh-full-native-fixed-w0-s1-e8-cp0 / candidate | 186.371 | 2.552 | 1.436 | 4.211 | 100.0% |
| gg-hhh-values-native-fixed-w0-s0-e8-cp0 / main | 200.327 | 2.360 | 1.184 | 3.569 | 100.0% |
| gg-hhh-values-native-fixed-w0-s0-e8-cp0 / candidate | 196.097 | 2.165 | 1.290 | 4.269 | 100.0% |
| lo-gl0-full-binary-fixed-w0-s0-e8-cp0 / main | 196.726 | 3.394 | 1.551 | 3.272 | 100.0% |
| lo-gl0-full-binary-fixed-w0-s0-e8-cp0 / candidate | 171.321 | 3.121 | 1.199 | 3.003 | 100.0% |
| lo-gl0-full-native-auto-w0-s0-e8-cp0 / main | 191.545 | 2.788 | 1.451 | 2.232 | 100.0% |
| lo-gl0-full-native-auto-w0-s0-e8-cp0 / candidate | 173.042 | 2.563 | 1.301 | 2.259 | 100.0% |
| lo-gl0-full-native-fixed-w0-s0-e8-cp0 / main | 200.429 | 3.435 | 1.547 | 3.518 | 100.0% |
| lo-gl0-full-native-fixed-w0-s0-e8-cp0 / candidate | 184.846 | 3.532 | 1.537 | 3.490 | 100.0% |
| lo-gl0-values-native-auto-w0-s0-e8-cp0 / main | 184.011 | 3.027 | 1.211 | 2.033 | 100.0% |
| lo-gl0-values-native-auto-w0-s0-e8-cp0 / candidate | 184.666 | 2.764 | 1.194 | 2.018 | 100.0% |
| lo-gl0-values-native-fixed-w0-s0-e8-cp0 / main | 184.631 | 3.091 | 1.226 | 2.446 | 100.0% |
| lo-gl0-values-native-fixed-w0-s0-e8-cp0 / candidate | 186.364 | 2.972 | 1.207 | 2.509 | 100.0% |
| lo-gl1-full-native-fixed-w0-s0-e8-cp0 / main | 199.073 | 3.773 | 1.395 | 3.291 | 100.0% |
| lo-gl1-full-native-fixed-w0-s0-e8-cp0 / candidate | 173.998 | 3.581 | 1.229 | 3.112 | 100.0% |
| lo-gl1-values-native-fixed-w0-s0-e8-cp0 / main | 194.420 | 4.128 | 1.232 | 2.662 | 100.0% |
| lo-gl1-values-native-fixed-w0-s0-e8-cp0 / candidate | 187.214 | 3.705 | 1.495 | 3.284 | 100.0% |
| nlo-os-full-binary-fixed-w0-s0-e8-cp0 / main | 211.044 | 8.711 | 2.272 | 3.147 | 100.0% |
| nlo-os-full-binary-fixed-w0-s0-e8-cp0 / candidate | 206.480 | 9.355 | 2.408 | 3.435 | 100.0% |
| nlo-os-full-native-auto-w0-s0-e8-cp0 / main | 201.572 | 5.673 | 1.781 | 3.112 | 100.0% |
| nlo-os-full-native-auto-w0-s0-e8-cp0 / candidate | 181.546 | 1.496 | 1.524 | 2.665 | 100.0% |
| nlo-os-full-native-auto-w1000-s0-e8-cp0 / main | 223.693 | 8.130 | 2.097 | 9.820 | 100.0% |
| nlo-os-full-native-auto-w1000-s0-e8-cp0 / candidate | 191.011 | 3.791 | 1.618 | 9.521 | 100.0% |
| nlo-os-full-native-auto-w20000-s0-e8-cp0 / main | 739.134 | 9.493 | 5.699 | 9.719 | 100.0% |
| nlo-os-full-native-auto-w20000-s0-e8-cp0 / candidate | 691.679 | 5.313 | 5.680 | 9.428 | 100.0% |
| nlo-os-full-native-auto-w5000-s0-e8-cp0 / main | 209.819 | 6.893 | 2.045 | 5.576 | 100.0% |
| nlo-os-full-native-auto-w5000-s0-e8-cp0 / candidate | 189.607 | 2.972 | 1.610 | 5.779 | 100.0% |
| nlo-os-full-native-fixed-w0-s0-e8-cp0 / main | 204.521 | 5.746 | 1.655 | 2.536 | 100.0% |
| nlo-os-full-native-fixed-w0-s0-e8-cp0 / candidate | 181.748 | 1.475 | 1.250 | 2.359 | 100.0% |
| nlo-os-full-native-fixed-w0-s1-e8-cp0 / main | 195.024 | 3.996 | 1.622 | 3.676 | 100.0% |
| nlo-os-full-native-fixed-w0-s1-e8-cp0 / candidate | 162.756 | 1.909 | 1.333 | 3.220 | 100.0% |
| nlo-os-values-native-auto-w0-s0-e8-cp0 / main | 220.488 | 6.090 | 1.886 | 2.785 | 100.0% |
| nlo-os-values-native-auto-w0-s0-e8-cp0 / candidate | 195.243 | 1.643 | 1.567 | 2.539 | 100.0% |
| nlo-os-values-native-auto-w1000-s0-e8-cp0 / main | 217.294 | 8.259 | 2.279 | 12.005 | 100.0% |
| nlo-os-values-native-auto-w1000-s0-e8-cp0 / candidate | 195.294 | 3.621 | 1.704 | 10.497 | 100.0% |
| nlo-os-values-native-auto-w20000-s0-e8-cp0 / main | 695.895 | 8.824 | 5.528 | 8.280 | 100.0% |
| nlo-os-values-native-auto-w20000-s0-e8-cp0 / candidate | 643.833 | 4.291 | 5.268 | 7.664 | 100.0% |
| nlo-os-values-native-auto-w5000-s0-e8-cp0 / main | 199.710 | 6.547 | 1.846 | 6.302 | 100.0% |
| nlo-os-values-native-auto-w5000-s0-e8-cp0 / candidate | 179.817 | 2.256 | 1.478 | 4.810 | 100.0% |
| nlo-os-values-native-fixed-w0-s0-e8-cp0 / main | 214.614 | 5.291 | 1.811 | 2.351 | 100.0% |
| nlo-os-values-native-fixed-w0-s0-e8-cp0 / candidate | 192.980 | 1.338 | 1.339 | 2.119 | 100.0% |

Exact packet counts, batch-size/latency p50/p95/p99, generation/feedback calls, actual CPU and allocated core-time are in [packet-summary.csv](packet-summary.csv). Packet counts include every accepted batch, including probes and partial generation tails. Claim-to-complete time includes evaluation and submission; it is not a pure integrand timer. The nominal evaluator budget is worker count × task wall time. GammaBoard’s own allocation counter also includes the sampler.

Worker performance reports are sampled and may omit the last report until workers settle; fields labelled `reported_` remain telemetry observations. Exact accepted counts come from task output and packet records. Non-monotonic process-tree CPU readings (for example during PostgreSQL child reaping) are omitted for the affected role/trial; see [CPU audit](cpu-audit.json). Raw counters and wall times are retained.

## Metadata lookup

Fresh process/application caches; filesystem caches are not flushed.

| Fixture | Pairs | Main (ms) | Migration (ms) | Speedup |
|---|---:|---:|---:|---:|
| lo-gl0 | 6 | 128.23 | 8.38 | 15.3× |
| lo-gl1 | 6 | 121.09 | 8.02 | 15.1× |
| gg-hhh | 6 | 125.48 | 2.58 | 48.6× |
| nlo-os | 6 | 2370.76 | 9.34 | 253.8× |

## Evaluator and result codecs

Each fresh process initializes and warms the evaluator before timing three batches (six in the synthetic controls). Codec measurements reuse prepared results and include the production representation and schema cache. Snapshot timing includes dense materialization where required.

Synthetic evaluator timings include GammaBoard's producer in unit_observables.rs. It currently constructs ObservableSample through a binary Serde round trip because no public typed constructor accepts prepared bin contributions. Dense synthetic evaluation therefore does not isolate the crate's accumulation kernel. Receiver merge measurements below reuse prepared results and exclude this construction cost; real GammaLoop timings use its production evaluation API.

| Fixture / path / output / batch | Pairs | Eval main → migration (ms) | Queue bytes main → migration | Encode main → migration (ms) | Decode main → migration (ms) | Merge main → migration (ms) |
|---|---:|---:|---:|---:|---:|---:|
| dense-full-b1024 | 3 | 82.163 → 496.443 | 75,285 → 67,788 | 0.829 → 0.840 | 0.514 → 0.510 | 0.084 → 0.084 |
| dense-full-b128 | 3 | 9.908 → 62.529 | 76,568 → 68,768 | 0.805 → 0.637 | 0.518 → 0.427 | 0.082 → 0.071 |
| dense-repeated-full-b1024 | 3 | 80.745 → 570.124 | 4,669 → 2,979 | 0.174 → 0.165 | 0.215 → 0.148 | 0.104 → 0.063 |
| dense-repeated-full-b128 | 3 | 10.902 → 56.849 | 5,073 → 2,814 | 0.182 → 0.159 | 0.173 → 0.144 | 0.092 → 0.060 |
| gg-hhh-native-full-b1024 | 3 | 174.735 → 175.599 | 1,217 → 1,277 | 0.037 → 0.039 | 0.041 → 0.036 | 0.006 → 0.005 |
| gg-hhh-native-full-b128 | 3 | 21.761 → 22.343 | 1,212 → 1,268 | 0.037 → 0.039 | 0.040 → 0.036 | 0.006 → 0.004 |
| gg-hhh-native-full-b8192 | 3 | 1433.753 → 1421.993 | 1,158 → 1,218 | 0.039 → 0.040 | 0.042 → 0.037 | 0.006 → 0.004 |
| gg-hhh-native-values-b1024 | 3 | 154.152 → 158.173 | 684 → 667 | 0.030 → 0.041 | 0.024 → 0.025 | 0.001 → 0.001 |
| gg-hhh-native-values-b128 | 3 | 19.485 → 20.329 | 683 → 663 | 0.030 → 0.040 | 0.024 → 0.023 | 0.001 → 0.001 |
| gg-hhh-native-values-b8192 | 3 | 1268.917 → 1275.923 | 655 → 637 | 0.030 → 0.041 | 0.024 → 0.023 | 0.001 → 0.001 |
| large-full-b1024 | 3 | 1742.249 → 44.171 | 497,289 → 309,306 | 7.598 → 4.479 | 4.942 → 2.896 | 2.248 → 0.958 |
| large-full-b128 | 3 | 223.602 → 7.802 | 45,772 → 28,702 | 1.666 → 0.722 | 1.728 → 0.507 | 2.413 → 0.224 |
| lo-gl0-binary-full-b1024 | 3 | 588.776 → 497.518 | 11,577 → 9,638 | 0.181 → 0.166 | 0.172 → 0.152 | 0.046 → 0.032 |
| lo-gl0-binary-full-b128 | 3 | 72.429 → 63.942 | 7,711 → 6,478 | 0.140 → 0.104 | 0.144 → 0.105 | 0.045 → 0.020 |
| lo-gl0-binary-full-b8192 | 3 | 4636.504 → 3870.838 | 12,741 → 10,931 | 0.183 → 0.123 | 0.177 → 0.123 | 0.048 → 0.023 |
| lo-gl0-binary-values-b1024 | 3 | 461.220 → 457.198 | 853 → 836 | 0.034 → 0.066 | 0.053 → 0.054 | 0.004 → 0.005 |
| lo-gl0-binary-values-b128 | 3 | 59.545 → 59.495 | 835 → 830 | 0.035 → 0.066 | 0.052 → 0.056 | 0.004 → 0.004 |
| lo-gl0-binary-values-b8192 | 3 | 3680.737 → 3846.785 | 853 → 835 | 0.034 → 0.066 | 0.052 → 0.056 | 0.004 → 0.005 |
| lo-gl0-native-full-b1024 | 3 | 561.405 → 534.704 | 11,576 → 9,639 | 0.170 → 0.116 | 0.151 → 0.120 | 0.042 → 0.022 |
| lo-gl0-native-full-b128 | 3 | 73.477 → 63.196 | 7,708 → 6,473 | 0.117 → 0.097 | 0.135 → 0.104 | 0.043 → 0.021 |
| lo-gl0-native-full-b8192 | 3 | 4809.781 → 4008.351 | 12,741 → 10,932 | 0.177 → 0.127 | 0.165 → 0.126 | 0.044 → 0.023 |
| lo-gl0-native-values-b1024 | 3 | 478.480 → 498.144 | 853 → 836 | 0.036 → 0.088 | 0.055 → 0.072 | 0.004 → 0.006 |
| lo-gl0-native-values-b128 | 3 | 58.554 → 58.830 | 835 → 830 | 0.036 → 0.066 | 0.057 → 0.056 | 0.004 → 0.005 |
| lo-gl0-native-values-b8192 | 3 | 3792.819 → 3705.844 | 853 → 835 | 0.035 → 0.067 | 0.056 → 0.057 | 0.004 → 0.004 |
| lo-gl1-native-full-b1024 | 3 | 407.712 → 347.145 | 12,637 → 10,582 | 0.156 → 0.113 | 0.141 → 0.101 | 0.040 → 0.018 |
| lo-gl1-native-full-b128 | 3 | 49.913 → 44.073 | 7,750 → 6,467 | 0.113 → 0.094 | 0.110 → 0.086 | 0.039 → 0.017 |
| lo-gl1-native-full-b8192 | 3 | 3245.612 → 2766.863 | 13,801 → 11,619 | 0.155 → 0.121 | 0.144 → 0.106 | 0.038 → 0.019 |
| lo-gl1-native-values-b1024 | 3 | 308.221 → 330.737 | 630 → 610 | 0.031 → 0.052 | 0.036 → 0.041 | 0.003 → 0.003 |
| lo-gl1-native-values-b128 | 3 | 38.398 → 41.005 | 621 → 609 | 0.030 → 0.052 | 0.036 → 0.039 | 0.003 → 0.003 |
| lo-gl1-native-values-b8192 | 3 | 2526.259 → 2611.752 | 627 → 607 | 0.031 → 0.052 | 0.035 → 0.039 | 0.003 → 0.003 |
| nlo-os-binary-full-b1024 | 3 | 1779.442 → 1637.867 | 19,272 → 16,354 | 0.247 → 0.170 | 0.251 → 0.203 | 0.050 → 0.041 |
| nlo-os-binary-full-b128 | 3 | 219.774 → 208.134 | 12,703 → 10,850 | 0.203 → 0.161 | 0.226 → 0.188 | 0.049 → 0.039 |
| nlo-os-binary-full-b8192 | 3 | 14813.808 → 14217.591 | 20,462 → 17,809 | 0.278 → 0.184 | 0.262 → 0.221 | 0.050 → 0.042 |
| nlo-os-binary-values-b1024 | 3 | 1578.767 → 1572.738 | 2,596 → 2,460 | 0.051 → 0.119 | 0.109 → 0.112 | 0.008 → 0.008 |
| nlo-os-binary-values-b128 | 3 | 191.577 → 198.555 | 2,477 → 2,388 | 0.053 → 0.118 | 0.105 → 0.113 | 0.008 → 0.008 |
| nlo-os-binary-values-b8192 | 3 | 12768.120 → 12765.348 | 2,600 → 2,468 | 0.054 → 0.117 | 0.107 → 0.109 | 0.008 → 0.008 |
| nlo-os-native-full-b1024 | 3 | 1672.944 → 1656.778 | 19,274 → 16,356 | 0.238 → 0.178 | 0.267 → 0.222 | 0.046 → 0.039 |
| nlo-os-native-full-b128 | 3 | 207.955 → 207.032 | 12,708 → 10,842 | 0.180 → 0.156 | 0.232 → 0.206 | 0.046 → 0.038 |
| nlo-os-native-full-b8192 | 3 | 13535.447 → 14062.498 | 20,462 → 17,812 | 0.250 → 0.203 | 0.263 → 0.233 | 0.047 → 0.042 |
| nlo-os-native-values-b1024 | 3 | 1592.290 → 1555.881 | 2,596 → 2,460 | 0.053 → 0.121 | 0.110 → 0.120 | 0.009 → 0.008 |
| nlo-os-native-values-b128 | 3 | 198.895 → 195.689 | 2,477 → 2,388 | 0.052 → 0.114 | 0.102 → 0.112 | 0.008 → 0.008 |
| nlo-os-native-values-b8192 | 3 | 13132.196 → 12840.614 | 2,600 → 2,468 | 0.053 → 0.116 | 0.105 → 0.114 | 0.008 → 0.008 |
| occupancy-full-b1024 | 3 | 1550.064 → 176.763 | 1,332,570 → 1,200,830 | 14.377 → 12.781 | 8.912 → 8.450 | 2.053 → 1.775 |
| occupancy-full-b128 | 3 | 216.656 → 28.699 | 1,100,752 → 992,984 | 12.740 → 9.872 | 7.965 → 7.669 | 2.374 → 1.896 |
| small-full-b1024 | 3 | 13.314 → 6.400 | 5,202 → 3,435 | 0.134 → 0.106 | 0.105 → 0.083 | 0.020 → 0.017 |
| small-full-b128 | 3 | 1.810 → 0.864 | 4,360 → 3,061 | 0.114 → 0.100 | 0.098 → 0.074 | 0.021 → 0.017 |
| small-values-b1024 | 3 | 0.217 → 0.228 | 542 → 529 | 0.038 → 0.057 | 0.035 → 0.030 | 0.002 → 0.002 |
| small-values-b128 | 3 | 0.031 → 0.032 | 483 → 466 | 0.036 → 0.053 | 0.033 → 0.029 | 0.002 → 0.002 |

## Prepared-result database loop

Saturated production input publication, claims, result encoding/submission and completed-result fetch. “Merge” adds ordered accumulator reduction. Model evaluation is excluded. Inputs are fixed synthetic 6D controls; result payloads come from the named physics/synthetic fixture. This uses eager store decoding, while the full-task matrix measures the runner’s actual asynchronous schedule. Prepared payloads repeat, so this is a warm-cache capacity control rather than a cold-disk bandwidth test.

| Payload / producers / merge | Pairs | Main batches/s | Migration batches/s | Paired throughput ratio (range) |
|---|---:|---:|---:|---:|
| dense-p1-merge0 | 3 | 214.0 | 250.4 | 0.966× (0.740–1.219) |
| dense-p1-merge1 | 3 | 245.9 | 269.5 | 1.090× (1.077–1.096) |
| dense-p8-merge0 | 3 | 297.6 | 313.2 | 1.052× (1.016–1.119) |
| dense-p8-merge1 | 3 | 302.5 | 320.4 | 1.075× (1.059–1.145) |
| dense-repeated-p1-merge0 | 3 | 588.7 | 622.0 | 1.075× (1.057–1.092) |
| dense-repeated-p1-merge1 | 3 | 573.9 | 562.5 | 1.018× (0.980–1.142) |
| dense-repeated-p8-merge0 | 3 | 532.0 | 555.3 | 1.066× (1.017–1.103) |
| dense-repeated-p8-merge1 | 3 | 526.0 | 548.0 | 0.990× (0.990–1.221) |
| large-p1-merge0 | 3 | 48.9 | 81.0 | 1.560× (1.490–1.670) |
| large-p1-merge1 | 3 | 42.8 | 69.7 | 1.557× (1.425–2.096) |
| large-p8-merge0 | 3 | 72.3 | 113.0 | 1.572× (1.498–1.575) |
| large-p8-merge1 | 3 | 71.6 | 113.6 | 1.665× (1.525–1.938) |
| nlo-full-p1-merge0 | 3 | 502.9 | 519.9 | 1.034× (0.935–1.072) |
| nlo-full-p1-merge1 | 3 | 379.2 | 449.9 | 1.187× (1.170–1.191) |
| nlo-full-p8-merge0 | 3 | 374.0 | 482.3 | 1.248× (0.979–1.322) |
| nlo-full-p8-merge1 | 3 | 410.0 | 455.5 | 1.023× (0.993–1.111) |
| nlo-values-p1-merge0 | 3 | 583.8 | 577.1 | 0.940× (0.851–0.988) |
| nlo-values-p1-merge1 | 3 | 580.2 | 597.2 | 1.024× (0.948–1.139) |
| nlo-values-p8-merge0 | 3 | 526.0 | 516.5 | 0.961× (0.938–1.043) |
| nlo-values-p8-merge1 | 3 | 487.1 | 504.2 | 0.972× (0.910–1.043) |
| occupancy-p1-merge0 | 3 | 23.6 | 28.1 | 1.147× (1.096–1.238) |
| occupancy-p1-merge1 | 3 | 22.9 | 25.9 | 1.131× (1.088–1.168) |
| occupancy-p8-merge0 | 3 | 30.2 | 35.8 | 1.198× (1.064–1.206) |
| occupancy-p8-merge1 | 3 | 31.7 | 35.1 | 1.108× (0.930–1.214) |
| small-p1-merge0 | 3 | 664.6 | 668.5 | 1.011× (0.970–1.011) |
| small-p1-merge1 | 3 | 568.4 | 573.6 | 1.039× (0.992–1.050) |
| small-p8-merge0 | 3 | 540.5 | 538.5 | 1.025× (0.954–1.034) |
| small-p8-merge1 | 3 | 446.9 | 491.3 | 1.087× (0.994–1.099) |

## Result and Observables API

Initial reads follow the first controller publication in a fresh private service/database. These endpoints format published output rather than caching entire HTTP responses. Campaign reduction caches remain intact for unchanged and changed-data tests; their initial build and incremental controller timings are recorded separately. Regular fixtures use independent runs. Changed reload updates active children and active regular fixtures; transition marks them inactive. Restart retains durable data and reductions. Times include HTTP response transfer; client JSON parsing/rendering and counter reads are excluded. Filesystem caches are not flushed.

Per-request service CPU, endpoint RSS observations and PostgreSQL statement counters are in [readout-requests.csv](readout-requests.csv). CPU counters have operating-system tick resolution; RSS values are observations, not sampled peaks. SQL counters cover the private database during the request and exclude the counter query itself. Regular active/inactive rows pool the equivalent standalone fixtures within each trial.

| Fixture / view / children / phase / section | Pairs | Main (ms) | Migration (ms) | Latency ratio |
|---|---:|---:|---:|---:|
| large / campaign / 10 total, 0 active / changed / observables | 3 | 505.542 | 483.064 | 1.047× |
| large / campaign / 10 total, 0 active / changed / result | 3 | 250.680 | 271.754 | 0.922× |
| large / campaign / 10 total, 0 active / initial / observables | 3 | 671.771 | 660.276 | 1.017× |
| large / campaign / 10 total, 0 active / initial / result | 3 | 465.039 | 423.199 | 1.099× |
| large / campaign / 10 total, 0 active / restart / observables | 3 | 750.880 | 791.294 | 0.949× |
| large / campaign / 10 total, 0 active / restart / result | 3 | 394.535 | 375.227 | 1.051× |
| large / campaign / 10 total, 0 active / transition / observables | 3 | 511.268 | 641.051 | 0.798× |
| large / campaign / 10 total, 0 active / transition / result | 3 | 293.170 | 272.961 | 1.074× |
| large / campaign / 10 total, 0 active / unchanged / observables | 3 | 507.661 | 483.823 | 1.049× |
| large / campaign / 10 total, 0 active / unchanged / result | 3 | 232.610 | 243.759 | 0.954× |
| large / campaign / 10 total, 4 active / changed / observables | 3 | 501.634 | 602.243 | 0.833× |
| large / campaign / 10 total, 4 active / changed / result | 3 | 274.572 | 274.057 | 1.002× |
| large / campaign / 10 total, 4 active / initial / observables | 3 | 620.183 | 543.409 | 1.141× |
| large / campaign / 10 total, 4 active / initial / result | 3 | 249.963 | 282.065 | 0.886× |
| large / campaign / 10 total, 4 active / restart / observables | 3 | 761.574 | 585.889 | 1.300× |
| large / campaign / 10 total, 4 active / restart / result | 3 | 292.208 | 303.831 | 0.962× |
| large / campaign / 10 total, 4 active / transition / observables | 3 | 539.554 | 629.679 | 0.857× |
| large / campaign / 10 total, 4 active / transition / result | 3 | 246.121 | 292.171 | 0.842× |
| large / campaign / 10 total, 4 active / unchanged / observables | 3 | 567.380 | 519.953 | 1.091× |
| large / campaign / 10 total, 4 active / unchanged / result | 3 | 232.732 | 237.288 | 0.981× |
| large / regular / active / changed / observables | 3 | 741.178 | 812.028 | 0.913× |
| large / regular / active / changed / result | 3 | 14.303 | 10.694 | 1.337× |
| large / regular / active / initial / observables | 3 | 974.523 | 814.251 | 1.197× |
| large / regular / active / initial / result | 3 | 13.383 | 11.944 | 1.120× |
| large / regular / active / restart / observables | 3 | 653.192 | 643.828 | 1.015× |
| large / regular / active / restart / result | 3 | 12.583 | 15.599 | 0.807× |
| large / regular / active / transition / observables | 3 | 548.452 | 585.717 | 0.936× |
| large / regular / active / transition / result | 3 | 14.067 | 9.155 | 1.536× |
| large / regular / active / unchanged / observables | 3 | 741.655 | 698.161 | 1.062× |
| large / regular / active / unchanged / result | 3 | 9.914 | 8.891 | 1.115× |
| large / regular / inactive / changed / observables | 3 | 520.927 | 568.159 | 0.917× |
| large / regular / inactive / changed / result | 3 | 13.880 | 10.472 | 1.325× |
| large / regular / inactive / initial / observables | 3 | 583.493 | 649.271 | 0.899× |
| large / regular / inactive / initial / result | 3 | 16.234 | 14.283 | 1.137× |
| large / regular / inactive / restart / observables | 3 | 633.244 | 670.423 | 0.945× |
| large / regular / inactive / restart / result | 3 | 21.231 | 14.895 | 1.425× |
| large / regular / inactive / transition / observables | 3 | 548.486 | 642.189 | 0.854× |
| large / regular / inactive / transition / result | 3 | 9.669 | 10.638 | 0.909× |
| large / regular / inactive / unchanged / observables | 3 | 554.124 | 519.595 | 1.066× |
| large / regular / inactive / unchanged / result | 3 | 8.504 | 8.017 | 1.061× |
| nlo-os / campaign / 10 total, 0 active / changed / observables | 3 | 17.697 | 25.842 | 0.685× |
| nlo-os / campaign / 10 total, 0 active / changed / result | 3 | 12.566 | 14.486 | 0.867× |
| nlo-os / campaign / 10 total, 0 active / initial / observables | 3 | 24.917 | 29.350 | 0.849× |
| nlo-os / campaign / 10 total, 0 active / initial / result | 3 | 59.157 | 41.500 | 1.425× |
| nlo-os / campaign / 10 total, 0 active / restart / observables | 3 | 58.144 | 29.247 | 1.988× |
| nlo-os / campaign / 10 total, 0 active / restart / result | 3 | 25.461 | 28.554 | 0.892× |
| nlo-os / campaign / 10 total, 0 active / transition / observables | 3 | 18.996 | 19.233 | 0.988× |
| nlo-os / campaign / 10 total, 0 active / transition / result | 3 | 13.378 | 13.252 | 1.010× |
| nlo-os / campaign / 10 total, 0 active / unchanged / observables | 3 | 18.414 | 18.868 | 0.976× |
| nlo-os / campaign / 10 total, 0 active / unchanged / result | 3 | 13.014 | 13.655 | 0.953× |
| nlo-os / campaign / 10 total, 4 active / changed / observables | 3 | 18.124 | 23.250 | 0.780× |
| nlo-os / campaign / 10 total, 4 active / changed / result | 3 | 12.733 | 13.609 | 0.936× |
| nlo-os / campaign / 10 total, 4 active / initial / observables | 3 | 21.053 | 24.275 | 0.867× |
| nlo-os / campaign / 10 total, 4 active / initial / result | 3 | 14.497 | 18.852 | 0.769× |
| nlo-os / campaign / 10 total, 4 active / restart / observables | 3 | 22.722 | 23.510 | 0.966× |
| nlo-os / campaign / 10 total, 4 active / restart / result | 3 | 20.422 | 16.216 | 1.259× |
| nlo-os / campaign / 10 total, 4 active / transition / observables | 3 | 17.638 | 19.413 | 0.909× |
| nlo-os / campaign / 10 total, 4 active / transition / result | 3 | 13.390 | 13.771 | 0.972× |
| nlo-os / campaign / 10 total, 4 active / unchanged / observables | 3 | 18.070 | 20.197 | 0.895× |
| nlo-os / campaign / 10 total, 4 active / unchanged / result | 3 | 13.728 | 17.610 | 0.780× |
| nlo-os / campaign / 50 total, 0 active / changed / observables | 3 | 20.235 | 20.474 | 0.988× |
| nlo-os / campaign / 50 total, 0 active / changed / result | 3 | 15.839 | 15.302 | 1.035× |
| nlo-os / campaign / 50 total, 0 active / initial / observables | 3 | 23.653 | 33.065 | 0.715× |
| nlo-os / campaign / 50 total, 0 active / initial / result | 3 | 21.585 | 19.342 | 1.116× |
| nlo-os / campaign / 50 total, 0 active / restart / observables | 3 | 29.229 | 27.019 | 1.082× |
| nlo-os / campaign / 50 total, 0 active / restart / result | 3 | 16.624 | 18.656 | 0.891× |
| nlo-os / campaign / 50 total, 0 active / transition / observables | 3 | 20.291 | 21.593 | 0.940× |
| nlo-os / campaign / 50 total, 0 active / transition / result | 3 | 15.737 | 16.825 | 0.935× |
| nlo-os / campaign / 50 total, 0 active / unchanged / observables | 3 | 22.317 | 22.375 | 0.997× |
| nlo-os / campaign / 50 total, 0 active / unchanged / result | 3 | 16.536 | 21.692 | 0.762× |
| nlo-os / campaign / 50 total, 4 active / changed / observables | 3 | 20.781 | 23.041 | 0.902× |
| nlo-os / campaign / 50 total, 4 active / changed / result | 3 | 15.270 | 15.871 | 0.962× |
| nlo-os / campaign / 50 total, 4 active / initial / observables | 3 | 21.797 | 25.147 | 0.867× |
| nlo-os / campaign / 50 total, 4 active / initial / result | 3 | 19.478 | 19.998 | 0.974× |
| nlo-os / campaign / 50 total, 4 active / restart / observables | 3 | 21.788 | 22.715 | 0.959× |
| nlo-os / campaign / 50 total, 4 active / restart / result | 3 | 18.129 | 18.568 | 0.976× |
| nlo-os / campaign / 50 total, 4 active / transition / observables | 3 | 20.135 | 20.544 | 0.980× |
| nlo-os / campaign / 50 total, 4 active / transition / result | 3 | 15.903 | 15.805 | 1.006× |
| nlo-os / campaign / 50 total, 4 active / unchanged / observables | 3 | 20.625 | 21.964 | 0.939× |
| nlo-os / campaign / 50 total, 4 active / unchanged / result | 3 | 16.395 | 17.307 | 0.947× |
| nlo-os / regular / active / changed / observables | 3 | 24.217 | 29.410 | 0.823× |
| nlo-os / regular / active / changed / result | 3 | 6.270 | 6.738 | 0.931× |
| nlo-os / regular / active / initial / observables | 3 | 26.159 | 35.645 | 0.734× |
| nlo-os / regular / active / initial / result | 3 | 8.726 | 10.338 | 0.844× |
| nlo-os / regular / active / restart / observables | 3 | 22.487 | 25.980 | 0.866× |
| nlo-os / regular / active / restart / result | 3 | 8.099 | 8.632 | 0.938× |
| nlo-os / regular / active / transition / observables | 3 | 18.212 | 21.093 | 0.863× |
| nlo-os / regular / active / transition / result | 3 | 5.708 | 6.403 | 0.892× |
| nlo-os / regular / active / unchanged / observables | 3 | 23.321 | 29.409 | 0.793× |
| nlo-os / regular / active / unchanged / result | 3 | 7.177 | 7.865 | 0.912× |
| nlo-os / regular / inactive / changed / observables | 3 | 17.650 | 23.590 | 0.748× |
| nlo-os / regular / inactive / changed / result | 3 | 6.967 | 6.949 | 1.003× |
| nlo-os / regular / inactive / initial / observables | 3 | 24.938 | 30.730 | 0.812× |
| nlo-os / regular / inactive / initial / result | 3 | 10.787 | 15.360 | 0.702× |
| nlo-os / regular / inactive / restart / observables | 3 | 21.652 | 27.087 | 0.799× |
| nlo-os / regular / inactive / restart / result | 3 | 9.883 | 9.603 | 1.029× |
| nlo-os / regular / inactive / transition / observables | 3 | 18.675 | 29.543 | 0.632× |
| nlo-os / regular / inactive / transition / result | 3 | 5.739 | 7.374 | 0.778× |
| nlo-os / regular / inactive / unchanged / observables | 3 | 18.328 | 23.290 | 0.787× |
| nlo-os / regular / inactive / unchanged / result | 3 | 6.242 | 6.903 | 0.904× |

## Campaign capacity failures

The unchanged workload exceeded PostgreSQL's 268,435,455-byte JSONB array-element limit during campaign publication. The failing statement batches reduction nodes through jsonb_to_recordset in GammaBoard; this is not an observables-crate limit. No latency or speedup is reported for those campaign views. Independent regular views and smaller campaigns still run. Identical later repetitions of this deterministic capacity failure are recorded rather than retried.

| Arm | Fixture | Total / active children | Evidence |
|---|---|---:|---|
| main | large | 50 / 0 | [initial](failures/hepkit-pipeline-20261207-retained-interrupted-attempts-readout-capacity-main-large-r0-initial-50-0-controller.log.txt) |
| main | large | 50 / 4 | [initial](failures/main-readout-large-r0-initial-50-4-controller.log.txt) |
| candidate | large | 50 / 0 | [initial](failures/candidate-readout-large-r0-initial-50-0-controller.log.txt) |
| candidate | large | 50 / 4 | [initial](failures/candidate-readout-large-r0-initial-50-4-controller.log.txt) |

## Synthetic sample construction

Batch size 1,024. Producer-only calls emit samples without host accumulation; full calls also reduce the batch. Each repetition has one warmed producer call and six full calls. Medians below are separate observations, not an exact subtraction-based profile. The migration producer uses a binary Serde round trip to construct ObservableSample; the host also rebuilds bin maps through combine_same_draw with a single input before accumulation. These adapter costs must be distinguished from the crate kernel. Typed construction and allocation-free sample validation are requested separately from retained-receiver merging.

| Control | Pairs | Producer main → migration (ms) | Full evaluator main → migration (ms) |
|---|---:|---:|---:|
| small | 3 | 6.743 → 1.931 | 13.314 → 6.400 |
| large | 3 | 601.379 → 10.546 | 1742.249 → 44.171 |
| occupancy | 3 | 594.752 → 56.367 | 1550.064 → 176.763 |
| dense | 3 | 46.238 → 181.990 | 82.163 → 496.443 |
| dense-repeated | 3 | 40.343 → 165.372 | 80.745 → 570.124 |

## Campaign publication

Each measurement constructs a fresh controller runner in a separate helper process. Initial ticks build the durable reduction; changed ticks update publications of active children; transition ticks mark them inactive. Durable reduction state survives between ticks. These are not measurements of a continuously warm controller process. Tick time excludes helper process startup; wall time includes it. HTTP rendering is measured separately.

| Fixture / phase / total / active | Pairs | Tick main → migration (ms) | Helper wall main → migration (ms) |
|---|---:|---:|---:|
| large / changed / 10 / 0 | 3 | 695.471 → 1014.283 | 760.438 → 1120.595 |
| large / changed / 10 / 4 | 3 | 20478.309 → 19974.793 | 20629.595 → 20136.949 |
| large / initial / 10 / 0 | 3 | 34117.447 → 32240.023 | 34442.944 → 32444.191 |
| large / initial / 10 / 4 | 3 | 31918.843 → 30554.566 | 32151.890 → 30795.992 |
| large / transition / 10 / 0 | 3 | 716.232 → 834.511 | 794.464 → 919.141 |
| large / transition / 10 / 4 | 3 | 21406.073 → 25808.619 | 21559.503 → 25951.931 |
| nlo-os / changed / 10 / 0 | 3 | 36.174 → 38.317 | 55.674 → 58.848 |
| nlo-os / changed / 10 / 4 | 3 | 462.853 → 520.424 | 481.367 → 546.009 |
| nlo-os / changed / 50 / 0 | 3 | 43.840 → 42.752 | 64.225 → 67.111 |
| nlo-os / changed / 50 / 4 | 3 | 426.971 → 490.449 | 450.697 → 512.836 |
| nlo-os / initial / 10 / 0 | 3 | 851.010 → 973.339 | 887.620 → 995.199 |
| nlo-os / initial / 10 / 4 | 3 | 808.784 → 831.185 | 831.400 → 854.394 |
| nlo-os / initial / 50 / 0 | 3 | 3307.525 → 3741.329 | 3339.247 → 3772.646 |
| nlo-os / initial / 50 / 4 | 3 | 3229.052 → 3583.464 | 3261.550 → 3624.423 |
| nlo-os / transition / 10 / 0 | 3 | 61.499 → 34.026 | 80.405 → 54.487 |
| nlo-os / transition / 10 / 4 | 3 | 513.356 → 565.210 | 532.866 → 584.768 |
| nlo-os / transition / 50 / 0 | 3 | 44.095 → 49.683 | 67.306 → 70.741 |
| nlo-os / transition / 50 / 4 | 3 | 490.060 → 522.159 | 510.985 → 546.781 |

## Checkpoint saves

Direct checkpoint status timestamps, from save_started_at to saved_at. These include snapshot preparation and persistence. The periodic control uses a 20,000-sample interval in a 5,000-sample feedback window; verification checks matching draw boundaries. Automatic packet plans can vary between checkpoint-enabled and disabled tasks, so their total-time difference is not a pure checkpoint-cost measurement.

| Arm / trigger | Saves | Sample boundaries | Median save (ms) | Observed range (ms) |
|---|---:|---|---:|---:|
| candidate / initial | 3 | 0 | 5.98 | 5.21–13.97 |
| candidate / periodic | 12 | 20,000, 40,000, 60,000, 80,000 | 169.39 | 102.11–199.01 |
| candidate / stage | 3 | 100,000 | 139.22 | 126.24–151.17 |
| main / initial | 3 | 0 | 10.95 | 10.05–23.50 |
| main / periodic | 12 | 20,000, 40,000, 60,000, 80,000 | 176.38 | 151.58–304.22 |
| main / stage | 3 | 100,000 | 161.88 | 135.57–231.78 |

## Process-evaluator wire

Actual negotiated binary responses, including frame headers. First and reused definitions are separate. These are byte counts, not pipe-latency measurements; the complete binary-evaluator timings above include both sides of the adapter.

| Fixture / arm / output | First response bytes | Reused response bytes | Request bytes |
|---|---:|---:|---:|
| lo-gl0 / main / values | 16,508 | 16,508 | 65,796 |
| lo-gl0 / main / full | 1,850,008 | 1,613,050 | 65,793 |
| nlo-os / main / values | 16,508 | 16,508 | 90,372 |
| nlo-os / main / full | 2,508,970 | 2,271,994 | 90,369 |
| lo-gl0 / candidate / values | 16,508 | 16,508 | 65,796 |
| lo-gl0 / candidate / full | 568,576 | 562,794 | 74,011 |
| nlo-os / candidate / values | 16,508 | 16,508 | 90,372 |
| nlo-os / candidate / full | 811,303 | 787,208 | 98,587 |

Values-only requests were also checked to contain no observable payload. Upstream event counters from a separate 16-point diagnostic request are retained in each wire JSON; omitting observable output does not imply that all event construction is skipped.

## Pre-encoded database storage

Warm-cache COPY followed by ordered SELECT of the actual compressed result bytes. Encoding, decoding, fencing and scheduler work are excluded; client transport is included. This isolates storage traffic and does not predict complete-task throughput.

| Payload | Pairs | Main → migration rows/s | Paired ratio (range) | Bytes/row main → migration | WAL/row main → migration |
|---|---:|---:|---:|---:|---:|
| dense | 3 | 509.2 → 569.5 | 1.130× (0.992–1.191) | 75,285 → 67,788 | 80,756 → 72,711 |
| dense-repeated | 3 | 8,599.3 → 15,255.8 | 1.774× (1.702–1.860) | 4,669 → 2,979 | 5,198 → 3,372 |
| large | 3 | 71.5 → 125.0 | 1.702× (1.669–1.809) | 497,289 → 309,306 | 532,449 → 331,267 |
| nlo-full | 3 | 2,294.2 → 2,868.7 | 1.187× (1.123–1.290) | 19,274 → 16,356 | 20,814 → 17,737 |
| nlo-values | 3 | 15,072.9 → 17,831.8 | 1.055× (1.029–1.389) | 2,596 → 2,460 | 2,987 → 2,850 |
| occupancy | 3 | 28.1 → 31.4 | 1.115× (1.043–1.140) | 1,332,570 → 1,200,830 | 1,426,607 → 1,285,545 |
| small | 3 | 8,724.8 → 13,187.3 | 1.484× (1.443–1.511) | 5,202 → 3,435 | 5,736 → 3,831 |

## Covariance and exact rebinning (migration only)

65,536 prepared draws fill two adjacent bins with correlated signed contributions. The input is identical across covariance modes. Exact factor-two rebinned sums and second moments are checked; without covariance, requesting exact rebinning must fail. Main has no equivalent statistics, so no main/migration speedup is claimed.

| Bins / mode | Repeats | Accumulate (ms) | Encode (ms) | Merge (ms) | Snapshot (ms) | Rebin (ms) | Delta bytes | Snapshot JSON bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 128 / {"max_bin_distance": 1, "type": "banded"} | 3 | 30.459 | 0.010 | 0.007 | 0.011 | 0.023 | 3,402 | 24,026 |
| 128 / {"type": "dyadic"} | 3 | 65.619 | 0.010 | 0.007 | 0.007 | 0.027 | 3,905 | 28,351 |
| 128 / {"type": "full"} | 3 | 30.274 | 0.010 | 0.007 | 0.119 | 0.092 | 3,402 | 238,686 |
| 128 / {"type": "none"} | 3 | 24.521 | 0.009 | 0.005 | 0.015 | 0.003 | 2,762 | 20,648 |
| 1024 / {"max_bin_distance": 1, "type": "banded"} | 3 | 32.473 | 0.045 | 0.030 | 0.123 | 0.103 | 27,746 | 180,880 |
| 1024 / {"type": "dyadic"} | 3 | 84.836 | 0.044 | 0.030 | 0.092 | 0.441 | 31,833 | 217,125 |
| 1024 / {"type": "full"} | 3 | 32.659 | 0.043 | 0.052 | 6.623 | 4.408 | 27,746 | 13,825,684 |
| 1024 / {"type": "none"} | 3 | 24.782 | 0.035 | 0.020 | 0.091 | 0.013 | 21,078 | 154,718 |

## Scope and reproducibility

Each complete-task pair uses the same cores, selected before its first arm from current host load; `affinities/` records the selection. Microbenchmarks use the manifest's fixed core. Affinity does not reserve this shared host. Values-only production requests omit details and diagnostics as well as observable output; the separately recorded `selected_outputs` timings hold those channels off while toggling observables. Added covariance/provenance fields are not treated as scientific disagreements.

`manifest.json` records binary/state/input hashes and CPU selection. Trial folders retain cards, worker logs, task output, telemetry, process-tree CPU/RSS samples, database counters and cleanup receipts. Initial and final checkpoints are included in normal task time; periodic checkpoints are disabled in primary cases. Fixed-packet and automatic batching cases are reported separately.

Raw measurements and failures live beside this report. A missing completion marker means a stage is unfinished; it does not imply a passing result.
