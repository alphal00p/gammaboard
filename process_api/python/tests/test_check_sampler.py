"""Exercise the checker through real workers, including externally owned artifacts."""

import argparse
import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[2] / "check_sampler.py"
FIXTURES = Path(__file__).with_name("sampler_check_fixtures.py")
ROOT = SCRIPT.parent.parent
spec = importlib.util.spec_from_file_location("sampler_check", SCRIPT)
checker = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = checker
spec.loader.exec_module(checker)


def run_checker(entry_args, tmp_path, args=None, extra=()):
    return subprocess.run(
        [
            sys.executable,
            "-B",
            str(SCRIPT),
            *entry_args,
            "--max-samples",
            "20",
            "--max-calls",
            "16",
            "--timeout",
            "8",
            "--time-limit",
            "90",
            "--init-args",
            json.dumps(args or {}),
            *extra,
        ],
        cwd=tmp_path,
        env={
            **os.environ,
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONPATH": str(ROOT / "process_api/python/src"),
            "OPENBLAS_NUM_THREADS": "1",
        },
        text=True,
        capture_output=True,
        timeout=110,
        check=False,
    )


def run_sampler(name, tmp_path, args=None, extra=()):
    return run_checker([f"{FIXTURES}:{name}"], tmp_path, args, extra)


def row(output, name):
    return next(line for line in output.splitlines() if line.startswith(name + " "))


def passed(result):
    assert result.returncode == 0, result.stdout + result.stderr


def test_inline_lifecycle_and_explicit_empty_stage_leave_no_files(tmp_path):
    result = run_sampler(
        "UniformSampler",
        tmp_path,
        {"training": True},
        ("--stage-init-args", "{}", "--compare-replay"),
    )
    passed(result)
    for name in [
        "Initialization and snapshot",
        "Recovery after missed commit notice",
        "Uncommitted B preserves committed A",
        "Recovery with pending feedback",
        "Checkpoint commit notification",
        "Stage handoff",
        "Source checkpoint after stage handoff",
    ]:
        assert row(result.stdout, name).endswith("PASS")
    assert "responsible for cleaning up" in result.stdout
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize("stage", [{}, {"private": {"destination": True}}])
def test_stage_receives_exact_source_and_destination_args(tmp_path, stage):
    source = {"seed": 91, "save_path": None, "private": {"setting": [1, 2]}}
    result = run_sampler(
        "OpaqueArgsSampler", tmp_path, source, ("--stage-init-args", json.dumps(stage))
    )
    passed(result)
    assert row(result.stdout, "Stage handoff").endswith("PASS")


@pytest.mark.parametrize("executable", [False, True])
def test_artifact_lifecycle_never_reinitializes_or_guesses_paths(tmp_path, executable):
    source = {
        "artifact_store": str(tmp_path / "source"),
        "source_only": [1, 2],
        "training": True,
        "save_path": None,
    }
    destination = {"artifact_store": str(tmp_path / "destination"), "training": False}
    entry = (
        [
            "--command",
            json.dumps([sys.executable, "-B", str(FIXTURES), "ArtifactSampler"]),
        ]
        if executable
        else [f"{FIXTURES}:ArtifactSampler"]
    )
    result = run_checker(
        entry,
        tmp_path,
        source,
        ("--stage-init-args", json.dumps(destination), "--compare-replay"),
    )
    passed(result)
    assert row(result.stdout, "Stage handoff").endswith("PASS")
    assert row(result.stdout, "Source checkpoint after stage handoff").endswith("PASS")
    assert json.loads((tmp_path / "destination/handoff.args").read_text()) == {
        "source_args": source,
        "init_args": destination,
    }
    assert (tmp_path / "source/fresh.marker").is_file()
    assert (tmp_path / "destination/fresh.marker").is_file()
    assert list((tmp_path / "source").glob("*.json"))
    assert not list(tmp_path.rglob("__pycache__"))
    assert {p.name for p in tmp_path.iterdir()} == {"source", "destination"}


