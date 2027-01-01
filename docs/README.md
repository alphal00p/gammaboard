# Documentation

| Task | Guide |
| --- | --- |
| Install and run examples | [Setup and examples](quickstart.md) |
| Find commands and understand local/remote scope | [CLI reference](local-cli.md) |
| Configure instances, access and hosting | [Deployment](deployment.md) |
| Keep control and sampling local with Slurm evaluators | [Hybrid deployments](hybrid-slurm.md) |
| Define runs, tasks, tuning and campaigns | [Configuration reference](config.md) |
| Use the dashboard, inspect results and recover work | [Operations](operations.md) |
| Understand strata, weights and uncertainties | [Stratification](stratification.md) |
| Remove rotations or an overall scale from momentum integrals | [Symmetry quotients](symmetry-quotient.md) |
| Check supported formats and upgrade components | [Compatibility](compatibility.md) |
| Measure throughput, protocol overhead and dashboard loading | [Benchmarking](benchmarking.md) |

Deployment profiles: [local](../ops/local/README.md),
[ITPhlies](../ops/itphlies/README.md), [Slurm/Apptainer](../ops/slurm/README.md),
and [hybrid](../ops/hybrid/README.md), with UBELIX examples.

## Extend GammaBoard

| Task | Guide |
| --- | --- |
| Automate management through HTTP | [Management API](management-api.md) |
| Implement sampling, evaluation, feedback and recovery | [Execution model](execution-model.md) |
| Follow packet allocation, feedback, asynchronous work and checkpoints | [Training pipeline](training-pipeline.md) and [packet source map](sampler-to-evaluator-pipeline.md) |
| Understand dashboard refresh, caching and campaign reductions | [Dashboard resources](dashboard-resources.md) |
| Configure external process workers | [Process-worker guide](../process_api/README.md) |
| Integrate and check an external evaluator | [Evaluator integration](../process_api/integration.md) |
| Browse small worker implementations | [Process tutorials](../process_api/examples/README.md) |
| Implement the process transport | [Wire protocol](../process_api/protocol.md) |
| Implement an external worker launcher | [Launch contract](cluster-launches.md) |

The [dashboard template catalog](../resources/templates/README.md) and the
[GammaLoop preparation tool](../tools/prepare-gammaloop/README.md) have their own
references. Templates become database runs only when explicitly created.

[The performance baseline](baseline.md) lists current reference numbers. The remaining
[validation records](validation/README.md) keep their original revisions and settings;
use the guides above for current behavior.

[Studies](../studies/README.md) rerun the experiments behind published results and
regenerate their tables and figures.
