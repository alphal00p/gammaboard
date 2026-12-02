# Hybrid deployments with Slurm evaluators

Keep PostgreSQL, the dashboard/control service and sampler workers on a local
host, and run evaluator workers in Slurm allocations. Workers exchange sample
batches and results through PostgreSQL; shared storage is used for files.

```mermaid
flowchart LR
    subgraph Local host
        C[Dashboard and control] --> D[(PostgreSQL)]
        S[Sampler worker] <--> D
    end
    E[Slurm evaluator workers] <-->|SSH forwards| D
```

Choose one state workflow, then follow the common connection and startup steps.

| | A Separate state builds | B Shared state and local cache |
| --- | --- | --- |
| State preparation | Generate from the same cards on each host | Generate once inside the cluster image |
| Local GammaBoard runtime | Native installation, such as Nix | Same GammaBoard image as the evaluators |
| File distribution | Copy input cards to the cluster | Publish the state on shared storage; stage it locally |
| Compiled library paths | Preserve each build's original paths | Use `/gb-resources` in every container |
| Choose this when | Keeping different local/cluster toolchains | Reusing one compiled state across hosts |

All paths and names below are placeholders. Replace `/local/board`,
`/cluster/board`, `USER`, `LOGIN` and `COMPUTE_NODE` with your deployment values.
Shell variables in commands are expanded by the shell; TOML files require actual
paths and values.

## Prerequisites

- A local GammaBoard installation and a cluster image with the required evaluator
  backend. Native state generation also needs `prepare-gammaloop-custom`, FORM
  and the compiler inside the preparation image. See the [Slurm guide](../ops/slurm/README.md).
- Matching GammaLoop revisions and compatible GammaBoard database versions.
  Explicit deployment/build identity checks must also match when enabled.
- A local PostgreSQL instance with TCP password authentication. Keep its data on
  local storage. SSH forwards on a shared login node must not expose a database
  that trusts every incoming connection.
- SSH access to the login node and from that login node to an allocated compute
  node, plus permission to forward ports.
- A sampler entry point that runs on the local host: either its own Python
  environment for approach A, or a provider container for approach B. The
  GammaBoard image does not supply PyTorch or arbitrary sampler dependencies.

The local control service and sampler need access to the state too: validation
and evaluator metadata discovery load it locally even when all evaluations are
assigned to the cluster.

## A Prepare separate states for each runtime

1. Keep the cards in `/local/board/resources/cards/`. Copy the card tree, including
   referenced inputs, to `/cluster/board/resources/cards/`.
2. Generate locally using the native installation. Run from the GammaBoard
   checkout in its configured environment:

   ```bash
   just prepare-gammaloop-custom --cwd /local/board/resources \
     --card cards/process.toml --command 'run generate'
   ```

3. Generate the cluster state inside a Slurm allocation using its image:

   ```bash
   apptainer exec --cleanenv \
     --bind /cluster/board/resources:/gb-resources \
     --pwd /gb-resources /cluster/board/images/gammaboard.sif \
     prepare-gammaloop-custom --cwd /gb-resources \
     --card cards/process.toml --command 'run generate'
   ```

The card must define the `generate` command block; substitute its actual command
if different. Set its output folder to a fresh relative path such as
`states/process/v1`. Both builds must use the same physics settings and observable
definitions. Do not overwrite a state in use.

The local instance uses `/local/board/resources` as its resource root; evaluator
containers use `/gb-resources`. The run card references `states/process/v1` in
both places. Keep each generated state at its original runtime path. If using a
previously generated cluster state, preserve its existing absolute path through
an additional bind instead of assuming it can be relocated.

Copying locally compiled libraries into a different cluster runtime can fail
because of C++ runtime or CPU requirements. This approach avoids that by building
each state with the runtime that will load it.

## B Publish one state and stage a local cache

### Generate and publish

