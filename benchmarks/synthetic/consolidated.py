"""One fixed-work comparison manifest for main, regular and automatic scheduling."""

import argparse
import json
import math
import os
import statistics
from copy import deepcopy
from collections import Counter, defaultdict
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

from benchmarks import common
from benchmarks.gammaloop_ab import inline
from benchmarks.synthetic import suite
from benchmarks.synthetic.guided import describe_trace
from benchmarks.synthetic.verify import layouts, MOMENTS, BIN_MOMENTS


def moments(bundle):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    output = task["snapshot"]["persisted_output"]
    result = {}
    for component in output.get("estimate", output)["components"]:
        for field in MOMENTS:
            result[f"component/{component['name']}/{field}"] = component["state"][field]
    for name, histogram in output.get("bundle", {}).get("histograms", {}).items():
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


def plan():
    result = []

    def add(case, fixture=None, group="core", slow_worker=False):
        result.append(
            {
                "case": asdict(case),
                "fixture": fixture,
                "group": group,
                "slow_worker": slow_worker,
            }
        )

    for window in [0, 1000, 5000, 20000]:
        for name, payload, samples, fixture in [
            ("nlo-vector", "values", 200000, "nlo"),
            ("nlo-full", "full", 200000, "nlo"),
            ("gg-hhh", "values", 400000, "gg-hhh"),
            ("symbolica", "values", 1000000, "symbolica"),
        ]:
            add(
                suite.Case(
                    name,
                    payload,
                    0,
                    window,
                    samples,
                    max_batch=32768,
                    max_generation=262144,
                    trace=True,
                ),
                fixture,
            )
        for delay, samples in [(0, 2000000), (100, 400000), (1000, 160000)]:
            add(suite.Case("uniform", "values", delay, window, samples, trace=True))
        add(
            suite.Case(
                "stragglers",
                "values",
                0,
                window,
                160000,
                slow_fraction=0.02,
                slow_seconds=0.005,
                trace=True,
            )
        )
    for window in [0, 1000, 20000]:
        add(
            suite.Case(
                "cpu", "values", 0, window, 400000, cpu_iterations=100000, trace=True
            ),
            group="regression",
        )
        add(
            suite.Case(
                "large-layout",
                "sparse",
                100,
                window,
                80000,
                histograms=64,
                bins=128,
                trace=True,
            ),
            group="regression",
        )
        add(
            suite.Case("entropy", "dense", 100, window, 160000, trace=True),
            group="regression",
        )
    for payload in ["sparse", "dense"]:
        add(
            suite.Case("cap1024", payload, 1000, 20000, 160000, trace=True),
            group="regression",
        )
    add(
        suite.Case(
            "cap2048", "sparse", 1000, 20000, 160000, max_batch=2048, trace=True
        ),
        group="regression",
    )
    for window in [0, 1000]:
        add(
            suite.Case(
                "process-binary",
                "small",
                100,
                window,
                160000,
                backend="binary",
                max_batch=256,
                trace=True,
            ),
            group="regression",
        )
    for workers in [2, 19]:
        add(
            suite.Case(
                f"workers{workers}",
                "values",
                0,
                1000,
                160000,
                workers=workers,
                slow_fraction=0.02,
                slow_seconds=0.005,
                trace=True,
            ),
            group="selector",
        )
    for window in [1000, 5000]:
        add(
            suite.Case(
                "transition", "values", 0, window, 180000, backend="binary", trace=True
            ),
            "transition",
            "selector",
        )
    add(
        suite.Case(
            "slow-worker", "values", 0, 1000, 160000, backend="binary", trace=True
        ),
        "uniform-cost",
        "selector",
        True,
    )
    add(
        suite.Case(
            "partial-window", "values", 0, 1003, 40127, backend="binary", trace=True
        ),
        "uniform-cost",
        "selector",
    )
    add(
        suite.Case(
            "partial-draw",
            "values",
            0,
            5000,
            160000,
            backend="binary",
            max_generation=2000,
            trace=True,
        ),
        "straggler-cost",
        "selector",
    )
    add(suite.Case("trace-off", "values", 100, 1000, 400000), group="regression")
    return result


