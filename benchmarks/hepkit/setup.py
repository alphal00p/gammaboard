"""Freeze executables/inputs and generate repeatable conditional-domain samples."""
import itertools
import json
from pathlib import Path
import random
import shutil
import subprocess
import tomllib
from benchmarks import common

ROOT = common.ROOT
BASE = ROOT / "artifacts/benchmarks/hepkit-main-baseline"
VALIDATION = ROOT / "artifacts/validation/hepkit-states-20261206"
FIXTURES = ["lo-gl0", "lo-gl1", "gg-hhh", "nlo-os"]


def leaves(domain, prefix=(), probability=1.0):
    if "discrete" in domain:
        bs = domain["discrete"]["branches"]
        for b in bs:
            yield from leaves(b["domain"], (*prefix, b["index"]), probability / len(bs))
    else:
        r = domain["rectangular"]
        cards = r["discrete_cardinalities"]
        for tail in itertools.product(*(range(n) for n in cards)):
            p = probability
            for n in cards:
                p /= n
            yield list((*prefix, *tail)), r["continuous_dims"], p


def replay_fixture(domain, count=8192, seed=1729):
    """The fixed stream replay.py serves: uniform conditional branches and coordinates."""
    choices = list(leaves(domain))
    rng = random.Random(seed)
    samples = []
    # Sampling leaves by their conditional probability preserves the stated proposal.
    for _ in range(count):
        ds, dims, probability = rng.choices(choices, weights=[c[2] for c in choices])[0]
        samples.append(dict(discrete=ds, continuous=[rng.uniform(1e-7, 1-1e-7) for _ in range(dims)], sampler_weight=1/probability))
    assert {tuple(p["discrete"]) for p in samples} == {tuple(c[0]) for c in choices}
    return dict(domain=domain, samples=samples, seed=seed)


def gammaloop_revision(repo):
    return tomllib.loads((repo / "Cargo.toml").read_text())["dependencies"]["gammalooprs"]["rev"]


def setup(out):
    out.mkdir(parents=True, exist_ok=False)
    (out / "inputs").mkdir()
    cpus = common.idle_cpus(common.physical_cpus(), 19)
    manifest = dict(machine=common.machine_metadata(), cpus=cpus, arms={}, inputs={},
                    tolerance=dict(relative=2e-9, absolute=1e-24),
                    proposal="Uniform conditional branch choices and independent coordinates; fixed seed 1729. Repeated streams are throughput fixtures, not convergence estimates.")
    baseline_repo=Path(json.loads((BASE/'provenance.json').read_text())['source_checkout'])
    manifest['replay_python']=str(BASE/'python/bin/python')
    for name, repo, source in [
        ("main", baseline_repo, BASE / "bin"),
        ("candidate", ROOT, ROOT / "target/release"),
    ]:
        arm = out / name
        (arm / "bin").mkdir(parents=True)
        for exe in ["gammaboard", "gb"]:
            shutil.copy2(source / exe, arm / "bin" / exe)
        for exe in ["gammaloop_process", "synthetic_evaluator"]:
            # The GammaLoop worker is its own crate's binary; older trees built it as an example.
            src = source / exe if name == "main" else next(
                (p for p in (ROOT / "target/release" / exe, ROOT / "target/release/examples" / exe) if p.exists()),
                ROOT / "target/release/examples" / exe,
            )
            if exe=='synthetic_evaluator' and not src.exists():continue
            shutil.copy2(src, arm / "bin" / exe)
        shutil.copytree(repo / "migrations", arm / "migrations")
        revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
        info=json.loads(subprocess.check_output([str(arm/'bin/gammaboard'),'--json','build-info']))
        assert info['git_revision']==revision,(name,'application binary does not match checkout')
        manifest["arms"][name] = dict(revision=revision, source_checkout=str(repo), build_info=info,binaries={p.name: common.file_hash(p) for p in (arm / "bin").iterdir()})
        manifest["arms"][name]["gammaloop_revision"] = gammaloop_revision(repo)
        patch = subprocess.check_output(['git','diff','--binary'],cwd=repo)
        (arm/'source.patch').write_bytes(patch)
        manifest["arms"][name]["patch_sha256"] = common.file_hash(arm/'source.patch')
        manifest["arms"][name]["label"] = revision[:8] + (' + retained receivers' if name == 'candidate' else '')
        shutil.copy2(repo/'Cargo.lock',arm/'Cargo.lock')
        # Campaign readout helpers, built in each arm's own checkout.
        for helper in ['campaign_tick','campaign_publish','campaign_fixture']:
            src = repo/'target/release/examples'/helper
            shutil.copy2(src,arm/'bin'/helper)
            manifest['arms'][name]['binaries'][helper] = common.file_hash(arm/'bin'/helper)
        for fixture in FIXTURES:
            env = "main" if name == "main" else "instance-1"
            params = json.loads((VALIDATION / f"{env}-{fixture}-args.json").read_text())
            if fixture == "nlo-os":
                params["graph_groups"] = [1]  # GL02, one graph with four channels.
            common.write_json(arm / f"{fixture}.json", {"kind": "gammaloop", **params})
    for label in FIXTURES:
        domain = json.loads((VALIDATION / f"instance-1-{label}-description.json").read_text())["descriptor"]["domain"]
        old = json.loads((VALIDATION / f"main-{label}-description.json").read_text())["descriptor"]["domain"]
        assert old == domain, (label, "domain differs")
        if label == "nlo-os":
            branch = domain["discrete"]["branches"][1]
            domain["discrete"]["branches"] = [{"index": 0, "domain": branch["domain"]}]
        target = out / "inputs" / f"{label}.json"
        fixture = replay_fixture(domain)
        common.write_json(target, fixture)
        manifest["inputs"][label] = dict(sha256=common.file_hash(target), leaves=len(list(leaves(domain))), samples=len(fixture["samples"]))
    shutil.copy2(VALIDATION / "resource-installation.json", out / "inputs/states.json")
    shutil.copytree(ROOT/'benchmarks/hepkit',out/'inputs/harness-initial',ignore=shutil.ignore_patterns('__pycache__'))
    common.write_json(out / "manifest.json", manifest)
    return manifest


def version_label(root):
    manifest = json.loads((root/'manifest.json').read_text())
    labels = []
    for arm, title in [('main','Main'),('candidate','migration')]:
        data = manifest['arms'][arm]
        revision = data.get('gammaloop_revision', '00d7f4c9' if arm=='main' else '2dcdaab6')
        labels.append(f"{title} `{data.get('label',data['revision'][:8])}` / GammaLoop `{revision[:8]}`")
    return ' versus '.join(labels)


if __name__=='__main__':
    import argparse
    from benchmarks.hepkit.extras import refresh_helpers
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output',type=Path)
    args=parser.parse_args()
    setup(args.output.resolve())
    refresh_helpers(args.output.resolve())