Put cards and states in a shared resource tree. The local and cluster mount
paths may differ; use the cluster path as the source of this bind **inside a
Slurm allocation**:

```bash
apptainer exec --cleanenv \
  --bind /cluster/shared/project/resources:/gb-resources \
  --pwd /gb-resources /cluster/board/images/gammaboard.sif \
  prepare-gammaloop-custom --cwd /gb-resources \
  --card cards/process.toml --command 'run generate'
```

Generate into a fresh version such as `states/process/v1`. After successful
generation and a load probe, record the card/image hashes and a file checksum
manifest, then mark that version complete. Readers must wait for publication.
Retain completed versions while any run or checkpoint references them.

### Stage on the local host

Use an executable local filesystem for `/local/board/cache/resources`. An SMB
mount with `noexec` cannot supply executable mappings for the state's shared
libraries; a symlink to that mount does not fix this.

Copy into a temporary directory and publish the local copy after verifying the
checksums. For a new version:

```bash
mkdir -p /local/board/cache/resources/states/process
stage=$(mktemp -d /local/board/cache/resources/states/process/.v1-staging.XXXXXX)
rsync -a /local/shared/project/resources/states/process/v1/ \
  "$stage/"
```

After a successful copy, verify the files against the published checksum
manifest. Only then publish the directory:

```bash
mv -T "$stage" /local/board/cache/resources/states/process/v1
```

Do not run the rename if copying or verification fails. Reuse an existing
verified version instead of updating it while workers are loading it.

Use the same GammaBoard image on the local host and cluster, with these mounts:

| Runtime | Bind source | Destination |
| --- | --- | --- |
| Preparation job | Shared resources, writable | `/gb-resources` |
| Cluster evaluator | Shared resources, read only | `/gb-resources` |
| Local control and sampler worker | Local cached resources, read only | `/gb-resources` |

The local instance's resource root is `/gb-resources`. Bind its writable control,
log, template and checkpoint directories separately. PostgreSQL can stay native
on the local host; ordinary Apptainer execution shares the host network, so the
service connects to the host's loopback database port. Do not use `--net` for
these commands without adjusting that connection.

Using the same image removes compiler/runtime differences, but a state still
needs a local probe: generated code must support the local CPU. Choose compilation
settings supported by both hosts rather than optimizing only for the build node.

### Run the local sampler provider

Make the provider image visible inside the GammaBoard worker container, for
example at `/opt/providers/sampler.sif`. A process sampler command can be:

```toml
kind = "process_sampler"
command = [
  "env", "-u", "APPTAINER_BIND", "-u", "APPTAINER_BINDPATH",
  "apptainer", "exec", "--cleanenv",
  "--bind", "/local/board/checkpoints:/checkpoints",
  "/opt/providers/sampler.sif", "sampler-entrypoint"
]
cwd = "/local/board"
```

Bind `/local/board` at the same host path in the outer container, and configure
the provider's own arguments to write under `/checkpoints`. Clearing inherited
bind variables lets the inner container declare its mounts explicitly. For a
CUDA provider, expose GPUs in both containers with `--nv` and use compatible
provider settings. Evaluators do not need access to sampler model checkpoints.

## Configure the local service and remote workers

Reuse an existing local instance or create an instance file following the
[deployment guide](deployment.md). It needs a local state/log/temp directory,
the resource root for your chosen approach, and the local database connection.
For approach B, set `server.dashboard_dir` to
`/usr/local/share/gammaboard/dashboard` inside the image.

When PostgreSQL is managed independently, the connection is:

```toml
[database]
mode = "external"
url = "postgresql://USER:PASSWORD@127.0.0.1:5400/gammaboard"
```

Use the actual database/user and a URL-encoded password. Protect files containing
credentials with mode 600. A fresh external database needs GammaBoard's migrations
before startup; run `gb --instance FILE local db migrate` while no service or
workers are connected. Do not initialize or migrate a running production database.

