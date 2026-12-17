"""Capability curves and directly usable configuration summaries."""

import json
from . import common as bench
from .frontier import adequate, load_range, summarize
from .figures import frontier_figure
from .reporting import publish


def load_text(windows):
    load = load_range(windows)
    return None if load is None else f"{load[0]:.0f}–{load[1]:.0f}"


def report(directory):
    manifest = json.loads((directory / "manifest.json").read_text())
    records = bench.load_results(directory)
    summary = summarize(records)
    bench.write_json(directory / "summary.json", summary)
    modes = manifest["suite"]["modes"]
    figures = [frontier_figure([w for w in summary["frontier"] if w], modes, directory)]
    table = []
    selected = []
    for winner in summary["frontier"]:
        if winner is None:
            continue
        p = winner["point"]
        selected.append(winner)
        table.append(
            dict(
                mode=p["mode"],
                delay_us=p["eval_us"],
                evaluators=p["workers"],
                batch_size=p["batch"],
                samples_per_second=winner["rate"],
                min_samples_per_second=winner["rate_min"],
                max_samples_per_second=winner["rate_max"],
                repetitions=winner["trials"],
                batches_per_second=winner["batches_per_second"],
                host_load_1m=load_text(winner["window_load_1m"]),
                **(
                    {}
                    if winner.get("evaluator_hosts_busy") is None
                    else dict(evaluator_host_cpu_busy=f'{winner["evaluator_hosts_busy"]:.0%}')
                ),
            )
        )
        bench.write_json(
            directory / f'selected-{p["mode"]}-{p["eval_us"]:g}us-{p["workers"]}.json',
            dict(point=p, queue=winner["settings"]),
        )
    bench.write_json(directory / "selected.json", selected)
    notes = [
        f'{len(records)} recorded points; {sum(r["valid"] and adequate(r) for r in records)} valid and adequately sampled. Unmeasured or failed configurations remain explicit in the manifest and raw records.',
        "Materialized six-dimensional samples; feedback is f(x)=x[0]. Training measures feedback traffic and ingestion, without optimizer barriers. Compact RNG inference is optional.",
        "Delays are batch sleeps with seeded 10% jitter, without CPU arithmetic. Dotted lines show nominal delay-limited rates; seeded jitter can place finite windows above or below them. The zero-delay curve measures the full pipeline overhead ceiling.",
        f'Lines show medians and bands the full range across {manifest.get("repetitions", 1)} repetition(s); every repetition rotates the point order and every other one reverses it. Each point is a fresh run.',
        "Accepted sample counters and busy time share sampler telemetry endpoints. Warmup drains old generated work; intervals cover at least eight accepted/completed batches and six nominal batch durations. Observations cover two nominal generation cycles; discrepant intervals use complete generation boundaries when available. Accepted/evaluated deltas must agree within the completion-boundary allowance.",
        "Curves reuse selected batch/queue settings; they do not optimize every configuration. The table lists every measured configuration's median.",
        "Host load 1m is the shared host's 1-minute load average at the start and end of every measurement window of that configuration (lowest–highest across repetitions); — marks results recorded before it was kept.",
        f'{manifest["cpu_model"]}. {manifest["scope"]} Configuration and core assignments are included below.',
    ]
    if manifest.get("analysis_note"):
        notes.append(manifest["analysis_note"])
    return publish(directory, "Deployment frontier", table, figures, notes)
