"""Matched native CPU workload: direct memory pipeline versus production runners."""

import json
import math
import os
import statistics
import subprocess
import time
import tomllib

from . import common as bench, frontier
from .figures import amortization_figure
from .reporting import publish

BATCH_SIZES = [128, 512, 2048, 8192, 32768]
WORKERS = [1, 16]
GENERATION_SIZE = 262144


def workload(batch, workers, target_batch_seconds=None):
    """Bound generation cost across the joint sweep, respecting the queue default."""
    if target_batch_seconds is not None:
        if not math.isfinite(target_batch_seconds) or not 0.01 <= target_batch_seconds <= 2:
            raise ValueError("target batch seconds must be in 0.01..2")
        return target_batch_seconds / batch, min(
            GENERATION_SIZE, 4 * (1 << (workers - 1).bit_length()) * batch
        )
    return 5e-6, GENERATION_SIZE


def run_direct(binary, directory, config):
    directory.mkdir()
    bench.write_json(directory / "config.json", config)
    result = subprocess.run(
        [str(binary), "--json", "benchmark", "amortization", str(directory / "config.json")],
        cwd=bench.ROOT,
        capture_output=True,
        text=True,
        timeout=180,
    )
    (directory / "stderr.log").write_text(result.stderr)
    if result.returncode:
        raise RuntimeError(f"direct reference failed: {result.stderr}")
    measured = json.loads(result.stdout)
    bench.write_json(directory / "measurement.json", measured)
    return measured


def comparison(direct, runner, allow_inadequate=False):
    # In training mode the sampler accepts whole generations, so a window holding
    # only a few of them (a toy smoke window on a slow runner) can stay
    # inadequate. Smoke records such a window; an invalid one always fails.
    if not runner["valid"] or direct["rate"] <= 0:
        raise ValueError("invalid amortization measurement")
    if not runner["adequate"] and not allow_inadequate:
        raise ValueError("inadequate amortization measurement")
    return dict(
        adequate=runner["adequate"],
        direct_samples_per_second=direct["rate"],
        gammaboard_samples_per_second=runner["rate"],
        evaluator_batch_ms=1000 * direct["mean_evaluate_batch_seconds"],
        overhead_percent=100 * (direct["rate"] / runner["rate"] - 1),
    )


