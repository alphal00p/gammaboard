"""Controlled full-pipeline unit-evaluator matrix; each trial owns a fresh instance."""

import argparse
import csv
import html
import json
import math
import os
import shutil
import socket
import statistics
import subprocess
import time
from dataclasses import asdict, dataclass, replace
from datetime import datetime
from pathlib import Path

from benchmarks import common
from benchmarks.common import histograms, inline
from benchmarks.synthetic.process_usage import WorkerObserver, summarize_task


@dataclass(frozen=True)
class Case:
    family: str
    payload: str
    delay_us: int
    window: int
    samples: int
    backend: str = "native"
    update_ms: int = 0
    max_batch: int = 1024
    max_generation: int = 20000
    workers: int = 8
    cpu_iterations: int = 0
    histograms: int = 0
    bins: int = 0
    occupancy: int = 0
    slow_fraction: float = 0.0
    slow_seconds: float = 0.0
    trace: bool = False

    @property
    def key(self):
        mode = f"w{self.window}" if self.window else "inference"
        return f"{self.family}-{self.payload}-{self.delay_us}us-{mode}-{self.backend}-update{self.update_ms}"


def cases():
    result = []
    for delay in [0, 100, 1000]:
        for payload in ["values", "sparse", "dense"]:
            samples = 160000 if delay == 1000 else (1000000 if delay == 0 else 400000)
            if payload == "values" and delay == 0:
                samples = 4000000
            for window in [0, 1000, 5000, 20000]:
                result.append(Case("core", payload, delay, window, samples))
    for payload in ["values", "sparse", "dense"]:
        for window in [0, 5000]:
            result.append(
                Case("process", payload, 100, window, 400000, backend="binary")
            )
    for backend in ["native", "binary", "json"]:
        for window in [0, 5000]:
            result.append(
                Case(
                    "transport",
                    "small",
                    100,
                    window,
                    400000,
                    backend=backend,
                    max_batch=256,
                )
            )
    for backend in ["native", "binary"]:
        result.append(Case("entropy", "dense", 100, 5000, 400000, backend=backend))
    for delay in [10, 100]:
        result.append(Case("update", "values", 100, 5000, 400000, update_ms=delay))
    return result


def evaluator_args(case):
    params = {
        "continuous_dims": 6,
        "cpu_iterations_per_sample": case.cpu_iterations,
        "sample_cost": {
            "slow_fraction": case.slow_fraction,
            "slow_seconds": case.slow_seconds,
            "seed": 17,
        },
        "timing": {"per_sample_seconds": case.delay_us / 1e6},
    }
    # Keep histogram capability in values-only controls; the requested accumulator
    # must suppress construction/transport, not a different evaluator implementation.
    params["observables"] = {
        "histograms": case.histograms or (2 if case.payload == "small" else 8),
        "bins": case.bins or (16 if case.payload == "small" else 64),
        "filled_bins_per_sample": case.occupancy
        or (32 if case.payload == "dense" else 1),
        "vary_weights": case.family == "entropy",
        "seed": 42,
    }
    return params


def card(case, worker):
    params = evaluator_args(case)
    evaluator = (
        dict(kind="unit", **params)
        if case.backend == "native"
        else {
            "kind": "process_evaluator",
            "command": [str(worker), "--format", case.backend],
            "args": params,
        }
    )
    accumulator = "scalar" if case.payload == "values" else "gammaloop"
    return f"""name = "{case.key}"
evaluator = {inline(evaluator)}
evaluator_requirements = {{ bench_evaluator = 1 }}
sampler_requirements = {{ bench_sampler = 1 }}
[evaluator_runner_params]
performance_snapshot_interval_ms = 2000
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 2000
performance_snapshot_interval_ms = 2000
[sampler_aggregator_runner_params.queue]
max_batch_size = {case.max_batch}
max_generation_size = {case.max_generation}
[[task_queue]]
name = "measure"
kind = "sample"
stop_condition = {{ max_samples = {case.samples} }}
accumulator = {{ config = "{accumulator}" }}
[task_queue.sampler.config]
kind = "naive_monte_carlo"
seed = 1234
training_window_samples = {case.window}
update_timing = {{ overhead_seconds = {case.update_ms / 1000.0} }}
"""


