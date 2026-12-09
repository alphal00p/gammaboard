"""Exercise the batch entry point's paths, provenance, and failure reporting."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

ROOT = Path(__file__).resolve().parents[1]


@pytest.mark.parametrize("failure", [None, "generation", "missing_helper", "termination"])
@pytest.mark.parametrize("hybrid_mount", [False, True])
def test_preparation_preserves_card_layout_and_records_outcome(tmp_path, failure, hybrid_mount):
    workspace = tmp_path / "workspace with spaces"
    resources = workspace / "resources"
    resources.mkdir(parents=True)
    image = workspace / "image.sif"
    image.write_bytes(b"immutable image fixture")
    card = resources / "cards/group/input.toml"
    card.parent.mkdir(parents=True)
    original = '[cli_settings.state]\nfolder="states/group/output"\n'
    card.write_text(original)
    binaries = tmp_path / "bin"
    binaries.mkdir()
    (binaries / "python3").symlink_to(sys.executable)
    scripts = {
        "srun": '#!/bin/sh\nexec "$@"\n',
        "apptainer": '''#!/usr/bin/env python3
import os,sys
from pathlib import Path
args=sys.argv[1:]
mount=os.environ.get('GB_RESOURCE_MOUNT',str(Path(os.environ['GB_WORK'])/'resources'))
assert args[args.index('--pwd')+1]==mount
assert str(Path(os.environ['GB_WORK'])/'resources')+':'+mount in args
if os.environ.get('REPLACE_IMAGE'):
    original=Path(os.environ['GB_IMAGE'])
    replacement=original.with_suffix('.new')
    replacement.write_bytes(b'replacement image')
    replacement.replace(original)
    selected=next(Path(arg) for arg in args if arg.endswith('.sif'))
    assert selected.read_bytes()==b'immutable image fixture'
index=args.index('sh')
os.execvp(args[index],args[index:])
''',
        "form": "#!/bin/sh\nexit 0\n",
        "g++": "#!/bin/sh\nexit 0\n",
        "gammaboard": '#!/bin/sh\necho "{}"\n',
        "prepare-gammaloop": '''#!/usr/bin/env python3
import json,os,signal,sys,tomllib
from pathlib import Path
args=sys.argv[1:]
cwd=Path(args[args.index('--cwd')+1])
assert str(cwd)==os.environ.get('GB_RESOURCE_MOUNT',str(Path(os.environ['GB_WORK'])/'resources'))
cwd=Path(os.environ['GB_WORK'])/'resources' # Emulate the container bind.
card=Path(args[args.index('--card')+1])
assert card.is_file() and card.parent.name.startswith('123-')
assert '--output' not in args
assert args[args.index('--command')+1]=='run generate'
if os.environ.get('PREPARE_FAIL')=='termination':
    os.kill(os.getppid(),signal.SIGTERM)
    sys.exit(0)
if os.environ.get('PREPARE_FAIL')=='generation':sys.exit(19)
output=cwd/tomllib.loads(card.read_text())['cli_settings']['state']['folder']
output.mkdir(parents=True)
(output/'state_manifest.toml').write_text('version=1')
''',
    }
    for name, script in scripts.items():
        if failure == "missing_helper" and name == "prepare-gammaloop":
            continue
        path = binaries / name
        path.write_text(script)
        path.chmod(0o755)
    result = subprocess.run(
        ["bash", str(ROOT / "jobs/prepare-state.sbatch"), "cards/group/input.toml"],
        env=dict(os.environ, PATH=f"{binaries}:{os.environ['PATH']}",
                 GB_WORK=str(workspace), GB_IMAGE=str(image), SLURM_JOB_ID="123",
                 GB_RESOURCE_MOUNT="/gb-resources" if hybrid_mount else str(resources),
                 REPLACE_IMAGE="1" if failure is None else "",
                 PREPARE_FAIL=failure or ""),
        capture_output=True, text=True,
    )
    records = list((workspace / "artifacts/preparations").glob("*/record.json"))
    assert len(records) == 1, result.stderr
    data = json.loads(records[0].read_text())
    assert data["exit_code"] == result.returncode == {None: 0, "generation": 19, "missing_helper": 127, "termination": 143}[failure]
    assert data["state"] == ("completed" if failure is None else "failed")
    assert data["image_sha256"] == hashlib.sha256(b"immutable image fixture").hexdigest()
    assert data["card_sha256"] == hashlib.sha256(original.encode()).hexdigest()
    assert data["cwd"] == ("/gb-resources" if hybrid_mount else str(resources))
    assert data["host_resources"] == str(resources)
    assert data["job_id"] == "123"
    assert card.read_text() == original
    assert (records[0].parent / "card.toml").read_text() == original
    assert not (records[0].parent / "runtime.sif").exists()
    assert (resources / "states/group/output/state_manifest.toml").exists() == (failure is None)
