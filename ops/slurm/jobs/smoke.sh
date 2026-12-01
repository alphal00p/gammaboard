#!/usr/bin/env bash
set -euo pipefail
# Optional paths also let this test exercise a native build without a container.
cd "${1:-/smoke}"
smoke_root="$(pwd -P)"
export LANG=C.UTF-8 LC_ALL=C.UTF-8
phase='configuration'
deploy_pid=''
rm -f smoke.result
board() { gb --instance "${smoke_root}/instance.toml" "$@"; }
http() { curl --noproxy 127.0.0.1 --connect-timeout 2 --max-time 5 -fsS "$@"; }
step() { phase="$1"; printf 'Smoke: %s\n' "$phase"; }
cleanup() {
    status=$?
    trap - EXIT
    set +e
    if [[ -n "$deploy_pid" ]]; then
        kill -TERM "$deploy_pid" 2>/dev/null
        wait "$deploy_pid"
        deploy_status=$?
        if [[ "$status" == 0 && "$deploy_status" != 0 ]]; then
            status=$deploy_status
            phase='service cleanup'
        fi
    fi
    board local db stop > cleanup.log 2>&1
    cleanup_status=$?
    if [[ "$status" == 0 && "$cleanup_status" != 0 ]]; then
        status=$cleanup_status
        phase='database cleanup'
    fi
    if [[ "$status" == 0 ]]; then
        printf 'passed\n' > smoke.result
        printf 'Smoke: passed and stopped\n'
    else
        printf 'Smoke test failed during %s (exit %s). Diagnostics:\n' "$phase" "$status" >&2
        for log in deploy.log resources/db/logfile evaluator-probe.json workers.json nodes.json assignment.json run-result.json cleanup.log physics-generation.log physics-probe.json form.log provider-result.json provider-events.jsonl logs/nodes/*.stderr.log logs/processes/*.stderr.log; do
            if [[ -f "$log" ]]; then
                printf '\n%s\n' "$log" >&2
                tail -n 60 "$log" >&2
            fi
        done
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
python3 - "${2:-/usr/local/share/gammaboard/dashboard}" <<'PY'
import json
import socket
import sys
from pathlib import Path
listeners = []
for _ in range(2):
    s = socket.socket()
    s.bind(('127.0.0.1', 0))
    listeners.append(s)
pg, api = [s.getsockname()[1] for s in listeners]
Path('ports').write_text(f'{pg} {api}\n')
Path('instance.toml').write_text(f'''name="image-smoke"
[paths]
state_dir="{Path.cwd()}/control"
log_dir="{Path.cwd()}/logs"
temp_dir="{Path.cwd()}/tmp"
template_dir="{Path.cwd()}/templates"
resource_roots=["{Path.cwd()}/resources"]
[database]
mode="managed"
port={pg}
name="gammaboard_smoke"
data_dir="{Path.cwd()}/resources/db/postgres"
socket_dir="{Path.cwd()}/resources/db/socket"
[database.tuning]
max_connections=64
[server]
host="127.0.0.1"
api_port={api}
dashboard_dir={json.dumps(sys.argv[1])}
''')
PY
read -r pg api < ports
if [[ "${GAMMABOARD_SMOKE_PHYSICS:-0}" == 1 ]]; then
    step 'checking native preparation tools'
    prepare-gammaloop --help >/dev/null
    prepare-gammaloop-custom --help >/dev/null
    cat > form-test.frm <<'FORM'
Symbols x;
Local F = (x+1)^2;
Print;
.end
FORM
    form form-test.frm > form.log
    grep -F 'x^2' form.log >/dev/null
    step 'generating native GammaLoop state'
    prepare-gammaloop-custom --cwd "$smoke_root" --card generation.toml \
        --output resources/states/smoke --command 'run generate' > physics-generation.log 2>&1
    cat > physics-run.toml <<'TOML'
name="physics-image-smoke"
[evaluator]
kind="gammaloop"
state_folder="states/smoke"
integrand_name="1L"
[[task_queue]]
kind="sample"
stop_condition={max_samples=1}
accumulator={config="gammaloop"}
sampler={config={kind="naive_monte_carlo"}}
TOML
    step 'loading native GammaLoop state'
    board --json local run validate physics-run.toml --probe > physics-probe.json
fi
step 'starting services'
# Launch the executable directly so $! identifies the supervisor, not a function's shell.
gammaboard --instance "${smoke_root}/instance.toml" start --foreground > deploy.log 2>&1 &
deploy_pid=$!
wait_http() {
    local deadline=$((SECONDS + 90))
    while (( SECONDS < deadline )); do
        kill -0 "$deploy_pid"
        if http "$1" > "$2" 2>/dev/null; then return 0; fi
        sleep 0.5
    done
    return 1
}
wait_http "http://127.0.0.1:${api}/api/health" health.json
step 'waiting for frontend'
wait_http "http://127.0.0.1:${api}" frontend.html
cat > run.toml <<'TOML'
name="image-smoke"
[evaluator]
kind="symbolica"
args=["x"]
source={kind="expression",expr="1"}
[[task_queue]]
kind="sample"
stop_condition={max_samples=32}
accumulator={config="scalar"}
sampler={config={kind="naive_monte_carlo"}}
TOML
step 'validating Symbolica runtime'
board --json local run validate run.toml --probe > evaluator-probe.json
step 'creating run and launching workers'
board run create run.toml
step 'waiting for worker registration'
board --json worker launch --count 2 --wait --timeout 60s > workers.json
step 'reloading browser origins'
board --json config reload --origins > origins.json
step 'assigning sampler and evaluator'
board --json run start image-smoke > assignment.json
python3 - <<'PY'
import json
assignment = json.load(open('assignment.json'))
if assignment['start']['state'] != 'started' or len(assignment['start']['assignments']) != 2:
    raise SystemExit(f'expected one sampler and one evaluator; got {assignment}')
PY
step 'waiting for 32 completed samples'
board run wait image-smoke --timeout 60s
board --json run inspect image-smoke > run-result.json
python3 - <<'PY'
import json
result = json.load(open('run-result.json'))
if len(result['tasks']) != 1 or result['tasks'][0]['state'] != 'completed' or result['tasks'][0]['nr_completed_samples'] != 32:
    raise SystemExit('smoke run did not complete exactly 32 samples; see run-result.json')
PY
if [[ -n "${GAMMABOARD_SMOKE_PROVIDER:-}" ]]; then
    step 'running external sampler image'
    python3 - "$GAMMABOARD_SMOKE_PROVIDER" <<'PY'
import json, sys
from pathlib import Path
root = str(Path.cwd())
command = ["env", "-u", "APPTAINER_BIND", "-u", "APPTAINER_BINDPATH", "apptainer", "exec", "--cleanenv", "--bind", f"{root}:{root}", sys.argv[1], "python3", "/opt/provider/run_sampler.py"]
Path("provider-run.toml").write_text(f'''name="provider-image-smoke"
[evaluator]
kind="unit"
continuous_dims=1
[[task_queue]]
kind="sample"
stop_condition={{max_samples=32}}
accumulator={{config="scalar"}}
[task_queue.sampler.config]
kind="process_sampler"
command={json.dumps(command)}
cwd={json.dumps(root)}
[task_queue.sampler.config.args]
events={json.dumps(root + "/provider-events.jsonl")}
''')
PY
    board run create provider-run.toml --start --timeout 60s
    board run wait provider-image-smoke --timeout 60s
    board --json run inspect provider-image-smoke > provider-result.json
    python3 - <<'PY'
import json, time
from pathlib import Path
result = json.loads(Path("provider-result.json").read_text())
assert result["tasks"][0]["state"] == "completed" and result["tasks"][0]["nr_completed_samples"] == 32
deadline = time.monotonic() + 40
while True:
    events = [json.loads(line) for line in Path("provider-events.jsonl").read_text().splitlines()]
    names = {event["event"] for event in events}
    if {"initialized", "generate", "checkpoint_committed", "exited"} <= names:
        break
    if time.monotonic() >= deadline:
        raise SystemExit(f"Provider lifecycle incomplete: {names}")
    time.sleep(0.2)
PY
fi
step 'stopping services'
