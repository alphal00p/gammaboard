"""One entry for every kept harness: `smoke` (minimal sizes) and `baseline` (full).

Each harness module exposes `run(ctx: Context) -> dict`. It writes only below
`ctx.output`, starts and stops its own private deployments, raises on failure,
and returns a JSON-serialisable result:

    {"summary": {...}, "markdown": "...", "files": [...], "flags": [...]}

`markdown` is a short section for docs/baseline.md (may be empty in smoke
mode), `files` are notable outputs relative to `ctx.output`, and `flags` lists
measurements that completed but need a look (optional).

The runner snapshots the binaries, harness sources and migrations once, runs
the harnesses one after another on one CPU set, and keeps going after a
failure so a single run reports everything. `summary.md` and `report.html` in
the output directory collect the results.
"""

from dataclasses import dataclass
from datetime import datetime, timezone
import html
import importlib
import os
from pathlib import Path
import shutil
import subprocess
import time
import traceback

from . import common as bench
from .reporting import write_html


@dataclass(frozen=True)
class Context:
    output: Path  # created and empty; this harness writes only here
    binary: Path  # snapshot of the gammaboard service executable; gb sits next to it
    examples: Path  # directory holding snapshots of the Cargo example executables
    python: Path  # interpreter with numpy, matplotlib, psycopg and gammaboard_process
    cpus: tuple  # physical CPUs this harness may use, least loaded first (smoke may repeat CPUs)
    port_offset: int  # this harness may use Session offsets port_offset .. port_offset+49
    smoke: bool  # minimal sizes: exercise the full lifecycle, not performance
    gammaloop_state: Path | None = None  # gg -> HHH state from prepare_gammaloop

    def example(self, name):
        path = self.examples / name
        if not path.is_file():
            raise FileNotFoundError(f"missing example executable {name}; build it first")
        return path


@dataclass(frozen=True)
class Harness:
    name: str
    module: str  # relative to the benchmarks package; exposes run(ctx)
    cpus: int  # physical cores the baseline needs; smoke needs at most SMOKE_CPUS
    examples: tuple = ()
    gammaloop: bool = False  # needs ctx.gammaloop_state
    baseline: bool = True  # the synthetic suite and hepkit are smoke-tested only


# Quick harnesses first, so a broken one shows up early in a long baseline.
HARNESSES = (
    Harness("protocol", "protocol", 2),
    Harness("io", "io", 32),
    Harness("db_traffic", "db_traffic.run", 20),
    Harness("gammaloop_ab", "gammaloop_ab", 4, examples=("gammaloop_process",), gammaloop=True),
    Harness(
        "gammaloop_transport",
        "gammaloop_transport.run",
        1,
        examples=("gammaloop_process", "gammaloop_transport"),
        gammaloop=True,
    ),
    Harness(
        "campaign",
        "campaign_scaling",
        8,
        examples=("campaign_fixture", "campaign_tick", "campaign_publish"),
    ),
    Harness("amortization", "amortization", 25),
    Harness("frontier", "frontier", 24),
    Harness("synthetic", "synthetic.smoke", 4, examples=("synthetic_evaluator",), baseline=False),
    Harness(
        "hepkit", "hepkit.smoke", 4, examples=("gammaloop_process",), gammaloop=True, baseline=False
    ),
)
PORT_STRIDE = 50
SMOKE_CPUS = 4
# Smoke layouts may share CPUs (see common.physical_cpus); enough for every harness.
SMOKE_CPU_SLOTS = 16


def helper(examples, binary, name):
    """A helper executable: a Cargo example, or a binary beside the service
    (the GammaLoop worker is its own crate's binary)."""
    path = examples / name
    return path if path.is_file() else binary.with_name(name)


def snapshot(root, binary, examples, names):
    """Copy everything a harness executes, so rebuilds cannot change a running suite."""
    inputs = root / "inputs"
    (inputs / "examples").mkdir(parents=True)
    shutil.copy2(binary, inputs / "gammaboard")
    shutil.copy2(binary.with_name("gb"), inputs / "gb")
    for name in sorted(set(names)):
        shutil.copy2(helper(examples, binary, name), inputs / "examples" / name)
    shutil.copytree(
        bench.ROOT / "benchmarks", inputs / "benchmarks", ignore=shutil.ignore_patterns("__pycache__")
    )
    migrations = Path(os.environ.get("GAMMABOARD_MIGRATIONS_DIR", bench.ROOT / "migrations"))
    shutil.copytree(migrations, inputs / "migrations")
    return inputs