def test_failed_stage_initialization_still_checks_source_preservation(tmp_path):
    source = {"artifact_store": str(tmp_path / "source"), "source_only": True}
    result = run_sampler(
        "DestructiveStage", tmp_path, source, ("--stage-init-args", "{}")
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert row(result.stdout, "Stage handoff").endswith("FAIL")
    assert row(result.stdout, "Source checkpoint after stage handoff").endswith("FAIL")


def test_stage_is_not_attempted_without_explicit_args(tmp_path):
    result = run_sampler("BrokenStage", tmp_path)
    passed(result)
    assert row(result.stdout, "Stage handoff").endswith("SKIP")
    assert "Source checkpoint after stage handoff" not in result.stdout


def test_optional_defaults_are_skipped(tmp_path):
    result = run_sampler("InferenceOnly", tmp_path, extra=("--stage-init-args", "{}"))
    passed(result)
    for name in [
        "Checkpoint commit notification",
        "Stage handoff",
        "PDF return contract",
        "Discrete mass return contract",
        "Diagnostics JSON",
        "Persisted output JSON",
    ]:
        assert row(result.stdout, name).endswith("SKIP")
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize(
    "name,feature,args,extra",
    [
        ("NoSnapshot", "Initialization and snapshot", {}, ()),
        ("LargeIntegerSnapshot", "Initialization and snapshot", {}, ()),
        ("BrokenRestore", "Checkpoint restoration", {}, ("--compare-replay",)),
        ("LostFeedback", "Recovery with pending feedback", {"training": True}, ()),
        ("NonIdempotentNotification", "Checkpoint commit notification", {}, ()),
        ("NegativePdf", "PDF return contract", {}, ()),
        ("BadMass", "Discrete mass return contract", {}, ()),
        ("InvalidWeights", "Generation, bounds and shutdown", {}, ()),
        ("OversizedBatch", "Generation, bounds and shutdown", {}, ()),
        ("BrokenStage", "Stage handoff", {}, ("--stage-init-args", "{}")),
    ],
)
def test_contract_violations_fail_with_summary(tmp_path, name, feature, args, extra):
    result = run_sampler(name, tmp_path, args, extra)
    assert result.returncode == 1, result.stdout + result.stderr
    assert row(result.stdout, feature).endswith("FAIL"), result.stdout
    assert "Summary" in result.stdout


def test_replay_is_explicit_and_detects_overwritten_checkpoint(tmp_path):
    result = run_sampler("BrokenRestore", tmp_path)
    passed(result)
    assert "numerical equality not checked" in result.stdout
    result = run_sampler(
        "OverwriteSnapshot",
        tmp_path,
        {"save_path": str(tmp_path / "snapshots")},
        ("--compare-replay",),
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert row(result.stdout, "Uncommitted B preserves committed A").endswith("FAIL")
    assert (tmp_path / "snapshots/overwritten.json").is_file()


@pytest.mark.parametrize(
    "name,args",
    [
        ("CorrelatedSampler", {}),
        ("DelayedSampler", {}),
        ("UniformSampler", {"limit": 5, "training": True}),
    ],
)
def test_no_assumptions_about_support_batch_size_waiting_or_lifetime(
    tmp_path, name, args
):
    result = run_sampler(name, tmp_path, args)
    passed(result)
    if name == "DelayedSampler":
        assert row(result.stdout, "GenerationStatus.WAITING").endswith("PASS")
    if args.get("limit"):
        assert row(result.stdout, "GenerationStatus.FINISHED").endswith("PASS")


@pytest.mark.parametrize(
    "name,args", [("UniformSampler", {"limit": 0}), ("Deadlock", {})]
)
def test_no_samples_is_inconclusive_not_invalid(tmp_path, name, args):
    result = run_sampler(name, tmp_path, args, ("--max-calls", "2"))
    assert result.returncode == 2, result.stdout + result.stderr
    assert row(result.stdout, "Generation, bounds and shutdown").endswith(
        "INCONCLUSIVE"
    )
    assert "FAIL" not in result.stdout.replace("0 FAIL", "")


def test_partial_probability_availability(tmp_path):
    result = run_sampler("PartialPdf", tmp_path, extra=("--batch-sizes", "7"))
    passed(result)
    assert row(result.stdout, "PDF return contract").endswith("PASS")
    result = run_sampler("NoMass", tmp_path)
    passed(result)
    assert row(result.stdout, "Discrete mass return contract").endswith("SKIP")


def test_stratified_queries_use_only_explicit_domain(tmp_path):
    domain = {
        "rectangular": {
            "discrete_cardinalities": [2],
            "continuous_dims": 2,
            "strata_dims": 1,
        }
    }
    extra = ("--require-stratified", "--domain", json.dumps(domain))
    result = run_sampler("UniformSampler", tmp_path, {"training": True}, extra)
    passed(result)
    result = run_sampler("NoMass", tmp_path, extra=extra)
    assert result.returncode == 1, result.stdout + result.stderr
    assert row(result.stdout, "Discrete mass return contract").endswith("FAIL")
    result = run_sampler("UniformSampler", tmp_path, extra=("--require-stratified",))
    assert result.returncode == 2
    assert "needs --domain" in result.stderr


def test_hung_worker_is_killed_and_reported(tmp_path):
    pid_path = tmp_path / "worker.pid"
    result = run_sampler(
        "HungSampler",
        tmp_path,
        {"pid_file": str(pid_path)},
        ("--timeout", "1", "--time-limit", "3"),
    )
    assert result.returncode in (1, 2), result.stdout + result.stderr
    assert "Summary" in result.stdout
    with pytest.raises(ProcessLookupError):
        os.kill(int(pid_path.read_text()), 0)


def test_overall_deadline_is_inconclusive(tmp_path):
    result = run_sampler("HungSampler", tmp_path, extra=("--time-limit", "1"))
    assert result.returncode == 2, result.stdout + result.stderr
    assert "overall time budget exhausted" in result.stdout


def test_explicit_ragged_domain_is_preserved(tmp_path):
    domain = {
        "discrete": {
            "branches": [
                {
                    "index": 2,
                    "domain": {
                        "rectangular": {
                            "discrete_cardinalities": [],
                            "continuous_dims": 1,
                        }
                    },
                },
                {
                    "index": 7,
                    "domain": {
                        "rectangular": {
                            "discrete_cardinalities": [],
                            "continuous_dims": 3,
                        }
                    },
                },
            ]
        }
    }
    result = run_sampler(
        "UniformSampler",
        tmp_path,
        {"training": True},
        ("--domain", json.dumps(domain), "--compare-replay"),
    )
    passed(result)
    displayed = json.loads(
        next(
            line[8:]
            for line in result.stdout.splitlines()
            if line.startswith("Domain: ")
        )
    )
    branches = displayed["discrete"]["branches"]
    assert [branch["index"] for branch in branches] == [2, 7]
    assert [
        branch["domain"]["rectangular"]["continuous_dims"] for branch in branches
    ] == [1, 3]


def test_executable_uses_own_interpreter_and_public_protocol(tmp_path):
    executable = tmp_path / "sampler env" / "bin" / "sampler"
    executable.parent.mkdir(parents=True)
    executable.write_text(
        f"#!{sys.executable}\nimport runpy, sys\n"
        f"assert sys.executable == {sys.executable!r}\n"
        f"sys.argv = [{str(FIXTURES)!r}, 'UniformSampler']\n"
        f"runpy.run_path({str(FIXTURES)!r}, run_name='__main__')\n"
    )
    executable.chmod(0o755)
    before = set(tmp_path.rglob("*"))
    result = run_checker(
        ["./" + str(executable.relative_to(tmp_path))],
        tmp_path,
        {"training": True},
        ("--stage-init-args", "{}"),
    )
    passed(result)
    assert row(result.stdout, "Recovery with pending feedback").endswith("PASS")
    assert row(result.stdout, "Stage handoff").endswith("PASS")
    assert set(tmp_path.rglob("*")) == before


def test_command_array_cwd_and_unadvertised_notifications(tmp_path):
    workdir = tmp_path / "worker directory"
    workdir.mkdir()
    script = workdir / "worker with spaces.py"
    literal_args = ["spaces in argument", "$(touch unwanted); `touch unwanted2`"]
    script.write_text(
        "import os, runpy, sys\n"
        f"assert os.getcwd() == {str(workdir)!r}\n"
        f"assert sys.argv[1:] == {literal_args!r}\n"
        f"sys.argv = [{str(FIXTURES)!r}, 'InferenceOnly', '--legacy']\n"
        f"runpy.run_path({str(FIXTURES)!r}, run_name='__main__')\n"
    )
    before = set(tmp_path.rglob("*"))
    command = [sys.executable, "-B", script.name, *literal_args]
    result = run_checker(
        ["--command", json.dumps(command), "--cwd", str(workdir)],
        tmp_path,
        extra=("--stage-init-args", "{}"),
    )
    passed(result)
    for feature in [
        "Checkpoint commit notification",
        "Stage handoff",
        "PDF return contract",
    ]:
        assert row(result.stdout, feature).endswith("SKIP")
    assert row(result.stdout, "Diagnostics JSON").endswith("PASS")  # {} is valid JSON.
    assert set(tmp_path.rglob("*")) == before


def test_portable_snapshot_values():
    for state in [{}, [], 0, False, {"optional": None}, {"rng": str(2**128)}]:
        checker.validate_snapshot(state)
    for state in [None, {"bad": float("nan")}, {"rng": 2**128}]:
        with pytest.raises((checker.CheckError, ValueError)):
            checker.validate_snapshot(state)


def test_config_files_are_passed_unchanged(tmp_path):
    args = tmp_path / "args.json"
    stage = tmp_path / "stage.json"
    domain = tmp_path / "domain.json"
    args.write_text('{"seed":91,"save_path":null,"private":{"setting":[1,2]}}')
    stage.write_text("{}")
    domain.write_text(
        '{"rectangular":{"discrete_cardinalities":[],"continuous_dims":3}}'
    )
    watched = [args, stage, domain, SCRIPT, FIXTURES]
    before = {p: p.read_bytes() for p in watched}
    result = run_sampler(
        "OpaqueArgsSampler",
        tmp_path,
        extra=(
            "--init-args",
            "@" + str(args),
            "--stage-init-args",
            "@" + str(stage),
            "--domain",
            "@" + str(domain),
        ),
    )
    passed(result)
    assert before == {p: p.read_bytes() for p in watched}
    assert set(tmp_path.iterdir()) == {args, stage, domain}


def test_cli_rejects_removed_assumption_checks_and_invalid_setup():
    for flag in ("--statistics", "--extra-domains"):
        with pytest.raises(SystemExit):
            checker.parse_args(["worker", flag])
    with pytest.raises(SystemExit):
        checker.parse_args(["worker", "--init-args", '{"domain":{}}'])
    for value in ["[]", '"worker --arg"', "[null]", '[""]', '["worker",3]']:
        with pytest.raises(argparse.ArgumentTypeError):
            checker.json_command(value)
