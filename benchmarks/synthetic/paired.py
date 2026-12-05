"""Alternate immutable main/current binaries on identical synthetic workloads."""

import argparse
import hashlib
import json
import os
import shutil
import socket
import statistics
import subprocess
from dataclasses import asdict, replace
from pathlib import Path
from types import SimpleNamespace

from benchmarks import common
from benchmarks.synthetic.suite import Case, cases, run_case


def extended_cases():
    plan = [
        replace(c, samples=8000000 if c.payload == "values" else 4000000)
        if c.family == "core" and c.delay_us == 0
        else c
        for c in cases()
    ]
    for window in [0, 1000, 5000, 20000]:
        plan.append(
            Case(
                "stragglers",
                "values",
                0,
                window,
                160000,
                slow_fraction=0.02,
                slow_seconds=0.005,
            )
        )
        plan.append(Case("cpu", "values", 0, window, 800000, cpu_iterations=100000))
        for histograms, samples in [(16, 400000), (64, 160000)]:
            plan.append(
                Case(
                    f"layout{histograms}x128",
                    "sparse",
                    100,
                    window,
                    samples,
                    histograms=histograms,
                    bins=128,
                )
            )
    for workers in [2, 4]:
        for window in [0, 1000, 20000]:
            plan.append(
                Case(
                    f"workers{workers}", "values", 100, window, 160000, workers=workers
                )
            )
    for window in [0, 20000]:
        plan.append(Case("cap2048", "sparse", 1000, window, 160000, max_batch=2048))
    # Controls for both instrumentation overhead and within-window timelines.
    for window in [0, 1000, 20000]:
        for trace in [False, True]:
            plan.append(
                Case(
                    "trace-on" if trace else "trace-off",
                    "values",
                    100,
                    window,
                    400000,
                    trace=trace,
                )
            )
    return plan


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def snapshot(root, binary, worker, directory):
    directory.mkdir(parents=True)
    for source, name in [
        (binary, "gammaboard"),
        (binary.with_name("gb"), "gb"),
        (worker, "synthetic_evaluator"),
    ]:
        shutil.copy2(source, directory / name)
    shutil.copytree(root / "migrations", directory / "migrations")
    with (directory / "source.tar").open("wb") as out:
        subprocess.run(["git", "archive", "HEAD"], cwd=root, stdout=out, check=True)
    manifest = {
        "build_info": json.loads(
            subprocess.check_output(
                [str(directory / "gammaboard"), "build-info"], text=True
            )
        ),
        "profile": binary.parent.name,
        "binary_version": subprocess.check_output(
            [str(directory / "gammaboard"), "--version"], text=True
        ).strip(),
        "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
        "rustflags": os.environ.get("RUSTFLAGS", ""),
        "commit": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=root, text=True
        ).strip(),
        "diff": subprocess.check_output(["git", "diff", "HEAD"], cwd=root, text=True),
        "files": {
            str(p.relative_to(directory)): digest(p)
            for p in directory.rglob("*")
            if p.is_file()
        },
    }
    if manifest["diff"]:
        raise RuntimeError("commit measurement code before freezing binaries")
    common.write_json(directory / "manifest.json", manifest)


def report(output):
    rows = [
        json.loads(p.read_text()) for p in output.glob("*/trial-*/measurement.json")
    ]
    common.write_json(output / "measurements.json", rows)
    grouped = {}
    for row in rows:
        grouped.setdefault(row["case"], {}).setdefault(row["branch"], []).append(row)
    lines = [
        "# Main/current pipeline comparison",
        "",
        "Time includes task initialization and final publication. Each row uses identical work and automatic batching; positive speedup favors current. Runs alternate on the same CPU set. Raw trials preserve load, telemetry and scientific checks.",
        "",
        "| Case | Main seconds (range) | Current seconds (range) | Speedup | Pairs |",
        "|---|---:|---:|---:|---:|",
    ]
    summary = []
    for key, branches in grouped.items():
        if not all(b in branches for b in ["main", "current"]):
            continue
        stats = {b: [r["task_seconds"] for r in branches[b]] for b in branches}
        avg = {b: statistics.mean(v) for b, v in stats.items()}
        speedup = avg["main"] / avg["current"]

        def cell(b, avg=avg, stats=stats):
            return f"{avg[b]:.3f} ({min(stats[b]):.3f}–{max(stats[b]):.3f})"

        lines.append(
            f"| {key} | {cell('main')} | {cell('current')} | {speedup:.3f}× | {min(map(len, stats.values()))} |"
        )
        summary.append(
            {
                "case": key,
                "speedup": speedup,
                "main": stats["main"],
                "current": stats["current"],
            }
        )
    (output / "report.md").write_text("\n".join(lines) + "\n")
    common.write_json(output / "summary.json", summary)