def source_revision():
    def git(*args):
        result = subprocess.run(
            ["git", *args], cwd=bench.ROOT, capture_output=True, text=True, check=False
        )
        return result.stdout.strip() if result.returncode == 0 else None

    status = git("status", "--porcelain", "--untracked-files=no")
    return dict(
        commit=git("rev-parse", "HEAD"), modified=bool(status) if status is not None else None
    )


def selected(mode, only, gammaloop_state):
    harnesses = [h for h in HARNESSES if mode == "smoke" or h.baseline]
    if only:
        unknown = set(only) - {h.name for h in harnesses}
        if unknown:
            raise ValueError(f"unknown {mode} harnesses: {', '.join(sorted(unknown))}")
        harnesses = [h for h in harnesses if h.name in only]
    skipped = [h for h in harnesses if h.gammaloop and gammaloop_state is None]
    return [h for h in harnesses if h not in skipped], skipped


def cpu_ranges(cpus):
    ranges, start, end = [], None, None
    for cpu in sorted(cpus):
        if start is not None and cpu == end + 1:
            end = cpu
            continue
        if start is not None:
            ranges.append(str(start) if start == end else f"{start}-{end}")
        start = end = cpu
    if start is not None:
        ranges.append(str(start) if start == end else f"{start}-{end}")
    return ",".join(ranges)


def summary_markdown(manifest, results):
    source = manifest["source"]
    lines = [
        f"# GammaBoard benchmark {manifest['mode']}",
        "",
        f"- Status: {manifest['status']} ({manifest['elapsed_seconds'] / 60:.1f} min)",
        f"- Source: {source['commit'] or 'unknown'}"
        + (" with local modifications" if source["modified"] else ""),
        f"- Host: {manifest['cpu_model']}; {len(manifest['cpus'])} physical cores "
        f"(CPUs {manifest['cpu_ranges']}); load average {manifest['load_average'][0]:.0f} at start",
        "",
    ]
    for name, result in results.items():
        elapsed = result.get("elapsed_seconds")
        lines += [
            f"## {name}",
            "",
            f"Status: {result['status']}" + (f" ({elapsed / 60:.1f} min)" if elapsed else ""),
        ]
        lines += [f"- flag: {flag}" for flag in result.get("flags", [])]
        if result.get("error"):
            lines.append(f"- error: {result['error']}")
        if result.get("markdown"):
            lines += ["", result["markdown"].strip()]
        lines.append("")
    return "\n".join(lines)


def index(root, manifest, results):
    rows = []
    for name, result in results.items():
        label = html.escape(name)
        link = (
            f'<a href="{label}/report.html">{label}</a>'
            if (root / name / "report.html").exists()
            else label
        )
        rows.append(f"<p>{link} · {html.escape(result['status'])}</p>")
    title = f"GammaBoard benchmark {manifest['mode']}"
    write_html(
        root / "report.html",
        title,
        f"<h1>{html.escape(title)}</h1>"
        f'<p class="status">{html.escape(manifest["status"])} · '
        f'{manifest["elapsed_seconds"] / 60:.1f} minutes · <a href="summary.md">summary.md</a></p>'
        + "".join(rows),
    )


