"""Cross-path and repeated-merge checks, independent of timed-loop assertions."""
import argparse
import json
from pathlib import Path
from benchmarks.hepkit.run import scientific,equal,MOMENTS


def frozen_inputs(root):
    from benchmarks.common import file_hash
    manifest=json.loads((root/'manifest.json').read_text())
    checked=0;failures=[]
    for name,metadata in manifest['inputs'].items():
        path=root/'inputs'/f'{name}.json'
        if not path.exists() or file_hash(path)!=metadata['sha256']:failures.append(str(path))
        checked+=1
    generated=root/'inputs-generated.json'
    if generated.exists():
        for name,expected in json.loads(generated.read_text()).items():
            path=root/'inputs'/f'{name}.json'
            if not path.exists() or file_hash(path)!=expected:failures.append(str(path))
            checked+=1
        alias=root/'inputs/unit-large.json'
        if alias.exists():
            if file_hash(alias)!=file_hash(root/'inputs/unit.json'):failures.append(str(alias))
            checked+=1
    for arm,data in manifest['arms'].items():
        for name,expected in data['binaries'].items():
            path=root/arm/'bin'/name
            if not path.exists() or file_hash(path)!=expected:failures.append(str(path))
            checked+=1
    helpers=json.loads((root/'helper-v2.json').read_text())
    for arm,expected in helpers.items():
        path=root/arm/'bin/hepkit_pipeline'
        if file_hash(path)!=expected:failures.append(str(path))
        checked+=1
    states=json.loads((root/'inputs/states.json').read_text())
    for env in states['environments'].values():
        for state in env['states'].values():
            for name,expected in state['file_sha256'].items():
                if 'logs' in Path(name).parts:continue
                path=Path(state['path'])/name
                if not path.exists() or file_hash(path)!=expected:failures.append(str(path))
                checked+=1
    (root/'integrity-final.json').write_text(json.dumps(dict(checked=checked,failures=failures),indent=2)+'\n')
    assert not failures,failures


def verify(root):
    from benchmarks.common import file_hash
    checks=[]
    cpu_issues=[]
    input_hashes={}
    for arm in ['main','candidate']:
        for p in [*(root/arm/'micro').glob('*-native-full-b*-r*.json'),
                  *(root/arm/'synthetic').glob('*-full-b*-r*.json')]:
            if p.name.endswith(('.prepared.json','.usage.json')):continue
            full=json.loads(p.read_text())
            values=p.with_name(p.name.replace('-full-','-values-'))
            if values.exists():
                vector=scientific(json.loads(values.read_text())['reference'])
                reference=scientific(full['reference'])
                equal(vector,{k:v for k,v in reference.items() if k.startswith('component/') or k=='projection'},p.name)
                checks.append(str(values.relative_to(root)))
            binary=p.with_name(p.name.replace('-native-','-binary-'))
            if binary != p and binary.exists():
                equal(scientific(full['reference']),scientific(json.loads(binary.read_text())['reference']),binary.name)
                checks.append(str(binary.relative_to(root)))
            reference=scientific(full['reference']);merged=scientific(full['merged']);n=max(6,full['calls'])
            for k,v in reference.items():
                if k.startswith('component/') or k=='projection':
                    equal({f:x*n for f,x in v.items()},merged[k],f'{p.name}/{k}')
                elif k.startswith('histogram/'):
                    equal(v['sample_count']*n,merged[k]['sample_count'],k)
                    for b,c in zip(v['bins'],merged[k]['bins']):
                        for field in ['entry_count','sum_weights','sum_weights_squared']:
                            equal(b[field]*n,c[field],f'{p.name}/{k}/{field}')
            checks.append(str(p.relative_to(root))+' merged')
    for p in [p for phase in ['pipeline','followup','pilot-scaling']
              for p in root.glob(f'*/{phase}/trial-*/measurement.json')]:
        cleanup=json.loads((p.parent/'cleanup.json').read_text())
        assert cleanup['clean'] and not cleanup['errors'],str(p)
        assert not Path(cleanup['runtime_directory']).exists(),str(p)
        row=json.loads(p.read_text())
        fixture=row['fixture']
        if fixture not in input_hashes:input_hashes[fixture]=file_hash(root/'inputs'/f'{fixture}.json')
        if not row['process_cpu']['valid']:
            cpu_issues.append(dict(trial=str(p.parent.relative_to(root)),workers=[w for w in row['process_cpu']['workers'] if not w['monotonic'] or w['cpu_seconds']<0],action='Omit affected role CPU from summaries; retain task timing, packet counts and raw process samples.'))
        for diagnostic in row['sampler_diagnostics']:
            if not diagnostic:continue
            assert diagnostic.get('sha256')==input_hashes[fixture],(p,'replay input hash differs')
            if diagnostic.get('position')==row['samples']:
                if row['window']:assert diagnostic['returned']==row['samples'] and not diagnostic['pending'],str(p)
        if row.get('checkpoint',0):
            events=json.loads((p.parent/'checkpoint-events.json').read_text())
            assert all(not e['status'].get('error') for e in events),str(p)
            saved=[e['status'] for e in events if e['status']['state']=='saved']
            periodic=[e['saved_samples'] for e in saved if e['trigger']=='periodic']
            assert periodic==list(range(row['checkpoint'],row['samples'],row['checkpoint'])),(p,periodic)
            assert saved[0]['saved_samples']==0 and saved[-1]['saved_samples']==row['samples'],str(p)
            checks.append(str(p.relative_to(root))+' checkpoint boundaries')
        checks.append(str(p.relative_to(root))+' cleanup and accounting')
    for phase, pattern in [('database','*/measurement.json'),
                           ('storage','r*/measurements.json'),
                           ('readout','*/r*/complete.json')]:
        for p in root.glob(f'*/{phase}/{pattern}'):
            cleanup=json.loads((p.parent/'cleanup.json').read_text())
            assert cleanup['clean'] and not cleanup['errors'],str(p)
            assert not Path(cleanup['runtime_directory']).exists(),str(p)
            checks.append(str(p.relative_to(root))+' cleanup')
    output=dict(checks=len(checks),items=checks,relative_tolerance=2e-9,absolute_tolerance=1e-24,cpu_issues=cpu_issues)
    (root/'verification.json').write_text(json.dumps(output,indent=2)+'\n')
    (root/'cpu-audit.json').write_text(json.dumps(cpu_issues,indent=2)+'\n')
    print(len(checks),'checks passed;',len(cpu_issues),'trials have excluded CPU counters')
    if (root/'followup-complete.json').exists() and (root/'readout-complete.json').exists():
        frozen_inputs(root)


if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('root',type=Path);a=p.parse_args();verify(a.root.resolve())