Create `/cluster/board/evaluator.toml` for each evaluator job to copy into its
private runtime directory:

```toml
name = "hybrid-evaluator"
externally_managed = true

[paths]
state_dir = "/gb-worker/control"
log_dir = "/gb-worker/logs"
temp_dir = "/gb-worker/tmp"
template_dir = "/gb-resources/templates"
resource_roots = ["/gb-resources"]

[database]
mode = "external"
url = "postgresql://USER:PASSWORD@127.0.0.1:55432/gammaboard"
```

The remote URL uses the same database credentials, but connects to a forwarded
port. It does not point to the HTTP API.

## Connect the database through SSH

Keep PostgreSQL on local loopback. Two reverse forwards connect it to each
allocated node without a public database listener:

```text
evaluator -> compute:55432 -> login:55431 -> local:5400 -> PostgreSQL
```

**On the local database host**, keep this connection running:

```bash
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
  -R 127.0.0.1:55431:127.0.0.1:5400 USER@LOGIN
```

Submit the evaluator job below and find its node with `squeue`. **On that same
login host**, establish the second forward to the allocated node:

```bash
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
  -R 127.0.0.1:55432:127.0.0.1:55431 COMPUTE_NODE
```

Use an authenticated connection to a known host. On UBELIX, select the internal
key with `-i "$HOME/.ssh/id_ed25519_ubelix_internal"` when needed. Its source
restrictions can require this connection to originate on the login node; do not
reverse the SSH direction or change those restrictions. One first forward can
serve several compute nodes, each with its own second forward. Use distinct
ports if multiple deployments share a node.

## Submit evaluator jobs

Save this as `/cluster/board/evaluator.sbatch`. Supply the account, partition,
QoS and resource request when submitting. Set `resources` to the cluster state
tree selected in approach A or B.

```bash
#!/usr/bin/env bash
set -euo pipefail
umask 077
work=/cluster/board
resources=/cluster/board/resources
image="$work/images/gammaboard.sif"
runtime="$work/jobs/$SLURM_JOB_ID"
mkdir -p "$runtime"
cp "$work/evaluator.toml" "$runtime/instance.toml"
printf 'Evaluator node: %s\n' "$(hostname -f)"

# Allow five minutes to establish the second SSH forward.
deadline=$((SECONDS + 300))
until (: > /dev/tcp/127.0.0.1/55432) 2>/dev/null; do
  (( SECONDS < deadline )) || { echo 'Database tunnel was not established' >&2; exit 1; }
  sleep 1
done

exec srun apptainer exec --cleanenv \
  --bind "$runtime:/gb-worker" --bind "$resources:/gb-resources:ro" \
  "$image" gammaboard --instance /gb-worker/instance.toml \
  --allow-local-processes node run --name "cluster-$SLURM_JOB_ID" \
  --capability cluster_evaluator=1
```

Request one node and one task per submission. Size CPUs, memory and walltime for
the evaluator, leaving time for setup and shutdown. For example, on UBELIX:

```bash
sbatch --account=paygo --wckey=PROJECT --partition=epyc2 --qos=job_cpu \
  --nodes=1 --ntasks=1 --cpus-per-task=4 --mem=16G --time=01:00:00 \
  /cluster/board/evaluator.sbatch
```