def execute(
    mode,
    output,
    binary,
    examples,
    python,
    cpu_limit=None,
    port_offset=150,
    gammaloop_state=None,
    only=(),
):
    """Run the smoke or baseline suite; True when every selected harness completed."""
    smoke = mode == "smoke"
    harnesses, skipped = selected(mode, only, gammaloop_state)
    if not 1 <= port_offset <= 57000 - PORT_STRIDE * len(HARNESSES):
        raise ValueError("invalid port offset")
    if smoke:
        os.environ["GAMMABOARD_BENCH_CPU_SLOTS"] = str(SMOKE_CPU_SLOTS)
    else:
        os.environ.pop("GAMMABOARD_BENCH_CPU_SLOTS", None)
    physical = bench.physical_cpus()
    cpus = tuple(bench.idle_cpus(physical, min(cpu_limit or len(physical), len(physical))))
    needed = SMOKE_CPUS if smoke else max((h.cpus for h in harnesses), default=1)
    if len(cpus) < needed:
        raise ValueError(f"{mode} needs {needed} physical cores; {len(cpus)} available")
    missing = [
        name
        for name in sorted({e for h in harnesses for e in h.examples})
        if not helper(examples, binary, name).is_file()
    ]
    if missing:
        raise ValueError(f"missing example executables in {examples}: {', '.join(missing)}")
    # Import every harness now, alongside the source snapshot below, so later
    # edits to the tree cannot change a harness that has not started yet.
    modules = {
        h.name: importlib.import_module(f".{h.module}", __package__) for h in harnesses
    }
    root = bench.fresh_directory(output)
    started = time.monotonic()
    manifest = dict(
        experiment="suite",
        mode=mode,
        status="running",
        elapsed_seconds=0,
        harnesses=[h.name for h in harnesses],
        skipped=[h.name for h in skipped],
        cpus=sorted(set(cpus)),
        cpu_ranges=cpu_ranges(set(cpus)),
        load_average=os.getloadavg(),
        gammaloop_state=str(gammaloop_state) if gammaloop_state else None,
        source=source_revision(),
        **bench.machine_metadata(),
    )
    bench.write_json(root / "manifest.json", manifest)
    inputs = snapshot(root, binary, examples, [e for h in harnesses for e in h.examples])
    manifest.update(
        binary_sha256=bench.file_hash(inputs / "gammaboard"),
        gb_sha256=bench.file_hash(inputs / "gb"),
    )
    results = {h.name: dict(status="skipped: no GammaLoop state") for h in skipped}
    affinity = os.sched_getaffinity(0)
    environment = dict(os.environ)
    ok = False

    def save():
        manifest["elapsed_seconds"] = time.monotonic() - started
        bench.write_json(root / "manifest.json", manifest)
        bench.write_json(root / "summary.json", results)
        (root / "summary.md").write_text(summary_markdown(manifest, results))
        index(root, manifest, results)

    try:
        for position, harness in enumerate(HARNESSES):
            if harness not in harnesses:
                continue
            # Least-loaded first at harness start: some harnesses take a prefix.
            ordered = tuple(bench.by_load(cpus, bench.core_loads(set(cpus))))
            ctx = Context(
                output=root / harness.name,
                binary=inputs / "gammaboard",
                examples=inputs / "examples",
                python=python,
                cpus=ordered,
                port_offset=port_offset + PORT_STRIDE * position,
                smoke=smoke,
                gammaloop_state=gammaloop_state,
            )
            ctx.output.mkdir()
            print(f"[{datetime.now(timezone.utc):%H:%M:%S}] {harness.name}: starting", flush=True)
            result = results[harness.name] = dict(status="running")
            save()
            began = time.monotonic()
            os.sched_setaffinity(0, set(cpus))
            os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(inputs / "migrations")
            try:
                outcome = modules[harness.name].run(ctx)
                result.update(outcome)
                result["status"] = "flagged" if outcome.get("flags") else "completed"
            except Exception as error:
                result.update(status="failed", error=str(error) or type(error).__name__)
                (ctx.output / "failure.txt").write_text(traceback.format_exc())
            finally:
                # Harnesses may narrow affinity or export variables; undo both.
                os.sched_setaffinity(0, affinity)
                os.environ.clear()
                os.environ.update(environment)
                result["elapsed_seconds"] = time.monotonic() - began
                save()
            print(
                f"[{datetime.now(timezone.utc):%H:%M:%S}] {harness.name}: {result['status']}"
                + (f" ({result['error']})" if result.get("error") else ""),
                flush=True,
            )
        ok = all(results[h.name]["status"] == "completed" for h in harnesses)
        manifest["status"] = "completed" if ok else "completed_with_failures"
    except BaseException:
        manifest["status"] = "interrupted"
        raise
    finally:
        manifest["load_average_end"] = os.getloadavg()
        save()
    print(f"Summary: {root / 'summary.md'}", flush=True)
    return ok
