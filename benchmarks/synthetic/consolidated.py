"""Fixed-stream trials: run card, result moments, validation and report."""

import json
import math
import statistics
from collections import Counter, defaultdict
from pathlib import Path

from benchmarks import common
from benchmarks.common import histograms, inline
from benchmarks.synthetic import suite
from benchmarks.synthetic.trace_report import describe_trace
from benchmarks.synthetic.verify import layouts, MOMENTS, BIN_MOMENTS


def moments(bundle):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    output = task["snapshot"]["persisted_output"]
    result = {}
    for component in output.get("estimate", output)["components"]:
        for field in MOMENTS:
            result[f"component/{component['name']}/{field}"] = component["state"][field]
    for name, histogram in histograms(output).items():
        result[f"histogram/{name}/count"] = histogram["sample_count"]
        bins = [(str(i), b) for i, b in enumerate(histogram["bins"])]
        bins += [
            (flow, histogram.get(flow) or {})
            for flow in ["underflow_bin", "overflow_bin"]
        ]
        for index, bin_ in bins:
            for field in [*BIN_MOMENTS, "mitigated_fill_count"]:
                result[f"histogram/{name}/{index}/{field}"] = bin_.get(field, 0)
        for field in [
            "in_range_entry_count",
            "mitigated_cluster_count",
            "nan_value_count",
        ]:
            result[f"histogram/{name}/statistics/{field}"] = histogram.get(
                "statistics", {}
            ).get(field, 0)
    return result


def make_card(case, spec, fixture, environment, version, policy):
    if fixture is None:
        text = suite.card(case, Path(version["worker"]))
        text = text.replace(
            'kind = "sample"\n',
            'kind = "sample"\ncheckpoint = { interval_seconds = 0.0, interval_samples = 0 }\n',
        )
    else:
        evaluator = fixture["evaluator"]
        components = fixture["components"]
        accumulator = (
            "gammaloop"
            if case.payload == "full"
            else {
                "kind": "vector",
                "components": components,
                "training_projection": {"kind": "component", "name": components[0]},
            }
        )
        sampler = {
            "kind": "process_sampler",
            "command": [environment["python"], environment["fixed_sampler"]],
            "args": {
                "path": fixture["stream"],
                "window": case.window,
                "samples": case.samples,
            },
        }
        text = f"""name = "{case.key}"
evaluator = {inline(evaluator)}
evaluator_requirements = {{ bench_evaluator = 1 }}
sampler_requirements = {{ bench_sampler = 1 }}
[evaluator_runner_params]
performance_snapshot_interval_ms = 2000
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 2000
performance_snapshot_interval_ms = 2000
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
"""
    if policy is not None:
        text = text.replace(
            "[sampler_aggregator_runner_params.queue]\n",
            f'[sampler_aggregator_runner_params.queue]\ntraining_scheduling = "{policy}"\n',
        )
    return text


def annotate(row, directory, case, fixture):
    """Add what `validate` and `report` read beyond `suite.run_case`'s measurement."""
    if fixture:
        row["stream_sha256"] = fixture["stream_sha256"]
        row["reference"] = {
            "sum": fixture["reference_sum"],
            "source_samples": fixture["source_samples"],
            "component": fixture["components"][0],
        }
    if case.trace:
        row["allocation"] = describe_trace(directory, case)
        policies = Counter()
        for file in (directory / "trace").glob("*.jsonl"):
            for line in file.read_text().splitlines():
                e = json.loads(line)
                if e.get("name", "").startswith("schedule_"):
                    policies[e["name"]] += 1
        row["policies"] = dict(policies)
    return row


def scientific_check(bundle, case):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    if task["state"] != "completed" or task["samples"] != case.samples:
        raise ValueError("incomplete fixed-work task")
    output = task["snapshot"]["persisted_output"]
    components = output.get("estimate", output)["components"]
    for component in components:
        if component["state"]["count"] != case.samples:
            raise ValueError("component sample count differs")
    if not all(math.isfinite(v) for v in moments(bundle).values()):
        raise ValueError("non-finite scientific output")
    observed = histograms(output)
    if (case.payload == "values") != (not observed):
        raise ValueError("incorrect observable coverage")
    if any(h["sample_count"] != case.samples for h in observed.values()):
        raise ValueError("incomplete observable output")
    return {"valid": True, "histograms": len(observed)}


