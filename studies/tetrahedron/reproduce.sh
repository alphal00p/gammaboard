#!/usr/bin/env bash
# Reproduce the tetrahedron validation: build GammaBoard, run the repetitions
# on a private local instance, then write the summary, table and figure.
set -euo pipefail
package="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$package/../.." && pwd)"
config=full
run=true
while (($#)); do
  case "$1" in
    --smoke) config=smoke; shift ;;
    --config) config="$2"; shift 2 ;;
    --plot-only) run=false; shift ;;
    -h|--help)
      echo "Usage: ./reproduce.sh [--smoke | --config NAME] [--plot-only]"
      echo "  NAME selects configs/NAME.toml; results go to results/NAME/."
      echo "  --plot-only repeats the analysis of the recorded repetitions."
      exit 0 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done
results="$package/results/$config"

if [[ ! -x "$package/.venv/bin/python" ]]; then python3 -m venv "$package/.venv"; fi
python="$package/.venv/bin/python"
"$python" -m pip install --quiet --disable-pip-version-check -r "$package/requirements.txt"

if $run; then
  command -v pg_ctl >/dev/null || { echo "PostgreSQL (pg_ctl, initdb) must be on PATH." >&2; exit 2; }
  cargo build --manifest-path "$root/Cargo.toml" --release --locked --workspace --bins
  "$python" "$package/experiment.py" "$package/configs/$config.toml" "$results"
fi
"$python" "$package/report.py" "$package/configs/$config.toml" "$results"
