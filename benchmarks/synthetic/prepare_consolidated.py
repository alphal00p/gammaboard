"""Freeze fixed inputs and external fixtures before a three-version comparison."""

import argparse
import json
import shutil
import subprocess
import tomllib
from copy import deepcopy
from pathlib import Path

import numpy as np

from benchmarks import common


def evaluator_config(config, method):
    """Override only the runtime method, keeping the captured state read-only."""
    if method not in ["SingleParametric", "SummedFunctionMap"]:
        raise ValueError("unsupported evaluator method")
    result = deepcopy(config)
    if result.get("kind") != "gammaloop":
        raise ValueError("evaluator method comparison requires gammaloop")
    preprocessing = result.setdefault("preprocessing", {})
    preprocessing["read_only"] = True
    preprocessing.setdefault("commands", []).append(
        f"set process string '[general]\nevaluator_method = \"{method}\"'"
    )
    return result


def point_stream(path, coordinates, evaluator, reference_sum):
    samples = [
        {"continuous": row.tolist(), "discrete": [], "sampler_weight": 1.0}
        for row in coordinates
    ]
    common.write_json(
        path,
        {
            "stratification": None,
            "samples": samples,
            "domain": {
                "rectangular": {
                    "continuous_dims": coordinates.shape[1],
                    "discrete_cardinalities": [],
                    "strata_dims": 0,
                }
            },
            "evaluator": evaluator,
            "training_projection_sum": reference_sum,
        },
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--nlo-stream", type=Path, required=True)
    parser.add_argument("--gg-hhh-card", type=Path, required=True)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--python", type=Path, required=True)
    parser.add_argument(
        "--cpus", help="22 distinct physical CPUs; omit only from an unrestricted shell"
    )
    args = parser.parse_args()
    root = args.root.resolve()
    target = root / "inputs/fixtures"
    target.mkdir(parents=True, exist_ok=True)
    if (root / "fixtures.json").exists():
        raise ValueError("fixtures are already frozen")
    for name in ["fixed_sampler.py", "fixed_cost_evaluator.py"]:
        shutil.copy2(Path(__file__).with_name(name), target / name)
    environment_path = root / "environment.json"
    if not environment_path.exists():
        cpus = (
            list(map(int, args.cpus.split(",")))
            if args.cpus
            else common.idle_cpus([c for c in common.physical_cpus() if c >= 8], 22)
        )
        if len(cpus) != 22 or len(set(cpus)) != 22:
            raise ValueError(
                "22 physical CPUs required; pass --cpus or prepare outside a restricted taskset"
            )
        common.write_json(
            environment_path,
            {
                "cpus": cpus,
                "host": common.machine_metadata(),
                "python": str(args.python.absolute()),
                "fixed_sampler": str(target / "fixed_sampler.py"),
            },
        )
    environment = json.loads(environment_path.read_text())
    if len(environment["cpus"]) != 22:
        raise ValueError("saved environment needs 22 physical CPUs")
    fixtures = {}

    def freeze(name, stream, evaluator, components, constant_value=None):
        data = json.loads(stream.read_text())
        fixtures[name] = {
            "stream": str(stream),
            "stream_sha256": common.file_hash(stream),
            "evaluator": evaluator,
            "components": components,
            "source_samples": len(data["samples"]),
            "reference_sum": data["training_projection_sum"],
            "constant_value": constant_value,
        }

    nlo = json.loads(args.nlo_stream.read_text())
    shutil.copy2(args.nlo_stream, target / "nlo.json")
    config = evaluator_config(nlo["evaluator"], "SummedFunctionMap")
    shutil.copytree(config["state_folder"], target / "nlo-state", dirs_exist_ok=True)
    config["state_folder"] = str(target / "nlo-state")
    freeze("nlo", target / "nlo.json", config, ["real", "imag"])

    gg = tomllib.loads(args.gg_hhh_card.read_text())["evaluator"]
    gg["training_projection"] = "real"
    gg.setdefault("preprocessing", {})["read_only"] = True
    shutil.copytree(gg["state_folder"], target / "gg-hhh-state", dirs_exist_ok=True)
    gg["state_folder"] = str(target / "gg-hhh-state")
    common.write_json(target / "gg-hhh-evaluator.json", gg)
    with (target / "capture.log").open("w") as log:
        subprocess.run(
            common.pinned_command(
                environment["cpus"][2:3],
                [
                    str(args.capture.resolve()),
                    "--evaluator",
                    str(target / "gg-hhh-evaluator.json"),
                    "--output",
                    str(target / "gg-hhh.json"),
                    "--samples",
                    "40000",
                    "--uniform",
                ],
            ),
            stdout=log,
            stderr=subprocess.STDOUT,
            check=True,
        )
    freeze("gg-hhh", target / "gg-hhh.json", gg, ["real", "imag"])
    if (
        not np.isfinite(fixtures["gg-hhh"]["reference_sum"])
        or fixtures["gg-hhh"]["reference_sum"] == 0
    ):
        raise ValueError("gg -> HHH fixture has no finite nonzero reference")

    rng = np.random.default_rng(1234)
    xyz = rng.random((10000, 3))
    symbolica = {
        "kind": "symbolica",
        "args": ["x", "y", "z"],
        "source": {"kind": "expression", "expr": "1+x*y+z^2"},
    }
    point_stream(
        target / "symbolica.json",
        xyz,
        symbolica,
        float(np.sum(1 + xyz[:, 0] * xyz[:, 1] + xyz[:, 2] ** 2)),
    )
    freeze("symbolica", target / "symbolica.json", symbolica, ["value"])

    evaluator = {
        "kind": "process_evaluator",
        "command": [environment["python"], str(target / "fixed_cost_evaluator.py")],
        "args": {"dimensions": 6},
    }
    for name, samples in [
        ("uniform-cost", 40000),
        ("straggler-cost", 40000),
        ("transition", 180000),
    ]:
        coordinates = rng.random((samples, 6))
        coordinates[:, -1] = 0.0001
        start, end = (60000, 120000) if name == "transition" else (0, samples)
        if name != "uniform-cost":
            coordinates[start:end, -1] = 0
            for offset in range(start, end, 1000):
                indices = rng.choice(1000, 20, replace=False) + offset
                coordinates[indices, -1] = 0.005
        point_stream(target / f"{name}.json", coordinates, evaluator, float(samples))
        freeze(name, target / f"{name}.json", evaluator, ["value"], constant_value=1.0)
    common.write_json(root / "fixtures.json", fixtures)
    manifest = {
        str(path.relative_to(target)): common.file_hash(path)
        for path in target.rglob("*")
        if path.is_file()
    }
    common.write_json(root / "fixture-manifest.json", manifest)
    print(
        json.dumps(
            {
                "fixtures": list(fixtures),
                "files": len(manifest),
                "cpus": environment["cpus"],
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
