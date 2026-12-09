# Local and Slurm deployments

Choose one control deployment; sampler processes and evaluator nodes connect to
its PostgreSQL database. The dashboard and `gb` use the service's HTTP API.

| Layout | Controller / database | Samplers | Evaluators | Guide |
| --- | --- | --- | --- | --- |
| Local | Local host | Local | Local | [Quick start](quickstart.md) |
| Cluster | Slurm control allocation | Slurm workers | Slurm workers | [Slurm deployment](../ops/slurm/README.md) |
| Hybrid | Local host | Local initially; Slurm optional | Slurm workers | [Hybrid quick start](../ops/hybrid/README.md#quick-start-local-sampler-remote-evaluators-over-ssh) |

The cluster helper owns control/worker allocations. Hybrid jobs are submitted
manually; `slurm.py up` would start a separate cluster controller and is not a step
in hybrid setup. SSH sockets and direct TCP are alternative database transports,
not different sampler protocols.

The guides label commands by host and distinguish host paths from container mounts.
Use matching service/worker builds and prepare native states for the runtime that
loads them. Process-sampler packages, images and checkpoints are supplied by the
sampler project, independently of the GammaBoard evaluator image.
