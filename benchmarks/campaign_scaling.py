"""Private campaign fixtures and controller/dashboard read measurements.

`seed` fills a fresh, migrated loopback `dashboard_bench_*` database with
campaigns of TOTAL children, ACTIVE of them still running. Run, task and lease
rows are written directly; scientific results, finished stages and worker
performance reports go through GammaBoard's own store paths (the
`campaign_publish` example), so the tables look like a live deployment's.
The scientific data come from the native unit evaluator (`campaign_fixture`).
No evaluator or sampler processes run. `measure` times the controller tick and
the dashboard reads; `compare` sets two measured builds side by side.

Fixture writes need psycopg[binary]; `compare` uses only the standard library.
"""

import argparse
import copy
import csv
import datetime as dt
import json
import math
import os
import signal
import socket
import statistics
from pathlib import Path
import subprocess
import time
import urllib.request
from urllib.parse import urlparse

CASES = [(10, 2), (100, 2), (1000, 2), (100, 8), (1000, 8)]
ROLES = ("evaluator", "sampler_aggregator")
# Seconds of each evaluator counter per second of busy time.
COSTS = dict(
    evaluate_seconds=0.7,
    materialize_seconds=0.05,
    fetch_wait_seconds=0.01,
    submit_seconds=0.01,
    submit_wait_seconds=0.01,
)


def private(url):
    p = urlparse(url)
    if p.hostname not in ("localhost", "127.0.0.1") or not p.path.startswith(
        "/dashboard_bench_"
    ):
        raise ValueError("use a private loopback dashboard_bench_* database")


def stamp(t):
    return t.isoformat(timespec="milliseconds")


def worker_name(run, role):
    return f"bench-{run}-{role}"


