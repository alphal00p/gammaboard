"""Render the saved cohort summaries; never rerun or filter timed trials."""

import argparse
import csv
import json
import statistics
from collections import defaultdict
from pathlib import Path

from benchmarks.synthetic.consolidated import plan
from benchmarks.synthetic.suite import Case

ROOT = None
LABELS = {
    "nlo-vector": "NLO vector",
    "nlo-full": "NLO full observables",
    "gg-hhh": "gg → HHH",
    "symbolica": "Symbolica",
    "stragglers": "Sample stragglers",
    "cpu": "CPU arithmetic",
    "large-layout": "64 × 128 sparse bins",
    "entropy": "Dense, varying weights",
    "process-binary": "Binary process evaluator",
    "transition": "Uniform → variable → uniform",
    "slow-worker": "One slow worker",
    "partial-window": "Short final window",
    "partial-draw": "2k draw cap",
    "trace-off": "100 µs, trace off",
    "workers2": "Stragglers, 2 workers",
    "workers19": "Stragglers, 19 workers",
}


def groups(cohort):
    result = defaultdict(dict)
    for row in json.loads((ROOT / cohort / "analysis.json").read_text()):
        result[row["case"]][row["arm"]] = row
    return result


def mode(window):
    return f"{window / 1000:g}k" if window else "Inference"


def label(case):
    if case.family == "uniform":
        return f"Uniform {case.delay_us} µs"
    if case.family.startswith("cap"):
        return f"{case.family[3:]} cap, {case.payload}"
    return LABELS[case.family]


def previous_label():
    # `regular` names the frozen pre-selector build, not a scheduling policy.
    versions = ROOT / "versions.json"
    if versions.exists():
        return (
            json.loads(versions.read_text())
            .get("regular", {})
            .get("commit", "Previous")[:8]
        )
    return "Previous"


def primary():
    data = groups("comparison")
    previous = previous_label()
    output = []
    csv_rows = []
    recorded = ROOT / "cases.json"
    cohort_inputs = ROOT / "comparison/inputs.json"
    if recorded.exists():
        specs = json.loads(recorded.read_text())
    elif cohort_inputs.exists():
        specs = json.loads(cohort_inputs.read_text())["cases"]
    else:
        specs = plan()
    for group in ["core", "regression", "selector"]:
        output += [
            f"### {group.title()} cases",
            "",
            f"| Workload | Window | Main (s) | {previous} (s) | Auto (s) | vs main | vs {previous} |",
            "|---|---:|---:|---:|---:|---:|---:|",
        ]
        selected = [Case(**item["case"]) for item in specs if item["group"] == group]
        for case in sorted(
            selected, key=lambda c: (c.family, c.delay_us, c.payload, c.window)
        ):
            arms = data[case.key]
            m, r, a = [
                arms[x]["mean_seconds"] for x in ["main", "regular", "automatic"]
            ]
            dm, dr = (a / m - 1) * 100, (a / r - 1) * 100
            output.append(
                f"| {label(case)} | {mode(case.window)} | {m:.3f} | {r:.3f} | {a:.3f} | {dm:+.1f}% | {dr:+.1f}% |"
            )
            csv_rows.append(
                {
                    "case": case.key,
                    "group": group,
                    "samples": case.samples,
                    "main_seconds": m,
                    "regular_seconds": r,
                    "automatic_seconds": a,
                    "change_vs_main_pct": dm,
                    "change_vs_regular_pct": dr,
                }
            )
        output.append("")
    (ROOT / "primary-tables.md").write_text("\n".join(output))
    with (ROOT / "primary-tables.csv").open("w") as file:
        writer = csv.DictWriter(file, fieldnames=csv_rows[0], lineterminator="\n")
        writer.writeheader()
        writer.writerows(csv_rows)


def focused():
    output = [
        "| Control | Uniform (s) | Guided (s) | Auto (s) | Auto vs uniform | Auto guided windows |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    rows = []
    names = sorted(p.name for p in ROOT.glob("forced-*") if p.is_dir())
    for name in names:
        if not (ROOT / name / "analysis.json").exists():
            continue
        case, arms = next(iter(groups(name).items()))
        u, g, a = [
            arms[x] for x in ["automatic:uniform", "automatic:guided", "automatic"]
        ]
        change = (a["mean_seconds"] / u["mean_seconds"] - 1) * 100
        guided = a["guided_draws"]
        total = guided + a["uniform_draws"]
        output.append(
            f"| {name.removeprefix('forced-')} | {u['mean_seconds']:.3f} | {g['mean_seconds']:.3f} | {a['mean_seconds']:.3f} | {change:+.1f}% | {guided}/{total} |"
        )
        rows.append(
            {
                "cohort": name,
                "case": case,
                "uniform": u,
                "guided": g,
                "automatic": a,
                "auto_change_pct": change,
            }
        )
    (ROOT / "forced-tables.md").write_text("\n".join(output) + "\n")
    (ROOT / "forced-summary.json").write_text(json.dumps(rows, indent=2))


def longer():
    previous = previous_label()
    output = [
        f"| Control | Samples/trial | Repeats/version | Main (s) | {previous} (s) | Auto (s) | Auto vs {previous} |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    rows = []
    for name, label_, samples in [
        ("long-zero-inference", "Zero-cost inference", "20M"),
        ("long-uniform-5k", "Uniform 100 µs, 5k window", "4M"),
        ("long-entropy-20k", "Dense observables, 20k window", "3.2M"),
        ("long-symbolic-inference", "Symbolica inference, first order set", "20M"),
        (
            "long-symbolic-inference-reversed",
            "Symbolica inference, reversed order set",
            "20M",
        ),
    ]:
        if not (ROOT / name / "analysis.json").exists():
            continue
        arms = next(iter(groups(name).values()))
        rows.append({"cohort": name, "label": label_, "samples": samples, "arms": arms})
    if len(rows) == 5:
        merged = {}
        for arm in ["main", "regular", "automatic"]:
            times = [t for row in rows[-2:] for t in row["arms"][arm]["task_seconds"]]
            merged[arm] = {
                "n": len(times),
                "task_seconds": times,
                "mean_seconds": statistics.mean(times),
            }
        rows.append(
            {
                "cohort": "symbolic-combined",
                "label": "Symbolica inference, both sets",
                "samples": "20M",
                "arms": merged,
            }
        )
    for row in rows:
        arms = row["arms"]
        m, r, a = [arms[x]["mean_seconds"] for x in ["main", "regular", "automatic"]]
        output.append(
            f"| {row['label']} | {row['samples']} | {arms['automatic']['n']} | {m:.3f} | {r:.3f} | {a:.3f} | {(a/r-1)*100:+.2f}% |"
        )
    (ROOT / "long-tables.md").write_text("\n".join(output) + "\n")
    (ROOT / "long-summary.json").write_text(json.dumps(rows, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "root", type=Path, help="saved cohort root containing comparison/analysis.json"
    )
    args = parser.parse_args()
    ROOT = args.root.resolve()
    primary()
    focused()
    longer()
