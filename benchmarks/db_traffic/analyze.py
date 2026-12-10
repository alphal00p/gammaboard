#!/usr/bin/env python3
"""Wire bytes (proxies) versus GammaBoard's traffic meter over the measured window.

Reads the t0/t1 snapshots that run.py leaves in OUTPUT, writes OUTPUT/summary.json
and OUTPUT/summary.txt and prints the per-role table.
"""

import argparse
import json
from pathlib import Path

ROLES = {"evaluator": "evaluator", "sampler": "sampler_aggregator"}
KIB = 1024


def meter_totals(performance):
    """Lifetime meter totals per role, (sent, received, samples), from one
    /api/runs/{id}/performance response."""
    for update in performance.get("updates", []):
        panel = update["panel"]
        if panel.get("panel_id") == "database_payload_traffic":
            return {
                r["role"]: (
                    sum(c[0] for c in r["total"]["categories"]),
                    sum(c[1] for c in r["total"]["categories"]),
                    r["total"]["samples"],
                )
                for r in panel["payload"]["traffic"]["roles"]
            }
    raise ValueError("no database_payload_traffic panel")


def meter(path):
    try:
        return meter_totals(json.loads(path.read_text()))
    except ValueError as error:
        raise ValueError(f"{path}: {error}") from error


def role(out, name, workers, top):
    a, b = (
        json.loads((out / f"proxy-{name}.{t}.json").read_text()) for t in ("t0", "t1")
    )
    wire_seconds = b["seconds"] - a["seconds"]
    t0, t1 = (float((out / f"time.{t}").read_text()) for t in ("t0", "t1"))
    m0, m1 = (meter(out / f"meter.{t}.json")[ROLES[name]] for t in ("t0", "t1"))
    up = (b["totals"]["c2s"] - a["totals"]["c2s"]) / wire_seconds
    down = (b["totals"]["s2c"] - a["totals"]["s2c"]) / wire_seconds
    sent, received, samples = ((y - x) / (t1 - t0) for x, y in zip(m0, m1))
    reports = dict(executes=0, c2s=0, s2c=0)
    statements = []
    for sql, s1 in b["statements"].items():
        s0 = a["statements"].get(sql, {})
        delta = {k: s1[k] - s0.get(k, 0) for k in ("c2s", "s2c", "executes", "rows")}
        if "record_task_performance" in sql:
            for k in reports:
                reports[k] += delta[k]
        if delta["c2s"] or delta["s2c"]:
            statements.append(
                dict(sql=sql[:160], **{k: v / wire_seconds for k, v in delta.items()})
            )
    statements.sort(key=lambda s: -s["c2s"] - s["s2c"])
    n = reports["executes"]
    return dict(
        role=ROLES[name],
        workers=workers,
        wire_seconds=wire_seconds,
        meter_seconds=t1 - t0,
        samples_per_second=samples,
        wire_up_kib_s_per_worker=up / KIB / workers,
        wire_down_kib_s_per_worker=down / KIB / workers,
        meter_sent_kib_s_per_worker=sent / KIB / workers,
        meter_received_kib_s_per_worker=received / KIB / workers,
        coverage_up=sent / up if up else None,
        coverage_down=received / down if down else None,
        reports_per_second=n / wire_seconds,
        report_bytes_sent=reports["c2s"] / n if n else None,
        report_bytes_received=reports["s2c"] / n if n else None,
        top_statements=statements[:top],
    )


def table(rows):
    lines = []
    for r in rows:
        lines.append(
            f"{r['role']} x{r['workers']}: {r['samples_per_second']:.0f} samples/s in total, "
            f"{r['wire_seconds']:.0f} s window"
        )
        lines.append(
            f"  wire  up {r['wire_up_kib_s_per_worker']:8.1f}  down {r['wire_down_kib_s_per_worker']:8.1f} KiB/s per worker"
        )
        lines.append(
            f"  meter up {r['meter_sent_kib_s_per_worker']:8.1f}  down {r['meter_received_kib_s_per_worker']:8.1f} KiB/s per worker"
        )
        cover = [
            f"{c:.0%}" if c is not None else "-"
            for c in (r["coverage_up"], r["coverage_down"])
        ]
        lines.append(f"  meter coverage up {cover[0]}, down {cover[1]}")
        if r["report_bytes_sent"] is not None:
            lines.append(
                f"  performance report: {r['report_bytes_sent']:.0f} B sent, "
                f"{r['report_bytes_received']:.0f} B reply, {r['reports_per_second']:.1f}/s in total"
            )
        for s in r["top_statements"]:
            lines.append(
                f"    {s['c2s'] / KIB:7.2f} up {s['s2c'] / KIB:7.2f} down KiB/s  {s['executes']:6.1f}/s  {s['sql'][:90]}"
            )
    return "\n".join(lines) + "\n"


def analyze(output, top=8):
    """Write summary.json and summary.txt for one measured OUTPUT; return the summary."""
    meta = json.loads((output / "meta.json").read_text())
    rows = [role(output, "evaluator", meta["evaluators"], top)]
    rows.append(role(output, "sampler", 1, top))
    summary = dict(meta, roles=rows)
    (output / "summary.json").write_text(json.dumps(summary, indent=2))
    (output / "summary.txt").write_text(table(rows))
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--top", type=int, default=8, help="statements to list per role"
    )
    args = parser.parse_args()
    analyze(args.output, args.top)
    print((args.output / "summary.txt").read_text(), end="")


if __name__ == "__main__":
    main()
