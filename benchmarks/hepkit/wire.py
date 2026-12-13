"""Direct production-wire byte counts; not used as a transport latency benchmark."""
import itertools
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import time
from gammaboard_process import Domain, EvaluationRequest
from gammaboard_process.evaluation import EvaluationDecoder
from benchmarks import common
from benchmarks.hepkit.run import environment


def send(p,ident,method,params,binary=b''):
    body=json.dumps(dict(jsonrpc='2.0',id=ident,method=method,params=params),separators=(',',':')).encode()
    header=f'Content-Length: {len(body)}\r\nBinary-Length: {len(binary)}\r\n\r\n'.encode()
    p.stdin.write(header+body+binary);p.stdin.flush()
    return len(header)+len(body)+len(binary)


def receive(p,ident,binary=False):
    """The result and its byte counts; with binary, the result is (json, binary block)."""
    while True:
        headers={};header_bytes=0
        while True:
            line=p.stdout.readline();header_bytes+=len(line)
            if not line:raise RuntimeError('worker exited before response')
            if not line.strip():break
            k,v=line.decode().split(':',1);headers[k.lower()]=int(v)
        body=p.stdout.read(headers['content-length']);block=p.stdout.read(headers.get('binary-length',0))
        value=json.loads(body)
        if value.get('id')!=ident:continue
        if 'error' in value:raise RuntimeError(value['error'])
        assert len(block)==headers.get('binary-length',0)
        return (value['result'],block) if binary else value['result'],dict(header_bytes=header_bytes,json_bytes=len(body),binary_bytes=len(block))


def run(root,cpus):
    for fixture in ['lo-gl0','nlo-os']:
        for arm in ['main','candidate']:
            environment(root,arm)
            out=root/arm/'wire';out.mkdir(exist_ok=True)
            target=out/f'{fixture}.json'
            if target.exists():continue
            params=json.loads((root/arm/f'{fixture}.json').read_text());params.pop('kind')
            points=json.loads((root/'inputs'/f'{fixture}.json').read_text())['samples'][:1024]
            ds=[x for p in points for x in p['discrete']];xs=[x for p in points for x in p['continuous']]
            payload=struct.pack('<'+'q'*len(ds),*ds)+struct.pack('<'+'d'*len(xs),*xs)
            offsets=lambda k:[0,*itertools.accumulate(len(p[k]) for p in points)]
            def expired(*_):raise TimeoutError('wire diagnostic timeout')
            previous=signal.signal(signal.SIGALRM,expired);signal.alarm(180)
            with target.with_suffix('.log').open('w') as log:
                p=subprocess.Popen(common.pinned_command([cpus[3]],[str(root/arm/'bin/gammaloop_process')]),stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=log,start_new_session=True)
                try:
                    send(p,1,'initialize',dict(protocol='gammaboard-jsonrpc-v10',role='evaluator',args=params))
                    init,initial_bytes=receive(p,1)
                    # Contract v4 is binary only; earlier arms negotiate an encoding.
                    encodings=init.get('evaluation_encodings')
                    encoding=next(e for e in encodings if e!='json') if encodings else None
                    selected=dict(encoding=encoding) if encodings else {}
                    weighted=init['evaluation_protocol'] in ('gammaboard-evaluation-v2', 'gammaboard-evaluation-v3', 'gammaboard-evaluation-v4')
                    weights=struct.pack('<'+'d'*len(points),*(p['sampler_weight'] for p in points))
                    discrete_width,continuous_width=Domain.from_dict(init['descriptor']['domain']).fixed_widths()
                    rows=[]
                    for ident,(full,repeat) in enumerate([(False,0),(False,1),(True,0),(True,1)],2):
                        request=dict(nr_samples=len(points),outputs=dict(components=['real','imag'],observables=full,details=full,diagnostics=full),**selected)
                        if discrete_width is None:request['xs_discrete_offsets']=offsets('discrete')
                        if continuous_width is None:request['xs_continuous_offsets']=offsets('continuous')
                        if weighted and full:request['observable_weights']=True
                        sent=send(p,ident,'evaluate',request,payload+(weights if weighted and full else b''));response,counts=receive(p,ident)
                        rows.append(dict(full=full,repeat=repeat,input_bytes=sent,**counts,schema_bytes=len(json.dumps(response.get('observable_schema')).encode()) if response.get('observable_schema') else 0))
                    small=points[:16];small_ds=[x for q in small for x in q['discrete']];small_xs=[x for q in small for x in q['continuous']]
                    body=struct.pack('<'+'q'*len(small_ds),*small_ds)+struct.pack('<'+'d'*len(small_xs),*small_xs)
                    outputs=dict(components=['real','imag'],observables=False,details=False,diagnostics=True)
                    send(p,6,'evaluate',dict(nr_samples=len(small),outputs=outputs,**({'encoding':'json'} if encodings else {})),body)
                    diagnostic,_=receive(p,6,binary=not encodings)
                    samples=diagnostic['samples'] if encodings else EvaluationDecoder().decode(*diagnostic,EvaluationRequest(**outputs),len(small))
                    assert all(s.get('observables') is None and s.get('observable_sample') is None for s in samples)
                    counters={k:sum(s['diagnostics'].get(k,0) for s in samples) for k in ['count_total','total_generated_events','total_accepted_events']}
                    p.stdin.close();p.wait(timeout=10);assert p.returncode==0
                    common.write_json(target,dict(protocol=init['evaluation_protocol'],encoding=encoding,initialization=initial_bytes,samples=len(points),responses=rows,values_only_diagnostic=counters))
                finally:
                    signal.alarm(0);signal.signal(signal.SIGALRM,previous)
                    if p.poll() is None:os.killpg(p.pid,signal.SIGKILL);p.wait()
