"""Shared benchmark deployment, run lifecycle, cards and measurement contracts."""

import fcntl
import json
import math
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import hashlib
import platform

ROOT = Path(__file__).resolve().parents[1]
# Failed runs keep their private deployment for diagnosis; later runs prune it.
RETAINED_DAYS = 7


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def machine_metadata():
    return dict(
        platform=platform.platform(),
        python=sys.version.split()[0],
        cpu_model=next(
            (
                line.split(":", 1)[1].strip()
                for line in Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")
            ),
            "unknown",
        ),
        started_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    )


def physical_cpus():
    """One logical CPU per physical core, restricted to our existing affinity.

    Smoke runs measure nothing. With GAMMABOARD_BENCH_CPU_SLOTS=N they reuse the
    allowed logical CPUs cyclically to offer at least N slots, so harness CPU
    layouts fit a small CI runner; roles then share CPUs.
    """
    allowed = sorted(os.sched_getaffinity(0))
    slots = int(os.environ.get("GAMMABOARD_BENCH_CPU_SLOTS", "0"))
    if slots:
        return [allowed[i % len(allowed)] for i in range(max(slots, len(allowed)))]
    seen, result = set(), []
    for cpu in allowed:
        base = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology")
        key = (
            base.joinpath("physical_package_id").read_text().strip(),
            base.joinpath("core_id").read_text().strip(),
        )
        if key not in seen:
            seen.add(key)
            result.append(cpu)
    return result


def core_loads(candidates, seconds=0.25):
    def counters():
        return {
            int(label[3:]): (sum(v[:8]), v[3] + v[4])
            for line in Path("/proc/stat").read_text().splitlines()
            for label, *raw in [line.split()]
            if label.startswith("cpu") and label[3:].isdigit()
            for v in [list(map(int, raw))]
        }

    first = counters()
    time.sleep(seconds)
    last = counters()
    loads = {}
    for cpu in candidates:
        siblings = []
        for part in (
            Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")
            .read_text()
            .strip()
            .split(",")
        ):
            low, _, high = part.partition("-")
            siblings.extend(range(int(low), int(high or low) + 1))
        loads[cpu] = max(
            1 - (last[c][1] - first[c][1]) / max(1, last[c][0] - first[c][0]) for c in siblings
        )
    return loads


def by_load(candidates, loads):
    """Candidates from least to most loaded.

    Repeated smoke slots (GAMMABOARD_BENCH_CPU_SLOTS) stay next to each other.
    Layouts that split this list into consecutive role blocks then keep the
    first and last roles on different CPUs, which the Rust I/O and amortization
    helpers require.
    """
    return sorted(candidates, key=lambda c: (loads[c], c))


def idle_cpus(candidates, count):
    return sorted(by_load(candidates, core_loads(set(candidates)))[:count])