def seconds(a, b):
    return (datetime.fromisoformat(b) - datetime.fromisoformat(a)).total_seconds()


def scientific_result(bundle, case):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    if task["state"] != "completed" or task["samples"] != case.samples:
        raise ValueError("task did not publish the complete sample budget")
    output = task["snapshot"]["persisted_output"]
    estimate = output if case.payload == "values" else output["estimate"]
    components = {c["name"]: c["state"] for c in estimate["components"]}
    main = components["value" if case.payload == "values" else "real"]
    if main["count"] != case.samples or not math.isclose(
        main["sum_weighted_value"], case.samples, rel_tol=1e-12
    ):
        raise ValueError("incorrect scalar total or sample count")
    observed = histograms(output)
    expected = (
        0
        if case.payload == "values"
        else evaluator_args(case)["observables"]["histograms"]
    )
    if len(observed) != expected:
        raise ValueError("incorrect histogram coverage")
    for histogram in observed.values():
        if len(histogram["bins"]) != evaluator_args(case)["observables"]["bins"]:
            raise ValueError("incorrect histogram bin count")
        total = sum(b["sum_weights"] for b in histogram["bins"])
        if histogram["sample_count"] != case.samples or not math.isclose(
            total, case.samples, rel_tol=1e-10
        ):
            raise ValueError("incorrect histogram sample count or total")
    return {
        "mean": main["sum_weighted_value"] / case.samples,
        "histograms": len(observed),
        "valid": True,
    }


def telemetry(snapshots, case):
    evaluators, samplers = {}, {}
    for snapshot in snapshots:
        for name, target in [("evaluators", evaluators), ("samplers", samplers)]:
            for row in snapshot.get(name, []):
                key = (row["worker_id"], row["metrics"].get("epoch"))
                target[key] = row
    metrics = [r["metrics"] for r in evaluators.values()]
    result = {
        key: sum(m.get("cumulative", {}).get(key, 0) for m in metrics)
        for key in [
            "evaluate_seconds",
            "materialize_seconds",
            "fetch_wait_seconds",
            "submit_seconds",
            "submit_wait_seconds",
        ]
    }
    result["reported_evaluated_samples"] = sum(
        m.get("samples_evaluated", 0) for m in metrics
    )
    result["reported_batches"] = sum(m.get("batches_completed", 0) for m in metrics)
    result["reported_observable_samples"] = sum(
        m.get("engine_diagnostics", {}).get("observable_samples", 0) for m in metrics
    )
    if case.payload == "values" and result["reported_observable_samples"]:
        raise ValueError("values-only evaluator constructed histogram output")
    result["sampler_diagnostics"] = [
        r["metrics"].get("engine_diagnostics") for r in samplers.values()
    ]
    # A secondary publication-based interval. It is deliberately absent if the
    # run is too short; task timestamps remain the primary end-to-end measure.
    points = [
        s
        for s in snapshots
        if s.get("task_id")
        and case.samples * 0.1 <= s["completed_samples"] <= case.samples * 0.9
    ]
    if len(points) >= 3:
        elapsed = seconds(points[0]["observed_at"], points[-1]["observed_at"])
        accepted = points[-1]["completed_samples"] - points[0]["completed_samples"]
        if elapsed >= 1 and accepted > 0:
            result["interior_samples_per_second"] = accepted / elapsed
            result["interior_seconds"] = elapsed
    return result


