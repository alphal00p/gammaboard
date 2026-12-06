"""Historical raw-report dashboard benchmark (source database model <= 12).

For current synthetic fixtures use campaign_scaling.py. Only explicit, private
target databases are mutated.

The fixture export is a read-only repeatable-read snapshot of selected runs. Raw
telemetry is retained; older result rows need only their compact plot payload.
Use --help. Source data and responses belong in ignored artifacts, not in Git.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import time
import urllib.error
import urllib.request


def sql(dsn, query, *, capture=True):
    return subprocess.run(["psql", "-X", "-qAt", "-v", "ON_ERROR_STOP=1", dsn],
                          input=query, text=True, check=True,
                          stdout=subprocess.PIPE if capture else None).stdout


def quoted(value):
    return "'" + str(value).replace("'", "''") + "'"


def export(args):
    model = int(sql(args.source, "SELECT model_version FROM gammaboard_compatibility WHERE singleton=true").strip())
    if model >= 13:
        raise ValueError("this historical exporter requires retained raw reports (database model <= 12); model 13+ task performance cannot be reconstructed from those tables; use the current campaign_scaling.py fixture")
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=True)
    children = json.loads(sql(args.source, f"SELECT json_agg(id ORDER BY id) FROM runs WHERE parent_run_id={args.campaign}"))
    children = [r for r in children if r != args.regular][:10]
    if len(children) != 10:
        raise ValueError("fixture requires ten children besides the standalone comparison run")
    ids = [args.regular, args.campaign, *children]
    condition = ",".join(map(str, ids))
    tables = {}
    tables["runs"] = f"SELECT * FROM runs WHERE id IN ({condition}) ORDER BY id"
    tables["run_tasks"] = f"SELECT * FROM run_tasks WHERE run_id IN ({condition}) ORDER BY id"
    tables["run_stage_snapshots"] = f"SELECT * FROM run_stage_snapshots WHERE run_id IN ({condition})"
    # The controller only publishes combined campaign results; it has no sampling
    # progression. Keep its latest result, and compact historical sampling rows.
    columns = sql(args.source, "SELECT string_agg(column_name,',' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_name='persisted_observable_snapshots'").strip().split(",")
    projection = ["CASE WHEN id=latest THEN persisted_observable ELSE COALESCE(plot_observable,persisted_observable) END AS persisted_observable" if c == "persisted_observable" else c for c in columns]
    tables["persisted_observable_snapshots"] = f"SELECT {','.join(projection)} FROM (SELECT s.*,max(id) OVER(PARTITION BY run_id,task_id) latest FROM persisted_observable_snapshots s WHERE run_id IN ({condition})) s WHERE run_id<>{args.campaign} OR id=latest"
    tables["nodes"] = f"SELECT * FROM nodes WHERE name IN(SELECT worker_id FROM run_telemetry_workers WHERE run_id IN ({condition}))"
    tables["run_telemetry_workers"] = f"SELECT * FROM run_telemetry_workers WHERE run_id IN ({condition})"
    for role in ["evaluator", "sampler_aggregator"]:
        for suffix in ["history", "latest"]:
            tables[f"{role}_performance_{suffix}"] = f"SELECT * FROM {role}_performance_{suffix} WHERE run_id IN ({condition})"
    tables["task_worker_cpu_time"] = f"SELECT * FROM task_worker_cpu_time WHERE task_id IN(SELECT id FROM run_tasks WHERE run_id IN ({condition}))"
    # One snapshot across every exported relation. No production writes.
    commands = ["BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;", "SET statement_timeout='120s';"]
    for table, query in tables.items():
        commands.append(f"\\copy ({query}) TO {quoted(root / (table + '.copy'))} WITH(FORMAT binary)")
    commands.append("COMMIT;")
    sql(args.source, "\n".join(commands), capture=False)
    manifest = dict(regular=args.regular, campaign=args.campaign, children=children,
                    active=[children[0], children[1], children[-2], children[-1]], tables=list(tables))
    manifest["files"] = {p.name: dict(bytes=p.stat().st_size, sha256=hashlib.file_digest(p.open("rb"), "sha256").hexdigest()) for p in root.glob("*.copy")}
    (root / "fixture.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps(manifest), flush=True)


def private(dsn):
    from urllib.parse import urlparse
    parsed = urlparse(dsn)
    if parsed.hostname not in ("localhost", "127.0.0.1") or not parsed.path.startswith("/dashboard_bench_"):
        raise ValueError("writes require a loopback database named dashboard_bench_*")


def restore(args):
    private(args.target)
    root = args.output.resolve()
    fixture = json.loads((root / "fixture.json").read_text())
    # Only empty, independently migrated targets are accepted. Replica mode
    # avoids reprojection and cyclic snapshot FKs while importing existing rows.
    if sql(args.target, "SELECT count(*) FROM runs").strip() != "0":
        raise ValueError("target must be empty")
    commands = ["BEGIN; SET LOCAL session_replication_role=replica;"]
    for table in fixture["tables"]:
        commands.append(f"\\copy {table} FROM {quoted(root / (table + '.copy'))} WITH(FORMAT binary)")
    commands.extend(["UPDATE run_tasks SET spawned_from_snapshot_id=NULL;",
                     "UPDATE nodes SET launch_request_id=NULL,pool_run_id=NULL,pool_role=NULL,desired_run_id=NULL,desired_role=NULL,active_run_id=NULL,active_role=NULL,lease_expires_at=now()-interval '1 day';",
                     f"UPDATE runs SET parent_run_id=NULL,parent_task_id=NULL,spawn_kind=NULL,spawn_label=NULL WHERE id={fixture['regular']};"])
    child_ids = ",".join(map(str, fixture["children"]))
    # Omit a nonpublishing child, retaining both actually contributing children.
    commands.append(f"UPDATE run_tasks SET task=jsonb_set(task,'{{children}}',(SELECT jsonb_agg(c) FROM jsonb_array_elements(task->'children') c WHERE c->>'name' IN(SELECT spawn_label FROM runs WHERE id IN({child_ids})))) WHERE run_id={fixture['campaign']};")
    commands.append(f"UPDATE run_tasks SET controller_output=jsonb_set(controller_output,'{{children}}',COALESCE((SELECT jsonb_agg(c) FROM jsonb_array_elements(controller_output->'children') c WHERE (c->>'child_run_id')::int IN({child_ids})),'[]')) WHERE run_id={fixture['campaign']} AND controller_output ? 'children';")
    # Keep the same published sums: the omitted child has no publishing result.
    commands.append(f"UPDATE persisted_observable_snapshots s SET persisted_observable=jsonb_set(jsonb_set(persisted_observable,'{{coverage,total_children}}','10'),'{{coverage,missing}}',COALESCE((SELECT jsonb_agg(c) FROM jsonb_array_elements(persisted_observable#>'{{coverage,missing}}') c WHERE trim(both '\"' from c::text) IN(SELECT spawn_label FROM runs WHERE id IN({child_ids}))),'[]')) WHERE run_id={fixture['campaign']};")
    active = ",".join(map(str, [fixture['regular'], *fixture['active']]))
    commands.append("UPDATE run_tasks SET state='completed' WHERE task->>'kind'='sample';")
    commands.append(f"UPDATE run_tasks t SET state='active' WHERE id IN(SELECT DISTINCT ON(run_id) task_id FROM persisted_observable_snapshots WHERE run_id IN({active}) ORDER BY run_id,id DESC);")
    # Unique live worker identities per run; histories keep their original names.
    # This models assignment counts without starting any worker processes.
    commands.append(f"INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role,capabilities) SELECT 'bench-'||run_id||'-'||role||'-'||worker_id,metrics->>'node_uuid',now()+interval '1 day',run_id,role,'{{}}' FROM (SELECT *,row_number() OVER(PARTITION BY run_id,role ORDER BY created_at DESC,worker_id) rank FROM (SELECT run_id,worker_id,metrics,created_at,'evaluator' role FROM evaluator_performance_latest UNION ALL SELECT run_id,worker_id,metrics,created_at,'sampler_aggregator' FROM sampler_aggregator_performance_latest) h) s WHERE run_id IN({active}) AND rank<=CASE WHEN role='evaluator' THEN 19 ELSE 1 END;")
    # Simulated recent activity shares one recorded end; inactive children remain
    # before that end. Relative report spacing within each publisher is unchanged.
    commands.append(f"CREATE TABLE benchmark_time_shifts AS SELECT run_id, timestamp with time zone '2026-12-05 20:00:00+00' - max(created_at) shift FROM (SELECT run_id,created_at FROM evaluator_performance_history UNION ALL SELECT run_id,created_at FROM sampler_aggregator_performance_history) s WHERE run_id IN({active}) GROUP BY run_id;")
    for role in ["evaluator", "sampler_aggregator"]:
        for suffix in ["history", "latest"]:
            commands.append(f"UPDATE {role}_performance_{suffix} h SET created_at=h.created_at+s.shift FROM benchmark_time_shifts s WHERE h.run_id=s.run_id;")
    for table in ["runs", "run_tasks", "run_stage_snapshots", "persisted_observable_snapshots", "evaluator_performance_history", "sampler_aggregator_performance_history"]:
        commands.append(f"SELECT setval(pg_get_serial_sequence('{table}','id'),COALESCE((SELECT max(id) FROM {table}),1));")
    commands.append("COMMIT; ANALYZE;")
    sql(args.target, "\n".join(commands), capture=False)


def request(url, body=None, timeout=180):
    started = time.perf_counter()
    req = urllib.request.Request(url, data=json.dumps(body).encode() if body is not None else None,
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as response:
        headers = time.perf_counter()
        raw = response.read()
        received = time.perf_counter()
        value = json.loads(raw)
    return dict(headers_ms=(headers-started)*1000, total_ms=(received-started)*1000,
                parse_ms=(time.perf_counter()-received)*1000, bytes=len(raw),
                response_sha256=hashlib.sha256(raw).hexdigest()), value


def cases(fixture):
    regular, parent = fixture['regular'], fixture['campaign']
    # These task IDs are recorded from the imported fixture, not inferred from
    # queue order. Inactive runs can have a pending later stage.
    tasks = fixture['tasks']
    selected = fixture['active'][0]
    result = []
    for scope, run in [('regular', regular), ('campaign', parent)]:
        task = tasks[str(run)]
        base = f'/runs/{run}'
        for name, suffix in [('task_queue', '/tasks'), ('summary_settings', '/panels')]:
            result.append(dict(scope=scope, name=name, path=base+suffix))
        for section in ['result', 'observables', 'diagnostics', 'summary']:
            if scope == 'campaign' and section == 'diagnostics':
                result.append(dict(scope=scope, name='task_diagnostics', path=f'{base}/tasks/{task}/campaign?section=diagnostics'))
            else:
                result.append(dict(scope=scope, name='task_'+section,
                                   path=f'{base}/tasks/{task}/output', body=dict(section=section, phase='current', limit=256)))
        if scope == 'regular':
            result.append(dict(scope=scope, name='sampling_history', path=f'{base}/tasks/{task}/output',
                               body=dict(section='result', phase='history', limit=256)))
        else:
            result.append(dict(scope=scope, name='campaign_controls', path=f'{base}/tasks/{task}/campaign?section=settings'))
        # First performance visit in a session; later views share prepared data.
        for seconds in [30, 300, None]:
            query = f'&window_seconds={seconds}' if seconds else ''
            path = f'{base}/performance?view=overview{query}' if scope == 'regular' else f'{base}/tasks/{task}/campaign?section=overview{query}'
            result.append(dict(scope=scope, name=f'performance_overview_{seconds or "all"}', path=path))
        performance_run = run if scope == 'regular' else selected
        result.append(dict(scope=scope, name='performance_diagnostics_30', path=f'/runs/{performance_run}/performance?view=diagnostics&window_seconds=30'))
        result.append(dict(scope=scope, name='performance_graphs_30', path=f'/runs/{performance_run}/performance/graphs', graph=True))
    return result


def publish(dsn, fixture):
    """Repeat the measured population once; preserve means, update errors/counts.

    This is a cache-invalidation workload, not a scientific convergence test.
    Only the regular run and four chosen campaign children publish new data.
    """
    private(dsn)
    ids = ','.join(map(str, [fixture['regular'], *fixture['active']]))
    query = """
    CREATE OR REPLACE FUNCTION benchmark_repeat(v jsonb) RETURNS jsonb LANGUAGE plpgsql AS $$
    DECLARE k text; item jsonb; result jsonb;
    BEGIN
      IF jsonb_typeof(v)='object' THEN
        result='{}';
        FOR k,item IN SELECT * FROM jsonb_each(v) LOOP
          IF jsonb_typeof(item)='number' AND (k IN('count','sample_count','entry_count','mitigated_fill_count','discrete_bins_overflow_count') OR k LIKE 'sum_%' OR k LIKE 'count_%') THEN item=to_jsonb((item::text)::numeric*2);
          ELSIF jsonb_typeof(item)='number' AND k IN('uncertainty','error','standard_error') THEN item=to_jsonb((item::text)::numeric/sqrt(2.));
          ELSE item=benchmark_repeat(item); END IF;
          result=result||jsonb_build_object(k,item);
        END LOOP;
        RETURN result;
      ELSIF jsonb_typeof(v)='array' THEN RETURN COALESCE((SELECT jsonb_agg(benchmark_repeat(a)) FROM jsonb_array_elements(v) a),'[]');
      ELSE RETURN v; END IF;
    END $$;
    BEGIN;
    """
    query += f"UPDATE runs SET current_observable=benchmark_repeat(current_observable),nr_completed_samples=nr_completed_samples*2,nr_produced_samples=nr_produced_samples*2 WHERE id IN({ids});\n"
    query += f"UPDATE run_tasks SET nr_completed_samples=nr_completed_samples*2,nr_produced_samples=nr_produced_samples*2,measurement_output=benchmark_repeat(measurement_output) WHERE run_id IN({ids}) AND state='active';\n"
    query += f"INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable,created_at) SELECT r.id,t.id,r.current_observable-'kind', (SELECT max(created_at)+interval '10 seconds' FROM persisted_observable_snapshots p WHERE p.task_id=t.id) FROM runs r JOIN run_tasks t ON t.run_id=r.id AND t.state='active' WHERE r.id IN({ids}) AND r.current_observable IS NOT NULL;\n"
    # Parent derived snapshots are produced by the controller during operation;
    # duplicate its prior independent-sum population to model the same publication.
    query += f"INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable,created_at) SELECT run_id,task_id,benchmark_repeat(persisted_observable),created_at+interval '10 seconds' FROM persisted_observable_snapshots WHERE run_id={fixture['campaign']} ORDER BY id DESC LIMIT 1;\n"
    query += f"UPDATE run_tasks SET controller_output=jsonb_set(benchmark_repeat(controller_output),'{{result_snapshot_id}}',to_jsonb((SELECT max(id)::text FROM persisted_observable_snapshots WHERE run_id={fixture['campaign']}))) WHERE run_id={fixture['campaign']};\n"
    for role in ['evaluator', 'sampler_aggregator']:
        # Preserve per-publisher identity; counters describe another 10 seconds.
        query += f"""
        WITH inserted AS (
          INSERT INTO {role}_performance_history(run_id,worker_id,metrics,rss_bytes,created_at)
          SELECT run_id,worker_id,jsonb_set(jsonb_set(jsonb_set(metrics,'{{busy,elapsed_seconds}}',to_jsonb(COALESCE((metrics#>>'{{busy,elapsed_seconds}}')::float8,0)+10)),
            '{{busy,compute_seconds}}',to_jsonb(COALESCE((metrics#>>'{{busy,compute_seconds}}')::float8,0)+5)),
            '{{{'samples_evaluated' if role=='evaluator' else 'completed_samples_total'}}}',to_jsonb(COALESCE((metrics->>'{'samples_evaluated' if role=='evaluator' else 'completed_samples_total'}')::bigint,0)+1000)),rss_bytes,created_at+interval '10 seconds'
          FROM {role}_performance_latest WHERE run_id IN({ids}) RETURNING *
        ) INSERT INTO {role}_performance_latest SELECT run_id,worker_id,id,metrics,rss_bytes,created_at FROM inserted
          ON CONFLICT(run_id,worker_id) DO UPDATE SET id=excluded.id,metrics=excluded.metrics,created_at=excluded.created_at;
        """
    query += 'COMMIT;'
    sql(dsn, query)


def measure(args):
    if not args.only_current and not args.main:
        raise ValueError("paired measurements require --main; use --only-current for a new-only rerun")
    private(args.database)
    fixture = json.loads((args.fixture / 'fixture.json').read_text())
    fixture['tasks'] = json.loads(sql(args.database if args.only_current else args.database.replace('_current','_main'), "SELECT json_object_agg(run_id,id::text) FROM run_tasks WHERE state='active'"))
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output/'fixture.json').write_text(json.dumps(fixture, indent=2))
    previous, last, rows = {}, {}, []
    records = args.output/'requests.jsonl'
    if records.exists():
        if not args.resume: raise ValueError('output already contains measurements; use --resume')
        rows = [json.loads(line) for line in records.read_text().splitlines()]
        for path in args.output.glob('*-*-*.json'):
            arm,scope,name = path.stem.split('-',2)
            previous[arm,scope,name] = json.loads(path.read_text())
    completed = {(r['arm'],r['phase'],r['scope'],r['resource']) for r in rows}
    endpoints = cases(fixture)
    arms = ['current'] if args.only_current else ['main','current']
    for phase in ['initial', *[f'unchanged_{i+1}' for i in range(args.repeats)], *[f'changed_{i+1}' for i in range(args.repeats)]]:
        if phase.startswith('changed'):
            marker = args.output/(phase+'.published')
            if marker.exists(): raise ValueError('cannot resume within a changed-data round')
            for arm in arms:
                dsn=args.database if args.only_current else args.database.replace('_current', '_'+arm)
                publish(dsn, fixture)
                if args.publisher:
                    subprocess.run([str(args.publisher.resolve()),dsn],check=True)
            marker.touch()
        for index, case in enumerate(endpoints):
            # Alternate order between repetitions; never run both arms under load together.
            for arm in (arms if (index+len(rows)//len(endpoints))%2==0 else list(reversed(arms))):
                key = (arm, case['scope'], case['name'])
                if (arm,phase,case['scope'],case['name']) in completed: continue
                # Campaign polling interval is 10 s, beyond main's 8 s TTL.
                remaining = (10 if case['scope']=='campaign' else 5) - (time.monotonic()-last.get(key,0))
                if remaining>0: time.sleep(remaining)
                base = args.main if arm=='main' else args.current
                body = dict(case['body']) if 'body' in case else None
                saved = previous.get(key, {})
                if body and body['phase']=='history' and saved.get('cursor'):
                    body['cursor'] = saved['cursor']
                path=case['path']
                if args.only_current and '/performance' in path:
                    run=path.split('/')[2]
                    path=path.replace(f'/runs/{run}/performance',f'/runs/{run}/tasks/{fixture["tasks"][run]}/performance')
                paths = [path]
                if case.get('graph'):
                    paths = [path,path+'?window_seconds=30'] if arm=='main' else [path+'?window_seconds=30&context=true']
                    if arm=='current' and saved.get('resource',{}).get('revision'):
                        paths[0] += '&if_revision='+saved['resource']['revision']
                started = time.monotonic()
                row = dict(arm=arm, phase=phase, scope=case['scope'], resource=case['name'],requests=[])
                try:
                    for path in paths:
                        timing, value = request(base+'/api'+path, body)
                        row['requests'].append(dict(path=path,**timing))
                    row['total_ms'] = sum(item['total_ms'] for item in row['requests'])
                    row['bytes'] = sum(item['bytes'] for item in row['requests'])
                    row['not_modified'] = value.get('not_modified',False) if isinstance(value,dict) else False
                    if not row['not_modified']: previous[key] = value if isinstance(value,dict) else {}
                    if phase=='initial' and not args.only_current: (args.output/f"{arm}-{case['scope']}-{case['name']}.json").write_text(json.dumps(value))
                except Exception as error:
                    row.update(error=str(error),total_ms=(time.monotonic()-started)*1000)
                    if isinstance(error, urllib.error.HTTPError): row['detail']=error.read().decode()[:1000]
                last[key]=time.monotonic()
                rows.append(row)
                with records.open('a') as out: out.write(json.dumps(row)+'\n')
                print(json.dumps({k:v for k,v in row.items() if k!='requests'}),flush=True)
        if phase=='initial' and not args.only_current:
            # Avoid blending ongoing cold construction into unchanged-cache timings.
            deadline=time.monotonic()+900
            while time.monotonic()<deadline:
                pending=int(sql(args.database,"SELECT count(*) FROM dashboard_performance_sources s LEFT JOIN dashboard_resources r ON(r.run_id=s.run_id AND r.kind='performance_stream' AND r.variant=s.role||':'||s.worker_id) WHERE r.revision IS NULL OR r.revision<>s.generation::text||':'||s.revision::text||':'||s.incarnation::text"))
                if pending==0: break
                print(f'Waiting for {pending} publisher caches',flush=True);time.sleep(5)
            if pending: raise RuntimeError('background preparation did not finish')
    (args.output/'complete.json').write_text(json.dumps(rows,indent=2))


def report(args):
    rows = [json.loads(line) for line in (args.output/'requests.jsonl').read_text().splitlines()]
    if args.baseline:
        rows.extend(r for line in args.baseline.read_text().splitlines()
                    if (r := json.loads(line))['arm'] == 'main')
    lookup = {(r['scope'],r['resource'],r['phase'],r['arm']):r for r in rows}
    labels = dict(task_queue='Task queue', summary_settings='Run Summary / Settings',
                  task_result='Task Result', task_observables='Task Observables',
                  task_diagnostics='Task Diagnostics', task_summary='Task summary',
                  sampling_history='Sampling progression', campaign_controls='Campaign controls / child list',
                  performance_overview_30='Performance Overview — 30 s',
                  performance_overview_300='Performance Overview — 5 min',
                  performance_overview_all='Performance Overview — All',
                  performance_diagnostics_30='Performance Diagnostics — 30 s',
                  performance_graphs_30='Performance Graphs — context + 30 s')
    def timing(row):
        if row is None: return 'pending'
        if row.get('error'): return '>180 s (timeout)' if row['error']=='timed out' else 'ERROR'
        value=row['total_ms']
        return f'{value/1000:.3g} s' if value>=1000 else f'{value:.3g} ms'
    lines=['## Measurements', '', 'Each cell is **main → current**. Initial visits share background preparation; see the conditions above.', '']
    for scope in ['regular','campaign']:
        lines.extend([f'### {"Regular run" if scope=="regular" else "Campaign: ten children, four active"}', '',
                      '| Resource | Initial | Unchanged reload | Changed reload |',
                      '| --- | ---: | ---: | ---: |'])
        names=list(dict.fromkeys(r['resource'] for r in rows if r['scope']==scope))
        for name in names:
            cells=[' → '.join(timing(lookup.get((scope,name,phase,arm))) for arm in ['main','current']) for phase in ['initial','unchanged_1','changed_1']]
            lines.append('| '+labels.get(name,name)+' | '+' | '.join(cells)+' |')
        lines.append('')
    lines.extend(['Campaign Performance Diagnostics and Graphs above are the selected child’s views; Task Diagnostics combines compatible publishing children.',
                  'Unchanged graph reloads returned a small `not_modified` response (roughly 250 bytes) in the current version. Main still sent the context and selected graph arrays.', ''])
    content='\n'.join(lines)
    if args.markdown:
        path=args.markdown
        text=path.read_text()
        start='<!-- measurement-tables -->'
        end='<!-- measurement-tables-end -->'
        if end in text:
            prefix,rest=text.split(start,1); _,suffix=rest.split(end,1)
        else:
            prefix,suffix=text.split(start,1)
        path.write_text(prefix+start+'\n\n'+content+'\n'+end+suffix)
    else: print(content)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    exp = sub.add_parser("export")
    exp.add_argument("output", type=Path)
    exp.add_argument("--source", required=True)
    exp.add_argument("--campaign", type=int, required=True)
    exp.add_argument("--regular", type=int, required=True)
    res = sub.add_parser("restore")
    res.add_argument("output", type=Path)
    res.add_argument("--target", required=True)
    run = sub.add_parser('measure')
    run.add_argument('output', type=Path)
    run.add_argument('--fixture', type=Path, required=True)
    run.add_argument('--main')
    run.add_argument('--current', required=True)
    run.add_argument('--database', required=True, help='private current-arm database URL')
    run.add_argument('--repeats', type=int, default=1)
    run.add_argument('--resume', action='store_true')
    run.add_argument('--only-current', action='store_true')
    run.add_argument('--publisher', type=Path, help='task_performance fixture replay executable')
    rep = sub.add_parser('report')
    rep.add_argument('output', type=Path)
    rep.add_argument('--markdown', type=Path)
    rep.add_argument('--baseline', type=Path, help='reuse the main arm from saved requests.jsonl')
    args = parser.parse_args()
    {"export": export, "restore": restore, 'measure':measure, 'report':report}[args.command](args)


if __name__ == "__main__":
    main()
