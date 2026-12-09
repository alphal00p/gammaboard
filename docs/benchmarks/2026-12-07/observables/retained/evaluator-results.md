<!-- Historical report; revisions and timings are unchanged. Detailed raw files are archived locally. -->
# Completed evaluator and result-codec screen

36 conditions currently have 108 main/migration pairs in total; the target is three pairs per condition. Each process records three warmed batch calls; the batch-call median is the observation used in the paired comparison. Metadata targets six process pairs per fixture. Synthetic controls, database throughput and complete-task results are separate stages.

Main `7cfb6187` / GammaLoop `00d7f4c9` versus migration `530278c2 + retained receivers` / GammaLoop `9e4021da`, release builds with GammaLoop and Symbolica. NLO is **GL02 only**, selected by `graph_groups = [1]`, with all four channels. Both versions replay identical coordinates, discrete choices and weights.

## Results at a glance

At batch size 1,024, the warmed **full-output** path gives the following paired throughput ratios. These are evaluator-plus-worker-reduction measurements, without the database. A ratio above 1 favors the migration.

| Fixture / execution | Main batch (ms) | Migration batch (ms) | Median paired speedup | Paired range |
|---|---:|---:|---:|---:|
| gg-hhh-native | 174.74 | 175.60 | 0.997× | 0.995–1.007 |
| lo-gl0-binary | 588.78 | 497.52 | 1.183× | 1.162–1.189 |
| lo-gl0-native | 561.41 | 534.70 | 1.109× | 1.045–1.126 |
| lo-gl1-native | 407.71 | 347.15 | 1.177× | 1.116–1.178 |
| nlo-os-binary | 1779.44 | 1637.87 | 1.076× | 0.983–1.210 |
| nlo-os-native | 1672.94 | 1656.78 | 1.014× | 0.991–1.016 |

Small differences need to be assessed against the observed spread. The tables retain every pair rather than selecting the fastest run. Values-only and full-output requests are shown separately below.

At batch size 1,024, full-result receiver merge cost is 0.44–0.85× main across these conditions (lower is better). These isolated costs must be assessed alongside database and complete-task throughput.

## Metadata discovery and evaluator initialization

Metadata lookup uses the application’s descriptor-discovery path in a fresh process. The second lookup in that same process is also recorded. Filesystem caches are warm and are never flushed. Initialization below is a **full evaluator build**, a separate operation that still loads the physics state.

The metadata measurements use the native GammaLoop configuration. The process-evaluator cases use the normal worker initialization protocol; this table does not claim a cheap metadata-only process RPC.

| Fixture | Pairs | Metadata main (ms) | Migration (ms) | Median paired speedup | Warm same-process main → migration (ms) |
|---|---:|---:|---:|---:|---:|
| lo-gl0 | 6 | 128.225 | 8.376 | 15.0× | 2.0654 → 1.9503 |
| lo-gl1 | 6 | 121.085 | 8.021 | 15.1× | 2.0663 → 1.8372 |
| gg-hhh | 6 | 125.483 | 2.582 | 48.0× | 1.0819 → 0.5026 |
| nlo-os | 6 | 2370.757 | 9.342 | 247.5× | 6.3651 → 1.9875 |

The final three metadata pairs also record exact process CPU and peak RSS via `wait4`. These cover the complete helper lifetime (including both descriptor lookups and process startup), rather than only the first timed lookup. Peak RSS is a process high-water mark, not whole-host memory.

| Fixture | CPU pairs | CPU main → migration (ms) | Peak RSS main → migration (MiB) |
|---|---:|---:|---:|
| lo-gl0 | 3 | 132.01 → 17.13 | 30.12 → 18.03 |
| lo-gl1 | 3 | 129.33 → 16.82 | 30.11 → 18.03 |
| gg-hhh | 3 | 131.63 → 9.94 | 45.19 → 18.03 |
| nlo-os | 3 | 2232.98 → 18.40 | 1054.24 → 18.03 |

