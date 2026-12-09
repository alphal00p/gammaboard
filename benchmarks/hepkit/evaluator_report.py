"""Complete evaluator-screen tables, with paired ratios and retained uncertainty."""
import csv
import json
from pathlib import Path
import statistics as stats


def median(values):return stats.median(values)


def build(root):
    from benchmarks.hepkit.setup import version_label
    groups={};pairs=[]
    for p in (root/'main/micro').glob('*-b*-r*.json'):
        if p.name.endswith(('.prepared.json','.usage.json')):continue
        other=root/'candidate/micro'/p.name
        if not other.exists():continue
        a=json.loads(p.read_text());b=json.loads(other.read_text())
        key,repeat=p.stem.rsplit('-r',1)
        row=dict(case=key,repeat=int(repeat),batch=a['batch'],full=a['full'],
                 main_seconds=median(a['seconds']),candidate_seconds=median(b['seconds']))
        row['speedup']=row['main_seconds']/row['candidate_seconds']
        for arm,v in [('main',a),('candidate',b)]:
            for field in ['initialization_seconds','first_seconds','first_encode_seconds','queue_bytes','schema_bytes','snapshot_seconds','snapshot_serialize_seconds','snapshot_bytes']:
                row[arm+'_'+field]=v[field]
            for field in ['encode','decode','merge']:
                row[arm+'_'+field+'_seconds']=median(c[field+'_seconds'] for c in v['codecs'])
            for selected in v['selected_outputs']:
                row[arm+('_selected_observables_seconds' if selected['observables'] else '_selected_values_seconds')]=selected['seconds']
        pairs.append(row);groups.setdefault(key,[]).append(row)
    summary=[]
    for key,rows in sorted(groups.items()):
        r=dict(case=key,pairs=len(rows),batch=rows[0]['batch'],full=rows[0]['full'])
        for field in rows[0]:
            if field not in ['case','repeat','batch','full']:
                r[field]=median(x[field] for x in rows)
        r['speedup_min']=min(x['speedup'] for x in rows);r['speedup_max']=max(x['speedup'] for x in rows)
        r['regression_screen']=r['speedup']<1/1.05
        r['all_pairs_slower']=all(x['speedup']<1 for x in rows)
        summary.append(r)
    for name,rows in [('evaluator-pairs',pairs),('evaluator-summary',summary)]:
        (root/f'{name}.json').write_text(json.dumps(rows,indent=2)+'\n')
        if rows:
            with (root/f'{name}.csv').open('w') as f:
                w=csv.DictWriter(f,fieldnames=list(rows[0]));w.writeheader();w.writerows(rows)
    complete=(root/'micro-complete.json').exists()
    lines=['# '+('Completed' if complete else 'Partial')+' evaluator and result-codec screen','',
           f"{len(summary)} conditions currently have {len(pairs)} main/migration pairs in total; the target is three pairs per condition. Each process records three warmed batch calls; the batch-call median is the observation used in the paired comparison. Metadata targets six process pairs per fixture. Synthetic controls, database throughput and complete-task results are separate stages.",'',
           version_label(root)+', release builds with GammaLoop and Symbolica. NLO is **GL02 only**, selected by `graph_groups = [1]`, with all four channels. Both versions replay identical coordinates, discrete choices and weights.','',
           '## Results at a glance','',
           'At batch size 1,024, the warmed **full-output** path gives the following paired throughput ratios. These are evaluator-plus-worker-reduction measurements, without the database. A ratio above 1 favors the migration.','',
           '| Fixture / execution | Main batch (ms) | Migration batch (ms) | Median paired speedup | Paired range |','|---|---:|---:|---:|---:|']
    headlines=[]
    for r in summary:
        if r['full'] and r['batch']==1024:
            label=r['case'].removesuffix('-full-b1024')
            lines.append(f"| {label} | {r['main_seconds']*1000:.2f} | {r['candidate_seconds']*1000:.2f} | {r['speedup']:.3f}× | {r['speedup_min']:.3f}–{r['speedup_max']:.3f} |")
            headlines.append((label,r['speedup'],r['speedup_min'],r['speedup_max']))
    merge_ratios=[r['candidate_merge_seconds']/r['main_merge_seconds'] for r in summary if r['full'] and r['batch']==1024]
    merge_note=(f"At batch size 1,024, full-result receiver merge cost is {min(merge_ratios):.2f}–{max(merge_ratios):.2f}× main across these conditions (lower is better). These isolated costs must be assessed alongside database and complete-task throughput." if merge_ratios else 'Receiver measurements are pending.')
    lines+=['','Small differences need to be assessed against the observed spread. The tables retain every pair rather than selecting the fastest run. Values-only and full-output requests are shown separately below.','',
            merge_note,'',
            '## Metadata discovery and evaluator initialization','',
            'Metadata lookup uses the application’s descriptor-discovery path in a fresh process. The second lookup in that same process is also recorded. Filesystem caches are warm and are never flushed. Initialization below is a **full evaluator build**, a separate operation that still loads the physics state.','',
            'The metadata measurements use the native GammaLoop configuration. The process-evaluator cases use the normal worker initialization protocol; this table does not claim a cheap metadata-only process RPC.','',
            '| Fixture | Pairs | Metadata main (ms) | Migration (ms) | Median paired speedup | Warm same-process main → migration (ms) |','|---|---:|---:|---:|---:|---:|']
    for fixture in ['lo-gl0','lo-gl1','gg-hhh','nlo-os']:
        rows=[]
        for i in range(6):
            files=[root/arm/'micro'/f'{fixture}-metadata-r{i}.json' for arm in ['main','candidate']]
            if all(p.exists() for p in files):rows.append([json.loads(p.read_text()) for p in files])
        if not rows:continue
        a,b=[median(r[j]['seconds'] for r in rows) for j in [0,1]]
        wa,wb=[median(r[j]['warm_seconds'] for r in rows)*1000 for j in [0,1]]
        ratio=median(r[0]['seconds']/r[1]['seconds'] for r in rows)
        lines.append(f'| {fixture} | {len(rows)} | {a*1000:.3f} | {b*1000:.3f} | {ratio:.1f}× | {wa:.4f} → {wb:.4f} |')
    lines+=['','The final three metadata pairs also record exact process CPU and peak RSS via `wait4`. These cover the complete helper lifetime (including both descriptor lookups and process startup), rather than only the first timed lookup. Peak RSS is a process high-water mark, not whole-host memory.','',
            '| Fixture | CPU pairs | CPU main → migration (ms) | Peak RSS main → migration (MiB) |','|---|---:|---:|---:|']
    for fixture in ['lo-gl0','lo-gl1','gg-hhh','nlo-os']:
        rs=[]
        for repeat in range(6):
            files=[root/arm/'micro'/f'{fixture}-metadata-r{repeat}.usage.json' for arm in ['main','candidate']]
            if all(p.exists() for p in files):rs.append([json.loads(p.read_text()) for p in files])
        if rs:
            cpu=[median(r[j]['user_seconds']+r[j]['system_seconds'] for r in rs)*1000 for j in [0,1]]
            rss=[median(r[j]['peak_rss_bytes'] for r in rs)/1024**2 for j in [0,1]]
            lines.append(f'| {fixture} | {len(rs)} | {cpu[0]:.2f} → {cpu[1]:.2f} | {rss[0]:.2f} → {rss[1]:.2f} |')
    lines+=['','| Fixture / execution | Build pairs | Full build main (ms) | Migration (ms) | Median paired build speedup |','|---|---:|---:|---:|---:|']
    init={}
    for r in pairs:
        key=r['case'].split('-full-')[0] if r['full'] else r['case'].split('-values-')[0]
        init.setdefault(key,[]).append(r)
    for key,rs in sorted(init.items()):
        a=median(r['main_initialization_seconds'] for r in rs);b=median(r['candidate_initialization_seconds'] for r in rs)
        ratio=median(r['main_initialization_seconds']/r['candidate_initialization_seconds'] for r in rs)
        lines.append(f'| {key} | {len(rs)} | {a*1000:.2f} | {b*1000:.2f} | {ratio:.3f}× |')
    lines+=['','## All warmed evaluator conditions','',
            'Absolute times are medians of the three process observations. Speedup is the median of **paired** main/migration time ratios, so it need not equal the ratio of the two displayed absolute medians. The range spans those three ratios; it is not a confidence interval. Values-only requests carry no observable output. Full production requests also include details/diagnostics, so full minus values is not solely histogram cost.','',
            '| Case | Main (ms/batch) | Migration (ms/batch) | Median paired speedup | Paired range |','|---|---:|---:|---:|---:|']
    for r in summary:
        lines.append(f"| {r['case']} | {r['main_seconds']*1000:.3f} | {r['candidate_seconds']*1000:.3f} | {r['speedup']:.3f}× | {r['speedup_min']:.3f}–{r['speedup_max']:.3f} |")
    lines+=['','### Regression screen','',
            'The predeclared screen is a median paired wall-time increase above 5%. “All slower” means all three pairs have a slowdown; this is still a short screen on a shared host, not proof of a stable production regression.','',
            '| Case | Median migration wall-time change | All three pairs slower? | Paired speedup range |','|---|---:|---|---:|']
    for r in summary:
        if r['regression_screen']:
            lines.append(f"| {r['case']} | {(1/r['speedup']-1)*100:+.1f}% | {'Yes' if r['all_pairs_slower'] else 'No'} | {r['speedup_min']:.3f}–{r['speedup_max']:.3f} |")
    lines+=['','## First batch, shared definitions and queue payloads','',
            'The first batch includes cold evaluator/binary-schema behavior after construction. Queue bytes below are the **compressed worker-result accumulator**, not process-evaluator pipe bytes. Shared definitions are stored/cached separately; their size is a one-time layout cost. First encode includes construction of that queue schema; warmed encode reuses it. First shared-schema decoding itself was not separately timed.','',
            '| Case | First batch main → migration (ms) | Queue bytes main → migration | Shared schema bytes main → migration | First encode main → migration (ms) |','|---|---:|---:|---:|---:|']
    for r in summary:
        lines.append(f"| {r['case']} | {r['main_first_seconds']*1000:.3f} → {r['candidate_first_seconds']*1000:.3f} | {r['main_queue_bytes']:,.0f} → {r['candidate_queue_bytes']:,.0f} | {r['main_schema_bytes']:,.0f} → {r['candidate_schema_bytes']:,.0f} | {r['main_first_encode_seconds']*1000:.3f} → {r['candidate_first_encode_seconds']*1000:.3f} |")
    lines+=['','Shared-definition cost is distinct from per-batch traffic; changes in one should not be attributed to the other.','',
            '## Warm queue codecs and ordered merge','',
            'Prepared results are reused outside evaluation. Each process performs six encode/decode/merge repetitions using the production codec. Decode includes a copy of the encoded buffer and uses an already loaded shared schema. Merge consumes the decoded batch into an accumulating receiver; its median mostly reflects subsequent merges rather than the first empty accumulator. Timers stop at the operation return and do not include later result-buffer disposal or database activity.','',
            '| Case | Encode main → migration (ms) | Decode main → migration (ms) | Merge main → migration (ms) |','|---|---:|---:|---:|']
    for r in summary:
        values=[f"{r['main_'+f+'_seconds']*1000:.4f} → {r['candidate_'+f+'_seconds']*1000:.4f}" for f in ['encode','decode','merge']]
        lines.append(f"| {r['case']} | "+' | '.join(values)+' |')
    lines+=['','These are measured operation costs; they cannot be added to reconstruct concurrent end-to-end wall time. Publication and receiver accumulation are distinct measurement boundaries.','',
            '## Snapshot publication cost','',
            'These snapshots contain six repeated batches. Materialization/persistent conversion and final JSON serialization are timed separately. Reported bytes are uncompressed JSON. This is an in-memory publication boundary, **not a database checkpoint latency**; checkpoint persistence is covered by later stages.','',
            'Snapshot bytes below are separate from compressed queue bodies and shared definitions. They describe the publication payload used by subsequent readout stages.','',
            '| Case | Samples in snapshot | Persistent conversion main → migration (ms) | JSON serialization main → migration (ms) | JSON bytes main → migration |','|---|---:|---:|---:|---:|']
    for r in summary:
        lines.append(f"| {r['case']} | {r['batch']*6:,} | {r['main_snapshot_seconds']*1000:.3f} → {r['candidate_snapshot_seconds']*1000:.3f} | {r['main_snapshot_serialize_seconds']*1000:.3f} → {r['candidate_snapshot_serialize_seconds']*1000:.3f} | {r['main_snapshot_bytes']:,.0f} → {r['candidate_snapshot_bytes']:,.0f} |")
    lines+=['','## Observable-only request diagnostic','',
            'These direct evaluator calls hold details and diagnostics **off**, toggling only observable output. Their sink discards each sample; it does not perform host batch reduction. There is one such call per mode in each process. Values are medians across the full-output processes, avoiding duplicate presentation of the same diagnostic. Treat these as a narrower diagnostic, not the complete worker timing above.','',
            '| Case | Values main → migration (ms) | With observables main → migration (ms) |','|---|---:|---:|']
    for r in summary:
        if not r['full']:continue
        lines.append(f"| {r['case']} | {r['main_selected_values_seconds']*1000:.3f} → {r['candidate_selected_values_seconds']*1000:.3f} | {r['main_selected_observables_seconds']*1000:.3f} → {r['candidate_selected_observables_seconds']*1000:.3f} |")
    checks=json.loads((root/'verification.json').read_text()) if (root/'verification.json').exists() else {}
    lines+=['','## Correctness and limits','',
            f"The independent verifier currently records {checks.get('checks',0)} passing checks. They cover values/full component and projection moments, native/process equality, repeated merges, observable names, bin layouts, flow bins, counts and marginal moments. Cross-version comparisons run after every evaluator pair. Relative tolerance is 2×10⁻⁹ and absolute tolerance is 10⁻²⁴; no tolerance was relaxed after a failure.",'',
            'All evaluator-screen timings are wall time on one pinned physical core. CPU pinning does not reserve the core, and other host workloads were active. Actual CPU and memory accounting for the complete-task phase is separate. No integration-convergence claim is made from the replayed sample stream. Added covariance/provenance fields are excluded from cross-version science comparisons; new covariance/rebinning costs are a separate later control.','',
            f'[{len(pairs)} paired observations (CSV)](evaluator-pairs.csv) · [{len(summary)}-condition summary (CSV)](evaluator-summary.csv) · [Machine-readable summary](evaluator-summary.json) · [Verification details](verification.json) · [Overall report](report.md)']
    (root/'evaluator-results.md').write_text('\n'.join(lines)+'\n')
    return summary


if __name__=='__main__':
    import argparse
    p=argparse.ArgumentParser();p.add_argument('root',type=Path);a=p.parse_args();print(len(build(a.root.resolve())),'conditions written')