def smoke_plan():
    wanted = {
        ("nlo-full", 1000): 40000,
        ("gg-hhh", 5000): 40000,
        ("symbolica", 1000): 10000,
        ("transition", 1000): 180000,
        ("partial-draw", 5000): 40000,
        ("process-binary", 1000): 20000,
    }
    result = []
    for spec in plan():
        key = spec["case"]["family"], spec["case"]["window"]
        if key in wanted:
            spec = deepcopy(spec)
            spec["case"]["samples"] = wanted[key]
            result.append(spec)
    return result


def scale_budgets(cases, multiplier):
    if multiplier < 1:
        raise ValueError("sample multiplier must be positive")
    result = deepcopy(cases)
    for spec in result:
        spec["case"]["samples"] *= multiplier
    return result


def ordering(cases, arms, repeats):
    """Rotate original arm order per case; do not cancel reversal with traversal."""
    for repeat in range(repeats):
        indexed = list(enumerate(cases))
        for index, spec in indexed if repeat % 2 == 0 else indexed[::-1]:
            base = list(arms if repeat % 6 < 3 else arms[::-1])
            shift = (repeat + index) % len(base)
            for arm in base[shift:] + base[:shift]:
                yield repeat, spec, arm


POLICIES = ("auto", "uniform", "guided")


