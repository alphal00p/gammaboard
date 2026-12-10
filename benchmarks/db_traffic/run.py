"""Worker <-> PostgreSQL traffic: one sampler and N synthetic evaluators reach a
private deployment's PostgreSQL through two byte-counting proxies (one per role),
while GammaBoard's own meter reports what it thinks they sent. See README.md.
"""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import time
import urllib.request

from benchmarks import common
from benchmarks.db_traffic import analyze

HERE = Path(__file__).resolve().parent
PROXIES = ("evaluator", "sampler")


def layout(cpus, evaluators):
    """Service and PostgreSQL, both proxies, the sampler, then the evaluators.
    Evaluators sleep through their synthetic cost, so they share cores
    round-robin when fewer were granted."""
    cpus = list(cpus)
    if len(cpus) < 5:
        raise ValueError("db_traffic needs at least five CPUs")
    rest = cpus[4:]
    return cpus[:2], cpus[2], cpus[3], [rest[i % len(rest)] for i in range(evaluators)]


def worker_arguments(evaluators, ports):
    # The proxies do not speak TLS.
    url = "postgresql://postgres@127.0.0.1:{}/gammaboard_db?sslmode=disable"
    arguments = {"bench-s": ["--database-url", url.format(ports["sampler"])]}
    for index in range(evaluators):
        arguments[f"bench-e-{index:03d}"] = [
            "--database-url",
            url.format(ports["evaluator"]),
        ]
    return arguments


