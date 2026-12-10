"""One-arm smoke of the paired hepkit pipeline on the gg -> HHH state.

The full study (README.md) compares two builds on four validated states. This
builds a minimal single-arm root from the orchestrator's snapshots and runs one
tiny complete task through the study's own code: private deployment, card,
replay sampler, observer, measurement, packet summary, verification, teardown.
"""

import json
import os
from pathlib import Path
import subprocess
import time

from benchmarks import common
from benchmarks.gammaloop_ab import EXAMPLE_ARGS
from benchmarks.hepkit import packets, setup, verify
from benchmarks.hepkit import run as pipeline

ARM = "candidate"
FIXTURE = "gg-hhh"
# Two feedback windows with a checkpoint between them, like the study's checkpoint
# case: the barrier makes the periodic save land exactly on 1,024 samples.
CASE = pipeline.Case("real", "full", 0, 1024, 2048, fixture=FIXTURE, workers=1, max_batch=512, checkpoint=1024)


def prepare(ctx, cpus):
    """The layout setup.py freezes, for one arm and one fixture."""
    root, arm = ctx.output, ctx.output / ARM
    (arm / "bin").mkdir(parents=True)
    (root / "inputs").mkdir()
    # The orchestrator already froze these executables; link rather than copy.
    worker = ctx.example("gammaloop_process")
    for name, source in [("gammaboard", ctx.binary), ("gb", ctx.binary.with_name("gb")), ("gammaloop_process", worker)]:
        (arm / "bin" / name).symlink_to(Path(source).absolute())
    migrations = Path(os.environ.get("GAMMABOARD_MIGRATIONS_DIR", common.ROOT / "migrations"))
    (arm / "migrations").symlink_to(migrations.absolute())
    params = json.loads(EXAMPLE_ARGS.read_text())
    params["state_folder"] = str(Path(ctx.gammaloop_state).absolute())
    arguments = root / "inputs" / f"{FIXTURE}-args.json"
    common.write_json(arguments, params)
    described = subprocess.run(
        common.pinned_command(cpus[3:4], [str(worker), "--describe", str(arguments)]),
        capture_output=True, text=True, timeout=180, check=True,
    )
    (root / "inputs" / f"{FIXTURE}-describe.stderr").write_text(described.stderr)
    description = json.loads(described.stdout)
    common.write_json(root / "inputs" / f"{FIXTURE}-description.json", description)
    common.write_json(arm / f"{FIXTURE}.json", {"kind": "gammaloop", **params})
    target = root / "inputs" / f"{FIXTURE}.json"
    fixture = setup.replay_fixture(description["descriptor"]["domain"])
    common.write_json(target, fixture)
    build_info = json.loads(subprocess.check_output([str(ctx.binary), "--json", "build-info"], text=True))
    common.write_json(root / "manifest.json", dict(
        machine=common.machine_metadata(), cpus=cpus, smoke=True, replay_python=str(ctx.python),
        arms={ARM: dict(build_info=build_info, gammaloop_revision=setup.gammaloop_revision(common.ROOT))},
        inputs={FIXTURE: dict(sha256=common.file_hash(target), samples=len(fixture["samples"]))},
    ))
    # pair_cpus reuses a recorded selection: keep the trial on the cores we were given.
    common.write_json(root / "affinities" / f"pipeline-0-{CASE.key}.json", dict(cpus=cpus, selected_at=time.time()))


def run(ctx):
    if not ctx.smoke:
        raise RuntimeError("hepkit is smoke-only here; the paired study needs the inputs in benchmarks/hepkit/README.md")
    if ctx.gammaloop_state is None:
        raise RuntimeError("hepkit smoke needs the gg -> HHH state from prepare_gammaloop")
    if len(ctx.cpus) < 4:
        raise RuntimeError("hepkit smoke needs four physical cores")
    cpus = common.idle_cpus(ctx.cpus, 4)
    (ctx.output / "affinities").mkdir()
    # hepkit.run.environment() rewrites the process environment for each arm.
    saved = dict(os.environ)
    try:
        prepare(ctx, cpus)
        row = pipeline.task(ctx.output, cpus, ARM, CASE, 0, "pipeline", port_offset=ctx.port_offset)
        packet_rows = packets.summarize(ctx.output)
        verify.verify(ctx.output)
    finally:
        os.environ.clear()
        os.environ.update(saved)
    verification = json.loads((ctx.output / "verification.json").read_text())
    trial = Path(ARM) / "pipeline" / f"trial-00-{CASE.key}"
    cpu = {
        role: sum(w["cpu_seconds"] for w in row["process_cpu"]["workers"] if w["role"] == role)
        for role in ("evaluator", "sampler", "service", "database")
    }
    summary = dict(
        case=CASE.key, samples=CASE.samples, task_seconds=row["task_seconds"],
        samples_per_second=row["samples_per_second"], packets=packet_rows[0]["packets"],
        cpu_seconds=cpu, verification_checks=verification["checks"],
        cpu_issues=len(verification["cpu_issues"]),
    )
    files = [str(trial / name) for name in ("measurement.json", "results.json", "cleanup.json", "packets.json")]
    return dict(summary=summary, markdown="", files=files + ["packet-summary.json", "verification.json"])
