"""Interior process CPU use; exclude earlier attempts and report coverage explicitly."""

import argparse
import json
from collections import defaultdict
from datetime import datetime
from pathlib import Path

from benchmarks import common


def summarize(root):
    groups = defaultdict(lambda: defaultdict(list))
    with (root / "process-usage.jsonl").open() as stream:
        for line in stream:
            if not line.endswith("\n"):
                continue
            row = json.loads(line)
            groups[row["trial"]][row["worker"]].append(row)
    result = {}
    for trial, workers in groups.items():
        task_path = root / trial / "task.json"
        if not task_path.exists():
            continue
        task = json.loads(task_path.read_text())
        start = datetime.fromisoformat(task["started_at"]).timestamp()
        end = datetime.fromisoformat(task["completed_at"]).timestamp()
        summaries = {}
        for worker, rows in workers.items():
            rows = [r for r in rows if start <= r["observed_at"] <= end]
            if len(rows) < 2:
                continue
            first, last = rows[0], rows[-1]
            if (first["pid"], first["start_ticks"]) != (
                last["pid"],
                last["start_ticks"],
            ):
                raise ValueError(
                    f"worker restarted inside measured task: {trial}/{worker}"
                )
            span = last["observed_at"] - first["observed_at"]
            own = last["own_cpu_seconds"] - first["own_cpu_seconds"]
            tree = last["tree_cpu_seconds"] - first["tree_cpu_seconds"]
            summaries[worker] = {
                "observed_seconds": span,
                "coverage_fraction": span / (end - start),
                "process_cpu_fraction": own / span,
                "process_tree_cpu_fraction": tree / span,
                "peak_observed_rss_bytes": max(r["rss_bytes"] for r in rows),
            }
        result[trial] = summaries
    common.write_json(root / "process-usage-summary.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    summarize(args.output)


if __name__ == "__main__":
    main()
