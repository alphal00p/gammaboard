# Slurm deployment

Use `python3 ops/slurm/slurm.py` for allocations, image builds and scheduler cleanup.
Use `gb` for runs, worker requests and results. The helper talks to GammaBoard's
HTTP API; workers use PostgreSQL directly. This guide places the controller,
database and workers on Slurm. For a local controller/database with remote workers,
use the separate [hybrid workflow](../hybrid/README.md).

Unless labelled otherwise, run commands on the **cluster login node**, from the
GammaBoard checkout. The helper submits work; image builds, state generation and
service/worker processes execute on **allocated compute nodes**. Browser tunnels
run on the **machine where you open the browser**.

## UBELIX quick start

You need Python **3.11.8+**, Slurm and Apptainer. On UBELIX, load a suitable Python
module; Apptainer is already on PATH ([site documentation](https://hpc-unibe-ch.github.io/runjobs/scheduled-jobs/container-jobs/)).
Keep the checkout on shared storage and initialize its sibling workspace:

```bash
module load Python
python3 --version
apptainer --version
python3 ops/slurm/slurm.py init
```

For a checkout named `gammaboard`, this creates `../gammaboard-workspace/` containing
`slurm.toml`, `gammaboard.toml` and `environment.sh`. Paths in these files are relative
to the file containing them, so the default layout needs no path substitutions.
`slurm.toml` must name the instance with `instance_file`; application paths, ports
and database settings come only from that instance.
The optional SSH target defaults to `<your-Unix-username>@login.example`. The
username comes from the login account; the hostname is a placeholder, not a
detected login node. Set the real target before using the printed browser tunnel.
Initialization refuses to overwrite existing files or put generated configuration
inside the checkout. If your workspace already exists, skip `init`.

| Override | How |
| --- | --- |
| Workspace | `init --workspace /shared/another-workspace` |
| Login username | `init --username other-login` |
| Complete SSH target | `init --ssh-target user@login.example` |
| Other cluster | `init --site generic`, then edit site resource settings |

Configuration selection is `--config FILE`, then `GAMMABOARD_SLURM_CONFIG`, then
`<checkout-name>-workspace/slurm.toml` beside the checkout, independently of the
current directory. For a custom workspace, select its config on later commands:

```bash
export GAMMABOARD_SLURM_CONFIG=/shared/another-workspace/slurm.toml
python3 ops/slurm/slurm.py up
```

Review account/partition/QoS and the Python module for your allocation. These live
in `slurm.toml` and `environment.sh`. Each `slurm.toml` resource section
(`[control]`, `[worker]`, `[build]`) also accepts `wckey`; UBELIX `paygo` requires one (`"wckey" = "PROJECT"`, with `"qos" = "job_cpu"`
on `epyc2`). Application paths and ports live in
`gammaboard.toml`. `access.ssh_target` can also be edited directly. Copied templates
that specify only `access.ssh_host` infer the current login username when used.

`access.ssh_target` is used only to print an SSH command for accessing the cluster
dashboard from your laptop. It is not required to build images, submit jobs,
start the service or connect workers; remove it if you do not need that suggestion.
The hybrid database-forwarding helper takes its own `--login` argument and does
not read this setting.

The examples permit compute-node database/API access on a trusted cluster network.
For HTTP authentication, configure `[server.auth]` in the instance and `admin_password`
in the helper file; protect both files. This does not configure worker database
authentication. PostgreSQL listener/access rules and network access are separate;
see [deployment settings](../../docs/deployment.md#authentication-and-browser-access).

**Login node — build the image, then start the control allocation:** for a hybrid
deployment, build the image here but continue in the hybrid guide instead of `up`.

```bash
python3 ops/slurm/slurm.py build gammaboard
# Wait for the workspace's artifacts/builds/BUILD_ID/build.json to say "completed".
python3 ops/slurm/slurm.py up --startup-timeout 1800
```

Builds use committed sources and run in Slurm. Check the printed job ID with
`squeue`/`sacct`; logs are under the workspace's `logs/slurm/`. Failed builds retain the
previous image. `up` prints a client connection file, SSH tunnel command and dashboard
URL. Run the tunnel command **on your laptop**, then open that URL. Forwarded
loopback ports can change without reconfiguring the default browser-origin policy.

`up` submits the control job: PostgreSQL, the API and the dashboard run on its
allocated compute node, not on the login node. For example, if it reports node
`bnode123` and API port `4000`, keep this running on your laptop:

```bash
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8080:bnode123:4000 USER@LOGIN_NODE
# Open http://127.0.0.1:8080 in your browser.
```

Use your actual login target and the node/port printed by `up`; the latter can
change after a restart.
The dashboard and API share that port. A custom instance must set
`server.dashboard_dir = "/usr/local/share/gammaboard/dashboard"` to serve the
image's dashboard. The generated configuration already does this.

## Run and inspect

**Login node — use the prepared client inside the image.** This invokes only the
client, with no compilation or service startup on the login node. Adjust these
paths if your instance uses different locations:

```bash
# Convenience for the client examples; the helper itself needs no environment variable.
GB_WORK=$(realpath "../$(basename "$PWD")-workspace")
gb() {
  apptainer exec --cleanenv --bind "$GB_WORK" "$GB_WORK/images/gammaboard.sif" \
    gb --instance "$GB_WORK/control/active.toml" "$@"
}
gb worker launch --count 6 --wait --timeout 10m
gb run create "$GB_WORK/resources/templates/runs/tetrahedron-native.toml" --start
gb run wait tetrahedron-native --timeout 5m
gb run create "$GB_WORK/resources/templates/runs/tetrahedron-unstratified.toml" --start
gb run wait tetrahedron-unstratified --timeout 5m
```

With authentication enabled, use `gb auth login --password-stdin --output TOKEN_FILE`
and pass `--token-file TOKEN_FILE` afterward. Worker registration may wait on Slurm;
repeating `worker launch` requests additional workers. Run starts retry unavailable
workers for 10 seconds by default. `run wait` defaults to successful completion.
See the [CLI reference](../../docs/local-cli.md) for other operations.

Leave the allocation running for dashboard inspection, then stop it:

```bash
python3 ops/slurm/slurm.py down --wait
```

This finishes accepted work and confirms scheduler cleanup. If the API closes
after acknowledging the stop, the helper checks the saved receipt for that
stop and deployment. It also checks that Slurm reports the control job as
`COMPLETED` and that all owned jobs have exited. The `--cancel-timeout`
option bounds this extra check. A missing or conflicting receipt leaves
shutdown unconfirmed. Check `status` before considering forced cleanup.

Allocation expiry initiates graceful shutdown without resubmitting jobs.
Use `up --restore-workers` to restore saved worker requests in a later allocation.
Worker restoration and sampler recovery are distinct: retain the database and
any process sampler's external checkpoint files, then resume runs through
GammaBoard. Reusing a job ID or rebuilding an image does not restore sampler data.

## Prepare native GammaLoop states

The GammaBoard image includes `prepare-gammaloop` and FORM 5.0.0. The helper
uses the service's locked GammaLoop dependency. State generation is a separate job and needs no
running database.

**Login node — copy your card tree and supporting files into the workspace's
`resources/`, then submit from the checkout:**

```bash
module load Python  # Python 3.11+; the job inherits this environment
export GB_WORK=$(realpath "../$(basename "$PWD")-workspace")
sbatch --account=ACCOUNT --partition=PARTITION --qos=QOS --chdir="$GB_WORK" \
  "$PWD/ops/slurm/jobs/prepare-state.sbatch" states/project/card.toml 'run generate'
```

| Path | Ordinary cluster deployment | Hybrid worker deployment |
| --- | --- | --- |
| Host resources | `GB_WORK/resources` | `GB_WORK/resources` |
| Container preparation cwd | Absolute `GB_WORK/resources` | `/gb-resources` with `GB_RESOURCE_MOUNT=/gb-resources` |
| Card output `states/project/state` | Below that cwd | Below that cwd; host output remains in `GB_WORK/resources/states/project/state` |
| Evaluator `state_folder` | `states/project/state`, resolved under its resource root | Same relative value, resolved under `/gb-resources` |

Reset `GB_RESOURCE_MOUNT` when switching between layouts. The regular cluster
example assumes the workspace bind from the generated configuration; custom binds
must preserve the preparation path used by native libraries.

By default, the job uses `<workspace>/resources` as its working directory and retains the
card's output path; that output directory must not already exist. Adjust the
script's CPU/memory/time defaults with `sbatch` flags, and keep the card's own
thread counts within the allocation. Its `#SBATCH` account defaults are UBELIX's
`gratis` settings; pass your account flags (and `--wckey` where required). The job
does not read `slurm.toml` or `environment.sh`: load the helper's Python module
before `sbatch`. It writes its record with the host `python3`, which needs 3.11+
(UBELIX's system Python 3.9 lacks `hashlib.file_digest`). Logs go to `prepare-state-JOB.out`/`.err` in
the workspace. `GB_IMAGE` optionally selects another compatible image.
For hybrid workers, export `GB_RESOURCE_MOUNT=/gb-resources` before submission
to select the mount in the table. Choose the evaluator's mount before generating
the state; native library paths can be embedded in it.

Each attempt stores its top-level card, command, card/image hashes, build identity
and exit status under `artifacts/preparations/`. It holds the selected image while
running, so replacing the published image does not change that attempt.
Referenced input files remain in
the workspace and must stay unchanged during the job. Keep the generated state
at its permanent path and bind that path into evaluator containers: compiled
library paths are embedded in the state. Generate and evaluate with a compatible
image and CPU target; a Nix-generated library is not necessarily loadable here.

The optional `build gammaloop` target instead builds a standalone CLI from the
configured `gammaloop_source` checkout, using its `ufo-import` feature. Match that
checkout's revision to GammaBoard when producing states for it. The preparation
helpers above do not require this separate checkout or image.

## External sampler and evaluator entry points

Providers supply their own compatible executable or container entry point,
including Python, the process SDK, numerical libraries and any ML dependencies.
Those packages are not installed into the GammaBoard image. A provider image can
be built with the existing helper:

```bash
python3 ops/slurm/slurm.py build apptainer resources/runtimes/provider.sif /path/to/provider.def
```

Configure its wrapper or explicit `apptainer exec` command in the run card's
process configuration. Both wrapper and image must be visible inside the worker
container through the helper's `binds`. The provider then binds its own inputs and
writable checkpoint directory into the inner container. GPU allocations enable
`--nv` on the GammaBoard worker container; a GPU provider must also expose those
devices/libraries to its inner container. `--cleanenv` means host module/Python
settings are not an implicit dependency of the provider.

Entrypoints must preserve the framed stdin/stdout protocol and allow GammaBoard
to terminate their process group. See [the process contract](../../process_api/README.md).
The image build smoke test exercises a separate SDK/NumPy sampler image, writable
artifact binds, completed sampling and process shutdown; no PyTorch is involved.

## Hybrid deployment with a local control service

Use [ops/hybrid](../hybrid/README.md) to keep the controller and database local
while running evaluators or samplers in Slurm jobs. It contains the worker job
script, SSH helper, direct TCP configuration and provider-image wrapper.
`slurm.py up` starts a complete cluster deployment; hybrid worker jobs are
submitted separately.

The isolated [compatibility smoke test](jobs/hybrid-smoke.sh) checks two compatible
control/evaluator images inside one allocation:

```bash
bash ops/slurm/jobs/hybrid-smoke.sh /path/to/main.sif /path/to/candidate.sif /shared/project/fresh-test
```

The historical main/candidate success predates the observables migration. This
branch changes the database and worker contracts; use matching builds for local
control and remote workers. It does not support mixing old main workers with the
new service. Regenerate native states for GammaLoop state format 27.

## Update and maintain

Stop the deployment before updating its helper or replacing its image:

```bash
python3 ops/slurm/slurm.py down --wait
git pull
python3 ops/slurm/slurm.py build gammaboard
# Wait for the build record to say "completed".
python3 ops/slurm/slurm.py up
```

### Debian 13 (trixie) image

The builder and runtime images are based on Debian 13 (trixie), with Rust
1.99.0. Earlier images used Debian 12 (bookworm).

- **Compiler.** g++ 12 → 14. GCC before 13 linked `crtfastmath.o` into every
  `-ffast-math` shared library, so loading such a library set FTZ/DAZ in the
  loading thread. That is the cause of the 2026-12-10 NLO "inconsistent histogram
  moments" failures. Libraries compiled in the new image do not link it. The
  image's `%test` fails on a g++ before 13.
- **Existing states** still load: trixie's libstdc++ is newer than the one they
  were built against. Their libraries still contain `crtfastmath.o`. GammaBoard
  restores the floating-point environment after loading them and logs a warning,
  and `gb local run validate` warns about their provenance. Regenerate a state
  with `prepare-state.sbatch` to drop the risk. The regenerated state records
  its compiler in `gammaboard.provenance`.
- **New states** need a libstdc++ from GCC 14, so an image from before this
  change cannot load them. Keep the state and the image that generated it
  together.
- **PostgreSQL** 15 → 17. A managed data directory initialized by an earlier
  image does not start with the new image's server. `up` still accepts it,
  because `preflight_database` checks only the model version, and the control
  job then fails at database startup. To keep the data:

  1. Back up while the old deployment is running:
     `gb db backup --output /safe/path/gammaboard.dump`.
  2. Run `down`, then `reset-db`. `reset-db` archives the old directory;
     `reset-db --discard` deletes it instead.
  3. Rebuild and run `up`, which starts a fresh PostgreSQL 17 database.
  4. Restore the backup with `gb local db restore FILE --yes`, with the service
     stopped, as described under offline database maintenance below.

  This procedure has not yet been run on a cluster. Databases outside the image,
  such as a hybrid deployment's control host, are not affected.
- **Python** 3.11 → 3.13 inside the image (`libpython3.13`). Host-side
  requirements for the Slurm helper are unchanged.
- **Apptainer** inside the image stays at 1.5.0. It now uses the upstream
  `trixie+` package, which depends on `libfuse3-4`, and its checksum is
  verified. The generic package needs `libfuse3-3`, which trixie no longer has.

Rebuilding keeps the helper, client and service together. `install-examples`
refreshes the bundled run cards without changing database runs or private templates.
Use `gb db backup --output FILE` for backups; perform [offline database maintenance](../../docs/local-cli.md#database-maintenance)
inside an allocation with the deployment file and explicit process override.

For a queued deployment or unavailable API:

```bash
python3 ops/slurm/slurm.py status
python3 ops/slurm/slurm.py down --force
```

Forced cleanup verifies ownership and stops worker allocations before the control
allocation. Unknown scheduler/submission outcomes require reconciliation with
`resolve-control` or `resolve-submission`; see their `--help`. Repeating `up` reuses
a recorded queued/running deployment when its configuration matches.

## Browser-origin reload

Loopback HTTP(S) origins on any port are trusted by default. For exact-only access,
set `server.allow_loopback_origins = false` and configure `allowed_origins`.
After editing the **source instance file**, apply just those settings with:

```bash
python3 ops/slurm/slurm.py reload-origins
```

The helper copies browser policy into the control snapshot and calls the same API
as `gb config reload --origins`. Plain `gb` would only reread that generated snapshot.
Rejected changes restore the previous file. After an uncertain response, inspect
`gb status` and retry. Other configuration changes require a new allocation.

## Implementation and validation

- `slurm.py`: command entry point and orchestration.
- `gbops/`: configuration, scheduler, deployment, process and build logic.
- `jobs/`: shared batch entry point, image recipes and build/smoke scripts.
- `examples/`: editable configuration and CPU/GPU worker request templates.
- `tests/`: scheduler, build, recovery and process tests.

Jobs resolve configuration paths to absolute paths and freeze their helper,
environment, execution configuration and image identity.
`job_env_file` is optional; when set, it is copied, verified and sourced before the
job starts. It prepares the host environment, not container packages or automatic
variable forwarding through `--cleanenv`. Queued jobs ignore the submitting shell's
config selection. Only the control snapshot's browser policy is reloadable.

## Validation

Run `python3 -m pytest ops/slurm/tests ops/hybrid/tests`. Tests exercise scheduler failures, frozen
jobs, image publication and cleanup; they do not submit actual UBELIX jobs.
Image publication additionally requires native state generation/loading, FORM
execution, and an external sampler-container integration to pass. The separate
provider fixture image is retained with build diagnostics, not shipped as a
production sampler. GPU passthrough still needs a check on a GPU allocation when used.

The [GL638 hybrid validation](../../docs/validation/2026-12-09-ubelix-gl638-hybrid.md)
and the [baseline](../../docs/baseline.md) record the images/revisions tested at the time.
They are separate from the setup requirements and do not validate a newly built image or native state.
