"""Paper-style figures: medians with min–max bands across repetitions.

One style for the process API overhead (protocol), amortization and frontier
figures. Colours come from a palette checked for colour-vision deficiencies;
orange and aqua are close in contrast, so every series also has a marker or
line style and a legend entry.
"""

import functools
import statistics

BLUE, ORANGE, AQUA = "#257de0", "#f47230", "#00b894"
US = r"$\mu$s"


STYLE = {
    "font.family": "serif",
    "font.serif": ["cmr10", "DejaVu Serif"],
    "mathtext.fontset": "cm",
    "axes.formatter.use_mathtext": True,
    "axes.unicode_minus": False,
    "font.size": 8,
    "axes.titlesize": 9,
    "axes.labelsize": 8,
    "legend.fontsize": 7,
    "legend.frameon": True,
    "legend.framealpha": 0.9,
    "xtick.labelsize": 7,
    "ytick.labelsize": 7,
    "axes.grid": True,
    "grid.alpha": 0.2,
    "grid.linewidth": 0.6,
    "lines.linewidth": 1.4,
    "lines.markersize": 4,
    "savefig.dpi": 200,
}


def pyplot():
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    return plt


def styled(function):
    """Apply the paper style to one figure without changing other plots."""

    @functools.wraps(function)
    def wrapper(*args, **kwargs):
        with pyplot().rc_context(STYLE):
            return function(*args, **kwargs)

    return wrapper


def spread(values):
    values = list(values)
    return statistics.median(values), min(values), max(values)


def series(ax, xs, groups, color, label, marker="o", linestyle="-"):
    """Plot medians as a line and the full range across repetitions as a band."""
    points = sorted((x, spread(group)) for x, group in zip(xs, groups) if group)
    if not points:
        return
    x = [p[0] for p in points]
    ax.fill_between(
        x, [p[1][1] for p in points], [p[1][2] for p in points], color=color, alpha=0.15, lw=0
    )
    ax.plot(
        x, [p[1][0] for p in points], color=color, marker=marker, linestyle=linestyle, label=label
    )


def count_label(n):
    return f"{n:,}"


def count_axis(ax, ticks, base=2):
    from matplotlib.ticker import NullFormatter, NullLocator

    ax.set_xscale("log", base=base)
    ax.set_xticks(ticks, labels=[count_label(t) for t in ticks])
    ax.xaxis.set_minor_locator(NullLocator())
    ax.xaxis.set_minor_formatter(NullFormatter())


def log_y(ax):
    """Label decades only; minor ticks stay as unlabelled guides."""
    from matplotlib.ticker import NullFormatter

    ax.set_yscale("log")
    ax.yaxis.set_minor_formatter(NullFormatter())


def save(fig, directory, name):
    for extension in ("png", "pdf"):
        fig.savefig(directory / f"{name}.{extension}", bbox_inches="tight")


def protocol_cycles(rows):
    """Per-repetition overhead per call cycle: sampler generation (+ feedback), evaluator."""
    by_key = {(r["repeat"], r["operation"], r["batch"], r["feedback"]): r for r in rows}
    cycles = []
    for (repeat, operation, batch, feedback), row in by_key.items():
        if operation == "feedback":
            continue
        overhead = row["overhead_us"]
        if operation == "generate" and feedback:
            overhead += by_key[(repeat, "feedback", batch, True)]["overhead_us"]
        cycles.append(
            dict(
                role="sampler" if operation == "generate" else "evaluator",
                repeat=repeat,
                batch=batch,
                feedback=feedback,
                cycle_us=overhead,
                sample_us=overhead / batch,
            )
        )
    return cycles


@styled
def protocol_figure(rows, directory, name="overhead"):
    """Paper Figure 4: process API overhead per cycle and per sample."""
    plt = pyplot()
    cycles = protocol_cycles(rows)
    batches = sorted({c["batch"] for c in cycles})
    ticks = sorted({b for b in batches if b in (16, 256, 4096)} | {batches[-1]}) if batches else []
    fig, axes = plt.subplots(2, 2, figsize=(6.4, 4.6), sharex=True)
    for column, role in enumerate(("sampler", "evaluator")):
        for feedback, color, marker in ((False, BLUE, "o"), (True, ORANGE, "s")):
            group = [c for c in cycles if c["role"] == role and c["feedback"] == feedback]
            for row, key in ((0, "cycle_us"), (1, "sample_us")):
                series(
                    axes[row, column],
                    batches,
                    [[c[key] for c in group if c["batch"] == b] for b in batches],
                    color,
                    "Feedback on" if feedback else "Feedback off",
                    marker,
                )
        axes[0, column].set_title(role.capitalize())
        axes[0, column].legend(loc="upper left")
        for row in range(2):
            log_y(axes[row, column])
            count_axis(axes[row, column], ticks)
        axes[1, column].set_xlabel("Samples per call")
    axes[0, 0].set_ylabel(f"Overhead per cycle ({US})")
    axes[1, 0].set_ylabel(f"Overhead per sample ({US})")
    fig.tight_layout()
    save(fig, directory, name)
    plt.close(fig)
    return f"{name}.png"


