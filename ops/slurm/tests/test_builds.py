"""Exercise checkout-based builds using real Git and fake Slurm/Apptainer."""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

import pytest

from test_ubelix import ROOT, FakeSlurm, configure, create_manifest, control, write_helper
import slurm as u
from gbops import builds, settings
from gbops.deployment import Deployments
from gbops.slurm import Job, SchedulerError


def executable(path, contents):
    path.write_text(contents)
    path.chmod(0o755)


def command(args, **kw):
    return subprocess.run(
        args, check=True, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kw
    )


def commit(repo, marker):
    (repo / "marker").write_text(marker)
    command(["git", "-C", str(repo), "add", "."])
    command(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@invalid",
            "commit",
            "-m",
            marker,
        ]
    )
    return command(["git", "-C", str(repo), "rev-parse", "HEAD"]).stdout.strip()


@pytest.fixture
def checkout(tmp_path, monkeypatch):
    repo = tmp_path / "checkout"
    ops = repo / "ops/slurm"
    shutil.copytree(ROOT, ops, ignore=shutil.ignore_patterns("__pycache__", "local.toml"))
    shutil.copytree(ROOT.parents[1] / "resources/templates", repo / "resources/templates")
    generation = repo / "tools/prepare-gammaloop/generation.toml"
    generation.parent.mkdir(parents=True)
    shutil.copy2(ROOT.parents[1] / "tools/prepare-gammaloop/generation.toml", generation)
    (repo / ".gitignore").write_text("ops/slurm/local.toml\n__pycache__/\n")
    command(["git", "init", str(repo)])
    commit(repo, "a")
    workspace = tmp_path / "state"
    monkeypatch.setattr(settings, "OPS_ROOT", ops)
    monkeypatch.setattr(settings, "CONFIG_PATH", None)
    monkeypatch.delenv("GAMMABOARD_SLURM_CONFIG", raising=False)
    workspace.mkdir()
    settings.config_path().parent.mkdir()
    write_helper(workspace)
    bindir = tmp_path / "bin"
    bindir.mkdir()
    (bindir / "python3").symlink_to(sys.executable)
    for scheduler in ("squeue", "sacct"):
        executable(bindir / scheduler, "#!/usr/bin/env bash\nexit 0\n")
    executable(
        bindir / "apptainer",
        r"""#!/usr/bin/env python3
import json,os,re,sys
from pathlib import Path
args=sys.argv[1:]
if args[0]=='build':
    image,definition=Path(args[-2]),Path(args[-1])
    text=definition.read_text()
    with open(os.environ['BUILD_CALLS'],'a') as log:
        log.write(json.dumps({'definition':definition.name,'image':str(image)})+'\n')
    if definition.name=='runtime.def':
        image.write_text(text)
        sys.exit(0)
    scratch=Path(os.environ['GAMMABOARD_BUILD_SCRATCH'])
    assert image.is_relative_to(scratch)
    assert Path(os.environ['APPTAINER_TMPDIR']).is_relative_to(scratch)
    assert args[args.index('--mksquashfs-args')+1]=='-comp gzip -Xcompression-level 1 -processors '+os.environ.get('SLURM_CPUS_PER_TASK','4')
    if definition.name.endswith('-base.def'):
        image.write_text(text)
        if os.environ.get('FAIL_BASE')==definition.name:sys.exit(19)
        sys.exit(0)
    if definition.name=='provider-smoke.def':
        assert '@PROVIDER_' not in text
        assert 'python3-numpy' in text
        image.write_text('provider fixture')
        sys.exit(0)
    assert '@REVISION@' not in text and '@RUST_IMAGE@' not in text
    assert all(Path(path.strip()).is_file() for path in re.findall(r'^From: (.*)$',text,re.M))
    assert 'CARGO_TARGET_DIR="${build_cache}/target"' in text
    binds={value.split(':')[1]:Path(value.split(':')[0]) for i,value in enumerate(args) if i>0 and args[i-1]=='--bind'}
    assert binds['/cache'].name=='download-cache' and binds['/cache'].is_dir()
    assert binds['/build-cache'].name=='build-cache' and binds['/build-cache'].is_dir()
    source=Path(json.loads(re.search(r'%files\n    (".*") /src',text).group(1)))
    assert source.is_relative_to(scratch) and not (source/'ops/slurm/local.toml').exists()
    revision=re.search(r'GAMMABOARD_GIT_REVISION=([a-f0-9]+)',text).group(1)
    image.write_text(json.dumps({'revision':revision,'marker':(source/'marker').read_text()}))
elif args[0]=='exec':
    image=next(Path(arg) for arg in args if arg.endswith('.sif') and Path(arg).is_file())
    if args[-1]=='build-info':
        data=json.loads(image.read_text());print(json.dumps({'git_revision':data['revision'],'build_id':data['revision'],'model_version':7}))
    elif args[-1]=='/smoke/smoke.sh':
        binds={value.split(':')[1]:Path(value.split(':')[0]) for i,value in enumerate(args) if i>0 and args[i-1]=='--bind'}
        assert binds['/smoke/resources/db'].is_relative_to(os.environ['GAMMABOARD_BUILD_SCRATCH'])
        assert (binds['/smoke']/'resources/db').is_dir() and binds['/smoke/resources/db'].is_dir()
        if os.environ.get('FAIL_SMOKE'):sys.exit(1)
        (image.parent/'smoke.result').write_text('passed\n')
    elif args[-2:]==['gammaloop','--help']:print('GammaLoop')
    else:raise AssertionError(args)
elif args[0]=='inspect':assert Path(args[1]).is_file()
else:raise AssertionError(args)
""",
    )
    local = tmp_path / "node-local"
    local.mkdir()
    env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", PYTHONDONTWRITEBYTECODE="1",
               TMPDIR=str(local), BUILD_CALLS=str(tmp_path / "build-calls.jsonl"))
    return repo, workspace, env


