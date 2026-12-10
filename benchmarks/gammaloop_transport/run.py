"""Orchestrator wrapper for the in-process native/process adapter profile.

Runs the `gammaloop_transport` example (see README.md) on one pinned core and
summarises its production measurements per batch size and mode. No database or
service is involved; the process child inherits the same single-CPU affinity.
"""

import json
import os
from pathlib import Path
import signal
import statistics
import subprocess

from benchmarks import common
from benchmarks.gammaloop_ab import EXAMPLE_ARGS

MODES = ("native_observables", "process_observables", "native_values", "process_values")


def summarize(profile):
    """Median warmed call time per mode; the ratio is process over native."""
    rows = []
    for row in profile["rows"]:
        size = row["batch_size"]
        item = dict(batch_size=size, calls=row["calls"], samples=row["samples"])
        for mode in MODES:
            measured = row["production"][mode]
            median = statistics.median(measured["seconds"])
            item[mode] = dict(
                initialization_seconds=measured["initialization_seconds"],
                median_call_seconds=median,
                microseconds_per_sample=1e6 * median / size,
            )
        for payload in ("observables", "values"):
            item[f"{payload}_ratio"] = (
                item[f"process_{payload}"]["median_call_seconds"]
                / item[f"native_{payload}"]["median_call_seconds"]
            )
        item["legacy_json_payload_bytes"] = row["frame"]["payload_bytes"]
        rows.append(item)
    return rows


def markdown(rows):
    lines = [
        "| Batch | Native obs. (µs/sample) | Process obs. (µs/sample) | Ratio "
        "| Native values (µs/sample) | Process values (µs/sample) | Ratio |",
        "|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in rows:
        cells = [f"{r[mode]['microseconds_per_sample']:.1f}" for mode in MODES]
        lines.append(
            f"| {r['batch_size']:,} | {cells[0]} | {cells[1]} | {r['observables_ratio']:.3f} "
            f"| {cells[2]} | {cells[3]} | {r['values_ratio']:.3f} |"
        )
    return "\n".join(lines) + "\n"


def run(ctx):
    """Smoke: one 128-sample batch. Baseline: batches 128/512/1,024, 8,192 samples each."""
    if ctx.gammaloop_state is None:
        raise RuntimeError("gammaloop_transport needs the gg -> HHH state from prepare_gammaloop")
    params = json.loads(EXAMPLE_ARGS.read_text())
    params["state_folder"] = str(Path(ctx.gammaloop_state).absolute())
    common.write_json(ctx.output / "args.json", params)
    cpu = common.idle_cpus(ctx.cpus, 1)
    batch_sizes, samples = ([128], 128) if ctx.smoke else ([128, 512, 1024], 8192)
    command = [
        ctx.example("gammaloop_transport"), "--args", ctx.output / "args.json",
        "--worker", ctx.example("gammaloop_process"),
        "--batch-sizes", ",".join(map(str, batch_sizes)), "--samples", samples,
        "--output", ctx.output / "profile.json",
    ]
    with (ctx.output / "transport.log").open("w") as log:
        # Own session so a timeout or interrupt also stops the process-evaluator children.
        process = subprocess.Popen(
            common.pinned_command(cpu, list(map(str, command))), cwd=common.ROOT,
            stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
        )
        try:
            process.wait(timeout=3600)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
    if process.returncode:
        raise RuntimeError(f"gammaloop_transport exited with {process.returncode}; see transport.log")
    rows = summarize(json.loads((ctx.output / "profile.json").read_text()))
    if [r["batch_size"] for r in rows] != batch_sizes:
        raise RuntimeError("transport profile is missing batch sizes")
    common.write_json(ctx.output / "summary.json", dict(cpu=cpu[0], samples=samples, rows=rows))
    table = markdown(rows)
    (ctx.output / "table.md").write_text(table)
    return dict(
        summary=dict(cpu=cpu[0], samples_per_batch_size=samples, rows=rows),
        markdown=table,
        files=["profile.json", "summary.json", "table.md", "transport.log"],
    )
