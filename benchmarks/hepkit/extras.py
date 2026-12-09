"""Synthetic controls, prepared-result DB replay and private campaign readout."""
import argparse
import copy
import json
import math
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import sys
import time
from types import SimpleNamespace

from benchmarks import common, campaign_scaling
from benchmarks.hepkit.run import append, environment, equal, scientific, pair_cpus
from benchmarks.hepkit.observe import pin_tree
from benchmarks.hepkit.process import measured
from benchmarks.hepkit.session import Session
from benchmarks.synthetic.process_usage import process


CONTROLS = {
    "small": (8, 64, 1, False),
    "large": (64, 1024, 1, False),
    "occupancy": (64, 1024, 16, True),
    "dense": (16, 256, 256, True),
    "dense-repeated": (16, 256, 256, False),
}


def refresh_helpers(root):
    """Build the optional statistics check and raw-queue export between stages."""
    if (root/"helper-v2.json").exists():return
    baseline=Path(json.loads((root/'manifest.json').read_text())['arms']['main']['source_checkout'])
    (baseline/'benchmarks/hepkit').mkdir(parents=True,exist_ok=True)
    shutil.copy2(common.ROOT/'benchmarks/hepkit/main.rs',baseline/'benchmarks/hepkit/main.rs')
    cargo=baseline/'Cargo.toml'
    if 'name = "hepkit_pipeline"' not in cargo.read_text():
        cargo.write_text(cargo.read_text()+'\n[[example]]\nname = "hepkit_pipeline"\npath = "benchmarks/hepkit/main.rs"\nrequired-features = ["gammaloop"]\n')
    module=baseline/'src/benchmark/mod.rs'
    if 'pub mod hepkit;' not in module.read_text():
        module.write_text(module.read_text()+'\n#[cfg(feature = "gammaloop")]\n#[path = "../../benchmarks/hepkit/core.rs"]\npub mod hepkit;\n')
    shutil.copy2(common.ROOT/'benchmarks/hepkit/core.rs',baseline/'benchmarks/hepkit/core.rs')
    (baseline/'benchmarks/hepkit/adapter.rs').write_text('''use crate::AccumulatorState;
pub(super) fn persistent(state: &AccumulatorState) -> anyhow::Result<serde_json::Value> {
    Ok(state.to_persistent_json()?)
}
''')
    shutil.copy2(common.ROOT/"src/benchmark/io.rs",baseline/"src/benchmark/io.rs")
    hashes={}
    for arm,repo in [('main',baseline),('candidate',common.ROOT)]:
        command=['nix','develop','.#gammaloop','--command','cargo','build','--locked','--release','--features','gammaloop','--example','hepkit_pipeline']
        if arm=='candidate':command+=['--example','hepkit_covariance']
        with (root/arm/'helper-v2-build.log').open('w') as log:
            subprocess.run(command,cwd=repo,stdout=log,stderr=log,check=True,timeout=1200)
        binary=root/arm/'bin/hepkit_pipeline'
        if binary.exists():shutil.copy2(binary,binary.with_name('hepkit_pipeline-v1'))
        shutil.copy2(repo/'target/release/examples/hepkit_pipeline',binary)
        hashes[arm]=common.file_hash(binary)
        shutil.copy2(repo/'benchmarks/hepkit/core.rs',root/arm/'helper-v2-core.rs')
        shutil.copy2(repo/'benchmarks/hepkit/adapter.rs',root/arm/'helper-v2-adapter.rs')
    shutil.copy2(common.ROOT/'target/release/examples/hepkit_covariance',root/'candidate/bin/hepkit_covariance')
    common.write_json(root/'helper-v2.json',hashes)


