#!/bin/bash
# Two-node scaling benchmark (docs/benchmarking.md). Submit from the repository
# root, on a filesystem all nodes share:
#
#     sbatch --account=... --export=ALL,GAMMABOARD_BINARY=/path/to/gammaboard benchmarks/scaling.sbatch
#
# The first node runs PostgreSQL on node-local scratch, the service and the
# sampler; every further node runs an equal share of the mock evaluators.
# `--nodes=3` repeats the measurement with the evaluators on two machines, to
# show that one evaluator machine was not the limit.
#
# Needs on every node: python with matplotlib, the PostgreSQL tools and taskset
# on the first one. The managed database trusts every address of the first
# node's networks for the duration of the job.
#SBATCH --job-name=gammaboard-scaling
#SBATCH --nodes=2
#SBATCH --exclusive
#SBATCH --time=06:30:00
#SBATCH --output=scaling-%j.log
set -euo pipefail

output=${OUTPUT:-$PWD/results/scaling-$SLURM_JOB_ID}
nodes=($(scontrol show hostnames "$SLURM_JOB_NODELIST"))
launchers=()
for node in "${nodes[@]:1}"; do
    # --overlap: the fleet and the CPU readings share the node.
    launchers+=(--evaluator-launcher "srun --overlap --nodes=1 --ntasks=1 --cpus-per-task=$SLURM_CPUS_ON_NODE --nodelist=$node")
done

python -m benchmarks frontier --dense \
    --suite benchmarks/scaling.toml \
    --binary "$GAMMABOARD_BINARY" \
    --output "$output" \
    --database-directory "${TMPDIR:-/tmp}" \
    --database-host "${DATABASE_HOST:-$(hostname -i)}" \
    "${launchers[@]}"
