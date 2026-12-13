"""One GammaLoop pipeline task on a private deployment: card, environment, run and result check."""
from dataclasses import dataclass
import json
import os
import time
from types import SimpleNamespace

from benchmarks import common
from benchmarks.common import histograms, inline
from benchmarks.synthetic import suite
from benchmarks.hepkit.observe import Observer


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
performance_snapshot_interval_ms = 2000
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 2000
performance_snapshot_interval_ms = 2000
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
    for name, histogram in histograms(output).items():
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
    os.environ["GAMMABOARD_EXTERNAL_VERSIONS"] = json.dumps(dict(gammaloop_revision=data["gammaloop_revision"]))
    for k in ["GAMMABOARD_ENDPOINT", "GAMMABOARD_INSTANCE", "GAMMABOARD_TOKEN", "PYTHONPATH", "PYTHONHOME"]:
        os.environ.pop(k, None)
    for k in ["OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS"]:
        os.environ[k] = "1"
    os.environ["TOKIO_WORKER_THREADS"] = "2"


def pair_cpus(root,key,count):
    affinity=root/'affinities'/f'{key}.json'
    affinity.parent.mkdir(exist_ok=True)
    if not affinity.exists():
        common.write_json(affinity,dict(cpus=common.idle_cpus(common.physical_cpus(),count),selected_at=time.time()))
    return json.loads(affinity.read_text())['cpus']


def task(root, cpus, arm, case, repeat, phase, port_offset=None):
    environment(root, arm)
    output = root / arm / phase; output.mkdir(exist_ok=True)
    path = output / f"trial-{repeat:02d}-{case.key}" / "measurement.json"
    if path.exists():
        row=json.loads(path.read_text())
        row['scientific']=check(json.loads((path.parent/'results.json').read_text()),case)
        return row
    cpus=pair_cpus(root,f'{phase}-{repeat}-{case.key}',max(11,case.workers+3))
    args = SimpleNamespace(output=output, binary=root / arm / "bin/gammaboard", worker=root / arm / "bin/gammaloop_process",
                           port_offset=118 if port_offset is None else port_offset, max_connections=128,
                           card_factory=lambda c, _: card(root, arm, c), scientific_check=check,
                           observer=lambda session, directory: Observer(session,directory,checkpoint_events=bool(case.checkpoint)))
    return suite.run_case(args, case, repeat, cpus)