def submit(workspace, scheduler, family="gammaboard", *args):
    return builds.submit(workspace, u.parser().parse_args(["build", family, *args]), scheduler)


def execute(workspace, record, env, scheduler, **extra):
    path = workspace / "artifacts/builds" / record["id"] / "build.json"
    result = subprocess.run(
        [sys.executable, str(path.parent / "recipe/slurm.py"), "run-build", "--record", str(path)],
        env=dict(env, **extra),
        capture_output=True,
        text=True,
    )
    old = scheduler.jobs[record["job_id"]]
    scheduler.jobs[old.id] = Job(
        old.id, old.name, "COMPLETED" if result.returncode == 0 else "FAILED", "", old.comment
    )
    return result, json.loads(path.read_text())


def test_all_post_stages_create_cache_bind_destination_before_container_start(tmp_path):
    definition = "\n".join(path.read_text() for path in sorted((ROOT / "jobs").glob("*.def")))
    post_stages = 0
    for index, stage in enumerate(re.split(r"(?m)^Bootstrap:", definition)[1:]):
        if not re.search(r"(?m)^%post\b", stage):
            continue
        post_stages += 1
        rootfs = tmp_path / f"stage {index} rootfs"
        rootfs.mkdir()
        setup = re.search(r"^%setup\n(.*?)(?=^%|\Z)", stage, re.M | re.S)
        if setup:
            command(
                ["sh", "-eu", "-c", setup[1]], env=dict(os.environ, APPTAINER_ROOTFS=str(rootfs))
            )
        # Apptainer enters writable %post only after installing the build-wide bind.
        assert (rootfs / "cache").is_dir(), "cache bind target missing before %post"
        assert (rootfs / "build-cache").is_dir(), "build cache target missing before %post"
    assert post_stages > 0


