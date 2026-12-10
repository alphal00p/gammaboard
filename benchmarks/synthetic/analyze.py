from pathlib import Path
from collections import defaultdict
import argparse, json, statistics
from benchmarks import common
from benchmarks.synthetic.consolidated import validate


def main():
    parser = argparse.ArgumentParser(
        description="Validate and summarize a saved consolidated cohort without rerunning trials"
    )
    parser.add_argument("cohort", type=Path)
    parser.add_argument("--partial", action="store_true")
    args = parser.parse_args()
    output = args.cohort.resolve()
    verification = validate(output, allow_incomplete=args.partial)
    groups = defaultdict(list)
    for path in output.glob("*/trial-*/measurement.json"):
        row = json.loads(path.read_text())
        row["directory"] = str(path.parent)
        if (path.parent / "trace-summary.json").exists():
            trace = json.loads((path.parent / "trace-summary.json").read_text())
            steady = [w for w in trace["windows"][1:] if w["samples"] == row["window"]]
            row["steady"] = {}
            for key, fn in {
                "window_ms": lambda w: w["seconds"] * 1000,
                "ideal_ms": lambda w: w["ideal_evaluation_seconds"] * 1000,
                "excess_ms": lambda w: (w["seconds"] - w["ideal_evaluation_seconds"])
                * 1000,
                "busiest_ratio": lambda w: w["max_worker_evaluation_seconds"]
                / max(w["ideal_evaluation_seconds"], 1e-20),
                "packets": lambda w: w["packets"],
                "tail_ms": lambda w: w["tail_prefetch_hold_seconds"] * 1000,
                "last_eval_to_feedback_ms": lambda w: w["last_eval_to_feedback_ms"],
            }.items():
                row["steady"][key] = (
                    statistics.mean(fn(w) for w in steady) if steady else None
                )
            row["steady"]["windows"] = len(steady)
        groups[row["case"], row["branch"]].append(row)
    summary = []
    for (case, arm), trials in sorted(groups.items()):
        times = [r["task_seconds"] for r in sorted(trials, key=lambda r: r["repeat"])]
        item = {
            "case": case,
            "arm": arm,
            "family": trials[0]["family"],
            "payload": trials[0]["payload"],
            "window": trials[0]["window"],
            "workers": trials[0]["workers"],
            "n": len(trials),
            "task_seconds": times,
            "mean_seconds": statistics.mean(times),
            "median_seconds": statistics.median(times),
        }
        for key in trials[0].get("steady", {}):
            values = [r["steady"].get(key) for r in trials]
            values = [v for v in values if v is not None]
            item[key] = statistics.mean(values) if values else None
        cpu = [
            r["process_cpu"]
            for r in trials
            if r.get("process_cpu", {}).get("valid")
            and r["process_cpu"]["coverage_min"] >= 0.95
        ]
        item["cpu_valid_trials"] = len(cpu)
        for key in ["sampler_cpu_seconds", "evaluator_cpu_seconds", "coverage_min"]:
            item[key] = statistics.mean(r[key] for r in cpu) if cpu else None
        item["guided_draws"] = sum(
            r.get("policies", {}).get("schedule_guided", 0) for r in trials
        )
        item["uniform_draws"] = sum(
            r.get("policies", {}).get("schedule_uniform", 0) for r in trials
        )
        summary.append(item)
    common.write_json(output / "analysis.json", summary)
    bycase = defaultdict(dict)
    for row in summary:
        bycase[row["case"]][row["arm"]] = row
    comparisons = []
    for case, arms in sorted(bycase.items()):
        if not all(a in arms for a in ["main", "regular", "automatic"]):
            continue
        item = {"case": case, "n": {a: r["n"] for a, r in arms.items()}}
        for base in ["main", "regular"]:
            a, b = arms[base], arms["automatic"]
            item[base + "_speedup"] = a["mean_seconds"] / b["mean_seconds"]
            item[base + "_time_change_pct"] = (
                b["mean_seconds"] / a["mean_seconds"] - 1
            ) * 100
            item[base + "_paired_changes_pct"] = [
                (y / x - 1) * 100 for x, y in zip(a["task_seconds"], b["task_seconds"])
            ]
            if a.get("window_ms") and b.get("window_ms"):
                item[base + "_window_change_pct"] = (
                    b["window_ms"] / a["window_ms"] - 1
                ) * 100
        comparisons.append(item)
    common.write_json(output / "comparisons.json", comparisons)
    print(json.dumps(verification, indent=2))
    for row in sorted(
        comparisons, key=lambda r: r["regular_time_change_pct"], reverse=True
    ):
        print(
            row["case"],
            "vs regular",
            round(row["regular_time_change_pct"], 2),
            "%",
            "vs main",
            round(row["main_time_change_pct"], 2),
            "%",
            row["n"],
        )


if __name__ == "__main__":
    main()
