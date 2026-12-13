"""Verify that trials of one workload agree on moments and layouts, and cleaned up."""

import json
import math
from collections import defaultdict

from benchmarks import common
from benchmarks.common import histograms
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
    for name, histogram in histograms(output).items():
        result[f"histogram/{name}/count"] = histogram["sample_count"]
        for i, bin_ in enumerate(histogram["bins"]):
            for field in BIN_MOMENTS:
                result[f"histogram/{name}/{i}/{field}"] = bin_[field]
    return result


def layouts(bundle):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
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
        for name, h in histograms(task["snapshot"]["persisted_output"]).items()
    }


def verify(output):
    groups = defaultdict(list)
    trials = []
    for directory in output.glob("*/trial-*"):
        if not (directory / "measurement.json").exists():
            raise ValueError(f"incomplete trial {directory}")
        row = json.loads((directory / "measurement.json").read_text())
        cleanup = json.loads((directory / "cleanup.json").read_text())
        if (
            not cleanup["clean"]
            or cleanup["errors"]
            or cleanup["retained"]
        ):
            raise ValueError(f"private instance not fully removed: {directory}")
        if not row["scientific"]["valid"]:
            raise ValueError(f"invalid scientific output: {directory}")
        case = Case(**json.loads((directory / "case.json").read_text()))
        key = (
            case.samples,
            case.payload == "values",
            json.dumps(evaluator_args(case)["observables"], sort_keys=True),
        )
        bundle = json.loads((directory / "results.json").read_text())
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
        if missing:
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
    result = {
        "valid": True,
        "trials": len(trials),
        "groups": len(groups),
        "moment_comparisons": checked,
        "max_scaled_moment_difference": largest,
        "samples": sum(r["samples"] for r in trials),
        "allocated_core_hours": sum(r["allocated_core_seconds"] for r in trials) / 3600,
    }
    common.write_json(output / "verification.json", result)
    return result
