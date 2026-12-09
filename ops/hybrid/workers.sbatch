#!/usr/bin/env bash
#SBATCH --nodes=1
#SBATCH --ntasks=1
#SBATCH --signal=B:TERM@180
#SBATCH --no-requeue
# Usage: sbatch [resources] workers.sbatch ssh|tcp evaluator|sampler FLEET INSTANCE IMAGE RESOURCES [COUNT]
set -euo pipefail
umask 077
[[ $# -ge 6 && $# -le 7 ]] || { echo 'See ops/hybrid/README.md for arguments' >&2; exit 2; }
transport=$1 role=$2
case "$transport" in ssh|tcp) ;; *) echo 'transport must be ssh or tcp' >&2; exit 2;; esac
case "$role" in evaluator|sampler) ;; *) echo 'role must be evaluator or sampler' >&2; exit 2;; esac
fleet=$(realpath -m "$3")
instance=$(realpath "$4")
image=$(realpath "$5")
resources=$(realpath "$6")
workers=${7:-1}
cpus=${SLURM_CPUS_PER_TASK:-1}
[[ "$workers" =~ ^[1-9][0-9]*$ && "$cpus" =~ ^[1-9][0-9]*$ ]] || exit 2
(( workers <= cpus )) || { echo 'Request at least one CPU per worker' >&2; exit 2; }
[[ -f "$instance" && -f "$image" && -d "$resources" ]] || exit 2
group=${SLURM_ARRAY_JOB_ID:-${SLURM_JOB_ID:?Run this script with sbatch}}
index=${SLURM_ARRAY_TASK_ID:-0}
runtime="$fleet/$group/$index"
mkdir -p "$fleet/$group"
mkdir "$runtime" # A new allocation must not reuse another worker's runtime files.
cp "$instance" "$runtime/worker.toml"
port=$(apptainer exec --cleanenv --bind "$instance:/gb-instance.toml:ro" "$image" \
    python3 - /gb-instance.toml "$transport" <<'PY'
import sys, tomllib
from urllib.parse import parse_qs, urlsplit
with open(sys.argv[1], 'rb') as stream:
    config = tomllib.load(stream)
assert config['database']['mode'] == 'external', 'Remote workers require database.mode="external"'
url = urlsplit(config['database']['url'])
socket = parse_qs(url.query).get('host', [''])[0]
if sys.argv[2] == 'ssh':
    assert socket == '/gb-db', 'SSH config must use ?host=/gb-db'
else:
    assert url.hostname and not socket.startswith('/'), 'TCP config must use a network host'
print(url.port or 5432)
PY
)
socket_dir=
pids=()
cleanup() {
    status=$?
    trap - EXIT INT TERM
    for pid in "${pids[@]}"; do kill -TERM -- "-$pid" 2>/dev/null || true; done
    deadline=$((SECONDS + 90))
    for pid in "${pids[@]}"; do
        while kill -0 "$pid" 2>/dev/null && (( SECONDS < deadline )); do sleep 1; done
        kill -KILL -- "-$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    touch "$runtime/done"
    if [[ -n "$socket_dir" ]]; then
        rm -f "$socket_dir/.s.PGSQL.$port"
        rmdir "$socket_dir" 2>/dev/null || true
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
binds=(--bind "$runtime:/gb-worker" --bind "$resources:/gb-resources:ro")
if [[ "$transport" == ssh ]]; then
    socket_dir=$(mktemp -d /tmp/gb-hybrid.XXXXXXXX)
    binds+=(--bind "$socket_dir:/gb-db")
fi
threads=$((cpus / workers))
container_env=(--env "OMP_NUM_THREADS=$threads,MKL_NUM_THREADS=$threads,OPENBLAS_NUM_THREADS=$threads,RAYON_NUM_THREADS=$threads")
if [[ -n ${HYBRID_AUTH_DIR:-} ]]; then
    binds+=(--bind "$(realpath "$HYBRID_AUTH_DIR"):/gb-auth:ro")
    container_env+=(--env PGPASSFILE=/gb-auth/pgpass)
fi
if [[ ${HYBRID_GPU:-0} == 1 ]]; then
    binds+=(--nv)
    export APPTAINERENV_CUDA_VISIBLE_DEVICES="${CUDA_VISIBLE_DEVICES:?Slurm must supply GPU visibility}"
fi
if [[ -n ${HYBRID_SAMPLER_IMAGE:-} ]]; then
    [[ "$role" == sampler ]] || { echo 'Provider image requires sampler role' >&2; exit 2; }
    provider=$(realpath "$HYBRID_SAMPLER_IMAGE")
    sampler_state=$(realpath "${HYBRID_SAMPLER_STATE:?Set a persistent sampler state directory}")
    wrapper=$(realpath "${HYBRID_SAMPLER_WRAPPER:-$SLURM_SUBMIT_DIR/ops/hybrid/process-sampler.sh}")
    [[ -f "$provider" && -d "$sampler_state" && -f "$wrapper" ]] || exit 2
    # Keep host paths visible for the provider's nested Apptainer invocation.
    binds+=(--bind "$provider:$provider:ro" --bind "$sampler_state:$sampler_state" --bind "$wrapper:/gb-process-sampler:ro")
    container_env+=(--env "HYBRID_SAMPLER_IMAGE=$provider" --env "HYBRID_SAMPLER_STATE=$sampler_state" --env "HYBRID_GPU=${HYBRID_GPU:-0}")
fi
python3 - "$runtime" "$socket_dir" "$port" "$transport" <<'PY'
import json, os, socket, sys
from pathlib import Path
runtime, directory, port, transport = sys.argv[1:]
record = dict(node=socket.gethostname(), job_id=os.environ['SLURM_JOB_ID'],
              socket=f'{directory}/.s.PGSQL.{port}' if directory else None, transport=transport)
record['allocation'] = (f"{os.environ['SLURM_ARRAY_JOB_ID']}_{os.environ['SLURM_ARRAY_TASK_ID']}"
                        if 'SLURM_ARRAY_JOB_ID' in os.environ else os.environ['SLURM_JOB_ID'])
path = Path(runtime, 'ready.json')
temporary = path.with_suffix('.tmp')
temporary.write_text(json.dumps(record) + '\n')
temporary.replace(path)
PY
if [[ "$transport" == ssh ]]; then
    deadline=$((SECONDS + ${HYBRID_CONNECT_TIMEOUT:-600}))
    until [[ -S "$socket_dir/.s.PGSQL.$port" ]]; do
        (( SECONDS < deadline )) || { echo 'SSH database forward did not arrive' >&2; exit 1; }
        sleep 1
    done
fi
# Both modes must pass an actual database check, not merely have a listening socket.
apptainer exec --cleanenv "${binds[@]}" "${container_env[@]}" "$image" \
    gb --instance /gb-worker/worker.toml --json local db status > "$runtime/database-check.json"
python3 - "$runtime/database-check.json" <<'PY'
import json, sys
with open(sys.argv[1]) as stream:
    status = json.load(stream)
assert status.get('reachable') and status.get('model_version') is not None, 'Database check failed'
PY
for ((n=1; n<=workers; n++)); do
    name="hybrid-$role-$group-$index-$n"
    setsid apptainer exec --cleanenv "${binds[@]}" "${container_env[@]}" "$image" \
        gammaboard --instance /gb-worker/worker.toml --allow-local-processes \
        node run --name "$name" --capability "cluster_$role=1" --capability "cpus=$threads" \
        > "$runtime/$name.log" 2>&1 &
    pids+=("$!")
done
# A failed worker ends its allocation rather than leaving siblings billed indefinitely.
while (( ${#pids[@]} )); do
    finished=
    if wait -n -p finished "${pids[@]}"; then
        remaining=()
        for pid in "${pids[@]}"; do [[ "$pid" == "$finished" ]] || remaining+=("$pid"); done
        pids=("${remaining[@]}")
    else
        exit "$?"
    fi
done
