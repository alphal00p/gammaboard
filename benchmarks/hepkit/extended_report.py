"""Supplementary transport, storage and new-only statistical measurements."""

import json
from datetime import datetime
from statistics import median


def sections(root):
    lines = []
    limitations=root/'readout-capacity-failures.json'
    if limitations.exists():
        lines += ['', '## Campaign capacity failures', '',
                  'The unchanged workload exceeded PostgreSQL\'s 268,435,455-byte JSONB array-element limit during campaign publication. '
                  'The failing statement batches reduction nodes through jsonb_to_recordset in GammaBoard; this is not an observables-crate limit. '
                  'No latency or speedup is reported for those campaign views. Independent regular views and smaller campaigns still run. '
                  'Identical later repetitions of this deterministic capacity failure are recorded rather than retried.', '',
                  '| Arm | Fixture | Total / active children | Evidence |','|---|---|---:|---|']
        for row in json.loads(limitations.read_text()).values():
            lines.append(f"| {row['arm']} | {row['fixture']} | {row['total']} / {row['active']} | [{row['phase']}]({row['source']}) |")
    construction=[]
    for name in ['small','large','occupancy','dense','dense-repeated']:
        records={arm:{i:json.loads(path.read_text()) for i in range(3)
                      if (path:=root/arm/'synthetic'/f'{name}-full-b1024-r{i}.json').exists()}
                 for arm in ['main','candidate']}
        pairs=records['main'].keys() & records['candidate'].keys()
        if not pairs:continue
        values={}
        for arm in records:
            rows=[records[arm][i] for i in pairs]
            values[arm]=(1000*median(next(s['seconds'] for s in r['selected_outputs'] if s['observables']) for r in rows),
                         1000*median(median(r['seconds']) for r in rows))
        a,b=values['main'],values['candidate']
        construction.append(f'| {name} | {len(pairs)} | {a[0]:.3f} → {b[0]:.3f} | {a[1]:.3f} → {b[1]:.3f} |')
    if construction:
        lines += ['', '## Synthetic sample construction', '',
                  'Batch size 1,024. Producer-only calls emit samples without host accumulation; full calls also reduce the batch. '
                  'Each repetition has one warmed producer call and six full calls. Medians below are separate observations, not an exact subtraction-based profile. '
                  'The migration producer uses a binary Serde round trip to construct ObservableSample; the host also rebuilds bin maps through '
                  'combine_same_draw with a single input before accumulation. These adapter costs must be distinguished from the crate kernel. '
                  'Typed construction and allocation-free sample validation are requested separately from retained-receiver merging.', '',
                  '| Control | Pairs | Producer main → migration (ms) | Full evaluator main → migration (ms) |',
                  '|---|---:|---:|---:|', *construction]
    controllers={}
    for arm in ['main','candidate']:
        for path in (root/arm/'readout').glob('*/r*/*-controller.json'):
            parts=path.stem.split('-')
            if len(parts)!=4 or not parts[1].isdigit() or not parts[2].isdigit():continue
            key=(path.parent.parent.name,parts[0],int(parts[1]),int(parts[2]))
            controllers.setdefault(key,{}).setdefault(arm,{})[int(path.parent.name[1:])]=json.loads(path.read_text())
    if controllers:
        lines += ['', '## Campaign publication', '',
                  'Each measurement constructs a fresh controller runner in a separate helper process. '
                  'Initial ticks build the durable reduction; changed ticks update publications of active children; transition ticks mark them inactive. '
                  'Durable reduction state survives between ticks. These are not measurements of a continuously warm controller process. '
                  'Tick time excludes helper process startup; wall time includes it. HTTP rendering is measured separately.', '',
                  '| Fixture / phase / total / active | Pairs | Tick main → migration (ms) | Helper wall main → migration (ms) |',
                  '|---|---:|---:|---:|']
        for key,arms in sorted(controllers.items()):
            if len(arms)!=2:continue
            pairs=arms['main'].keys() & arms['candidate'].keys()
            if not pairs:continue
            times={a:(1000*median(arms[a][i]['result']['seconds'] for i in pairs),1000*median(arms[a][i]['wall_seconds'] for i in pairs)) for a in arms}
            a,b=times['main'],times['candidate']
            lines.append(f"| {' / '.join(map(str,key))} | {len(pairs)} | {a[0]:.3f} → {b[0]:.3f} | {a[1]:.3f} → {b[1]:.3f} |")
    checkpoints={}
    checkpoint_rows=[]
    for arm in ['main','candidate']:
        for path in (root/arm/'followup').glob('trial-*/checkpoint-events.json'):
            if not (path.parent/'measurement.json').exists():continue
            for event in json.loads(path.read_text()):
                status=event['status']
                if status['state']!='saved':continue
                seconds=(datetime.fromisoformat(status['saved_at'])-datetime.fromisoformat(status['save_started_at'])).total_seconds()
                row=dict(arm=arm,trial=path.parent.name,trigger=status['trigger'],samples=status['saved_samples'],seconds=seconds)
                checkpoint_rows.append(row)
                checkpoints.setdefault((arm,status['trigger']),[]).append(row)
    if checkpoints:
        (root/'checkpoint-summary.json').write_text(json.dumps(checkpoint_rows,indent=2)+'\n')
        lines += ['', '## Checkpoint saves', '',
                  'Direct checkpoint status timestamps, from save_started_at to saved_at. These include snapshot preparation and persistence. '
                  'The periodic control uses a 20,000-sample interval in a 5,000-sample feedback window; verification checks matching draw boundaries. '
                  'Automatic packet plans can vary between checkpoint-enabled and disabled tasks, so their total-time difference is not a pure checkpoint-cost measurement.', '',
                  '| Arm / trigger | Saves | Sample boundaries | Median save (ms) | Observed range (ms) |',
                  '|---|---:|---|---:|---:|']
        for (arm,trigger),rows in sorted(checkpoints.items()):
            values=[r['seconds']*1000 for r in rows]
            boundaries=', '.join(f'{n:,}' for n in sorted({r['samples'] for r in rows}))
            lines.append(f'| {arm} / {trigger} | {len(rows)} | {boundaries} | {median(values):.2f} | {min(values):.2f}–{max(values):.2f} |')
    audit = root / 'cancellation-audit/comparison.json'
    if audit.exists():
        compared = json.loads(audit.read_text())
        observations = {arm: {r['index']: r for r in data['contributions']} for arm, data in compared.items()}
        lines += ['', '## Small NLO-bin numerical audit', '',
                  'An ordinary JSON evaluator request isolates the affected top_log_pt bin before host reduction. '
                  'The original failed tolerance remains a failed check; the rows below distinguish per-point '
                  'evaluation differences from transport or merge differences. The audit is diagnostic, not timed.', '',
                  '| Input index | Real output main → migration | Conditional bin weight main → migration | Entries main → migration |',
                  '|---|---:|---:|---:|']
        for index in sorted(observations['main'].keys() | observations['candidate'].keys()):
            a, b = observations['main'].get(index), observations['candidate'].get(index)
            if a and b:
                lines.append(f"| {index} | {a['values'][0]:.16e} → {b['values'][0]:.16e} | "
                             f"{a['conditional_bin_weight']:.16e} → {b['conditional_bin_weight']:.16e} | {a['entries']} → {b['entries']} |")
    wire = {arm: {} for arm in ("main", "candidate")}
    for arm in wire:
        for path in (root / arm / "wire").glob("*.json"):
            wire[arm][path.stem] = json.loads(path.read_text())
    if any(wire.values()):
        lines += [
            "", "## Process-evaluator wire", "",
            "Actual negotiated binary responses, including frame headers. First and reused "
            "definitions are separate. These are byte counts, not pipe-latency measurements; "
            "the complete binary-evaluator timings above include both sides of the adapter.", "",
            "| Fixture / arm / output | First response bytes | Reused response bytes | Request bytes |",
            "|---|---:|---:|---:|",
        ]
        for arm, fixtures in wire.items():
            for fixture, result in sorted(fixtures.items()):
                for full in (False, True):
                    rows = [r for r in result["responses"] if r["full"] == full]
                    sizes = [sum(r[k] for k in ("header_bytes", "json_bytes", "binary_bytes")) for r in rows]
                    lines.append(f"| {fixture} / {arm} / {'full' if full else 'values'} | "
                                 f"{sizes[0]:,} | {sizes[1]:,} | {rows[0]['input_bytes']:,} |")
        lines += ["", "Values-only requests were also checked to contain no observable payload. "
                  "Upstream event counters from a separate 16-point diagnostic request are retained "
                  "in each wire JSON; omitting observable output does not imply that all event "
                  "construction is skipped."]

    storage = {}
    for arm in ("main", "candidate"):
        for path in (root / arm / "storage").glob("r*/measurements.json"):
            for row in json.loads(path.read_text()):
                storage.setdefault(row["case"], {}).setdefault(arm, {})[row["repeat"]] = row
    if storage:
        lines += [
            "", "## Pre-encoded database storage", "",
            "Warm-cache COPY followed by ordered SELECT of the actual compressed result bytes. "
            "Encoding, decoding, fencing and scheduler work are excluded; client transport is "
            "included. This isolates storage traffic and does not predict complete-task throughput.", "",
            "| Payload | Pairs | Main → migration rows/s | Paired ratio (range) | Bytes/row main → migration | WAL/row main → migration |",
            "|---|---:|---:|---:|---:|---:|",
        ]
        for case, arms in sorted(storage.items()):
            if len(arms) != 2:
                continue
            indices = sorted(arms["main"].keys() & arms["candidate"].keys())
            if not indices:
                continue
            rates, sizes, wal = {}, {}, {}
            for arm in arms:
                rows = [arms[arm][i] for i in indices]
                rates[arm] = [r["batches"] / r["seconds"] for r in rows]
                sizes[arm] = median(r["payload_bytes"] for r in rows)
                wal[arm] = median(sum(p["wal_bytes"] for p in r["passes"]) / r["batches"] for r in rows)
            ratios = [b / a for a, b in zip(rates["main"], rates["candidate"])]
            lines.append(f"| {case} | {len(indices)} | {median(rates['main']):,.1f} → {median(rates['candidate']):,.1f} | "
                         f"{median(ratios):.3f}× ({min(ratios):.3f}–{max(ratios):.3f}) | "
                         f"{sizes['main']:,.0f} → {sizes['candidate']:,.0f} | {wal['main']:,.0f} → {wal['candidate']:,.0f} |")

    covariance = {}
    for path in root.glob("covariance-*.json"):
        for row in json.loads(path.read_text()):
            mode = row["mode"] if isinstance(row["mode"], str) else json.dumps(row["mode"], sort_keys=True)
            covariance.setdefault((row["bins"], mode), []).append(row)
    if covariance:
        lines += [
            "", "## Covariance and exact rebinning (migration only)", "",
            "65,536 prepared draws fill two adjacent bins with correlated signed contributions. "
            "The input is identical across covariance modes. Exact factor-two rebinned sums and "
            "second moments are checked; without covariance, requesting exact rebinning must fail. "
            "Main has no equivalent statistics, so no main/migration speedup is claimed.", "",
            "| Bins / mode | Repeats | Accumulate (ms) | Encode (ms) | Merge (ms) | Snapshot (ms) | Rebin (ms) | Delta bytes | Snapshot JSON bytes |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for (bins, mode), rows in sorted(covariance.items()):
            times = [median(r[k + "_seconds"] for r in rows) * 1000 for k in ("accumulate", "encode", "merge", "snapshot", "rebin")]
            lines.append(f"| {bins} / {mode} | {len(rows)} | " + " | ".join(f"{t:.3f}" for t in times)
                         + f" | {median(r['delta_bytes'] for r in rows):,.0f} | {median(r['snapshot_bytes'] for r in rows):,.0f} |")
    return lines
