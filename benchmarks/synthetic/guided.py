"""Compare an experimental guided-scheduling build on isolated deployments.

All arms use one frozen binary; the associated patch is intentionally not part
of production Rust sources. Source, patch and binary hashes belong in inputs/.
"""

import argparse
import json
import os
import re
import statistics
from copy import deepcopy
from dataclasses import asdict
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from benchmarks import common
from benchmarks.synthetic import replay_suite
from benchmarks.synthetic.suite import Case, run_case
from benchmarks.synthetic.trace_report import summarize
from benchmarks.synthetic.verify import verify


def arm_environment(arm):
    policy, prefetch = arm.rsplit("-", 1)
    if prefetch not in ["prefetch", "demand"]:
        raise ValueError("arm suffix must be prefetch or demand")
    result = {}
    if policy != "uniform":
        match = re.fullmatch(r"guided([248])(?:min([0-9]+))?", policy)
        if not match or (match[2] is not None and int(match[2]) > 100):
            raise ValueError("expected guided2/4/8 with optional min0..100 percentage")
        result["GAMMABOARD_BENCH_GUIDED_FACTOR"] = match[1]
        if match[2] is not None:
            result["GAMMABOARD_BENCH_GUIDED_MIN_PERCENT"] = match[2]
    if prefetch == "demand":
        result["GAMMABOARD_BENCH_NO_TRAINING_PREFETCH"] = "1"
    return result


def trial_order(plan, arms, repeats):
    """Reverse policies for each case, even when case traversal also reverses."""
    indexed = list(enumerate(plan))
    for repeat in range(repeats):
        for index, case in indexed if repeat % 2 == 0 else indexed[::-1]:
            order = arms if (repeat + index) % 2 == 0 else arms[::-1]
            for arm in order:
                yield repeat, case, arm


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


def verify_methods(output, allow_incomplete=False):
    """Keep exact within-method checks; report cross-method differences separately."""
    inputs = json.loads((output / "inputs.json").read_text())
    expected = json.loads((output / "expected-cohort.json").read_text())
    methods = sorted({arm.split("--")[0] for arm in inputs["arms"]})
    checks = {}
    for method in methods:
        with TemporaryDirectory(prefix="gmb-method-verification-") as name:
            scratch = Path(name)
            common.write_json(scratch / "inputs.json", inputs)
            common.write_json(scratch / "expected-cohort.json", [
                row for row in expected if row[0].startswith(method + "--")
            ])
            for arm in output.glob(method + "--*"):
                if arm.is_dir():
                    (scratch / arm.name).symlink_to(arm.resolve(), target_is_directory=True)
            checks[method] = verify(scratch, allow_incomplete)
    try:
        cross = verify(output, allow_incomplete)
    except ValueError as error:
        # All normal checks already passed per method. Retain the original
        # cross-method failure, rather than widening any numerical tolerance.
        cross = {"valid": False, "error": str(error)}
    result = {
        "valid": cross["valid"],
        "within_method_valid": True,
        "complete": all(c["complete"] for c in checks.values()),
        "methods": checks,
        "cross_method": cross,
        "trials": sum(c["trials"] for c in checks.values()),
        "samples": sum(c["samples"] for c in checks.values()),
        "allocated_core_hours": sum(c["allocated_core_hours"] for c in checks.values()),
    }
    common.write_json(output / "verification.json", result)
    return result


