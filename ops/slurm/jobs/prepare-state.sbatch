#!/usr/bin/env bash
#SBATCH --job-name=prepare-gammaloop-state
#SBATCH --account=gratis
#SBATCH --partition=epyc2
#SBATCH --qos=job_gratis
#SBATCH --nodes=1
#SBATCH --ntasks=1
#SBATCH --cpus-per-task=8
#SBATCH --mem=64G
#SBATCH --time=08:00:00
#SBATCH --output=prepare-state-%j.out
#SBATCH --error=prepare-state-%j.err

# GB_WORK identifies the shared workspace containing resources/ and images/.
# The image must include prepare-gammaloop, FORM, and a C++ compiler.
# Usage: sbatch prepare-state.sbatch states/path/to/card.toml ['run generate']
# Relative card paths and the card's output folder resolve under resources/.
set -euo pipefail

GB_WORK="$(realpath "${GB_WORK:?Set GB_WORK to the shared GammaBoard workspace}")"
GB_IMAGE="${GB_IMAGE:-$GB_WORK/images/gammaboard.sif}"
GB_RESOURCE_MOUNT="${GB_RESOURCE_MOUNT:-$GB_WORK/resources}"
[[ "$GB_RESOURCE_MOUNT" == /* ]] || { echo 'GB_RESOURCE_MOUNT must be an absolute container path' >&2; exit 2; }
card="${1:?Pass the card path relative to resources/}"
command="${2:-run generate}"

[[ -d "$GB_WORK/resources" ]] || { echo "Missing $GB_WORK/resources" >&2; exit 1; }
[[ -f "$GB_IMAGE" ]] || { echo "Missing image: $GB_IMAGE" >&2; exit 1; }
case "$card" in /*) ;; *) card="$GB_WORK/resources/$card" ;; esac
[[ -f "$card" ]] || { echo "Missing card: $card" >&2; exit 1; }

mkdir -p "$GB_WORK/artifacts/preparations"
record="$(mktemp -d "$GB_WORK/artifacts/preparations/${SLURM_JOB_ID:-manual}-XXXXXX")"
cp "$card" "$record/card.toml"
# Image publication replaces a fixed path atomically. Hold its current inode for
# this attempt; copy only when a custom image lives on another filesystem.
ln "$GB_IMAGE" "$record/runtime.sif" 2>/dev/null || cp "$GB_IMAGE" "$record/runtime.sif"
python3 - "$record" "$GB_IMAGE" "$card" "$GB_RESOURCE_MOUNT" "$command" "$GB_WORK/resources" <<'PY'
import datetime, hashlib, json, os, sys
from pathlib import Path
record, image, card, cwd, command, host_resources = sys.argv[1:]
def digest(path):
    with open(path, 'rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()
Path(record, 'record.json').write_text(json.dumps({
    'started_at': datetime.datetime.now(datetime.timezone.utc).isoformat(),
    'job_id': os.environ.get('SLURM_JOB_ID'), 'image': image,
    'image_sha256': digest(Path(record, 'runtime.sif')), 'source_card': card,
    'card_sha256': digest(Path(record, 'card.toml')), 'cwd': cwd, 'host_resources': host_resources,
    'command': command, 'state': 'running',
}, indent=2) + '\n')
PY
finish() {
    local status=$?
    trap - EXIT
    python3 - "$record/record.json" "$status" <<'PY'
import datetime, json, sys
from pathlib import Path
path = Path(sys.argv[1])
data = json.loads(path.read_text())
data.update(state='completed' if sys.argv[2] == '0' else 'failed',
            exit_code=int(sys.argv[2]),
            finished_at=datetime.datetime.now(datetime.timezone.utc).isoformat())
path.write_text(json.dumps(data, indent=2) + '\n')
PY
    rm -f "$record/runtime.sif"
    exit "$status"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
printf 'Preparation record: %s\n' "$record/record.json"

# Keep generated library paths valid for evaluator jobs using this same bind.
# Do not override the card's output folder or move the state after generation.
srun apptainer exec --cleanenv \
  --bind "$GB_WORK:$GB_WORK" \
  --bind "$GB_WORK/resources:$GB_RESOURCE_MOUNT" \
  --pwd "$GB_RESOURCE_MOUNT" \
  "$record/runtime.sif" \
  sh -eu -c '
    for program in prepare-gammaloop form g++; do
      command -v "$program" >/dev/null || {
        echo "State generation requires $program inside the image." >&2
        exit 127
      }
    done
    gammaboard build-info > "$4/build-info.json"
    exec prepare-gammaloop --cwd "$1" --card "$2" --command "$3"
  ' sh "$GB_RESOURCE_MOUNT" "$record/card.toml" "$command" "$record"
