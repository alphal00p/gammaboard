"""Paired evaluator/result-pipeline suite. Each successful stage is resumable."""
import argparse
from dataclasses import asdict, dataclass, replace
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import time
import traceback
from types import SimpleNamespace

from benchmarks import common
from benchmarks.gammaloop_ab import inline
from benchmarks.synthetic import suite
from benchmarks.hepkit.setup import FIXTURES, BASE
from benchmarks.hepkit.observe import Observer
from benchmarks.hepkit.process import measured


@dataclass(frozen=True)
class Case(suite.Case):
    fixture: str = "nlo-os"
    queue: str = "fixed"
    strata: bool = False
    checkpoint: int = 0

    @property
    def key(self):
        size=f'-b{self.max_batch}' if self.queue=='fixed' and self.max_batch!=1024 else ''
        return f"{self.fixture}-{self.payload}-{self.backend}-{self.queue}{size}-w{self.window}-s{int(self.strata)}-e{self.workers}-cp{self.checkpoint}"


def cases(samples=5000):
    rows = [Case("real", mode, 0, 0, samples, fixture=f) for f in FIXTURES for mode in ["values", "full"]]
    rows += [Case("real", "full", 0, 0, samples, fixture=f, strata=True) for f in ["gg-hhh", "nlo-os"]]
    rows += [Case("real", "full", 0, 0, samples, fixture=f, backend="binary") for f in ["lo-gl0", "nlo-os"]]
    rows += [Case("real", mode, 0, 0, samples, fixture=f, queue="auto") for f in ["lo-gl0", "nlo-os"] for mode in ["values", "full"]]
    rows += [Case("real", mode, 0, w, max(samples, w*2), fixture="nlo-os", queue="auto") for mode in ["values", "full"] for w in [1000, 5000, 20000]]
    assert len(rows) == 22 and len({r.key for r in rows}) == 22
    return rows


def card(root, arm, case):
    evaluator = json.loads((root / arm / f"{case.fixture}.json").read_text())
    if case.backend == "binary":
        params = {k: v for k, v in evaluator.items() if k != "kind"}
        evaluator = dict(kind="process_evaluator", command=[str(root / arm / "bin/gammaloop_process")], args=params)
    interpreter=json.loads((root/'manifest.json').read_text())['replay_python']
    sampler = dict(kind="process_sampler", command=[interpreter, str(common.ROOT / "benchmarks/hepkit/replay.py")],
                   args=dict(path=str(root / "inputs" / f"{case.fixture}.json"), samples=case.samples,
                             window=case.window, strata=case.strata))
    accumulator = "gammaloop" if case.payload == "full" else dict(kind="vector", components=["real", "imag"], training_projection=dict(kind="norm"), moments=4)
    queue = dict(max_batch_size=8192 if case.queue == "auto" else case.max_batch, max_generation_size=20000)
    if case.queue == "fixed":
        queue["fixed_batch_size"] = case.max_batch
    header = f'''name = "{case.key}"
evaluator = {inline(evaluator)}
evaluator_requirements = {{ bench_evaluator = 1 }}
sampler_requirements = {{ bench_sampler = 1 }}
[evaluator_runner_params]
performance_snapshot_interval_ms = 500
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 2000
performance_snapshot_interval_ms = 500
queue = {inline(queue)}
'''
    if case.strata:
        sampler["stratification"] = dict(kind="voronoi", domain=dict(rectangular=dict(strata_dims=1, discrete_cardinalities=[4], continuous_dims=0)),
                                         centers={"0": [1., 0.], "1": [-1., 0.], "2": [0., 1.], "3": [0., -1.]})
        warm = json.loads(json.dumps(sampler)); warm["args"]["samples"] = 256
        header += f'''[[task_queue]]
name = "warmup"
kind = "sample"
publish_result = false
stop_condition = {{ max_samples = 256 }}
accumulator = {{ config = {inline(accumulator)} }}
sampler = {{ config = {inline(warm)} }}
'''
        # A stage starts fresh counters and retains the exact frozen proposal.
        sampler.pop("stratification")
        source = dict(from_stage="warmup", config=sampler)
    else:
        source = dict(config=sampler)
    return header + f'''[[task_queue]]
name = "measure"
kind = "sample"
estimator = "{'stratified' if case.strata else 'pooled'}"
stop_condition = {{ max_samples = {case.samples} }}
checkpoint = {{ interval_seconds = 0.0, interval_samples = {case.checkpoint} }}
accumulator = {{ config = {inline(accumulator)} }}
sampler = {inline(source)}
'''