def write_expected(output, plan, repeats):
    if repeats < 1:
        raise ValueError("repetitions must be positive")
    common.write_json(
        output / "expected-cohort.json",
        [
            [branch, repeat, c.key]
            for repeat in range(repeats)
            for c in plan
            for branch in ["main", "current"]
        ],
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--baseline-root", type=Path, required=True)
    parser.add_argument("--baseline-binary", type=Path, required=True)
    parser.add_argument("--current-binary", type=Path, required=True)
    parser.add_argument("--baseline-worker", type=Path, required=True)
    parser.add_argument("--current-worker", type=Path, required=True)
    parser.add_argument("--cpus", help="comma-separated eleven physical CPUs")
    parser.add_argument("--filter", default="")
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--pilot", action="store_true")
    parser.add_argument("--port-offset", type=int, default=450)
    args = parser.parse_args()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    plan = [c for c in extended_cases() if args.filter in c.key]
    if args.pilot:
        plan = [replace(c, samples=max(20000, c.window)) for c in plan]
    environment = args.output / "environment.json"
    cpus = (
        json.loads(environment.read_text())["cpus"]
        if environment.exists()
        else [int(c) for c in args.cpus.split(",")]
        if args.cpus
        else common.idle_cpus(common.physical_cpus(), 11)
    )
    if (
        len(cpus) != 11
        or len(set(cpus)) != 11
        or not set(cpus) <= set(common.physical_cpus())
    ):
        raise ValueError("eleven distinct available physical CPUs required")
    for port in [4000 + args.port_offset, 5400 + args.port_offset]:
        with socket.socket() as sock:
            if sock.connect_ex(("127.0.0.1", port)) == 0:
                raise RuntimeError(f"private benchmark port {port} is occupied")
    plan_path = args.output / "plan.json"
    serialized_plan = [asdict(c) for c in plan]
    if plan_path.exists() and json.loads(plan_path.read_text()) != serialized_plan:
        raise ValueError("saved plan differs; use a new output directory")
    common.write_json(plan_path, serialized_plan)
    write_expected(args.output, plan, args.repeats)
    if not environment.exists():
        common.write_json(
            environment, {"cpus": cpus, "host": common.machine_metadata()}
        )
    root = Path(__file__).resolve().parents[2]
    for branch, repo, binary, worker in [
        ("main", args.baseline_root, args.baseline_binary, args.baseline_worker),
        ("current", root, args.current_binary, args.current_worker),
    ]:
        frozen = args.output / "inputs" / branch
        if not frozen.exists():
            snapshot(repo, binary.resolve(), worker.resolve(), frozen)
        manifest = json.loads((frozen / "manifest.json").read_text())
        for name, expected in manifest["files"].items():
            if digest(frozen / name) != expected:
                raise ValueError(f"frozen input changed: {branch}/{name}")
        (args.output / branch).mkdir(exist_ok=True)
    for repeat in range(args.repeats):
        ordered = plan if repeat % 2 == 0 else list(reversed(plan))
        for index, case in enumerate(ordered):
            order = (
                ["main", "current"]
                if (index + repeat) % 2 == 0
                else ["current", "main"]
            )
            for branch in order:
                directory = args.output / branch / f"trial-{repeat:02d}-{case.key}"
                if (directory / "measurement.json").exists():
                    continue
                if directory.exists():
                    raise RuntimeError(f"incomplete trial preserved: {directory}")
                frozen = args.output / "inputs" / branch
                os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(frozen / "migrations")
                if case.trace:
                    os.environ["GAMMABOARD_PIPELINE_TRACE_DIR"] = str(
                        directory / "trace"
                    )
                else:
                    os.environ.pop("GAMMABOARD_PIPELINE_TRACE_DIR", None)
                print(f"BRANCH {branch}", flush=True)
                row = run_case(
                    SimpleNamespace(
                        output=args.output / branch,
                        binary=frozen / "gammaboard",
                        worker=frozen / "synthetic_evaluator",
                        port_offset=args.port_offset,
                    ),
                    case,
                    repeat,
                    cpus,
                )
                row["branch"] = branch
                common.write_json(directory / "measurement.json", row)
                report(args.output)


if __name__ == "__main__":
    main()
