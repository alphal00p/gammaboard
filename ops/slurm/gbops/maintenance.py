"""Stop checks and explicit database reset."""

from datetime import datetime, timezone
import json
from pathlib import Path
import shutil
import tomllib
import uuid

from . import settings
from .deployment import database_paths, execution_digest, owns, write_json


def require_idle(manifest, slurm):
    if manifest is None:
        return
    if any(owns(job, manifest) for job in slurm.active()):
        raise RuntimeError("deployment still has Slurm jobs; run down first")
    if manifest["state"] == "stopped":
        return
    if manifest.get("control_submission") == "prepared":
        return
    job = (
        slurm.lookup(manifest["control_job_id"], manifest["created_at"][:10])
        if manifest.get("control_job_id")
        else None
    )
    if job is None or not owns(job, manifest, "control") or not job.terminal:
        raise RuntimeError(
            "deployment shutdown is not confirmed; run down or resolve-control first"
        )


def frozen_instance(manifest):
    instance = tomllib.loads(Path(manifest["instance_file"]).read_text())
    if execution_digest(instance) != manifest["instance_execution_digest"]:
        raise ValueError("deployment instance snapshot was modified; refusing database reset")
    return instance


def reset_database(deployments, slurm, discard=False):
    # Caller holds the workspace lock, excluding startup and new submissions.
    manifest = deployments.load()
    require_idle(manifest, slurm)
    paths = database_paths(frozen_instance(manifest) if manifest else settings.instance_definition())
    active = slurm.active()
    for path in deployments.root.glob("*/manifest.json"):
        other = json.loads(path.read_text())
        if other["workspace"] == str(deployments.workspace) and any(
            owns(job, other) for job in active
        ):
            raise RuntimeError("another deployment of this workspace still has Slurm jobs")
    if manifest is None and paths["data_dir"].exists() and any(paths["data_dir"].iterdir()):
        raise RuntimeError(
            "untracked database: no recorded deployment owns it; maintain its data manually"
        )
    root = deployments.workspace / "resources/db"
    if root.resolve() != root:
        raise ValueError("database root must not contain symlinks")
    selected = []
    for path in paths.values():
        # Never follow a private override or symlink into physics/config/image trees.
        if (
            path.is_symlink()
            or not path.resolve().is_relative_to(root.resolve())
            or path.resolve() == root.resolve()
        ):
            raise ValueError(f"database reset requires a path strictly inside {root}: {path}")
        if path.exists():
            selected.append(path)
    selected = list(dict.fromkeys(selected))
    selected = [p for p in selected if not any(p != q and p.is_relative_to(q) for q in selected)]
    archive = (
        deployments.workspace
        / "artifacts/database-archives"
        / (datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S") + "-" + uuid.uuid4().hex[:8])
    )
    if selected and not discard:
        archive.mkdir(parents=True, mode=0o700)
        write_json(
            archive / "archive.json",
            {
                "deployment": manifest,
                "paths": [
                    {"source": str(path), "archived": f"{i}-{path.name}"}
                    for i, path in enumerate(selected)
                ],
            },
        )
        if manifest:
            shutil.copy2(manifest["instance_file"], archive / "instance.toml")
    for i, path in enumerate(selected):
        if discard:
            if path.is_dir():
                shutil.rmtree(path)
            else:
                path.unlink()
        else:
            path.rename(archive / f"{i}-{path.name}")
    return {
        "discarded": discard,
        "paths": [str(p) for p in selected],
        "archive": str(archive) if selected and not discard else None,
    }


def require_stopped(workspace, slurm):
    """Replacing any service/runtime image requires stopping the whole workspace."""
    # Every deployment registers its manifest in the workspace when it is created.
    manifests = [
        json.loads(Path(json.loads(path.read_text())["manifest"]).read_text())
        for path in (Path(workspace) / "deployments").glob("registry-*.json")
    ]
    if any(owns(job, manifest) for job in slurm.active() for manifest in manifests):
        raise RuntimeError("workspace still has Slurm jobs; run down for each deployment first")
    for manifest in manifests:
        if manifest["state"] != "stopped":
            require_idle(manifest, slurm)