MOMENTS = ["count", "sum_abs", "sum_cu", "sum_four", "sum_sq", "sum_weighted_value"]


def scientific(output):
    """Common science only, excluding clocks, codec shape and added upstream fields."""
    result = {}
    estimate = output.get("estimate", output)
    for component in estimate.get("components", []):
        result["component/" + component["name"]] = {k: component["state"][k] for k in MOMENTS if k in component["state"]}
    if estimate.get('projection',{}).get('state'):
        state=estimate['projection']['state']['state']
        result['projection']={k:state[k] for k in MOMENTS if k in state}
    for name, histogram in output.get("bundle", {}).get("histograms", {}).items():
        result["histogram/" + name] = {k: histogram[k] for k in ["sample_count", "kind", "x_min", "x_max", "log_x_axis", "phase", "value_transform", "title"] if k in histogram}
        result["histogram/" + name]["bins"] = [
            {k: b[k] for k in ["bin_id", "label", "x_min", "x_max", "entry_count", "sum_weights", "sum_weights_squared"] if k in b}
            for b in [histogram["underflow_bin"], *histogram["bins"], histogram["overflow_bin"]]
        ]
        # Legacy unit snapshots leave flow-bin bounds unspecified. Their limits
        # are fixed by the enclosing continuous histogram, already checked above.
        # Preserve explicit bounds so an incorrect recorded boundary still fails.
        if histogram.get('kind') == 'continuous':
            bins=result['histogram/' + name]['bins']
            if bins[0].get('x_max') is None:
                bins[0]['x_max']=histogram['x_min']
            if bins[-1].get('x_min') is None:
                bins[-1]['x_min']=histogram['x_max']
        result["histogram/" + name]['statistics']=histogram.get('statistics',{})
    # Retain all strata numeric statistics; their layout is common to both versions.
    if output.get("kind") == "stratified":
        for k in ["strata", "stratum_prefixes", "prefix_masses", "moments", "sample_count"]:
            if k in output:
                result[k] = output[k]
        if output.get("pooled"):
            result["pooled"] = scientific(output["pooled"])
        # Each independent run assigns its own UUID to the same frozen proposal.
        result["plan"] = {k:v for k,v in output["plan"].items() if k!='proposal_id'}
        result["histograms"] = [scientific(dict(bundle=h)) for h in output.get("histograms", [])]
    return result