@styled
def amortization_figure(fixed, target, directory, name="amortization"):
    """Paper Figure 5: extra steady-state runtime against the matched direct pipeline.

    `fixed` and `target` are amortization result records from the fixed-cost and
    fixed-compute-per-batch sweeps; either may be empty.
    """
    plt = pyplot()
    fig, axes = plt.subplots(1, 2, figsize=(6.4, 2.9))

    def label(workers, mode):
        noun = "evaluator" if workers == 1 else "evaluators"
        return f"{workers} {noun}; {'feedback' if mode == 'training' else 'no feedback'}"

    counts = sorted({r["workers"] for r in fixed + target})
    colors = dict(zip(counts, (BLUE, ORANGE, AQUA)))
    for ax, records, title in (
        (axes[0], fixed, "Fixed evaluation cost"),
        (axes[1], target, "Fixed compute per batch"),
    ):
        for workers, (mode, marker, linestyle) in (
            (w, style)
            for w in counts
            for style in (("materialized", "o", "-"), ("training", "s", "--"))
        ):
            group = [r for r in records if r["workers"] == workers and r["mode"] == mode]
            batches = sorted({r["batch"] for r in group})
            values = [[r["overhead_percent"] for r in group if r["batch"] == b] for b in batches]
            if records is target:
                xs = [
                    statistics.median(1000 * r["evaluator_batch_ms"] / b for r in group if r["batch"] == b)
                    for b in batches
                ]
            else:
                xs = batches
            series(ax, xs, values, colors[workers], label(workers, mode), marker, linestyle)
        ax.axhline(0, color="#64748b", linewidth=0.7)
        ax.set_ylabel("Extra steady-state runtime (%)")
        if records:
            if records is target:
                seconds = records[0].get("target_batch_seconds")
                ax.set_title(f"{title} (target {seconds * 1000:.0f} ms)" if seconds else title)
            else:
                us = statistics.median(r["target_eval_us"] for r in records)
                ax.set_title(f"{title} (target {us:g} {US}/sample)")
        else:
            ax.set_title(title)
            ax.text(0.5, 0.5, "Not measured", ha="center", transform=ax.transAxes)
    from matplotlib.ticker import FuncFormatter, NullFormatter

    if fixed:
        count_axis(axes[0], sorted({r["batch"] for r in fixed}))
        axes[0].set_yscale("symlog", linthresh=10)
        # Symlog autoscaling can clip the outermost band; leave headroom explicitly.
        values = [r["overhead_percent"] for r in fixed]
        axes[0].set_ylim(min(0, min(values)) - 2, max(values) * 2 if max(values) > 0 else 10)
    axes[0].set_xlabel("Samples per batch")
    costs = [1000 * r["evaluator_batch_ms"] / r["batch"] for r in target]
    if costs and max(costs) >= 10 * min(costs):
        axes[1].set_xscale("log")
        axes[1].xaxis.set_major_formatter(FuncFormatter(lambda value, _: f"{value:g}"))
        axes[1].xaxis.set_minor_formatter(NullFormatter())
    axes[1].set_xlabel(f"Measured direct evaluation cost ({US}/sample)")
    handles = [h for ax in axes for h in ax.get_legend_handles_labels()[0]]
    if handles:
        (axes[0] if fixed else axes[1]).legend(loc="best")
    fig.tight_layout()
    save(fig, directory, name)
    plt.close(fig)
    return f"{name}.png"


@styled
def frontier_figure(configurations, modes, directory, name="frontier"):
    """Paper Figure 6: accepted-sample throughput against active evaluator processes."""
    plt = pyplot()
    titles = dict(
        materialized="Without feedback", training="With feedback", rng="Compact RNG inference"
    )
    costs = sorted({c["point"]["eval_us"] for c in configurations})
    colors = dict(zip(costs, (BLUE, ORANGE, AQUA, "#7c5cd6")))
    markers = dict(zip(costs, ("o", "s", "^", "D")))
    workers = sorted({c["point"]["workers"] for c in configurations})
    fig, axes = plt.subplots(1, len(modes), figsize=(3.2 * len(modes), 2.9), sharey=True, squeeze=False)
    for ax, mode in zip(axes[0], modes):
        for cost in costs:
            group = sorted(
                (c for c in configurations if c["point"]["mode"] == mode and c["point"]["eval_us"] == cost),
                key=lambda c: c["point"]["workers"],
            )
            if not group:
                continue
            x = [c["point"]["workers"] for c in group]
            ax.fill_between(
                x,
                [c["rate_min"] / 1e6 for c in group],
                [c["rate_max"] / 1e6 for c in group],
                color=colors[cost],
                alpha=0.15,
                lw=0,
            )
            label = "Zero delay" if cost == 0 else f"{cost:g} {US}/sample"
            ax.plot(x, [c["rate"] / 1e6 for c in group], color=colors[cost], marker=markers[cost], label=label)
            if cost:
                ax.plot(x, [n / cost for n in x], ":", color=colors[cost], linewidth=1)
        ax.set_title(titles[mode])
        log_y(ax)
        if workers:
            count_axis(ax, workers)
        ax.set_xlabel("Active evaluator processes")
        if ax.lines:
            ax.legend(loc="upper left")
        else:
            ax.text(0.5, 0.5, "Not measured", ha="center", transform=ax.transAxes)
    axes[0, 0].set_ylabel("Million accepted samples/s")
    fig.tight_layout()
    save(fig, directory, name)
    plt.close(fig)
    return f"{name}.png"
