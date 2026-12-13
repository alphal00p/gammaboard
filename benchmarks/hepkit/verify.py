"""Checks on finished trials: clean teardown, replay input hash and checkpoint boundaries."""
import json


def verify(root):
    from benchmarks.common import file_hash
    checks=[]
    cpu_issues=[]
    input_hashes={}
    for p in root.glob('*/pipeline/trial-*/measurement.json'):
        cleanup=json.loads((p.parent/'cleanup.json').read_text())
        assert cleanup['clean'] and not cleanup['errors'] and not cleanup['retained'],str(p)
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
    output=dict(checks=len(checks),items=checks,cpu_issues=cpu_issues)
    (root/'verification.json').write_text(json.dumps(output,indent=2)+'\n')
    (root/'cpu-audit.json').write_text(json.dumps(cpu_issues,indent=2)+'\n')
    print(len(checks),'checks passed;',len(cpu_issues),'trials have excluded CPU counters')
