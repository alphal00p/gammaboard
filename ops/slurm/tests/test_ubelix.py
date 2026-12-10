import hashlib
import json
import runpy
from pathlib import Path
import shutil
import subprocess
import sys
from unittest.mock import Mock

import pytest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
import slurm as u
from gbops.deployment import Deployments, tag, job_name, write_json, toml_dump
from gbops.slurm import Job, Slurm, SchedulerError, parse_jobs
from gbops import runtime, settings


def test_old_python_reports_setup_instructions_before_importing_helpers(monkeypatch):
    import builtins

    original_import = builtins.__import__

    def importing(name, *args, **kwargs):
        if name == "tomllib" or name.startswith("gbops"):
            raise AssertionError("unsupported Python must exit before helper imports")
        return original_import(name, *args, **kwargs)

    monkeypatch.setattr(sys, "version_info", (3, 9, 0))
    monkeypatch.setattr(builtins, "__import__", importing)
    with pytest.raises(SystemExit, match="module load Python"):
        runpy.run_path(str(ROOT / "slurm.py"), run_name="__main__")


def merge(base, override):
    result = dict(base)
    for key, value in override.items():
        result[key] = (
            merge(result[key], value)
            if isinstance(value, dict) and isinstance(result.get(key), dict)
            else value
        )
    return result


def configure(**values):
    path = settings.config_path()
    path.write_text(toml_dump(merge(settings.local_config(), values)))
    return path


def write_helper(workspace):
    """Helper configuration in its only form: an explicit instance file."""
    instance = workspace / "gammaboard.toml"
    instance.write_text((settings.OPS_ROOT / "examples/gammaboard.toml").read_text())
    settings.config_path().write_text(
        toml_dump({"workspace_root": str(workspace), "instance_file": str(instance)})
    )
    return instance


@pytest.fixture
def workspace(tmp_path, monkeypatch):
    ops = tmp_path / "checkout/ops/slurm"
    shutil.copytree(ROOT, ops, ignore=shutil.ignore_patterns("__pycache__", "local.toml"))
    shutil.copytree(ROOT.parents[1] / "resources/templates", ops.parents[1] / "resources/templates")
    monkeypatch.setattr(settings, "OPS_ROOT", ops)
    monkeypatch.setattr(settings, "CONFIG_PATH", None)
    monkeypatch.delenv("GAMMABOARD_SLURM_CONFIG", raising=False)
    workspace = tmp_path / "state"
    workspace.mkdir()
    settings.config_path().parent.mkdir()
    write_helper(workspace)
    image = workspace / "images/gammaboard.sif"
    image.parent.mkdir(parents=True)
    image.write_bytes(b"first image")
    write_json(
        image.with_suffix(".json"),
        {
            "path": str(image),
            "sha256": hashlib.sha256(image.read_bytes()).hexdigest(),
            "build_info": {"build_id": "test-build", "model_version": 7},
            "validated": True,
        },
    )
    return workspace


class FakeSlurm(Slurm):
    def __init__(self):
        super().__init__()
        self.jobs = {}
        self.submissions = []
        self.canceled = []
        self.interrupt_after_accept = False
        self.error = False

    def active(self):
        if self.error:
            raise SchedulerError("scheduler unavailable")
        return [j for j in self.jobs.values() if not j.terminal]

    def lookup(self, identifier, since):
        if self.error:
            raise SchedulerError("scheduler unavailable")
        return self.jobs.get(identifier)

    def find(self, comment, since):
        if self.error:
            raise SchedulerError("accounting unavailable")
        return [j for j in self.jobs.values() if j.comment == comment]

    def submit(self, script, **kw):
        identifier = str(100 + len(self.submissions))
        self.submissions.append((script, kw))
        self.jobs[identifier] = Job(identifier, kw["name"], "PENDING", "", kw["comment"])
        if self.interrupt_after_accept:
            self.interrupt_after_accept = False
            raise KeyboardInterrupt()
        return identifier

    def cancel(self, ids):
        self.canceled += ids
        for identifier in ids:
            j = self.jobs[identifier]
            self.jobs[identifier] = Job(j.id, j.name, "CANCELLED", j.node, j.comment)


def create_manifest(workspace):
    store = Deployments(workspace)
    return store.create(store.image(), store.configuration(), False)


def test_templates_are_seeded_once_and_dashboard_edits_survive_new_deployments(workspace):
    u.main(["install-examples"])
    create_manifest(workspace)
    templates = workspace / "resources/templates"
    assert (templates / "runs/installation-smoke.toml").is_file()
    assert (templates / "nodes/cpu-workers.toml").is_file()
    assert {path.name for path in (templates / "runs").glob("*.toml")} == {
        "installation-smoke.toml", "tetrahedron-native.toml", "tetrahedron-unstratified.toml", "tetrahedron-tuning.toml",
        "tetrahedron-scan.toml", "tetrahedron-campaign.toml",
    }
    assert (templates / "runs/support/tetrahedron-trial.toml").is_file()
    common = settings.OPS_ROOT.parents[1] / "resources/templates/runs"
    assert (templates / "runs/tetrahedron-campaign.toml").read_text() == (common / "tetrahedron-campaign.toml").read_text()
    (templates / "nodes/cpu-workers.toml").unlink()
    edited = templates / "runs/installation-smoke.toml"
    edited.write_text('name="custom"\n')
    create_manifest(workspace)
    assert not (templates / "nodes/cpu-workers.toml").exists()
    assert edited.read_text() == 'name="custom"\n'
    private = templates / "runs/private.toml"
    private.write_text('name="private"\n')
    u.main(["install-examples"])
    assert 'name = "installation-smoke"' in edited.read_text()
    assert private.read_text() == 'name="private"\n'
    assert not (templates / "nodes/cpu-workers.toml").exists()


def control(manifest, scheduler, state="RUNNING"):
    j = Job(
        "10",
        job_name(manifest, "control"),
        state,
        "compute-a" if state != "PENDING" else "",
        tag(manifest, "control"),
    )
    scheduler.jobs[j.id] = j
    manifest["control_job_id"], manifest["control_submission"] = j.id, "submitted"
    Deployments(manifest["workspace"]).save(manifest)
    return j


def fake_ready(manifest, *_):
    u.publish_client_instance(manifest,"compute-a")
    return "compute-a", None


def test_workspaces_are_separate_and_pending_down_never_calls_api(workspace, monkeypatch):
    scheduler = FakeSlurm()
    monkeypatch.setattr(u, "wait_ready", fake_ready)
    u.up(u.parser().parse_args(["up"]), scheduler)
    first = Deployments(workspace).load()
    assert len(scheduler.submissions) == 1
    monkeypatch.setattr(u, "Api", Mock(side_effect=AssertionError("pending jobs have no API")))
    u.down(u.parser().parse_args(["down"]), scheduler)
    assert scheduler.canceled == [first["control_job_id"]]
    other = workspace / "other"
    other.mkdir()
    assert Deployments(other).slot != Deployments(workspace).slot