| Fixture / execution | Build pairs | Full build main (ms) | Migration (ms) | Median paired build speedup |
|---|---:|---:|---:|---:|
| gg-hhh-native | 18 | 116.73 | 124.79 | 0.940× |
| lo-gl0-binary | 18 | 130.26 | 133.12 | 1.029× |
| lo-gl0-native | 18 | 119.89 | 115.96 | 1.034× |
| lo-gl1-native | 18 | 115.83 | 108.31 | 1.078× |
| nlo-os-binary | 18 | 2255.54 | 2334.24 | 0.970× |
| nlo-os-native | 18 | 1968.77 | 2314.36 | 0.962× |

## All warmed evaluator conditions

Absolute times are medians of the three process observations. Speedup is the median of **paired** main/migration time ratios, so it need not equal the ratio of the two displayed absolute medians. The range spans those three ratios; it is not a confidence interval. Values-only requests carry no observable output. Full production requests also include details/diagnostics, so full minus values is not solely histogram cost.

| Case | Main (ms/batch) | Migration (ms/batch) | Median paired speedup | Paired range |
|---|---:|---:|---:|---:|
| gg-hhh-native-full-b1024 | 174.735 | 175.599 | 0.997× | 0.995–1.007 |
| gg-hhh-native-full-b128 | 21.761 | 22.343 | 0.974× | 0.972–0.974 |
| gg-hhh-native-full-b8192 | 1433.753 | 1421.993 | 1.008× | 1.000–1.030 |
| gg-hhh-native-values-b1024 | 154.152 | 158.173 | 0.981× | 0.974–1.008 |
| gg-hhh-native-values-b128 | 19.485 | 20.329 | 0.958× | 0.928–1.020 |
| gg-hhh-native-values-b8192 | 1268.917 | 1275.923 | 0.995× | 0.990–0.997 |
| lo-gl0-binary-full-b1024 | 588.776 | 497.518 | 1.183× | 1.162–1.189 |
| lo-gl0-binary-full-b128 | 72.429 | 63.942 | 1.129× | 1.129–1.133 |
| lo-gl0-binary-full-b8192 | 4636.504 | 3870.838 | 1.163× | 1.158–1.198 |
| lo-gl0-binary-values-b1024 | 461.220 | 457.198 | 1.002× | 0.991–1.009 |
| lo-gl0-binary-values-b128 | 59.545 | 59.495 | 0.993× | 0.981–1.001 |
| lo-gl0-binary-values-b8192 | 3680.737 | 3846.785 | 0.997× | 0.949–0.999 |
| lo-gl0-native-full-b1024 | 561.405 | 534.704 | 1.109× | 1.045–1.126 |
| lo-gl0-native-full-b128 | 73.477 | 63.196 | 1.114× | 1.087–1.188 |
| lo-gl0-native-full-b8192 | 4809.781 | 4008.351 | 1.135× | 1.127–1.231 |
| lo-gl0-native-values-b1024 | 478.480 | 498.144 | 1.016× | 0.961–1.025 |
| lo-gl0-native-values-b128 | 58.554 | 58.830 | 1.001× | 0.991–1.038 |
| lo-gl0-native-values-b8192 | 3792.819 | 3705.844 | 1.023× | 1.003–1.032 |
| lo-gl1-native-full-b1024 | 407.712 | 347.145 | 1.177× | 1.116–1.178 |
| lo-gl1-native-full-b128 | 49.913 | 44.073 | 1.132× | 1.091–1.156 |
| lo-gl1-native-full-b8192 | 3245.612 | 2766.863 | 1.173× | 1.155–1.185 |
| lo-gl1-native-values-b1024 | 308.221 | 330.737 | 0.926× | 0.915–0.963 |
| lo-gl1-native-values-b128 | 38.398 | 41.005 | 0.942× | 0.923–0.947 |
| lo-gl1-native-values-b8192 | 2526.259 | 2611.752 | 0.944× | 0.936–0.992 |
| nlo-os-binary-full-b1024 | 1779.442 | 1637.867 | 1.076× | 0.983–1.210 |
| nlo-os-binary-full-b128 | 219.774 | 208.134 | 1.090× | 1.042–1.092 |
| nlo-os-binary-full-b8192 | 14813.808 | 14217.591 | 1.042× | 0.696–1.159 |
| nlo-os-binary-values-b1024 | 1578.767 | 1572.738 | 1.012× | 0.992–1.017 |
| nlo-os-binary-values-b128 | 191.577 | 198.555 | 0.965× | 0.963–1.012 |
| nlo-os-binary-values-b8192 | 12768.120 | 12765.348 | 0.991× | 0.703–1.040 |
| nlo-os-native-full-b1024 | 1672.944 | 1656.778 | 1.014× | 0.991–1.016 |
| nlo-os-native-full-b128 | 207.955 | 207.032 | 0.994× | 0.988–1.004 |
| nlo-os-native-full-b8192 | 13535.447 | 14062.498 | 0.963× | 0.937–1.071 |
| nlo-os-native-values-b1024 | 1592.290 | 1555.881 | 1.023× | 1.020–1.027 |
| nlo-os-native-values-b128 | 198.895 | 195.689 | 1.008× | 0.994–1.309 |
| nlo-os-native-values-b8192 | 13132.196 | 12840.614 | 1.023× | 0.980–1.079 |

