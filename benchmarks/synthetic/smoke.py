"""Smoke run of the synthetic scheduling harness through its whole lifecycle.

Tiny cases, one trial each, every trial on a fresh private deployment via
`suite.run_case`. This checks that the harness still works end to end; the
timings are not measurements. The synthetic suite has no baseline sizes.

- `suite/`: native unit evaluator (scalar inference; histograms with a feedback
  window) and the same histogram case through the `synthetic_evaluator` process
  wrapper. `verify` compares native and process moments, which must agree.
- `consolidated/`: a frozen stream replayed by the Python process workers
  (`fixed_sampler.py`, `fixed_cost_evaluator.py`) with a partial last window
  and pipeline tracing, checked by the consolidated suite's `validate`.
"""

import json
import random
import shutil
import time
from dataclasses import asdict, replace
from pathlib import Path
from types import SimpleNamespace

from benchmarks import common
from benchmarks.synthetic import consolidated, suite
from benchmarks.synthetic.verify import verify

BRANCH = "current"
REPEAT = 1
STREAM_SAMPLES = 1000

MATRIX = [
    replace(suite.Case("core", "values", 0, 0, 2000), workers=1),
    replace(suite.Case("core", "sparse", 0, 1000, 2000), workers=1),
    suite.Case(
        "process", "sparse", 0, 1000, 2000, backend="binary", max_batch=256, workers=1
    ),
]
# 2500 samples in windows of 1003 leave a partial last window; the stream repeats.
FIXED = suite.Case(
    "partial-window", "values", 0, 1003, 2500, backend="binary", workers=1, trace=True
)


def run(ctx):
    if not ctx.smoke:
        raise ValueError("the synthetic scheduling suite runs only as a smoke test")
    if len(ctx.cpus) < 4:
        raise ValueError(
            "synthetic smoke needs 4 CPUs: 2 infrastructure, 1 sampler, 1 evaluator"
        )
    cpus = list(ctx.cpus[:4])
    started = time.monotonic()
    rows, verification = matrix(ctx, cpus)
    fixed, validation = fixed_stream(ctx, cpus, ctx.port_offset + len(MATRIX))
    rows.append(fixed)
    cases = [
        dict(
            case=row["case"],
            task_seconds=row["task_seconds"],
            trial_seconds=row["total_trial_seconds"],
            samples=row["samples"],
        )
        for row in rows
    ]
    summary = dict(
        cases=cases,
        suite_verification={
            k: verification[k]
            for k in ["trials", "groups", "moment_comparisons", "max_scaled_moment_difference"]
        },
        consolidated_validation={
            k: validation[k] for k in ["trials", "complete", "max_scaled_difference"]
        },
        trace_packets=fixed["allocation"]["packets"],
        elapsed_seconds=time.monotonic() - started,
    )
    lines = [
        "| Case | Samples | Task s | Trial s |",
        "|---|---:|---:|---:|",
        *(
            f"| {c['case']} | {c['samples']} | {c['task_seconds']:.2f} | {c['trial_seconds']:.1f} |"
            for c in cases
        ),
        "",
        f"Native/process moments agree ({verification['moment_comparisons']} comparisons); "
        f"the fixed-stream replay matches its reference over {fixed['allocation']['packets']} traced packets.",
    ]
    return dict(
        summary=summary,
        markdown="\n".join(lines) + "\n",
        files=[
            "suite/report.md",
            "suite/summary.json",
            "suite/verification.json",
            "consolidated/report.md",
            "consolidated/verification.json",
        ],
    )


def matrix(ctx, cpus):
    output = ctx.output / "suite"
    branch = output / BRANCH
    branch.mkdir(parents=True)
    # verify() checks coverage against this and groups trials by workload, so
    # the native and process histogram cases are compared moment by moment.
    common.write_json(
        output / "expected-cohort.json", [[BRANCH, REPEAT, c.key] for c in MATRIX]
    )
    rows = []
    for index, case in enumerate(MATRIX):
        options = SimpleNamespace(
            output=branch,
            binary=ctx.binary,
            worker=ctx.example("synthetic_evaluator"),
            port_offset=ctx.port_offset + index,
        )
        row = suite.run_case(options, case, REPEAT, cpus)
        row["branch"] = BRANCH
        common.write_json(branch / f"trial-{REPEAT:02d}-{case.key}" / "measurement.json", row)
        rows.append(row)
    suite.report(output, rows)
    verification = verify(output)
    if verification["moment_comparisons"] == 0:
        raise ValueError("native and process histogram moments were not compared")
    return rows, verification


def fixed_stream(ctx, cpus, port_offset):
    output = ctx.output / "consolidated"
    inputs = output / "inputs"
    inputs.mkdir(parents=True)
    # Run copies, as prepare_consolidated freezes them, so the worker scripts'
    # directory on sys.path is not the benchmark package.
    for name in ["fixed_sampler.py", "fixed_cost_evaluator.py"]:
        shutil.copy2(Path(__file__).with_name(name), inputs / name)
    stream = inputs / "uniform-cost.json"
    rng = random.Random(1234)
    # The last coordinate is the evaluator's sleep per sample (100 µs).
    samples = [
        dict(
            continuous=[rng.random() for _ in range(5)] + [0.0001],
            discrete=[],
            sampler_weight=1.0,
        )
        for _ in range(STREAM_SAMPLES)
    ]
    common.write_json(
        stream,
        dict(
            stratification=None,
            samples=samples,
            training_projection_sum=float(STREAM_SAMPLES),
        ),
    )
    fixture = dict(
        stream=str(stream),
        stream_sha256=common.file_hash(stream),
        evaluator=dict(
            kind="process_evaluator",
            command=[str(ctx.python), str(inputs / "fixed_cost_evaluator.py")],
            args=dict(dimensions=6),
        ),
        components=["value"],
        source_samples=STREAM_SAMPLES,
        reference_sum=float(STREAM_SAMPLES),
        constant_value=1.0,
    )
    environment = dict(python=str(ctx.python), fixed_sampler=str(inputs / "fixed_sampler.py"))
    spec = dict(case=asdict(FIXED), fixture="uniform-cost", group="selector", slow_worker=False)
    common.write_json(output / "expected-cohort.json", [[BRANCH, REPEAT, FIXED.key]])
    branch = output / BRANCH
    branch.mkdir()
    directory = branch / f"trial-{REPEAT:02d}-{FIXED.key}"
    nodes = ["bench-s", *(f"bench-e-{i:03d}" for i in range(FIXED.workers))]
    options = SimpleNamespace(
        output=branch,
        binary=ctx.binary,
        worker=None,
        port_offset=port_offset,
        card_factory=lambda case, _: consolidated.make_card(
            case, spec, fixture, environment, {}, "auto"
        ),
        scientific_check=consolidated.scientific_check,
        # Trace through the workers' environment, not os.environ: other
        # harnesses may share this process.
        worker_environments={
            name: {"GAMMABOARD_PIPELINE_TRACE_DIR": str(directory / "trace")}
            for name in nodes
        },
    )
    row = suite.run_case(options, FIXED, REPEAT, cpus)
    row.update(branch=BRANCH, fixture=spec["fixture"])
    consolidated.annotate(row, directory, FIXED, fixture)
    common.write_json(directory / "measurement.json", row)
    consolidated.report(output)
    validation = consolidated.validate(output)
    if not validation["complete"]:
        raise ValueError("fixed-stream smoke cohort is incomplete")
    return row, validation
