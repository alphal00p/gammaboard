"""Verify paired scientific outputs, frozen inputs and private-instance cleanup."""

import argparse
import json
import math
import tomllib
from collections import defaultdict
from pathlib import Path

from benchmarks import common
from benchmarks.synthetic.suite import Case, evaluator_args

MOMENTS = ["count", "sum_abs", "sum_cu", "sum_four", "sum_sq", "sum_weighted_value"]
BIN_MOMENTS = ["entry_count", "sum_weights", "sum_weights_squared"]


def moments(bundle):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    output = task["snapshot"]["persisted_output"]
    estimate = output.get("estimate", output)
    result = {}
    for component in estimate["components"]:
        if component["name"] not in ["value", "real", "imag"]:
            continue
        name = "real" if component["name"] == "value" else component["name"]
        for field in MOMENTS:
            result[f"component/{name}/{field}"] = component["state"][field]
    for name, histogram in output.get("bundle", {}).get("histograms", {}).items():
        result[f"histogram/{name}/count"] = histogram["sample_count"]
        for i, bin_ in enumerate(histogram["bins"]):
            for field in BIN_MOMENTS:
                result[f"histogram/{name}/{i}/{field}"] = bin_[field]
    return result


def layouts(bundle):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    histograms = (
        task["snapshot"]["persisted_output"].get("bundle", {}).get("histograms", {})
    )
    fields = [
        "kind",
        "title",
        "x_min",
        "x_max",
        "include_upper_edge",
        "log_x_axis",
        "log_y_axis",
        "phase",
        "value_transform",
        "type_description",
        "discrete_min_bin_id",
        "discrete_ordering",
        "supports_misbinning_mitigation",
    ]
    return {
        name: {
            "metadata": {k: h.get(k) for k in fields},
            "bins": [
                {k: b.get(k) for k in ["bin_id", "label", "x_min", "x_max"]}
                for b in h["bins"]
            ],
        }
        for name, h in histograms.items()
    }


def verify(output, allow_incomplete=False):
    groups = defaultdict(list)
    trials = []
    pending = []
    replay_components = []
    replay_reference = None
    for directory in output.glob("*/trial-*"):
        if not (directory / "measurement.json").exists():
            if allow_incomplete:
                pending.append(str(directory))
                continue
            raise ValueError(f"incomplete trial {directory}")
        row = json.loads((directory / "measurement.json").read_text())
        cleanup = json.loads((directory / "cleanup.json").read_text())
        if (
            not cleanup["clean"]
            or cleanup["errors"]
            or Path(cleanup["runtime_directory"]).exists()
        ):
            raise ValueError(f"private instance not fully removed: {directory}")
        if not row["scientific"]["valid"]:
            raise ValueError(f"invalid scientific output: {directory}")
        case = Case(**json.loads((directory / "case.json").read_text()))
        if case.family == "nlo-replay":
            expected_hash = json.loads((output / "inputs.json").read_text())[
                "stream_sha256"
            ]
            hashes = {d.get("sha256") for d in row.get("sampler_diagnostics", []) if d}
            if hashes != {expected_hash}:
                raise ValueError(f"replay input hash not verified: {directory}")
        key = (
            case.samples,
            case.payload == "values",
            json.dumps(evaluator_args(case)["observables"], sort_keys=True),
        )
        # Real replay has a separate verifier grouping by its fixed input stream.
        if case.family == "nlo-replay":
            key = (case.samples, case.payload)
        bundle = json.loads((directory / "results.json").read_text())
        if case.family == "nlo-replay":
            common_moments = {
                k: v
                for k, v in moments(bundle).items()
                if k.startswith("component/")
                and k.rsplit("/", 1)[-1]
                in ["count", "sum_weighted_value", "sum_abs", "sum_sq"]
            }
            replay_components.append((directory, common_moments))
            if replay_reference is None:
                card = tomllib.loads((directory / "run.toml").read_text())
                stream_path = Path(
                    card["task_queue"][0]["sampler"]["config"]["args"]["path"]
                )
                if common.file_hash(stream_path) != expected_hash:
                    raise ValueError("saved replay stream changed")
                replay_reference = json.loads(stream_path.read_text())[
                    "training_projection_sum"
                ]
        groups[key].append((directory, moments(bundle), layouts(bundle)))
        trials.append(row)
    expected_path = output / "expected-cohort.json"
    missing = []
    if expected_path.exists():
        expected = {tuple(row) for row in json.loads(expected_path.read_text())}
        actual = {(r["branch"], r["repeat"], r["case"]) for r in trials}
        if actual - expected:
            raise ValueError("unexpected trials in the cohort")
        missing = sorted(expected - actual)
        if missing and not allow_incomplete:
            raise ValueError(f"missing {len(missing)} planned trials")
    largest = 0.0
    checked = 0
    for rows in groups.values():
        _, reference, reference_layout = rows[0]
        for directory, current, current_layout in rows[1:]:
            if reference_layout != current_layout:
                raise ValueError(f"histogram layout changed: {directory}")
            if reference.keys() != current.keys():
                raise ValueError(f"observable/component coverage changed: {directory}")
            for name, value in current.items():
                expected = reference[name]
                delta = abs(value - expected)
                largest = max(largest, delta / max(1, abs(expected)))
                if not math.isclose(value, expected, rel_tol=1e-10, abs_tol=1e-9):
                    raise ValueError(
                        f"moment differs: {directory}/{name}: {value} != {expected}"
                    )
                checked += 1
    replay_checked = 0
    replay_difference = 0.0
    if replay_components:
        reference = replay_components[0][1]
        for directory, current in replay_components:
            if current.keys() != reference.keys():
                raise ValueError("replay component coverage changed")
            for name, value in current.items():
                if not math.isclose(
                    value, reference[name], rel_tol=1e-10, abs_tol=1e-9
                ):
                    raise ValueError(
                        f"full/values replay moment differs: {directory}/{name}"
                    )
                replay_difference = max(
                    replay_difference,
                    abs(value - reference[name]) / max(1, abs(reference[name])),
                )
                replay_checked += 1
            if not math.isclose(
                current["component/real/sum_weighted_value"],
                replay_reference,
                rel_tol=1e-10,
                abs_tol=1e-9,
            ):
                raise ValueError(
                    "replayed integral differs from the standalone capture"
                )
    result = {
        "valid": True,
        "complete": not pending and not missing,
        "pending_trials": pending,
        "missing_planned_trials": missing,
        "trials": len(trials),
        "groups": len(groups),
        "moment_comparisons": checked,
        "replay_common_moment_comparisons": replay_checked,
        "replay_common_max_scaled_difference": replay_difference,
        "replay_capture_sum_matches": True if replay_components else None,
        "max_scaled_moment_difference": largest,
        "samples": sum(r["samples"] for r in trials),
        "allocated_core_hours": sum(r["allocated_core_seconds"] for r in trials) / 3600,
    }
    common.write_json(output / "verification.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--allow-incomplete", action="store_true")
    args = parser.parse_args()
    print(json.dumps(verify(args.output, args.allow_incomplete), indent=2))


if __name__ == "__main__":
    main()