### Regression screen

The predeclared screen is a median paired wall-time increase above 5%. “All slower” means all three pairs have a slowdown; this is still a short screen on a shared host, not proof of a stable production regression.

| Case | Median migration wall-time change | All three pairs slower? | Paired speedup range |
|---|---:|---|---:|
| lo-gl1-native-values-b1024 | +8.0% | Yes | 0.915–0.963 |
| lo-gl1-native-values-b128 | +6.2% | Yes | 0.923–0.947 |
| lo-gl1-native-values-b8192 | +5.9% | Yes | 0.936–0.992 |

## First batch, shared definitions and queue payloads

The first batch includes cold evaluator/binary-schema behavior after construction. Queue bytes below are the **compressed worker-result accumulator**, not process-evaluator pipe bytes. Shared definitions are stored/cached separately; their size is a one-time layout cost. First encode includes construction of that queue schema; warmed encode reuses it. First shared-schema decoding itself was not separately timed.

| Case | First batch main → migration (ms) | Queue bytes main → migration | Shared schema bytes main → migration | First encode main → migration (ms) |
|---|---:|---:|---:|---:|
| gg-hhh-native-full-b1024 | 176.221 → 177.713 | 1,217 → 1,277 | 810 → 2,190 | 0.206 → 0.160 |
| gg-hhh-native-full-b128 | 22.099 → 22.945 | 1,212 → 1,268 | 810 → 2,190 | 0.180 → 0.166 |
| gg-hhh-native-full-b8192 | 1392.186 → 1435.543 | 1,158 → 1,218 | 810 → 2,190 | 0.308 → 0.272 |
| gg-hhh-native-values-b1024 | 153.350 → 160.654 | 684 → 667 | 0 → 0 | 0.109 → 0.151 |
| gg-hhh-native-values-b128 | 19.454 → 20.678 | 683 → 663 | 0 → 0 | 0.118 → 0.147 |
| gg-hhh-native-values-b8192 | 1224.215 → 1310.690 | 655 → 637 | 0 → 0 | 0.222 → 0.240 |
| lo-gl0-binary-full-b1024 | 584.481 → 499.544 | 11,577 → 9,638 | 13,219 → 5,761 | 0.868 → 0.398 |
| lo-gl0-binary-full-b128 | 77.212 → 64.458 | 7,711 → 6,478 | 13,219 → 5,761 | 0.707 → 0.353 |
| lo-gl0-binary-full-b8192 | 4632.015 → 5657.558 | 12,741 → 10,931 | 13,219 → 5,761 | 0.825 → 0.271 |
| lo-gl0-binary-values-b1024 | 456.298 → 461.614 | 853 → 836 | 0 → 0 | 0.155 → 0.245 |
| lo-gl0-binary-values-b128 | 70.215 → 65.394 | 835 → 830 | 0 → 0 | 0.130 → 0.247 |
| lo-gl0-binary-values-b8192 | 4313.845 → 3719.458 | 853 → 835 | 0 → 0 | 0.145 → 0.185 |
| lo-gl0-native-full-b1024 | 585.612 → 522.089 | 11,576 → 9,639 | 13,219 → 5,761 | 0.760 → 0.359 |
| lo-gl0-native-full-b128 | 71.558 → 65.582 | 7,708 → 6,473 | 13,219 → 5,761 | 0.731 → 0.200 |
| lo-gl0-native-full-b8192 | 4771.422 → 4205.017 | 12,741 → 10,932 | 13,219 → 5,761 | 0.739 → 0.321 |
| lo-gl0-native-values-b1024 | 466.894 → 511.048 | 853 → 836 | 0 → 0 | 0.290 → 0.347 |
| lo-gl0-native-values-b128 | 68.401 → 64.408 | 835 → 830 | 0 → 0 | 0.133 → 0.215 |
| lo-gl0-native-values-b8192 | 3875.599 → 3793.882 | 853 → 835 | 0 → 0 | 0.229 → 0.270 |
| lo-gl1-native-full-b1024 | 412.154 → 347.445 | 12,637 → 10,582 | 13,219 → 5,705 | 0.663 → 0.388 |
| lo-gl1-native-full-b128 | 52.276 → 45.952 | 7,750 → 6,467 | 13,219 → 5,705 | 0.554 → 0.310 |
| lo-gl1-native-full-b8192 | 3222.549 → 2840.233 | 13,801 → 11,619 | 13,219 → 5,705 | 0.752 → 0.339 |
| lo-gl1-native-values-b1024 | 307.255 → 313.128 | 630 → 610 | 0 → 0 | 0.222 → 0.237 |
| lo-gl1-native-values-b128 | 39.465 → 39.921 | 621 → 609 | 0 → 0 | 0.117 → 0.120 |
| lo-gl1-native-values-b8192 | 2479.379 → 2525.847 | 627 → 607 | 0 → 0 | 0.244 → 0.263 |
| nlo-os-binary-full-b1024 | 1802.601 → 1740.923 | 19,272 → 16,354 | 13,188 → 24,073 | 0.713 → 0.356 |
| nlo-os-binary-full-b128 | 226.252 → 210.942 | 12,703 → 10,850 | 13,188 → 24,073 | 0.736 → 0.443 |
| nlo-os-binary-full-b8192 | 14862.681 → 15338.863 | 20,462 → 17,809 | 13,188 → 24,073 | 0.893 → 0.385 |
| nlo-os-binary-values-b1024 | 1605.048 → 1579.367 | 2,596 → 2,460 | 0 → 0 | 0.150 → 0.243 |
| nlo-os-binary-values-b128 | 205.514 → 200.517 | 2,477 → 2,388 | 0 → 0 | 0.156 → 0.266 |
| nlo-os-binary-values-b8192 | 13197.706 → 12844.563 | 2,600 → 2,468 | 0 → 0 | 0.169 → 0.244 |
| nlo-os-native-full-b1024 | 1731.026 → 1642.497 | 19,274 → 16,356 | 13,188 → 24,073 | 1.078 → 0.523 |
| nlo-os-native-full-b128 | 224.641 → 217.365 | 12,708 → 10,842 | 13,188 → 24,073 | 0.874 → 0.426 |
| nlo-os-native-full-b8192 | 14268.584 → 13053.330 | 20,462 → 17,812 | 13,188 → 24,073 | 1.075 → 0.585 |
| nlo-os-native-values-b1024 | 1566.419 → 1573.979 | 2,596 → 2,460 | 0 → 0 | 0.286 → 0.366 |
| nlo-os-native-values-b128 | 224.445 → 196.102 | 2,477 → 2,388 | 0 → 0 | 0.214 → 0.251 |
| nlo-os-native-values-b8192 | 13220.428 → 13044.087 | 2,600 → 2,468 | 0 → 0 | 0.285 → 0.397 |