def prune_retained(directory, days=RETAINED_DAYS):
    """Remove this user's idle private deployments older than `days`."""
    cutoff = time.time() - days * 86400
    for path in Path(directory).glob("gmb-scale-*"):
        try:
            info = path.lstat()
            stale = info.st_uid == os.getuid() and info.st_mtime <= cutoff
            if not stale or not path.is_dir() or path.is_symlink():
                continue
            if postmaster_alive(path / "resources/db/postgres/postmaster.pid"):
                continue  # an orphaned database still uses it
            with (path / ".lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)  # held by a running Session
                shutil.rmtree(path)
        except OSError:
            continue


def postmaster_alive(pid_file):
    try:
        os.kill(int(pid_file.read_text().split()[0]), 0)
    except (FileNotFoundError, IndexError, ValueError, ProcessLookupError):
        return False
    except PermissionError:
        return True
    return True


class Session:
    def __init__(
        self,
        binary,
        output,
        budget,
        offset,
        max_connections=128,
        infrastructure_cpus=None,
        shared_buffers=None,
        database_directory="/tmp",
        keep_instance=None,
        worker_environments=None,
        worker_arguments=None,
        database_name="gammaboard_db",
        host=None,
    ):
        """A private deployment: API on 4000+offset, PostgreSQL on 5400+offset.

        worker_environments/worker_arguments map a pinned worker's name to extra
        environment variables / global service arguments (before `node run`).
        host is this machine's address for evaluators on other machines (see
        start_remote_evaluators); `output` must then be on a filesystem they share.
        """
        self.binary, self.output, self.offset = binary, output, offset
        self.deadline = time.monotonic() + budget - 90  # Reserve graceful worker/database shutdown.
        self.keep_instance = keep_instance is not None
        if self.keep_instance:
            self.directory=Path(keep_instance).absolute()
            self.directory.mkdir(parents=True,exist_ok=False)
        else:
            prune_retained(database_directory)
            self.directory = Path(tempfile.mkdtemp(prefix="gmb-scale-", dir=database_directory))
            self.lock = (self.directory / ".lock").open("a")
            fcntl.flock(self.lock, fcntl.LOCK_EX)
        self.instance=self.directory/"instance.toml"
        self.database_url = f"postgresql://postgres@127.0.0.1:{5400+offset}/{database_name}"
        self.endpoint=f"http://127.0.0.1:{4000+offset}"
        self.instance.write_text(f'''name="benchmark"
[paths]
state_dir={json.dumps(str(self.directory/"control"))}
log_dir={json.dumps(str(self.directory/"logs"))}
temp_dir={json.dumps(str(self.directory/"tmp"))}
template_dir={json.dumps(str(ROOT/"resources/templates"))}
resource_roots=[{json.dumps(str(self.directory/"resources"))}]
[database]
mode="managed"
port={5400+offset}
name={json.dumps(database_name)}
data_dir={json.dumps(str(self.directory/"resources/db/postgres"))}
socket_dir={json.dumps(str(self.directory/"socket"))}
[database.tuning]
max_connections={max_connections}
listen_addresses={json.dumps(",".join(dict.fromkeys(["127.0.0.1", host or "127.0.0.1"])))}
{f'shared_buffers={json.dumps(shared_buffers)}' if shared_buffers else ''}
[server]
api_port={4000+offset}
dashboard_dir={json.dumps(str(ROOT/"dashboard/build"))}
''')
        if host:
            # Remote evaluators reach only the database; their files stay below `output`.
            self.worker_instance = output / "worker-instance.toml"
            self.worker_instance.write_text(f'''name="benchmark-worker"
[paths]
state_dir={json.dumps(str(output/"evaluators/control"))}
log_dir={json.dumps(str(output/"evaluators/logs"))}
temp_dir={json.dumps(str(output/"evaluators/tmp"))}
template_dir={json.dumps(str(ROOT/"resources/templates"))}
resource_roots=[{json.dumps(str(output/"evaluators/resources"))}]
[database]
mode="external"
url={json.dumps(f"postgresql://postgres@{host}:{5400+offset}/{database_name}")}
''')
        self.infrastructure_cpus = infrastructure_cpus
        self.workers = []
        self.launchers = []
        self.worker_environments = worker_environments or {}
        self.worker_arguments = worker_arguments or {}

    def argv(self, *args):
        if args[0] == "benchmark" or args[:2] == ("node","run"):
            return [str(self.binary),"--instance",str(self.instance),"--json",*map(str,args)]
        if args[0] in ("start","db"):
            return [str(self.binary),"--instance",str(self.instance),"--json",*map(str,args)]
        return [str(self.binary.with_name("gb")),"--endpoint",self.endpoint,"--json",*map(str,args)]

    def cli(self, *args, timeout=90, cpus=None):
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("suite time budget exhausted; partial results were retained")
        result = subprocess.run(
            pinned_command(cpus or self.infrastructure_cpus, self.argv(*args)),
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=min(timeout, remaining),
        )
        if result.returncode:
            raise RuntimeError(f"GammaBoard {args}: {result.stdout}\n{result.stderr}")
        value=json.loads(result.stdout)
        return value["created"] if args[:2]==("run","create") else value

    def db_command(self, command):
        result = subprocess.run(
            pinned_command(self.infrastructure_cpus, self.argv("start","--api-only") if command=="start" else self.argv("stop")),
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=90,
        )
        with (self.output / "database.log").open("a") as log:
            log.write(result.stdout + result.stderr)
        if result.returncode:
            raise RuntimeError(f"database {command} failed; inspect database.log")
        if command=="stop":
            # The service gives PostgreSQL's shutdown checkpoint up to 600 s;
            # after heavy benchmark writes on a busy disk it can take minutes.
            deadline=time.monotonic()+630
            receipt=self.directory/"control/status.json"
            while not receipt.exists() or json.loads(receipt.read_text()).get("state")!="stopped":
                if time.monotonic()>deadline:raise RuntimeError("service process shutdown not confirmed")
                time.sleep(.1)

    def __enter__(self):
        try:
            with socket.socket() as sock:
                if sock.connect_ex(("127.0.0.1", 5400 + self.offset)) == 0:
                    raise RuntimeError("database port occupied; choose another --port-offset")
            self.db_command("start")
            self.cli("worker", "list")
            return self
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise

    def __exit__(self, exc_type, *_):
        errors = []
        started = time.monotonic()
        # Cleanup has its own allowance even when the measurement budget expires.
        self.deadline = time.monotonic() + 90
        if self.workers:
            try:
                self.cli("worker", "stop", "--all")
                deadline = time.monotonic() + 75
                for worker in self.workers:
                    worker.wait(timeout=max(0.01, deadline - time.monotonic()))
                if any(worker.returncode != 0 for worker in self.workers):
                    errors.append("a worker exited unsuccessfully")
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                errors.append(str(error))
        # Signal the whole owned fleet first, then use one deadline per wave.
        # A failed 512-worker shutdown must not wait seconds for each worker.
        for sig in (signal.SIGTERM, signal.SIGKILL):
            live = [worker for worker in self.workers if worker.poll() is None]
            for worker in live:
                try:
                    os.killpg(worker.pid, sig)
                except ProcessLookupError:
                    pass
            deadline = time.monotonic() + 5
            for worker in live:
                try:
                    worker.wait(timeout=max(0.01, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    pass
        if any(worker.poll() is None for worker in self.workers):
            errors.append("owned workers remained after forced cleanup")
        try:
            self.db_command("stop")
        except (RuntimeError, subprocess.SubprocessError, OSError) as error:
            errors.append(str(error))
        retained = self.keep_instance or exc_type is not None or bool(errors)
        write_json(
            self.output / "cleanup.json",
            dict(
                clean=not errors,
                errors=errors,
                elapsed_seconds=time.monotonic() - started,
                retained=retained,
            ),
        )
        if self.keep_instance:
            import shlex
            command=shlex.join([str(self.binary.with_name("gb")),"--instance",str(self.instance),"start"])
            write_json(self.output/"retained-instance.json",dict(instance=str(self.instance),restart_command=command,processes_stopped=not errors,endpoint=self.endpoint))
            print(f"Instance retained at {self.directory}. Reopen without workers: {command}",file=sys.stderr)
        elif not retained:
            shutil.rmtree(self.directory)
        else:
            print(
                f"Deployment diagnostics retained in {self.directory} for {RETAINED_DAYS} days",
                file=sys.stderr,
            )
        if getattr(self, "lock", None) is not None:
            self.lock.close()
        if errors and exc_type is None:
            raise RuntimeError("; ".join(errors))

    def start_pinned_workers(self, evaluator_cpus, sampler_cpu):
        """Pin each evaluator to its supplied CPU; sampler/database cores are separate."""
        nodes = [("bench-s", sampler_cpu, "bench_sampler")]
        nodes += [
            (f"bench-e-{index:03d}", cpu, "bench_evaluator")
            for index, cpu in enumerate(evaluator_cpus)
        ]
        for name, cpu, capability in nodes:
            with (self.output / f"{name}.log").open("w") as log:
                self.workers.append(
                    subprocess.Popen(
                        pinned_command(
                            cpu if isinstance(cpu, (list, tuple)) else [cpu],
                            [
                                str(self.binary),
                                "--instance",
                                str(self.instance),
                                "--json",
                                *self.worker_arguments.get(name, []),
                                "node",
                                "run",
                                "--name",
                                name,
                                "--capability",
                                f"{capability}=1",
                            ],
                        ),
                        cwd=ROOT,
                        stdin=subprocess.DEVNULL,
                        stdout=log,
                        stderr=subprocess.STDOUT,
                        start_new_session=True,
                        env={**os.environ, **self.worker_environments.get(name, {})},
                    )
                )
        self.wait_registered(len(nodes), 60)

    def wait_registered(self, count, seconds):
        deadline = min(self.deadline, time.monotonic() + seconds)
        while time.monotonic() < deadline:
            if any(worker.poll() is not None for worker in self.workers):
                raise RuntimeError("a worker process exited; inspect its log")
            if len(self.cli("worker", "list")) == count:
                return
            time.sleep(0.25)
        raise TimeoutError("worker registration timed out")

    def start_remote_evaluators(self, launchers, count):
        """Start `count` evaluators, split evenly over the launchers' machines.

        A launcher is a command prefix that runs its arguments, unchanged, on
        another machine (`srun --nodelist=...`); an empty one runs them here.
        Each launcher starts one shell that owns its share of the fleet.
        """
        registered = len(self.cli("worker", "list"))
        logs = self.output / "evaluators"
        logs.mkdir()
        self.launchers = launchers
        for index, launcher in enumerate(launchers):
            share = count // len(launchers) + (index < count % len(launchers))
            with (logs / f"launcher-{index}.log").open("w") as log:
                self.workers.append(
                    subprocess.Popen(
                        [*launcher, "sh", "-c", EVALUATOR_FLEET, "fleet", self.binary,
                         self.worker_instance, logs, f"bench-e-{index}", str(share)],
                        cwd=ROOT,
                        stdin=subprocess.DEVNULL,
                        stdout=log,
                        stderr=subprocess.STDOUT,
                        start_new_session=True,
                    )
                )
        self.wait_registered(registered + count, 60 + count / 4)

    def evaluator_host_cpu(self):
        """(busy, total) CPU time counters of every launcher's machine."""
        counters = []
        for launcher in self.launchers:
            line = subprocess.run(
                [*launcher, "head", "-n1", "/proc/stat"],
                capture_output=True, text=True, timeout=60, check=True,
            ).stdout.split()
            values = [int(value) for value in line[1:9]]
            counters.append((sum(values) - values[3] - values[4], sum(values)))
        return counters


def busy_fractions(start, end):
    """Fraction of CPU time spent busy between two evaluator_host_cpu readings."""
    return [
        (busy - busy0) / (total - total0)
        for (busy0, total0), (busy, total) in zip(start, end)
    ]


# Arguments: service binary, worker instance, log directory, name prefix, count.
EVALUATOR_FLEET = """
export TOKIO_WORKER_THREADS=1
for i in $(seq 1 "$5"); do
    name=$(printf '%s-%04d' "$4" "$i")
    "$1" --instance "$2" --json node run --name "$name" \\
        --capability bench_evaluator=1 >"$3/$name.log" 2>&1 &
done
wait
"""


def pinned_command(cpus, command):
    return ["taskset", "-c", ",".join(map(str, cpus)), *command] if cpus else command


def run_card(
    batch_size,
    sampler_min_tick_time_ms=10,
    telemetry_interval_ms=2000,
    max_generation_size=262144,
    evaluator_telemetry_interval_ms=None,
):
    return f"""name = "scaling-benchmark"
[evaluator]
kind = "unit"
continuous_dims = 6
cpu_iterations_per_sample = 0
[evaluator_runner_params]
performance_snapshot_interval_ms = {evaluator_telemetry_interval_ms or telemetry_interval_ms}
[sampler_aggregator_runner_params]
min_tick_time_ms = {sampler_min_tick_time_ms}
frontend_sync_interval_ms = {telemetry_interval_ms}
performance_snapshot_interval_ms = {telemetry_interval_ms}
[sampler_aggregator_runner_params.queue]
fixed_batch_size = {batch_size}
max_batch_size = {batch_size}
max_generation_size = {max_generation_size}
[[task_queue]]
name = "measure"
kind = "sample"
stop_condition = {{ max_samples = 1000000000000 }}
accumulator = {{ config = "scalar" }}
sampler = {{ config = {{ kind = "naive_monte_carlo", seed = 1234 }} }}
"""


def load_results(directory):
    path = directory / "results.jsonl"
    return (
        [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
        if path.exists()
        else []
    )


def inline(value):
    """Encode the small JSON-compatible configuration subset as inline TOML."""
    if isinstance(value, dict):
        return "{ " + ", ".join(
            f"{json.dumps(k)} = {inline(v)}" for k, v in value.items() if v is not None
        ) + " }"
    if isinstance(value, list):
        return "[" + ", ".join(map(inline, value)) + "]"
    return json.dumps(value, allow_nan=False)


def histograms(output):
    """Histogram statistics of a persisted `gammaloop` accumulator.

    A receiver with an observable definition persists `observable_receiver`;
    one without a definition still persists a `bundle`.
    """
    receiver = output.get("observable_receiver")
    if receiver is not None:
        return receiver["statistics"]["histograms"]
    return output.get("bundle", {}).get("histograms", {})


def fresh_directory(path):
    """Create an output directory, or accept one that exists and is empty."""
    path.mkdir(parents=True, exist_ok=True)
    if any(path.iterdir()):
        raise FileExistsError(f"{path} is not empty")
    return path.resolve()


def preserve_inputs(output, binary):
    """A later build or source edit must not change an experiment already running.

    A binary that already sits in a snapshot (the suite runner's `inputs/`, next
    to gb, the harness sources and migrations) is used as is.
    """
    snapshot = binary.parent
    if not ((snapshot / "migrations").is_dir() and (snapshot / "benchmarks").is_dir()):
        snapshot = output / "inputs"
        snapshot.mkdir()
        shutil.copy2(binary, snapshot / "gammaboard")
        # Deployment drives the server through the gb CLI next to the binary.
        shutil.copy2(binary.with_name("gb"), snapshot / "gb")
        shutil.copytree(
            ROOT / "benchmarks", snapshot / "benchmarks", ignore=shutil.ignore_patterns("__pycache__")
        )
        migrations = Path(os.environ.get("GAMMABOARD_MIGRATIONS_DIR", ROOT / "migrations"))
        shutil.copytree(migrations, snapshot / "migrations")
        binary = snapshot / "gammaboard"
    os.environ["GAMMABOARD_MIGRATIONS_DIR"] = str(snapshot / "migrations")
    return binary, {
        str(p.relative_to(snapshot)): file_hash(p)
        for p in (snapshot / "benchmarks").rglob("*")
        if p.is_file()
    }


def activity(measurement):
    first, last = measurement["snapshots"][0], measurement["snapshots"][-1]
    result = {}
    for collection, field, role in [
        ("evaluators", "metrics", "evaluator"),
        ("samplers", "metrics", "sampler"),
    ]:
        start = {r["worker_id"]: r[field] for r in first[collection]}
        end_ids = [r["worker_id"] for r in last[collection]]
        if (
            not start
            or set(start) != set(end_ids)
            or len(start) != len(first[collection])
            or len(set(end_ids)) != len(end_ids)
        ):
            raise ValueError("missing, duplicate or changed worker coverage")
        total = dict(elapsed_seconds=0.0, compute_seconds=0.0, io_seconds=0.0)
        for row in last[collection]:
            a, b = start[row["worker_id"]], row[field]
            epoch = "epoch"
            if any(
                a.get(k) is None or a.get(k) != b.get(k) for k in [epoch, "node_uuid", "task_id"]
            ):
                raise ValueError("worker identity changed")
            delta = {k: b["busy"][k] - a["busy"][k] for k in total}
            elapsed = delta["elapsed_seconds"]
            if elapsed <= 0 or any(
                not math.isfinite(v) or v < 0 or v > elapsed + 1e-9 for v in delta.values()
            ):
                raise ValueError("invalid busy interval")
            for k, v in delta.items():
                total[k] += v
        for lane in ["compute", "io"]:
            result[f"{role}_{lane}"] = 100 * total[f"{lane}_seconds"] / total["elapsed_seconds"]
    return result