def execute(args):
    workers = args.workers or WORKERS
    sizes = args.batch_sizes or BATCH_SIZES
    target_batch_seconds = args.target_batch_seconds
    if len(workers) != len(set(workers)) or any(n < 1 or n > 64 for n in workers):
        raise ValueError("amortization worker counts must be unique and in 1..64")
    if len(sizes) != len(set(sizes)) or any(
        n < 16 or n > 32768 or GENERATION_SIZE % n for n in sizes
    ):
        raise ValueError("batch sizes must divide 262144 and be in 16..32768")
    workload(sizes[0], workers[0], target_batch_seconds)
    candidates = bench.physical_cpus()
    required = max(workers) + 9
    if len(candidates) < required or (args.cpu_limit and args.cpu_limit < required):
        raise ValueError(f"amortization needs {required} physical cores for these worker counts")
    loads = bench.core_loads(candidates, seconds=2)
    # Load order, not CPU number: with repeated smoke slots the sampler and
    # evaluator blocks then still land on different CPUs.
    cpus = bench.by_load(candidates, loads)[:required]
    sampler_cpus, database_cpus, evaluator_cpus = cpus[:5], cpus[5:9], cpus[9:]
    output = bench.fresh_directory(args.output)
    binary, hashes = bench.preserve_inputs(output, args.binary)
    for key in (
        "OMP_NUM_THREADS",
        "OPENBLAS_NUM_THREADS",
        "MKL_NUM_THREADS",
        "TOKIO_WORKER_THREADS",
    ):
        os.environ[key] = "1"
    manifest = dict(
        experiment="amortization",
        schema_version=1,
        status="running",
        workers=workers,
        batch_sizes=sizes,
        target_batch_seconds=target_batch_seconds,
        repetitions=args.repetitions,
        duration_seconds=args.duration,
        generation_size=None if target_batch_seconds else GENERATION_SIZE,
        max_generation_size=GENERATION_SIZE,
        generation_policy=(
            "four batches per evaluator, rounding worker count up to a power of two, capped at 262144"
            if target_batch_seconds else "fixed sample count"
        ),
        initial_core_loads={cpu: loads[cpu] for cpu in cpus},
        sampler_cpus=sampler_cpus,
        database_cpus=database_cpus,
        evaluator_cpus=evaluator_cpus,
        binary_sha256=bench.file_hash(binary),
        harness_files=hashes,
        scope="Native CPU work, six uniform coordinates, f(x)=x[0]; same sampler/evaluator/accumulator engines and generation-level feedback. Direct bounded in-memory pipeline versus PostgreSQL and production runners. Steady-state accepted throughput; startup/final drain excluded. Shared host; feedback is transport/ingestion, not model optimization.",
        elapsed_seconds=0,
        **bench.machine_metadata(),
    )
    bench.write_json(output / "manifest.json", manifest)
    start = time.monotonic()
    budget = args.budget or 3600
    config = dict(
        batch_size=1024,
        generation_size=16384,
        cpu_iterations_per_sample=2000,
        feedback=False,
        duration_seconds=0.3,
        evaluator_cpus=evaluator_cpus[:1],
        sampler_cpus=sampler_cpus,
    )
    try:
        pilot = run_direct(binary, output / "calibration", config)
        cost = pilot["mean_evaluate_batch_seconds"] / config["batch_size"]
        seconds_per_iteration = cost / config["cpu_iterations_per_sample"]
        config.update(
            generation_size=GENERATION_SIZE,
            duration_seconds=args.duration,
        )
        manifest.update(seconds_per_iteration=seconds_per_iteration, calibration=pilot)
        bench.write_json(output / "manifest.json", manifest)
        suite = tomllib.loads((bench.ROOT / "benchmarks/frontier.toml").read_text())
        suite.update(
            workers=workers,
            max_generation_size=GENERATION_SIZE,
            sampler_io_threads=4,
            database_shared_buffers="1GB",
            measurement_seconds=args.duration,
        )
        records = []
        for repeat in range(args.repetitions):
            for count in (workers if repeat % 2 == 0 else workers[::-1]):
                directory = output / f"repeat-{repeat:02}-workers-{count}"
                directory.mkdir()
                remaining = budget - (time.monotonic() - start)
                if remaining < 180:
                    raise TimeoutError("amortization time budget exhausted")
                # A fresh database/fleet per count and repeat, paired direct/runner cases.
                with bench.Session(
                    binary,
                    directory,
                    remaining,
                    args.port_offset,
                    infrastructure_cpus=database_cpus,
                    shared_buffers="1GB",
                    keep_instance=(args.keep_instance / args.command / directory.name) if args.keep_instance else None,
                ) as session:
                    session.start_pinned_workers(evaluator_cpus[:count], sampler_cpus)
                    selected = sizes if repeat % 2 == 0 else sizes[::-1]
                    modes = (
                        ["materialized", "training"]
                        if repeat % 2 == 0
                        else ["training", "materialized"]
                    )
                    for size in selected:
                        eval_seconds, generation = workload(size, count, target_batch_seconds)
                        iterations = max(1, round(eval_seconds / seconds_per_iteration))
                        case_suite = dict(
                            suite,
                            max_generation_size=generation,
                            max_batch_seconds=max(suite["max_batch_seconds"], generation * eval_seconds),
                            measurement_seconds=max(
                                args.duration, 2 * generation * eval_seconds / count
                            ),
                        )
                        for mode in modes:
                            case = directory / f"batch-{size}-{mode}"
                            case.mkdir()
                            point = frontier.Point(mode, eval_seconds * 1e6, count, size)
                            settings = frontier.queue_settings(point, case_suite)
                            text = frontier.card(mode, 0, case_suite).replace(
                                "cpu_iterations_per_sample = 0",
                                f"cpu_iterations_per_sample = {iterations}",
                            )
                            native = dict(
                                config,
                                batch_size=size,
                                generation_size=generation,
                                cpu_iterations_per_sample=iterations,
                                feedback=mode == "training",
                                evaluator_cpus=evaluator_cpus[:count],
                            )
                            results = {}
                            for role in (
                                ["direct", "gammaboard"]
                                if repeat % 2 == 0
                                else ["gammaboard", "direct"]
                            ):
                                if role == "direct":
                                    results[role] = run_direct(binary, case / role, native)
                                else:
                                    (case / "window").mkdir()
                                    with frontier.LiveRun(
                                        session,
                                        case / role,
                                        case_suite,
                                        mode,
                                        point.eval_us,
                                        point,
                                        card_text=text,
                                    ) as live:
                                        results[role] = live.measure(point, case / "window")
                            row = dict(
                                repeat=repeat,
                                workers=count,
                                batch=size,
                                target_eval_us=point.eval_us,
                                target_batch_seconds=target_batch_seconds,
                                cpu_iterations_per_sample=iterations,
                                generation_size=generation,
                                mode=mode,
                                directory=str(case.relative_to(output)),
                                load_average=os.getloadavg(),
                                settings=settings,
                                **comparison(
                                    results["direct"], results["gammaboard"], args.allow_inadequate
                                ),
                            )
                            records.append(row)
                            bench.write_json(output / "results.json", records)
                            print(
                                f"{len(records)}/{args.repetitions*len(workers)*len(sizes)*2}: "
                                f"N={count} B={size} {point.eval_us:g} us/sample {mode}: {row['overhead_percent']:.1f}% "
                                f"overhead, compute {row['evaluator_batch_ms']:.3f} ms"
                                + ("" if row["adequate"] else " (inadequate window)"),
                                flush=True,
                            )
        manifest["status"] = "completed"
    except BaseException:
        manifest["status"] = "incomplete"
        raise
    finally:
        manifest["elapsed_seconds"] = time.monotonic() - start
        bench.write_json(output / "manifest.json", manifest)
    return output


