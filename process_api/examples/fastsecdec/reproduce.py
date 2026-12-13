#!/usr/bin/env python3
"""Own one isolated GammaBoard instance; emit portable result archives and evidence."""
import argparse
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import socket
from string import Template
import subprocess
import sys
import time
import tomllib

PACKAGE = Path(__file__).resolve().parent
ROOT = PACKAGE.parents[2]
COMPONENTS = ['eps_m2', 'eps_m1', 'eps_0']


def references():
    # Independent expansions; numerical results are never used as reference values.
    gamma = 0.577215664901532860606512090082402431
    return {'triangle': [-1., gamma, math.pi**2/12-gamma**2/2],
            'mixed': [1., -2*math.log(2), math.log(2)**2+math.pi**2/6]}


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False)+'\n')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def command(argv, *, timeout=180, env=None):
    p = subprocess.run(list(map(str, argv)), capture_output=True, text=True,
                       timeout=timeout, env=env)
    if p.returncode:
        raise RuntimeError(f'{argv[0]} exited {p.returncode}:\n{p.stdout}\n{p.stderr}')
    return p.stdout


def available_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def points_for(descriptor):
    domain = descriptor['domain']
    if 'rectangular' in domain:
        shape = domain['rectangular']
        widths = [shape['continuous_dims']]*shape['discrete_cardinalities'][0]
    else:
        widths = [b['domain']['rectangular']['continuous_dims']
                  for b in domain['discrete']['branches']]
    return [dict(discrete=[s], continuous=[.2+.13*j+.01*k for j in range(widths[s])])
            for k, s in enumerate(list(reversed(range(len(widths))))+list(range(len(widths))))]


def assess(measurements, expected):
    if {m['component'] for m in measurements} != set(COMPONENTS):
        raise ValueError('missing or unexpected Laurent coefficients')
    rows = []
    for m in measurements:
        ref = expected[COMPONENTS.index(m['component'])]
        value, error = m['value'], m['uncertainty']
        if not all(math.isfinite(x) for x in [value, error]) or error < 0:
            raise ValueError('invalid numerical estimate or uncertainty')
        residual = value-ref
        passed = abs(residual) <= max(6*error, 2e-12)
        rows.append(dict(component=m['component'], value=value, uncertainty=error,
                         reference=ref, pull=residual/error if error else None, passed=passed))
    return rows