def synthetic(root, cpus):
    complete_headlines(root,cpus)
    from benchmarks.hepkit.cancellation import run as audit
    audit(root,cpus)
    refresh_helpers(root)
    from benchmarks.hepkit.wire import run as wire
    wire(root,cpus)
    for repeat in range(3):
        target=root/f'covariance-{repeat}.json'
        if not target.exists():
            with target.open('w') as out, target.with_suffix('.log').open('w') as log:
                subprocess.run(common.pinned_command([cpus[3]],[str(root/'candidate/bin/hepkit_covariance')]),stdout=out,stderr=log,check=True,timeout=300)
    rng = random.Random(1729)
    points = [dict(discrete=[], continuous=[rng.random() for _ in range(6)], sampler_weight=1.) for _ in range(8192)]
    common.write_json(root / "inputs/unit.json", dict(samples=points))
    generated={'unit':common.file_hash(root/'inputs/unit.json')}
    if (root/'inputs-generated.json').exists():
        assert json.loads((root/'inputs-generated.json').read_text())==generated,'synthetic inputs changed'
    else:common.write_json(root/'inputs-generated.json',generated)
    for arm in ["main", "candidate"]:
        for name, (h, b, o, vary) in CONTROLS.items():
            common.write_json(root / arm / f"synthetic-{name}.json", dict(kind="unit", continuous_dims=6, value_coordinate=0,
                observables=dict(histograms=h, bins=b, filled_bins_per_sample=o, vary_weights=vary, seed=42)))
    for repeat in range(3):
        for name in CONTROLS:
            for size in [128, 1024]:
                for full in ([False, True] if name == "small" else [True]):
                    refs = []
                    for arm in (["main", "candidate"] if repeat % 2 == 0 else ["candidate", "main"]):
                        environment(root, arm)
                        out = root / arm / "synthetic"; out.mkdir(exist_ok=True)
                        target = out / f"{name}-{'full' if full else 'values'}-b{size}-r{repeat}.json"
                        if not target.exists():
                            command = [str(root / arm / "bin/hepkit_pipeline"), "--config", str(root / arm / f"synthetic-{name}.json"),
                                       "--fixture", str(root / "inputs/unit.json"), "--output", str(target), "--batch", str(size), "--calls", "6"] + (["--full"] if full else [])
                            with target.with_suffix(".log").open("w") as log:
                                measured(common.pinned_command([cpus[3]], command),log,target.with_suffix('.usage.json'),timeout=900)
                        v = json.loads(target.read_text()); refs.append(scientific(v["reference"]))
                        append(root, "progress.jsonl", dict(stage="synthetic", arm=arm, case=name, full=full, batch=size, repeat=repeat,
                                                           seconds=statistics.median(v["seconds"]), bytes=v["queue_bytes"]))
                    equal(*refs, target.name)
    common.write_json(root / "synthetic-complete.json", dict(pairs=36))


def complete_headlines(root,cpus):
    """Finish six pairs for full-result inference headlines not selected as noisy."""
    from benchmarks.hepkit.run import Case,task,compare_pair
    cases=[Case(**c) for c in json.loads((root/'budgets.json').read_text()) if c['payload']=='full' and c['window']==0]
    for repeat in range(3,6):
        for case in cases:
            paths=[root/a/'pipeline'/f'trial-{repeat:02d}-{case.key}'/'measurement.json' for a in ['main','candidate']]
            if all(p.exists() for p in paths):continue
            rows=[]
            for arm in (['main','candidate'] if repeat%2==0 else ['candidate','main']):
                row=task(root,cpus,arm,case,repeat,'pipeline');rows.append(row)
                append(root,'progress.jsonl',dict(stage='pipeline',arm=arm,case=case.key,repeat=repeat,seconds=row['task_seconds'],samples=case.samples))
            compare_pair(root,rows,case,repeat,'pipeline')
    extended=set(json.loads((root/'pipeline-complete.json').read_text())['extended'])
    # Record the full supplement, including measurements reused after a restart.
    additional=[dict(case=c.key,repeat=r) for c in cases if c.key not in extended for r in range(3,6)]
    common.write_json(root/'headline-complete.json',dict(conditions=len(cases),pairs_per_condition=6,additional_pairs=additional))


class PrivateSession(Session):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        text = self.instance.read_text().replace('name="gammaboard_db"', 'name="dashboard_bench_hepkit"')
        self.instance.write_text(text)
        self.database = f"postgresql://postgres@127.0.0.1:{5400+self.offset}/dashboard_bench_hepkit"

    def db_command(self, command):
        super().db_command(command)
        # Apply the same separate service/database affinity after a restart too.
        if command == 'start':
            self.started_private_instance=True
            pin_tree(json.loads((self.directory/'control/status.json').read_text())['pid'],self.infrastructure_cpus[0])
            pin_tree(int((self.directory/'resources/db/postgres/postmaster.pid').read_text().splitlines()[0]),self.infrastructure_cpus[1])

    def __exit__(self, *args):
        # These sessions use simulated fixture/IO nodes, not external workers.
        # Release them on failures too, before asking the service to drain.
        if getattr(self,'started_private_instance',False):
            import psycopg
            try:
                with psycopg.connect(self.database,connect_timeout=5) as conn:
                    conn.execute('DELETE FROM nodes')
            except psycopg.Error as error:
                (self.output/'fixture-release-error.txt').write_text(str(error))
        return super().__exit__(*args)