def summarize(records):
    rows = []
    for workers, mode, batch in sorted({(r["workers"], r["mode"], r["batch"]) for r in records}):
        group = [
            r for r in records if (r["workers"], r["mode"], r["batch"]) == (workers, mode, batch)
        ]
        values = [r["overhead_percent"] for r in group]
        rows.append(
            dict(
                workers=workers,
                mode=mode,
                batch=batch,
                trials=len(group),
                evaluator_batch_ms=statistics.median(r["evaluator_batch_ms"] for r in group),
                evaluator_sample_us=statistics.median(
                    1000 * r["evaluator_batch_ms"] / batch for r in group
                ),
                overhead_percent=statistics.median(values),
                overhead_low=min(values),
                overhead_high=max(values),
                direct_samples_per_second=statistics.median(
                    r["direct_samples_per_second"] for r in group
                ),
                gammaboard_samples_per_second=statistics.median(
                    r["gammaboard_samples_per_second"] for r in group
                ),
            )
        )
    return rows


def report(directory):
    manifest = json.loads((directory / "manifest.json").read_text())
    target = manifest.get("target_batch_seconds")
    limit = manifest.get("max_generation_size")
    generation_note = (
        f"Generations capped at {limit:,} samples." if limit
        else "Generations: ≥4 batches/evaluator." if target else ""
    )
    records = (
        json.loads((directory / "results.json").read_text())
        if (directory / "results.json").exists()
        else []
    )
    rows = summarize(records)
    bench.write_json(directory / "summary.json", rows)
    figure = amortization_figure([], records, directory) if target else amortization_figure(records, [], directory)
    return publish(
        directory,
        "GammaBoard amortization",
        rows,
        [figure],
        [
            "Extra runtime = 100 × (direct accepted throughput / GammaBoard accepted throughput − 1), an equivalent steady-state work comparison. Startup and final draining are excluded.",
            "Matched CPU arithmetic, six-dimensional uniform sampler, scalar accumulation, generation size and optional generation feedback within each pair. Native engines; this is not a process-API or GLNIS optimizer measurement.",
            (f"Joint sweep: target {1000 * target:g} ms compute/batch; smaller batches use more CPU work per sample. Generation size is four batches per evaluator (rounding the evaluator count up to a power of two) in both paths. {generation_note}"
             if target else f"Fixed approximately 5 µs/sample; only batch size changes. {generation_note}"),
            "Lines show medians and bands the full range across repetitions. Negative values mean the production pipeline was faster in that pair; they are not clipped.",
            "Linear y axis; the x axis is the measured direct evaluator time per sample, including local accumulation." if target else "Y axis linear within ±10%, logarithmic beyond.",
            "Fixed disjoint core allocations, not an exclusive host. Infrastructure costs are additional to the matching sampler and evaluator allocations.",
        ],
    )


# Paper Figure 5: 5 µs/sample, and a fixed 163.84 ms of compute per batch.
PAPER_TARGET_BATCH_SECONDS = 0.16384


def markdown(summaries):
    lines = [
        "Extra steady-state runtime (%) against the matched direct pipeline; median (min–max) over repetitions.",
        "",
        "| Sweep | Evaluators | Feedback | Samples per batch | Direct µs/sample | Extra runtime (%) |",
        "|:---|---:|:---|---:|---:|---:|",
    ]
    for sweep, rows in summaries.items():
        for r in rows:
            lines.append(
                f'| {sweep} | {r["workers"]} | {"on" if r["mode"] == "training" else "off"} | '
                f'{r["batch"]:,} | {r["evaluator_sample_us"]:.3g} | '
                f'{r["overhead_percent"]:.1f} ({r["overhead_low"]:.1f} to {r["overhead_high"]:.1f}) |'
            )
    return "\n".join(lines)


def run(ctx):
    from .cli import family, run_family

    options = [
        "--workers",
        *([1] if ctx.smoke else WORKERS),
        "--batch-sizes",
        *([2048] if ctx.smoke else [128, 2048, 32768]),
        "--repetitions",
        1 if ctx.smoke else 3,
        "--duration",
        6 if ctx.smoke else 12,
        "--budget",
        1800 if ctx.smoke else 7200,
        *(["--allow-inadequate"] if ctx.smoke else []),
    ]
    sweeps = dict(
        fixed=[],
        target=["--target-batch-seconds", 0.01 if ctx.smoke else PAPER_TARGET_BATCH_SECONDS],
    )
    records, summaries = {}, {}
    for name, extra in sweeps.items():
        run_family(family(ctx, "amortization", ctx.output / name, *options, *extra))
        records[name] = json.loads((ctx.output / name / "results.json").read_text())
        summaries[name] = summarize(records[name])
    amortization_figure(records["fixed"], records["target"], ctx.output)
    bench.write_json(ctx.output / "summary.json", summaries)
    flags = []
    # As for frontier: a slow runner may leave a toy window inadequate; flag
    # only when no window measured sustained throughput at all.
    if not any(r["adequate"] for rows in records.values() for r in rows):
        flags.append("no adequate amortization window")
    return dict(
        summary=summaries,
        markdown=markdown(summaries),
        files=["amortization.png", "amortization.pdf", "fixed/report.html", "target/report.html"],
        flags=flags,
    )
