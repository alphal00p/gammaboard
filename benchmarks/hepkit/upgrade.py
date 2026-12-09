"""Focused upgrade checks against frozen retained-receiver binaries; private instances only.

Run: python -m benchmarks.hepkit.upgrade OUTPUT PREVIOUS {micro,readout}
Requires OUTPUT/{previous,current}/{bin,migrations}, copied release binaries, and
psycopg. No baseline checkout or prior report is modified.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import time
import urllib.error

from benchmarks import common, campaign_scaling
from benchmarks.hepkit.extras import PrivateSession, prototype, readout_counters, check_campaign, check_regular


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n")


def call(command, log, timeout=600):
    with log.open("w") as handle:
        subprocess.run(command, stdout=handle, stderr=handle, check=True, timeout=timeout)


def micro(root, previous, cpus):
    rows = []
    for repeat in range(3):
        for fixture, source, prefix in [("nlo-os", "micro", "nlo-os-native-full"),
                                         ("large", "synthetic", "large-full"),
                                         ("dense", "synthetic", "dense-full")]:
            config = previous / "candidate" / ("nlo-os.json" if fixture == "nlo-os" else f"synthetic-{fixture}.json")
            inputs = previous / "inputs" / ("nlo-os.json" if fixture == "nlo-os" else "unit.json")
            for arm in (["previous", "current"] if repeat % 2 == 0 else ["current", "previous"]):
                out = root / arm / "micro"; out.mkdir(parents=True, exist_ok=True)
                path = out / f"{fixture}-r{repeat}.json"
                if not path.exists():
                    call(common.pinned_command([cpus[2]], [str(root/arm/"bin/hepkit_pipeline"),
                        "--config", str(config), "--fixture", str(inputs), "--output", str(path),
                        "--batch", "1024", "--calls", "5", "--full"]), path.with_suffix(".log"))
                value = json.loads(path.read_text())
                rows.append(dict(arm=arm,fixture=fixture,repeat=repeat,result=value))
                print(f"micro {fixture} {arm} repeat {repeat} complete", flush=True)
    write(root/"micro-results.json", rows)


def seed(database, proto, cases):
    import psycopg
    from psycopg.types.json import Jsonb
    result=[]
    with psycopg.connect(database) as conn:
        for total,active in cases:
            definitions=[dict(name=f"c{i:06}",coefficient=-.5 if i%3==0 else 1.,run=f'name="c{i:06}"') for i in range(total)]
            run=conn.execute("INSERT INTO runs(name,point_spec,integration_params) VALUES(%s,%s,%s) RETURNING id",
                (f"campaign-{total}-{active}",Jsonb(proto['domain']),Jsonb(dict(evaluator=proto['evaluator'],run_kind='integration_campaign')))).fetchone()[0]
            task=conn.execute("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES(%s,'campaign',0,%s,'','active') RETURNING id",
                (run,Jsonb(dict(kind='integration_campaign',children=definitions,stop_condition=dict(max_total_samples=10**12),allocation=dict(max_active_runs=max(1,active)))))).fetchone()[0]
            children=[]
            for i,d in enumerate(definitions):
                child=conn.execute("INSERT INTO runs(name,point_spec,integration_params,parent_run_id,parent_task_id,spawn_kind,spawn_label) VALUES(%s,%s,%s,%s,%s,'integration_campaign',%s) RETURNING id",
                    (d['name'],Jsonb(proto['domain']),Jsonb(dict(evaluator=proto['evaluator'])),run,task,d['name'])).fetchone()[0]
                ct=conn.execute("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES(%s,'infer',0,%s,'',%s) RETURNING id",
                    (child,Jsonb(proto['task']),'active' if i<active else 'completed')).fetchone()[0]
                if i<active:
                    conn.execute("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES(%s,%s,now()+interval '1 day',%s,'sampler_aggregator')",(f"fixture-{child}",f"fixture-{child}",child))
                children.append(dict(run=child,task=ct,live=i<active))
            rr=conn.execute("INSERT INTO runs(name,point_spec,integration_params) VALUES('regular',%s,%s) RETURNING id",(Jsonb(proto['domain']),Jsonb(dict(evaluator=proto['evaluator'])))).fetchone()[0]
            rt=conn.execute("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES(%s,'infer',0,%s,'','active') RETURNING id",(rr,Jsonb(proto['task']))).fetchone()[0]
            result.append(dict(run=run,task=task,total=total,active=active,children=children,regular=dict(run=rr,task=rt,live=True)))
    return result


def publish(root,arm,session,out,proto,targets,index):
    import psycopg
    from psycopg.types.json import Jsonb
    data=proto['outputs'][index]
    if arm=='current':
        path=out/f"publication-{index}-{len(targets)}.json"
        write(path,dict(state=data['raw'],targets=targets))
        call([str(root/arm/'bin/hepkit_pipeline'),'--database',session.database,'--publish','--config',str(path),'--output',str(path.with_suffix('.timings.json'))],path.with_suffix('.log'))
        path.unlink() # Scientific prototype is retained once, not 124 redundant copies.
    with psycopg.connect(session.database) as conn:
        for target in targets:
            run,task=target['run'],target['task']
            if arm=='previous':
                conn.execute("INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable) VALUES(%s,%s,%s)",(run,task,Jsonb(data['persistent'])))
                conn.execute("UPDATE runs SET current_observable=%s WHERE id=%s",(Jsonb(data['raw']),run))
            conn.execute("UPDATE runs SET nr_produced_samples=%s,nr_completed_samples=%s WHERE id=%s",(data['samples'],data['samples'],run))
            conn.execute("UPDATE run_tasks SET nr_produced_samples=%s,nr_completed_samples=%s WHERE id=%s",(data['samples'],data['samples'],task))


def verify(value, section, case, proto, phase, kind):
    if value.get('not_modified'):return
    checked=proto
    if section=='observables':
        payload=next(v['panel']['payload'] for v in value['updates'] if 'histograms' in v['panel'].get('payload',{}))
        names=set(payload['histograms'])
        if payload.get('view_subset'):
            assert set(payload['histogram_catalog'])==set(proto['outputs'][0]['persistent']['bundle']['histograms'])
            assert len(names)==1
            checked=dict(proto,outputs=[dict(o,persistent=dict(o['persistent'],bundle=dict(o['persistent']['bundle'],histograms={n:h for n,h in o['persistent']['bundle']['histograms'].items() if n in names}))) for o in proto['outputs']])
    if kind=='campaign':check_campaign(value,section,case,checked,phase)
    else:check_regular(value,section,checked['outputs'][int(phase in ['changed','transition','restart'])])


def readout(root, previous, cpus):
    import psycopg
    records=[]
    # Three fresh service/database pairs per arm; real frozen scientific outputs.
    for trial in range(3):
        for fixture in ['nlo-os','large']:
            proto=prototype(previous,'candidate',fixture)
            for arm in (['previous','current'] if trial%2==0 else ['current','previous']):
                out=root/arm/'readout'/fixture/f'r{trial}';out.mkdir(parents=True,exist_ok=True)
                if (out/'complete.json').exists():
                    records.extend(json.loads((out/'requests.json').read_text()));continue
                os.environ['GAMMABOARD_SERVICE_BINARY']=str(root/arm/'bin/gammaboard')
                os.environ['GAMMABOARD_MIGRATIONS_DIR']=str(root/arm/'migrations')
                os.environ['GAMMABOARD_EXTERNAL_VERSIONS']=json.dumps(dict(gammaloop_revision='e12e44ee37abdacf695f8ae2427b37cd67f364de' if arm=='current' else '9e4021da0e00b435b9158424297514adad891a9a'))
                write(out/'prototype.json',proto)
                local=[]
                with PrivateSession(root/arm/'bin/gammaboard',out,budget=1800,offset=126,infrastructure_cpus=cpus[:2],shared_buffers='128MB') as session:
                    with psycopg.connect(session.database) as conn:
                        conn.execute('CREATE EXTENSION IF NOT EXISTS pg_stat_statements')
                        # Only the frozen previous service needs its retired tables.
                        # The current arm must exercise the actual fresh schema.
                        if arm=='previous':
                            for role in ['evaluator','sampler_aggregator']:
                                conn.execute(f'CREATE TABLE IF NOT EXISTS {role}_performance_history(id bigserial primary key,run_id int,worker_id text,metrics jsonb,rss_bytes bigint,created_at timestamptz)')
                    cases=seed(session.database,proto,[(10,0),(10,4),(50,0),(50,4)])
                    write(out/'cases.json',cases)
                    targets=[c for case in cases for c in [*case['children'],case['regular']]]
                    publish(root,arm,session,out,proto,targets,0)
                    revisions={}; limited=set()
                    for phase in ['initial','unchanged','changed','transition','restart']:
                        if phase=='changed':publish(root,arm,session,out,proto,[c for c in targets if c['live']],1)
                        if phase in ['transition','restart']:
                            with psycopg.connect(session.database) as conn:
                                conn.execute('DELETE FROM nodes')
                                conn.execute("UPDATE run_tasks SET state='completed' WHERE task->>'kind'='sample'")
                        if phase=='restart':session.db_command('stop');session.db_command('start')
                        if phase in ['initial','changed','transition']:
                            for case in cases:
                                key=(case['total'],case['active'])
                                if key in limited:continue
                                p=subprocess.run(common.pinned_command([cpus[2]],[str(root/arm/'bin/campaign_tick'),session.database,str(case['run']),str(case['task'])]),capture_output=True,text=True,timeout=300)
                                (out/f"{phase}-{key[0]}-{key[1]}-controller.log").write_text(p.stdout+p.stderr)
                                if p.returncode and 'total size of jsonb array elements exceeds' in p.stderr:
                                    limited.add(key);continue
                                p.check_returncode()
                        for repeat in range(3 if phase=='unchanged' else 1):
                            for case in cases:
                                for kind,run,task in [('campaign',case['run'],case['task']),('regular',case['regular']['run'],case['regular']['task'])]:
                                    if kind=='campaign' and (case['total'],case['active']) in limited:continue
                                    for section in ['result','observables']:
                                        key=(run,task,section)
                                        parameters=dict(section=section,phase='current',limit=256)
                                        if arm=='current' and phase in ['unchanged','restart'] and key in revisions:parameters['revision']=revisions[key]
                                        before=readout_counters(session)
                                        try:
                                            seconds,size,value=campaign_scaling.request(session.endpoint+f'/api/runs/{run}/tasks/{task}/output',parameters,timeout=600)
                                        except urllib.error.HTTPError as error:
                                            raise RuntimeError(f'{arm}/{fixture}/{phase}/{kind}/{case["total"]}/{case["active"]}/{section}: {error.read().decode()}') from error
                                        after=readout_counters(session)
                                        if value.get('resource',{}).get('revision'):revisions[key]=value['resource']['revision']
                                        verify(value,section,case,proto,phase,kind)
                                        row=dict(arm=arm,trial=trial,fixture=fixture,phase=phase,repeat=repeat,kind=kind,total=case['total'],active=case['active'],section=section,seconds=seconds,bytes=size,not_modified=bool(value.get('not_modified')),service_cpu_seconds=after['cpu']-before['cpu'],sql_delta={k:after['sql'][k]-before['sql'][k] for k in before['sql']})
                                        local.append(row)
                                        write(out/'requests.json',local)
                                        write(out/f'{phase}-{repeat}-{kind}-{case["total"]}-{case["active"]}-{section}.json',value)
                        print(f'readout {arm} {fixture} trial {trial} {phase} complete',flush=True)
                    with psycopg.connect(session.database) as conn:
                        if arm=='current':
                            write(out/'storage.json',dict(baselines=conn.execute('SELECT count(*),sum(pg_column_size(payload)) FROM campaign_observable_baselines').fetchone(),histogram_rows=conn.execute('SELECT count(*) FROM publication_histograms').fetchone()[0],sources=conn.execute('SELECT count(*) FROM campaign_observable_sources').fetchone()[0]))
                    write(out/'requests.json',local)
                write(out/'complete.json',dict(capacity_limited=list(limited),requests=len(local)))
                records.extend(local)
    write(root/'readout-results.json',records)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('root',type=Path);p.add_argument('previous',type=Path);p.add_argument('stage',choices=['micro','readout'])
    p.add_argument('--cpus',default='1,2,3')
    args=p.parse_args();cpus=list(map(int,args.cpus.split(',')))
    os.environ.update(OMP_NUM_THREADS='1',OPENBLAS_NUM_THREADS='1',MKL_NUM_THREADS='1',TOKIO_WORKER_THREADS='2')
    for k in ['GAMMABOARD_ENDPOINT','GAMMABOARD_INSTANCE','GAMMABOARD_TOKEN','PYTHONHOME']:os.environ.pop(k,None)
    globals()[args.stage](args.root.resolve(),args.previous.resolve(),cpus)

if __name__=='__main__':main()
