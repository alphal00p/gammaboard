"""Detailed traces for matched allocation/straggler/layout controls."""

import argparse
import json
import os
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace

from benchmarks import common
from benchmarks.synthetic import paired
from benchmarks.synthetic.suite import Case, run_case
from benchmarks.synthetic.trace_report import summarize


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parent", type=Path)
    parser.add_argument("--repeats", type=int, default=2)
    args = parser.parse_args()
    parent = args.parent.resolve()
    cpus = json.loads((parent / "environment.json").read_text())["cpus"]
    output = parent / "targeted-traces"
    output.mkdir(exist_ok=True)
    plan = [
        Case("cap1024", "sparse", 1000, 20000, 160000),
        Case("cap2048", "sparse", 1000, 20000, 160000, max_batch=2048),
        Case(
            "stragglers",
            "values",
            0,
            1000,
            160000,
            slow_fraction=0.02,
            slow_seconds=0.005,
        ),
        Case(
            "stragglers",
            "values",
            0,
            20000,
            160000,
            slow_fraction=0.02,
            slow_seconds=0.005,
        ),
        Case("layout64x128", "sparse", 100, 5000, 160000, histograms=64, bins=128),
    ]
    paired.write_expected(output, plan, args.repeats)
    for repeat in range(args.repeats):
        for index, base in enumerate(plan if repeat % 2 == 0 else list(reversed(plan))):
            case = replace(base, trace=True)
            for branch in (
                ["main", "current"]
                if (index + repeat) % 2 == 0
                else ["current", "main"]
            ):
                out = output / branch
                out.mkdir(exist_ok=True)
                directory = out / f"trial-{repeat:02d}-{case.key}"
                if (directory / "measurement.json").exists():
                    continue
                frozen = parent / "inputs" / branch
                os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(frozen / "migrations")
                os.environ["GAMMABOARD_PIPELINE_TRACE_DIR"] = str(directory / "trace")
                print(f"BRANCH {branch}", flush=True)
                row = run_case(
                    SimpleNamespace(
                        output=out,
                        binary=frozen / "gammaboard",
                        worker=frozen / "synthetic_evaluator",
                        port_offset=450,
                    ),
                    case,
                    repeat,
                    cpus,
                )
                row["branch"] = branch
                common.write_json(directory / "measurement.json", row)
                summarize(directory)
                paired.report(output)


if __name__ == "__main__":
    main()