def database(root, cpus):
    import psycopg
    # Export already encoded real results outside the database timing region.
    for arm in ['main','candidate']:
        environment(root,arm)
        target_dir=root/arm/'encoded';target_dir.mkdir(exist_ok=True)
        for mode in ['values','full']:
            target=target_dir/f'nlo-{mode}.json'
            if target.with_suffix('.queue.bin').exists():continue
            command=[str(root/arm/'bin/hepkit_pipeline'),'--config',str(root/arm/'nlo-os.json'),'--fixture',str(root/'inputs/nlo-os.json'),'--output',str(target),'--batch','1024','--calls','1']+(['--full'] if mode=='full' else [])
            with target.with_suffix('.log').open('w') as log:
                subprocess.run(common.pinned_command([cpus[3]],command),stdout=log,stderr=log,check=True,timeout=300)
    for repeat in range(3):
        for case in ["nlo-values", "nlo-full", "small", "large", "occupancy", "dense", "dense-repeated"]:
            for producers in [1, 8]:
                for merge in [False, True]:
                    cpus=pair_cpus(root,f'database-{repeat}-{case}-{producers}-{merge}',producers+3)
                    for arm in (["main", "candidate"] if repeat % 2 == 0 else ["candidate", "main"]):
                        environment(root, arm)
                        out = root / arm / "database" / f"{case}-p{producers}-merge{int(merge)}-r{repeat}"
                        if (out / "measurement.json").exists():
                            continue
                        out.mkdir(parents=True, exist_ok=True)
                        prepared = (root / arm / "micro" / f"nlo-os-native-{case[4:]}-b1024-r0.prepared.json") if case.startswith("nlo-") else (root / arm / "synthetic" / f"{case}-full-b1024-r0.prepared.json")
                        with PrivateSession(root / arm / "bin/gammaboard", out, budget=600, offset=125, infrastructure_cpus=cpus[:2], shared_buffers="128MB") as session:
                            config = dict(role="sampler", batch_size=1024, feedback=False, duration_seconds=8., warmup_seconds=1., io_threads=2, consumers=producers,
                                          memory_mib=512, insert_concurrency=4, queue_batches=32, profile=True, sampler_cpus=[cpus[2]], evaluator_cpus=cpus[3:3+producers],
                                          prepared_result=str(prepared), merge_results=merge)
                            common.write_json(out / "config.json", config)
                            def counters():
                                with psycopg.connect(session.database) as conn:
                                    return conn.execute("SELECT pg_current_wal_lsn()::text,xact_commit,blks_read,blks_hit FROM pg_stat_database WHERE datname=current_database()").fetchone()
                            before = counters()
                            command = [str(root / arm / "bin/hepkit_pipeline"), "--database", session.database, "--config", str(out / "config.json"), "--output", str(out / "measurement.json")]
                            with (out / "measurement.log").open("w") as log:
                                subprocess.run(common.pinned_command(cpus[:3+producers], command), stdout=log, stderr=log, check=True, timeout=240)
                            common.write_json(out / "db-counters.json", dict(before=before, after=counters()))
                        v = json.loads((out / "measurement.json").read_text())
                        append(root, "progress.jsonl", dict(stage="database", arm=arm, case=case, producers=producers, merge=merge, repeat=repeat, samples_per_second=v["samples_per_second"]))
    storage(root,cpus)
    common.write_json(root / "database-complete.json", dict(pairs=84,storage_pairs=21))