Use `swckeys` to find authorized project keys. A short free debug allocation uses
`--account=gratis --qos=job_debug`; respect its current time/resource/job limits.
See the [UBELIX account guide](https://knowit.unibe.ch/en/docs/hpc/runjobs/partitions/)
and [paygo guide](https://hpc-unibe-ch.github.io/costs/paygo/).

These are manually submitted workers. `ops/slurm/slurm.py up` starts a cluster
control deployment; it does not attach Slurm evaluators to a local control
service. Dashboard worker requests also need a separately integrated remote
launcher before they can submit these jobs automatically.

## Start and verify a run

For approach A, use native `gammaboard` commands in the local environment. For B,
prefix the same commands with:

```bash
apptainer exec --cleanenv \
  --bind /local/board:/local/board \
  --bind /local/board/cache/resources:/gb-resources:ro \
  --bind /local/board/images/sampler.sif:/opt/providers/sampler.sif:ro \
  /local/board/images/gammaboard.sif gammaboard
```

Start the service and sampler runner in separate terminals or under a process
manager, using the selected executable/prefix:

```bash
gammaboard --instance /local/board/instance.toml start --foreground
gammaboard --instance /local/board/instance.toml --allow-local-processes \
  node run --name local-sampler --capability local_sampler=1
```

Add placement requirements to the run card:

```toml
sampler_requirements = { local_sampler = 1 }
evaluator_requirements = { cluster_evaluator = 1 }

[evaluator]
kind = "gammaloop"
state_folder = "states/process/v1"
integrand_name = "INTEGRAND_NAME"

[evaluator.preprocessing]
read_only = true
commands = []
```

Keep the run's task definitions and provider arguments as appropriate for your
sampler. Probe it locally with `gb --instance FILE local run validate RUN_CARD
--probe`. For B, run this inside the same mounts as the service. A full probe can
initialize the sampler, so give it a private checkpoint/output path.

The cluster only needs an evaluator probe. In a separate probe card, keep the
same evaluator settings and use this task instead of the local process sampler:

```toml
[[task_queue]]
kind = "sample"
stop_condition = { max_samples = 1 }
accumulator = { config = "gammaloop" }
sampler = { config = { kind = "naive_monte_carlo" } }
```

Run `gb --instance FILE local run validate PROBE_CARD --probe` inside an allocation
with the evaluator's mounts. This constructs the evaluator and checks the domain;
it does not run the sampling task. Both probes operate without a running database.
After they pass, start a small actual run to verify transport and evaluation.

Use the native lightweight client for management:

```bash
gb --instance /local/board/instance.toml worker list
gb --instance /local/board/instance.toml run create /local/board/run.toml \
  --start --max-evaluators 1 --timeout 5m
gb --instance /local/board/instance.toml run wait RUN_NAME --timeout 5m
```

Confirm that the sampler is local, the evaluator is on the Slurm node, samples
complete, and expected observables appear. If startup times out waiting for a
queued allocation, the run already exists; use `run start RUN_NAME` after worker
registration instead of creating it again.

The dashboard stays on the local control host. From a laptop, forward its HTTP
port directly, for example `ssh -N -L 8080:127.0.0.1:8080 USER@LOCAL_HOST`, then
open `http://127.0.0.1:8080`.

## Stop and resume

Let work finish or request a checkpointing stop through GammaBoard. To stop the
whole deployment after accepted runs finish, use `gb --instance FILE stop --wait`.
To remove only a worker, use `gb --instance FILE worker stop NAME`. Wait for its
Slurm job to exit, check `sacct`, then close the second forward. Close the first
forward after all cluster workers have stopped. PostgreSQL managed independently
remains under its own service manager.

Before resuming, restore database connectivity and the same state version,
provider artifacts and mounts. Submit new evaluator allocations and recreate the
forwards for their actual nodes. Shared storage does not automatically restart
allocations, tunnels or workers.

## Common failures

| Symptom | Check |
| --- | --- |
| Worker never appears | Slurm state, both forwards, database credentials and password rules |
| Run cannot find a worker group | Capability requirements and whether both roles have idle workers |
| Shared library not found | Generated absolute path, `/gb-resources` bind and complete state copy |
| Failed to map a library segment | Whether the local state is still on a `noexec` mount |
| Missing C++ symbols or illegal instruction | Runtime/CPU compatibility; rebuild appropriately or use the matching image |
| Sampler executable not found | Local absolute entry point, provider image visibility and nested binds |
| Long startup | State staging, metadata loading and provider initialization; avoid rereading SMB for every worker |