def describe_trace(directory, case):
    summary = summarize(directory)
    steady = summary["windows"][1:]
    decoded, packet_sizes = [], []
    for file in (directory / "trace").glob("*.jsonl"):
        for line in file.read_text().splitlines():
            event = json.loads(line)
            if event.get("name") == "input_decode":
                decoded.append(event["duration_ns"] / 1e6)
            if event.get("name") == "inserted":
                packet_sizes.append((event["id"], event["samples"]))
    result = {
        "packets": summary["batches"],
        "mean_packet_samples": case.samples / summary["batches"],
        "input_decode_mean_ms": statistics.mean(decoded) if decoded else None,
        "packet_sizes": [size for _, size in sorted(packet_sizes)],
    }
    if steady:
        result.update(
            window_seconds=statistics.mean(w["seconds"] for w in steady),
            packets_per_window=statistics.mean(w["packets"] for w in steady),
            busiest_to_average=statistics.mean(
                w["max_worker_evaluation_seconds"] / w["ideal_evaluation_seconds"]
                for w in steady
                if w["ideal_evaluation_seconds"] > 0
            ),
            tail_prefetch_hold_ms=statistics.mean(
                w["tail_prefetch_hold_seconds"] * 1000 for w in steady
            ),
            final_evaluation_to_feedback_ms=statistics.mean(
                w["last_eval_to_feedback_ms"] for w in steady
            ),
            largest_packet_ms=statistics.mean(
                w["largest_packet_evaluation_seconds"] * 1000 for w in steady
            ),
        )
    common.write_json(directory / "allocation.json", result)
    return result


