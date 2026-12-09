"""Locate the tiny stratified NLO bin discrepancy using ordinary evaluator calls."""
import json
import math
import os
from pathlib import Path
import signal
import struct
import subprocess
from benchmarks import common
from benchmarks.hepkit.run import environment
from benchmarks.hepkit.wire import send,receive


def run(root,cpus):
    if (root/'evaluation-audit-external.json').exists():
        print('Separate evaluator audit deferred to the ongoing upstream investigation.',flush=True)
        return
    out=root/'cancellation-audit';out.mkdir(exist_ok=True)
    points=json.loads((root/'inputs/nlo-os.json').read_text())['samples']
    index_candidates=list(range(1,len(points),4))
    results={}
    for arm in ['main','candidate']:
        target=out/f'{arm}.json'
        if target.exists():results[arm]=json.loads(target.read_text());continue
        environment(root,arm)
        params=json.loads((root/arm/'nlo-os.json').read_text());params.pop('kind')
        with (out/f'{arm}.log').open('w') as log:
            p=subprocess.Popen(common.pinned_command([cpus[3]],[str(root/arm/'bin/gammaloop_process')]),stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=log,start_new_session=True)
            def timeout(*_):raise TimeoutError('cancellation audit timeout')
            old=signal.signal(signal.SIGALRM,timeout);signal.alarm(600)
            try:
                send(p,1,'initialize',dict(protocol='gammaboard-jsonrpc-v10',role='evaluator',args=params))
                init,_=receive(p,1);weighted=init['evaluation_protocol'] in ('gammaboard-evaluation-v2', 'gammaboard-evaluation-v3');ident=1
                def evaluate(indices,full):
                    nonlocal ident
                    ps=[points[i] for i in indices]
                    ds=[x for q in ps for x in q['discrete']];xs=[x for q in ps for x in q['continuous']]
                    binary=struct.pack('<'+'q'*len(ds),*ds)+struct.pack('<'+'d'*len(xs),*xs)
                    request=dict(nr_samples=len(ps),outputs=dict(components=['real','imag'],observables=full,details=False,diagnostics=False),encoding='json')
                    if full and weighted:
                        request['observable_weights']=True;binary+=struct.pack('<'+'d'*len(ps),*[4*q['sampler_weight'] for q in ps])
                    ident+=1;send(p,ident,'evaluate',request,binary);value,_=receive(p,ident)
                    return value['samples']
                centers=[(1.,0.),(-1.,0.),(0.,1.),(0.,-1.)]
                matched=[]
                for start in range(0,len(index_candidates),128):
                    indices=index_candidates[start:start+128]
                    for index,sample in zip(indices,evaluate(indices,False)):
                        # Match the production classifier's hypot distance,
                        # including its stable first-centre tie breaking.
                        vs=sample['values'];actual=min(range(4),key=lambda k:math.hypot(*(v-c for v,c in zip(vs,centers[k]))))
                        if actual==1:matched.append(index)
                contributions=[]
                for start in range(0,len(matched),32):
                    indices=matched[start:start+32]
                    for index,sample in zip(indices,evaluate(indices,True)):
                        if weighted:
                            c=sample['observable_sample'];names=sorted(c['definition']['settings']['observables']);which=names.index('top_log_pt')
                            h=next((h for h in c['sample']['histograms'] if h['observable_index']==which),None)
                            b=next((b for b in h['bins'] if b['index']==14),None) if h else None
                            weight=b['weight']*.25 if b else 0.;entries=b['entry_count'] if b else 0
                        else:
                            b=sample['observables']['histograms']['top_log_pt']['bins'][14]
                            weight=b['sum_weights']*points[index]['sampler_weight'];entries=b['entry_count']
                        if weight or entries:contributions.append(dict(index=index,values=sample['values'],conditional_bin_weight=weight,entries=entries,point=points[index]))
                p.stdin.close();p.wait(timeout=10);assert p.returncode==0
                results[arm]=dict(proposal_candidates=len(index_candidates),matched_indices=matched,contributions=contributions)
                common.write_json(target,results[arm])
            finally:
                signal.alarm(0);signal.signal(signal.SIGALRM,old)
                if p.poll() is None:os.killpg(p.pid,signal.SIGKILL);p.wait()
    common.write_json(out/'comparison.json',results)
    print('Cancellation audit complete:',{a:v['contributions'] for a,v in results.items()},flush=True)


if __name__=='__main__':
    import argparse
    p=argparse.ArgumentParser();p.add_argument('root',type=Path);a=p.parse_args();root=a.root.resolve()
    run(root,json.loads((root/'manifest.json').read_text())['cpus'])
