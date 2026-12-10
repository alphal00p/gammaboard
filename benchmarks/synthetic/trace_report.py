"""Summarize complete per-batch traces without adding overlapping timers."""

import argparse
import itertools
import json
import statistics
from collections import defaultdict
from pathlib import Path

from benchmarks import common


def distribution(values):
    if not values:
        return None
    values = sorted(values)
    return {
        "n": len(values),
        "mean_ms": statistics.mean(values) * 1000,
        "median_ms": statistics.median(values) * 1000,
        "p95_ms": values[min(len(values) - 1, int(len(values) * 0.95))] * 1000,
        "max_ms": values[-1] * 1000,
    }


def allocation_metrics(packets, workers):
    """Conservative tail opportunity, not a prediction of recoverable speedup."""
    service = {worker: 0.0 for worker in workers}
    for p in packets:
        e = p["evaluate"]
        service[e["pid"]] += e["end"] - e["start"]
    all_claimed = max(p["claimed"]["start"] for p in packets)
    times = sorted(
        {
            e[t]
            for p in packets
            for name in ["claimed", "evaluate_claim", "evaluate", "submitted"]
            for e in [p[name]]
            for t in ["start", "end"]
        }
    )
    stranded = 0.0
    for left, right in itertools.pairwise(times):
        t = (left + right) / 2
        if t < all_claimed:
            continue
        held = [
            p
            for p in packets
            if p["claimed"]["start"] <= t < p["evaluate_claim"]["start"]
        ]
        if not held:
            continue
        occupied = {
            p["evaluate"]["pid"]
            for p in packets
            if p["evaluate_claim"]["start"] <= t < p["submitted"]["end"]
        }
        occupied.update(p["evaluate"]["pid"] for p in held)
        if set(workers) - occupied:
            stranded += right - left
    return {
        "per_worker_evaluation_seconds": service,
        "ideal_evaluation_seconds": sum(service.values()) / len(workers),
        "max_worker_evaluation_seconds": max(service.values()),
        "largest_packet_evaluation_seconds": max(
            p["evaluate"]["end"] - p["evaluate"]["start"] for p in packets
        ),
        "tail_prefetch_hold_seconds": stranded,
    }


def finishing_worker_timeline(packets, draw, feedback):
    """Exclusive timeline of the worker whose last evaluation finishes last."""
    last = max((p["evaluate"] for p in packets), key=lambda e: e["end"])
    work = sorted(
        (p["evaluate"] for p in packets if p["evaluate"]["pid"] == last["pid"]),
        key=lambda e: e["start"],
    )
    return {
        "generation_seconds": draw["end"] - draw["start"],
        "first_dispatch_seconds": work[0]["start"] - draw["end"],
        "finishing_worker_evaluation_seconds": sum(e["end"] - e["start"] for e in work),
        "finishing_worker_between_packets_seconds": sum(
            b["start"] - a["end"] for a, b in itertools.pairwise(work)
        ),
        "final_evaluation_to_feedback_seconds": feedback["start"] - last["end"],
        "feedback_seconds": feedback["end"] - feedback["start"],
    }


