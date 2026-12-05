"""NLO fixed-input protocol comparison; no model changes or external checkpoints."""

import argparse
import json
import math
import os
import shutil
from pathlib import Path
from types import SimpleNamespace

from benchmarks import common
from benchmarks.gammaloop_ab import inline
from benchmarks.synthetic import paired
from benchmarks.synthetic.suite import Case, run_case


def check(bundle, case):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    if task["state"] != "completed" or task["samples"] != case.samples:
        raise ValueError("incomplete replay")
    output = task["snapshot"]["persisted_output"]
    estimate = output if case.payload == "values" else output["estimate"]
    components = {
        c["name"]: c["state"]
        for c in estimate["components"]
        if c["name"] in ["real", "imag"]
    }
    for state in components.values():
        if state["count"] != case.samples or not math.isfinite(
            state["sum_weighted_value"]
        ):
            raise ValueError("invalid replay estimate")
    histograms = output.get("bundle", {}).get("histograms", {})
    if (case.payload == "values") != (len(histograms) == 0):
        raise ValueError("wrong observable coverage")
    if any(h["sample_count"] != case.samples for h in histograms.values()):
        raise ValueError("incomplete replay histograms")
    return {"valid": True, "components": components, "histograms": len(histograms)}


def make_card(case, config, stream, python, script):
    accumulator = (
        "gammaloop"
        if case.payload != "values"
        else {
            "kind": "vector",
            "components": ["real", "imag"],
            "training_projection": {"kind": "component", "name": "real"},
        }
    )
    sampler = {
        "kind": "process_sampler",
        "command": [str(python), str(script)],
        "args": {"path": str(stream), "window": case.window},
    }
    return f'''name = "{case.key}"
evaluator = {inline(config)}
evaluator_requirements = {{ bench_evaluator = 1 }}
sampler_requirements = {{ bench_sampler = 1 }}
[evaluator_runner_params]
performance_snapshot_interval_ms = 500
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 2000
performance_snapshot_interval_ms = 500
[sampler_aggregator_runner_params.queue]
max_batch_size = {case.max_batch}
max_generation_size = {case.max_generation}
[[task_queue]]
name = "measure"
kind = "sample"
checkpoint = {{ interval_seconds = 0.0, interval_samples = 0 }}
stop_condition = {{ max_samples = {case.samples} }}
accumulator = {{ config = {inline(accumulator)} }}
sampler = {{ config = {inline(sampler)} }}
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--paired-output", type=Path, required=True)
    parser.add_argument("--stream", type=Path, required=True)
    parser.add_argument("--python", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--port-offset", type=int, default=450)
    parser.add_argument("--workers", type=int, default=8)
    parser.add_argument("--windows", default="0,1000,5000,20000")
    parser.add_argument("--name", default="nlo-replay")
    parser.add_argument("--trace", action="store_true")
    args = parser.parse_args()
    parent = args.paired_output.resolve()
    data = json.loads(args.stream.read_text())
    windows = [int(value) for value in args.windows.split(",")]
    if args.workers < 1 or any(
        w < 0 or (w and len(data["samples"]) % w) for w in windows
    ):
        raise ValueError("positive worker count and complete windows required")
    if args.name in ["", ".", ".."] or Path(args.name).name != args.name:
        raise ValueError("name must be one directory component")
    output = parent / args.name
    output.mkdir(exist_ok=True)
    script = parent / "replay-inputs" / "replay_sampler.py"
    if not script.exists():
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(Path(__file__).with_name("replay_sampler.py"), script)
    plan = [
        Case(
            "nlo-replay",
            payload,
            0,
            window,
            len(data["samples"]),
            workers=args.workers,
            max_batch=32768,
            max_generation=262144,
            trace=args.trace,
        )
        for payload in ["values", "full"]
        for window in windows
    ]
    inputs_path = output / "inputs.json"
    previous = json.loads(inputs_path.read_text()) if inputs_path.exists() else None
    environment = json.loads((parent / "environment.json").read_text())
    cpus = previous["cpus"] if previous else environment["cpus"][: 3 + args.workers]
    if len(cpus) < 3 + args.workers:
        candidates = [
            c
            for c in common.physical_cpus()
            if c not in cpus and c not in environment.get("observer_cpus", [])
        ]
        cpus += common.idle_cpus(candidates, 3 + args.workers - len(cpus))
    if len(cpus) != 3 + args.workers or len(set(cpus)) != len(cpus):
        raise ValueError("insufficient distinct physical CPUs")
    inputs = {
        "stream_sha256": common.file_hash(args.stream),
        "python": str(args.python.absolute()),
        "script_sha256": common.file_hash(script),
        "cpus": cpus,
        "workers": args.workers,
        "windows": windows,
        "trace": args.trace,
    }
    if previous and previous != inputs:
        raise ValueError("saved replay inputs differ; use a new cohort name")
    common.write_json(inputs_path, inputs)
    paired.write_expected(output, plan, args.repeats)
    for repeat in range(args.repeats):
        for i, case in enumerate(plan if repeat % 2 == 0 else list(reversed(plan))):
            for branch in (
                ["main", "current"] if (i + repeat) % 2 == 0 else ["current", "main"]
            ):
                branch_out = output / branch
                branch_out.mkdir(exist_ok=True)
                directory = branch_out / f"trial-{repeat:02d}-{case.key}"
                if (directory / "measurement.json").exists():
                    continue
                frozen = parent / "inputs" / branch
                os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(frozen / "migrations")
                if case.trace:
                    os.environ["GAMMABOARD_PIPELINE_TRACE_DIR"] = str(
                        directory / "trace"
                    )
                else:
                    os.environ.pop("GAMMABOARD_PIPELINE_TRACE_DIR", None)

                def card(c, worker):
                    return make_card(
                        c,
                        data["evaluator"],
                        args.stream.resolve(),
                        args.python.absolute(),
                        script,
                    )

                print(f"BRANCH {branch}", flush=True)
                row = run_case(
                    SimpleNamespace(
                        output=branch_out,
                        binary=frozen / "gammaboard",
                        worker=frozen / "synthetic_evaluator",
                        port_offset=args.port_offset,
                        max_connections=256 if case.workers > 8 else 128,
                        card_factory=card,
                        scientific_check=check,
                    ),
                    case,
                    repeat,
                    cpus,
                )
                row["branch"] = branch
                common.write_json(directory / "measurement.json", row)
                paired.report(output)


if __name__ == "__main__":
    main()