def arm_policy(arm):
    """Split `VERSION[:POLICY]` into the frozen version and the
    `training_scheduling` value its cards get. Only the selector build
    (`automatic`) takes one; older builds get no setting at all."""
    version, _, forced = arm.partition(":")
    if forced and version != "automatic":
        raise ValueError("policy overrides require the selector version")
    if forced and forced not in POLICIES:
        raise ValueError(f"training_scheduling must be one of {', '.join(POLICIES)}")
    return version, forced or ("auto" if version == "automatic" else None)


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
"""
    if policy is not None:
        text = text.replace(
            "[sampler_aggregator_runner_params.queue]\n",
            f'[sampler_aggregator_runner_params.queue]\ntraining_scheduling = "{policy}"\n',
        )
    return text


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
    histograms = output.get("bundle", {}).get("histograms", {})
    if (case.payload == "values") != (not histograms):
        raise ValueError("incorrect observable coverage")
    if any(h["sample_count"] != case.samples for h in histograms.values()):
        raise ValueError("incomplete observable output")
    return {"valid": True, "histograms": len(histograms)}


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
                or Path(cleanup["runtime_directory"]).exists()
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--name", default="comparison")
    parser.add_argument("--filter", default="")
    parser.add_argument("--group", default="")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--arms", default="main,regular,automatic")
    parser.add_argument("--plan-only", action="store_true")
    parser.add_argument(
        "--sample-multiplier",
        type=int,
        default=1,
        help="Extend fixed work without changing windows, caps or seeds",
    )
    parser.add_argument(
        "--smoke", action="store_true", help="Short cross-backend validation cohort"
    )
    parser.add_argument("--port-offset", type=int, default=450)
    args = parser.parse_args()
    if (
        args.repeats < 1
        or Path(args.name).name != args.name
        or args.name in [".", ".."]
    ):
        parser.error("positive repeats and a simple output name required")
    root = args.root.resolve()
    output = root / args.name
    output.mkdir(exist_ok=True)
    environment = json.loads((root / "environment.json").read_text())
    versions = json.loads((root / "versions.json").read_text())
    fixtures = json.loads((root / "fixtures.json").read_text())
    cases = [
        spec
        for spec in (smoke_plan() if args.smoke else plan())
        if args.filter in suite.Case(**spec["case"]).key
        and (not args.group or spec["group"] == args.group)
    ]
    cases = scale_budgets(cases, args.sample_multiplier)
    arms = args.arms.split(",")
    if not cases or len(set(arms)) != len(arms):
        parser.error("empty plan or duplicate arms")
    for arm in arms:
        try:
            arm_policy(arm)
        except ValueError as error:
            parser.error(f"{arm}: {error}")
    for spec in cases:
        fixture = fixtures.get(spec["fixture"])
        if (
            fixture
            and spec["case"]["samples"] % fixture["source_samples"]
            and fixture.get("constant_value") is None
        ):
            parser.error(
                "nonconstant fixtures require whole repetitions for the reference check"
            )
    for arm in arms:
        version = versions[arm.split(":")[0]]
        if common.file_hash(Path(version["binary"])) != version["binary_sha256"]:
            raise ValueError("frozen executable changed")
    inputs = {
        "versions": {a: versions[a.split(":")[0]] for a in arms},
        "environment": environment,
        "fixtures": fixtures,
        "cases": cases,
        "repeats": args.repeats,
        "sample_multiplier": args.sample_multiplier,
        "runner_sha256": common.file_hash(Path(__file__)),
        "fixture_manifest_sha256": common.file_hash(root / "fixture-manifest.json"),
        "helpers": {
            str(p): common.file_hash(p)
            for p in [
                Path(common.__file__),
                Path(suite.__file__),
                Path(__file__).with_name("guided.py"),
                Path(__file__).with_name("trace_report.py"),
                Path(__file__).with_name("verify.py"),
                Path(__file__).with_name("process_usage.py"),
            ]
        },
    }
    inputs_path = output / "inputs.json"
    if inputs_path.exists() and json.loads(inputs_path.read_text()) != inputs:
        raise ValueError("cohort inputs changed; use a new name")
    common.write_json(inputs_path, inputs)
    common.write_json(
        output / "expected-cohort.json",
        [
            [a, r, suite.Case(**s["case"]).key]
            for a in arms
            for r in range(args.repeats)
            for s in cases
        ],
    )
    if args.plan_only:
        print(
            json.dumps(
                {"cases": len(cases), "trials": len(cases) * len(arms) * args.repeats},
                indent=2,
            )
        )
        return
    validation_cache = {}
    for repeat, spec, arm in ordering(cases, arms, args.repeats):
        case = suite.Case(**spec["case"])
        branch = output / arm
        branch.mkdir(exist_ok=True)
        directory = branch / f"trial-{repeat:02d}-{case.key}"
        measurement_path = directory / "measurement.json"
        existing = (
            json.loads(measurement_path.read_text())
            if measurement_path.exists()
            else None
        )
        if existing and existing.get("finalized"):
            continue
        version_name, policy = arm_policy(arm)
        version = versions[version_name]
        for key in [
            "GAMMABOARD_BENCH_GUIDED_FACTOR",
            "GAMMABOARD_BENCH_GUIDED_MIN_PERCENT",
            "GAMMABOARD_BENCH_NO_TRAINING_PREFETCH",
            "GAMMABOARD_PIPELINE_TRACE_DIR",
        ]:
            os.environ.pop(key, None)
        if case.trace:
            os.environ["GAMMABOARD_PIPELINE_TRACE_DIR"] = str(directory / "trace")
        os.environ["GAMMABOARD_MIGRATIONS_DIR"] = version["migrations"]
        fixture = fixtures.get(spec["fixture"])
        options = SimpleNamespace(
            output=branch,
            binary=Path(version["binary"]),
            worker=Path(version["worker"]),
            port_offset=args.port_offset,
            max_connections=256 if case.workers > 8 else 128,
            card_factory=lambda c, w: make_card(
                c, spec, fixture, environment, version, policy
            ),
            scientific_check=scientific_check if fixture else suite.scientific_result,
            worker_environments=(
                {"bench-e-000": {"GAMMABOARD_BENCH_COST_FACTOR": "4"}}
                if spec["slow_worker"]
                else {}
            ),
        )
        print(f"VERSION {arm} repeat={repeat} case={case.key}", flush=True)
        row = existing or suite.run_case(
            options, case, repeat, environment["cpus"][: 3 + case.workers]
        )
        row.update(
            branch=arm,
            commit=version["commit"],
            binary_sha256=version["binary_sha256"],
            fixture=spec["fixture"],
        )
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
        row["finalized"] = True
        common.write_json(directory / "measurement.json", row)
        report(output)
        validate(output, allow_incomplete=True, cache=validation_cache)
    print(json.dumps(validate(output), indent=2), flush=True)


if __name__ == "__main__":
    main()