def run(args):
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    if any(out.iterdir()):
        raise ValueError(f'output must be empty: {out}')
    worker = args.worker.resolve()
    gb = args.gb.resolve()
    service = gb.with_name('gammaboard')
    for binary in [worker, gb, service]:
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise ValueError(f'missing executable: {binary}')
    if os.geteuid() == 0:
        raise ValueError('run as a non-root user; managed PostgreSQL rejects root')
    if not shutil.which('pg_ctl'):
        raise ValueError('PostgreSQL binaries (pg_ctl/initdb) must be on PATH')
    runtime = out/'.runtime'
    runtime.mkdir()
    api, database = available_port(), available_port()
    while api == database:
        database = available_port()
    instance = out/'instance.toml'
    instance.write_text(f'''name = "fastsecdec-reproduction"
[paths]
state_dir = "./.runtime/control"
log_dir = "./logs"
temp_dir = "./.runtime/tmp"
template_dir = {json.dumps(str(ROOT/'resources/templates'))}
resource_roots = [{json.dumps(str(out))}]
[database]
mode = "managed"
host = "127.0.0.1"
port = {database}
name = "fastsecdec_reproduction"
user = "postgres"
data_dir = "./.runtime/postgres"
socket_dir = "./.runtime/socket"
[server]
host = "127.0.0.1"
api_port = {api}
dashboard_dir = {json.dumps(str(ROOT/'dashboard/build'))}
allow_loopback_origins = true
''')
    env = dict(os.environ, GAMMABOARD_SERVICE_BINARY=str(service))

    def cli(*parts):
        return json.loads(command([gb, '--instance', instance, '--json', *parts], env=env))

    manifest = dict(format_version=1, started_utc=time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
                    platform=platform.platform(), python=sys.version, samples=args.samples,
                    seed=args.seed, modes=args.modes, worker_sha256=digest(worker),
                    service_sha256=digest(service), client_sha256=digest(gb),
                    adapter_lock_sha256=digest(PACKAGE/'Cargo.lock'),
                    gammaboard_lock_sha256=digest(ROOT/'Cargo.lock'),
                    fastsecdec_revision=tomllib.loads((PACKAGE/'Cargo.toml').read_text())['dependencies']['fastsecdec']['rev'],
                    postgresql=command(['pg_ctl','--version']).strip(),
                    numpy=command([sys.executable,'-c','import numpy; print(numpy.__version__)']).strip())
    try:
        manifest['source_revision'] = command(['git','-C',ROOT,'rev-parse','HEAD']).strip()
        manifest['source_changes'] = command(['git','-C',ROOT,'status','--porcelain']).splitlines()
    except (RuntimeError, FileNotFoundError):
        manifest['source_revision'] = os.environ.get('GAMMABOARD_SOURCE_REVISION', 'source archive')
    # Source hashes remain authoritative even before a paper release is committed.
    relevant = [ROOT/'Cargo.toml', ROOT/'Cargo.lock', ROOT/'build.rs']
    for folder in ['src','crates/gb/src','migrations','resources/templates','process_api/python/src',
                   'process_api/python/native','process_api/rust/src','process_api/examples/rust_gammaloop/src','process_api/examples/fastsecdec/src']:
        relevant.extend(p for p in (ROOT/folder).rglob('*') if p.is_file() and '__pycache__' not in p.parts and p.suffix != '.so')
    relevant.extend([ROOT/'process_api/python/Cargo.toml', ROOT/'process_api/python/Cargo.lock',
                     PACKAGE/'Cargo.toml', PACKAGE/'Cargo.lock', PACKAGE/'reproduce.py', PACKAGE/'run.toml.in',
                     ROOT/'process_api/check_evaluator.py', ROOT/'process_api/check_common.py'])
    manifest['source_sha256'] = {str(p.relative_to(ROOT)): digest(p) for p in sorted(set(relevant))}
    write_json(out/'provenance.json', manifest)
    summary = dict(format_version=1, passed=False, runs=[])
    started = False
    try:
        write_json(out/'startup.json', cli('start','--api-only','--workers','3','--wait'))
        started = True
        manifest['service_build'] = cli('build-info','--server')
        for label, prepare in [('triangle','prepare'),('mixed','prepare-dimension-fixture')]:
            artifact = out/f'{label}.fsd'
            info = json.loads(command([worker,prepare,artifact]))
            write_json(out/f'{label}.artifact.json',info)
            manifest.setdefault('artifacts',{})[label] = dict(sha256=digest(artifact), content_id=info['metadata']['content_id'])
            for mode in args.modes:
                name = f'fastsecdec-{label}-{mode}'
                init = dict(artifact=str(artifact),coordinate_mode=mode)
                # Descriptor layout is part of the mode's contract.
                descriptor = json.loads(json.dumps(info['descriptor']))
                if mode == 'explicit':
                    dims = info['metadata']['sector_dimensions']
                    descriptor['domain'] = {'discrete':{'axis_label':'sector','axis_role':'integrand','branches':[
                        {'index':i,'domain':{'rectangular':{'discrete_cardinalities':[], 'continuous_dims':d}}}
                        for i,d in enumerate(dims)]}}
                write_json(out/f'{name}.args.json',init)
                write_json(out/f'{name}.points.json',points_for(descriptor))
                check = command([sys.executable,ROOT/'process_api/check_evaluator.py',
                    '--command',json.dumps([str(worker)]),'--cwd',out,
                    '--init-args','@'+str(out/f'{name}.args.json'),
                    '--points',out/f'{name}.points.json','--rtol','2e-12','--atol','2e-12','--json'])
                (out/f'{name}.checker.json').write_text(check)
                expected = references()[label]
                ref = '{ '+', '.join(f'{k} = {v}' for k,v in zip(COMPONENTS,expected))+' }'
                card = out/f'{name}.toml'
                card.write_text(Template((PACKAGE/'run.toml.in').read_text()).substitute(
                    name=json.dumps(name),reference=ref,worker=json.dumps(str(worker)),cwd=json.dumps(str(out)),
                    artifact=json.dumps(str(artifact)),mode=json.dumps(mode),samples=args.samples,
                    seed=args.seed+(mode=='explicit')))
                created = cli('run','create',card,'--start','--max-evaluators','2','--timeout','60s')
                rid = created['created']['run_id']
                cli('run','wait',rid,'--until','completed','--timeout','5m')
                result = cli('run','results',rid)
                write_json(out/f'{name}.results.json',result)
                cli('run','export',rid,'--kind','results','--output',out/f'{name}.archive.json')
                rows = next(t['measurement']['results'] for t in result['tasks'] if t.get('measurement'))
                if not all(m['sample_count']==args.samples for m in rows):
                    raise ValueError('unexpected accepted sample count')
                assessed = assess(rows,expected)
                entry = dict(case=label,coordinate_mode=mode,run_id=rid,samples=args.samples,
                             domain=result['run']['domain'],coefficients=assessed,
                             failed_batches=result['run']['failed_batches'])
                summary['runs'].append(entry)
                write_json(out/'summary.json',summary)
                if entry['failed_batches'] or not all(m['passed'] for m in assessed):
                    raise ValueError(f'{name}: numerical validation failed; see summary.json')
                print(f'{name}: {args.samples} samples; all coefficients agree with analytic references',flush=True)
        summary['passed'] = True
    finally:
        write_json(out/'provenance.json',manifest)
        cleanup = dict(stopped=False, retained=True)
        # Startup may have partially succeeded even when it returned an error.
        if started or (runtime/'control/status.json').exists():
            try:
                cli('stop','--timeout','60s')
                deadline = time.monotonic()+45
                while time.monotonic()<deadline:
                    receipt = runtime/'control/status.json'
                    if receipt.exists() and json.loads(receipt.read_text()).get('state')=='stopped':
                        cleanup['stopped']=True
                        break
                    time.sleep(.2)
                if not cleanup['stopped']:
                    raise RuntimeError('service shutdown was not confirmed')
                if summary['passed'] and not args.keep_instance:
                    shutil.rmtree(runtime)
                    cleanup['retained']=False
            finally:
                summary['passed'] = summary['passed'] and cleanup['stopped']
                summary['cleanup'] = cleanup
                write_json(out/'summary.json',summary)
                write_json(out/'cleanup.json',cleanup)
        else:
            # No control service was started, but initdb/pg_ctl may have succeeded.
            if (runtime/'postgres/postmaster.pid').exists():
                command(['pg_ctl','-D',runtime/'postgres','stop','-m','fast'])
            cleanup['stopped'] = True
            summary['cleanup'] = cleanup
            write_json(out/'summary.json',summary)
            write_json(out/'cleanup.json',cleanup)
    with (out/'coefficients.csv').open('w',newline='') as f:
        fields=['case','coordinate_mode','component','value','uncertainty','reference','pull','passed']
        writer=csv.DictWriter(f,fieldnames=fields); writer.writeheader()
        for r in summary['runs']:
            for c in r['coefficients']:
                writer.writerow(dict(case=r['case'],coordinate_mode=r['coordinate_mode'],**c))
    print(f'Results: {out}',flush=True)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--output',type=Path,required=True)
    p.add_argument('--samples',type=int,default=1048576)
    p.add_argument('--mode',choices=['both','padded','explicit'],default='both')
    p.add_argument('--seed',type=int,default=20261203)
    p.add_argument('--keep-instance',action='store_true')
    p.add_argument('--worker',type=Path,default=Path(os.environ.get('FASTSECDEC_WORKER',PACKAGE/'target/adapter/release/fastsecdec-worker')))
    p.add_argument('--gb',type=Path,default=Path(os.environ.get('FASTSECDEC_GB',PACKAGE/'target/service/release/gb')))
    args=p.parse_args()
    if args.samples<1024 or args.seed<0:
        p.error('samples must be >=1024 and seed must be nonnegative')
    args.modes=['padded','explicit'] if args.mode=='both' else [args.mode]
    run(args)


if __name__=='__main__':
    main()