def traffic(evaluator, samples, sequence):
    """Database payload counters (sent, received, reads, writes) per category,
    roughly what one synthetic worker moves: inputs, results, definitions,
    publications, telemetry (~3 kB per report, ~120 B reply)."""
    io = dict(sent=0, received=100 * samples, reads=samples // 16, writes=0)
    results = dict(sent=150 * samples, received=0, reads=0, writes=samples // 16)
    if not evaluator:
        io = dict(sent=100 * samples, received=0, reads=0, writes=samples // 16)
        results = dict(sent=0, received=150 * samples, reads=samples // 16, writes=0)
    empty = dict(sent=0, received=0, reads=0, writes=0)
    publications = dict(empty, sent=2000 * sequence, writes=sequence)
    telemetry = dict(sent=3000 * sequence, received=120 * sequence, writes=sequence)
    return [io, results, empty, empty if evaluator else publications, telemetry]


def report(proto, role, run, task, sequence, started, seconds, samples):
    """Report `sequence` of one worker stream, `seconds` after it started."""
    evaluator = role == "evaluator"
    name = worker_name(run, role)
    m = copy.deepcopy(proto["evaluator_metrics" if evaluator else "sampler_metrics"])
    m.update(
        epoch=name,
        node_uuid=name,
        task_id=str(task),
        task_generation=0,
        report_sequence=sequence,
        epoch_started_at=stamp(started),
        progress_baseline=0,
        busy=dict(
            elapsed_seconds=seconds,
            compute_seconds=seconds * (0.75 if evaluator else 0.2),
            io_seconds=seconds * 0.05,
        ),
        database_traffic=dict(
            epoch=name,
            started_at=stamp(started),
            categories=traffic(evaluator, samples, sequence),
        ),
    )
    m["samples_evaluated" if evaluator else "completed_samples_total"] = samples
    if evaluator:
        m["cumulative"] = {k: seconds * f for k, f in COSTS.items()}
    return dict(
        kind="report",
        role=role,
        run=run,
        worker=name,
        metrics=m,
        rss=None,
        at=stamp(started + dt.timedelta(seconds=seconds)),
    )


def child_records(proto, run, task, live, end):
    """Everything a finished (or still running) child published: its result,
    a stage snapshot once finished, and two reports per worker spanning 400 s.
    Finished children stopped an hour before `end`."""
    data = proto["outputs"][0]
    finish = end - dt.timedelta(seconds=0 if live else 3600)
    started = finish - dt.timedelta(seconds=400)
    records = [
        dict(kind="result", run=run, task=task, state=data["raw"], uptime_ms=400000)
    ]
    for role in ROLES:
        for sequence, seconds in [(1, 2), (2, 400)]:
            samples = data["samples"] * seconds // 400
            records.append(
                report(proto, role, run, task, sequence, started, seconds, samples)
            )
    if not live:
        records.append(
            dict(
                kind="stage",
                run=run,
                task=task,
                state=data["raw"],
                evaluator=proto["evaluator"],
            )
        )
    return records


def write_records(publisher, database, records, path):
    with path.open("w") as out:
        for record in records:
            out.write(json.dumps(record) + "\n")
    with path.open() as stdin:
        result = subprocess.run(
            [str(Path(publisher).resolve()), database],
            stdin=stdin,
            capture_output=True,
            text=True,
        )
    if result.returncode:
        raise RuntimeError(result.stderr[-3000:])
    return json.loads(result.stdout)


def seed(args):
    import psycopg
    from psycopg.types.json import Jsonb

    private(args.database)
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=True)
    proto = json.loads(args.prototype.read_text())
    end = (
        dt.datetime.fromisoformat(args.recorded_end)
        if args.recorded_end
        else dt.datetime.now(dt.timezone.utc)
    )
    cases, records, finished = [], [], []
    data = proto["outputs"][0]
    with psycopg.connect(args.database) as conn:
        if conn.execute("SELECT count(*) FROM runs").fetchone()[0]:
            raise ValueError("seed database must be empty")
        for total, active in args.cases:
            label = f"{total}-{active}"
            definitions = [
                dict(
                    name=f"c{i:06}",
                    coefficient=-0.5 if i % 3 == 0 else 1.0,
                    run=f'name="c{i:06}"',
                )
                for i in range(total)
            ]
            params = dict(evaluator=proto["evaluator"], run_kind="integration_campaign")
            parent = conn.execute(
                "INSERT INTO runs(name,point_spec,integration_params) VALUES(%s,%s,%s) RETURNING id",
                ("campaign-" + label, Jsonb(proto["domain"]), Jsonb(params)),
            ).fetchone()[0]
            task = dict(
                kind="integration_campaign",
                children=definitions,
                stop_condition=dict(max_total_samples=10**12),
                allocation=dict(max_active_runs=max(active, 1)),
            )
            parent_task = conn.execute(
                "INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state,started_at) VALUES(%s,'campaign',0,%s,'','active',now()) RETURNING id",
                (parent, Jsonb(task)),
            ).fetchone()[0]
            children = []
            for i, definition in enumerate(definitions):
                live = i < active
                run = conn.execute(
                    "INSERT INTO runs(name,point_spec,integration_params,parent_run_id,parent_task_id,spawn_kind,spawn_label,nr_produced_samples,nr_completed_samples) VALUES(%s,%s,%s,%s,%s,'integration_campaign',%s,%s,%s) RETURNING id",
                    (
                        f"child-{label}-{i}",
                        Jsonb(proto["domain"]),
                        Jsonb(dict(evaluator=proto["evaluator"])),
                        parent,
                        parent_task,
                        definition["name"],
                        data["samples"],
                        data["samples"],
                    ),
                ).fetchone()[0]
                # Every child starts out running; finished ones complete below,
                # after their reports, as a live campaign would see them.
                child_task = conn.execute(
                    "INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state,nr_produced_samples,nr_completed_samples,started_at) VALUES(%s,'infer',0,%s,'','active',%s,%s,now()) RETURNING id",
                    (run, Jsonb(proto["task"]), data["samples"], data["samples"]),
                ).fetchone()[0]
                workers = [worker_name(run, role) for role in ROLES]
                for name, role in zip(workers, ROLES):
                    conn.execute(
                        "INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role,capabilities) VALUES(%s,%s,now()+interval '1 day',%s,%s,'{}')",
                        (name, name, run, role),
                    )
                conn.execute(
                    "INSERT INTO task_worker_cpu_time VALUES(%s,%s,100)",
                    (child_task, workers[0]),
                )
                records += child_records(proto, run, child_task, live, end)
                if not live:
                    finished.append((child_task, end - dt.timedelta(seconds=3600)))
                children.append(
                    dict(
                        run=run,
                        task=child_task,
                        live=live,
                        workers=workers,
                        label=definition["name"],
                    )
                )
            cases.append(
                dict(
                    total=total,
                    active=active,
                    run=parent,
                    task=parent_task,
                    children=children,
                )
            )
    published = write_records(
        args.publisher, args.database, records, root / "seed-records.jsonl"
    )
    with psycopg.connect(args.database) as conn:
        # Finished children fold into the campaign's performance series here,
        # and their workers leave the live node catalog.
        for task, at in finished:
            conn.execute(
                "UPDATE run_tasks SET state='completed',completed_at=%s WHERE id=%s",
                (at, task),
            )
        conn.execute(
            "DELETE FROM nodes n USING run_tasks t WHERE n.name LIKE 'bench-%%' AND t.run_id=n.active_run_id AND t.state='completed'"
        )
    manifest = dict(cases=cases, recorded_end=end.isoformat(), prototype=proto)
    (root / "fixture.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(
        json.dumps(
            dict(
                cases=len(cases),
                children=sum(c["total"] for c in cases),
                written=published,
            )
        )
    )


def publish(database, fixture, index, publisher, path):
    """A new result for every live child, and one more 4-second report per
    fixture worker."""
    import psycopg

    private(database)
    proto = fixture["prototype"]
    data = proto["outputs"][index]
    records = []
    with psycopg.connect(database) as conn:
        for case in fixture["cases"]:
            for child in case["children"]:
                if not child["live"]:
                    continue
                run, task = child["run"], child["task"]
                conn.execute(
                    "UPDATE runs SET nr_completed_samples=%s,nr_produced_samples=%s WHERE id=%s",
                    (data["samples"], data["samples"], run),
                )
                conn.execute(
                    "UPDATE run_tasks SET nr_completed_samples=%s,nr_produced_samples=%s WHERE id=%s",
                    (data["samples"], data["samples"], task),
                )
                records.append(
                    dict(
                        kind="result",
                        run=run,
                        task=task,
                        state=data["raw"],
                        uptime_ms=400000 + 4000 * index,
                    )
                )
                for role in ROLES:
                    latest = conn.execute(
                        f"SELECT metrics FROM {role}_performance_latest WHERE run_id=%s AND worker_id=%s",
                        (run, worker_name(run, role)),
                    ).fetchone()
                    if latest is None:  # a run without fixture workers
                        continue
                    metrics = latest[0]
                    started = dt.datetime.fromisoformat(metrics["epoch_started_at"])
                    seconds = metrics["busy"]["elapsed_seconds"] + 4
                    records.append(
                        report(
                            proto,
                            role,
                            run,
                            task,
                            metrics["report_sequence"] + 1,
                            started,
                            seconds,
                            data["samples"],
                        )
                    )
    return write_records(publisher, database, records, path)


def request(url, body=None, *, timeout=180):
    start = time.perf_counter()
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode() if body else None,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as response:
        raw = response.read()
    elapsed = time.perf_counter() - start
    return elapsed, len(raw), json.loads(raw)


def measure(args):
    private(args.database)
    fixture = json.loads((args.fixture / "fixture.json").read_text())
    if not 1 <= args.repeats < len(fixture["prototype"]["outputs"]):
        raise ValueError(
            "repeats must have a distinct scientific publication in the fixture"
        )
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=True)
    records = root / "requests.jsonl"
    if records.exists():
        raise ValueError("measurement output must be new")

    def keep(row, value=None):
        with records.open("a") as out:
            out.write(json.dumps(row) + "\n")
        print(json.dumps(row), flush=True)
        if value is not None:
            (
                root
                / f"{row['phase']}-{row['total']}-{row['active']}-{row['resource']}.json"
            ).write_text(json.dumps(value))

    for phase in ["cold", "warm", "changed"]:
        repetitions = 1 if phase == "cold" else args.repeats
        for repeat in range(repetitions):
            if phase == "changed":
                start = time.perf_counter()
                written = publish(
                    args.database,
                    fixture,
                    repeat + 1,
                    args.publisher,
                    root / f"publication-{repeat}.jsonl",
                )
                (root / f"publication-{repeat}.json").write_text(
                    json.dumps(
                        dict(
                            total_seconds=time.perf_counter() - start, written=written
                        ),
                        indent=2,
                    )
                )
            for case in fixture["cases"]:
                common = dict(
                    arm=args.arm,
                    phase=phase,
                    total=case["total"],
                    active=case["active"],
                    repeat=repeat,
                )
                start = time.perf_counter()
                tick = subprocess.run(
                    [
                        str(args.controller.resolve()),
                        args.database,
                        str(case["run"]),
                        str(case["task"]),
                    ],
                    capture_output=True,
                    text=True,
                )
                if tick.returncode:
                    raise RuntimeError(tick.stderr[-3000:])
                value = json.loads(tick.stdout)
                keep(
                    dict(
                        common,
                        resource="controller",
                        seconds=value["seconds"],
                        process_seconds=time.perf_counter() - start,
                    ),
                    value["results"],
                )
                base = f"/api/runs/{case['run']}/tasks/{case['task']}"
                endpoints = [
                    (
                        "overview_" + str(window or "all"),
                        base
                        + "/campaign?section=overview"
                        + (f"&window_seconds={window}" if window else ""),
                        None,
                    )
                    for window in [30, 300, None]
                ]
                endpoints += [
                    ("diagnostics", base + "/campaign?section=diagnostics", None),
                    (
                        "result_and_child_table",
                        base + "/output",
                        dict(section="result", phase="current", limit=256),
                    ),
                    (
                        "observables",
                        base + "/output",
                        dict(section="observables", phase="current", limit=256),
                    ),
                    ("child_catalog", base + "/campaign?section=settings", None),
                ]
                for resource, path, body in endpoints:
                    seconds, size, value = request(args.url + path, body)
                    keep(
                        dict(
                            common,
                            resource=resource,
                            seconds=seconds,
                            bytes=size,
                            refreshed_children=value.get("resource", {}).get(
                                "refreshed_children"
                            ),
                        ),
                        value,
                    )
    (root / "complete.json").write_text(
        json.dumps(
            dict(
                cases=[(c["total"], c["active"]) for c in fixture["cases"]],
                repeats=args.repeats,
                requests=len(records.read_text().splitlines()),
            ),
            indent=2,
        )
        + "\n"
    )


def compare(args):
    root = args.root.resolve()
    (root / "equivalence.json").unlink(missing_ok=True)
    resources = [
        "controller",
        "overview_30",
        "overview_300",
        "overview_all",
        "diagnostics",
        "result_and_child_table",
        "observables",
        "child_catalog",
    ]
    records = {
        arm: [
            json.loads(line)
            for line in (root / arm / "http/requests.jsonl").read_text().splitlines()
        ]
        for arm in ["baseline", "current"]
    }
    cases = list(dict.fromkeys((r["total"], r["active"]) for r in records["baseline"]))
    if set(cases) != {(r["total"], r["active"]) for r in records["current"]}:
        raise ValueError("baseline and current case sets differ")
    timings = []
    for phase in ["cold", "warm", "changed"]:
        for total, active in cases:
            for resource in resources:
                row = dict(phase=phase, total=total, active=active, resource=resource)
                for arm in records:
                    values = [
                        r
                        for r in records[arm]
                        if (r["phase"], r["total"], r["active"], r["resource"])
                        == (phase, total, active, resource)
                    ]
                    expected = (
                        1
                        if phase == "cold"
                        else len(
                            {
                                r["repeat"]
                                for r in records["baseline"]
                                if r["phase"] == phase
                            }
                        )
                    )
                    assert len(values) == expected and {
                        r["repeat"] for r in values
                    } == set(range(expected)), (
                        arm,
                        row,
                        "missing or duplicate repetitions",
                    )
                    row[arm + "_ms"] = (
                        statistics.median(r["seconds"] for r in values) * 1000
                    )
                    row[arm + "_bytes"] = statistics.median(
                        r.get("bytes", 0) for r in values
                    )
                    row[arm + "_range_ms"] = [
                        min(r["seconds"] for r in values) * 1000,
                        max(r["seconds"] for r in values) * 1000,
                    ]
                    if arm == "current":
                        row["refreshed_children"] = [
                            r["refreshed_children"]
                            for r in values
                            if "refreshed_children" in r
                        ]
                        if resource == "diagnostics":
                            expected = (
                                total
                                if phase == "cold"
                                else active if phase == "changed" else 0
                            )
                            assert row["refreshed_children"] == [expected] * len(
                                values
                            ), (row, expected)
                row["speedup"] = row["baseline_ms"] / row["current_ms"]
                timings.append(row)
    (root / "timings.json").write_text(json.dumps(timings, indent=2) + "\n")
    with (root / "timings.csv").open("w") as f:
        w = csv.DictWriter(f, fieldnames=list(timings[0]), lineterminator="\n")
        w.writeheader()
        w.writerows(timings)

    def equal(a, b, path=""):
        if isinstance(a, (int, float)) and isinstance(b, (int, float)):
            assert math.isclose(a, b, rel_tol=1e-10, abs_tol=1e-9), (path, a, b)
        elif isinstance(a, dict) and isinstance(b, dict):
            assert a.keys() == b.keys(), (
                path,
                list(a.keys() - b.keys()),
                list(b.keys() - a.keys()),
            )
            if a.get("key") == "recorded_age":
                return
            for k in a:
                if k != "cursor":
                    equal(a[k], b[k], path + "/" + k)
        elif isinstance(a, list) and isinstance(b, list):
            assert len(a) == len(b), (path, len(a), len(b))
            for i, (x, y) in enumerate(zip(a, b)):
                equal(x, y, path + "/" + str(i))
        else:
            assert a == b, (path, a, b)

    checks = []
    for phase in ["cold", "warm", "changed"]:
        for total, active in cases:
            for resource in resources[:-1]:
                filename = f"{phase}-{total}-{active}-{resource}.json"
                a = json.loads((root / "baseline/http" / filename).read_text())
                b = json.loads((root / "current/http" / filename).read_text())
                if resource.startswith("overview") or resource == "diagnostics":
                    a = a["updates"]
                    b = b["updates"]
                equal(a, b, filename)
                checks.append(filename)
    (root / "equivalence.json").write_text(
        json.dumps(
            dict(
                passed=len(checks),
                checks=checks,
                relative_tolerance=1e-10,
                absolute_tolerance=1e-9,
                excluded=[
                    "wall-clock report age",
                    "snapshot cursor",
                    "aggregate resource metadata and omitted child catalogs",
                ],
            ),
            indent=2,
        )
        + "\n"
    )
    print("Numerical/panel equivalence:", len(checks), "passed")
    for r in timings:
        if r["phase"] == "changed" and r["resource"] in [
            "controller",
            "overview_30",
            "diagnostics",
        ]:
            print(
                f"{r['total']}/{r['active']} {r['resource']:12} {r['baseline_ms']:.1f} -> {r['current_ms']:.1f} ms ({r['speedup']:.1f}x), refreshed {r['refreshed_children']}"
            )


def summary(args):
    """Median timings of one measured build, for a baseline without a second arm."""
    rows = [
        json.loads(line)
        for line in (args.http / "requests.jsonl").read_text().splitlines()
    ]
    groups = {}
    for r in rows:
        groups.setdefault((r["total"], r["active"], r["resource"]), {}).setdefault(
            r["phase"], []
        ).append(r)
    table = []
    for (total, active, resource), phases in groups.items():
        row = dict(total=total, active=active, resource=resource)
        for phase in ["cold", "warm", "changed"]:
            values = phases.get(phase, [])
            row[phase + "_ms"] = (
                statistics.median(r["seconds"] for r in values) * 1000
                if values
                else None
            )
        row["bytes"] = statistics.median(
            r.get("bytes", 0)
            for r in rows
            if (r["total"], r["active"], r["resource"]) == (total, active, resource)
        )
        table.append(row)
    with (args.http / "summary.csv").open("w") as f:
        w = csv.DictWriter(f, fieldnames=list(table[0]), lineterminator="\n")
        w.writeheader()
        w.writerows(table)
    print("children/active resource            cold ms   warm ms changed ms     bytes")
    for r in table:
        cells = " ".join(
            f"{r[p + '_ms']:9.1f}" if r[p + "_ms"] is not None else "        -"
            for p in ["cold", "warm", "changed"]
        )
        print(
            f"{r['total']:>5}/{r['active']:<5} {r['resource']:24} {cells} {r['bytes']:9.0f}"
        )


def child_counts(value):
    try:
        total, active = map(int, value.split(":"))
        if total < 1 or not 0 <= active <= total:
            raise ValueError()
        return total, active
    except ValueError as exc:
        raise argparse.ArgumentTypeError(
            "use TOTAL:ACTIVE with 0 <= ACTIVE <= TOTAL"
        ) from exc


def serve(args):
    """Run only an owned API process, with no real workers or controller loop."""
    private(args.database)
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", args.port))
        port = sock.getsockname()[1]
    config = root / "instance.toml"
    config.write_text(f"""name="campaign-benchmark"
externally_managed=true
[paths]
state_dir="control"
log_dir="logs"
temp_dir="tmp"
template_dir={json.dumps(str(Path("resources/templates").resolve()))}
resource_roots=[]
[database]
mode="external"
url={json.dumps(args.database)}
[server]
api_port={port}
allow_local_node_spawn=false
""")

    def interrupted(_signal, _frame):
        raise KeyboardInterrupt()

    previous = signal.signal(signal.SIGTERM, interrupted)
    proc = None
    try:
        with (root / "server.log").open("w") as log:
            proc = subprocess.Popen(
                [
                    str(args.binary.resolve()),
                    "--instance",
                    str(config),
                    "--allow-local-processes",
                    "start",
                    "server",
                    "--foreground",
                    "--api-only",
                ],
                env=dict(
                    os.environ,
                    TOKIO_WORKER_THREADS=os.environ.get("TOKIO_WORKER_THREADS", "4"),
                ),
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            info = dict(
                pid=proc.pid, url=f"http://127.0.0.1:{port}", config=str(config)
            )
            for _ in range(300):
                if proc.poll() is not None:
                    raise RuntimeError(f"API exited; inspect {root / 'server.log'}")
                try:
                    with urllib.request.urlopen(
                        info["url"] + "/api/health", timeout=1
                    ) as response:
                        if response.status == 200:
                            break
                except OSError:
                    time.sleep(0.1)
            else:
                raise TimeoutError("API startup timed out")
            (root / "server.json").write_text(json.dumps(info, indent=2) + "\n")
            print(json.dumps(info), flush=True)
            code = proc.wait()
            if code:
                raise RuntimeError(f"API exited with status {code}")
    except KeyboardInterrupt:
        pass
    finally:
        # Fixtures contain leased placeholder nodes, not processes that can drain.
        # Reap this exact owned API; leave the external test database to its owner.
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        signal.signal(signal.SIGTERM, previous)
        (root / "cleanup.json").write_text(
            json.dumps({"api_stopped": proc is None or proc.poll() is not None}) + "\n"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    publisher = "campaign_publish executable (writes through the store paths)"
    p = sub.add_parser("seed")
    p.add_argument("--database", required=True)
    p.add_argument("--prototype", type=Path, required=True)
    p.add_argument("--publisher", type=Path, required=True, help=publisher)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--recorded-end")
    p.add_argument("--cases", nargs="+", type=child_counts, default=CASES)
    p = sub.add_parser("measure")
    p.add_argument("--database", required=True)
    p.add_argument("--url", required=True)
    p.add_argument("--arm", required=True)
    p.add_argument("--fixture", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--publisher", type=Path, required=True, help=publisher)
    p.add_argument(
        "--controller", type=Path, required=True, help="campaign_tick executable"
    )
    p.add_argument("--repeats", type=int, default=3)
    p = sub.add_parser("compare")
    p.add_argument("--root", type=Path, required=True)
    p = sub.add_parser("summary")
    p.add_argument(
        "--http", type=Path, required=True, help="a measure --output directory"
    )
    p = sub.add_parser("serve")
    p.add_argument("--database", required=True)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--port", type=int, default=0)
    args = parser.parse_args()
    commands = dict(
        seed=seed, measure=measure, compare=compare, summary=summary, serve=serve
    )
    commands[args.command](args)


if __name__ == "__main__":
    main()
