"""Build a partial or final report from retained measurements, never from progress text."""
import argparse
import csv
import json
from pathlib import Path
import statistics
import time


def report(root):
    from benchmarks.hepkit.setup import version_label
    from benchmarks.hepkit.evaluator_report import build
    from benchmarks.hepkit.packets import summarize
    evaluator=build(root)
    packet_rows=summarize(root)
    stages=[s for s in ["micro","pipeline","synthetic","database","readout","followup"] if (root/f"{s}-complete.json").exists()]
    issues=[json.loads(line) for line in (root/'validation-issues.jsonl').read_text().splitlines()] if (root/'validation-issues.jsonl').exists() else []
    unresolved={(r['phase'],r['case'],r['repeat']) for r in issues if r['status']=='unresolved'}
    rows=[]
    for arm in ["main","candidate"]:
        for phase in ["pipeline","pilot","followup"]:
            for file in (root/arm/phase).glob("trial-*/measurement.json"):
                v=json.loads(file.read_text()); rows.append(dict(arm=arm,phase=phase,case=v["case"],repeat=v["repeat"],samples=v["samples"],seconds=v["task_seconds"],interior_rate=v.get('interior_samples_per_second'),cpu=v["process_cpu"],dir=str(file.parent)))
    comparisons=[]
    for phase in ["pipeline","followup"]:
        for case in sorted({r["case"] for r in rows if r["phase"]==phase}):
            paired={arm:{r["repeat"]:r for r in rows if r["case"]==case and r["arm"]==arm and r["phase"]==phase} for arm in ["main","candidate"]}
            indices=sorted(paired["main"].keys() & paired["candidate"].keys())
            if not indices:continue
            a=[paired["main"][i]["seconds"] for i in indices];b=[paired["candidate"][i]["seconds"] for i in indices]
            ratio=[x/y for x,y in zip(a,b)]
            item=dict(phase=phase,case=case,pairs=len(indices),samples=paired["main"][indices[0]]["samples"],main_seconds=statistics.median(a),candidate_seconds=statistics.median(b),speedup=statistics.median(ratio),speedup_min=min(ratio),speedup_max=max(ratio),science_check='review' if any((phase,case,i) in unresolved for i in indices) else 'pass')
            for arm in ['main','candidate']:
                rates=[paired[arm][i]['interior_rate'] for i in indices if paired[arm][i]['interior_rate'] is not None]
                item[arm+'_interior_samples_per_second']=statistics.median(rates) if rates else None
            comparisons.append(item)
    completion = ('All six stages are complete.' if len(stages)==6 else
                  'Other stages are still pending; incomplete pairs are excluded from comparisons.')
    lines=["# GammaLoop / FeynKit evaluator and result pipeline", "", f"Updated {time.strftime('%Y-%m-%d %H:%M UTC',time.gmtime())}. Completed stages: {', '.join(stages) or 'none yet'}. {completion}","",
           version_label(root)+". Release builds; frozen states, binaries and deterministic inputs. NLO uses **GL02 only**, with its four channels and 19 observables. No sampler adaptation. The live deployments are untouched.","",
           "The [evaluator results](evaluator-results.md) contain all completed conditions, paired ranges, startup, payloads, codecs, merging and snapshot costs. The full screen has 36 conditions; the completed-condition count is listed below. [Paired data CSV](evaluator-pairs.csv).", "",
           "## Complete tasks", "", "Times include task initialization, generation, evaluation, drain and final publication. Private database startup/cleanup is excluded. A speedup above 1 favors the migration. Ranges are paired observed ranges, not confidence intervals.","",
           "The queue/scheduling implementation is unchanged between these application commits. Automatic cases can still choose different packet plans in response to measured timing and variability; their ratios include that effect. Fixed-packet cases provide the corresponding implementation control.","",
           "| Stage / case | Samples | Pairs | Main (s) | Migration (s) | Speedup | Paired range | Science check |", "|---|---:|---:|---:|---:|---:|---:|---|"]
    overview=['## '+('Completed' if 'micro' in stages else 'Partial')+' evaluator results','',
              f"{len(evaluator)} real-evaluator conditions have {sum(r['pairs'] for r in evaluator)} paired observations. Metadata lookup is measured separately. These measurements exclude the database. The full detail tables and raw CSVs are linked above.",'',
              '| Full output, batch 1,024 | Median paired throughput ratio | Paired range |','|---|---:|---:|']
    for r in evaluator:
        if r['full'] and r['batch']==1024:
            overview.append(f"| {r['case'].removesuffix('-full-b1024')} | {r['speedup']:.3f}× | {r['speedup_min']:.3f}–{r['speedup_max']:.3f} |")
    overview+=['','The detailed evaluator report separates metadata discovery from full evaluator construction, and lists each condition that triggers the 5% regression screen.','',
               'Queue payloads, shared definitions, receiver merging and publication snapshots are separate costs. Smaller queue traffic does not by itself imply cheaper publication or readout.','']
    position=lines.index('## Complete tasks');lines[position:position]=overview
    if (root/'observables-crate-wishlist.md').exists():
        lines[position:position]=['See [receiver changes and observables-crate requests](observables-crate-wishlist.md).','']
    if (root/'receiver-screen/report.md').exists():
        lines[position:position]=['The [short predecessor/current receiver comparison](receiver-screen/report.md) isolates sparse/dense merge costs from the long main/current task suite.','']
    if (root/'superseded.json').exists():
        lines[2:2]=['**Superseded experiment:** this run was stopped at the user’s request to update GammaLoop and retain receiving accumulators. Completed measurements are preserved; unfinished stages were not run.','']
    if unresolved:
        lines[2:2]=['**Unresolved numerical checks:** '+str(len(unresolved))+' task pair(s) are flagged for review. Their timings are retained as diagnostics, not accepted speedup claims. The original tolerances remain unchanged; see [details](validation-issues.jsonl).','']
    if (root/'findings.md').exists():
        position=lines.index('## Completed evaluator results' if 'micro' in stages else '## Partial evaluator results')
        lines[position:position]=[(root/'findings.md').read_text().rstrip(),'']
    for r in comparisons:
        lines.append(f"| {r['phase']} / {r['case']} | {r['samples']:,} | {r['pairs']} | {r['main_seconds']:.3f} | {r['candidate_seconds']:.3f} | {r['speedup']:.3f}× | {r['speedup_min']:.3f}–{r['speedup_max']:.3f} | {r['science_check']} |")
    if not comparisons:lines.append("| Pending | | | | | | |")
    lines += ['','## Interior accepted throughput','','Secondary rates from published progress between 10% and 90% of the task budget, requiring at least three observations and one second. These reduce startup/final-drain effects but retain publication granularity and feedback barriers.','',
              '| Case | Main samples/s | Migration samples/s | Ratio of median rates |','|---|---:|---:|---:|']
    for r in comparisons:
        a=r['main_interior_samples_per_second'];b=r['candidate_interior_samples_per_second']
        if a and b:lines.append(f"| {r['phase']} / {r['case']} | {a:,.1f} | {b:,.1f} | {b/a:.3f}× |")
    lines += ['','## Packet timeline','','Medians of timestamp intervals, in seconds. These are lifecycle boundaries, not isolated function timings: evaluator startup, generation and processing can overlap. The first packet may be a small probe. Remaining-packet span runs from first to last completed packet; finalization runs from last packet completion to task completion. These intervals explain why total task speedup can differ from interior throughput. Full per-trial values are in packet-summary.csv.','',
              '| Stage / case / arm | Trials | Before first packet | First packet completion | Remaining packet span | Finalization |','|---|---:|---:|---:|---:|---:|']
    for phase,case in sorted({(r['phase'],r['case']) for r in packet_rows}):
        paired={a:{r['repeat']:r for r in packet_rows if r['phase']==phase and r['case']==case and r['arm']==a} for a in ['main','candidate']}
        indices=paired['main'].keys() & paired['candidate'].keys()
        if not indices:continue
        for arm in ['main','candidate']:
            values=[statistics.median(paired[arm][i][field] for i in indices) for field in ['before_first_packet_seconds','first_packet_completion_seconds','remaining_packet_span_seconds','after_last_packet_seconds']]
            lines.append(f"| {phase} / {case} / {arm} | {len(indices)} | "+' | '.join(f'{v:.3f}' for v in values)+' |')
    lines += ['','## Actual CPU time for complete tasks','','Medians in CPU-seconds, summed across each role’s process trees. These are distinct from elapsed time and GammaBoard’s allocated worker core-time, which includes the sampler.','',
              '| Case / arm | Evaluators | Sampler | Service | PostgreSQL | Minimum counter coverage |','|---|---:|---:|---:|---:|---:|']
    for case in sorted({r['case'] for r in rows if r['phase']=='pipeline'}):
        for arm in ['main','candidate']:
            found=[r for r in rows if r['case']==case and r['arm']==arm and r['phase']=='pipeline']
            if not found:continue
            values=[]
            for role in ['evaluator','sampler','service','database']:
                valid=[sum(w['cpu_seconds'] for w in r['cpu']['workers'] if w['role']==role) for r in found if all(w['monotonic'] and w['cpu_seconds']>=0 for w in r['cpu']['workers'] if w['role']==role)]
                values.append(statistics.median(valid) if valid else None)
            coverage=min(r['cpu']['coverage_min'] for r in found)
            lines.append(f"| {case} / {arm} | "+' | '.join(f'{v:.3f}' if v is not None else '—' for v in values)+f' | {coverage:.1%} |')
    lines+=['','Exact packet counts, batch-size/latency p50/p95/p99, generation/feedback calls, actual CPU and allocated core-time are in [packet-summary.csv](packet-summary.csv). Packet counts include every accepted batch, including probes and partial generation tails. Claim-to-complete time includes evaluation and submission; it is not a pure integrand timer. The nominal evaluator budget is worker count × task wall time. GammaBoard’s own allocation counter also includes the sampler.','',
            'Worker performance reports are sampled and may omit the last report until workers settle; fields labelled `reported_` remain telemetry observations. Exact accepted counts come from task output and packet records. Non-monotonic process-tree CPU readings (for example during PostgreSQL child reaping) are omitted for the affected role/trial; see [CPU audit](cpu-audit.json). Raw counters and wall times are retained.']
    lines += ["","## Metadata lookup","","Fresh process/application caches; filesystem caches are not flushed.","","| Fixture | Pairs | Main (ms) | Migration (ms) | Speedup |","|---|---:|---:|---:|---:|"]
    for fixture in ["lo-gl0","lo-gl1","gg-hhh","nlo-os"]:
        values={arm:{p.stem.rsplit('r',1)[1]:json.loads(p.read_text())["seconds"] for p in (root/arm/"micro").glob(f"{fixture}-metadata-r*.json") if not p.name.endswith('.usage.json')} for arm in ["main","candidate"]}
        indices=values['main'].keys() & values['candidate'].keys()
        if indices:
            a=statistics.median(values['main'][i] for i in indices);b=statistics.median(values['candidate'][i] for i in indices)
            lines.append(f"| {fixture} | {len(indices)} | {a*1000:.2f} | {b*1000:.2f} | {a/b:.1f}× |")
    lines += ["","## Evaluator and result codecs","","Each fresh process initializes and warms the evaluator before timing three batches (six in the synthetic controls). Codec measurements reuse prepared results and include the production representation and schema cache. Snapshot timing includes dense materialization where required.","",
              "Synthetic evaluator timings include GammaBoard's producer in unit_observables.rs. It currently constructs ObservableSample through a binary Serde round trip because no public typed constructor accepts prepared bin contributions. Dense synthetic evaluation therefore does not isolate the crate's accumulation kernel. Receiver merge measurements below reuse prepared results and exclude this construction cost; real GammaLoop timings use its production evaluation API.","",
              "| Fixture / path / output / batch | Pairs | Eval main → migration (ms) | Queue bytes main → migration | Encode main → migration (ms) | Decode main → migration (ms) | Merge main → migration (ms) |","|---|---:|---:|---:|---:|---:|---:|"]
    records={}
    for arm in ["main","candidate"]:
        for section in ["micro","synthetic"]:
            for p in (root/arm/section).glob("*-b*-r*.json"):
                if p.name.endswith('.prepared.json'):continue
                v=json.loads(p.read_text())
                if "seconds" not in v:continue
                key,repeat=p.stem.rsplit('-r',1)
                records.setdefault(key,{}).setdefault(arm,{})[int(repeat)]={k:v[k] for k in ['seconds','queue_bytes','codecs']}
    for key, arms in sorted(records.items()):
        if len(arms)!=2:continue
        pairs=arms['main'].keys() & arms['candidate'].keys()
        if not pairs:continue
        def stats(arm):
            v=[arms[arm][i] for i in pairs]
            return [statistics.median(statistics.median(x['seconds']) for x in v)*1000,statistics.median(x['queue_bytes'] for x in v),
                    *[statistics.median(statistics.median(c[f'{k}_seconds'] for c in x['codecs']) for x in v)*1000 for k in ['encode','decode','merge']]]
        a,b=stats('main'),stats('candidate')
        lines.append(f"| {key} | {len(pairs)} | {a[0]:.3f} → {b[0]:.3f} | {a[1]:,.0f} → {b[1]:,.0f} | {a[2]:.3f} → {b[2]:.3f} | {a[3]:.3f} → {b[3]:.3f} | {a[4]:.3f} → {b[4]:.3f} |")
    lines += ['','## Prepared-result database loop','','Saturated production input publication, claims, result encoding/submission and completed-result fetch. “Merge” adds ordered accumulator reduction. Model evaluation is excluded. Inputs are fixed synthetic 6D controls; result payloads come from the named physics/synthetic fixture. This uses eager store decoding, while the full-task matrix measures the runner’s actual asynchronous schedule. Prepared payloads repeat, so this is a warm-cache capacity control rather than a cold-disk bandwidth test.','',
              '| Payload / producers / merge | Pairs | Main batches/s | Migration batches/s | Paired throughput ratio (range) |','|---|---:|---:|---:|---:|']
    database={}
    for arm in ['main','candidate']:
        for file in (root/arm/'database').glob('*/measurement.json'):
            key,repeat=file.parent.name.rsplit('-r',1)
            database.setdefault(key,{}).setdefault(arm,{})[repeat]=json.loads(file.read_text())
    for key,arms in sorted(database.items()):
        if len(arms)!=2:continue
        indices=arms['main'].keys() & arms['candidate'].keys()
        if not indices:continue
        a=statistics.median(arms['main'][i]['batches_per_second'] for i in indices);b=statistics.median(arms['candidate'][i]['batches_per_second'] for i in indices)
        ratios=[arms['candidate'][i]['batches_per_second']/arms['main'][i]['batches_per_second'] for i in indices]
        lines.append(f'| {key} | {len(indices)} | {a:.1f} | {b:.1f} | {statistics.median(ratios):.3f}× ({min(ratios):.3f}–{max(ratios):.3f}) |')
    lines += ['','## Result and Observables API','','Initial reads follow the first controller publication in a fresh private service/database. These endpoints format published output rather than caching entire HTTP responses. Campaign reduction caches remain intact for unchanged and changed-data tests; their initial build and incremental controller timings are recorded separately. Regular fixtures use independent runs. Changed reload updates active children and active regular fixtures; transition marks them inactive. Restart retains durable data and reductions. Times include HTTP response transfer; client JSON parsing/rendering and counter reads are excluded. Filesystem caches are not flushed.','',
              'Per-request service CPU, endpoint RSS observations and PostgreSQL statement counters are in [readout-requests.csv](readout-requests.csv). CPU counters have operating-system tick resolution; RSS values are observations, not sampled peaks. SQL counters cover the private database during the request and exclude the counter query itself. Regular active/inactive rows pool the equivalent standalone fixtures within each trial.','',
              '| Fixture / view / children / phase / section | Pairs | Main (ms) | Migration (ms) | Latency ratio |','|---|---:|---:|---:|---:|']
    requests={};readout_rows=[]
    for arm in ['main','candidate']:
        for file in (root/arm/'readout').glob('*/r*/requests.json'):
            for row in json.loads(file.read_text()):
                population=f"{row['total']} total, {row['active']} active" if row['kind']=='campaign' else ('active' if row['active'] else 'inactive')
                key=(row['fixture'],row['kind'],population,row['phase'],row['section'])
                requests.setdefault(key,{}).setdefault(arm,{}).setdefault(row['trial_repeat'],[]).append(row['seconds'])
                flat={k:v for k,v in row.items() if k!='sql_delta'}
                flat.update({f'sql_{k}':v for k,v in row.get('sql_delta',{}).items()})
                readout_rows.append(flat)
    if readout_rows:
        with (root/'readout-requests.csv').open('w') as stream:
            fields=sorted(set().union(*(r.keys() for r in readout_rows)))
            writer=csv.DictWriter(stream,fieldnames=fields);writer.writeheader();writer.writerows(readout_rows)
    for key,arms in sorted(requests.items()):
        if len(arms)!=2:continue
        indices=arms['main'].keys() & arms['candidate'].keys()
        if not indices:continue
        a=statistics.median(statistics.median(arms['main'][i]) for i in indices);b=statistics.median(statistics.median(arms['candidate'][i]) for i in indices)
        lines.append(f"| {' / '.join(map(str,key))} | {len(indices)} | {a*1000:.3f} | {b*1000:.3f} | {a/b:.3f}× |")
    from benchmarks.hepkit.extended_report import sections
    lines += sections(root)
    lines += ["","## Scope and reproducibility","",
              "Each complete-task pair uses the same cores, selected before its first arm from current host load; `affinities/` records the selection. Microbenchmarks use the manifest's fixed core. Affinity does not reserve this shared host. Values-only production requests omit details and diagnostics as well as observable output; the separately recorded `selected_outputs` timings hold those channels off while toggling observables. Added covariance/provenance fields are not treated as scientific disagreements.","",
              "`manifest.json` records binary/state/input hashes and CPU selection. Trial folders retain cards, worker logs, task output, telemetry, process-tree CPU/RSS samples, database counters and cleanup receipts. Initial and final checkpoints are included in normal task time; periodic checkpoints are disabled in primary cases. Fixed-packet and automatic batching cases are reported separately.","",
              "Raw measurements and failures live beside this report. A missing completion marker means a stage is unfinished; it does not imply a passing result."]
    (root/'report.md').write_text('\n'.join(lines)+'\n')
    (root/'comparisons.json').write_text(json.dumps(comparisons,indent=2)+'\n')
    if comparisons:
        with (root/'comparisons.csv').open('w') as f:
            w=csv.DictWriter(f,fieldnames=list(comparisons[0]));w.writeheader();w.writerows(comparisons)
    return stages


if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('root',type=Path);a=p.parse_args();print(report(a.root.resolve()))
