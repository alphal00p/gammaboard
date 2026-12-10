"""Private campaign fixtures and controller/dashboard read measurements.

`run` starts a private deployment (`common.Session`) and fills its migrated
`dashboard_bench_campaign` database with campaigns of TOTAL children, ACTIVE of
them still running. Run, task and lease rows are written directly; scientific
results, finished stages and worker performance reports go through GammaBoard's
own store paths (the `campaign_publish` example), so the tables look like a live
deployment's. The scientific data come from the native unit evaluator
(`campaign_fixture`). No evaluator or sampler processes run. It then times the
controller tick (`campaign_tick`) and the dashboard reads against the
deployment's API. `compare` sets two measured builds side by side; `summary`
reprints one.

Fixture writes need psycopg[binary]; `compare` and `summary` use only the
standard library.
"""

import argparse
import copy
import csv
import datetime as dt
import json
import math
import os
import statistics
from pathlib import Path
import subprocess
import time
import urllib.request
from urllib.parse import urlparse

from benchmarks import common

CASES = [(10, 2), (100, 2), (1000, 2), (100, 8), (1000, 8)]
ROLES = ("evaluator", "sampler_aggregator")
RESOURCES = [
    "controller",
    "overview_30",
    "overview_300",
    "overview_all",
    "diagnostics",
    "result_and_child_table",
    "observables",
    "child_catalog",
]
# A fixed end keeps wall-clock report age out of comparisons between builds.
RECORDED_END = "2026-01-01T00:00:00+00:00"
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


def tool(cpus, *command, stdin=None):
    """Run a fixture or controller executable next to the deployment."""
    result = subprocess.run(
        common.pinned_command(cpus, [str(c) for c in command]),
        stdin=stdin,
        capture_output=True,
        text=True,
        # The recorded baseline gave clients four runtime threads.
        env=dict(os.environ, TOKIO_WORKER_THREADS="4"),
    )
    if result.returncode:
        raise RuntimeError(result.stderr[-3000:])
    return result.stdout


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


def write_records(publisher, database, records, path, cpus):
    with path.open("w") as out:
        for record in records:
            out.write(json.dumps(record) + "\n")
    with path.open() as stdin:
        return json.loads(tool(cpus, publisher, database, stdin=stdin))


def seed(database, prototype, publisher, output, cases, cpus):
    import psycopg
    from psycopg.types.json import Jsonb

    private(database)
    output.mkdir(parents=True)
    proto = json.loads(prototype.read_text())
    end = dt.datetime.fromisoformat(RECORDED_END)
    fixture, records, finished = [], [], []
    data = proto["outputs"][0]
    with psycopg.connect(database) as conn:
        if conn.execute("SELECT count(*) FROM runs").fetchone()[0]:
            raise ValueError("seed database must be empty")
        for total, active in cases:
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
            fixture.append(
                dict(
                    total=total,
                    active=active,
                    run=parent,
                    task=parent_task,
                    children=children,
                )
            )
    published = write_records(
        publisher, database, records, output / "seed-records.jsonl", cpus
    )
    with psycopg.connect(database) as conn:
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
    manifest = dict(cases=fixture, recorded_end=end.isoformat(), prototype=proto)
    (output / "fixture.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return dict(
        cases=len(fixture),
        children=sum(c["total"] for c in fixture),
        written=published,
    )


def release(database):
    """Drop the placeholder nodes. They hold day-long leases with no process
    behind them, so the service's stop would wait out its worker deadlines and
    end in `worker_timeout`."""
    import psycopg

    private(database)
    with psycopg.connect(database, autocommit=True) as conn:
        conn.execute("DELETE FROM nodes WHERE name LIKE 'bench-%%'")


def publish(database, fixture, index, publisher, path, cpus):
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
    return write_records(publisher, database, records, path, cpus)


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


