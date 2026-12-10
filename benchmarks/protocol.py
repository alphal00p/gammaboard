"""Paired Rust/Python adapter timings; runnable from the normal optimized binary."""

import json
import math
import os
import shutil
import statistics
import subprocess
import time

from . import common as bench
from .figures import protocol_cycles, protocol_figure
from .reporting import publish


def execute(args):
    sizes = args.batch_sizes or [16, 64, 256, 1024, 4096, 16384, 32768, 131072]
    if len(set(sizes)) != len(sizes) or any(not 16 <= n <= 1048576 for n in sizes):
        raise ValueError("protocol batch sizes must be unique and in 16..1048576")
    repetitions = args.repetitions
    if not 1 <= repetitions <= 10:
        raise ValueError("protocol repetitions must be in 1..10")
    cpus = bench.idle_cpus(bench.physical_cpus(), 2)
    if len(cpus) != 2:
        raise ValueError("protocol measurement requires two physical cores")
    output = bench.fresh_directory(args.output)
    binary, hashes = bench.preserve_inputs(output, args.binary.resolve(strict=True))
    # The copied fixture preserves its relative SDK import; no build-time paths.
    source = output / "process_api/python"
    shutil.copytree(
        bench.ROOT / "process_api/python/src",
        source / "src",
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    (source / "tests").mkdir()
    shutil.copy2(
        bench.ROOT / "process_api/python/tests/runtime_fixture.py",
        source / "tests/runtime_fixture.py",
    )
    # Not resolve(): a venv interpreter is a symlink to one without its packages.
    python = str(args.python.absolute())
    start = time.monotonic()
    manifest = dict(
        experiment="process_api",
        schema_version=2,
        batch_sizes=sizes,
        repetitions=repetitions,
        cpus=cpus,
        python_executable=python,
        binary_sha256=bench.file_hash(binary),
        harness_files=hashes,
        status="running",
        elapsed_seconds=0,
        load_average=os.getloadavg(),
    )
    manifest.update(bench.machine_metadata())
    bench.write_json(output / "manifest.json", manifest)
    measurements = []
    try:
        for repeat in range(repetitions):
            # One helper process per repetition; each starts its own Python children.
            directory = output / f"repeat-{repeat}"
            config = dict(
                python=python,
                fixture=str(source / "tests/runtime_fixture.py"),
                output=str(directory),
                batch_sizes=sizes if repeat % 2 == 0 else sizes[::-1],
                child_cpu=cpus[1],
            )
            directory.mkdir()
            bench.write_json(directory / "config.json", config)
            remaining = (args.budget or 300 * repetitions) - (time.monotonic() - start)
            if remaining <= 0:
                raise TimeoutError("protocol time budget exhausted")
            result = subprocess.run(
                bench.pinned_command(
                    [cpus[0]],
                    [str(binary), "--json", "benchmark", "protocol", str(directory / "config.json")],
                ),
                cwd=bench.ROOT,
                capture_output=True,
                text=True,
                timeout=remaining,
            )
            (directory / "protocol.log").write_text(result.stderr)
            if result.returncode:
                raise RuntimeError(f"protocol helper failed; inspect {directory.name}/protocol.log")
            measurements.append(json.loads(result.stdout))
            bench.write_json(output / "measurements.json", dict(repetitions=measurements))
            print(f"protocol repetition {repeat + 1}/{repetitions} done", flush=True)
        manifest["status"] = "completed"
    except BaseException as error:
        manifest.update(status="incomplete", error=str(error) or type(error).__name__)
        raise
    finally:
        manifest["elapsed_seconds"] = time.monotonic() - start
        bench.write_json(output / "manifest.json", manifest)
    return output


def summarize(measurements):
    """Mean overhead per call for every repetition, operation, batch and feedback mode."""
    rows = []
    for repeat, measurement in enumerate(measurements["repetitions"]):
        for raw in measurement["rows"]:
            wall, callback = raw["wall_seconds"], raw["callback_seconds"]
            if (
                not wall
                or len(wall) != len(callback)
                or any(
                    not math.isfinite(w) or not math.isfinite(c) or c < 0 or w < c
                    for w, c in zip(wall, callback)
                )
            ):
                raise ValueError("invalid paired process timings")
            overhead = [w - c for w, c in zip(wall, callback)]
            rows.append(
                dict(
                    repeat=repeat,
                    operation=raw["operation"],
                    batch=raw["batch"],
                    feedback=raw["feedback"],
                    calls=len(wall),
                    wall_us=statistics.mean(wall) * 1e6,
                    callback_us=statistics.mean(callback) * 1e6,
                    overhead_us=statistics.mean(overhead) * 1e6,
                    overhead_median_us=statistics.median(overhead) * 1e6,
                    overhead_fraction=sum(overhead) / sum(wall),
                )
            )
    return rows


def headline(rows):
    """Median over repetitions of the per-cycle and per-sample overhead."""
    cycles = protocol_cycles(rows)
    table = []
    for role, feedback, batch in sorted({(c["role"], c["feedback"], c["batch"]) for c in cycles}):
        group = [
            c for c in cycles if (c["role"], c["feedback"], c["batch"]) == (role, feedback, batch)
        ]
        cycle = [c["cycle_us"] for c in group]
        table.append(
            dict(
                role=role,
                feedback=feedback,
                batch=batch,
                repetitions=len(group),
                cycle_us=statistics.median(cycle),
                cycle_min_us=min(cycle),
                cycle_max_us=max(cycle),
                sample_us=statistics.median(cycle) / batch,
            )
        )
    return table


def report(directory):
    path = directory / "measurements.json"
    measurements = json.loads(path.read_text()) if path.exists() else dict(repetitions=[])
    rows = summarize(measurements)
    table = headline(rows)
    bench.write_json(directory / "summary.json", dict(rows=rows, cycles=table))
    figures = [protocol_figure(rows, directory)] if rows else []
    notes = [
        "Real Rust adapters and Python SDK; no database. Three warmup calls are discarded; 32–128 measured calls per case (saved raw timings retain the actual counts). Startup is excluded and retained separately.",
        "Overhead is adapter wall time minus the matching Python callback time, averaged over the calls of one repetition. Lines show the median and bands the full range across repetitions; each repetition is a separate helper process, and every other one runs the batch sizes in reverse.",
        "Overhead includes packing, validation, pipes, native generation decoding/evaluator accumulation, result cleanup and scheduling. It is not pure wire latency. Sampler cycles with feedback sum generation and feedback costs at the same batch size.",
        "The generic evaluator returns per-sample values over IPC in both modes for accumulation; enabling feedback additionally retains weighted values. Similar evaluator curves are expected.",
    ]
    return publish(directory, "Process API overhead", table, figures, notes)


PAPER_BATCH_SIZES = [16, 64, 256, 1024, 4096, 16384, 32768, 131072]


def markdown(cycles):
    lookup = {(r["role"], r["feedback"], r["batch"]): r for r in cycles}
    columns = [("sampler", False), ("sampler", True), ("evaluator", False), ("evaluator", True)]
    lines = [
        "Overhead per call cycle in µs, per sample in parentheses; median over repetitions.",
        "",
        "| Samples per call | Sampler | Sampler + feedback | Evaluator | Evaluator + feedback |",
        "|---:|---:|---:|---:|---:|",
    ]
    for batch in sorted({r["batch"] for r in cycles}):
        cells = [
            f'{row["cycle_us"]:,.0f} ({row["sample_us"]:.2g})' if row else "—"
            for row in (lookup.get((role, feedback, batch)) for role, feedback in columns)
        ]
        lines.append(f"| {batch:,} | " + " | ".join(cells) + " |")
    return "\n".join(lines)


def run(ctx):
    from .cli import family, run_family

    sizes = [16, 4096] if ctx.smoke else PAPER_BATCH_SIZES
    repetitions = 1 if ctx.smoke else 3
    run_family(
        family(ctx, "protocol", ctx.output, "--batch-sizes", *sizes, "--repetitions", repetitions)
    )
    cycles = json.loads((ctx.output / "summary.json").read_text())["cycles"]
    return dict(
        summary=dict(cycles=cycles),
        markdown=markdown(cycles),
        files=["report.html", "overhead.png", "overhead.pdf"],
    )
