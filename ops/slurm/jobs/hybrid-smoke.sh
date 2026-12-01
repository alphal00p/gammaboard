#!/usr/bin/env bash
# Run inside one allocation: current-main control/sampler, candidate evaluator.
# Usage: hybrid-smoke.sh MAIN_IMAGE CANDIDATE_IMAGE FRESH_WORK_DIRECTORY
set -euo pipefail
main_image="$(realpath "${1:?current-main image required}")"
candidate_image="$(realpath "${2:?candidate image required}")"
work="$(realpath -m "${3:?fresh work directory required}")"
[[ ! -e "$work" ]] || { echo "Work directory must be fresh: $work" >&2; exit 1; }
mkdir -p "$work"
# Short container paths also keep PostgreSQL's Unix socket below its length limit.
main() { apptainer exec --cleanenv --bind "$work:/gb-hybrid-smoke" "$main_image" "$@"; }
board() { main gb --instance /gb-hybrid-smoke/instance.toml "$@"; }
pids=()
cleanup() {
    local status=$?
    trap - EXIT
    set +e
    board stop --wait --timeout 60s > "$work/stop.log" 2>&1 || status=1
    local deadline=$((SECONDS + 15))
    for pid in "${pids[@]}"; do
        while kill -0 "$pid" 2>/dev/null && (( SECONDS < deadline )); do sleep 0.2; done
        if kill -0 "$pid" 2>/dev/null; then
            kill -TERM "$pid"
            sleep 1
            kill -KILL "$pid" 2>/dev/null
            status=1
        fi
    done
    for pid in "${pids[@]}"; do wait "$pid"; done
    main gb --instance /gb-hybrid-smoke/instance.toml local db stop >> "$work/stop.log" 2>&1 || status=1
    if (( status == 0 )); then printf 'passed\n' > "$work/hybrid.result"; fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

python3 - "$work" <<'PY'
import json, socket, sys
from pathlib import Path
output=Path(sys.argv[1])
root=Path('/gb-hybrid-smoke')
sockets=[socket.socket(),socket.socket()]
for s in sockets:s.bind(('127.0.0.1',0))
db,api=[s.getsockname()[1] for s in sockets]
paths=f'''[paths]
state_dir={json.dumps(str(root/'control'))}
log_dir={json.dumps(str(root/'logs'))}
temp_dir={json.dumps(str(root/'tmp'))}
template_dir={json.dumps(str(root/'templates'))}
resource_roots=[{json.dumps(str(root/'resources'))}]
'''
(output/'instance.toml').write_text(f'''name="main-hybrid-smoke"
{paths}
[database]
mode="managed"
port={db}
name="gammaboard_hybrid_smoke"
data_dir={json.dumps(str(root/'postgres'))}
socket_dir={json.dumps(str(root/'socket'))}
[server]
host="127.0.0.1"
api_port={api}
allow_local_node_spawn=false
''')
(output/'worker.toml').write_text(f'''name="hybrid-worker"
externally_managed=true
{paths}
[database]
mode="external"
url="postgresql://postgres@127.0.0.1:{db}/gammaboard_hybrid_smoke"
[server]
api_port={api}
''')
(output/'api-port').write_text(str(api))
(output/'run.toml').write_text('''name="hybrid-main"
sampler_requirements={local_sampler=1}
evaluator_requirements={cluster_evaluator=1}
[evaluator]
kind="unit"
continuous_dims=1
[[task_queue]]
kind="sample"
stop_condition={max_samples=1024}
accumulator={config="scalar"}
sampler={config={kind="naive_monte_carlo"}}
''')
PY
main gammaboard build-info > "$work/main-build.json"
apptainer exec --cleanenv "$candidate_image" gammaboard build-info > "$work/candidate-build.json"
apptainer exec --cleanenv --bind "$work:/gb-hybrid-smoke" "$main_image" \
    gammaboard --instance /gb-hybrid-smoke/instance.toml start --foreground --api-only \
    > "$work/control.log" 2>&1 &
pids+=("$!")
python3 - "$work/api-port" <<'PY'
import sys,time,urllib.request
from pathlib import Path
url='http://127.0.0.1:'+Path(sys.argv[1]).read_text()+'/api/health'
deadline=time.monotonic()+60
http=urllib.request.build_opener(urllib.request.ProxyHandler({}))
while True:
    try:
        with http.open(url,timeout=2) as response:
            if response.status==200:break
    except OSError:
        if time.monotonic()>deadline:raise
        time.sleep(.5)
PY
apptainer exec --cleanenv --bind "$work:/gb-hybrid-smoke" "$main_image" \
    gammaboard --instance /gb-hybrid-smoke/worker.toml --allow-local-processes \
    node run --name main-sampler --capability local_sampler=1 \
    > "$work/sampler.log" 2>&1 &
pids+=("$!")
apptainer exec --cleanenv --bind "$work:/gb-hybrid-smoke" "$candidate_image" \
    gammaboard --instance /gb-hybrid-smoke/worker.toml --allow-local-processes \
    node run --name candidate-evaluator --capability cluster_evaluator=1 \
    > "$work/evaluator.log" 2>&1 &
pids+=("$!")
board run create /gb-hybrid-smoke/run.toml --start --max-evaluators 1 --timeout 60s
board run wait hybrid-main --timeout 60s
board --json run inspect hybrid-main > "$work/result.json"
python3 - "$work/result.json" <<'PY'
import json,sys
result=json.load(open(sys.argv[1]))
assert result['tasks'][0]['state']=='completed'
assert result['tasks'][0]['nr_completed_samples']==1024
PY