def test_control_submission_is_recovered_without_resubmitting(workspace, monkeypatch):
    scheduler = FakeSlurm()
    scheduler.interrupt_after_accept = True
    monkeypatch.setattr(u, "wait_ready", fake_ready)
    with pytest.raises(KeyboardInterrupt):
        u.up(u.parser().parse_args(["up"]), scheduler)
    assert Deployments(workspace).load()["control_submission"] == "submitting"
    u.up(u.parser().parse_args(["up"]), scheduler)
    assert len(scheduler.submissions) == 1
    assert Deployments(workspace).load()["control_job_id"] == "100"


def test_unknown_control_or_scheduler_error_never_creates_replacement(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    manifest["control_submission"] = "submitting"
    Deployments(workspace).save(manifest)
    scheduler = FakeSlurm()
    with pytest.raises(RuntimeError, match="uncertain"):
        u.up(u.parser().parse_args(["up"]), scheduler)
    scheduler.error = True
    with pytest.raises(SchedulerError):
        u.up(u.parser().parse_args(["up"]), scheduler)
    assert not scheduler.submissions


def test_running_down_only_cancels_its_own_jobs(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    scheduler.jobs["20"] = Job(
        "20", job_name(manifest, "worker"), "RUNNING", "compute-b", tag(manifest, "worker")
    )
    scheduler.jobs["30"] = Job("30", "gb-other-control", "RUNNING", "compute-c", "gb:other:control")
    api = Mock()
    def request(path,payload=None,method="POST"):
        if payload["operation"]=="stop": return {"stop_id":"shutdown-1"}
        assert path=="/v1/manage" and payload=={"operation":"status"}
        scheduler.cancel(["20","10"])
        return {"stop_id":"shutdown-1","stop_result":{"success":True,"phase":"ready_to_exit"}}
    api.request.side_effect=request
    monkeypatch.setattr(u, "Api", lambda *_: api)
    u.down(
        u.parser().parse_args(["down", "--cancel-timeout", "1"]), scheduler
    )
    api.request.assert_any_call("/v1/manage", {"operation":"stop","wait":False,"timeout_ms":None})
    assert scheduler.canceled == ["20", "10"]
    assert not scheduler.jobs["30"].terminal


def test_deployment_freezes_scripts_and_detects_manual_image_replacement(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    launcher = runtime.directory(manifest) / "launcher/slurm.py"
    original = launcher.read_text()
    (settings.OPS_ROOT / "slurm.py").write_text("# changed by git pull\n")
    assert launcher.read_text() == original
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    image = workspace / "images/gammaboard.sif"
    image.write_bytes(b"manually replaced version")
    with pytest.raises(ValueError, match="digest"):
        u.up(u.parser().parse_args(["up"]), scheduler)
    with pytest.raises(RuntimeError, match="image was modified"):
        u.container_command(manifest, ["gammaboard", "build-info"])


def test_custom_tunnel_and_private_instance_are_snapshotted(workspace):
    import tomllib
    private = configure(access={"ssh_target": "user@login.example"})
    source = Path(settings.local_config()["instance_file"])
    instance = tomllib.loads(source.read_text())
    instance["name"] = "private"
    instance["server"].update(api_port=4010, auth={"admin_password_hash": "hash", "session_secret": "secret"})
    source.write_text(toml_dump(instance))
    store = Deployments(workspace)
    config = store.configuration()
    with pytest.raises(ValueError, match="admin_password"):
        store.create(store.image(), config, False)
    manifest = store.create(store.image(), config, False, password="private-password")
    assert store.configuration()["hash"] == config["hash"]
    assert "private" in Path(manifest["instance_file"]).read_text()
    assert "9000:compute-a:4010" in u.tunnel_command("compute-a", 9000, manifest["api_port"])
    credentials = runtime.directory(manifest) / "launcher-auth.json"
    assert credentials.stat().st_mode & 0o777 == 0o600
    assert "private-password" not in json.dumps(manifest)
    instance["name"] = "changed"
    source.write_text(toml_dump(instance))
    private.unlink()  # Workers do not need the checkout or its local configuration.
    command, env = u.container_command(manifest, ["gammaboard", "build-info"])
    assert manifest["image"]["path"] in command
    assert env["APPTAINERENV_GAMMABOARD_DEPLOYMENT_ID"] == manifest["id"]
    assert "changed" not in Path(manifest["instance_file"]).read_text()
    Path(manifest["instance_file"]).write_text('name="tampered"')
    with pytest.raises(RuntimeError, match="snapshot"):
        u.container_command(manifest, [])


def test_empty_comments_and_accounting_names_are_supported_without_inferring_absence():
    output = "10|gb-deploy-control|RUNNING|compute-a|\n"
    assert parse_jobs(output)[0].comment == ""
    runner = Mock(
        side_effect=[
            subprocess.CompletedProcess([], 0, "", ""),
            subprocess.CompletedProcess([], 0, "", ""),
        ]
    )
    assert Slurm(runner).lookup("10", "2026-10-15") is None
    failing = Slurm(Mock(side_effect=SchedulerError("failed")))
    with pytest.raises(SchedulerError):
        failing.lookup("10", "2026-10-15")
    with pytest.raises(SchedulerError):
        parse_jobs("broken")
    with pytest.raises(SchedulerError):
        parse_jobs("1|job|NEW_UNKNOWN_STATE|node|tag")


class FakeApi:
    def __init__(self, count=2):
        self.request_data = {
            "id": "1",
            "lease_token": "token",
            "args": {
                "groups": [
                    {
                        "count": count,
                        "node_names": [f"w-{i}" for i in range(count)],
                        "config": {"gpus": "h100:1", "partition": "gpu"},
                        "capabilities": {"gpu": 1},
                        "max_start_failures": 3,
                    }
                ]
            },
            "workers": [
                {
                    "node_name": f"w-{i}",
                    "submission_key": f"key-{i}",
                    "state": "pending",
                    "job_id": None,
                    "registered": False,
                }
                for i in range(count)
            ],
        }
        self.calls = []

    def request(self, path, payload=None, method="POST"):
        self.calls.append((path, payload))
        if path.endswith("claim-external"):
            if all(
                w["state"] in ("failed", "connected", "canceled")
                for w in self.request_data["workers"]
            ):
                return {"request": None}
            return {"request": json.loads(json.dumps(self.request_data))}
        if path.endswith("progress"):
            worker = next(
                w for w in self.request_data["workers"] if w["node_name"] == payload["node_name"]
            )
            worker["state"] = payload["state"]
            if payload["job_id"]:
                worker["job_id"] = payload["job_id"]
            return {"ok": True}
        return {"ok": True}


def test_interrupted_worker_submission_is_adopted_then_remaining_workers_launch(workspace):
    manifest = create_manifest(workspace)
    manifest["control_job_id"] = "10"
    scheduler = FakeSlurm()
    scheduler.interrupt_after_accept = True
    api = FakeApi()
    with pytest.raises(KeyboardInterrupt):
        u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert api.request_data["workers"][0]["state"] == "submitting"
    assert api.request_data["workers"][1]["state"] == "pending"
    u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert len(scheduler.submissions) == 2
    assert [w["state"] for w in api.request_data["workers"]] == ["submitted", "submitted"]
    assert len({w["job_id"] for w in api.request_data["workers"]}) == 2


def test_ambiguous_submission_is_never_blindly_retried(workspace):
    manifest = create_manifest(workspace)
    api = FakeApi(1)
    api.request_data["workers"][0]["state"] = "submitting"
    scheduler = FakeSlurm()
    u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert not scheduler.submissions
    assert api.request_data["workers"][0]["state"] == "submitting"


def test_ended_job_is_failed_but_registered_worker_is_fulfilled(workspace):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    api = FakeApi(2)
    for i, worker in enumerate(api.request_data["workers"]):
        worker.update(state="submitted", job_id=str(i + 10))
        scheduler.jobs[str(i + 10)] = Job(
            str(i + 10),
            job_name(manifest, worker["submission_key"]),
            "FAILED",
            "compute-a",
            tag(manifest, worker["submission_key"]),
        )
    api.request_data["workers"][1]["registered"] = True
    u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert [w["state"] for w in api.request_data["workers"]] == ["failed", "connected"]
    assert not scheduler.submissions


def test_expired_lease_stops_further_mutation():
    api = FakeApi(1)
    with u.Lease(api, api.request_data) as lease:
        lease.lost.set()
        with pytest.raises(RuntimeError, match="lease"):
            lease.update("w-0", "submitted", "10")
    assert not any(path.endswith("progress") for path, _ in api.calls)


def test_typed_gpu_uses_server_capabilities_and_enables_nv(workspace, monkeypatch):
    request = FakeApi(1).request_data
    spec = u.launch_groups_for_request(request)["w-0"]
    assert u.sbatch_args_from_config(spec["config"]) == ["--partition=gpu", "--gpus=h100:1"]
    monkeypatch.setenv("CUDA_VISIBLE_DEVICES", "1,3")
    monkeypatch.setenv("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
    monkeypatch.delenv("APPTAINERENV_CUDA_VISIBLE_DEVICES", raising=False)
    manifest = create_manifest(workspace)
    command, env = u.container_command(manifest, ["gammaboard"], gpu=spec["capabilities"]["gpu"] > 0)
    assert "--nv" in command
    assert env["APPTAINERENV_CUDA_VISIBLE_DEVICES"] == "1,3"
    assert env["APPTAINERENV_CUDA_DEVICE_ORDER"] == "PCI_BUS_ID"
    _, env = u.container_command(manifest, ["gammaboard"])
    assert "APPTAINERENV_CUDA_VISIBLE_DEVICES" not in env
    for invalid in [
        {"requested_count": 2, "args": {"node_names": ["old"]}},
        {"args": {"groups": []}},
    ]:
        with pytest.raises(ValueError):
            u.launch_groups_for_request(invalid)


def test_scheduler_outage_does_not_terminate_worker(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    manifest["control_job_id"] = "10"
    recipe = workspace / "worker.json"
    recipe.write_text(
        json.dumps(
            {
                "manifest": str(runtime.directory(manifest) / "manifest.json"),
                "database_node": "compute-a",
                "node_name": "worker",
                "max_start_failures": 3,
                "capabilities": {},
            }
        )
    )
    # Persist the control id and simulate one outage followed by natural worker exit.
    Deployments(workspace).save(manifest)
    worker = Mock()
    worker.poll.side_effect = [None, 0, 0, 0]
    worker.returncode = 0
    monkeypatch.setattr(u.subprocess, "Popen", lambda *a, **k: worker)
    monkeypatch.setattr(runtime.signal, "signal", lambda *a: None)

    class FastEvent:
        def wait(self, *_):
            return False

        def set(self):
            pass

    monkeypatch.setattr(u.threading, "Event", FastEvent)
    scheduler = FakeSlurm()
    scheduler.error = True
    assert u.run_worker(argparse_args(spec=str(recipe)), scheduler) == 0
    worker.terminate.assert_not_called()
    worker.kill.assert_not_called()


def argparse_args(**kw):
    from types import SimpleNamespace

    return SimpleNamespace(**kw)


@pytest.mark.parametrize("state", ["PENDING", "FAILED"])
def test_down_cancels_stranded_workers_and_records_completed_shutdown(
    workspace, monkeypatch, state
):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler, state)
    scheduler.jobs["20"] = Job(
        "20", job_name(manifest, "worker"), "PENDING", "", tag(manifest, "worker")
    )
    monkeypatch.setattr(u, "Api", Mock(side_effect=AssertionError("no reachable API")))
    u.down(u.parser().parse_args(["down"]), scheduler)
    assert "20" in scheduler.canceled
    assert Deployments(workspace).load()["state"] == "stopped"
    scheduler.jobs.clear()
    monkeypatch.setattr(u, "wait_ready", fake_ready)
    u.up(u.parser().parse_args(["up"]), scheduler)
    assert Deployments(workspace).load()["id"] != manifest["id"]


def test_shutdown_blocks_watchers_from_submitting_more_workers(workspace):
    manifest = create_manifest(workspace)
    manifest["state"] = "stopping"
    Deployments(workspace).save(manifest)
    api = FakeApi()
    scheduler = FakeSlurm()
    with pytest.raises(RuntimeError, match="stopping"):
        u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert not api.calls and not scheduler.submissions


def test_manual_repair_requires_matching_job_or_confirmed_absence(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    api = FakeApi(1)
    api.request_data["workers"][0]["state"] = "submitting"
    monkeypatch.setattr(u, "Api", lambda *_: api)
    scheduler.jobs["20"] = Job("20", "another-deployment", "RUNNING", "compute-b", "")
    with pytest.raises(ValueError, match="does not match"):
        u.resolve_submission(
            u.parser().parse_args(["resolve-submission", "1", "w-0", "--job-id", "20"]), scheduler
        )
    scheduler.error = True
    with pytest.raises(SchedulerError):
        u.resolve_submission(
            u.parser().parse_args(["resolve-submission", "1", "w-0", "--not-submitted"]), scheduler
        )
    assert api.request_data["workers"][0]["state"] == "submitting"
    scheduler.error = False
    u.resolve_submission(
        u.parser().parse_args(["resolve-submission", "1", "w-0", "--not-submitted"]), scheduler
    )
    assert api.request_data["workers"][0]["state"] == "pending"
    assert not scheduler.submissions


def test_force_down_works_without_api_and_waits_for_workers_before_control(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    scheduler.jobs["20"] = Job(
        "20", job_name(manifest, "worker"), "RUNNING", "compute-b", tag(manifest, "worker")
    )
    scheduler.jobs["30"] = Job("30", "unrelated-job", "RUNNING", "other", "")
    monkeypatch.setattr(u, "Api", Mock(side_effect=OSError("API unreachable")))
    with pytest.raises(RuntimeError, match="down --force"):
        u.down(u.parser().parse_args(["down"]), scheduler)
    assert scheduler.canceled == []
    assert Deployments(workspace).load()["state"] == "stopping"
    cancel = scheduler.cancel

    def ordered_cancel(ids):
        if "10" in ids:
            assert scheduler.jobs["20"].terminal
        cancel(ids)

    scheduler.cancel = ordered_cancel
    u.down(u.parser().parse_args(["down", "--force"]), scheduler)
    assert scheduler.canceled == ["20", "10"]
    assert not scheduler.jobs["30"].terminal
    assert Deployments(workspace).load()["state"] == "stopped"


def test_force_down_refuses_unknown_or_foreign_control(workspace):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    scheduler.jobs.clear()
    with pytest.raises(RuntimeError, match="unknown"):
        u.down(u.parser().parse_args(["down", "--force"]), scheduler)
    scheduler.jobs["10"] = Job("10", "unrelated", "RUNNING", "other", "")
    with pytest.raises(RuntimeError, match="another deployment"):
        u.down(u.parser().parse_args(["down", "--force"]), scheduler)
    assert not scheduler.canceled


def test_worker_uses_pinned_instance(workspace):
    manifest = create_manifest(workspace)
    u.publish_client_instance(manifest,"compute-a")
    command = runtime.runtime_command(manifest, "compute-a")
    assert command[command.index("--instance") + 1] == manifest["worker_instance_file"]
    import tomllib
    worker=tomllib.loads(Path(manifest["worker_instance_file"]).read_text())
    assert worker["database"]["url"] == "postgresql://postgres@compute-a:5400/gammaboard"


def test_database_reset_requires_shutdown_and_is_scoped_to_the_instance_database(workspace):
    from gbops.maintenance import reset_database

    manifest = create_manifest(workspace)
    paths = manifest["database_paths"]
    data = Path(paths["data_dir"])
    assert data == workspace / "resources/db/postgres"
    data.mkdir(parents=True)
    (data / "PG_VERSION").write_text("15")
    (workspace / "resources/db/other").mkdir()
    (workspace / "resources/db/other/keep").write_text("other database")
    physics = workspace / "resources/states/private"
    physics.mkdir(parents=True)
    (physics / "keep").write_text("physics")
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    deployments = Deployments(workspace)
    with pytest.raises(RuntimeError, match="Slurm jobs"):
        reset_database(deployments, scheduler, discard=True)
    scheduler.cancel(["10"])
    result = reset_database(deployments, scheduler)
    assert Path(result["archive"]).is_dir()
    assert list(Path(result["archive"]).rglob("PG_VERSION"))
    assert (Path(result["archive"]) / "instance.toml").is_file()
    assert not data.exists()
    assert (workspace / "resources/db/other/keep").read_text() == "other database"
    assert (physics / "keep").read_text() == "physics"
    data.mkdir()
    (data / "PG_VERSION").write_text("15")
    assert reset_database(deployments, scheduler, discard=True)["archive"] is None
    assert not data.exists()


def test_database_preflight_rejects_old_model_and_reset_rejects_escape(workspace):
    from gbops.deployment import preflight_database
    from gbops.maintenance import reset_database

    manifest = create_manifest(workspace)
    data = Path(manifest["database_paths"]["data_dir"])
    data.mkdir(parents=True)
    (data / "PG_VERSION").write_text("15")
    marker = Path(manifest["database_paths"]["marker"])
    marker.write_text('{"model_version":3}')
    with pytest.raises(ValueError, match="reset-db"):
        preflight_database(settings.instance_definition(), manifest["image"])
    manifest["state"] = "stopped"
    Deployments(workspace).save(manifest)
    shutil.rmtree(data)
    data.symlink_to(workspace / "images", target_is_directory=True)
    with pytest.raises(ValueError, match="strictly inside"):
        reset_database(Deployments(workspace), FakeSlurm(), discard=True)
    assert (workspace / "images/gammaboard.sif").exists()


def test_worker_deadline_is_checked_before_submission_intent(workspace):
    import time

    manifest = create_manifest(workspace)
    write_json(runtime.directory(manifest) / "control-status.json", {"end_time": time.time() + 210})
    api, scheduler = FakeApi(1), FakeSlurm()
    with pytest.raises(RuntimeError, match="ending"):
        u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert api.request_data["workers"][0]["state"] == "pending"
    assert not scheduler.submissions
    write_json(runtime.directory(manifest) / "control-status.json", {"end_time": time.time() + 500})
    u.resolve_launch_requests(manifest, "compute-a", api, scheduler)
    assert "--time=5" in scheduler.submissions[0][1]["options"]


def test_shared_control_status_avoids_per_worker_slurm_polls(workspace):
    import time

    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    runtime.heartbeat(manifest, "running")
    scheduler.lookup = Mock(side_effect=AssertionError("healthy heartbeat needs no scheduler"))
    for _ in range(10):
        assert not runtime.control_finished(manifest, scheduler)
    write_json(
        runtime.directory(manifest) / "control-status.json",
        {"updated_at": time.time() - 100, "id": manifest["id"], "state": "running"},
    )
    scheduler.lookup = Mock(
        return_value=Job(
            "10", job_name(manifest, "control"), "COMPLETED", "", tag(manifest, "control")
        )
    )
    for _ in range(10):
        assert runtime.control_finished(manifest, scheduler)
    assert scheduler.lookup.call_count == 1
    (runtime.directory(manifest) / "scheduler-status.json").unlink()
    scheduler.lookup = Mock(side_effect=SchedulerError("accounting unavailable"))
    with pytest.raises(SchedulerError):
        runtime.control_finished(manifest, scheduler)
    for _ in range(10):
        assert not runtime.control_finished(manifest, scheduler)
    assert scheduler.lookup.call_count == 1


def test_scheduler_snapshot_batches_queue_and_accounting_queries():
    # One squeue for live jobs, then one sacct for everything that is not live.
    runner = Mock(
        side_effect=[
            subprocess.CompletedProcess(
                [], 0, "10|gb-d-control|RUNNING|compute-a|gb:d:control\n", ""
            ),
            subprocess.CompletedProcess(
                [], 0, "11|gb-d-worker|COMPLETED|compute-a|gb:d:worker\n", ""
            ),
        ]
    )
    scheduler = Slurm(runner)
    with scheduler.snapshot():
        for _ in range(20):
            assert scheduler.lookup("10", "2026-10-29").id == "10"
        assert scheduler.lookup("11", "2026-10-29").terminal
        for identifier in ["12", "13"]:
            assert scheduler.lookup(identifier, "2026-10-29") is None
    assert runner.call_count == 2


def test_control_supervises_launcher_and_cleans_its_workers_on_exit(workspace, monkeypatch):
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    scheduler.jobs["99"] = Job("99", "other-job", "RUNNING", "other", "")
    api = FakeApi()
    monkeypatch.setattr(u, "Api", lambda *_: api)
    process = Mock()
    process.poll.side_effect = lambda: 0 if len(scheduler.submissions) == 2 else None
    process.returncode = 0
    monkeypatch.setattr(u.subprocess, "Popen", lambda *args, **kw: process)
    assert (
        u.run_control(
            argparse_args(manifest=str(runtime.directory(manifest) / "manifest.json")), scheduler
        )
        == 0
    )
    assert len(scheduler.submissions) == 2
    assert scheduler.canceled == ["100", "101"]
    status = json.loads((runtime.directory(manifest) / "control-status.json").read_text())
    assert status["state"] == "stopped"
    assert not scheduler.jobs["99"].terminal


def test_stop_process_has_a_bounded_grace_period():
    process = Mock()
    process.poll.return_value = None
    process.wait.side_effect = [subprocess.TimeoutExpired("process", 120), 0]
    runtime.stop_process(process)
    process.terminate.assert_called_once()
    process.kill.assert_called_once()
    assert process.wait.call_args_list[0].kwargs == {"timeout": 120}


def test_custom_capabilities_and_memory_override_survive_profile_defaults(workspace):
    manifest = create_manifest(workspace)
    spec = {
        "config": {"mem_per_cpu": "3G", "custom_feature": 1},
        "capabilities": {"custom_feature": 1},
    }
    config = u.worker_configuration(manifest, spec)
    assert config["mem_per_cpu"] == "3G" and "mem" not in config
    assert "custom_feature" not in config
    worker = {"submission_key": "key"}
    scheduler = FakeSlurm()
    u.submit_worker(manifest, "compute-a", spec, worker, scheduler, config)
    saved = json.loads((runtime.directory(manifest) / "workers/key.json").read_text())
    assert saved["capabilities"] == {"custom_feature": 1, "cpus": 2}


def test_stopping_launcher_records_inflight_receipt_but_stops_next_submission(workspace):
    import threading

    manifest = create_manifest(workspace)
    api, scheduler, stop = FakeApi(), FakeSlurm(), threading.Event()
    submit = scheduler.submit

    def finish_then_stop(*args, **kwargs):
        job = submit(*args, **kwargs)
        stop.set()
        return job

    scheduler.submit = finish_then_stop
    u.resolve_launch_requests(manifest, "compute-a", api, scheduler, stop=stop)
    assert [worker["state"] for worker in api.request_data["workers"]] == ["submitted", "pending"]
    assert api.request_data["workers"][0]["job_id"] == "100"
    assert len(scheduler.submissions) == 1


def test_unconfirmed_worker_cancellation_keeps_control_and_blocks_reset(workspace):
    from gbops.maintenance import reset_database

    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    scheduler.jobs["20"] = Job(
        "20", job_name(manifest, "worker"), "RUNNING", "compute-b", tag(manifest, "worker")
    )
    scheduler.cancel = lambda ids: scheduler.canceled.extend(ids)
    with pytest.raises(RuntimeError, match="still present"):
        u.down(u.parser().parse_args(["down", "--force", "--cancel-timeout", "1"]), scheduler)
    assert scheduler.canceled == ["20"]
    with pytest.raises(RuntimeError, match="Slurm jobs"):
        reset_database(Deployments(workspace), scheduler, discard=True)


def test_reset_refuses_modified_instance_snapshot(workspace):
    import tomllib
    from gbops.maintenance import reset_database

    manifest = create_manifest(workspace)
    snapshot = Path(manifest["instance_file"])
    instance = tomllib.loads(snapshot.read_text())
    instance["database"]["data_dir"] = str(workspace / "resources/db/other")
    snapshot.write_text(toml_dump(instance))
    with pytest.raises(ValueError, match="snapshot was modified"):
        reset_database(Deployments(workspace), FakeSlurm(), discard=True)


def test_reset_refuses_while_an_earlier_deployment_still_has_jobs(workspace):
    from gbops.maintenance import reset_database

    earlier = create_manifest(workspace)
    data = Path(earlier["database_paths"]["data_dir"])
    data.mkdir(parents=True)
    (data / "PG_VERSION").write_text("15")
    scheduler = FakeSlurm()
    control(earlier, scheduler)
    create_manifest(workspace)
    with pytest.raises(RuntimeError, match="Slurm jobs"):
        reset_database(Deployments(workspace), scheduler, discard=True)
    assert (data / "PG_VERSION").exists()


def test_explicit_instance_and_environment_are_frozen_and_client_is_external(workspace, monkeypatch):
    configuration = settings.OPS_ROOT.parent / "private helper.toml"
    instance_path = configuration.parent / "instance.toml"
    env_path = configuration.parent / "environment.sh"
    env_path.write_text("export TEST_ENV=original\n")
    instance = {
        "name": "portable", "externally_managed": True,
        "paths": {"state_dir": str(workspace / "control"), "log_dir": str(workspace / "logs"),
                  "temp_dir": str(workspace / "tmp"), "template_dir": str(workspace / "resources/templates")},
        "database": {"mode": "managed", "tuning":{"listen_addresses":"0.0.0.0"}, "host": "127.0.0.1", "port": 5544, "name": "portable", "user": "postgres",
                     "data_dir": str(workspace / "resources/db/postgres"), "socket_dir": str(workspace / "resources/db/socket")},
        "server": {"host": "0.0.0.0", "api_port": 4044,
                   "dashboard_dir": "/usr/local/share/gammaboard/dashboard"},
    }
    instance_path.write_text(toml_dump(instance))
    configuration.write_text(toml_dump({"instance_file": "instance.toml", "workspace_root": str(workspace),
                                      "job_env_file": "environment.sh", "binds": [str(workspace)],
                                      "access": {"ssh_target": "user@login.example"}}))
    monkeypatch.setattr(settings, "CONFIG_PATH", configuration)
    monkeypatch.chdir(workspace)
    store = Deployments(workspace)
    config = store.configuration()
    manifest = store.create(store.image(), config, False)
    assert Path(manifest["instance_file"]).is_relative_to(workspace / "control/deployments")
    assert manifest["api_port"] == 4044 and manifest["database_port"] == 5544
    assert config["instance"]["externally_managed"] is True
    env_path.write_text("export TEST_ENV=changed\n")
    assert Path(manifest["job_env_file"]).read_text() == "export TEST_ENV=original\n"
    assert "--allow-local-processes" in runtime.runtime_command(manifest)
    assert "--instance" in runtime.runtime_command(manifest)
    client = u.publish_client_instance(manifest, "allocated-node")
    import tomllib
    definition = tomllib.loads(client.read_text())
    assert definition == {"client":{"endpoint":"http://allocated-node:4044"}}
    worker=tomllib.loads(Path(manifest["worker_instance_file"]).read_text())
    assert worker["externally_managed"] is True
    assert worker["database"] == {"mode": "external", "url": "postgresql://postgres@allocated-node:5544/portable"}
    command, _ = runtime.container_command(manifest, runtime.runtime_command(manifest, "allocated-node"))
    assert manifest["worker_instance_file"] in command
    client.write_text("tampered")
    with pytest.raises(RuntimeError, match="snapshot was modified"):
        runtime.container_command(manifest, [])


def test_environment_path_is_explicit_and_missing_file_fails(workspace):
    configure(job_env_file="does-not-exist.sh")
    with pytest.raises(FileNotFoundError):
        Deployments(workspace).configuration()
    script = settings.OPS_ROOT / "jobs/job.sbatch"
    assert "${HOME}" not in script.read_text()
    assert "GAMMABOARD_JOB_ENV_FILE" in script.read_text()


def test_helper_configuration_requires_an_instance_file(workspace):
    helper = settings.local_config()
    del helper["instance_file"]
    settings.config_path().write_text(toml_dump(helper))
    for command in (["up"], ["install-examples"]):
        with pytest.raises(SystemExit, match="set instance_file"):
            u.main(command)


def test_database_requested_cleanup_cancels_only_owned_jobs_then_acknowledges(workspace, monkeypatch):
    manifest=create_manifest(workspace)
    scheduler=FakeSlurm()
    control(manifest,scheduler)
    scheduler.jobs["20"]=Job("20",job_name(manifest,"queued"),"PENDING","",tag(manifest,"queued"))
    scheduler.jobs["30"]=Job("30","unrelated","RUNNING","node","foreign")
    api=Mock()
    u.cleanup_external_jobs(manifest,api,scheduler,"stop-request")
    assert scheduler.canceled==["20"]
    assert scheduler.jobs["30"].state=="RUNNING"
    api.request.assert_called_once_with("/v1/manage",{"operation":"acknowledge_cleanup","request_id":"stop-request"})


def test_api_control_uses_http_and_never_spawns_a_cli(monkeypatch):
    import io
    from unittest.mock import MagicMock
    api=u.Api.__new__(u.Api)
    api.base="http://compute:4000/api"
    api.cookie="session=value"
    response=MagicMock()
    response.__enter__.return_value=io.BytesIO(b'{"cleanup_required": true, "stop_id":"stop-id"}')
    transport=Mock();transport.open.return_value=response
    monkeypatch.setattr(u,"opener",lambda:transport)
    monkeypatch.setattr(u.subprocess,"run",Mock(side_effect=AssertionError("no CLI subprocess")))
    assert api.request("/v1/manage",{"operation":"status"})["stop_id"]=="stop-id"
    request=transport.open.call_args.args[0]
    assert request.full_url=="http://compute:4000/api/v1/manage"
    assert request.get_header("Cookie")=="session=value"


def test_control_signal_keeps_cleanup_handshake_alive(workspace, monkeypatch):
    import threading
    from contextlib import contextmanager
    manifest=create_manifest(workspace)
    scheduler=FakeSlurm()
    control(manifest,scheduler)
    scheduler.jobs["20"]=Job("20",job_name(manifest,"queued"),"PENDING","",tag(manifest,"queued"))
    acknowledged=[]
    process=Mock()
    process.returncode=0
    process.poll.side_effect=lambda: 0 if acknowledged else None
    api=Mock()
    def request(path,payload=None,method="POST"):
        if payload["operation"]=="status": return {"cleanup_required":True,"stop_id":"signal-stop"}
        assert path=="/v1/manage" and payload["operation"]=="acknowledge_cleanup"
        assert scheduler.jobs["20"].terminal
        acknowledged.append(payload["request_id"])
        return {"acknowledged":True}
    api.request.side_effect=request
    monkeypatch.setattr(u,"Api",lambda *_:api)
    monkeypatch.setattr(u.subprocess,"Popen",lambda *a,**kw:process)
    @contextmanager
    def stopping():
        event=threading.Event();event.set();yield event
    monkeypatch.setattr(u,"stopping_on_signal",stopping)
    assert u.run_control(argparse_args(manifest=str(runtime.directory(manifest)/"manifest.json")),scheduler)==0
    assert acknowledged==["signal-stop"]
    process.terminate.assert_called_once()


@pytest.fixture
def explicit_workspace(workspace):
    configure(access={"ssh_target": "user@login.example"})
    return workspace, Path(settings.local_config()["instance_file"])


def test_forwarded_port_changes_reuse_the_same_deployment(explicit_workspace, monkeypatch):
    workspace, path = explicit_workspace
    scheduler = FakeSlurm()
    monkeypatch.setattr(u, "wait_ready", fake_ready)
    u.up(u.parser().parse_args(["up", "--local-port", "8080"]), scheduler)
    first = Deployments(workspace).load()
    u.up(u.parser().parse_args(["up", "--local-port", "45678"]), scheduler)
    assert Deployments(workspace).load()["id"] == first["id"]
    assert len(scheduler.submissions) == 1
    import tomllib
    instance = tomllib.loads(path.read_text())
    instance["server"].update(allow_loopback_origins=False, allowed_origins=["http://localhost:8080"])
    path.write_text(toml_dump(instance))
    config = Deployments(workspace).configuration()
    assert config["instance"]["server"]["allowed_origins"] == ["http://localhost:8080"]
    assert config["hash"] == first["config_hash"]


def test_origin_reload_updates_only_browser_policy_and_preserves_worker_snapshots(explicit_workspace, monkeypatch):
    import tomllib
    workspace, source = explicit_workspace
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    u.publish_client_instance(manifest, "compute-a")
    worker = Path(manifest["worker_instance_file"]).read_bytes()
    original = tomllib.loads(source.read_text())
    original["server"].update(allow_loopback_origins=False, allowed_origins=["https://board.example.org"])
    original["name"] = "unapplied-name-change"
    source.write_text(toml_dump(original))
    api = Mock()
    api.request.return_value = {"allow_loopback_origins": False, "allowed_origins": ["https://board.example.org"]}
    monkeypatch.setattr(u, "Api", lambda *_: api)
    u.reload_origins(u.parser().parse_args(["reload-origins"]), scheduler)
    api.request.assert_called_once_with("/v1/manage", {"operation": "reload_origins"})
    selected = Path(manifest["instance_file"])
    changed = tomllib.loads(selected.read_text())
    assert changed["name"] == "cluster-demo"
    assert changed["server"]["allow_loopback_origins"] is False
    assert changed["server"]["allowed_origins"] == ["https://board.example.org"]
    assert Path(manifest["worker_instance_file"]).read_bytes() == worker
    runtime.container_command(manifest, ["gammaboard", "build-info"])
    changed["server"]["api_port"] += 1
    selected.write_text(toml_dump(changed))
    with pytest.raises(RuntimeError, match="snapshot"):
        runtime.container_command(manifest, [])
    with pytest.raises(RuntimeError, match="snapshot"):
        u.reload_origins(u.parser().parse_args(["reload-origins"]), scheduler)


def test_origin_reload_rolls_back_rejection_but_retains_unknown_outcome(explicit_workspace, monkeypatch):
    import tomllib
    import urllib.error
    workspace, source = explicit_workspace
    manifest = create_manifest(workspace)
    scheduler = FakeSlurm()
    control(manifest, scheduler)
    selected = Path(manifest["instance_file"])
    before = tomllib.loads(selected.read_text())
    instance = tomllib.loads(source.read_text())
    instance["server"]["allowed_origins"] = ["*"]
    source.write_text(toml_dump(instance))
    api = Mock()
    monkeypatch.setattr(u, "Api", lambda *_: api)
    api.request.side_effect = urllib.error.HTTPError("http://compute/api", 400, "invalid origin", {}, None)
    with pytest.raises(urllib.error.HTTPError):
        u.reload_origins(u.parser().parse_args(["reload-origins"]), scheduler)
    assert tomllib.loads(selected.read_text()) == before
    instance["server"]["allowed_origins"] = ["https://board.example.org"]
    source.write_text(toml_dump(instance))
    api.request.side_effect = urllib.error.URLError("lost response")
    with pytest.raises(RuntimeError, match="outcome unknown"):
        u.reload_origins(u.parser().parse_args(["reload-origins"]), scheduler)
    assert tomllib.loads(selected.read_text())["server"]["allowed_origins"] == ["https://board.example.org"]


def test_helper_commands_leave_worker_management_to_gb():
    for command in ["submit-workers", "watch-requests"]:
        with pytest.raises(SystemExit):
            u.parser().parse_args([command])
    for args in [["up", "--fresh-db"], ["down", "--worker-timeout", "0"]]:
        with pytest.raises(SystemExit):
            u.parser().parse_args(args)
    assert u.parser().parse_args(["up", "--restore-workers"]).resume_workers


def test_seeding_an_existing_empty_template_directory(workspace):
    target = settings.template_root()
    target.mkdir(parents=True)
    settings.seed_templates()
    assert (target / "nodes/cpu-workers.toml").is_file()
    assert (target / "runs/tetrahedron-unstratified.toml").is_file()
    assert any((target / "tasks").iterdir())


def test_environment_selects_config_and_explicit_flag_wins(workspace, monkeypatch, tmp_path):
    monkeypatch.setattr(settings, "CONFIG_PATH", None)
    default_config = settings.config_path()
    selected = tmp_path / "config directory" / "slurm.toml"
    selected.parent.mkdir()
    (tmp_path / "environment-state").mkdir()
    (tmp_path / "environment-state/gammaboard.toml").write_text(
        (settings.OPS_ROOT / "examples/gammaboard.toml").read_text()
    )
    selected.write_text(toml_dump({"workspace_root": "../environment-state",
                                   "instance_file": "../environment-state/gammaboard.toml"}))
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", str(selected))
    monkeypatch.chdir(tmp_path)
    u.main(["install-examples"])
    assert settings.config_path() == selected
    assert (tmp_path / "environment-state/resources/templates/runs/tetrahedron-native.toml").exists()
    u.main(["--config", str(default_config), "install-examples"])
    assert settings.workspace_root() == workspace
    assert (workspace / "resources/templates/runs/tetrahedron-native.toml").exists()
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", str(tmp_path / "missing.toml"))
    with pytest.raises(SystemExit, match="helper configuration not found"):
        u.main(["status"])
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", "")
    assert u.parser().parse_args(["status"]).config is None
    monkeypatch.delenv("GAMMABOARD_SLURM_CONFIG")
    assert u.parser().parse_args(["status"]).config is None


def test_batch_entry_points_ignore_config_environment(monkeypatch, tmp_path):
    monkeypatch.setattr(settings, "CONFIG_PATH", None)
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", str(tmp_path / "missing.toml"))
    def frozen(*_):
        assert settings.CONFIG_PATH is None
        return 0
    monkeypatch.setattr(u, "run_control", frozen)
    monkeypatch.setattr(u, "run_worker", frozen)
    monkeypatch.setattr(u.builds, "execute", frozen)
    assert u.main(["run-control", "--manifest", "frozen.json"]) == 0
    assert u.main(["run-worker", "--spec", "frozen.json"]) == 0
    assert u.main(["run-build", "--record", "frozen.json"]) == 0


@pytest.mark.parametrize("role, flag", [("control", "--manifest"), ("worker", "--spec"), ("build", "--record")])
def test_shared_batch_entrypoint_uses_frozen_helper_and_environment(tmp_path, role, flag):
    import os
    helper_dir = tmp_path / ("recipe" if role == "build" else "launcher")
    helper_dir.mkdir()
    output = tmp_path / "called.json"
    helper = helper_dir / "slurm.py"
    helper.write_text("import json,os,sys\nfrom pathlib import Path\nPath(os.environ['TEST_OUTPUT']).write_text(json.dumps([sys.argv[1:],os.environ['FROZEN_VALUE']]))\n")
    env_file = tmp_path / "job.env"
    env_file.write_text("export FROZEN_VALUE=original\n")
    binaries = tmp_path / "bin"
    binaries.mkdir()
    (binaries / "python3").symlink_to(sys.executable)
    record = tmp_path / "record.json"
    record.write_text("{}")
    env = dict(os.environ, PATH=f"{binaries}:{os.environ['PATH']}",
        TEST_OUTPUT=str(output), GAMMABOARD_JOB_ROLE=role,
        GAMMABOARD_MANIFEST=str(record), GAMMABOARD_WORKER_SPEC=str(record),
        GAMMABOARD_BUILD_RECORD=str(record), GAMMABOARD_JOB_ENV_FILE=str(env_file),
        GAMMABOARD_JOB_ENV_SHA256=hashlib.sha256(env_file.read_bytes()).hexdigest())
    subprocess.run(["bash", str(ROOT / "jobs/job.sbatch")], env=env, check=True)
    assert json.loads(output.read_text()) == [[f"run-{role}", flag, str(record)], "original"]
    output.unlink()
    env_file.write_text("export FROZEN_VALUE=tampered\n")
    assert subprocess.run(["bash", str(ROOT / "jobs/job.sbatch")], env=env).returncode != 0
    assert not output.exists()


@pytest.fixture
def uninitialized_checkout(tmp_path, monkeypatch):
    ops = tmp_path / "gammaboard-feature/ops/slurm"
    shutil.copytree(ROOT, ops, ignore=shutil.ignore_patterns("__pycache__"))
    monkeypatch.setattr(settings, "OPS_ROOT", ops)
    monkeypatch.setattr(settings, "CONFIG_PATH", None)
    monkeypatch.delenv("GAMMABOARD_SLURM_CONFIG", raising=False)
    from types import SimpleNamespace
    monkeypatch.setattr(settings.pwd, "getpwuid", lambda _: SimpleNamespace(pw_name="cs22u040"))
    monkeypatch.setenv("USER", "cedric") # Storage/environment names must not choose the SSH login.
    monkeypatch.chdir(tmp_path)
    return ops.parents[1]


@pytest.mark.parametrize("site", ["ubelix", "generic"])
def test_init_defaults_are_sibling_relative_and_infer_the_login(uninitialized_checkout, tmp_path, site):
    import tomllib
    checkout = uninitialized_checkout
    expected = checkout.with_name("gammaboard-feature-workspace")
    # A stale in-checkout config must not override the new default discovery.
    (settings.OPS_ROOT / "local.toml").write_text("workspace_root='wrong'\n")
    assert settings.config_path() == expected / "slurm.toml"
    with pytest.raises(SystemExit, match="slurm.py init"):
        u.main(["status"])
    assert not expected.exists()
    u.main(["init", "--site", site])
    helper = tomllib.loads((expected / "slurm.toml").read_text())
    instance = tomllib.loads((expected / "gammaboard.toml").read_text())
    assert helper["workspace_root"] == "."
    assert helper["image"] == "images/gammaboard.sif"
    assert helper["binds"] == ["."]
    assert helper["access"]["ssh_target"] == "cs22u040@login.example"
    assert instance["paths"]["state_dir"] == "control"
    assert instance["database"]["data_dir"] == "resources/db/postgres"
    assert instance["externally_managed"] is True
    assert all(path.stat().st_mode & 0o777 == 0o600 for path in expected.iterdir())
    assert settings.workspace_root() == expected
    config = Deployments(expected).configuration()
    assert config["binds"] == [str(expected)]
    assert config["instance"]["paths"]["state_dir"] == str(expected / "control")
    assert config["instance"]["database"]["data_dir"] == str(expected / "resources/db/postgres")
    before = {p.name: p.read_bytes() for p in expected.iterdir()}
    with pytest.raises(SystemExit, match="refusing to overwrite"):
        u.main(["init"])
    assert before == {p.name: p.read_bytes() for p in expected.iterdir()}

    # SSH is optional: deployment configuration still resolves without it.
    del helper["access"]["ssh_target"]
    (expected / "slurm.toml").write_text(toml_dump(helper))
    assert settings.ssh_target() is None
    assert "Set access.ssh_target" in u.tunnel_command("compute-a", 8080, 4000)
    assert Deployments(expected).configuration()["instance"] == config["instance"]


def test_init_overrides_workspace_config_and_username(uninitialized_checkout, tmp_path, monkeypatch):
    import tomllib
    work = tmp_path / "custom workspace"
    config = tmp_path / "settings" / "helper.toml"
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", str(tmp_path / "ignored.toml"))
    u.main(["--config", str(config), "init", "--workspace", str(work), "--username", "other-login"])
    helper = tomllib.loads(config.read_text())
    assert helper["workspace_root"] == "../custom workspace"
    assert helper["access"]["ssh_target"] == "other-login@login.example"
    assert settings.workspace_root() == work
    assert settings.instance_definition()["paths"]["state_dir"] == str(work / "control")
    assert not (tmp_path / "ignored.toml").exists()
    selected = tmp_path / "env config" / "slurm.toml"
    monkeypatch.setenv("GAMMABOARD_SLURM_CONFIG", str(selected))
    u.main(["init", "--ssh-target", "different@other.example"])
    assert settings.config_path() == selected
    assert settings.ssh_target() == "different@other.example"
    monkeypatch.delenv("GAMMABOARD_SLURM_CONFIG")
    standalone = tmp_path / "standalone"
    u.main(["init", "--workspace", str(standalone)])
    assert settings.config_path() == standalone / "slurm.toml"


def test_init_never_writes_into_checkout_or_overwrites_partial_setup(uninitialized_checkout, tmp_path):
    checkout = uninitialized_checkout
    for args in [
        ["init", "--workspace", str(checkout)],
        ["init", "--workspace", str(checkout / "nested")],
        ["--config", str(checkout / "slurm.toml"), "init"],
    ]:
        with pytest.raises(SystemExit, match="outside the checkout"):
            u.main(args)
    assert not (checkout / "slurm.toml").exists()
    work = tmp_path / "existing"
    work.mkdir()
    (work / "environment.sh").write_text("private settings")
    with pytest.raises(SystemExit, match="refusing to overwrite"):
        u.main(["init", "--workspace", str(work)])
    assert list(p.name for p in work.iterdir()) == ["environment.sh"]
    with pytest.raises(SystemExit, match="filename must differ"):
        u.main(["--config", str(tmp_path / "gammaboard.toml"), "init"])


def test_template_ssh_host_infers_user_and_explicit_target_overrides(uninitialized_checkout, monkeypatch):
    monkeypatch.setattr(settings, "local_config", lambda: {"access": {"ssh_host": "submit03.unibe.ch"}})
    assert settings.ssh_target() == "cs22u040@submit03.unibe.ch"
    monkeypatch.setattr(settings, "local_config", lambda: {"access": {"ssh_host": "unused", "ssh_target": "custom-alias"}})
    assert settings.ssh_target() == "custom-alias"