Shared-definition cost is distinct from per-batch traffic; changes in one should not be attributed to the other.

## Warm queue codecs and ordered merge

Prepared results are reused outside evaluation. Each process performs six encode/decode/merge repetitions using the production codec. Decode includes a copy of the encoded buffer and uses an already loaded shared schema. Merge consumes the decoded batch into an accumulating receiver; its median mostly reflects subsequent merges rather than the first empty accumulator. Timers stop at the operation return and do not include later result-buffer disposal or database activity.

| Case | Encode main → migration (ms) | Decode main → migration (ms) | Merge main → migration (ms) |
|---|---:|---:|---:|
| gg-hhh-native-full-b1024 | 0.0371 → 0.0395 | 0.0413 → 0.0358 | 0.0062 → 0.0046 |
| gg-hhh-native-full-b128 | 0.0367 → 0.0386 | 0.0399 → 0.0363 | 0.0061 → 0.0042 |
| gg-hhh-native-full-b8192 | 0.0389 → 0.0402 | 0.0423 → 0.0370 | 0.0061 → 0.0043 |
| gg-hhh-native-values-b1024 | 0.0301 → 0.0409 | 0.0239 → 0.0254 | 0.0013 → 0.0012 |
| gg-hhh-native-values-b128 | 0.0300 → 0.0402 | 0.0244 → 0.0226 | 0.0013 → 0.0012 |
| gg-hhh-native-values-b8192 | 0.0301 → 0.0409 | 0.0238 → 0.0227 | 0.0013 → 0.0012 |
| lo-gl0-binary-full-b1024 | 0.1810 → 0.1660 | 0.1722 → 0.1522 | 0.0456 → 0.0319 |
| lo-gl0-binary-full-b128 | 0.1402 → 0.1038 | 0.1436 → 0.1054 | 0.0445 → 0.0204 |
| lo-gl0-binary-full-b8192 | 0.1833 → 0.1229 | 0.1773 → 0.1234 | 0.0484 → 0.0227 |
| lo-gl0-binary-values-b1024 | 0.0341 → 0.0662 | 0.0528 → 0.0544 | 0.0045 → 0.0048 |
| lo-gl0-binary-values-b128 | 0.0348 → 0.0663 | 0.0520 → 0.0558 | 0.0044 → 0.0044 |
| lo-gl0-binary-values-b8192 | 0.0339 → 0.0660 | 0.0524 → 0.0560 | 0.0044 → 0.0048 |
| lo-gl0-native-full-b1024 | 0.1704 → 0.1162 | 0.1507 → 0.1205 | 0.0424 → 0.0219 |
| lo-gl0-native-full-b128 | 0.1173 → 0.0972 | 0.1354 → 0.1036 | 0.0430 → 0.0215 |
| lo-gl0-native-full-b8192 | 0.1765 → 0.1270 | 0.1650 → 0.1262 | 0.0442 → 0.0230 |
| lo-gl0-native-values-b1024 | 0.0356 → 0.0877 | 0.0554 → 0.0724 | 0.0044 → 0.0057 |
| lo-gl0-native-values-b128 | 0.0363 → 0.0658 | 0.0572 → 0.0563 | 0.0042 → 0.0045 |
| lo-gl0-native-values-b8192 | 0.0351 → 0.0674 | 0.0558 → 0.0573 | 0.0043 → 0.0043 |
| lo-gl1-native-full-b1024 | 0.1556 → 0.1128 | 0.1413 → 0.1011 | 0.0404 → 0.0177 |
| lo-gl1-native-full-b128 | 0.1127 → 0.0938 | 0.1100 → 0.0862 | 0.0386 → 0.0172 |
| lo-gl1-native-full-b8192 | 0.1551 → 0.1212 | 0.1442 → 0.1059 | 0.0384 → 0.0189 |
| lo-gl1-native-values-b1024 | 0.0308 → 0.0524 | 0.0361 → 0.0407 | 0.0030 → 0.0029 |
| lo-gl1-native-values-b128 | 0.0298 → 0.0521 | 0.0360 → 0.0388 | 0.0028 → 0.0029 |
| lo-gl1-native-values-b8192 | 0.0307 → 0.0521 | 0.0346 → 0.0389 | 0.0028 → 0.0030 |
| nlo-os-binary-full-b1024 | 0.2470 → 0.1700 | 0.2511 → 0.2030 | 0.0503 → 0.0414 |
| nlo-os-binary-full-b128 | 0.2032 → 0.1607 | 0.2263 → 0.1884 | 0.0493 → 0.0390 |
| nlo-os-binary-full-b8192 | 0.2782 → 0.1844 | 0.2625 → 0.2208 | 0.0498 → 0.0424 |
| nlo-os-binary-values-b1024 | 0.0514 → 0.1186 | 0.1090 → 0.1121 | 0.0080 → 0.0083 |
| nlo-os-binary-values-b128 | 0.0528 → 0.1184 | 0.1050 → 0.1127 | 0.0081 → 0.0082 |
| nlo-os-binary-values-b8192 | 0.0539 → 0.1167 | 0.1067 → 0.1086 | 0.0081 → 0.0080 |
| nlo-os-native-full-b1024 | 0.2376 → 0.1784 | 0.2669 → 0.2220 | 0.0459 → 0.0390 |
| nlo-os-native-full-b128 | 0.1797 → 0.1557 | 0.2318 → 0.2058 | 0.0456 → 0.0377 |
| nlo-os-native-full-b8192 | 0.2503 → 0.2031 | 0.2627 → 0.2330 | 0.0468 → 0.0424 |
| nlo-os-native-values-b1024 | 0.0527 → 0.1205 | 0.1105 → 0.1196 | 0.0085 → 0.0083 |
| nlo-os-native-values-b128 | 0.0520 → 0.1143 | 0.1019 → 0.1121 | 0.0083 → 0.0082 |
| nlo-os-native-values-b8192 | 0.0532 → 0.1159 | 0.1055 → 0.1145 | 0.0084 → 0.0082 |

