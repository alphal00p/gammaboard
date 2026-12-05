"""Compact, paired-only CSV and Markdown tables for the measurement report."""

import argparse
import csv
import json
import statistics
from collections import defaultdict
from pathlib import Path

from benchmarks import common


def build(output):
    rows = json.loads((output / "measurements.json").read_text())
    groups = defaultdict(lambda: defaultdict(dict))
    for r in rows:
        groups[r["case"]][r["branch"]][r["repeat"]] = r
    summaries = []
    for branches in groups.values():
        repeats = sorted(set(branches["main"]) & set(branches["current"]))
        if not repeats:
            continue
        base = branches["current"][repeats[0]]
        times = {
            b: [branches[b][n]["task_seconds"] for n in repeats]
            for b in ["main", "current"]
        }
        means = {b: statistics.mean(v) for b, v in times.items()}
        ratios = [
            branches["main"][n]["task_seconds"] / branches["current"][n]["task_seconds"]
            for n in repeats
        ]
        item = {
            k: base[k]
            for k in [
                "case",
                "family",
                "payload",
                "delay_us",
                "window",
                "samples",
                "backend",
                "workers",
                "max_batch",
                "max_generation",
                "cpu_iterations",
                "update_ms",
            ]
        }
        item.update(
            pairs=len(repeats),
            main_mean_seconds=means["main"],
            current_mean_seconds=means["current"],
            main_min_seconds=min(times["main"]),
            main_max_seconds=max(times["main"]),
            current_min_seconds=min(times["current"]),
            current_max_seconds=max(times["current"]),
            speedup=means["main"] / means["current"],
            paired_speedup_min=min(ratios),
            paired_speedup_max=max(ratios),
        )
        summaries.append(item)
    common.write_json(output / "paired-analysis.json", summaries)
    if summaries:
        with (output / "comparison.csv").open("w", newline="") as stream:
            writer = csv.DictWriter(stream, fieldnames=list(summaries[0]))
            writer.writeheader()
            writer.writerows(summaries)
    by_key = {r["case"]: r for r in summaries}
    lines = [
        "# Paired analysis tables",
        "",
        "Ratios use matching repetition IDs only. Speedup is mean(main time) / mean(current time).",
        "",
    ]
    for heading, normalized in [
        ("Core speedup", False),
        ("Current training / inference time", True),
    ]:
        lines += [
            f"## {heading}",
            "",
            "| Sleep µs / output | Inference | W1k | W5k | W20k |",
            "|---|---:|---:|---:|---:|",
        ]
        for delay in [0, 100, 1000]:
            for payload in ["values", "sparse", "dense"]:
                prefix = f"core-{payload}-{delay}us-"
                reference = by_key.get(prefix + "inference-native-update0")
                cells = []
                for mode in ["inference", "w1000", "w5000", "w20000"]:
                    row = by_key.get(prefix + mode + "-native-update0")
                    if row is None:
                        value = None
                    elif normalized:
                        value = (
                            row["current_mean_seconds"]
                            / reference["current_mean_seconds"]
                            if reference
                            else None
                        )
                    else:
                        value = row["speedup"]
                    cells.append(f"{value:.3f}×" if value is not None else "—")
                lines.append(f"| {delay} / {payload} | " + " | ".join(cells) + " |")
        lines.append("")
    lines += [
        "## Remaining cases",
        "",
        "| Case | Main seconds | Current seconds | Speedup | Paired range |",
        "|---|---:|---:|---:|---:|",
    ]
    for row in summaries:
        if row["family"] == "core":
            continue
        lines.append(
            f"| {row['case']} | {row['main_mean_seconds']:.3f} | {row['current_mean_seconds']:.3f} | {row['speedup']:.3f}× | {row['paired_speedup_min']:.3f}–{row['paired_speedup_max']:.3f}× |"
        )
    (output / "analysis-tables.md").write_text("\n".join(lines) + "\n")
    return summaries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    build(args.output)


if __name__ == "__main__":
    main()