def validate(output, allow_incomplete=False, cache=None):
    cache = cache if cache is not None else {}
    parsed_cache = cache.setdefault("parsed", {})
    comparison_cache = cache.setdefault("comparisons", {})
    expected = {
        tuple(row) for row in json.loads((output / "expected-cohort.json").read_text())
    }
    actual = set()
    groups = defaultdict(list)
    checks = 0
    maximum = 0.0
    rows = []
    for path in output.glob("*/trial-*/measurement.json"):
        files = [
            path,
            path.parent / "results.json",
            path.parent / "cleanup.json",
            path.parent / "case.json",
        ]
        stamp = tuple((p.stat().st_mtime_ns, p.stat().st_size) for p in files)
        cached = parsed_cache.get(path)
        if cached is None or cached[0] != stamp:
            row = json.loads(path.read_text())
            cleanup = json.loads((path.parent / "cleanup.json").read_text())
            if (
                not cleanup["clean"]
                or cleanup["errors"]
                or cleanup["retained"]
            ):
                raise ValueError(f"unclean trial {path}")
            bundle = json.loads((path.parent / "results.json").read_text())
            case = suite.Case(**json.loads((path.parent / "case.json").read_text()))
            (scientific_check if row.get("fixture") else suite.scientific_result)(
                bundle, case
            )
            if row.get("stream_sha256"):
                diagnostics = [d for d in row["sampler_diagnostics"] if d]
                if not diagnostics or any(
                    d.get("sha256") != row["stream_sha256"]
                    or d["position"] != row["samples"]
                    or d["pending"]
                    or d["returned"] != (row["samples"] if row["window"] else 0)
                    for d in diagnostics
                ):
                    raise ValueError(f"replay/feedback accounting failed: {path}")
                reference = row["reference"]
                component = reference["component"]
                per_stream = (
                    moments(bundle)[f"component/{component}/sum_weighted_value"]
                    * reference["source_samples"]
                    / row["samples"]
                )
                if not math.isclose(
                    per_stream, reference["sum"], rel_tol=1e-10, abs_tol=1e-9
                ):
                    raise ValueError(f"fixed-input reference differs: {path}")
            parsed_cache[path] = (stamp, row, moments(bundle), layouts(bundle))
        stamp, row, values, layout = parsed_cache[path]
        rows.append(row)
        actual.add((row["branch"], row["repeat"], row["case"]))
        groups[row["case"]].append((path, values, layout, stamp))
    if actual - expected or (expected - actual and not allow_incomplete):
        raise ValueError(
            f"cohort coverage differs: missing={len(expected-actual)}, extra={len(actual-expected)}"
        )
    for entries in groups.values():
        reference_path, reference, layout, reference_stamp = entries[0]
        for path, current, current_layout, stamp in entries[1:]:
            key_pair = (reference_path, reference_stamp, path, stamp)
            if key_pair in comparison_cache:
                count, difference = comparison_cache[key_pair]
                checks += count
                maximum = max(maximum, difference)
                continue
            difference = 0.0
            if current.keys() != reference.keys() or current_layout != layout:
                raise ValueError(f"scientific layout differs: {path}")
            for key, value in current.items():
                target = reference[key]
                difference = max(difference, abs(value - target) / max(1, abs(target)))
                same = (
                    value == target
                    if isinstance(value, int) and isinstance(target, int)
                    else math.isclose(value, target, rel_tol=1e-10, abs_tol=1e-9)
                )
                if not same:
                    raise ValueError(f"scientific moment differs: {path}/{key}")
                checks += 1
            maximum = max(maximum, difference)
            comparison_cache[key_pair] = (len(current), difference)
    result = {
        "valid": True,
        "complete": actual == expected,
        "trials": len(rows),
        "missing": len(expected - actual),
        "moment_comparisons": checks,
        "max_scaled_difference": maximum,
        "samples": sum(r["samples"] for r in rows),
        "allocated_core_hours": sum(r["allocated_core_seconds"] for r in rows) / 3600,
    }
    common.write_json(output / "verification.json", result)
    return result


def report(output):
    rows = [
        json.loads(p.read_text()) for p in output.glob("*/trial-*/measurement.json")
    ]
    common.write_json(output / "measurements.json", rows)
    groups = defaultdict(dict)
    for row in rows:
        groups[row["case"]].setdefault(row["branch"], []).append(row)
    lines = [
        "# Consolidated fixed-work comparison",
        "",
        "Mean task times include startup and final publication. Each version replays identical work; all individual trials are retained.",
        "",
        "| Case | Version | Task seconds (range) | Repeats | Window ms | Packets/window | Guided windows/draws |",
        "|---|---|---:|---:|---:|---:|---:|",
    ]
    for case, arms in sorted(groups.items()):
        for arm, trials in sorted(arms.items()):
            durations = [r["task_seconds"] for r in trials]

            def metric(key, scale=1):
                values = [r.get("allocation", {}).get(key) for r in trials]
                return (
                    f"{statistics.mean(v for v in values if v is not None)*scale:.3f}"
                    if any(v is not None for v in values)
                    else "—"
                )

            guided = sum(
                r.get("policies", {}).get("schedule_guided", 0) for r in trials
            )
            lines.append(
                f"| {case} | {arm} | {statistics.mean(durations):.3f} ({min(durations):.3f}–{max(durations):.3f}) | {len(trials)} | {metric('window_seconds',1000)} | {metric('packets_per_window')} | {guided} |"
            )
    (output / "report.md").write_text("\n".join(lines) + "\n")
