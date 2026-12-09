"""Packet, CPU and sampled process-memory summaries from completed trials."""
import csv
from datetime import datetime
import json
from pathlib import Path
import statistics


def quantile(values,p):
    values=sorted(values)
    if not values:return None
    at=(len(values)-1)*p;lo=int(at);hi=min(lo+1,len(values)-1)
    return values[lo]+(values[hi]-values[lo])*(at-lo)


def summarize(root):
    rows=[]
    for arm in ['main','candidate']:
        for phase in ['pipeline','followup']:
            for file in (root/arm/phase).glob('trial-*/measurement.json'):
                m=json.loads(file.read_text());task=json.loads((file.parent/'task.json').read_text())
                packets=[p for p in json.loads((file.parent/'packets.json').read_text()) if p['task_id']==int(task['id'])]
                assert len({p['id'] for p in packets})==len(packets),str(file)
                assert sum(p['batch_size'] for p in packets)==m['samples'],str(file)
                durations=[(datetime.fromisoformat(p['completed_at'])-datetime.fromisoformat(p['claimed_at'])).total_seconds() for p in packets if p['claimed_at'] and p['completed_at']]
                assert len(durations)==len(packets) and min(durations)>=0,str(file)
                values=dict(arm=arm,phase=phase,case=m['case'],repeat=m['repeat'],samples=m['samples'],packets=len(packets),
                            min_batch_size=min(p['batch_size'] for p in packets),max_batch_size=max(p['batch_size'] for p in packets),packets_at_most_8_samples=sum(p['batch_size']<=8 for p in packets),
                            sampler_generate_calls=max((d.get('calls',0) for d in m['sampler_diagnostics'] if d),default=0),
                            feedback_calls=max((d.get('feedback_calls',0) for d in m['sampler_diagnostics'] if d),default=0),
                            nominal_evaluator_core_seconds=m['workers']*m['task_seconds'],allocated_all_worker_core_seconds=m['allocated_core_seconds'])
                for label,p in [('p50',.5),('p95',.95),('p99',.99)]:
                    values['batch_size_'+label]=quantile([x['batch_size'] for x in packets],p)
                    values['claim_to_complete_ms_'+label]=quantile(durations,p)*1000
                for role in ['sampler','evaluator','service','database']:
                    workers=[w for w in m['process_cpu']['workers'] if w['role']==role]
                    values[role+'_cpu_seconds']=sum(w['cpu_seconds'] for w in workers) if workers and all(w['monotonic'] and w['cpu_seconds']>=0 for w in workers) else None
                    values[role+'_sampled_peak_process_rss_bytes']=0
                start=datetime.fromisoformat(task['started_at']).timestamp();end=datetime.fromisoformat(task['completed_at']).timestamp()
                created=min(datetime.fromisoformat(p['created_at']).timestamp() for p in packets)
                first=min(datetime.fromisoformat(p['completed_at']).timestamp() for p in packets)
                last=max(datetime.fromisoformat(p['completed_at']).timestamp() for p in packets)
                values.update(before_first_packet_seconds=created-start,
                              first_packet_completion_seconds=first-created,
                              remaining_packet_span_seconds=last-first,
                              after_last_packet_seconds=end-last)
                def largest_process(p):return max([p['rss_bytes'],*[largest_process(c) for c in p['children']]])
                for line in (file.parent/'process-usage.jsonl').read_text().splitlines():
                    p=json.loads(line)
                    if start<=p['observed_at']<=end:
                        key=p['role']+'_sampled_peak_process_rss_bytes'
                        values[key]=max(values[key],largest_process(p))
                rows.append(values)
    (root/'packet-summary.json').write_text(json.dumps(rows,indent=2)+'\n')
    if rows:
        with (root/'packet-summary.csv').open('w') as f:
            writer=csv.DictWriter(f,fieldnames=list(rows[0]));writer.writeheader();writer.writerows(rows)
    return rows


if __name__=='__main__':
    import argparse
    p=argparse.ArgumentParser();p.add_argument('root',type=Path);a=p.parse_args();print(len(summarize(a.root.resolve())),'trials verified')