def run_case(args, case, repeat, cpus):
    directory = args.output / f"trial-{repeat:02d}-{case.key}"
    directory.mkdir()
    run_card = directory / "run.toml"
    run_card.write_text(getattr(args, "card_factory", card)(case, args.worker))
    common.write_json(directory / "case.json", asdict(case))
    snapshots = []
    started = time.monotonic()
    load_before = common.core_loads(cpus)
    print(f"START {directory.name} samples={case.samples}", flush=True)
    with common.Session(
        args.binary,
        directory,
        budget=2100,
        max_connections=getattr(args, "max_connections", 128),
        offset=args.port_offset,
        infrastructure_cpus=cpus[:2],
        shared_buffers="128MB",
        worker_environments=getattr(args, "worker_environments", None),
    ) as session:
        shutil.copy2(session.instance, directory / "instance.toml")
        session.start_pinned_workers(cpus[3 : 3 + case.workers], cpus[2])
        # Callers pass their own observer instead of patching this module, so
        # concurrent harnesses in one process do not swap each other's.
        with getattr(args, "observer", WorkerObserver)(session, directory):
            created = session.cli("run", "create", run_card)
            run = created["run_id"]
            session.cli("run", "start", run, "--max-evaluators", case.workers)
            deadline = time.monotonic() + 1800
            with (directory / "snapshots.jsonl").open("w") as stream:
                while time.monotonic() < deadline:
                    tasks = session.cli("run", "task", "list", run)
                    task = next(t for t in tasks if t["name"] == "measure")
                    snapshot = session.cli("run", "performance", run)
                    snapshots.append(snapshot)
                    stream.write(json.dumps(snapshot, allow_nan=False) + "\n")
                    stream.flush()
                    if task["state"] == "failed":
                        raise RuntimeError(task["failure_reason"])
                    if task["state"] == "completed":
                        break
                    time.sleep(0.5)
                else:
                    raise TimeoutError("trial did not finish within thirty minutes")
            # Allow final asynchronous evaluator publications to settle before diagnostics.
            snapshots.append(session.cli("run", "performance", run))
            common.write_json(directory / "final-performance.json", snapshots[-1])
            common.write_json(directory / "task.json", task)
            bundle = session.cli("run", "export", run, "--kind", "results")
            common.write_json(directory / "results.json", bundle)
            elapsed = seconds(task["started_at"], task["completed_at"])
            result = dict(
                **asdict(case),
                case=case.key,
                repeat=repeat,
                task_seconds=elapsed,
                samples_per_second=case.samples / elapsed,
                allocated_core_seconds=task["cpu_seconds"],
                scientific=getattr(args, "scientific_check", scientific_result)(
                    bundle, case
                ),
                **telemetry(snapshots, case),
            )
            session.cli("run", "wait", run, "--until", "idle", "--timeout", "60s")
    result.update(
        process_cpu=summarize_task(directory, task["started_at"], task["completed_at"]),
        total_trial_seconds=time.monotonic() - started,
        core_load_before=load_before,
        core_load_after=common.core_loads(cpus),
    )
    common.write_json(directory / "measurement.json", result)
    print(
        f"DONE {directory.name} {result['samples_per_second']:.1f} samples/s; {elapsed:.2f}s",
        flush=True,
    )
    return result


