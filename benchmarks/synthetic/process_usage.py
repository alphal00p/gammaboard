"""Sample CPU use of owned benchmark workers and their subprocesses via /proc."""

import argparse
import json
import os
import time
import threading
from collections import defaultdict
from datetime import datetime
from pathlib import Path


def summarize_task(directory, started_at, completed_at):
    """Interpolate CPU counters at task boundaries, reporting actual coverage."""
    start = datetime.fromisoformat(started_at).timestamp()
    end = datetime.fromisoformat(completed_at).timestamp()
    groups = defaultdict(list)
    for line in (directory / "process-usage.jsonl").read_text().splitlines():
        row = json.loads(line)
        groups[row["pid"], row["start_ticks"], row["role"]].append(row)
    workers = []
    for (pid, _, role), rows in groups.items():
        rows.sort(key=lambda r: r["observed_at"])
        low, high = max(start, rows[0]["observed_at"]), min(
            end, rows[-1]["observed_at"]
        )
        if high <= low or len(rows) < 2:
            continue

        def counter(at):
            for left, right in zip(rows, rows[1:]):
                if left["observed_at"] <= at <= right["observed_at"]:
                    span = right["observed_at"] - left["observed_at"]
                    fraction = (at - left["observed_at"]) / span if span else 0
                    return left["tree_cpu_seconds"] + fraction * (
                        right["tree_cpu_seconds"] - left["tree_cpu_seconds"]
                    )
            return rows[-1]["tree_cpu_seconds"]

        value = counter(high) - counter(low)
        workers.append(
            {
                "pid": pid,
                "role": role,
                "cpu_seconds": value,
                "coverage": (high - low) / (end - start),
                "monotonic": all(
                    a["tree_cpu_seconds"] <= b["tree_cpu_seconds"]
                    for a, b in zip(rows, rows[1:])
                ),
            }
        )
    return {
        "workers": workers,
        "coverage_min": min((w["coverage"] for w in workers), default=0),
        "sampler_cpu_seconds": sum(
            w["cpu_seconds"] for w in workers if w["role"] == "sampler"
        ),
        "evaluator_cpu_seconds": sum(
            w["cpu_seconds"] for w in workers if w["role"] == "evaluator"
        ),
        "valid": bool(workers)
        and all(w["monotonic"] and w["cpu_seconds"] >= 0 for w in workers),
    }


class WorkerObserver:
    """Observe only this session's owned PIDs, including process-sampler children."""

    def __init__(self, session, output, interval=0.5):
        self.session, self.output, self.interval = session, output, interval
        self.stop = threading.Event()

    def __enter__(self):
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()
        return self

    def run(self):
        with (self.output / "process-usage.jsonl").open("w", buffering=1) as stream:
            while True:
                for index, worker in enumerate(self.session.workers):
                    try:
                        record = process(worker.pid)
                        record.update(
                            observed_at=time.time(),
                            role="sampler" if index == 0 else "evaluator",
                        )
                        stream.write(json.dumps(record) + "\n")
                    except (OSError, ValueError, IndexError):
                        pass
                if self.stop.is_set():
                    break
                self.stop.wait(self.interval)

    def __exit__(self, *_):
        self.stop.set()
        self.thread.join(timeout=5)
        if self.thread.is_alive():
            raise RuntimeError("process CPU observer did not stop")


def process(pid):
    root = Path("/proc") / str(pid)
    fields = (root / "stat").read_text().rsplit(")", 1)[1].split()
    ticks = os.sysconf("SC_CLK_TCK")
    result = {
        "pid": pid,
        "start_ticks": int(fields[19]),
        "own_cpu_seconds": (int(fields[11]) + int(fields[12])) / ticks,
        "reaped_child_cpu_seconds": (int(fields[13]) + int(fields[14])) / ticks,
        "rss_bytes": int(fields[21]) * os.sysconf("SC_PAGE_SIZE"),
    }
    children = []
    for task in (root / "task").iterdir():
        try:
            children += [int(p) for p in (task / "children").read_text().split()]
        except OSError:
            pass
    result["children"] = []
    for child in set(children):
        try:
            result["children"].append(process(child))
        except (OSError, ValueError, IndexError):
            pass
    result["tree_cpu_seconds"] = (
        result["own_cpu_seconds"]
        + result["reaped_child_cpu_seconds"]
        + sum(c["tree_cpu_seconds"] for c in result["children"])
    )
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--interval", type=float, default=1.0)
    args = parser.parse_args()
    root = args.output.resolve()
    uid = os.getuid()
    with (root / "process-usage.jsonl").open("a", buffering=1) as stream:
        while not (root / "stop-process-usage").exists():
            start = time.monotonic()
            for path in Path("/proc").iterdir():
                if not path.name.isdigit():
                    continue
                try:
                    if path.stat().st_uid != uid:
                        continue
                    log = (path / "fd/1").resolve()
                    if not log.is_relative_to(root) or not log.name.startswith(
                        "bench-"
                    ):
                        continue
                    # Worker subprocesses inherit stdout. Only count the node
                    # process as a root; its children are counted recursively.
                    argv = (path / "cmdline").read_bytes().split(b"\0")
                    if (
                        b"node" not in argv
                        or b"run" not in argv
                        or b"--name" not in argv
                    ):
                        continue
                    record = process(int(path.name))
                    record.update(
                        observed_at=time.time(),
                        monotonic=time.monotonic(),
                        trial=str(log.parent.relative_to(root)),
                        worker=log.stem,
                    )
                    stream.write(json.dumps(record) + "\n")
                except (OSError, ValueError, IndexError):
                    pass
            time.sleep(max(0.01, args.interval - (time.monotonic() - start)))


if __name__ == "__main__":
    main()
