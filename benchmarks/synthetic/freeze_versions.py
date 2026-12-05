"""Freeze clean, explicitly identified builds for a consolidated comparison."""

import argparse
import json
import shutil
import subprocess
from pathlib import Path

from benchmarks import common


def freeze(root, name, repository, release):
    repository = repository.resolve()
    release = release.resolve()
    commit = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=repository, text=True
    ).strip()
    diff = subprocess.check_output(["git", "diff", "HEAD"], cwd=repository, text=True)
    if diff:
        raise ValueError(f"commit {name} before freezing its build")
    info = json.loads(
        subprocess.check_output([str(release / "gammaboard"), "build-info"], text=True)
    )
    if info["git_revision"] != commit:
        raise ValueError(
            f"{name}: executable revision {info['git_revision']} does not match source {commit}"
        )
    target = root / "inputs/versions" / name
    if target.exists():
        manifest = json.loads((target / "manifest.json").read_text())
        if manifest["commit"] != commit or manifest["files"][
            "gammaboard"
        ] != common.file_hash(release / "gammaboard"):
            raise ValueError(f"refusing to replace frozen version {name}")
        for path, digest in manifest["files"].items():
            if common.file_hash(target / path) != digest:
                raise ValueError(f"frozen input changed: {name}/{path}")
    else:
        target.mkdir(parents=True)
        for source, destination in [
            (release / "gammaboard", "gammaboard"),
            (release / "gb", "gb"),
            (release / "examples/synthetic_evaluator", "synthetic_evaluator"),
        ]:
            shutil.copy2(source, target / destination)
        shutil.copytree(repository / "migrations", target / "migrations")
        with (target / "source.tar").open("wb") as archive:
            subprocess.run(
                ["git", "archive", commit], cwd=repository, stdout=archive, check=True
            )
        manifest = {
            "commit": commit,
            "build_info": info,
            "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
            "files": {
                str(p.relative_to(target)): common.file_hash(p)
                for p in target.rglob("*")
                if p.is_file()
            },
        }
        common.write_json(target / "manifest.json", manifest)
    return {
        "commit": commit,
        "binary": str(target / "gammaboard"),
        "binary_sha256": manifest["files"]["gammaboard"],
        "worker": str(target / "synthetic_evaluator"),
        "migrations": str(target / "migrations"),
        "manifest_sha256": common.file_hash(target / "manifest.json"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument(
        "--version",
        nargs=3,
        action="append",
        required=True,
        metavar=("NAME", "REPOSITORY", "RELEASE_DIRECTORY"),
    )
    args = parser.parse_args()
    versions = {}
    for name, repository, release in args.version:
        if name in versions or Path(name).name != name or name in [".", ".."]:
            parser.error("unique simple version names required")
        versions[name] = freeze(
            args.root.resolve(), name, Path(repository), Path(release)
        )
    common.write_json(args.root.resolve() / "versions.json", versions)
    print(json.dumps(versions, indent=2))


if __name__ == "__main__":
    main()
