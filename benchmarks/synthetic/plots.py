"""Static training/inference comparisons from the completed paired cohort."""

import argparse
import json
import statistics
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.ticker import FuncFormatter


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    rows = json.loads((args.output / "measurements.json").read_text())
    fig, axes = plt.subplots(3, 3, figsize=(12, 9), sharex=True, squeeze=False)
    colors = {"main": "#b94b32", "current": "#226da2"}
    for row_index, delay in enumerate([0, 100, 1000]):
        for col_index, payload in enumerate(["values", "sparse", "dense"]):
            ax = axes[row_index, col_index]
            for branch in ["main", "current"]:
                selected = [
                    r
                    for r in rows
                    if r["branch"] == branch
                    and r["family"] == "core"
                    and r["delay_us"] == delay
                    and r["payload"] == payload
                ]
                reference = {
                    r["repeat"]: r["task_seconds"] for r in selected if r["window"] == 0
                }
                ratios = [
                    [
                        r["task_seconds"] / reference[r["repeat"]]
                        for r in selected
                        if r["window"] == window and r["repeat"] in reference
                    ]
                    for window in [1000, 5000, 20000]
                ]
                if not all(ratios):
                    continue
                means = [statistics.mean(v) for v in ratios]
                lows = [min(v) for v in ratios]
                highs = [max(v) for v in ratios]
                ax.plot(
                    [1000, 5000, 20000], means, "o-", color=colors[branch], label=branch
                )
                ax.fill_between(
                    [1000, 5000, 20000], lows, highs, color=colors[branch], alpha=0.15
                )
            ax.axhline(1, color="#555", lw=0.8, linestyle="--")
            ax.set_xscale("log")
            ax.set_yscale("log")
            formatter = FuncFormatter(lambda value, _position: f"{value:.3g}")
            ax.yaxis.set_major_formatter(formatter)
            ax.yaxis.set_minor_formatter(formatter)
            ax.set_xticks([1000, 5000, 20000], ["1k", "5k", "20k"])
            ax.grid(alpha=0.2)
            ax.set_title(f"{payload}; sleep {delay} µs/sample")
            if col_index == 0:
                ax.set_ylabel("training / inference elapsed time")
            if row_index == 2:
                ax.set_xlabel("training window (samples)")
    axes[0, 0].legend()
    expected = args.output / "expected-cohort.json"
    complete = not expected.exists() or len(rows) == len(
        json.loads(expected.read_text())
    )
    title = "Training overhead on identical synthetic workloads"
    fig.suptitle(title + (" — in progress" if not complete else ""), fontsize=16)
    fig.text(
        0.5,
        0.01,
        "No model-update cost. Shading: repeat range, not a confidence interval. Shared host; automatic batching.",
        ha="center",
        fontsize=10,
    )
    fig.tight_layout(rect=(0, 0.03, 1, 0.96))
    fig.savefig(args.output / "training-overhead.png", dpi=180)
    fig.savefig(args.output / "training-overhead.svg")


if __name__ == "__main__":
    main()
