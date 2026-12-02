# Slurm deployment

Use `python3 ops/slurm/slurm.py` for allocations, image builds and scheduler cleanup.
Use `gb` for runs, worker requests and results. The helper talks to GammaBoard's
HTTP API; workers use PostgreSQL directly. All commands below run from the repo root.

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
The SSH username comes from the login account, not the storage directory name.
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
in `slurm.toml` and `environment.sh`; application paths and ports live in
`gammaboard.toml`. `access.ssh_target` can also be edited directly. Copied templates
that specify only `access.ssh_host` infer the current login username when used.

The examples permit compute-node database/API access on a trusted cluster network.
For authentication, configure `[server.auth]` in the instance and `admin_password`
in the helper file; protect both files. See [deployment settings](../../docs/deployment.md).

Build the image, then start the control allocation:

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
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8080:bnode123:4000 USER@submit03.unibe.ch
# Open http://127.0.0.1:8080 in your browser.
```

Use the actual node and port printed by `up`; they can change after a restart.
The dashboard and API share that port. A custom instance must set
`server.dashboard_dir = "/usr/local/share/gammaboard/dashboard"` to serve the
image's dashboard. The generated configuration already does this.

## Run and inspect

Use the prepared client inside the image—no compilation or service startup on the
login node. Adjust these paths if your instance uses different locations:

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

This finishes accepted work and confirms scheduler cleanup. `gb stop --wait` also
requests application shutdown, but `down` additionally confirms allocation exit.
Allocation expiry triggers graceful shutdown; it does not automatically resubmit.
Use `up --restore-workers` to restore saved workers in a later allocation.

## Prepare native GammaLoop states

The GammaBoard image includes `prepare-gammaloop`, `prepare-gammaloop-custom`, and
FORM 5.0.0. The preparation helpers use the same locked GammaLoop dependency as
the service. State generation is a separate job and needs no running database.

Copy your card tree into the workspace's `resources/`, then submit from the checkout:

```bash
export GB_WORK=$(realpath "../$(basename "$PWD")-workspace")
sbatch --chdir="$GB_WORK" "$PWD/ops/slurm/jobs/prepare-state.sbatch" \
  states/project/card.toml 'run generate'
```

The job uses `<workspace>/resources` as its working directory and retains the
card's output path; that output directory must not already exist. Adjust the
script's CPU/memory/time defaults with `sbatch` flags, and keep the card's own
thread counts within the allocation. Use the host Python environment configured
for the Slurm helper. `GB_IMAGE` optionally selects another compatible image.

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

For step-by-step setup with either separate state builds or a shared state and
local cache, see [Hybrid deployments with Slurm evaluators](../../docs/hybrid-slurm.md).

Current main already supports manually launched cluster workers connecting to a
local PostgreSQL database. The image/preparation changes add no migrations or
protocol changes. Keep PostgreSQL reachable from the compute nodes, configure
each worker's resource roots, and use capability requirements to keep sampling
local and evaluation on the cluster. The local control service and sampler also
need the matching state for validation and evaluator metadata.

This does not make `up` attach to a local service: it still owns a cluster control
allocation and managed database. Submit hybrid worker jobs separately using
`gammaboard --runtime-config FILE --allow-local-processes node run ...`.
Unbound local deployments can use these workers; deployments with explicit
deployment/build identity fencing require matching identities and builds. Do not
bypass those checks to mix revisions. Run backups on the database host with its
matching PostgreSQL tools rather than assuming the image's PostgreSQL major matches.

For a loopback-only local database, two SSH forwards avoid exposing PostgreSQL on
either machine's network interfaces. First, run this on the database host (keep
it open; replace `5400` with the local database port):

```bash
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
  -R 127.0.0.1:55431:127.0.0.1:5400 USER@submit03.unibe.ch
```

Submit the evaluator job, allowing time before worker startup to establish its
tunnel. Once it is running, get its node from `squeue`. On that **same login
host**, keep a second reverse forward running to the allocated node:

```bash
ssh -N -o BatchMode=yes -o StrictHostKeyChecking=yes -o ExitOnForwardFailure=yes \
  -o ServerAliveInterval=30 -i "$HOME/.ssh/id_ed25519_ubelix_internal" \
  -R 127.0.0.1:55432:127.0.0.1:55431 COMPUTE_NODE
```

The worker itself runs inside the Slurm job:

```bash
# Wait for the tunnel to be established before starting this process.

apptainer exec --cleanenv --bind "$GB_WORK:$GB_WORK" "$GB_IMAGE" \
  gammaboard --instance "$GB_WORK/evaluator.toml" --allow-local-processes \
  node run --name "ubelix-$SLURM_JOB_ID" --capability cluster_evaluator=1
```

The internal key can restrict authentication to login-node source addresses;
starting this second connection on the compute node may therefore fail. Do not
change the key restrictions. The worker file uses `database.mode="external"` and a
PostgreSQL URL at `127.0.0.1:55432`, with the local database name and credentials.
Require password authentication for TCP connections and protect this file: a
loopback port on a shared login node is still reachable by other local users.
Each additional evaluator node needs its own second forward. Keep both forwards
alive while the job runs, and close them after the evaluator jobs finish.

Start the local sampler with `--capability local_sampler=1`, and set these run
requirements:

```toml
sampler_requirements = { local_sampler = 1 }
evaluator_requirements = { cluster_evaluator = 1 }
```

Use the same relative `state_folder` under each host's resource roots, with a
state built for that host's runtime. Bind the cluster state at its generated
absolute path too, since compiled libraries can refer to that path. Process
sampler commands execute on the sampler host: use an absolute executable path
or a provider-image wrapper, rather than counting `..` from `$resources` (which
is the instance's writable resource directory).

Inside an allocation, the compatibility smoke script starts an isolated main
control service and sampler, then connects a candidate-image evaluator:

```bash
bash ops/slurm/jobs/hybrid-smoke.sh /path/to/main.sif /path/to/candidate.sif /shared/project/fresh-test
```

It uses fresh ports/database files, completes 1024 samples, records both build
identities and shuts down its processes. This checks mixed-build operation in an
unbound instance; it does not test the network route between separate sites.

## Update and maintain

Stop the deployment before updating its helper or replacing its image:

```bash
python3 ops/slurm/slurm.py down --wait
git pull
python3 ops/slurm/slurm.py build gammaboard
# Wait for the build record to say "completed".
python3 ops/slurm/slurm.py up
```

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

Run `python3 -m pytest ops/slurm/tests`. Tests exercise scheduler failures, frozen
jobs, image publication and cleanup; they do not submit actual UBELIX jobs.
Image publication additionally requires native state generation/loading, FORM
execution, and an external sampler-container integration to pass. The separate
provider fixture image is retained with build diagnostics, not shipped as a
production sampler. GPU passthrough still needs a check on a GPU allocation when used.