def report(output, rows):
    groups = {}
    for row in rows:
        groups.setdefault(row["case"], []).append(row)
    summary = []
    for key, trials in groups.items():
        item = {
            k: v for k, v in trials[0].items() if k in asdict(Case("", "", 0, 0, 0))
        }
        durations = [r["task_seconds"] for r in trials]
        item.update(
            case=key,
            trials=len(trials),
            mean_seconds=statistics.mean(durations),
            samples_per_second=item["samples"] / statistics.mean(durations),
            min_seconds=min(durations),
            max_seconds=max(durations),
            allocated_core_seconds=statistics.mean(
                r["allocated_core_seconds"] for r in trials
            ),
        )
        summary.append(item)
    common.write_json(output / "summary.json", summary)
    if summary:
        with (output / "summary.csv").open("w") as stream:
            writer = csv.DictWriter(stream, fieldnames=list(summary[0]))
            writer.writeheader()
            writer.writerows(summary)
    lines = [
        "# Synthetic unit evaluator: fresh pipeline measurements",
        "",
        "Every trial starts with a fresh private database and pinned workers. Automatic evaluator batching is used throughout. Task times include initialization, the first probe, draining and final publication; private-instance startup/cleanup are excluded.",
        "",
        "## Training versus inference",
        "",
        "| Payload | Delay/sample | Inference samples/s | W1000 time ratio | W5000 time ratio | W20000 time ratio |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    core = {
        (r["payload"], r["delay_us"], r["window"]): r
        for r in summary
        if r["family"] == "core"
    }
    for payload in ["values", "sparse", "dense"]:
        for delay in [0, 100, 1000]:
            inference = core.get((payload, delay, 0))
            if not inference:
                continue
            ratios = [
                (
                    f"{core[(payload, delay, w)]['mean_seconds'] / inference['mean_seconds']:.2f}×"
                    if (payload, delay, w) in core
                    else "pending"
                )
                for w in [1000, 5000, 20000]
            ]
            lines.append(
                f"| {payload} | {delay} µs | {inference['samples_per_second']:,.0f} | "
                + " | ".join(ratios)
                + " |"
            )
    lines += [
        "",
        "## Subprocess and update controls",
        "",
        "| Comparison | Time ratio to matched native/zero-update case |",
        "|---|---:|",
    ]
    for row in summary:
        reference = None
        if row["family"] in ("process", "update"):
            reference = core.get((row["payload"], row["delay_us"], row["window"]))
        elif row["family"] == "transport" and row["backend"] != "native":
            reference = next(
                (
                    r
                    for r in summary
                    if r["family"] == "transport"
                    and r["window"] == row["window"]
                    and r["backend"] == "native"
                ),
                None,
            )
        elif row["family"] == "entropy":
            family = "core" if row["backend"] == "native" else "process"
            reference = next(
                (
                    r
                    for r in summary
                    if r["family"] == family
                    and r["payload"] == row["payload"]
                    and r["window"] == row["window"]
                    and r["delay_us"] == row["delay_us"]
                ),
                None,
            )
        if reference:
            lines.append(
                f"| {row['case']} | {row['mean_seconds'] / reference['mean_seconds']:.2f}× |"
            )
    lines += [
        "",
        "## All completed cases",
        "",
        "| Case | Trials | Samples/s | Mean task seconds | Min–max seconds |",
        "|---|---:|---:|---:|---:|",
    ]
    for row in summary:
        lines.append(
            f"| {row['case']} | {row['trials']} | {row['samples_per_second']:,.0f} | {row['mean_seconds']:.3f} | {row['min_seconds']:.3f}–{row['max_seconds']:.3f} |"
        )
    lines += [
        "",
        "## Scope and evidence",
        "",
        "- Constant integrand f=1 with exact known integral. Values-only cases retain histogram capability but request no histograms. Sparse/dense layouts use 8 histograms × 64 bins; occupancy is 1/32 per sample, with uniform relative weights. Separate entropy controls vary the dense weights while retaining the same occupancy.",
        "- Core/process cases cap evaluator batches at 1,024 and generation at 20,000. These are memory-controlled automatic-batching tests, not the production default caps. JSON transport controls use 2 × 16 bins and a matched batch cap of 256 for all three paths.",
        "- Each core workload uses the same fixed sample budget across inference/training. Synthetic training has no optimization cost unless an update delay is specified. It isolates feedback barriers and work allocation; it is not a Havana or neural-model benchmark.",
        "- Two repetitions reverse case order. Shared-host load is recorded; this is not an exclusive-host measurement. Ratios compare this same frozen implementation, not historical benchmark timings.",
        "- Evaluator cumulative timers overlap asynchronous work and may stop publishing before the final accepted sample; coverage is recorded. Do not add them to reconstruct task wall time. Interior publication-based rates are secondary and omitted for short intervals.",
        "- Raw task/results/telemetry and cleanup receipts are in each trial directory. Binary hashes, source snapshot, migrations, CPU placement and the plan are in inputs/manifest.json and plan.json.",
    ]
    (output / "report.md").write_text("\n".join(lines) + "\n")
    table = "".join(
        "<tr>"
        + "".join(
            f"<td>{html.escape(str(row[k]))}</td>"
            for k in [
                "case",
                "trials",
                "samples_per_second",
                "mean_seconds",
                "min_seconds",
                "max_seconds",
            ]
        )
        + "</tr>"
        for row in summary
    )
    (output / "report.html").write_text(
        '<!doctype html><meta charset="utf-8"><title>Synthetic pipeline tests</title><style>body{font:16px system-ui;max-width:1500px;margin:40px auto;padding:0 20px}table{border-collapse:collapse}td,th{padding:7px;border-bottom:1px solid #ccc;text-align:left}</style><h1>Synthetic pipeline tests</h1><p><a href="report.md">Analysis and methodology</a> · <a href="summary.csv">CSV</a> · <a href="inputs/manifest.json">Provenance</a></p><table><thead><tr>'
        + "".join(
            f"<th>{h}</th>"
            for h in ["Case", "Trials", "Samples/s", "Mean seconds", "Min", "Max"]
        )
        + "</tr></thead><tbody>"
        + table
        + "</tbody></table>"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--cpus",
        help="two infrastructure, one sampler, eight evaluator physical CPU IDs",
    )
    parser.add_argument("--port-offset", type=int, default=450)
    parser.add_argument("--repetitions", type=int, default=2)
    parser.add_argument("--pilot", action="store_true")
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("repetitions must be positive")
    cpus = (
        list(map(int, args.cpus.split(",")))
        if args.cpus
        else common.idle_cpus(common.physical_cpus(), 11)
    )
    if (
        len(cpus) != 11
        or len(set(cpus)) != 11
        or not set(cpus) <= set(common.physical_cpus())
    ):
        parser.error("11 distinct available physical cores required")
    for port in [5400 + args.port_offset, 4000 + args.port_offset]:
        with socket.socket() as sock:
            if sock.connect_ex(("127.0.0.1", port)) == 0:
                parser.error(f"port {port} occupied")
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    inputs = args.output / "inputs"
    inputs.mkdir()
    build_profile = args.binary.parent.name
    for source, name in [
        (args.binary, "gammaboard"),
        (args.binary.with_name("gb"), "gb"),
        (args.worker, "synthetic_evaluator"),
    ]:
        shutil.copy2(source, inputs / name)
    args.binary = inputs / "gammaboard"
    args.worker = inputs / "synthetic_evaluator"
    for directory in ["migrations", "benchmarks", "src"]:
        shutil.copytree(
            common.ROOT / directory,
            inputs / directory,
            ignore=shutil.ignore_patterns("__pycache__"),
        )
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copy2(common.ROOT / name, inputs / name)
    (inputs / "working-tree.patch").write_bytes(
        subprocess.check_output(["git", "diff"], cwd=common.ROOT)
    )
    os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(inputs / "migrations")
    manifest = dict(
        **common.machine_metadata(),
        cpus=cpus,
        pilot=args.pilot,
        repetitions=args.repetitions,
        build_profile_label=build_profile,
        rustflags=os.environ.get("RUSTFLAGS", ""),
        rustc=subprocess.check_output(["rustc", "--version"], text=True).strip(),
        build_info=json.loads(
            subprocess.check_output([str(args.binary), "build-info"], text=True)
        ),
        source_revision=subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True, cwd=common.ROOT
        ).strip(),
        postgres=subprocess.check_output(["postgres", "--version"], text=True).strip(),
        hashes={
            str(p.relative_to(inputs)): common.file_hash(p)
            for p in inputs.rglob("*")
            if p.is_file()
        },
    )
    common.write_json(inputs / "manifest.json", manifest)
    plan = cases()
    if args.pilot:
        plan = [
            replace(plan[0], samples=20000),
            replace(plan[5], samples=10000),
            replace(plan[9], samples=10000, backend="binary"),
        ]
    common.write_json(args.output / "plan.json", [asdict(c) for c in plan])
    rows = []
    try:
        for repeat in range(1, args.repetitions + 1):
            for case in plan if repeat % 2 else reversed(plan):
                rows.append(run_case(args, case, repeat, cpus))
                common.write_json(args.output / "measurements.json", rows)
                report(args.output, rows)
    except BaseException as error:
        common.write_json(
            args.output / "failure.json", {"error": str(error), "completed": len(rows)}
        )
        report(args.output, rows)
        raise
    common.write_json(
        args.output / "status.json",
        {"complete": True, "trials": len(rows), "cases": len(plan)},
    )
    print(f"Report: {args.output / 'report.md'}", flush=True)


if __name__ == "__main__":
    main()
