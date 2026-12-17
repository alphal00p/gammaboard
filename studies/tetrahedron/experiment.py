#!/usr/bin/env python3
"""Run the repetitions on a private local GammaBoard instance.

Each repetition trains and samples the two catalog run cards once, with its own
seeds, and appends one line to `repetitions.jsonl`. A rerun skips the
repetitions that file already holds.
"""
import argparse
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib

PACKAGE = Path(__file__).resolve().parent
ROOT = PACKAGE.parents[1]
GB = ROOT / "target/release/gb"
SERVICE = ROOT / "target/release/gammaboard"
CARDS = {
    "ordinary": ROOT / "resources/templates/runs/tetrahedron-unstratified.toml",
    "stratified": ROOT / "resources/templates/runs/tetrahedron-native.toml",
}
COMPONENTS = ["x", "y", "z"]
EVALUATORS_PER_RUN = 2
# One sampler and its evaluators for each of the two runs of a repetition.
WORKERS = 2 * (1 + EVALUATORS_PER_RUN)


def seeds(base_seed, repetition):
    """Four distinct seeds per repetition, none shared between repetitions.

    Havana seeds Xoshiro256** through SplitMix64, so distinct integer seeds
    give statistically independent streams.
    """
    first = base_seed + 4 * repetition
    return {
        "ordinary": {"seed": first, "inference_seed": first + 1},
        "stratified": {"seed": first + 2, "inference_seed": first + 3},
    }


def card(template, replacements):
    """The catalog card with some of its `replacements` defaults overridden."""
    text = template.read_text()
    values = tomllib.loads(text)["replacements"] | replacements
    line = "replacements = { " + ", ".join(f"{k} = {v}" for k, v in values.items()) + " }"
    text, count = re.subn(r"^replacements = .*$", lambda _: line, text, flags=re.MULTILINE)
    if count != 1:
        raise ValueError(f"{template} must have exactly one replacements line")
    return text


def command(argv):
    done = subprocess.run(list(map(str, argv)), capture_output=True, text=True)
    if done.returncode:
        raise RuntimeError(f"{argv[0]} failed:\n{done.stdout}\n{done.stderr}")
    return done.stdout


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Instance:
    """A GammaBoard deployment in a temporary directory, removed after success.

    The directory is temporary because PostgreSQL limits the length of its
    socket path; everything worth keeping is written to the results directory.
    """

    def __enter__(self):
        self.directory = Path(tempfile.mkdtemp(prefix="gb-tetrahedron-"))
        self.file = self.directory / "instance.toml"
        self.file.write_text(f"""name = "tetrahedron-validation"
[paths]
state_dir = "control"
log_dir = "logs"
temp_dir = "tmp"
template_dir = {json.dumps(str(ROOT / "resources/templates"))}
resource_roots = [{json.dumps(str(self.directory))}]
[database]
mode = "managed"
host = "127.0.0.1"
port = {free_port()}
name = "tetrahedron"
user = "postgres"
data_dir = "postgres"
socket_dir = "socket"
[server]
host = "127.0.0.1"
api_port = {free_port()}
dashboard_dir = {json.dumps(str(ROOT / "dashboard/build"))}
""")
        try:
            self.gb("start", "--api-only", "--workers", WORKERS, "--wait")
        except BaseException as error:
            self.__exit__(error)
            raise
        return self

    def __exit__(self, error=None, *_):
        self.gb("stop")
        if error is None:
            shutil.rmtree(self.directory)
        else:
            print(f"kept the instance for diagnosis: {self.directory}", file=sys.stderr)

    def gb(self, *arguments):
        environment = dict(os.environ, GAMMABOARD_SERVICE_BINARY=str(SERVICE))
        done = subprocess.run(
            [str(GB), "--instance", str(self.file), "--json", *map(str, arguments)],
            capture_output=True, text=True, env=environment,
        )
        if done.returncode:
            raise RuntimeError(f"gb {' '.join(map(str, arguments))} failed:\n{done.stdout}\n{done.stderr}")
        return json.loads(done.stdout)

    def start(self, name, text):
        file = self.directory / f"{name}.toml"
        file.write_text(text)
        created = self.gb("run", "create", file, "--name", name, "--start",
                          "--max-evaluators", EVALUATORS_PER_RUN, "--timeout", "60s")
        return created["created"]["run_id"]

    def finished(self, run_id):
        self.gb("run", "wait", run_id, "--until", "completed", "--timeout", "30m")
        return self.gb("run", "results", run_id)


