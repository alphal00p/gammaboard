"""Short predecessor/current comparison before the full main/current suite."""

import argparse
import json
from pathlib import Path
import random
import statistics

from benchmarks import common
from benchmarks.hepkit.process import measured
from benchmarks.hepkit.run import environment, equal, scientific, pair_cpus


def run(root, previous):
    output = root / 'receiver-screen'
    output.mkdir(exist_ok=True)
    rng = random.Random(1729)
    fixture = output / 'points.json'
    common.write_json(fixture, dict(samples=[dict(discrete=[], continuous=[rng.random() for _ in range(6)], sampler_weight=1.) for _ in range(1024)]))
    pairs = []
    for repeat in range(3):
        for name, (histograms, bins, occupancy) in {'large-sparse': (64,1024,1), 'dense': (16,256,256)}.items():
            cpus = pair_cpus(root, f'receiver-{repeat}-{name}', 1)
            config = output / f'{name}.json'
            common.write_json(config, dict(kind='unit', continuous_dims=6, value_coordinate=0,
                observables=dict(histograms=histograms,bins=bins,filled_bins_per_sample=occupancy,vary_weights=True,seed=42)))
            results = {}
            for arm in (['previous','current'] if repeat%2==0 else ['current','previous']):
                source = previous if arm=='previous' else root
                environment(source,'candidate')
                target = output / f'{name}-{arm}-r{repeat}.json'
                if not target.exists():
                    command = [str(source/'candidate/bin/hepkit_pipeline'), '--config',str(config),'--fixture',str(fixture),'--output',str(target),'--batch','1024','--calls','3','--full']
                    with target.with_suffix('.log').open('w') as log:
                        measured(common.pinned_command(cpus,command),log,target.with_suffix('.usage.json'),timeout=600)
                results[arm] = json.loads(target.read_text())
            equal(scientific(results['previous']['merged']),scientific(results['current']['merged']),name)
            row = dict(case=name,repeat=repeat)
            for arm, result in results.items():
                row[arm+'_evaluation_ms'] = statistics.median(result['seconds'])*1000
                row[arm+'_merge_ms'] = statistics.median(c['merge_seconds'] for c in result['codecs'])*1000
                row[arm+'_encode_ms'] = statistics.median(c['encode_seconds'] for c in result['codecs'])*1000
                row[arm+'_decode_ms'] = statistics.median(c['decode_seconds'] for c in result['codecs'])*1000
            pairs.append(row)
            common.write_json(output/'pairs.json',pairs)
            print(json.dumps(row),flush=True)
    lines = ['# Retained receiver screen','','Previous migration (GammaLoop `2dcdaab6`) versus updated dependency (`9e4021da`) and retained receivers. '
             'Three alternating-order pairs, identical 1,024-point batches. This includes both upstream and GammaBoard changes; it does not isolate one from the other. '
             'Merge uses six prepared batches; the median includes mostly subsequent receiver merges. Main/current measurements follow separately.','',
             '| Case | Evaluation previous → current (ms) | Merge previous → current (ms) | Paired merge speedup (range) |', '|---|---:|---:|---:|']
    for case in sorted({r['case'] for r in pairs}):
        rows = [r for r in pairs if r['case']==case]
        med = lambda k: statistics.median(r[k] for r in rows)
        ratios = [r['previous_merge_ms']/r['current_merge_ms'] for r in rows]
        lines.append(f"| {case} | {med('previous_evaluation_ms'):.3f} → {med('current_evaluation_ms'):.3f} | "
                     f"{med('previous_merge_ms'):.3f} → {med('current_merge_ms'):.3f} | {statistics.median(ratios):.2f}× ({min(ratios):.2f}–{max(ratios):.2f}) |")
    (output/'report.md').write_text('\n'.join(lines)+'\n')


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root',type=Path)
    parser.add_argument('previous',type=Path)
    args=parser.parse_args()
    run(args.root.resolve(),args.previous.resolve())
