<!-- Historical report; revisions and timings are unchanged. Detailed raw files are archived locally. -->
# Retained receiver screen

Previous migration (GammaLoop `2dcdaab6`) versus updated dependency (`9e4021da`) and retained receivers. Three alternating-order pairs, identical 1,024-point batches. This includes both upstream and GammaBoard changes; it does not isolate one from the other. Merge uses six prepared batches; the median includes mostly subsequent receiver merges. Main/current measurements follow separately.

| Case | Evaluation previous → current (ms) | Merge previous → current (ms) | Paired merge speedup (range) |
|---|---:|---:|---:|
| dense | 460.017 → 462.190 | 0.384 → 0.085 | 4.50× (4.43–4.72) |
| large-sparse | 43.465 → 41.381 | 6.430 → 0.726 | 9.13× (7.92–9.49) |