These are measured operation costs; they cannot be added to reconstruct concurrent end-to-end wall time. Publication and receiver accumulation are distinct measurement boundaries.

## Snapshot publication cost

These snapshots contain six repeated batches. Materialization/persistent conversion and final JSON serialization are timed separately. Reported bytes are uncompressed JSON. This is an in-memory publication boundary, **not a database checkpoint latency**; checkpoint persistence is covered by later stages.

Snapshot bytes below are separate from compressed queue bodies and shared definitions. They describe the publication payload used by subsequent readout stages.

| Case | Samples in snapshot | Persistent conversion main → migration (ms) | JSON serialization main → migration (ms) | JSON bytes main → migration |
|---|---:|---:|---:|---:|
| gg-hhh-native-full-b1024 | 6,144 | 0.079 → 0.117 | 0.032 → 0.039 | 13,548 → 17,514 |
| gg-hhh-native-full-b128 | 768 | 0.079 → 0.117 | 0.031 → 0.036 | 13,515 → 17,478 |
| gg-hhh-native-full-b8192 | 49,152 | 0.099 → 0.137 | 0.037 → 0.046 | 13,489 → 17,423 |
| gg-hhh-native-values-b1024 | 6,144 | 0.024 → 0.011 | 0.011 → 0.010 | 2,289 → 2,289 |
| gg-hhh-native-values-b128 | 768 | 0.023 → 0.011 | 0.010 → 0.010 | 2,289 → 2,289 |
| gg-hhh-native-values-b8192 | 49,152 | 0.032 → 0.011 | 0.012 → 0.010 | 2,268 → 2,268 |
| lo-gl0-binary-full-b1024 | 6,144 | 1.364 → 2.398 | 0.560 → 0.871 | 261,989 → 277,404 |
| lo-gl0-binary-full-b128 | 768 | 1.993 → 2.013 | 0.688 → 0.685 | 257,935 → 273,407 |
| lo-gl0-binary-full-b8192 | 49,152 | 1.579 → 1.362 | 0.556 → 0.479 | 263,239 → 278,646 |
| lo-gl0-binary-values-b1024 | 6,144 | 0.040 → 0.028 | 0.016 → 0.017 | 5,660 → 5,660 |
| lo-gl0-binary-values-b128 | 768 | 0.048 → 0.027 | 0.015 → 0.018 | 5,707 → 5,707 |
| lo-gl0-binary-values-b8192 | 49,152 | 0.039 → 0.027 | 0.016 → 0.017 | 5,657 → 5,657 |
| lo-gl0-native-full-b1024 | 6,144 | 1.659 → 2.140 | 0.605 → 0.647 | 261,989 → 277,397 |
| lo-gl0-native-full-b128 | 768 | 1.182 → 1.900 | 0.560 → 0.634 | 257,942 → 273,410 |
| lo-gl0-native-full-b8192 | 49,152 | 1.672 → 2.083 | 0.684 → 0.793 | 263,248 → 278,648 |
| lo-gl0-native-values-b1024 | 6,144 | 0.052 → 0.029 | 0.017 → 0.019 | 5,660 → 5,660 |
| lo-gl0-native-values-b128 | 768 | 0.041 → 0.028 | 0.022 → 0.017 | 5,707 → 5,707 |
| lo-gl0-native-values-b8192 | 49,152 | 0.057 → 0.028 | 0.018 → 0.020 | 5,657 → 5,657 |
| lo-gl1-native-full-b1024 | 6,144 | 1.656 → 1.937 | 0.564 → 0.654 | 260,797 → 276,156 |
| lo-gl1-native-full-b128 | 768 | 1.200 → 1.804 | 0.481 → 0.641 | 256,744 → 272,162 |
| lo-gl1-native-full-b8192 | 49,152 | 1.632 → 1.944 | 0.555 → 0.675 | 261,312 → 276,633 |
| lo-gl1-native-values-b1024 | 6,144 | 0.039 → 0.018 | 0.012 → 0.012 | 3,827 → 3,827 |
| lo-gl1-native-values-b128 | 768 | 0.032 → 0.018 | 0.012 → 0.013 | 3,837 → 3,837 |
| lo-gl1-native-values-b8192 | 49,152 | 0.046 → 0.019 | 0.012 → 0.014 | 3,807 → 3,807 |
| nlo-os-binary-full-b1024 | 6,144 | 1.169 → 1.786 | 0.560 → 0.767 | 283,815 → 317,804 |
| nlo-os-binary-full-b128 | 768 | 1.834 → 2.041 | 0.697 → 0.759 | 276,250 → 310,248 |
| nlo-os-binary-full-b8192 | 49,152 | 1.575 → 1.466 | 0.670 → 0.600 | 285,673 → 319,571 |
| nlo-os-binary-values-b1024 | 6,144 | 0.061 → 0.051 | 0.029 → 0.032 | 13,724 → 13,722 |
| nlo-os-binary-values-b128 | 768 | 0.063 → 0.053 | 0.030 → 0.032 | 13,749 → 13,750 |
| nlo-os-binary-values-b8192 | 49,152 | 0.062 → 0.052 | 0.029 → 0.032 | 13,624 → 13,622 |
| nlo-os-native-full-b1024 | 6,144 | 1.660 → 2.001 | 0.649 → 0.838 | 283,811 → 317,805 |
| nlo-os-native-full-b128 | 768 | 1.428 → 1.723 | 0.579 → 0.744 | 276,243 → 310,243 |
| nlo-os-native-full-b8192 | 49,152 | 1.659 → 1.983 | 0.667 → 0.897 | 285,673 → 319,573 |
| nlo-os-native-values-b1024 | 6,144 | 0.095 → 0.056 | 0.032 → 0.033 | 13,724 → 13,722 |
| nlo-os-native-values-b128 | 768 | 0.078 → 0.052 | 0.031 → 0.040 | 13,749 → 13,750 |
| nlo-os-native-values-b8192 | 49,152 | 0.093 → 0.053 | 0.032 → 0.037 | 13,624 → 13,622 |