def inference(result, samples):
    """The inference task of a completed run, after checking nothing went wrong."""
    run = result["run"]
    if run["lifecycle_state"] != "completed" or run["failed_batches"]:
        raise RuntimeError(f"run {run['run_id']} ({run['run_name']}): state "
                           f"{run['lifecycle_state']}, {run['failed_batches']} failed batches")
    task = next(task for task in result["tasks"] if task["name"] == "inference")
    rows = {row["component"]: row for row in task["measurement"]["results"]}
    if list(rows) != COMPONENTS:
        raise RuntimeError(f"run {run['run_id']}: unexpected components {list(rows)}")
    numbers = []
    for row in rows.values():
        if row["sample_count"] != samples:
            raise RuntimeError(f"run {run['run_id']}: {row['sample_count']} samples, expected {samples}")
        numbers += [row["value"], row["uncertainty"]]
        if row.get("pooled"):
            numbers += [row["pooled"]["mean"], row["pooled"]["error"]]
    if not all(isinstance(number, float) and math.isfinite(number) for number in numbers):
        raise RuntimeError(f"run {run['run_id']}: missing or non-finite estimate: {rows}")
    return task, list(rows.values())


def ordinary_record(result, samples):
    _, rows = inference(result, samples)
    if any(row["estimator"] != "pooled" for row in rows):
        raise RuntimeError("the ordinary run must report the pooled estimator")
    return {
        "run_id": result["run"]["run_id"],
        "estimate": [row["value"] for row in rows],
        "error": [row["uncertainty"] for row in rows],
    }


def stratified_record(result, samples):
    """Both estimators of the same inference draws, and the stratum statistics."""
    task, rows = inference(result, samples)
    if any(row["estimator"] != "stratified" for row in rows):
        raise RuntimeError("the stratified run must report the stratified estimator")
    output = task["snapshot"]["persisted_output"]
    strata = output["strata"]
    return {
        "run_id": result["run"]["run_id"],
        "estimate": [row["value"] for row in rows],
        "error": [row["uncertainty"] for row in rows],
        "pooled_estimate": [row["pooled"]["mean"] for row in rows],
        "pooled_error": [row["pooled"]["error"] for row in rows],
        # The frozen probability of requesting each stratum, in GammaBoard's
        # stratum order ("0,0", "0,1", "1,0", "1,1").
        "probabilities": output["plan"]["probabilities"],
        "attempts": [stratum["attempts"] for stratum in strata],
        "matches": [stratum["matches"] for stratum in strata],
        # Mean of p_k * w * f * chi_k over all attempts requesting stratum k.
        "stratum_means": [stratum["mean"][: len(COMPONENTS)] for stratum in strata],
    }


def session(instance):
    """What produced the repetitions recorded from here on."""
    return {
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "source_revision": command(["git", "-C", ROOT, "rev-parse", "HEAD"]).strip(),
        "uncommitted_changes": command(["git", "-C", ROOT, "status", "--porcelain"]).splitlines(),
        "service_build": instance.gb("build-info", "--server"),
        "postgresql": command(["pg_ctl", "--version"]).strip(),
        "python": platform.python_version(),
        "platform": platform.platform(),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("config", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    config = tomllib.loads(args.config.read_text())
    args.output.mkdir(parents=True, exist_ok=True)
    provenance_file = args.output / "provenance.json"
    records_file = args.output / "repetitions.jsonl"

    provenance = {"config": config, "sessions": []}
    if provenance_file.exists():
        provenance = json.loads(provenance_file.read_text())
        if provenance["config"] != config:
            sys.exit(f"{args.output} holds results of another configuration: {provenance['config']}")
    done = set()
    if records_file.exists():
        done = {json.loads(line)["repetition"] for line in records_file.read_text().splitlines()}
    todo = [r for r in range(config["repetitions"]) if r not in done]
    if not todo:
        print(f"all {config['repetitions']} repetitions are recorded in {records_file}")
        return

    budgets = {"train_samples": config["train_samples"], "sample_samples": config["inference_samples"]}
    with Instance() as instance:
        provenance["sessions"].append(session(instance))
        provenance_file.write_text(json.dumps(provenance, indent=2) + "\n")
        for repetition in todo:
            started = time.monotonic()
            repetition_seeds = seeds(config["base_seed"], repetition)
            # Both runs are started before either is awaited, so they overlap.
            run_ids = {
                kind: instance.start(f"{kind}-{repetition:04d}",
                                     card(CARDS[kind], budgets | repetition_seeds[kind]))
                for kind in CARDS
            }
            results = {kind: instance.finished(run_id) for kind, run_id in run_ids.items()}
            record = {
                "repetition": repetition,
                "seeds": repetition_seeds,
                "ordinary": ordinary_record(results["ordinary"], config["inference_samples"]),
                "stratified": stratified_record(results["stratified"], config["inference_samples"]),
            }
            with records_file.open("a") as stream:
                stream.write(json.dumps(record) + "\n")
            print(f"repetition {repetition + 1}/{config['repetitions']} "
                  f"in {time.monotonic() - started:.0f} s", flush=True)


if __name__ == "__main__":
    main()