def equal(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        assert a.keys() == b.keys(), (path, a.keys()-b.keys(), b.keys()-a.keys())
        for k in a:
            equal(a[k], b[k], path + "/" + str(k))
    elif isinstance(a, list) and isinstance(b, list):
        assert len(a) == len(b), path
        for i, (x, y) in enumerate(zip(a, b)):
            equal(x, y, path + "/" + str(i))
    elif isinstance(a, (int, float)) and isinstance(b, (int, float)):
        assert math.isfinite(a) and math.isfinite(b) and math.isclose(a, b, rel_tol=2e-9, abs_tol=1e-24), (path, a, b)
    else:
        assert a == b, (path, a, b)


def check(bundle, case):
    task = next(t for t in bundle["tasks"] if t["name"] == "measure")
    assert task["state"] == "completed" and task["samples"] == case.samples
    result = scientific(task["snapshot"]["persisted_output"])
    assert result, "empty scientific result"
    return result


def environment(root, arm):
    os.environ["GAMMABOARD_SERVICE_BINARY"] = str(root / arm / "bin/gammaboard")
    os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(root / arm / "migrations")
    data = json.loads((root/'manifest.json').read_text())['arms'][arm]
    revision = data.get('gammaloop_revision', "00d7f4c9bb39c17f9cf95a122c3219e55daccb98" if arm == "main" else "2dcdaab67220b119d45dc193b27f34b4d3d3302e")
    os.environ["GAMMABOARD_EXTERNAL_VERSIONS"] = json.dumps(dict(gammaloop_revision=revision))
    for k in ["GAMMABOARD_ENDPOINT", "GAMMABOARD_INSTANCE", "GAMMABOARD_TOKEN", "PYTHONPATH", "PYTHONHOME"]:
        os.environ.pop(k, None)
    for k in ["OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS"]:
        os.environ[k] = "1"
    os.environ["TOKIO_WORKER_THREADS"] = "2"


def append(root, filename, row):
    with (root / filename).open("a") as f:
        f.write(json.dumps(row) + "\n")
    print(json.dumps(row), flush=True)


def compare_pair(root,rows,case,repeat,phase):
    try:
        equal(rows[0]['scientific'],rows[1]['scientific'],case.key)
    except AssertionError as error:
        # Retain failed science checks without stopping unrelated measurements.
        append(root,'validation-issues.jsonl',dict(phase=phase,case=case.key,repeat=repeat,status='unresolved',error=str(error)))


def micro(root, cpus):
    for repeat in range(3):
        for fixture in FIXTURES:
            for arm in (["main", "candidate"] if repeat % 2 == 0 else ["candidate", "main"]):
                environment(root, arm)
                out = root / arm / "micro"; out.mkdir(exist_ok=True)
                target = out / f"{fixture}-metadata-r{repeat}.json"
                if not target.exists():
                    command = [str(root / arm / "bin/hepkit_pipeline"), "--config", str(root / arm / f"{fixture}.json"), "--output", str(target), "--metadata"]
                    with target.with_suffix(".log").open("w") as log:
                        subprocess.run(common.pinned_command([cpus[3]], command), check=True, stdout=log, stderr=log, timeout=300)
                value = json.loads(target.read_text())
                append(root, "progress.jsonl", dict(stage="metadata", arm=arm, fixture=fixture, repeat=repeat, seconds=value["seconds"]))
            for size in [128, 1024, 8192]:
                for full in [False, True]:
                    for backend in (["native", "binary"] if fixture in ["lo-gl0", "nlo-os"] else ["native"]):
                        refs = []
                        for arm in (["main", "candidate"] if repeat % 2 == 0 else ["candidate", "main"]):
                            environment(root, arm)
                            out = root / arm / "micro"
                            target = out / f"{fixture}-{backend}-{'full' if full else 'values'}-b{size}-r{repeat}.json"
                            config = root / arm / f"{fixture}.json"
                            if backend == "binary":
                                params = json.loads(config.read_text()); params.pop("kind")
                                config = out / f"{fixture}-binary-config.json"
                                common.write_json(config, dict(kind="process_evaluator", command=[str(root / arm / "bin/gammaloop_process")], args=params))
                            if not target.exists():
                                command = [str(root / arm / "bin/hepkit_pipeline"), "--config", str(config), "--fixture", str(root / "inputs" / f"{fixture}.json"),
                                           "--output", str(target), "--batch", str(size), "--calls", "3"] + (["--full"] if full else [])
                                with target.with_suffix(".log").open("w") as log:
                                    subprocess.run(common.pinned_command([cpus[3]], command), check=True, stdout=log, stderr=log, timeout=900)
                            value = json.loads(target.read_text())
                            refs.append((arm, scientific(value["reference"])))
                            append(root, "progress.jsonl", dict(stage="evaluator", arm=arm, fixture=fixture, backend=backend, full=full, batch=size, repeat=repeat,
                                                               seconds=statistics.median(value["seconds"]), queue_bytes=value["queue_bytes"], schema_bytes=value["schema_bytes"]))
                        equal(refs[0][1], refs[1][1], target.name)
    common.write_json(root / "micro-complete.json", dict(pairs=108, repeats=3))


def pair_cpus(root,key,count):
    affinity=root/'affinities'/f'{key}.json'
    affinity.parent.mkdir(exist_ok=True)
    if not affinity.exists():
        common.write_json(affinity,dict(cpus=common.idle_cpus(common.physical_cpus(),count),selected_at=time.time()))
    return json.loads(affinity.read_text())['cpus']


def task(root, cpus, arm, case, repeat, phase):
    environment(root, arm)
    output = root / arm / phase; output.mkdir(exist_ok=True)
    path = output / f"trial-{repeat:02d}-{case.key}" / "measurement.json"
    if path.exists():
        row=json.loads(path.read_text())
        row['scientific']=check(json.loads((path.parent/'results.json').read_text()),case)
        return row
    cpus=pair_cpus(root,f'{phase}-{repeat}-{case.key}',max(11,case.workers+3))
    args = SimpleNamespace(output=output, binary=root / arm / "bin/gammaboard", worker=root / arm / "bin/gammaloop_process",
                           port_offset=117 if arm == "main" else 118, max_connections=128,
                           card_factory=lambda c, _: card(root, arm, c), scientific_check=check)
    from benchmarks.hepkit.session import Session
    original_session = suite.common.Session
    suite.common.Session = Session
    original = suite.WorkerObserver
    suite.WorkerObserver = lambda session, directory: Observer(session,directory,checkpoint_events=bool(case.checkpoint))
    try:
        return suite.run_case(args, case, repeat, cpus)
    finally:
        suite.WorkerObserver = original
        suite.common.Session = original_session


def pipeline(root, cpus):
    manifest=json.loads((root/'manifest.json').read_text())
    for arm in ['main','candidate']:
        archive=root/arm/'application-source.tar.gz'
        if not archive.exists():
            subprocess.run(['git','archive','--format=tar.gz','--output',str(archive),manifest['arms'][arm]['revision']],cwd=manifest['arms'][arm]['source_checkout'],check=True)
    source=root/'inputs/harness-pipeline'
    if not source.exists():
        shutil.copytree(common.ROOT/'benchmarks/hepkit',source,ignore=shutil.ignore_patterns('__pycache__'))
    # Cheap metadata is a headline; give it six balanced-order process pairs.
    for repeat in range(3,6):
        for fixture in FIXTURES:
            for arm in (["main","candidate"] if repeat%2==0 else ["candidate","main"]):
                environment(root,arm)
                target=root/arm/"micro"/f"{fixture}-metadata-r{repeat}.json"
                if target.exists():continue
                command=[str(root/arm/"bin/hepkit_pipeline"),"--config",str(root/arm/f"{fixture}.json"),"--output",str(target),"--metadata"]
                with target.with_suffix('.log').open('w') as log:
                    measured(common.pinned_command([cpus[3]],command),log,target.with_suffix('.usage.json'),timeout=300)
    budgets = root / "budgets.json"
    if not budgets.exists():
        chosen = []
        for case in cases():
            rates = []
            for arm in ["main", "candidate"]:
                row = task(root, cpus, arm, case, 0, "pilot")
                rate = row.get("interior_samples_per_second", row["samples_per_second"])
                if not case.window:
                    micro = json.loads((root/arm/"micro"/f"{case.fixture}-{'binary' if case.backend=='binary' else 'native'}-{case.payload}-b1024-r0.json").read_text())
                    # Avoid selecting startup-dominated budgets from a short pilot.
                    rate = max(rate, .6*case.workers*1024/statistics.median(micro["seconds"]))
                rates.append(rate)
                append(root, "progress.jsonl", dict(stage="pilot", arm=arm, case=case.key, seconds=row["task_seconds"], samples=case.samples))
            samples = max(100000 if case.window else 8192, math.ceil(min(rates)*40/1024)*1024, 20*case.window)
            if case.window:
                samples = math.ceil(samples/case.window)*case.window
            chosen.append(asdict(replace(case, samples=samples)))
        common.write_json(budgets, chosen)
    chosen = [Case(**v) for v in json.loads(budgets.read_text())]
    for repeat in range(3):
        for case in chosen:
            rows = []
            for arm in (["main", "candidate"] if repeat % 2 == 0 else ["candidate", "main"]):
                row = task(root, cpus, arm, case, repeat, "pipeline")
                rows.append(row)
                append(root, "progress.jsonl", dict(stage="pipeline", arm=arm, case=case.key, repeat=repeat, seconds=row["task_seconds"], samples=case.samples))
            compare_pair(root,rows,case,repeat,'pipeline')
    # Balance order and extend NLO headlines, apparent regressions and noisy cases.
    followup = []
    for case in chosen:
        times = {arm: [json.loads((root/arm/"pipeline"/f"trial-{r:02d}-{case.key}"/"measurement.json").read_text())["task_seconds"] for r in range(3)] for arm in ["main","candidate"]}
        regression = statistics.mean(times["candidate"])/statistics.mean(times["main"]) > 1.05
        noisy = any(statistics.stdev(v)/statistics.mean(v)>0.1 for v in times.values())
        if case.fixture == "nlo-os" or regression or noisy:
            followup.append(case)
    for repeat in range(3,6):
        for case in followup:
            rows=[]
            for arm in (["main","candidate"] if repeat%2==0 else ["candidate","main"]):
                row=task(root,cpus,arm,case,repeat,"pipeline"); rows.append(row)
                append(root,"progress.jsonl",dict(stage="pipeline",arm=arm,case=case.key,repeat=repeat,seconds=row["task_seconds"],samples=case.samples))
            compare_pair(root,rows,case,repeat,'pipeline')
    common.write_json(root / "pipeline-complete.json", dict(conditions=len(chosen), pairs=3*(len(chosen)+len(followup)), extended=[c.key for c in followup]))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("root", type=Path)
    p.add_argument("stage", choices=["micro", "pipeline"])
    a = p.parse_args(); root = a.root.resolve()
    cpus = json.loads((root / "manifest.json").read_text())["cpus"]
    try:
        globals()[a.stage](root, cpus)
    except Exception:
        append(root, "failures.jsonl", dict(stage=a.stage, time=time.time(), error=traceback.format_exc()))
        raise


if __name__ == "__main__":
    main()
