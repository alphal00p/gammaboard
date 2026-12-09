#!/usr/bin/env bash
# The provider image supplies the executable given in this wrapper's arguments.
set -euo pipefail
[[ $# -gt 0 ]] || { echo 'Pass the sampler executable and its arguments' >&2; exit 2; }
gpu=()
if [[ ${HYBRID_GPU:-0} == 1 ]]; then
    gpu+=(--nv)
    export APPTAINERENV_CUDA_VISIBLE_DEVICES="${CUDA_VISIBLE_DEVICES:?Missing Slurm GPU visibility}"
fi
exec env -u APPTAINER_BIND -u APPTAINER_BINDPATH -u SINGULARITY_BIND -u SINGULARITY_BINDPATH \
    apptainer exec --cleanenv "${gpu[@]}" \
    --bind "${HYBRID_SAMPLER_STATE:?}:/checkpoints" --pwd /checkpoints \
    --env "OMP_NUM_THREADS=${OMP_NUM_THREADS:-1},MKL_NUM_THREADS=${MKL_NUM_THREADS:-1},OPENBLAS_NUM_THREADS=${OPENBLAS_NUM_THREADS:-1}" \
    "${HYBRID_SAMPLER_IMAGE:?}" "$@"