def start_proxies(python, cpu, ports, upstream, output):
    proxies = []
    for name in PROXIES:
        with (output / f"proxy-{name}.log").open("w") as log:
            proxies.append(
                subprocess.Popen(
                    common.pinned_command(
                        [cpu],
                        [
                            str(python),
                            str(HERE / "proxy.py"),
                            str(ports[name]),
                            "127.0.0.1",
                            str(upstream),
                            str(output / f"proxy-{name}.json"),
                        ],
                    ),
                    stdin=subprocess.DEVNULL,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
            )
    # A proxy writes its counters once it listens.
    deadline = time.monotonic() + 30
    try:
        while not all((output / f"proxy-{name}.json").exists() for name in PROXIES):
            if any(proxy.poll() is not None for proxy in proxies):
                raise RuntimeError("a proxy exited; inspect proxy-*.log")
            if time.monotonic() > deadline:
                raise TimeoutError("proxies did not start listening")
            time.sleep(0.1)
    except BaseException:
        stop_proxies(proxies)  # the caller never receives the list
        raise
    return proxies


def stop_proxies(proxies):
    for proxy in proxies:
        if proxy.poll() is None:
            proxy.terminate()
    deadline = time.monotonic() + 10
    for proxy in proxies:
        try:
            proxy.wait(timeout=max(0.01, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            proxy.kill()
            proxy.wait(timeout=5)


def performance(endpoint, run):
    url = f"{endpoint}/api/runs/{run}/performance"
    with urllib.request.urlopen(url, timeout=60) as response:
        return json.loads(response.read())


def wait_for_meter(endpoint, run, seconds):
    """Both roles must have reported before the window opens."""
    deadline = time.monotonic() + seconds
    while True:
        try:
            if set(analyze.ROLES.values()) <= set(
                analyze.meter_totals(performance(endpoint, run))
            ):
                return
        except ValueError:
            pass
        if time.monotonic() > deadline:
            raise TimeoutError("the traffic meter never showed both roles")
        time.sleep(1)


def snapshot(output, endpoint, run, tag):
    """Proxy counters, the meter (performance API) and the time."""
    for name in PROXIES:
        shutil.copy(output / f"proxy-{name}.json", output / f"proxy-{name}.{tag}.json")
    (output / f"meter.{tag}.json").write_text(json.dumps(performance(endpoint, run)))
    (output / f"time.{tag}").write_text(f"{time.time()}\n")


def measure(binary, python, output, evaluators, warmup, seconds, cpus, offset, top=8):
    """One synthetic run behind the proxies; returns analyze's summary."""
    infrastructure, proxy_cpu, sampler_cpu, evaluator_cpus = layout(cpus, evaluators)
    # Proxies take the next two PostgreSQL ports of this harness's offset range.
    database = 5400 + offset
    ports = dict(evaluator=database + 1, sampler=database + 2)
    output.mkdir(parents=True, exist_ok=True)
    proxies = []
    try:
        with common.Session(
            binary,
            output,
            budget=warmup + seconds + 900,
            offset=offset,
            infrastructure_cpus=infrastructure,
            worker_arguments=worker_arguments(evaluators, ports),
        ) as session:
            proxies = start_proxies(python, proxy_cpu, ports, database, output)
            session.start_pinned_workers(evaluator_cpus, sampler_cpu)
            run = session.cli("run", "create", HERE / "run.toml")["run_id"]
            session.cli("run", "start", run, "--max-evaluators", evaluators)
            common.write_json(
                output / "meta.json",
                dict(
                    evaluators=evaluators,
                    warmup_seconds=warmup,
                    measure_seconds=seconds,
                    run_id=run,
                ),
            )
            print(f"db_traffic: run {run} started; warming up {warmup} s", flush=True)
            time.sleep(warmup)
            wait_for_meter(session.endpoint, run, 120)
            snapshot(output, session.endpoint, run, "t0")
            time.sleep(seconds)
            snapshot(output, session.endpoint, run, "t1")
    finally:
        # Workers stop inside the session and still need the proxies to drain.
        stop_proxies(proxies)
    return analyze.analyze(output, top)


def number(value):
    return f"{value:,.0f}" if value >= 10 else f"{value:.1f}"


def percent(value):
    return "—" if value is None else f"{value:.0%}"


def statement(s, direction):
    """A statement's rate in one direction, labelled by its SQL head."""
    sql = s["sql"]
    if len(sql) > 48:
        cut = max(sql.rfind(c, 0, 48) for c in " ,(")
        sql = sql[: cut if cut > 0 else 48].rstrip(" ,(") + "…"
    way = "up" if direction == "c2s" else "down"
    return f"`{sql}` {number(s[direction] / analyze.KIB)} KiB/s {way}"


def largest(row):
    up = max(row["top_statements"], key=lambda s: s["c2s"], default=None)
    down = max(row["top_statements"], key=lambda s: s["s2c"], default=None)
    items = [statement(s, d) for s, d in [(up, "c2s"), (down, "s2c")] if s]
    if row["role"] == "evaluator" and row["report_bytes_sent"] is not None:
        items.append(
            f"a performance report sends {row['report_bytes_sent'] / 1000:.1f} kB "
            f"and gets {row['report_bytes_received']:.0f} B back"
        )
    return "; ".join(items)


def markdown(summary):
    evaluator, sampler = summary["roles"]
    n = evaluator["workers"]
    up, down = evaluator["wire_up_kib_s_per_worker"], evaluator["wire_down_kib_s_per_worker"]
    totals = f" ({number(up * n)} / {number(down * n)} for all {n})" if n > 1 else ""
    return "\n".join(
        [
            f"{n} synthetic evaluator{'s' if n != 1 else ''} and 1 sampler at "
            f"~{evaluator['samples_per_second']:.0f} samples/s; "
            f"{summary['measure_seconds']:.0f} s measured after a "
            f"{summary['warmup_seconds']:.0f} s warmup. Statement rates are role totals.",
            "",
            "| Role | Wire up / down (KiB/s) | Meter coverage up / down | Largest items |",
            "| --- | --- | --- | --- |",
            f"| Evaluator, per worker | {number(up)} / {number(down)}{totals} | "
            f"{percent(evaluator['coverage_up'])} / {percent(evaluator['coverage_down'])} | "
            f"{largest(evaluator)} |",
            f"| Sampler | {number(sampler['wire_up_kib_s_per_worker'])} / "
            f"{number(sampler['wire_down_kib_s_per_worker'])} | "
            f"{percent(sampler['coverage_up'])} / {percent(sampler['coverage_down'])} | "
            f"{largest(sampler)} |",
            "",
        ]
    )


def run(ctx):
    """Smoke: one evaluator, 15 s warmup and 15 s window. Baseline: 16
    evaluators, 120 s warmup and 120 s window."""
    evaluators, warmup, seconds = (1, 15, 15) if ctx.smoke else (16, 120, 120)
    summary = measure(
        ctx.binary,
        ctx.python,
        ctx.output,
        evaluators,
        warmup,
        seconds,
        ctx.cpus,
        ctx.port_offset,
    )
    roles = {}
    for row in summary["roles"]:
        roles[row["role"]] = {k: v for k, v in row.items() if k != "top_statements"}
        roles[row["role"]]["wire_up_kib_s_total"] = (
            row["wire_up_kib_s_per_worker"] * row["workers"]
        )
        roles[row["role"]]["wire_down_kib_s_total"] = (
            row["wire_down_kib_s_per_worker"] * row["workers"]
        )
    return dict(
        summary=dict(
            evaluators=evaluators,
            warmup_seconds=warmup,
            measure_seconds=seconds,
            roles=roles,
        ),
        markdown=markdown(summary),
        files=["summary.json", "summary.txt", "meta.json", "cleanup.json"],
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory")
    parser.add_argument("--evaluators", type=int, default=16)
    parser.add_argument("--warmup", type=float, default=120, help="seconds")
    parser.add_argument("--measure", type=float, default=120, help="seconds")
    parser.add_argument(
        "--binary",
        type=Path,
        default=common.ROOT / "target/release/gammaboard",
        help="gammaboard; gb next to it",
    )
    parser.add_argument(
        "--python", type=Path, default=Path(sys.executable), help="runs the proxies"
    )
    parser.add_argument(
        "--cpus",
        type=int,
        nargs="+",
        default=common.physical_cpus()[:20],
        help="service/PostgreSQL, proxies, sampler, then evaluators (at least five)",
    )
    parser.add_argument(
        "--port-offset",
        type=int,
        default=180,
        help="API 4000+, PostgreSQL 5400+; proxies on the next two PostgreSQL ports",
    )
    args = parser.parse_args()
    if args.output.exists():
        raise SystemExit(f"{args.output} exists; measure into a new directory")
    measure(
        args.binary.resolve(),
        args.python,
        args.output.resolve(),
        args.evaluators,
        args.warmup,
        args.measure,
        args.cpus,
        args.port_offset,
    )
    print((args.output / "summary.txt").read_text(), end="")


if __name__ == "__main__":
    main()
