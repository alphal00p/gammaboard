from __future__ import annotations

from contextlib import contextmanager
from datetime import datetime, timezone
import copy
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile
import uuid

from . import settings
from .slurm import options, overlay_resources, time_seconds, SIGNAL_MARGIN_SECONDS, SHUTDOWN_SECONDS


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def write_json(path, data):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=".writing-")
    try:
        with os.fdopen(fd, "w") as stream:
            json.dump(data, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        directory = os.open(path.parent, os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


ORIGIN_FIELDS = ("allowed_origins", "allow_loopback_origins")


def execution_digest(instance):
    """Only browser policy can change in a running deployment snapshot."""
    value = copy.deepcopy(instance)
    for key in ORIGIN_FIELDS:
        value.get("server", {}).pop(key, None)
    return hashlib.sha256(json.dumps(value, sort_keys=True, allow_nan=False).encode()).hexdigest()


def write_toml(path, value):
    path = Path(path)
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as temporary:
        temporary.write(toml_dump(value))
        temporary.flush()
        os.fsync(temporary.fileno())
    try:
        os.replace(temporary.name, path)
        directory = os.open(path.parent, os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if os.path.exists(temporary.name):
            os.unlink(temporary.name)


def toml_dump(value):
    def scalar(item):
        if isinstance(item, dict):
            return "{" + ", ".join(json.dumps(k) + " = " + scalar(v) for k, v in item.items()) + "}"
        if isinstance(item, list):
            return "[" + ", ".join(map(scalar, item)) + "]"
        return json.dumps(item, ensure_ascii=False, allow_nan=False)

    lines = []

    def table(mapping, path):
        if path:
            lines.append("[" + ".".join(json.dumps(part) for part in path) + "]")
        for key, item in mapping.items():
            if not isinstance(item, dict):
                lines.append(json.dumps(key) + " = " + scalar(item))
        for key, item in mapping.items():
            if isinstance(item, dict):
                lines.append("")
                table(item, [*path, key])

    table(value, [])
    return "\n".join(lines) + "\n"


def cluster_config():
    data = {
        "control": {"time": "01:00:00", "cpus_per_task": 2, "mem": "4G"},
        "worker": {"time": "01:00:00", "cpus_per_task": 2, "mem": "8G"},
        "build": {"time": "02:00:00", "cpus_per_task": 32, "mem": "128G"},
    }
    local = settings.local_config()
    for name in data:
        data[name] = overlay_resources(data[name], local.get(name, {}))
    if any(key in data["worker"] for key in ("gpus", "gres")):
        raise ValueError(
            "declare worker GPU resources in request groups so capabilities stay canonical"
        )
    for profile in data.values():
        options(profile)
        time_seconds(profile["time"])
        if type(profile.get("cpus_per_task")) is not int or profile["cpus_per_task"] < 1:
            raise ValueError("cpus_per_task must be a positive integer")
    return data


def database_paths(instance):
    """Managed-database state of a resolved instance; its log lives in paths.log_dir."""
    database = instance["database"]
    data = Path(database["data_dir"])
    return {
        "data_dir": data,
        "socket_dir": Path(database["socket_dir"]),
        "marker": data.with_name(data.name + ".gammaboard.json"),
    }


def preflight_database(instance, image):
    paths = database_paths(instance)
    data = paths["data_dir"]
    if data.exists() and any(data.iterdir()):
        marker = paths["marker"]
        saved = json.loads(marker.read_text()) if marker.exists() else {}
        if saved.get("model_version") != image["build_info"]["model_version"]:
            raise ValueError(
                "existing database has an unknown/incompatible model; stop it and run reset-db (or reset-db --discard) first"
            )
    return paths


class Deployments:
    def __init__(self, workspace, root=None):
        self.workspace = Path(workspace).resolve()
        self.root = (
            Path(root)
            if root is not None
            else Path(settings.instance_definition()["paths"]["state_dir"]) / "deployments"
        )
        self.slot = hashlib.sha256(str(self.workspace).encode()).hexdigest()[:16]
        self.pointer = self.root / f"active-{self.slot}.json"

    @contextmanager
    def locked(self):
        self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
        shared_lock = self.workspace / "deployments"
        shared_lock.mkdir(parents=True,exist_ok=True,mode=0o700)
        fd = os.open(shared_lock / "workspace.lock", os.O_CREAT | os.O_RDWR, 0o600)
        with os.fdopen(fd, "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            yield

    def load(self):
        if not self.pointer.exists():
            return None
        record = json.loads(self.pointer.read_text())
        return self.by_id(record["id"])

    def by_id(self, identifier):
        if not isinstance(identifier, str) or not identifier.isalnum():
            raise ValueError("invalid deployment id")
        manifest = json.loads((self.root / identifier / "manifest.json").read_text())
        if manifest["workspace"] != str(self.workspace):
            raise ValueError("deployment does not belong to this workspace")
        return manifest

    def save(self, manifest):
        write_json(self.root / manifest["id"] / "manifest.json", manifest)

    def image(self):
        configured=settings.local_config().get("image")
        image=settings.local_path(configured) if configured else self.workspace/"images/gammaboard.sif"
        metadata=image.with_suffix(".json")
        if not metadata.exists():
            raise ValueError("no built image; run build gammaboard and wait for completion")
        info = json.loads(metadata.read_text())
        if digest(image) != info["sha256"]:
            raise ValueError("image digest does not match its manifest")
        if not info.get("validated") or not info.get("build_info", {}).get("build_id"):
            raise ValueError("image has no validated build identity")
        if type(info["build_info"].get("model_version")) is not int:
            raise ValueError("image does not report its database model")
        return {**info, "path": str(image)}

    def configuration(self, control_time=None):
        local = settings.local_config()
        instance = settings.instance_definition()
        loopback = ("localhost", "127.0.0.1", "::1")
        if instance["database"].get("tuning", {}).get("listen_addresses", "localhost") in loopback:
            raise ValueError("set database.tuning.listen_addresses explicitly for cluster worker access")
        if instance["server"].get("host", "127.0.0.1") in loopback:
            raise ValueError("the current HTTP launcher requires an explicitly cluster-reachable server.host")
        profiles = cluster_config()
        if control_time is not None:
            profiles["control"]["time"] = control_time
        if time_seconds(profiles["control"]["time"]) <= SIGNAL_MARGIN_SECONDS:
            raise ValueError("control time must exceed its 180-second shutdown margin")
        shutdown = instance.get("shutdown", {})
        if (
            shutdown.get("sampler_drain_timeout_seconds", 60)
            + shutdown.get("node_stop_timeout_seconds", 15)
            > SHUTDOWN_SECONDS
        ):
            raise ValueError(
                "control cleanup must fit within the 120-second process shutdown budget"
            )
        env_file = local.get("job_env_file")
        data = {
            "instance": instance,
            "profiles": profiles,
            "environment_digest": digest(settings.local_path(env_file)) if env_file else None,
            "binds": [str(settings.local_path(p)) for p in local.get("binds", [str(self.workspace)])],
        }
        # Browser forwarding ports and origin policy are not deployment identity;
        # reload-origins changes the latter in a running deployment.
        identity = copy.deepcopy(data)
        for key in ORIGIN_FIELDS:
            identity["instance"]["server"].pop(key, None)
        data["hash"] = hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()
        return data

    def create(self, image, config, resume, password=""):
        instance = config["instance"]
        paths = preflight_database(instance, image)
        if instance["server"].get("auth") and not password:
            raise ValueError("set admin_password in the helper configuration for the managed request launcher")
        settings.seed_templates()
        identifier = uuid.uuid4().hex
        directory = self.root / identifier
        directory.mkdir(parents=True, mode=0o700)
        # Queued jobs keep their launcher even after git pull changes the checkout.
        launcher = directory / "launcher"
        settings.snapshot_helper(launcher)
        for name in ("control", "worker"):
            shutil.copy2(settings.OPS_ROOT / "jobs/job.sbatch", launcher / f"{name}.sbatch")
        write_json(directory / "launcher-auth.json", {"password": password})
        environment = settings.snapshot_environment(directory / "job.env")
        instance_path = directory / "instance.toml"
        instance_path.write_text(toml_dump(instance))
        instance_path.chmod(0o600)
        write_json(paths["marker"], {"model_version": image["build_info"]["model_version"]})
        database = instance["database"]
        manifest = {
            "version": 1,
            "deployment_dir": str(directory),
            "instance_file": str(instance_path),
            "instance_execution_digest": execution_digest(instance),
            "job_env_file": environment,
            "job_env_digest": digest(environment) if environment else None,
            "binds": config["binds"],
            "api_port": instance["server"].get("api_port", 4000),
            "database_port": database.get("port", 5400),
            "database_name": database.get("name", "gammaboard"),
            "database_user": database.get("user", "postgres"),
            "id": identifier,
            "workspace": str(self.workspace),
            "resume_workers": resume,
            "created_at": datetime.now(timezone.utc).isoformat(),
            "image": image,
            "config_hash": config["hash"],
            "profiles": config["profiles"],
            "database_paths": {k: str(v) for k, v in paths.items()},
            "control_job_id": None,
            "control_submission": "prepared",
            "state": "starting",
        }
        self.save(manifest)
        write_json(self.workspace/"deployments"/f"registry-{identifier}.json",{"manifest":str(directory/"manifest.json")})
        write_json(self.pointer, {"id": identifier})
        return manifest


def tag(manifest, suffix):
    return f"gb:{manifest['id']}:{suffix}"


def job_name(manifest, suffix):
    return f"gb-{manifest['id']}-{suffix}"


def owns(job, manifest, suffix=None):
    if suffix is None:
        return job.name.startswith(job_name(manifest, "")) and (
            not job.comment or job.comment.startswith(tag(manifest, ""))
        )
    return job.name == job_name(manifest, suffix) and (
        not job.comment or job.comment == tag(manifest, suffix)
    )