## Observable-only request diagnostic

These direct evaluator calls hold details and diagnostics **off**, toggling only observable output. Their sink discards each sample; it does not perform host batch reduction. There is one such call per mode in each process. Values are medians across the full-output processes, avoiding duplicate presentation of the same diagnostic. Treat these as a narrower diagnostic, not the complete worker timing above.

| Case | Values main → migration (ms) | With observables main → migration (ms) |
|---|---:|---:|
| gg-hhh-native-full-b1024 | 154.809 → 155.662 | 173.612 → 165.046 |
| gg-hhh-native-full-b128 | 18.773 → 19.625 | 20.810 → 20.509 |
| gg-hhh-native-full-b8192 | 1250.487 → 1262.652 | 1370.292 → 1329.936 |
| lo-gl0-binary-full-b1024 | 457.490 → 471.547 | 575.452 → 492.053 |
| lo-gl0-binary-full-b128 | 58.616 → 62.089 | 69.951 → 62.632 |
| lo-gl0-binary-full-b8192 | 3672.531 → 4203.297 | 4480.781 → 3925.892 |
| lo-gl0-native-full-b1024 | 528.972 → 519.611 | 568.636 → 506.370 |
| lo-gl0-native-full-b128 | 58.243 → 76.647 | 67.723 → 61.015 |
| lo-gl0-native-full-b8192 | 3822.838 → 3896.054 | 4255.262 → 3909.595 |
| lo-gl1-native-full-b1024 | 308.428 → 318.815 | 393.094 → 328.325 |
| lo-gl1-native-full-b128 | 39.130 → 40.082 | 47.931 → 41.260 |
| lo-gl1-native-full-b8192 | 2436.920 → 2530.014 | 3059.698 → 2617.205 |
| nlo-os-binary-full-b1024 | 1596.892 → 1575.549 | 1740.577 → 1626.300 |
| nlo-os-binary-full-b128 | 208.747 → 211.897 | 213.926 → 206.587 |
| nlo-os-binary-full-b8192 | 13255.163 → 20570.682 | 14230.510 → 15868.128 |
| nlo-os-native-full-b1024 | 1551.562 → 1562.069 | 1650.286 → 1577.911 |
| nlo-os-native-full-b128 | 193.269 → 195.345 | 208.088 → 198.091 |
| nlo-os-native-full-b8192 | 12447.614 → 12467.429 | 13447.783 → 13307.061 |

## Correctness and limits

The independent verifier currently records 752 passing checks. They cover values/full component and projection moments, native/process equality, repeated merges, observable names, bin layouts, flow bins, counts and marginal moments. Cross-version comparisons run after every evaluator pair. Relative tolerance is 2×10⁻⁹ and absolute tolerance is 10⁻²⁴; no tolerance was relaxed after a failure.

All evaluator-screen timings are wall time on one pinned physical core. CPU pinning does not reserve the core, and other host workloads were active. Actual CPU and memory accounting for the complete-task phase is separate. No integration-convergence claim is made from the replayed sample stream. Added covariance/provenance fields are excluded from cross-version science comparisons; new covariance/rebinning costs are a separate later control.

[108 paired observations (CSV)](evaluator-pairs.csv) · [36-condition summary (CSV)](evaluator-summary.csv) · [Machine-readable summary](evaluator-summary.json) · [Verification details](verification.json) · [Overall report](report.md)