def measure(database, url, arm, fixture, output, publisher, controller, repeats, cpus):
    private(database)
    fixture = json.loads((fixture / "fixture.json").read_text())
    if not 1 <= repeats < len(fixture["prototype"]["outputs"]):
        raise ValueError(
            "repeats must have a distinct scientific publication in the fixture"
        )
    output.mkdir(parents=True)
    records = output / "requests.jsonl"

    def keep(row, value):
        with records.open("a") as out:
            out.write(json.dumps(row) + "\n")
        (
            output
            / f"{row['phase']}-{row['total']}-{row['active']}-{row['resource']}.json"
        ).write_text(json.dumps(value))

    for phase in ["cold", "warm", "changed"]:
        repetitions = 1 if phase == "cold" else repeats
        for repeat in range(repetitions):
            if phase == "changed":
                start = time.perf_counter()
                written = publish(
                    database,
                    fixture,
                    repeat + 1,
                    publisher,
                    output / f"publication-{repeat}.jsonl",
                    cpus,
                )
                (output / f"publication-{repeat}.json").write_text(
                    json.dumps(
                        dict(
                            total_seconds=time.perf_counter() - start, written=written
                        ),
                        indent=2,
                    )
                )
            for case in fixture["cases"]:
                common_fields = dict(
                    arm=arm,
                    phase=phase,
                    total=case["total"],
                    active=case["active"],
                    repeat=repeat,
                )
                start = time.perf_counter()
                value = json.loads(
                    tool(cpus, controller, database, case["run"], case["task"])
                )
                keep(
                    dict(
                        common_fields,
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
                    seconds, size, value = request(url + path, body)
                    keep(
                        dict(
                            common_fields,
                            resource=resource,
                            seconds=seconds,
                            bytes=size,
                            refreshed_children=value.get("resource", {}).get(
                                "refreshed_children"
                            ),
                        ),
                        value,
                    )
            print(f"campaign {arm}: {phase} round {repeat} measured", flush=True)
    (output / "complete.json").write_text(
        json.dumps(
            dict(
                cases=[(c["total"], c["active"]) for c in fixture["cases"]],
                repeats=repeats,
                requests=len(records.read_text().splitlines()),
            ),
            indent=2,
        )
        + "\n"
    )


def refreshes(rows):
    """Diagnostics must rebuild every child when cold, nothing when unchanged
    and exactly the live children after a change."""
    errors = []
    for r in rows:
        if r["resource"] == "diagnostics":
            expected = dict(cold=r["total"], warm=0, changed=r["active"])[r["phase"]]
            if r["refreshed_children"] != expected:
                errors.append(
                    f"{r['total']}:{r['active']} {r['phase']} {r['repeat']}: "
                    f"refreshed {r['refreshed_children']}, expected {expected}"
                )
    return errors


def measure_build(
    binary, examples, output, cases, repeats, arm, cpus, offset, budget=4 * 3600
):
    """Seed and measure one build in its own private deployment."""
    import psycopg

    publisher = examples / "campaign_publish"
    controller = examples / "campaign_tick"
    # API and PostgreSQL get four cores (four runtime threads); the fixture and
    # controller clients the next four, or share when fewer were granted.
    infrastructure = list(cpus[:4])
    clients = list(cpus[4:8]) or infrastructure
    output.mkdir(parents=True, exist_ok=True)
    prototype = output / "prototype.json"
    prototype.write_text(tool(clients, examples / "campaign_fixture"))
    with common.Session(
        binary,
        output,
        budget=budget,
        offset=offset,
        infrastructure_cpus=infrastructure,
        database_name="dashboard_bench_campaign",
    ) as session:
        try:
            started = time.monotonic()
            seeded = seed(
                session.database_url,
                prototype,
                publisher,
                output / "fixture",
                cases,
                clients,
            )
            seeded["seconds"] = time.monotonic() - started
            common.write_json(output / "seed.json", seeded)
            print(
                f"campaign {arm}: seeded {seeded['children']} children "
                f"in {seeded['seconds']:.0f} s",
                flush=True,
            )
            with psycopg.connect(session.database_url, autocommit=True) as conn:
                conn.execute("ANALYZE")
            measure(
                session.database_url,
                session.endpoint,
                arm,
                output / "fixture",
                output / "http",
                publisher,
                controller,
                repeats,
                clients,
            )
        finally:
            release(session.database_url)
    return seeded


def compare(root):
    root = root.resolve()
    (root / "equivalence.json").unlink(missing_ok=True)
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
    errors = refreshes(records["current"])
    assert not errors, errors
    timings = []
    for phase in ["cold", "warm", "changed"]:
        for total, active in cases:
            for resource in RESOURCES:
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
            for resource in RESOURCES[:-1]:
                filename = f"{phase}-{total}-{active}-{resource}.json"
                a = json.loads((root / "baseline/http" / filename).read_text())
                b = json.loads((root / "current/http" / filename).read_text())
                if resource.startswith("overview") or resource == "diagnostics":
                    a = a["updates"]
                    b = b["updates"]
                elif resource != "controller":
                    # Resource metadata holds wall-clock recording times and revisions.
                    a.pop("resource", None)
                    b.pop("resource", None)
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


def summary(http):
    """Median timings of one measured build, for a baseline without a second arm.
    Writes summary.csv next to the requests and returns its rows."""
    rows = [
        json.loads(line) for line in (http / "requests.jsonl").read_text().splitlines()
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
    with (http / "summary.csv").open("w") as f:
        w = csv.DictWriter(f, fieldnames=list(table[0]), lineterminator="\n")
        w.writeheader()
        w.writerows(table)
    return table


def print_summary(table):
    print("children/active resource            cold ms   warm ms changed ms     bytes")
    for r in table:
        cells = " ".join(
            f"{r[p + '_ms']:9.1f}" if r[p + "_ms"] is not None else "        -"
            for p in ["cold", "warm", "changed"]
        )
        print(
            f"{r['total']:>5}/{r['active']:<5} {r['resource']:24} {cells} {r['bytes']:9.0f}"
        )


def milliseconds(value):
    if value is None:
        return "—"
    return f"{value:,.0f}" if value >= 10 else f"{value:.1f}"


def size(value):
    if value >= 1e6:
        return f"{value / 1e6:.1f} MB"
    return f"{value / 1e3:.0f} kB" if value >= 1e3 else f"{value:.0f} B"


def markdown(table, seeded, repeats):
    """The baseline's campaign table, one per case."""
    labels = [
        ("Controller tick", ["controller"]),
        ("Overview 30 s / 300 s / all", ["overview_30", "overview_300", "overview_all"]),
        ("Diagnostics", ["diagnostics"]),
        ("Result and child table", ["result_and_child_table"]),
        ("Observables", ["observables"]),
        ("Child catalog", ["child_catalog"]),
    ]
    rows = {(r["total"], r["active"], r["resource"]): r for r in table}
    lines = []
    for total, active in dict.fromkeys((r["total"], r["active"]) for r in table):
        lines += [
            f"{total:,} children, {active} active (unchanged and changed: medians of "
            f"{repeats}):",
            "",
            "| Resource | Cold (ms) | Unchanged (ms) | After a change (ms) | Response |",
            "| --- | --- | --- | --- | --- |",
        ]
        for label, resources in labels:
            measured = [rows[total, active, r] for r in resources]
            cells = [
                " / ".join(milliseconds(r[phase + "_ms"]) for r in measured)
                for phase in ["cold", "warm", "changed"]
            ]
            sizes = list(dict.fromkeys(size(r["bytes"]) for r in measured))
            response = "—" if resources == ["controller"] else " / ".join(sizes)
            lines.append(f"| {label} | {' | '.join(cells)} | {response} |")
        lines.append("")
    seconds = seeded["seconds"]
    took = f"{seconds / 60:.1f} min" if seconds >= 120 else f"{seconds:.0f} s"
    lines.append(f"Seeding the fixture ({seeded['children']:,} children) took {took}.")
    return "\n".join(lines) + "\n"


def run(ctx):
    """Smoke: one 2-child campaign, one repeat. Baseline: 1,000 children with 2
    and with 8 active, three unchanged and three changed repeats."""
    cases, repeats = ([(2, 1)], 1) if ctx.smoke else ([(1000, 2), (1000, 8)], 3)
    for name in ["campaign_fixture", "campaign_publish", "campaign_tick"]:
        ctx.example(name)
    seeded = measure_build(
        ctx.binary,
        ctx.examples,
        ctx.output,
        cases,
        repeats,
        "current",
        ctx.cpus,
        ctx.port_offset,
        budget=900 if ctx.smoke else 4 * 3600,
    )
    rows = [
        json.loads(line)
        for line in (ctx.output / "http/requests.jsonl").read_text().splitlines()
    ]
    errors = refreshes(rows)
    if errors:
        raise RuntimeError("campaign reduction cache: " + "; ".join(errors))
    table = summary(ctx.output / "http")
    cases_summary = {}
    for r in table:
        cases_summary.setdefault(f"{r['total']}:{r['active']}", {})[r["resource"]] = {
            k: r[k] for k in ["cold_ms", "warm_ms", "changed_ms", "bytes"]
        }
    return dict(
        summary=dict(
            children=seeded["children"],
            seed_seconds=seeded["seconds"],
            repeats=repeats,
            cases=cases_summary,
        ),
        markdown=markdown(table, seeded, repeats),
        files=[
            "seed.json",
            "fixture/fixture.json",
            "http/requests.jsonl",
            "http/summary.csv",
            "cleanup.json",
        ],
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("run", help="seed and measure one build")
    p.add_argument("--binary", type=Path, required=True, help="gammaboard; gb next to it")
    p.add_argument(
        "--examples",
        type=Path,
        required=True,
        help="directory with campaign_fixture, campaign_publish and campaign_tick",
    )
    p.add_argument("--output", type=Path, required=True, help="new directory")
    p.add_argument("--arm", default="current")
    p.add_argument("--cases", nargs="+", type=child_counts, default=CASES)
    p.add_argument("--repeats", type=int, default=3)
    p.add_argument(
        "--cpus",
        type=int,
        nargs="+",
        default=common.physical_cpus()[:8],
        help="API/PostgreSQL get the first four, the clients the next four",
    )
    p.add_argument(
        "--port-offset", type=int, default=170, help="API 4000+, PostgreSQL 5400+"
    )
    p = sub.add_parser("compare")
    p.add_argument("--root", type=Path, required=True)
    p = sub.add_parser("summary")
    p.add_argument(
        "--http", type=Path, required=True, help="a run's http directory"
    )
    args = parser.parse_args()
    if args.command == "run":
        if args.output.exists():
            raise SystemExit(f"{args.output} exists; measure into a new directory")
        measure_build(
            args.binary.resolve(),
            args.examples.resolve(),
            args.output.resolve(),
            args.cases,
            args.repeats,
            args.arm,
            args.cpus,
            args.port_offset,
        )
        print_summary(summary(args.output.resolve() / "http"))
    elif args.command == "compare":
        compare(args.root)
    else:
        print_summary(summary(args.http))


if __name__ == "__main__":
    main()
