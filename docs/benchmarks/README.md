# Benchmark evidence

Reports describe the revisions and inputs measured at the time. For current
behavior, use [Training pipeline](../training-pipeline.md) and
[Dashboard resources](../dashboard-resources.md). For new measurements, use the
[benchmark guide](../benchmarking.md).

## Current implementation comparisons

| Topic | Report | Reproduction |
| --- | --- | --- |
| Automatic uniform/guided training scheduling | [5 December comparison](automatic-scheduling-20261205.md) | [Consolidated suite](../../benchmarks/synthetic/README.md#consolidated-fixed-work-comparison) |
| Task-bound performance totals, bounded reports and recovery copies | [Task performance](../task-performance-measurements.md) | [Dashboard fixtures](../../benchmarks/dashboard/README.md) |
| Incremental campaign results, diagnostics and performance | [Campaign scaling](../campaign-incremental-resources.md) | [Campaign harness and saved evidence](2026-12-06/campaign-resources/README.md) |
| Standalone observables, retained receivers, selected result reads and campaign baselines | [December 7 evidence](2026-12-07/observables/README.md) | [Evaluator/result harness](../../benchmarks/hepkit/README.md) |

The latest campaign comparison is against `11d4b2a2`; it is not another comparison
against the old full-history performance implementation. The scheduling comparison
uses frozen historical main/regular/automatic builds. Do not combine their timing
ratios as if they shared a baseline or workload.

## Earlier investigations

These explain decisions and rejected approaches. Their proposals and commands are
historical, not the current default configuration.

- [Initial training pipeline diagnosis and improvements](training-pipeline.md)
- [Synthetic controls](synthetic-pipeline-20261203.md),
  [paired comparison](paired-pipeline-20261203.md),
  [iterations](pipeline-iteration-20261204.md), and
  [regression fixes](regression-fixes-20261204.md)
- [On-demand queue counts](queue-counts-on-demand.md)
- [Guided experiment](guided-scheduling-20261204.md) and
  [rejected percentage floor](guided-floor-20261204.md)
- [Summed-function-map comparison](summed-function-map-20261204.md)
- [Superseded dashboard history/cache design](../dashboard-loading-measurements.md)

The dated September/October directories retain earlier throughput, transport and
stratification studies. Large physics states, model checkpoints, binaries and
private database dumps are not checked in. Reports identify which external inputs
are needed; synthetic campaign fixtures can be generated from this repository alone.
