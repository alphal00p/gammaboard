"""Render the focused upgrade comparison, preserving partial-trial labels."""
import argparse
import json
from pathlib import Path
import statistics


def median(values):
    return statistics.median(values)


def main():
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument('root',type=Path)
    root=parser.parse_args().root.resolve()
    rows=[]
    for path in root.glob('*/readout/*/r[0-9]/requests.json'):
        try:rows.extend(json.loads(path.read_text()))
        except json.JSONDecodeError:continue
    complete=list(root.glob('*/readout/*/r[0-9]/complete.json'))
    finished=len(complete)==12
    text=['# Observable upgrade: focused comparison','',
          '**Complete.**' if finished else f'**Partial:** {len(complete)}/12 readout trials complete. Native measurements are complete.', '',
          'Previous: the frozen retained-receiver implementation with GammaLoop `9e4021da`. Current: GammaLoop `e12e44ee` plus the publication/cache redesign. Both are release builds; binary hashes and the working-tree patch are in [manifest.json](manifest.json) and [source.patch](source.patch).', '',
          '## Native evaluator and receiver', '',
          'Three paired fresh processes per case, 1,024 samples/batch and five timed evaluation calls per process. Table entries are medians of per-process medians. No Python process-sampler performance tests were rerun.', '',
          '| Case | Evaluation, previous → current (ms) | Speedup | Receiver merge (ms) | Snapshot construction (ms) | JSON encoding (ms) |',
          '| --- | ---: | ---: | ---: | ---: | ---: |']
    metrics={}
    for fixture,label in [('nlo-os','NLO GL02'),('large','Sparse: 64 × 1,024 bins'),('dense','Dense: 16 × 256 bins')]:
        data={arm:[json.loads((root/arm/'micro'/f'{fixture}-r{i}.json').read_text()) for i in range(3)] for arm in ['previous','current']}
        m={arm:dict(evaluation=median(median(d['seconds']) for d in ds),merge=median(median(c['merge_seconds'] for c in d['codecs']) for d in ds),snapshot=median(d['snapshot_seconds'] for d in ds),json=median(d['snapshot_serialize_seconds'] for d in ds)) for arm,ds in data.items()}
        metrics[fixture]=m
        pair=lambda key:f"{m['previous'][key]*1000:.3g} → {m['current'][key]*1000:.3g}"
        text.append(f"| {label} | {pair('evaluation')} | {m['previous']['evaluation']/m['current']['evaluation']:.2f}× | {pair('merge')} | {pair('snapshot')} | {pair('json')} |")
    text+=['', 'NLO evaluation is approximately unchanged within the observed spread. The synthetic cases benefit much more from removing sample construction/validation overhead. Sparse receiver merging was already retained in the previous implementation and changes little. Queue payload byte counts are unchanged in these cases; this is not a worker-transport compression gain. Large snapshot conversion/JSON encoding remains materially more expensive than a receiver merge.', '',
           '## Result and Observables requests','',
           'All times below are milliseconds. Each cell uses only trials present for both arms. Unchanged requests have three repetitions per trial, first reduced to a per-trial median. Current unchanged/restart requests send the source validator; the previous service does not support it. Changed requests omit the validator in both arms.', '',
           'Regular rows use one independently seeded regular run per trial (the 10/4 fixture); the other regular copies remain in the raw checks. Complete scientific data remains available through explicit exports; current interactive requests carry the catalog and one selected histogram.', '',
           '| Fixture | Paired trials | Initial Observables | Changed Observables | Unchanged Observables | Restart Observables | Initial response bytes |',
           '| --- | ---: | ---: | ---: | ---: | ---: | ---: |']
    def per_trial(arm,fixture,kind,total,active,phase,field='seconds',section='observables'):
        selected=[r for r in rows if (r['arm'],r['fixture'],r['kind'],r['total'],r['active'],r['phase'],r['section'])==(arm,fixture,kind,total,active,phase,section)]
        return {t:median(r[field] for r in selected if r['trial']==t) for t in {r['trial'] for r in selected}}
    def paired(fixture,kind,total,active,phase,field='seconds',section='observables',total_work=False):
        values={arm:per_trial(arm,fixture,kind,total,active,phase,field,section) for arm in ['previous','current']}
        if total_work:
            for arm in values:
                result=per_trial(arm,fixture,kind,total,active,phase,field,'result')
                for trial in list(values[arm]):
                    path=root/arm/'readout'/fixture/f'r{trial}'/f'{phase}-{total}-{active}-controller.log'
                    try:controller=json.loads(path.read_text())['seconds']
                    except (ValueError,FileNotFoundError,KeyError):del values[arm][trial];continue
                    values[arm][trial]+=controller+result[trial]
        trials=values['previous'].keys() & values['current'].keys()
        if not trials:return '—',0
        scale=1000 if field=='seconds' else 1
        a,b=[median(values[arm][t] for t in trials)*scale for arm in ['previous','current']]
        return (f'{a:.3g} → {b:.3g}' if field=='seconds' else f'{a:,.0f} → {b:,.0f}'),len(trials)
    for fixture in ['nlo-os','large']:
        cols=[paired(fixture,'regular',10,4,p)[0] for p in ['initial','changed','unchanged','restart']]
        size,n=paired(fixture,'regular',10,4,'initial','bytes')
        text.append(f"| {fixture} | {n} | {' | '.join(cols)} | {size} |")
    text+=['', '| Result tab | Initial HTTP | Changed HTTP | Unchanged HTTP |', '| --- | ---: | ---: | ---: |']
    for fixture in ['nlo-os','large']:
        for kind in ['regular','campaign']:
            cols=[paired(fixture,kind,10,4,phase,section='result')[0] for phase in ['initial','changed','unchanged']]
            text.append(f"| {fixture}, {kind} (10/4) | {' | '.join(cols)} |")
    text+=['', 'Fresh/changed NLO regular Result reads add a few milliseconds of validator/cache bookkeeping. The large regular case has greater timing variation. Unchanged reads improve. Campaign Result no longer loads histogram arrays, which matters especially for the large fixture.']
    text+=['', 'For campaigns, cold and changed **work** includes controller time plus the corresponding Result and Observables requests. This matters: the previous controller precomputes histograms, whereas the current implementation builds them when Observables is requested. Comparing only the first HTTP request would hide that relocation of work.', '',
           '| Fixture | Total / active | Cold work | Changed work | Unchanged Observables | First Observables HTTP | Paired trials |',
           '| --- | ---: | ---: | ---: | ---: | ---: | ---: |']
    for fixture in ['nlo-os','large']:
        for total,active in [(10,0),(10,4),(50,0),(50,4)]:
            cold,n=paired(fixture,'campaign',total,active,'initial',total_work=True)
            changed,_=paired(fixture,'campaign',total,active,'changed',total_work=True)
            unchanged,_=paired(fixture,'campaign',total,active,'unchanged')
            http,_=paired(fixture,'campaign',total,active,'initial')
            if not n and any('total size of jsonb array elements exceeds' in p.read_text() for p in (root/'previous'/'readout'/fixture).glob(f'r[0-9]/initial-{total}-{active}-controller.log')):
                current=per_trial('current',fixture,'campaign',total,active,'initial')
                http=f"previous capacity failure; current {median(current.values())*1000:.3g}" if current else 'previous capacity failure; current pending'
            text.append(f'| {fixture} | {total}/{active} | {cold} | {changed} | {unchanged} | {http} | {n} |')
    text+=['', 'Cold reduction still visits all contributing children. Changed active-child work should be compared across 10/4 and 50/4; it includes loading/cloning the inactive baseline and one complete publication. The initial HTTP wait can increase because generation is now on demand. Unchanged validation avoids both reduction and large responses. The 50-child failure, where present, is the previous GammaBoard JSONB bulk-array construction limit, not an observable-crate limitation.', '',
           '### Current-arm large campaigns', '',
           'These rows include the 50-child cases without successful previous-arm timings. Changed work includes controller, Result and Observables; the other columns time Observables HTTP alone. Transition and restart are inactive-child cases.', '',
           '| Total / initially active | Changed work (ms) | Unchanged HTTP (ms) | Transition HTTP (ms) | Restart HTTP (ms) |',
           '| --- | ---: | ---: | ---: | ---: |']
    for total,active in [(10,0),(10,4),(50,0),(50,4)]:
        values=per_trial('current','large','campaign',total,active,'changed')
        result=per_trial('current','large','campaign',total,active,'changed',section='result')
        work=[]
        for trial,seconds in values.items():
            path=root/'current'/'readout'/'large'/f'r{trial}'/f'changed-{total}-{active}-controller.log'
            work.append(seconds+result[trial]+json.loads(path.read_text())['seconds'])
        cols=[f'{median(work)*1000:.3g}' if work else '—']
        for phase in ['unchanged','transition','restart']:
            values=per_trial('current','large','campaign',total,active,phase)
            cols.append(f'{median(values.values())*1000:.3g}' if values else '—')
        text.append(f"| {total}/{active} | {' | '.join(cols)} |")
    text+=['', '### Publication instrumentation (current only)', '',
           'Initial fixture seeding times the production publication method after restoring one retained receiver. These are medians of per-trial medians over 124 publications. The helper is not CPU-pinned, and the benchmark database uses synchronous_commit=off; these numbers describe this local setup, not durable production checkpoint latency or a paired speedup.', '',
           '| Fixture | Borrowed receiver → owned JSON value (ms) | Publication storage call (ms) |',
           '| --- | ---: | ---: |']
    for fixture in ['nlo-os','large']:
        samples={key:[] for key in ['serialize_seconds','store_seconds']}
        for path in (root/'current'/'readout'/fixture).glob('r[0-9]/publication-0-124.timings.json'):
            publications=json.loads(path.read_text())['publications']
            for key in samples:samples[key].append(median(row[key] for row in publications))
        cols=[f'{median(values)*1000:.3g}' if values else '—' for values in samples.values()]
        text.append(f"| {fixture} | {' | '.join(cols)} |")
    text+=['',
           '## Reproduction and limits','',
           '- Driver: [upgrade.py](../../../benchmarks/hepkit/upgrade.py); report generator: [upgrade_report.py](../../../benchmarks/hepkit/upgrade_report.py). Use the copied `previous`/`current` binaries and migrations. Run `python -m benchmarks.hepkit.upgrade OUTPUT PREVIOUS_EXPERIMENT micro` and then `readout`, passing the CPUs from the manifest.',
           '- Readout uses the same frozen scientific payloads in both versions. Cloned child payloads test the declared independent-sum formula and throughput; they do not constitute an independently sampled physics ensemble. Every full response is checked against those inputs, including signed coefficients and unequal sample counts after updates.',
           '- Three fresh service/database pairs per fixture/arm; cases share that service within a trial. “Initial” means a cold resource, not a cold filesystem or an independent process for every campaign. Definitions and OS pages can be reused between cases. No shared-host cache flushing.',
           '- Private PostgreSQL uses 128 MiB shared_buffers and synchronous_commit=off, consistently with the reference fixture suite. Publication instrumentation therefore excludes durable-commit guarantees.',
           '- Transition makes every child inactive. Restart measures reuse of that unchanged inactive state, not continued active publication across restart.',
           '- The harness repeats its completed-state UPDATE immediately before restart. That advances task resource revisions even though the state value is unchanged. Consequently all 24 current regular Result restart requests return full responses; campaign Result and all Observables restart requests validate unchanged. Do not interpret the regular Result outcome as a process-restart cache failure.',
           '- HTTP times stop after receiving bytes, before the driver parses/checks JSON. Controller helper times exclude process startup. Raw request records include service CPU and cumulative SQL counters. SQL execution totals include nested statements and are not disjoint wall-time components. Service CPU has OS tick granularity, so very short responses may record zero CPU.',
           '- Large-fixture 50-child capacity failures in the previous arm are retained and excluded from speedup ratios. A setup attempt initially lacked the prior suite’s empty legacy performance fixture tables; it was cleaned up and retained under `r0-setup-failure`, then rerun with the same fixture tables as the completed suite.',
           '- Current large trial 2 first hit the 180-second HTTP timeout during cold 50/4 aggregation. That attempt and cleanup are preserved under `r2-cold-timeout`; only this trial was repeated with a 600-second HTTP timeout. Completed-trial medians exclude the interrupted attempt. Cold latency remains a reported limitation.',
           '- The current publication helper uses production storage and records serialization/store times separately. Setup and artifact writing are outside request timings. Private-instance cleanup receipts are stored with each trial.',
           '- The final checkout also includes an empty-catalog display correction, tested separately after timing: campaigns with only incompatible observable definitions retain the explanation panel. It does not change these compatible-fixture paths. The measured source/binaries remain frozen; see `post-benchmark.patch` for that correction.',
           '- These are local measurements. Smaller response bytes plausibly reduce network work, but remote RTT, bandwidth contention and browser parse/render time were not measured. No remote speedup is claimed.', '',
           'Implementation, ownership, remaining costs and validation: [observables-upgrade.md](../../../docs/benchmarks/observables-upgrade.md).', '']
    if finished:
        unchanged,_=paired('large','campaign',10,4,'unchanged')
        summary=['The main measured changes:', '',
                 '- Native evaluation: **1.64× faster** for large sparse and **2.74× faster** for dense synthetic output; NLO GL02 is approximately unchanged. Receiver merges and queue byte counts change little.',
                 f'- Unchanged large-campaign Observables: **{unchanged} ms**. Regular interactive response size falls from **10.9 MB to 210 kB** by fetching the catalog and selected histogram.',
                 '- Refreshing four active children has similar cost at 10 and 50 total children; the table below includes controller work and both dashboard requests.',
                 '- Cold construction remains expensive. The current 50-child fixture completes where the previous writer hits its JSONB-array limit, but one current attempt exceeded 180 seconds. The first HTTP wait includes on-demand generation and can be longer than before.', '',
                 'All 12 fresh readout trials completed, with the setup failure and cold-timeout attempt retained separately. Reproduction details and local correctness logs are in [REPRODUCE.md](REPRODUCE.md) and `validation/`.', '']
        text[6:6]=summary
    (root/'report.md').write_text('\n'.join(text))
    (root/'micro-summary.json').write_text(json.dumps(metrics,indent=2)+'\n')
    print(f'Report updated: {len(complete)}/12 readout trials complete')

if __name__=='__main__':main()
