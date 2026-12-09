# Hybrid deployment

Keep the controller, dashboard and PostgreSQL on a local host; run evaluators in
Slurm allocations. Start with a local sampler and add remote samplers if needed.
Workers connect to PostgreSQL directly, not through the dashboard HTTP API.

For a controller and database that also run on Slurm, use the separate
[cluster deployment guide](../slurm/README.md). Do not run `slurm.py up` for this
hybrid workflow: it would create another control deployment.

## Hosts, versions and paths

**Local host** means the machine running GammaBoard and PostgreSQL. **Login node**
means the cluster submission host. Batch scripts start containers on allocated
**compute nodes**. Run the commands below from the GammaBoard checkout on the
labelled host. Replace example paths and site/account settings before use.

Build the local service and cluster workers from the same GammaBoard revision.
The current observables migration requires a fresh database and GammaLoop states
in format 27. Run `prepare-gammaloop` from the evaluator image to generate matching metadata and compiled libraries.
Build the cluster image using [Slurm image preparation](../slurm/README.md#ubelix-quick-start),
but stop before its `up` step. The scripts require Bash 5.1+, Python 3, OpenSSH
(for SSH transport) and Apptainer; the image provides Python 3.11+.

| Resource | Local host | Cluster / worker container |
| --- | --- | --- |
| Instance file | Absolute `INSTANCE` path | Copied `worker.ssh.toml` or `worker.tcp.toml`; database mode is `external` |
| Resource tree | Local instance's `paths.resource_roots` | `GB_WORK/resources` → `/gb-resources` (read-only) |
| Native state | Readable state copy for metadata inspection; compatible local libraries if evaluating locally | Matching state generated for the evaluator image at `/gb-resources/states/...` |
| Worker runtime | Local instance paths | `GB_WORK/hybrid/JOB_ID/ARRAY_INDEX` → `/gb-worker` |
| Sampler checkpoints | Path visible to the local sampler process | `HYBRID_SAMPLER_STATE` → `/checkpoints` inside the optional provider image |
| PostgreSQL socket | Instance's configured socket directory | SSH transport binds its forwarded socket at `/gb-db` |

Use resource-relative evaluator paths such as `states/project/state` in run cards.
Each host resolves them against its own resource root. Ordinary GammaLoop preflight
and sampler setup inspect metadata without loading native libraries. A matching
readable state copy serves those reads; it does not need to be regenerated merely
for metadata inspection. Any host that actually evaluates the integrand needs
libraries built for its runtime. Sharing a directory does not make libraries
portable between Nix/native and container environments; generate compatible copies
or use the same image and mount path on the evaluating hosts.

**Login node — prepare a hybrid evaluator state:** copy the card tree and its
supporting files into `GB_WORK/resources`, then submit:

```bash
module load Python  # Python 3.11+ for the job's record; the job inherits it
export GB_WORK=/cluster/workspace
export GB_RESOURCE_MOUNT=/gb-resources
sbatch --account=ACCOUNT --partition=PARTITION --qos=QOS --chdir="$GB_WORK" \
  "$PWD/ops/slurm/jobs/prepare-state.sbatch" states/project/card.toml 'run generate'
```

Keep that output at its permanent location. The mount override is essential here;
the ordinary Slurm preparation default uses the absolute workspace path. The
script's `#SBATCH` defaults name UBELIX's `gratis` account; pass your own. Some
accounts need more, e.g. UBELIX `paygo` also requires `--wckey=PROJECT`. See
[state preparation](../slurm/README.md#prepare-native-gammaloop-states) for resource
requests, image selection and attempt records.

Budget PostgreSQL connections before launch. Current pools require approximately
`4 × evaluator nodes + 8 × sampler nodes + 19`, assuming three PostgreSQL reserved
slots. Include existing/idle workers and other clients; this is a capacity budget,
not a count of actively executing queries. For 128 evaluators and six samplers,
`max_connections=640` leaves headroom. Apply tuning before starting workers.

## Quick start: local sampler, remote evaluators over SSH

SSH forwards use private Unix sockets. Connections are initiated local → login
and login → compute; database traffic returns through those forwards. No public
PostgreSQL TCP listener is required. Verify host keys on both legs. The login
host must be able to authenticate to allocated compute nodes in batch mode.
The compute-node identity file lives on the login host.

**Local host, terminal 1 — start the existing instance:**

```bash
export INSTANCE=/local/board/instance.toml
GAMMABOARD_PROFILE=release ./gb --instance "$INSTANCE" start --foreground
```

**Local host, terminal 2 — start a sampler node:** set `INSTANCE` in this terminal
as well. Use an absolute executable path in the run's process-sampler command.

```bash
export INSTANCE=/local/board/instance.toml
GAMMABOARD_PROFILE=release ./gammaboard --instance "$INSTANCE" --allow-local-processes \
  node run --name local-sampler-1 --capability local_sampler=1
```

Add these top-level requirements to the integration run definition (to the child
run definition for a campaign). A node's name alone does not constrain its role:

```toml
sampler_requirements = { local_sampler = 1 }
evaluator_requirements = { cluster_evaluator = 1 }
```

**Login node — copy the worker config and submit evaluators:**

```bash
export GB_WORK=/cluster/workspace
cp -n ops/hybrid/worker.ssh.toml "$GB_WORK/worker.ssh.toml"
# Edit the copy: match the local database name, user and port; retain ?host=/gb-db.
mkdir -p "$GB_WORK/logs/slurm"
job=$(sbatch --parsable --account=ACCOUNT --partition=PARTITION --qos=QOS \
  --array=0-7 --cpus-per-task=16 --mem=64G --time=24:00:00 \
  --output="$GB_WORK/logs/slurm/hybrid-%A_%a.out" --error="$GB_WORK/logs/slurm/hybrid-%A_%a.err" \
  ops/hybrid/workers.sbatch ssh evaluator "$GB_WORK/hybrid" "$GB_WORK/worker.ssh.toml" \
  "$GB_WORK/images/gammaboard.sif" "$GB_WORK/resources" 16)
printf '%s\n' "$job"
```

This launches 128 evaluators in eight allocations. Adjust the count and resources
for the workload. Each allocation waits up to ten minutes for its forward after
starting (`HYBRID_CONNECT_TIMEOUT` overrides that wait).

**Local host, terminal 3 — keep the forwarding helper running:** use the numeric
job/array ID printed above. Substitute the actual local database socket, including
its port, and the absolute paths on the cluster.

```bash
python3 ops/hybrid/ssh.py start --login USER@LOGIN_NODE \
  --database-socket /local/board/resources/db/socket/.s.PGSQL.5400 \
  --remote-script /cluster/gammaboard/ops/hybrid/ssh.py \
  --fleet /cluster/workspace/hybrid --jobs JOB_ID \
  --identity /cluster/home/USER/.ssh/compute_node_key
```

The helper handles staggered array starts and closes forwards when jobs finish.
Pass several numeric IDs after `--jobs` to include sampler jobs. Once the workers
appear under System → Workers, assign/start the run with its placement requirements.

For an interactive login (password or MFA), open a private control socket locally
and pass `--control-path "$mux/control"` to `ssh.py start`. This reuses the
already authenticated first hop for setup, forwarding and cleanup. The helper
cancels its forward when the job ends. Close the master after the test.

```bash
mux=$(mktemp -d)
ssh -MNf -S "$mux/control" USER@LOGIN_NODE
# Run the ssh.py start command above with --control-path "$mux/control".
ssh -S "$mux/control" -O exit USER@LOGIN_NODE
rmdir "$mux"
```

Open the master exactly as shown. Adding `-o ControlMaster=yes` to `-M` selects
`ask` mode: the master then refuses every command that is not confirmed, and
OpenSSH falls back to new logins. On first use, compare the login node's host key
with the site's published fingerprints. Keep to one authenticated master. A login
node can temporarily refuse a source address after a burst of new or failed
connections; UBELIX's other `submit0N` nodes share storage and Slurm.

If the cluster workspace is mounted read-only on the controller, add its local
`resources/` path to the instance's `paths.resource_roots`. Keep `state_folder`
relative. GammaBoard searches `<paths.state_dir>/resources` before the configured
roots. Check for an older state with the same relative name there. `$resources`
in a local process command expands to that primary directory. With the example
`cwd = "$resources/.."`, relative sampler checkpoints live under `paths.state_dir`.
The worker reads the same relative state under `/gb-resources` inside its image.

## Alternative transport: direct TCP

Keep the same local service, sampler and placement rules. Use this transport when
the compute nodes can reach an approved PostgreSQL interface on the local host.
Confirm the cluster source addresses and firewall rules with the site; addresses
from a past validation are not a portable configuration.

**Local host — configure PostgreSQL before launching workers:**

```toml
[database.tuning]
max_connections = 640
listen_addresses = "127.0.0.1,LOCAL_DATABASE_IP"
```

Drain existing workers before restarting PostgreSQL to apply listener/capacity
changes. For a non-loopback listener the managed launcher appends
`host all all samenet trust` to `pg_hba.conf` on every start. It replaces only its
own line and keeps yours above it. PostgreSQL applies the first matching line, so
add rules that exclude the local host's subnet from that fallback and admit only
the worker role from authorized compute addresses, with TLS and a password:

```text
host    all            all          LOCAL_SUBNET/24    reject
hostssl gammaboard_db  WORKER_ROLE  COMPUTE_IP/32      scram-sha-256
```

Create `WORKER_ROLE` with a password. Workers ran with `CONNECT` and `TEMPORARY`
on the database, `USAGE` on schema `public`, `SELECT, INSERT, UPDATE, DELETE` on its
tables and `USAGE, SELECT, UPDATE` on its sequences; repeat the grants after a
schema upgrade. Put the server certificate and key in the data directory and run
`ALTER SYSTEM SET ssl = on` (plus `ssl_cert_file`/`ssl_key_file`) before the restart.
An externally administered PostgreSQL service is an alternative when the site's
database/firewall policy needs to be owned separately.

Dashboard/API authentication and PostgreSQL authentication are independent.
Workers do not use the dashboard password. For password/TLS connections, mount an
owner-only `HYBRID_AUTH_DIR` containing `pgpass` and any CA certificate; the worker
container sees it at `/gb-auth`. The database URL can specify
`sslmode=verify-full&sslrootcert=/gb-auth/ca.crt` when the server supports that setup.

**Login node — copy [worker.tcp.toml](worker.tcp.toml):** replace `DB_HOST`, name,
user and port, then run the same submission command with `tcp` and
`"$GB_WORK/worker.tcp.toml"`. Omit the SSH helper. The job checks the database before
starting workers. Match each instance's actual database port; it is independent
of the dashboard/API port.

The job checks the database once at startup and exits if no rule admits it. To
find a node's source address, run `ip route get DB_IP` in a short allocation on that
node (for example `srun -w NODE ... ip route get DB_IP`), authorize that `/32`, and
submit the worker job with `--nodelist=NODE`. Export `HYBRID_AUTH_DIR` before
`sbatch`. Keep `pgpass` mode 0600 in a private cluster directory, for example
under your home. With `sslmode=verify-full`, the certificate must cover the
hostname or IP in the worker URL. On the database host the following query
confirms the connection while the worker is live:

```sql
SELECT a.client_addr, s.ssl, s.version, count(*)
FROM pg_stat_activity AS a JOIN pg_stat_ssl AS s USING (pid)
WHERE a.datname = current_database() AND a.usename = 'YOUR_WORKER_ROLE'
GROUP BY a.client_addr, s.ssl, s.version;
```

Check `FLEET/JOB_ID/INDEX/database-check.json` for database reachability, then
verify the assigned roles, per-worker evaluated-sample counts, completed tasks
and published results. A reachable socket alone does not exercise native warmup,
sampler feedback, checkpoint handoff or observable accumulation. The
[GL638 hybrid validation](../../docs/validation/2026-12-09-ubelix-gl638-hybrid.md)
records a complete SSH and TCP setup; the [previous one](../../docs/validation/2026-12-08-ubelix-gl638.md)
analyses the evaluator failures it observed.

## Optional: move the sampler into Slurm

Change the child/integration run's requirement to
`sampler_requirements = { cluster_sampler = 1 }`. Native GammaBoard samplers need
no provider image. For a process sampler, build its provider image using that
project's instructions; the GammaBoard image does not install its Python/ML stack.

**Login node — submit one process-sampler node:**

```bash
export GB_WORK=/cluster/workspace
export HYBRID_SAMPLER_IMAGE=/cluster/providers/sampler.sif
export HYBRID_SAMPLER_STATE=/cluster/checkpoints
mkdir -p "$HYBRID_SAMPLER_STATE"
sbatch --account=ACCOUNT --partition=PARTITION --qos=QOS \
  --cpus-per-task=4 --mem=16G --time=24:00:00 \
  ops/hybrid/workers.sbatch ssh sampler "$GB_WORK/hybrid" "$GB_WORK/worker.ssh.toml" \
  "$GB_WORK/images/gammaboard.sif" "$GB_WORK/resources" 1
```

Add its job ID to the SSH helper, or use `tcp` with the TCP config. Submit from the
checkout root so the job finds [process-sampler.sh](process-sampler.sh), or set
`HYBRID_SAMPLER_WRAPPER` to its absolute cluster path. In the sampling task:

```toml
[task_queue.sampler.config]
kind = "process_sampler"
command = ["/gb-process-sampler", "your-sampler-entrypoint"]
cwd = "/gb-worker/control"
```

The outer process starts in `/gb-worker/control`; the wrapper starts the provider
inside `/checkpoints`. Put writable sampler outputs and required model files there
and use distinct paths for independent training runs. The provider wrapper binds
only this checkpoint directory; it does not automatically expose the outer
`/gb-resources` tree or an arbitrary compiler cache. Additional provider inputs
require explicit binds in a suitable wrapper.

For GPUs, request the site's GPU allocation and export `HYBRID_GPU=1` before
submission. Both containers use `--nv` and forward Slurm's `CUDA_VISIBLE_DEVICES`.
`gpu_id="auto"` in a sampler chooses among visible GPUs; it does not request one.
Provider-specific compiler-cache setup belongs in the provider's guide/wrapper.

## Assignment, shutdown and recovery

These jobs are submitted manually. Dashboard worker requests do not call `sbatch`
for them. Inspect jobs with `squeue`/`sacct`; logs and connection records are under
`GB_WORK/hybrid/JOB_ID/ARRAY_INDEX`. Registration/forwarding problems appear there
before a worker can appear in the dashboard.

- For an orderly stop, pause/drain the relevant runs and stop their workers through
  GammaBoard while PostgreSQL and the forwards are still available. Allocations
  exit when all their workers exit; then stop the helper and, if desired, the local
  service. A failed worker ends its allocation and stops its siblings.
- Stopping the forwarding helper disconnects workers. Restarting it with the same
  IDs can reconnect surviving jobs; it does not restore a sampler checkpoint or
  recreate jobs that already exited.
- `scancel JOB_ID` requests allocation termination. It is not confirmation of a
  successful checkpoint/drain. After a lost job, submit a new allocation and use
  GammaBoard's normal run resume controls, retaining the database and sampler
  checkpoint files. New jobs receive new runtime directories and node names.

Historical test scope, hosts and measurements are in the
[validation record](../../docs/validation/2026-12-02-hybrid-128-evaluators.md).
Use those observations as evidence at their recorded revisions, not as a guarantee
for a different image, GPU, network or state format.