def storage(root,cpus):
    """Isolate bytea/WAL transport with codec work excluded; no scheduling claims."""
    import psycopg
    for repeat in range(3):
        for arm in (['main','candidate'] if repeat%2==0 else ['candidate','main']):
            cpus=pair_cpus(root,f'storage-{repeat}',3)
            environment(root,arm)
            out=root/arm/'storage'/f'r{repeat}';out.mkdir(parents=True,exist_ok=True)
            if (out/'measurements.json').exists():continue
            rows=[]
            with PrivateSession(root/arm/'bin/gammaboard',out,budget=600,offset=125,infrastructure_cpus=cpus[:2],shared_buffers='128MB') as session:
                with psycopg.connect(session.database,autocommit=True) as conn:
                    conn.execute('CREATE TABLE benchmark_encoded(id bigserial primary key,payload bytea NOT NULL)')
                    for case in ['nlo-values','nlo-full',*CONTROLS]:
                        path=root/arm/'encoded'/f'{case}.queue.bin' if case.startswith('nlo-') else root/arm/'synthetic'/f'{case}-full-b1024-r0.queue.bin'
                        payload=path.read_bytes();count=max(16,min(4096,64*1024*1024//len(payload)))
                        passes=[];warmup=True;elapsed=0.
                        while elapsed<8.:
                            conn.execute('TRUNCATE benchmark_encoded')
                            first=conn.execute('SELECT pg_current_wal_insert_lsn()::text').fetchone()[0]
                            started=time.perf_counter()
                            with conn.cursor().copy('COPY benchmark_encoded(payload) FROM STDIN') as copy_:
                                for _ in range(count):copy_.write_row((payload,))
                            inserted=time.perf_counter()
                            read=conn.execute('SELECT payload FROM benchmark_encoded ORDER BY id').fetchall()
                            finished=time.perf_counter()
                            wal=conn.execute('SELECT pg_wal_lsn_diff(pg_current_wal_insert_lsn(),%s::pg_lsn)',(first,)).fetchone()[0]
                            assert len(read)==count and all(v[0]==payload for v in read)
                            if warmup:warmup=False;continue
                            elapsed+=finished-started
                            passes.append(dict(rows=count,write_seconds=inserted-started,read_seconds=finished-inserted,wal_bytes=int(wal)))
                        row=dict(stage='storage',arm=arm,repeat=repeat,case=case,payload_bytes=len(payload),passes=passes,seconds=elapsed,batches=sum(p['rows'] for p in passes),scope='COPY of already encoded bytea plus ordered SELECT; includes client transport, excludes codecs, scheduler/fencing and table reset')
                        rows.append(row)
                        append(root,'progress.jsonl',{k:v for k,v in row.items() if k!='passes'})
            common.write_json(out/'measurements.json',rows)


def prototype(root, arm, fixture):
    result = json.loads(subprocess.check_output([str(root / arm / "bin/campaign_fixture")], text=True))
    source = root / arm / ("micro" if fixture == "nlo-os" else "synthetic")
    key = "nlo-os-native-full" if fixture == "nlo-os" else "large-full"
    values = [json.loads((source / f"{key}-b128-r0.json").read_text()), json.loads((source / f"{key}-b1024-r0.json").read_text())]
    # Actual independent-draw merges, not fabricated central moments.
    outputs = [values[0]["reference"], values[1]["reference"], values[1]["merged"]]
    result["outputs"] = []
    for output in outputs:
        samples = output["estimate"]["components"][0]["state"]["count"]
        result["outputs"].append(dict(samples=samples, raw={**output, "kind":"gammaloop"}, persistent=output))
    result["evaluator"] = json.loads((root / arm / ("nlo-os.json" if fixture == "nlo-os" else "synthetic-large.json")).read_text())
    result["task"]["evaluator"] = dict(config=result["evaluator"])
    if fixture == "nlo-os":
        result["domain"] = json.loads((root / "inputs/nlo-os.json").read_text())["domain"]
    else:
        result["domain"] = dict(rectangular=dict(discrete_cardinalities=[], continuous_dims=6, strata_dims=0))
    return result


def check_campaign(value, section, case, proto, phase):
    panels={p['panel']['panel_id']:p['panel'] for p in value.get('updates',[])}
    weights=[(-.5 if i%3==0 else 1.,1 if phase in ['changed','transition','restart'] and i<case['active'] else 0) for i in range(case['total'])]
    scales=[(sum(c for c,j in weights if j==i),sum(c*c for c,j in weights if j==i)) for i in range(2)]
    def combine(states,total_field,square_field):
        mean=variance=0.
        for index,(coefficient,squared) in enumerate(scales):
            s,n=states[index]
            mean+=coefficient*s[total_field]/n
            variance+=squared*max(0.,s[square_field]-s[total_field]**2/n)/(n*(n-1))
        return mean,math.sqrt(variance)
    if section=='result':
        panel=panels.get('campaign_combined_result')
        assert panel and panel.get('entries'),('missing campaign result',case,phase)
        entries={e['key']:e['value'] for e in panel['entries']}
        components=[{c['name']:c['state'] for c in o['persistent']['estimate']['components']} for o in proto['outputs']]
        for name in ['real','imag']:
            expected,error=combine([(c[name],c[name]['count']) for c in components],'sum_weighted_value','sum_sq')
            actual=entries['estimate_'+name]
            equal(expected,actual['value'],name);equal(error,actual['error'],name+' error')
    else:
        panel=panels.get('campaign_histograms')
        assert panel and panel.get('payload'),('missing campaign histograms',case,phase)
        payload=panel['payload'];histograms=payload['histograms']
        original=[o['persistent']['bundle']['histograms'] for o in proto['outputs']]
        assert histograms.keys()==original[0].keys()
        assert payload['coverage']['contributing_count']==case['total'] and not payload['coverage']['partial']
        for name,h in histograms.items():
            bins=[([hs[name]['underflow_bin'],*hs[name]['bins'],hs[name]['overflow_bin']],hs[name]['sample_count']) for hs in original]
            for index,bin_ in enumerate([h['underflow_bin'],*h['bins'],h['overflow_bin']]):
                source=[(b[index],n) for b,n in bins]
                expected,error=combine(source,'sum_weights','sum_weights_squared')
                equal(expected,bin_['value'],name);equal(error,bin_['error'],name+' error')


def check_regular(value, section, output):
    panels={p['panel']['panel_id']:p['panel'] for p in value.get('updates',[])}
    if section == 'result':
        entries={e['key']:e['value'] for e in panels['estimate_summary']['entries']}
        assert entries['count']==output['samples']
        for component in output['persistent']['estimate']['components']:
            state=component['state']; n=state['count']
            estimate=entries[f"component_{component['name']}_mean"]
            mean=state['sum_weighted_value']/n
            error=math.sqrt(max(0.,state['sum_sq']-state['sum_weighted_value']**2/n)/(n*(n-1)))
            equal(mean,estimate['value'],component['name'])
            equal(error,estimate['error'],component['name']+' error')
    else:
        histograms=panels['gammaloop_histogram_bundle']['payload']['histograms']
        expected=output['persistent']['bundle']['histograms']
        assert histograms.keys()==expected.keys()
        for name,histogram in histograms.items():
            source=expected[name]
            assert histogram['sample_count']==source['sample_count']
            for actual,original in zip([histogram['underflow_bin'],*histogram['bins'],histogram['overflow_bin']],
                                       [source['underflow_bin'],*source['bins'],source['overflow_bin']]):
                for field in ['entry_count','sum_weights','sum_weights_squared']:
                    equal(original[field],actual[field],name+'/'+field)


def standalone_readout_runs(database, data):
    """Independent publications keep campaign requests from warming regular views."""
    import psycopg
    regulars=[]
    with psycopg.connect(database) as conn:
        for case in data['cases']:
            source=case['children'][0 if case['active'] else -1]
            run=conn.execute("""INSERT INTO runs(name,point_spec,integration_params,nr_produced_samples,nr_completed_samples,current_observable)
                SELECT name||'-regular',point_spec,integration_params,nr_produced_samples,nr_completed_samples,current_observable
                FROM runs WHERE id=%s RETURNING id""",(source['run'],)).fetchone()[0]
            task=conn.execute("""INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state,nr_produced_samples,nr_completed_samples,started_at,completed_at)
                SELECT %s,name,sequence_nr,task,task_toml,state,nr_produced_samples,nr_completed_samples,started_at,completed_at
                FROM run_tasks WHERE id=%s RETURNING id""",(run,source['task'])).fetchone()[0]
            conn.execute("""INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable,sampler_uptime_ms)
                SELECT %s,%s,persisted_observable,sampler_uptime_ms FROM persisted_observable_snapshots WHERE task_id=%s""",(run,task,source['task']))
            conn.execute("""INSERT INTO run_stage_snapshots(run_id,task_id,name,sequence_nr,queue_empty,observable_state,evaluator,batch_transforms)
                SELECT %s,%s,name,sequence_nr,queue_empty,observable_state,evaluator,batch_transforms FROM run_stage_snapshots WHERE task_id=%s""",(run,task,source['task']))
            case['regular']=dict(run=run,task=task,live=bool(case['active']))
            regulars.append(case['regular'])
    return dict(data,cases=[*data['cases'],dict(children=regulars)])


def readout_counters(session):
    import psycopg
    pid=json.loads((session.directory/'control/status.json').read_text())['pid']
    service=process(pid)
    with psycopg.connect(session.database) as conn:
        sql=conn.execute("""/* hepkit_readout_counters */ SELECT json_build_object(
            'calls',COALESCE(sum(calls),0),'exec_ms',COALESCE(sum(total_exec_time),0),
            'rows',COALESCE(sum(rows),0),'shared_blocks_read',COALESCE(sum(shared_blks_read),0),
            'shared_blocks_hit',COALESCE(sum(shared_blks_hit),0)) FROM pg_stat_statements
            WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())
            AND query NOT LIKE '%%hepkit_readout_counters%%'""").fetchone()[0]
    return dict(pid=pid,start_ticks=service['start_ticks'],cpu=service['own_cpu_seconds'],rss=service['rss_bytes'],sql=sql)


def readout(root, cpus):
    import psycopg
    from psycopg.types.json import Jsonb
    limitations_path=root/'readout-capacity-failures.json'
    limitations=json.loads(limitations_path.read_text()) if limitations_path.exists() else {}
    for fixture in ["nlo-os", "large"]:
        for arm,trial_repeat in [(a,r) for r in range(3) for a in (['main','candidate'] if r%2==0 else ['candidate','main'])]:
            cpus=pair_cpus(root,f'readout-{fixture}-{trial_repeat}',3)
            environment(root, arm)
            out = root / arm / "readout" / fixture / f'r{trial_repeat}'
            if (out / "complete.json").exists():
                continue
            out.mkdir(parents=True, exist_ok=True)
            proto = prototype(root, arm, fixture)
            common.write_json(out / "prototype.json", proto)
            with PrivateSession(root / arm / "bin/gammaboard", out, budget=1800, offset=125, infrastructure_cpus=cpus[:2], shared_buffers="128MB") as session:
                # The historical fixture replay tool consumes these staging tables;
                # production no longer retains an instance-wide report history.
                with psycopg.connect(session.database) as conn:
                    conn.execute('CREATE EXTENSION IF NOT EXISTS pg_stat_statements')
                    for role in ["evaluator", "sampler_aggregator"]:
                        conn.execute(f"CREATE TABLE IF NOT EXISTS {role}_performance_history(id bigserial primary key,run_id int,worker_id text,metrics jsonb,rss_bytes bigint,created_at timestamptz)")
                campaign_scaling.seed(SimpleNamespace(database=session.database, prototype=out / "prototype.json", output=out / "fixture", publisher=root / arm / "bin/task_performance",
                                                     recorded_end="2026-12-06T20:00:00+00:00", cases=[(10,0),(10,4),(50,0),(50,4)]))
                data = json.loads((out / "fixture/fixture.json").read_text())
                publications=standalone_readout_runs(session.database,data)
                common.write_json(out/'fixture/standalone.json',[case['regular'] for case in data['cases']])
                # Zero active children is an observation, not a valid zero scheduler limit.
                with psycopg.connect(session.database) as conn:
                    for case in data["cases"]:
                        if not case["active"]:
                            conn.execute("UPDATE run_tasks SET task=jsonb_set(task,'{allocation,max_active_runs}','1') WHERE id=%s", (case["task"],))
                records = []
                limited=set()
                def cache_state():
                    with psycopg.connect(session.database) as conn:
                        dashboard=conn.execute("SELECT COALESCE(json_agg(json_build_object('run_id',run_id,'kind',kind,'variant',variant,'version',version,'revision',revision,'computed_at',computed_at::text,'bytes',pg_column_size(payload)) ORDER BY run_id,kind,variant),'[]'::json) FROM dashboard_resources").fetchone()[0]
                        heads=conn.execute("SELECT COALESCE(json_agg(row_to_json(t)),'[]'::json) FROM (SELECT * FROM campaign_resource_heads ORDER BY task_id,kind) t").fetchone()[0]
                        nodes=conn.execute("SELECT COALESCE(json_agg(row_to_json(t)),'[]'::json) FROM (SELECT task_id,kind,count(*) AS nodes,sum(pg_column_size(payload)) AS bytes FROM campaign_resource_nodes GROUP BY task_id,kind ORDER BY task_id,kind) t").fetchone()[0]
                        return dict(dashboard=dashboard,campaign_heads=heads,campaign_nodes=nodes)
                def subjects(case):
                    return [('campaign',case['run'],case['task']),('regular',case['regular']['run'],case['regular']['task'])]
                for phase in ["initial", "unchanged", "changed", "transition", "restart"]:
                    if phase == "changed":
                        campaign_scaling.publish(session.database, publications, 1)
                        subprocess.run([str(root / arm / "bin/task_performance"), session.database], check=True, stdout=subprocess.DEVNULL)
                    elif phase == "transition":
                        with psycopg.connect(session.database) as conn:
                            for case in publications["cases"]:
                                for child in case["children"]:
                                    if child["live"]:
                                        conn.execute("UPDATE run_tasks SET state='completed',completed_at=now() WHERE id=%s", (child["task"],))
                                        conn.execute("UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE active_run_id=%s", (child["run"],))
                                        conn.execute("INSERT INTO run_stage_snapshots(run_id,task_id,name,sequence_nr,queue_empty,observable_state,evaluator,batch_transforms) VALUES(%s,%s,'infer',0,true,%s,%s,'[]')", (child["run"],child["task"],Jsonb(data["prototype"]["outputs"][1]["raw"]),Jsonb(proto["evaluator"])))
                    elif phase == "restart":
                        # Fixture nodes are simulated; release them before service stop.
                        with psycopg.connect(session.database) as conn:
                            conn.execute("DELETE FROM nodes")
                        session.db_command("stop"); session.db_command("start")
                    common.write_json(out/f'{phase}-cache-before-controller.json',cache_state())
                    if phase in ['initial','changed','transition']:
                        for case in data['cases']:
                            identity=(case['total'],case['active'])
                            key=f"{arm}/{fixture}/{case['total']}/{case['active']}"
                            if identity in limited:continue
                            if key in limitations:
                                limited.add(identity)
                                common.write_json(out/f"{phase}-{case['total']}-{case['active']}-capacity-limit.json",limitations[key])
                                continue
                            started=time.perf_counter()
                            result=subprocess.run(common.pinned_command([cpus[2]],[str(root/arm/'bin/campaign_tick'),session.database,str(case['run']),str(case['task'])]),capture_output=True,text=True,timeout=300)
                            log=out/f"{phase}-{case['total']}-{case['active']}-controller.log"
                            log.write_text(result.stdout+result.stderr)
                            if result.returncode and 'total size of jsonb array elements exceeds the maximum' in result.stderr:
                                limitations[key]=dict(arm=arm,fixture=fixture,total=case['total'],active=case['active'],phase=phase,trial_repeat=trial_repeat,
                                                       error=result.stderr.strip(),source=str(log.relative_to(root)),scope='Campaign publication unavailable; no HTTP speedup reported. Identical later repetitions are not retried.')
                                common.write_json(limitations_path,limitations)
                                append(root,'progress.jsonl',dict(stage='readout_capacity_limit',**limitations[key]))
                                limited.add(identity)
                                continue
                            result.check_returncode()
                            common.write_json(out/f"{phase}-{case['total']}-{case['active']}-controller.json",dict(wall_seconds=time.perf_counter()-started,result=json.loads(result.stdout)))
                    common.write_json(out/f'{phase}-cache-before.json',cache_state())
                    for repeat in range(3 if phase == "unchanged" else 1):
                        for case in data["cases"]:
                            for kind, run, task in subjects(case):
                                if kind=='campaign' and (case['total'],case['active']) in limited:continue
                                for section in ["result", "observables"]:
                                    before=readout_counters(session)
                                    seconds, size, value = campaign_scaling.request(session.endpoint+f"/api/runs/{run}/tasks/{task}/output", dict(section=section,phase="current",limit=256))
                                    after=readout_counters(session)
                                    if kind=='campaign':check_campaign(value,section,case,proto,phase)
                                    else:
                                        updated=bool(case['active']) and phase in ['changed','transition','restart']
                                        check_regular(value,section,proto['outputs'][int(updated)])
                                    row = dict(stage="readout", arm=arm, fixture=fixture, phase=phase, trial_repeat=trial_repeat, repeat=repeat, kind=kind, total=case["total"], active=case["active"], section=section, run_id=run,task_id=task,seconds=seconds, bytes=size)
                                    valid=before['pid']==after['pid'] and before['start_ticks']==after['start_ticks'] and after['cpu']>=before['cpu']
                                    row.update(service_cpu_seconds=after['cpu']-before['cpu'] if valid else None,
                                               service_rss_before_bytes=before['rss'],service_rss_after_bytes=after['rss'],
                                               sql_delta={k:after['sql'][k]-before['sql'][k] for k in before['sql']})
                                    records.append(row)
                                    common.write_json(out / f"{phase}-{repeat}-{kind}-{case['total']}-{case['active']}-{section}.json", value)
                                    append(root,"progress.jsonl",row)
                    common.write_json(out / "requests.json", records)
                    common.write_json(out/f'{phase}-cache-after.json',cache_state())
                with psycopg.connect(session.database) as conn:
                    conn.execute("UPDATE nodes SET active_run_id=NULL,active_role=NULL")
            common.write_json(out / "complete.json", dict(requests=len(records),capacity_limited_campaigns=sorted(limited)))
    common.write_json(root / "readout-complete.json", dict(fixtures=2,capacity_failures=list(limitations.values())))
    followup(root,cpus)


def followup(root,cpus):
    from dataclasses import replace
    from benchmarks.hepkit.run import Case,task,compare_pair
    if (root/'followup-complete.json').exists():return
    chosen=[Case(**v) for v in json.loads((root/'budgets.json').read_text())]
    nlo=next(c for c in chosen if c.fixture=='nlo-os' and c.payload=='full' and c.queue=='fixed' and not c.strata and c.backend=='native')
    for arm in ['main','candidate']:
        shutil.copy2(root/arm/'synthetic-large.json',root/arm/'unit-large.json')
    shutil.copy2(root/'inputs/unit.json',root/'inputs/unit-large.json')
    # Calibrate the selected large sparse scaling control once, then freeze its budget.
    unit=replace(nlo,fixture='unit-large',samples=8192)
    rates=[]
    for arm in ['main','candidate']:
        row=task(root,cpus,arm,unit,0,'pilot-scaling');rates.append(row['samples_per_second'])
    unit=replace(unit,samples=max(8192,round(min(rates)*30/1024)*1024))
    trials=[replace(c,workers=w) for c in [nlo,unit] for w in [1,4,8,16]]
    checkpoint=next(c for c in chosen if c.fixture=='nlo-os' and c.payload=='full' and c.window==5000)
    checkpoint=replace(checkpoint,samples=max(checkpoint.samples,100000))
    trials += [replace(checkpoint,checkpoint=20000),replace(checkpoint,checkpoint=0)]
    # The automatic screen selected different packet plans. Hold one 5k window
    # to eight equal packets in both versions to separate that effect.
    trials += [replace(checkpoint,checkpoint=0,queue='fixed',max_batch=625)]
    common.write_json(root/'followup-cases.json',[c.__dict__ for c in trials])
    for repeat in range(3):
        for case in trials:
            rows=[]
            for arm in (['main','candidate'] if repeat%2==0 else ['candidate','main']):
                row=task(root,cpus,arm,case,repeat,'followup');rows.append(row)
                append(root,'progress.jsonl',dict(stage='followup',arm=arm,case=case.key,repeat=repeat,seconds=row['task_seconds'],samples=case.samples))
            compare_pair(root,rows,case,repeat,'followup')
    common.write_json(root/'followup-complete.json',dict(cases=len(trials),pairs=3*len(trials)))


def main():
    p = argparse.ArgumentParser(description=__doc__); p.add_argument("root",type=Path); p.add_argument("stage",choices=["synthetic","database","readout","followup"])
    a=p.parse_args(); root=a.root.resolve()
    sys.path.insert(0,str(root / "python-deps"))
    cpus=json.loads((root / "manifest.json").read_text())["cpus"]
    globals()[a.stage](root,cpus)


if __name__ == "__main__":
    main()