def test_renderer_rejects_tag_and_digest_before_apptainer(checkout, tmp_path):
    _, _, env = checkout
    lock = settings.OPS_ROOT / "jobs/images.lock.json"
    pins = json.loads(lock.read_text())
    pins["node"]["image"] = pins["node"]["image"].replace("@", ":20-bookworm-slim@")
    lock.write_text(json.dumps(pins))
    rendered = tmp_path / "rendered"
    rendered.mkdir()
    result = subprocess.run(
        [
            sys.executable,
            str(settings.OPS_ROOT / "jobs/render.py"),
            str(settings.OPS_ROOT),
            str(rendered),
            "gammaboard",
            "a" * 40,
            "4",
            str(rendered / "scratch"),
            str(rendered / "image-cache"),
        ],
        env=env,
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0 and "without a tag" in result.stderr
    assert not (rendered / "service.def").exists()


def test_build_replaces_fixed_image_and_failed_smoke_preserves_it(checkout):
    repo, workspace, env = checkout
    scheduler = FakeSlurm()
    first = submit(workspace, scheduler)
    result, saved = execute(workspace, first, env, scheduler)
    assert result.returncode == 0, result.stderr
    image = workspace / "images/gammaboard.sif"
    metadata = image.with_suffix(".json")
    assert saved["state"] == "completed" and saved["image"] == str(image)
    assert json.loads(image.read_text())["marker"] == "a"
    before = image.read_bytes(), metadata.read_bytes()
    revision = commit(repo, "b")
    result, saved = execute(workspace, submit(workspace, scheduler), env, scheduler, FAIL_SMOKE="1")
    assert result.returncode != 0 and saved["state"] == "failed"
    assert (image.read_bytes(), metadata.read_bytes()) == before
    result, saved = execute(workspace, submit(workspace, scheduler), env, scheduler)
    assert result.returncode == 0, result.stderr
    info = json.loads(metadata.read_text())
    assert info["source_revision"] == revision
    assert info["sha256"] == hashlib.sha256(image.read_bytes()).hexdigest()
    assert json.loads(image.read_text())["marker"] == "b"
    assert sorted(p.name for p in image.parent.iterdir()) == ["gammaboard.json", "gammaboard.sif"]
    assert not (Path(info["build_directory"]) / "source.tar").exists()
    assert not (Path(info["build_directory"]) / "src").exists()
    assert not list(Path(env["TMPDIR"]).glob("gb-build-*"))
    assert set(info["prepared_images"]) == {"builder", "runtime"}
    assert (Path(info["build_directory"]) / "timings.tsv").is_file()
    # The normal deployment automatically uses the replacement.
    assert Deployments(workspace).image()["source_revision"] == revision


def test_queued_build_is_independent_of_checkout_and_local_settings(checkout):
    repo, workspace, env = checkout
    scheduler = FakeSlurm()
    record = submit(workspace, scheduler)
    commit(repo, "newer")
    (settings.OPS_ROOT / "jobs/service-build.sh").write_text("exit 99\n")
    shutil.rmtree(repo)
    result, saved = execute(workspace, record, env, scheduler)
    assert result.returncode == 0, result.stderr
    assert json.loads(Path(saved["image"]).read_text())["marker"] == "a"
    assert (
        json.loads(Path(saved["image"]).with_suffix(".json").read_text())["source_revision"]
        == record["revision"]
    )


def test_prepared_bases_are_reused_and_invalidated_independently(checkout):
    repo, workspace, env = checkout
    scheduler = FakeSlurm()

    def build():
        result, saved = execute(workspace, submit(workspace, scheduler), env, scheduler)
        assert result.returncode == 0, result.stderr
        assert not list(Path(env["TMPDIR"]).glob("gb-build-*"))
        return json.loads(Path(saved["image"]).with_suffix(".json").read_text())["prepared_images"]

    first = build()
    commit(repo, "new application")
    assert build() == first
    calls = [json.loads(line)["definition"] for line in Path(env["BUILD_CALLS"]).read_text().splitlines()]
    assert calls == ["builder-base.def", "runtime-base.def", "service.def", "provider-smoke.def", "service.def", "provider-smoke.def"]

    runtime = settings.OPS_ROOT / "jobs/runtime-base.def"
    runtime.write_text(runtime.read_text() + "\n# runtime dependency update\n")
    commit(repo, "new runtime")
    second = build()
    assert second["builder"] == first["builder"]
    assert second["runtime"] != first["runtime"]
    calls = [json.loads(line)["definition"] for line in Path(env["BUILD_CALLS"]).read_text().splitlines()]
    assert calls[-3:] == ["runtime-base.def", "service.def", "provider-smoke.def"]

    builder = settings.OPS_ROOT / "jobs/builder-base.def"
    builder.write_text(builder.read_text() + "\n# build dependency update\n")
    commit(repo, "new builder")
    third = build()
    assert third["builder"] != second["builder"]
    assert third["runtime"] == second["runtime"]
    calls = [json.loads(line)["definition"] for line in Path(env["BUILD_CALLS"]).read_text().splitlines()]
    assert calls[-3:] == ["builder-base.def", "service.def", "provider-smoke.def"]


def test_failed_base_build_is_not_cached_or_published(checkout):
    _, workspace, env = checkout
    scheduler = FakeSlurm()
    result, saved = execute(workspace, submit(workspace, scheduler), env, scheduler,
                            FAIL_BASE="runtime-base.def")
    assert result.returncode != 0 and saved["state"] == "failed"
    assert len(list((workspace / "artifacts/image-cache").glob("builder-*.sif"))) == 1
    assert not list((workspace / "artifacts/image-cache").glob("runtime-*.sif"))
    assert not (workspace / "images/gammaboard.sif").exists()
    assert not list(Path(env["TMPDIR"]).glob("gb-build-*"))
    build = workspace / "artifacts/builds" / saved["id"]
    assert (build / "source.tar").is_file()
    assert (build / "service.def").is_file()
    result, saved = execute(workspace, submit(workspace, scheduler), env, scheduler)
    assert result.returncode == 0 and saved["state"] == "completed", result.stderr


@pytest.mark.parametrize("change", ["tracked", "staged", "untracked"])
def test_dirty_source_rejected_before_submission(checkout, change):
    repo, workspace, _ = checkout
    (repo / ("extra" if change == "untracked" else "marker")).write_text("dirty")
    if change == "staged":
        command(["git", "-C", str(repo), "add", "."])
    scheduler = FakeSlurm()
    with pytest.raises(ValueError, match="commit or discard"):
        submit(workspace, scheduler)
    assert not scheduler.submissions


def test_build_and_deployment_exclude_each_other(checkout, monkeypatch):
    _, workspace, env = checkout
    scheduler = FakeSlurm()
    record = submit(workspace, scheduler)
    for state in ("PENDING", "RUNNING"):
        old = scheduler.jobs[record["job_id"]]
        scheduler.jobs[old.id] = Job(old.id, old.name, state, "", old.comment)
        with pytest.raises(RuntimeError, match="queued/running build"):
            submit(workspace, scheduler)
        with pytest.raises(RuntimeError, match="queued/running build"):
            u.up(u.parser().parse_args(["up"]), scheduler)
    result, _ = execute(workspace, record, env, scheduler)
    assert result.returncode == 0, result.stderr
    manifest = create_manifest(workspace)
    for state in ("PENDING", "RUNNING"):
        control(manifest, scheduler, state)
        with pytest.raises(RuntimeError, match="run down"):
            submit(workspace, scheduler)
    monkeypatch.setattr(u, "wait_ready", lambda *_: ("compute-a", None))
    u.down(u.parser().parse_args(["down", "--force"]), scheduler)
    assert submit(workspace, scheduler)["state"] == "submitted"


def test_build_scheduler_failure_does_not_submit(checkout):
    _, workspace, _ = checkout
    scheduler = FakeSlurm()
    scheduler.error = True
    with pytest.raises(SchedulerError):
        submit(workspace, scheduler)
    assert not scheduler.submissions


def test_gammaloop_uses_configured_local_checkout(checkout):
    repo, workspace, env = checkout
    source = repo.parent / "gammaloop"
    command(["git", "clone", str(repo), str(source)])
    revision = commit(source, "loop")
    configure(gammaloop_source="../gammaloop")
    scheduler = FakeSlurm()
    result, saved = execute(workspace, submit(workspace, scheduler, "gammaloop"), env, scheduler)
    assert result.returncode == 0, result.stderr
    image = workspace / "images/gammaloop.sif"
    assert saved["revision"] == revision and saved["image"] == str(image)
    assert json.loads(image.read_text())["marker"] == "loop"


def test_generic_runtime_uses_frozen_definition_and_never_overwrites(checkout):
    repo, workspace, env = checkout
    definition = repo.parent / "runtime.def"
    definition.write_text("original definition")
    scheduler = FakeSlurm()
    record = submit(
        workspace, scheduler, "apptainer", "resources/runtimes/custom.sif", str(definition)
    )
    definition.write_text("edited definition")
    result, saved = execute(workspace, record, env, scheduler)
    assert result.returncode == 0, result.stderr
    assert Path(saved["output"]).read_text() == "original definition"
    with pytest.raises(ValueError, match="already exists"):
        submit(workspace, scheduler, "apptainer", "resources/runtimes/custom.sif", str(definition))


def test_local_config_is_relative_to_helper_not_cwd_or_environment(checkout, monkeypatch, tmp_path):
    _, workspace, _ = checkout
    configure(workspace_root="../state", control={"mem_per_cpu": "8G"})
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("GAMMABOARD_WORKSPACE_ROOT", str(tmp_path / "ignored"))
    assert settings.workspace_root() == workspace
    profile = Deployments(workspace).configuration()["profiles"]["control"]
    assert profile["mem_per_cpu"] == "8G" and "mem" not in profile
    settings.config_path().unlink()
    with pytest.raises(ValueError, match="--config"):
        settings.workspace_root()
    assert u.parser().parse_args(["build", "gammaboard"]).build_kind == "gammaboard"


def render_definition(ops, directory, revision="a" * 40, cpus=4, family="gammaboard"):
    directory.mkdir()
    command(
        [
            sys.executable,
            str(ops / "jobs/render.py"),
            str(ops),
            str(directory),
            family,
            revision,
            str(cpus),
            str(directory / "scratch"),
            str(directory / "image-cache"),
        ]
    )
    return (directory / "service.def").read_text()


def test_compilation_cache_survives_revision_paths_and_cpu_changes(checkout, tmp_path):
    def namespace(text):
        return re.search(r'build_cache="([^"]+)"', text)[1]

    ops = settings.OPS_ROOT
    first = namespace(render_definition(ops, tmp_path / "first"))
    assert (
        namespace(render_definition(ops, tmp_path / "second", revision="b" * 40, cpus=8)) == first
    )
    assert namespace(render_definition(ops, tmp_path / "loop", family="gammaloop")) != first
    runtime = ops / "jobs/runtime-base.def"
    runtime.write_text(runtime.read_text() + "\n# runtime-only update\n")
    assert namespace(render_definition(ops, tmp_path / "runtime")) == first
    keys = lambda path: json.loads((path / "prepared-images.json").read_text())
    assert keys(tmp_path / "runtime")["builder"]["recipe_sha256"] == keys(tmp_path / "first")["builder"]["recipe_sha256"]
    assert keys(tmp_path / "runtime")["runtime"]["recipe_sha256"] != keys(tmp_path / "first")["runtime"]["recipe_sha256"]
    lock = ops / "jobs/images.lock.json"
    pins = json.loads(lock.read_text())
    pins["debian"]["image"] = "docker.io/library/debian@sha256:" + "2" * 64
    lock.write_text(json.dumps(pins))
    assert namespace(render_definition(ops, tmp_path / "runtime-pin")) == first
    assert keys(tmp_path / "runtime-pin")["runtime"]["recipe_sha256"] != keys(tmp_path / "runtime")["runtime"]["recipe_sha256"]
    pins["rust"]["image"] = "docker.io/library/rust@sha256:" + "1" * 64
    lock.write_text(json.dumps(pins))
    changed_image = namespace(render_definition(ops, tmp_path / "image"))
    assert changed_image != first
    definition = ops / "jobs/service.def"
    definition.write_text(
        definition.read_text().replace("target-cpu=x86-64", "target-cpu=x86-64-v2")
    )
    assert namespace(render_definition(ops, tmp_path / "recipe")) != changed_image


def test_native_helpers_and_provider_dependencies_are_packaged_separately(tmp_path):
    definition = render_definition(ROOT, tmp_path / "board")
    assert "--example prepare_gammaloop" in definition
    assert "python3-numpy" not in definition
    runtime = (tmp_path / "board/runtime-base.def").read_text()
    pin = json.loads((ROOT / "jobs/form.lock.json").read_text())
    assert pin["version"] == "5.0.0"
    assert pin["sha256"] in runtime and pin["url"] in runtime
    assert runtime.index("sha256sum --check") < runtime.index("tar -xzf /tmp/form.tar.gz")
    assert "python3-numpy" not in runtime
    provider = (tmp_path / "board/provider-smoke.def").read_text()
    assert "python3-numpy" in provider and "process_api/python/Cargo.toml" in provider
    assert "lib_native.so" in provider and "/process_api\" /src/process_api" in provider
    standalone = render_definition(ROOT, tmp_path / "loop", family="gammaloop")
    assert "--features ufo-import" in standalone
    assert "ufo_support" not in standalone


def test_real_cargo_reuses_dependencies_but_updates_revision(tmp_path):
    # Run the definition's compilation commands on tiny offline/local sources.
    source = tmp_path / "source"
    (source / "src").mkdir(parents=True)
    (source / "dependency/src").mkdir(parents=True)
    (source / "Cargo.toml").write_text(
        '[package]\nname="gammaboard"\nversion="0.1.0"\nedition="2021"\n[[bin]]\nname="gb"\npath="src/client.rs"\n[features]\ngammaloop=[]\n[dependencies]\ncache_dep={path="dependency"}\n'
    )
    (source / "dependency/Cargo.toml").write_text(
        '[package]\nname="cache_dep"\nversion="0.1.0"\nedition="2021"\n'
    )
    (source / "dependency/src/lib.rs").write_text("pub fn value() -> u32 { 42 }\n")
    (source / "src/main.rs").write_text(
        'fn main() { println!("{}:{}", env!("REVISION"), cache_dep::value()); }\n'
    )
    (source / "src/client.rs").write_text("fn main() {}\n")
    (source / "examples").mkdir()
    for helper in ("prepare_gammaloop",):
        (source / "examples" / f"{helper}.rs").write_text("fn main() {}\n")
    (source / "build.rs").write_text(
        'fn main() { println!("cargo:rerun-if-env-changed=GAMMABOARD_GIT_REVISION"); println!("cargo:rustc-env=REVISION={}", std::env::var("GAMMABOARD_GIT_REVISION").unwrap()); }\n'
    )
    binaries = tmp_path / "bin"
    binaries.mkdir()
    executable(
        binaries / "dpkg-query",
        '#!/bin/sh\nprintf "system-libraries\\t%s\\n" "$TEST_PACKAGE_VERSION"\n',
    )
    env = dict(
        os.environ,
        PATH=f"{binaries}:{os.environ['PATH']}",
        CARGO_HOME=str(tmp_path / "downloads/cargo"),
        TEST_PACKAGE_VERSION="1",
    )
    env.pop("CARGO_BUILD_BUILD_DIR", None)
    command(["cargo", "generate-lockfile", "--offline"], cwd=source, env=env)
    def build(revision, name, packages="1"):
        output = tmp_path / name
        definition = render_definition(ROOT, tmp_path / (name + "-recipe"), revision=revision)
        body = definition.split("    cd /src\n", 1)[1]
        compile_commands = body.split("    rustc --version > /out/toolchain.txt", 1)[0]
        install_commands = body.split("    if [ 'gammaboard' = gammaboard ]; then\n", 1)[1].split(
            "        cd dashboard", 1
        )[0]
        script = compile_commands + install_commands
        for container, local in (
            ("/build-cache", tmp_path / "compiled"),
            ("/cache", tmp_path / "downloads"),
            ("/out", output),
            ("/tmp/gammaboard-build-environment", tmp_path / "environment"),
        ):
            script = script.replace(container, str(local))
        command(
            ["sh", "-eu", "-c", script], cwd=source, env=dict(env, TEST_PACKAGE_VERSION=packages)
        )
        assert command([str(output / "gammaboard")]).stdout.strip() == revision + ":42"
        assert (output / "gb").is_file()
        assert (output / "prepare_gammaloop").is_file()

    build("a" * 40, "first")
    dependency = next((tmp_path / "compiled").glob("**/libcache_dep-*.rlib"))
    unchanged = dependency.stat().st_mtime_ns
    build("b" * 40, "second")
    assert dependency.stat().st_mtime_ns == unchanged
    # A changed system-library environment must start a separate cache.
    build("c" * 40, "third", packages="2")
    assert (
        len(list((tmp_path / "compiled").glob("**/libcache_dep-*.rlib"))) == 2
    )
    assert "sqlx-cli" not in (ROOT / "jobs/service.def").read_text()