def training_windows(draws, feedback, window_samples, total_samples):
    """Group partial sampler draws into the fixture's declared feedback windows."""
    if not window_samples:
        return []
    groups = defaultdict(list)
    for draw in draws:
        groups[draw["id"] // window_samples].append(draw)
    result = []
    for index, group in sorted(groups.items()):
        start = index * window_samples
        end = min(start + window_samples, total_samples)
        cursor = start
        for draw in group:
            if draw["id"] != cursor or draw["id"] not in feedback:
                raise ValueError("incomplete draw/feedback coverage in training window")
            cursor += draw["samples"]
        if cursor != end:
            raise ValueError("draw crosses or truncates a declared training window")
        combined = {**group[0], "samples": end - start}
        result.append((combined, feedback[group[-1]["id"]], len(group)))
    return result


def record_batch_event(batches, event, repeated):
    stages = batches[event["id"]]
    name = event["name"]
    if name in stages:
        # Main can decode rows and then discard them at its insertion boundary.
        # These are extra reads, not extra evaluations or accumulator ingests.
        if name not in {"fetched", "result_decode"}:
            raise ValueError(f"duplicate {name} event for batch {event['id']}")
        previous = stages[name]
        if (event["task"], event["samples"]) != (previous["task"], previous["samples"]):
            raise ValueError("repeated read changed its task or sample count")
        repeated[name] += 1
        # Intervals retain first availability; duration totals below include
        # every read/decode attempt, including discarded results.
        if event["start"] < previous["start"]:
            stages[name] = event
    else:
        stages[name] = event


def summarize(directory):
    case = json.loads((directory / "case.json").read_text())
    events, dropped = [], 0
    for path in (directory / "trace").glob("*.jsonl"):
        for line in path.read_text().splitlines():
            row = json.loads(line)
            if "dropped" in row:
                dropped += row["dropped"]
            else:
                row["pid"] = path.stem
                row["start"] = row["start_ns"] / 1e9
                row["end"] = (row["start_ns"] + row["duration_ns"]) / 1e9
                events.append(row)
    grouped = defaultdict(list)
    batches = defaultdict(dict)
    repeated = defaultdict(int)
    batch_events = {
        "inserted",
        "claimed",
        "evaluate",
        "submitted",
        "fetched",
        "handoff",
        "merge",
        "result_decode",
        "materialize",
        "evaluate_claim",
    }
    for e in events:
        grouped[e["name"]].append(e)
        if e["name"] in batch_events:
            record_batch_event(batches, e, repeated)
    required = {
        "inserted",
        "claimed",
        "evaluate",
        "submitted",
        "fetched",
        "handoff",
        "merge",
    }
    incomplete = [
        bid for bid, stages in batches.items() if not required <= stages.keys()
    ]
    count = sum(e["samples"] for e in grouped["inserted"])
    if dropped or incomplete or count != case["samples"]:
        raise ValueError(
            f"incomplete trace: dropped={dropped}, incomplete={incomplete[:10]}, samples={count}"
        )
    intervals = defaultdict(list)
    for stages in batches.values():
        for name, a, b in [
            ("queue_wait", "inserted", "claimed"),
            ("claimed_to_evaluation", "claimed", "evaluate"),
            ("evaluation_to_submit_ack", "evaluate", "submitted"),
            ("submit_ack_to_fetch", "submitted", "fetched"),
            ("fetch_to_ordered_handoff", "fetched", "handoff"),
        ]:
            # Commit acknowledgement can arrive after another connection observed
            # the committed row. Preserve negative values instead of hiding them.
            intervals[name].append(stages[b]["start"] - stages[a]["end"])
    draws = sorted(
        (e for e in grouped["generate"] if e["samples"]), key=lambda e: e["id"]
    )
    feedback = {e["id"]: e for e in grouped["feedback"]}
    packets = []
    offset = 0
    for _, stages in sorted(batches.items()):
        samples = stages["inserted"]["samples"]
        packets.append((offset, offset + samples, stages))
        offset += samples
    worker_ids = {e["pid"] for e in grouped["evaluate"]}
    windows = []
    for draw, f, draw_count in training_windows(
        draws, feedback, case["window"], case["samples"]
    ):
        start, end = draw["id"], draw["id"] + draw["samples"]
        matching = [s for a, b, s in packets if start <= a and b <= end]
        if not matching:
            continue
        latest_submit = max(s["submitted"]["end"] for s in matching)
        latest_eval = max(s["evaluate"]["end"] for s in matching)
        eval_time = sum(
            (s["evaluate"]["end"] - s["evaluate"]["start"]) for s in matching
        )
        elapsed = f["end"] - draw["start"]
        worker_counts = defaultdict(int)
        for s in matching:
            worker_counts[s["evaluate"]["pid"]] += 1
        windows.append(
            {
                **allocation_metrics(matching, worker_ids),
                "finishing_worker_timeline": finishing_worker_timeline(
                    matching, draw, f
                ),
                "offset": start,
                "samples": draw["samples"],
                "draws": draw_count,
                "packets": len(matching),
                "seconds": elapsed,
                "evaluation_core_seconds": eval_time,
                "evaluator_capacity_fraction": eval_time / (case["workers"] * elapsed),
                "last_eval_to_feedback_ms": (f["start"] - latest_eval) * 1000,
                "last_submit_to_feedback_ms": (f["start"] - latest_submit) * 1000,
                "packet_counts_per_worker": dict(worker_counts),
            }
        )
    summary = {
        "valid": True,
        "samples": count,
        "batches": len(batches),
        "events": len(events),
        "repeated_read_events": dict(repeated),
        "durations": {
            name: distribution([e["duration_ns"] / 1e9 for e in rows])
            for name, rows in grouped.items()
        },
        "intervals": {name: distribution(values) for name, values in intervals.items()},
        "windows": windows,
    }
    common.write_json(directory / "trace-summary.json", summary)
    return summary


def describe_trace(directory, case):
    """Per-trial packet/window allocation figures; steady state skips the first window."""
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    summaries = {}
    for directory in args.output.glob("*/trial-*"):
        if (directory / "trace").is_dir():
            summaries[str(directory.relative_to(args.output))] = summarize(directory)
    common.write_json(args.output / "traces.json", summaries)


if __name__ == "__main__":
    main()
