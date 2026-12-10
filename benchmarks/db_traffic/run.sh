#!/usr/bin/env bash
# Worker <-> PostgreSQL traffic: one sampler and N synthetic evaluators reach a
# private PostgreSQL through two byte-counting proxies (one per role), while
# GammaBoard's own meter reports what it thinks they sent. See README.md.
#
# usage: run.sh OUTPUT [EVALUATORS=16] [WARMUP_S=120] [MEASURE_S=120]
# env:   BIN_DIR    gammaboard and gb (default: target/release)
#        PORT_BASE  PostgreSQL; +1 evaluator proxy, +2 sampler proxy (default: 5497)
#        API_PORT   API (default: 8097)
#        PYTHON     interpreter for proxy.py (default: python3)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
out=${1:?usage: run.sh OUTPUT [EVALUATORS] [WARMUP_S] [MEASURE_S]}
evaluators=${2:-16} warmup=${3:-120} measure=${4:-120}
bin=$(cd "${BIN_DIR:-$repo/target/release}" && pwd)
pg=${PORT_BASE:-5497} api=${API_PORT:-8097} python=${PYTHON:-python3}
mkdir -p "$out" && out=$(cd "$out" && pwd)
if [ -e "$out/pg" ]; then echo "$out already holds a run" >&2; exit 1; fi
mkdir -p "$out/instance/state" "$out/instance/logs" "$out/instance/tmp"

pids=()
cleanup() {
  for p in "${pids[@]}"; do kill -TERM -- "-$p" 2>/dev/null || true; done
  sleep 3
  for p in "${pids[@]}"; do kill -KILL -- "-$p" 2>/dev/null || true; done
  pg_ctl -D "$out/pg" -m fast stop > /dev/null 2>&1 || true
}
trap cleanup EXIT
start() { # name command...: own process group, so cleanup reaches children
  local name=$1; shift
  setsid "$@" > "$out/$name.log" 2>&1 < /dev/null &
  pids+=($!)
}
instance() { # file database-port
  cat > "$1" <<TOML
name = "db-traffic"
externally_managed = true
[paths]
state_dir = "$out/instance/state"
log_dir = "$out/instance/logs"
temp_dir = "$out/instance/tmp"
template_dir = "$repo/resources/templates"
resource_roots = ["$repo/resources"]
[database]
mode = "external"
url = "postgresql://postgres@127.0.0.1:$2/traffic?sslmode=disable"
[server]
host = "127.0.0.1"
api_port = $api
allow_loopback_origins = true
[logging]
persist_runtime_logs = false
TOML
}

initdb -D "$out/pg" -A trust -U postgres > "$out/initdb.log"
pg_ctl -D "$out/pg" -l "$out/postgres.log" -w start \
  -o "-k '' -p $pg -c listen_addresses=127.0.0.1 -c max_connections=400" > /dev/null
psql=(psql -h 127.0.0.1 -p "$pg" -U postgres -v ON_ERROR_STOP=1 -q)
"${psql[@]}" -d postgres -c "CREATE DATABASE traffic"
for m in "$repo"/migrations/*.sql; do "${psql[@]}" -d traffic -f "$m" > /dev/null; done

instance "$out/control.toml" "$pg"
instance "$out/evaluator.toml" $((pg + 1))
instance "$out/sampler.toml" $((pg + 2))
start proxy-evaluator "$python" "$here/proxy.py" $((pg + 1)) 127.0.0.1 "$pg" "$out/proxy-evaluator.json"
start proxy-sampler "$python" "$here/proxy.py" $((pg + 2)) 127.0.0.1 "$pg" "$out/proxy-sampler.json"
sleep 1
gb=("$bin/gammaboard" --allow-local-processes --instance)
start control "${gb[@]}" "$out/control.toml" start server --foreground --api-only
for _ in $(seq 60); do curl -sf "http://127.0.0.1:$api/api/health" > /dev/null && break; sleep 1; done
start sampler "${gb[@]}" "$out/sampler.toml" node run --name traffic-sampler --capability traffic_sampler=1
for i in $(seq -w 1 "$evaluators"); do
  start "evaluator-$i" "${gb[@]}" "$out/evaluator.toml" node run --name "traffic-evaluator-$i" \
    --capability traffic_evaluator=1
done
sleep 5
"$bin/gb" --endpoint "http://127.0.0.1:$api" run create "$here/run.toml" --start --timeout 30s \
  > "$out/create.txt" 2>&1
run=$(grep -oE '"run_id": ?[0-9]+' "$out/create.txt" | head -1 | grep -oE '[0-9]+$')
printf '{"evaluators": %s, "warmup_seconds": %s, "measure_seconds": %s, "run_id": %s}\n' \
  "$evaluators" "$warmup" "$measure" "$run" > "$out/meta.json"

snapshot() { # tag: proxy counters, the meter (performance API) and the time
  cp "$out/proxy-evaluator.json" "$out/proxy-evaluator.$1.json"
  cp "$out/proxy-sampler.json" "$out/proxy-sampler.$1.json"
  curl -sf "http://127.0.0.1:$api/api/runs/$run/performance" > "$out/meter.$1.json"
  date +%s.%N > "$out/time.$1"
}
sleep "$warmup"
snapshot t0
sleep "$measure"
snapshot t1
"$python" "$here/analyze.py" "$out" | tee "$out/summary.txt"