def report(output):
    rows = [
        json.loads(p.read_text()) for p in output.glob("*/trial-*/measurement.json")
    ]
    common.write_json(output / "measurements.json", rows)
    groups = {}
    for row in rows:
        groups.setdefault((row["case"], row["branch"]), []).append(row)
    lines = [
        "# Guided scheduling comparison",
        "",
        "All arms use the same experimental binary and fixed CPU placement. "
        "Uniform is the retained branch policy. Demand disables only speculative "
        "training input claims; asynchronous result submission remains enabled. "
        "Task time includes initialization and final publication. Window metrics "
        "exclude the first window. Single trials are exploratory.",
        "",
        "| Case | Policy | Task seconds (range) | Repeats | Packets/window | "
        "Window ms | Busiest/average | Tail reservation ms | Input decode µs/packet |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for (case, arm), group in sorted(groups.items()):
        times = [r["task_seconds"] for r in group]

        def metric(key, scale=1):
            values = [r["allocation"].get(key) for r in group]
            values = [v for v in values if v is not None]
            return f"{statistics.mean(values) * scale:.3f}" if values else "—"

        lines.append(
            f"| {case} | {arm} | {statistics.mean(times):.3f} "
            f"({min(times):.3f}–{max(times):.3f}) | {len(group)} | "
            f"{metric('packets_per_window')} | {metric('window_seconds', 1000)} | "
            f"{metric('busiest_to_average')} | {metric('tail_prefetch_hold_ms')} | "
            f"{metric('input_decode_mean_ms', 1000)} |"
        )
    (output / "report.md").write_text("\n".join(lines) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--kind", choices=["nlo", "controls"], default="nlo")
    parser.add_argument("--arms", required=True)
    parser.add_argument("--payloads", default="values")
    parser.add_argument("--windows", default="1000")
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--port-offset", type=int, default=450)
    parser.add_argument("--case-filter", default="")
    parser.add_argument("--evaluator-methods", default="",
                        help="Optional comma-separated GammaLoop runtime methods")
    parser.add_argument("--separate-method-references", action="store_true",
                        help="Check each method strictly; report cross-method differences separately")
    args = parser.parse_args()
    if args.separate_method_references and not args.evaluator_methods:
        parser.error("separate method references require evaluator methods")
    validator = verify_methods if args.separate_method_references else verify
    if args.repeats < 1 or Path(args.name).name != args.name or args.name in ["", ".", ".."]:
        parser.error("positive repetitions and a simple cohort name required")
    root = args.output.resolve()
    output = root / args.name
    output.mkdir(exist_ok=True)
    arms = args.arms.split(",")
    environments = {arm: arm_environment(arm) for arm in arms}
    if len(environments) != len(arms):
        parser.error("duplicate arms")
    inputs = json.loads((root / "environment.json").read_text())
    cpus = inputs["cpus"]
    frozen = root / "inputs" / "experiment"
    stream = Path(inputs["stream"])
    data = json.loads(stream.read_text())
    configs = {arm: data["evaluator"] for arm in arms}
    if args.evaluator_methods:
        if args.kind != "nlo":
            parser.error("evaluator methods require NLO replay")
        methods = args.evaluator_methods.split(",")
        if len(set(methods)) != len(methods):
            parser.error("duplicate evaluator methods")
        configs = {
            f"{method}--{arm}": evaluator_config(data["evaluator"], method)
            for arm in arms for method in methods
        }
        environments = {
            f"{method}--{arm}": environments[arm]
            for arm in arms for method in methods
        }
        arms = list(environments)
    if args.kind == "nlo":
        plan = [
            Case("nlo-replay", payload, 0, int(window), len(data["samples"]),
                 max_batch=32768, max_generation=262144, trace=True)
            for payload in args.payloads.split(",")
            for window in args.windows.split(",")
        ]
        if any(c.payload not in ["values", "full"] or c.window < 0 or
               (c.window and c.samples % c.window) for c in plan):
            parser.error("invalid replay payload or window")
    else:
        plan = [
            Case("cheap", "values", 100, 1000, 160000, trace=True),
            Case("short", "values", 1000, 1000, 160000, trace=True),
            Case("stragglers", "values", 0, 1000, 160000,
                 slow_fraction=0.02, slow_seconds=0.005, trace=True),
            Case("inference", "values", 100, 0, 400000, trace=True),
        ]
    plan = [c for c in plan if args.case_filter in c.key]
    if not plan:
        parser.error("case filter selected no cases")
    expected = [[a, r, c.key] for r in range(args.repeats) for c in plan for a in arms]
    saved = {"arms": environments, "plan": [asdict(c) for c in plan],
             "repeats": args.repeats, "cpus": cpus,
             "stream_sha256": common.file_hash(stream),
             "binary_sha256": common.file_hash(frozen / "gammaboard"),
             "runner_sha256": common.file_hash(Path(__file__))}
    if args.evaluator_methods:
        saved["evaluators"] = configs
    if args.separate_method_references:
        saved["verification"] = "strict per method, cross-method differences reported"
    previous = output / "inputs.json"
    if previous.exists() and json.loads(previous.read_text()) != saved:
        raise ValueError("cohort inputs changed")
    common.write_json(previous, saved)
    common.write_json(output / "expected-cohort.json", expected)
    for repeat, case, arm in trial_order(plan, arms, args.repeats):
        branch = output / arm
        branch.mkdir(exist_ok=True)
        directory = branch / f"trial-{repeat:02d}-{case.key}"
        if (directory / "measurement.json").exists():
            continue
        for key in ["GAMMABOARD_BENCH_GUIDED_FACTOR",
                    "GAMMABOARD_BENCH_GUIDED_MIN_PERCENT",
                    "GAMMABOARD_BENCH_NO_TRAINING_PREFETCH"]:
            os.environ.pop(key, None)
        os.environ.update(environments[arm])
        os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(frozen / "migrations")
        os.environ["GAMMABOARD_PIPELINE_TRACE_DIR"] = str(directory / "trace")
        options = SimpleNamespace(output=branch, binary=frozen / "gammaboard",
            worker=frozen / "synthetic_evaluator", port_offset=args.port_offset)
        if args.kind == "nlo":
            options.card_factory = lambda c, w: replay_suite.make_card(
                c, configs[arm], stream, Path(inputs["python"]),
                Path(inputs["replay_script"]))
            options.scientific_check = replay_suite.check
        print(f"ARM {arm}", flush=True)
        row = run_case(options, case, repeat, cpus)
        row["branch"] = arm
        row["allocation"] = describe_trace(directory, case)
        common.write_json(directory / "measurement.json", row)
        report(output)
        if args.evaluator_methods:
            validator(output, allow_incomplete=True)
    print(json.dumps(validator(output), indent=2), flush=True)


if __name__ == "__main__":
    main()
