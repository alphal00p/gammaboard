#!/usr/bin/env python3
"""Render cached base environments and an application build from frozen sources."""

import hashlib
import json
from pathlib import Path
import re
import shutil
import sys

recipe, build, family, sha, cpus, scratch, image_cache = sys.argv[1:]
recipe, build, scratch, image_cache = map(Path, (recipe, build, scratch, image_cache))
if int(cpus) < 1:
    raise ValueError("build CPU count must be positive")
pins = json.loads((recipe / "jobs/images.lock.json").read_text())
for item in pins.values():
    repository, separator, checksum = item["image"].partition("@sha256:")
    if (
        not separator
        or ":" in repository.rsplit("/", 1)[-1]
        or not re.fullmatch(r"[0-9a-f]{64}", checksum)
    ):
        raise ValueError(
            "base image must use repository@sha256:<64 hex digits>, without a tag (Apptainer requirement)"
        )
values = {
    "NODE_IMAGE": pins["node"]["image"],
    "RUST_IMAGE": pins["rust"]["image"],
    "DEBIAN_IMAGE": pins["debian"]["image"],
}
form = json.loads((recipe / "jobs/form.lock.json").read_text())
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", form["version"]) or not re.fullmatch(r"[a-f0-9]{64}", form["sha256"]):
    raise ValueError("invalid FORM version/checksum pin")
expected_url = f"https://github.com/form-dev/form/releases/download/v{form['version']}/form-{form['version']}-x86_64-linux.tar.gz"
if form["url"] != expected_url:
    raise ValueError("FORM must use its versioned upstream x86_64 Linux release")
values.update(FORM_VERSION=form["version"], FORM_URL=form["url"], FORM_SHA256=form["sha256"])


def expand(text, replacements):
    for key, value in replacements.items():
        text = text.replace("@" + key + "@", value)
    return text


prepared = {}
for role in ("builder", "runtime"):
    text = expand((recipe / f"jobs/{role}-base.def").read_text(), values)
    key = hashlib.sha256(text.encode()).hexdigest()
    prepared[role] = {"recipe_sha256": key, "path": str(image_cache / f"{role}-{key}.sif")}
    (build / f"{role}-base.def").write_text(text)

template = (recipe / "jobs/service.def").read_text()
# Only the builder environment and application build commands affect Cargo reuse.
# Runtime packages, final-image layout, source revisions, paths and CPU counts do not.
builder_stage = template.split("\nBootstrap:", 1)[0]
cache_key = hashlib.sha256(
    (prepared["builder"]["recipe_sha256"] + "\0" + builder_stage).encode()
).hexdigest()
values.update({
    "BUILDER_IMAGE": prepared["builder"]["path"],
    "RUNTIME_IMAGE": prepared["runtime"]["path"],
    "SOURCE": json.dumps(str(scratch / "src")),
    "REVISION": sha,
    "CPUS": str(int(cpus)),
    "FAMILY": family,
    "CACHE_KEY": cache_key,
    "CARGO_BUILD": "cargo build --release --locked --workspace --bins --features gammaloop --example prepare_gammaloop"
    if family == "gammaboard"
    else "cargo build --release --locked -p gammaloop-api --bin gammaloop --features ufo-import",
})
(build / "service.def").write_text(expand(template, values))
(build / "prepared-images.json").write_text(json.dumps(prepared, indent=2) + "\n")
shutil.copy2(recipe / "jobs/images.lock.json", build / "images.lock.json")
shutil.copy2(recipe / "jobs/form.lock.json", build / "form.lock.json")
shutil.copy2(recipe / "jobs/smoke.sh", build / "smoke.sh")
if family == "gammaboard":
    source = scratch / "src"
    (build / "provider-smoke.def").write_text(expand(
        (recipe / "jobs/provider-smoke.def").read_text(),
        {
            "BUILDER_IMAGE": prepared["builder"]["path"],
            "RUNTIME_IMAGE": prepared["runtime"]["path"],
            # The Python SDK and the Rust SDK it compiles.
            "PROVIDER_SDK": json.dumps(str(source / "process_api")),
            "PROVIDER_DEMO": json.dumps(str(source / "process_api/examples/python_sampler/src/demo_sampler.py")),
            "PROVIDER_RUNNER": json.dumps(str(recipe / "jobs/provider-smoke.py")),
        },
    ))
