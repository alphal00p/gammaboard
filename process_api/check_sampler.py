#!/usr/bin/env python3
"""Check a process sampler's public protocol and checkpoint lifecycle.

Use the executable and arguments from your run card:
  python -B process_api/check_sampler.py /path/to/sampler --init-args @source.json
  python -B process_api/check_sampler.py /path/to/sampler --init-args @source.json \
    --stage-init-args @destination.json

Executable workers use their own environment. Python module:Class and
/path/module.py:Class also work using the checker's interpreter and SDK.
Configuration and snapshots are opaque: no arguments or artifact paths are changed.
Only one fresh source is constructed; subsequent processes restore checkpoints.
Stage testing is opt-in, and numerical replay requires --compare-replay.
The checker needs NumPy and the SDK. It creates no GammaBoard records or reports;
users must clean up artifacts created by their sampler. Commit events are simulated.

Exit codes: 0 = required checks passed, 1 = failed check, 2 = invalid setup or
inconclusive required check, 130 = interrupted. Optional unexercised checks do not
fail the run. Time and sample budgets bound the checks, not the sampler's lifetime.
"""

from __future__ import annotations

import argparse
import importlib
import importlib.util
import inspect
import itertools
import json
import math
import os
import sys
import time
from collections import Counter, deque
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path

sys.dont_write_bytecode = True
SDK_SOURCE = Path(__file__).resolve().parent / "python" / "src"
sys.path.insert(0, os.getcwd())
if SDK_SOURCE.is_dir():
    sys.path.insert(0, str(SDK_SOURCE))

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_common import CheckError, RemoteError, RpcWorker, Unexercised, Unsupported

NOTICE = (
    "No GammaBoard runs, tasks, database records or persistent test reports are created. "
    "Your sampler may create or modify files during initialization, snapshots or cleanup. "
    "Use disposable sampler output paths; you are responsible for cleaning up those artifacts."
)
HOOKS = (
    "feedback",
    "from_stage",
    "checkpoint_committed",
    "pdf",
    "discrete_mass",
    "diagnostics",
    "persisted_output",
)


def load_entry(entry):
    module_name, sep, qualname = entry.rpartition(":")
    if not sep or not module_name or not qualname:
        raise ValueError("entry point must be module:Class or /path/to/module.py:Class")
    if module_name.endswith(".py"):
        path = Path(module_name).resolve()
        sys.path.insert(0, str(path.parent))
        spec = importlib.util.spec_from_file_location("_sampler_under_test", path)
        if spec is None or spec.loader is None:
            raise ValueError(f"cannot import {path}")
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        spec.loader.exec_module(module)
    else:
        module = importlib.import_module(module_name)
    target = module
    for name in qualname.split("."):
        target = getattr(target, name)
    if not inspect.isclass(target):
        raise TypeError("entry point must refer to a sampler class")
    return target


def worker_main(entry):
    # Install the SDK's normal print redirection before importing user modules.
    from gammaboard_process.abc import Sampler
    from gammaboard_process.log import install_print_redirect
    from gammaboard_process.runners import _SamplerWorker

    install_print_redirect()
    target = load_entry(entry)

    class ProbeWorker(_SamplerWorker):
        def handle(self, method, params, req_binary=b""):
            if method == "_sampler_check_info":
                if self.sampler is None:
                    raise RuntimeError("worker not initialized")
                result = {}
                for name in HOOKS:
                    method = getattr(
                        self.target if name == "from_stage" else self.sampler,
                        name,
                        None,
                    )
                    base = getattr(Sampler, name, None)
                    implementation = getattr(method, "__func__", method)
                    default = getattr(base, "__func__", base)
                    result[name] = (
                        callable(method)
                        and implementation is not default
                        and not getattr(method, "__isabstractmethod__", False)
                    )
                return result
            return super().handle(method, params, req_binary)

    ProbeWorker(target).run()


def validate_snapshot(state, label="snapshot"):
    """Match the host's non-null JSON and exact integer representation limits."""
    if state is None:
        raise CheckError("snapshot must not be None/null")
    json.dumps(state, allow_nan=False)
    pending = [(label, state)]
    while pending:
        path, value = pending.pop()
        if type(value) is int and not -(2**63) <= value <= 2**64 - 1:
            raise CheckError(
                f"{path}: integer exceeds GammaBoard's exact 64-bit JSON range; encode large RNG integers as strings"
            )
        if isinstance(value, dict):
            pending.extend((f"{path}.{key}", item) for key, item in value.items())
        elif isinstance(value, list):
            pending.extend(
                (f"{path}[{index}]", item) for index, item in enumerate(value)
            )


class Worker(RpcWorker):
    def __init__(self, options, init_args, domain, initialization):
        from gammaboard_process.protocol import PROTOCOL

        self.crashed = False
        command = options.command or [
            sys.executable,
            "-B",
            str(Path(__file__).resolve()),
            "--_worker",
            options.entry,
        ]
        try:
            super().__init__(
                options,
                command,
                "sampler",
                {
                    "protocol": PROTOCOL,
                    "role": "sampler",
                    "domain": domain.to_dict(),
                    "args": init_args,
                    "evaluator_metadata": options.metadata,
                    "initialization": initialization,
                },
            )
            self.hooks = (
                self.call("_sampler_check_info", {})[0]
                if options.command is None
                else {
                    "checkpoint_committed": self.initialized.get("checkpoint_committed")
                    is True
                }
            )
        except BaseException:
            if hasattr(self, "process"):
                self.close(force=True)
            raise

    def snapshot(self):
        result, binary = self.call("snapshot", {})
        if binary or result.get("snapshot") is None:
            raise CheckError(
                "snapshot must return non-null JSON state without binary data"
            )
        state = result["snapshot"]
        validate_snapshot(state)
        return state

    def acknowledge(self, snapshot):
        if self.initialized.get("checkpoint_committed") is True:
            require_ack(*self.call("checkpoint_committed", {"snapshot": snapshot}))

    def crash(self):
        # A lost commit notification is followed by process exit, not another
        # callback that could legitimately clean up an unacknowledged candidate.
        self.crashed = True
        self.close(force=True)

    def __exit__(self, exc_type, *rest):
        if self.crashed:
            self.close()
        else:
            super().__exit__(exc_type, *rest)


def require_ack(response, binary):
    if response.get("ok") is not True or binary:
        raise CheckError("callback did not acknowledge with ok=true")


@dataclass
class Event:
    method: str
    params: dict
    binary: bytes
    response: dict
    output: bytes


@dataclass
class Trajectory:
    events: list[Event] = field(default_factory=list)
    samples: int = 0
    feedback_draws: int = 0
    statuses: set[str] = field(default_factory=set)
    pending: list = field(default_factory=list)
    last_batch: object = None


def decode_draw(domain, limit, result, binary):
    from gammaboard_process.batch_codec import BatchCodec

    kind = result.get("kind")
    if kind in ("waiting", "finished"):
        if binary:
            raise CheckError(f"{kind} response must not carry samples")
        return None
    if kind != "batch":
        raise CheckError(f"unexpected generation status: {kind!r}")
    count = result.get("nr_samples")
    if type(count) is not int or not 1 <= count <= limit:
        raise CheckError(f"batch size {count!r} is outside 1..{limit}")
    remaining = result.get("training_remaining")
    if remaining is not None and (type(remaining) is not int or remaining < count):
        raise CheckError("training_remaining must be an integer covering this draw")
    return BatchCodec(domain).decode(result, binary, weighted=True)


def feedback_request(domain, batch, kind):
    import numpy as np

    # Bounded integrands avoid overflow even for large finite sampling weights.
    values = (
        np.asarray(
            [
                0.5 + 0.25 * (float(np.sin(row).mean()) if len(row) else 0.0)
                for row in batch.xs_continuous
            ]
        )
        * batch.weights
    )
    if kind == "zero":
        values[:] = 0.0
    elif kind == "signed":
        values[1::2] *= -1.0
    if not np.isfinite(values).all():
        raise CheckError("toy feedback overflowed")
    # For an augmented domain, use the requested stratum as the actual stratum.
    # Deliberate cross-stratum masking is outside this synthetic evaluator.
    prefixes = list(bounded_prefixes(domain))
    params = {"nr_values": len(values)}
    binary = np.asarray(values, dtype="<f8").tobytes()
    if prefixes and prefixes != [()]:
        indices = {p: i for i, p in enumerate(prefixes)}
        labels = []
        for row in batch.xs_discrete:
            match = next((p for p in prefixes if tuple(row[: len(p)]) == p), None)
            if match is None:
                raise CheckError("generated sample has no valid stratum prefix")
            labels.append(indices[match])
        params["stratum_prefixes"] = [list(p) for p in prefixes]
        binary += np.asarray(labels + labels, dtype="<u8").tobytes()
    return params, binary


def bounded_prefixes(domain, limit=128):
    from gammaboard_process.domain import DiscreteAxisRole, RectangularDomain

    def rectangular(cards, prefix=()):
        if not cards:
            yield prefix
        else:
            for value in range(cards[0]):
                yield from rectangular(cards[1:], (*prefix, value))

    def visit(node):
        if isinstance(node, RectangularDomain):
            yield from rectangular(node.discrete_cardinalities[: node.strata_dims])
        elif node.axis_role == DiscreteAxisRole.STRATUM:
            for branch in node.branches:
                for suffix in visit(branch.domain):
                    yield (branch.index, *suffix)
        else:
            yield ()

    result = list(itertools.islice(visit(domain), limit + 1))
    if len(result) > limit:
        raise Unexercised(f"test fixture exceeds {limit} stratum prefixes")
    return result


def record_call(worker, trajectory, method, params, binary=b""):
    response, output = worker.call(method, params, binary)
    trajectory.events.append(Event(method, params, binary, response, output))
    if method != "generate":
        require_ack(response, output)
    return response, output


def drive(
    worker,
    domain,
    options,
    *,
    pending=(),
    pause_on_feedback=False,
    pause_on_batch=False,
):
    """Supply bounded synthetic feedback only for draws that request it."""
    trajectory = Trajectory()
    pending = deque(pending)

    def feedback():
        params, binary = pending.popleft()
        record_call(worker, trajectory, "feedback", params, binary)
        trajectory.feedback_draws += 1

    # Saved pending draws precede any new generation after recovery.
    while pending:
        feedback()
    for index in range(options.max_calls):
        if trajectory.samples >= options.max_samples:
            break
        limit = min(
            options.batch_sizes[index % len(options.batch_sizes)],
            options.max_samples - trajectory.samples,
        )
        response, binary = record_call(
            worker, trajectory, "generate", {"max_samples": limit}
        )
        batch = decode_draw(domain, limit, response, binary)
        kind = response["kind"]
        trajectory.statuses.add(kind)
        if kind == "finished":
            break
        if kind == "waiting":
            if pending:
                feedback()
            else:
                # WAITING need not mean that feedback is the only way to progress.
                time.sleep(min(0.05, max(0, options.deadline - time.monotonic())))
            continue
        trajectory.samples += len(batch.weights)
        trajectory.last_batch = batch
        if response.get("training_remaining") is not None:
            pending.append(feedback_request(domain, batch, options.feedback))
        if pause_on_batch or (pause_on_feedback and pending):
            trajectory.pending = list(pending)
            return trajectory
        # Exercise multiple outstanding draws while retaining FIFO feedback.
        if len(pending) >= 4:
            feedback()
    while pending:
        feedback()
    return trajectory


def replay(worker, domain, options, trajectory):
    import numpy as np

    if trajectory.samples == 0:
        raise Unexercised("no samples available for numerical replay comparison")

    for index, event in enumerate(trajectory.events):
        response, binary = worker.call(event.method, event.params, event.binary)
        if event.method == "generate":
            expected = decode_draw(
                domain, event.params["max_samples"], event.response, event.output
            )
            actual = decode_draw(domain, event.params["max_samples"], response, binary)
            if response.get("kind") != event.response.get("kind"):
                raise CheckError(f"replay call {index}: generation status changed")
            if response.get("training_remaining") != event.response.get(
                "training_remaining"
            ):
                raise CheckError(f"replay call {index}: training_remaining changed")
            if actual is not None:
                for key in ("xs_discrete", "xs_continuous", "weights"):
                    left, right = getattr(expected, key), getattr(actual, key)
                    if len(left) != len(right):
                        raise CheckError(f"replay call {index}: {key} length changed")
                    for a, b in zip(left, right):
                        if np.shape(a) != np.shape(b):
                            raise CheckError(
                                f"replay call {index}: {key} shape changed"
                            )
                        equal = (
                            np.array_equal(a, b)
                            if key == "xs_discrete"
                            else np.allclose(a, b, rtol=options.rtol, atol=options.atol)
                        )
                        if not equal:
                            raise CheckError(
                                f"replay call {index}: {key} changed after restoration"
                            )
        elif response != event.response or binary != event.output:
            raise CheckError(
                f"replay call {index}: {event.method} acknowledgement changed"
            )


@dataclass
class Result:
    name: str
    importance: str
    status: str
    detail: str


class Report:
    def __init__(self):
        self.results = []

    def add(self, name, importance, status, detail):
        self.results.append(Result(name, importance, status, str(detail)))
        print(f"{status:12} [{importance}] {name}: {detail}", flush=True)

    def check(self, name, importance, fn):
        try:
            detail = fn()
            self.add(name, importance, "PASS", detail or "ok")
            return True
        except Unsupported as exc:
            self.add(name, importance, "SKIP", exc)
        except Unexercised as exc:
            self.add(name, importance, "INCONCLUSIVE", exc)
        except Exception as exc:  # noqa: BLE001 - every failed check must appear in the final summary
            self.add(name, importance, "FAIL", f"{type(exc).__name__}: {exc}")
        return False

    def finish(self):
        print("\nSummary")
        print(f"{'Feature':43} {'Requirement':12} Result")
        for result in self.results:
            print(f"{result.name:43} {result.importance:12} {result.status}")
        counts = Counter(result.status for result in self.results)
        print(
            "; ".join(
                f"{counts[status]} {status}"
                for status in ("PASS", "FAIL", "SKIP", "INCONCLUSIVE")
            )
        )
        print("\n" + NOTICE)
        if counts["FAIL"]:
            return 1
        if any(r.importance == "required" and r.status != "PASS" for r in self.results):
            return 2
        return 0


@dataclass
class Checkpoint:
    state: object
    args: dict
    pending: list = field(default_factory=list)


class Suite:
    def __init__(self, options, report):
        self.options, self.report = options, report
        self.domain = options.domain
        self.hooks = {}
        self.training = False
        self.checkpoint = None

    def worker(self, args, initialization):
        return Worker(self.options, args, self.domain, initialization)

    @contextmanager
    def restored(self, checkpoint=None, *, ready=True):
        checkpoint = self.checkpoint if checkpoint is None else checkpoint
        with self.worker(
            checkpoint.args, {"kind": "restore", "state": checkpoint.state}
        ) as worker:
            if ready:
                for params, binary in checkpoint.pending:
                    require_ack(*worker.call("feedback", params, binary))
            yield worker

    def optional(self, name):
        if self.hooks.get(name) is False:
            raise Unsupported(
                "method absent, SDK default, or capability not advertised"
            )

    def initialize(self):
        with self.worker(self.options.init_args, {"kind": "fresh"}) as worker:
            self.hooks = worker.hooks
            state = worker.snapshot()
            self.checkpoint = Checkpoint(state, self.options.init_args)
            worker.acknowledge(state)
        return "one fresh source initialized; JSON checkpoint recorded; clean shutdown"

    def baseline(self):
        with self.restored() as worker:
            result = drive(worker, self.domain, self.options)
        self.training = result.feedback_draws > 0
        self.report.add(
            "Training feedback and draw ordering",
            "conditional",
            "PASS" if self.training else "SKIP",
            f"{result.feedback_draws} synthetic feedback draws"
            if self.training
            else "no draws requested feedback",
        )
        for status in ("waiting", "finished"):
            self.report.add(
                f"GenerationStatus.{status.upper()}",
                "optional",
                "PASS" if status in result.statuses else "INCONCLUSIVE",
                "handled"
                if status in result.statuses
                else "not observed; not required to occur",
            )
        if not result.samples:
            raise Unexercised("no samples within the configured budget")
        return f"{result.samples} valid samples after restoration; clean shutdown"

    def resume(self, checkpoint, expected):
        with self.restored(checkpoint, ready=False) as worker:
            if self.options.compare_replay:
                replay(worker, self.domain, self.options, expected)
            else:
                drive(worker, self.domain, self.options, pending=checkpoint.pending)
        return (
            "numerical continuation matches"
            if self.options.compare_replay
            else "checkpoint restored and continuation protocol validated; numerical equality not checked"
        )

    def roundtrip(self):
        with self.restored() as worker:
            advanced = drive(worker, self.domain, self.options, pause_on_batch=True)
            for request, binary in advanced.pending:
                require_ack(*worker.call("feedback", request, binary))
            checkpoint = Checkpoint(worker.snapshot(), self.checkpoint.args)
            self.checkpoint = checkpoint
            worker.acknowledge(checkpoint.state)
            expected = drive(worker, self.domain, self.options)
        return self.resume(checkpoint, expected)

    def missed_notification(self):
        with self.restored() as worker:
            checkpoint = Checkpoint(worker.snapshot(), self.checkpoint.args)
            # Simulate a durable save followed by a crash before the notice.
            worker.crash()
        self.checkpoint = checkpoint
        with self.restored(checkpoint) as worker:
            expected = drive(worker, self.domain, self.options)
        return self.resume(checkpoint, expected)

    def failed_save(self):
        checkpoint = self.checkpoint
        with self.restored(checkpoint, ready=False) as worker:
            expected = drive(
                worker, self.domain, self.options, pending=checkpoint.pending
            )
            worker.snapshot()  # Candidate B is deliberately not committed.
            second = drive(worker, self.domain, self.options)
            expected.events.extend(second.events)
            expected.samples += second.samples
        return "committed A after uncommitted B: " + self.resume(checkpoint, expected)

    def pending_feedback(self):
        if not self.training:
            raise Unsupported("no training draws observed")
        with self.restored() as worker:
            trajectory = drive(
                worker, self.domain, self.options, pause_on_feedback=True
            )
            if not trajectory.pending:
                raise Unexercised("no pending feedback within the configured budget")
            checkpoint = Checkpoint(
                worker.snapshot(), self.checkpoint.args, trajectory.pending
            )
            worker.crash()
        self.checkpoint = checkpoint
        with self.restored(checkpoint, ready=False) as worker:
            expected = drive(
                worker, self.domain, self.options, pending=checkpoint.pending
            )
        return self.resume(checkpoint, expected)

    def notifications(self):
        self.optional("checkpoint_committed")
        with self.restored() as worker:
            checkpoint = Checkpoint(worker.snapshot(), self.checkpoint.args)
            # Only this latest checkpoint is used after acknowledging it: samplers
            # may legitimately retire older artifacts on a successful commit.
            self.checkpoint = checkpoint
            worker.acknowledge(checkpoint.state)
            worker.acknowledge(checkpoint.state)
            expected = drive(worker, self.domain, self.options)
        return "duplicate notices accepted; " + self.resume(checkpoint, expected)

    def output(self, method, field):
        self.optional(method)
        with self.restored() as worker:
            response, binary = worker.call(method, {})
            if field not in response or binary:
                raise CheckError(f"missing {field} or unexpected binary output")
            value = response[field]
            json.dumps(value, allow_nan=False)
            if method == "diagnostics" and not isinstance(value, dict):
                raise CheckError("diagnostics must return a JSON object")
            if value is None:
                raise Unsupported("callback returned None (unavailable)")
        return "valid JSON output; no assumptions about its contents"

    def pdf(self):
        from gammaboard_process.batch_codec import BatchCodec

        self.optional("pdf")
        with self.restored() as worker:
            trajectory = drive(worker, self.domain, self.options, pause_on_batch=True)
            batch = trajectory.last_batch
            if batch is None:
                raise Unexercised("no generated points available for PDF query")
            params = BatchCodec(self.domain).encode(batch, len(batch.weights))
            params.pop("weights")
            params["nr_samples"] = len(batch.weights)
            values = probability_values(
                *worker.call("pdf", params), len(batch.weights), mass=False
            )
            for request, binary in trajectory.pending:
                require_ack(*worker.call("feedback", request, binary))
        available = sum(v is not None for v in values)
        if not available:
            raise Unsupported("all queried densities unavailable")
        return f"{available}/{len(values)} finite nonnegative densities; normalization not tested"

    def masses(self):
        from gammaboard_process.domain import RectangularDomain

        if self.hooks.get("discrete_mass") is False:
            if self.options.require_stratified:
                raise CheckError("stratified inference requires discrete_mass")
            self.optional("discrete_mass")
        prefixes = bounded_prefixes(self.domain)
        if self.options.require_stratified and prefixes == [()]:
            raise CheckError(
                "--require-stratified needs a domain with stratum prefixes"
            )
        queries = [{}]
        prefix_start = 1
        if prefixes != [()]:
            queries.extend(dict(enumerate(prefix)) for prefix in prefixes)
        # Exercise ordinary partial assignments even without strata.
        axis_start = len(queries)
        if (
            isinstance(self.domain, RectangularDomain)
            and self.domain.discrete_cardinalities
        ):
            queries.extend(
                {0: index}
                for index in range(min(self.domain.discrete_cardinalities[0], 4))
            )
        wire = [
            {"fixed_dims": [{"dim": d, "value": v} for d, v in query.items()]}
            for query in queries
        ]
        with self.restored() as worker:
            response, binary = worker.call("discrete_mass", {"subspaces": wire})
            values = probability_values(response, binary, len(queries), mass=True)
        if values[0] is not None and not math.isclose(
            values[0], 1, rel_tol=1e-8, abs_tol=1e-10
        ):
            raise CheckError("mass of the unrestricted domain must be 1")
        if prefixes != [()]:
            masses = values[prefix_start : prefix_start + len(prefixes)]
            if self.options.require_stratified and any(v is None for v in masses):
                raise CheckError("complete stratum-prefix masses are unavailable")
            if all(v is not None for v in masses) and not math.isclose(
                sum(masses), 1, rel_tol=1e-8, abs_tol=1e-10
            ):
                raise CheckError(
                    "masses of disjoint exhaustive stratum prefixes do not sum to 1"
                )
        if (
            isinstance(self.domain, RectangularDomain)
            and self.domain.discrete_cardinalities
            and self.domain.discrete_cardinalities[0] <= 4
        ):
            masses = values[axis_start:]
            if all(v is not None for v in masses) and not math.isclose(
                sum(masses), 1, rel_tol=1e-8, abs_tol=1e-10
            ):
                raise CheckError(
                    "masses of the exhaustive first-axis partition do not sum to 1"
                )
        if all(v is None for v in values):
            raise Unsupported("all queried masses unavailable")
        return (
            f"{sum(v is not None for v in values)}/{len(values)} valid marginal masses"
        )

    def stage(self):
        if self.options.stage_init_args is None:
            raise Unsupported(
                "supply --stage-init-args ({} enables handoff without overrides)"
            )
        self.optional("from_stage")
        destination = self.options.stage_init_args
        with self.restored() as worker:
            drive(worker, self.domain, self.options)
            source = Checkpoint(worker.snapshot(), self.checkpoint.args)
            self.checkpoint = source
            worker.acknowledge(source.state)
            source_continuation = drive(worker, self.domain, self.options)
        # Always check the source after attempting destination work, including
        # failures, without inspecting any private artifact paths.
        try:
            try:
                target = self.worker(
                    destination,
                    {
                        "kind": "from_stage",
                        "source_state": source.state,
                        "source_args": source.args,
                    },
                )
            except RemoteError as exc:
                if (
                    str(exc).startswith("NotImplementedError:")
                    or str(exc).splitlines()[0]
                    == "TypeError: sampler does not support from_stage"
                ):
                    raise Unsupported(str(exc)) from exc
                raise
            with target:
                checkpoint = Checkpoint(target.snapshot(), destination)
                target.acknowledge(checkpoint.state)
                continuation = drive(target, self.domain, self.options)
            self.resume(checkpoint, continuation)
            if not continuation.samples:
                raise Unexercised(
                    "destination produced no samples within the configured budget"
                )
        finally:
            self.report.check(
                "Source checkpoint after stage handoff",
                "conditional",
                lambda: self.resume(source, source_continuation),
            )
        return "destination initialized with exact stage args, sampled, and restored"

    def run(self):
        if not self.report.check(
            "Initialization and snapshot", "required", self.initialize
        ):
            self.report.add(
                "Dependent checks",
                "required",
                "INCONCLUSIVE",
                "no usable source checkpoint",
            )
            return
        baseline = self.report.check(
            "Generation, bounds and shutdown", "required", self.baseline
        )
        if not baseline and self.report.results[-1].status == "FAIL":
            self.report.add(
                "Dependent checks",
                "required",
                "INCONCLUSIVE",
                "invalid baseline generation",
            )
            return
        checks = [
            ("Checkpoint restoration", "required", self.roundtrip),
            (
                "Recovery after missed commit notice",
                "required",
                self.missed_notification,
            ),
            ("Uncommitted B preserves committed A", "required", self.failed_save),
            (
                "Recovery with pending feedback",
                "required" if self.training else "conditional",
                self.pending_feedback,
            ),
            ("Checkpoint commit notification", "optional", self.notifications),
            ("PDF return contract", "optional", self.pdf),
            (
                "Discrete mass return contract",
                "required" if self.options.require_stratified else "optional",
                self.masses,
            ),
            (
                "Diagnostics JSON",
                "optional",
                lambda: self.output("diagnostics", "diagnostics"),
            ),
            (
                "Persisted output JSON",
                "optional",
                lambda: self.output("persisted_output", "output"),
            ),
            ("Stage handoff", "optional", self.stage),
        ]
        for name, importance, check in checks:
            self.report.check(name, importance, check)


def probability_values(response, binary, length, *, mass):
    if binary or "values" not in response:
        raise CheckError("probability response must be JSON-only with a values field")
    values = response["values"]
    if values is None:
        return [None] * length
    if not isinstance(values, list) or len(values) != length:
        raise CheckError("probability response length does not match query count")
    for value in values:
        if value is not None and (
            type(value) not in (int, float)
            or not math.isfinite(value)
            or value < 0
            or (mass and value > 1)
        ):
            raise CheckError("probability response contains an invalid density/mass")
    return values


def json_object(value):
    try:
        parsed = json.loads(
            Path(value[1:]).read_text() if value.startswith("@") else value
        )
        if not isinstance(parsed, dict):
            raise TypeError("expected a JSON object")
        validate_snapshot(parsed, label="JSON argument")
        return parsed
    except (ValueError, TypeError, CheckError, OSError) as exc:
        raise argparse.ArgumentTypeError(str(exc)) from exc


def json_command(value):
    try:
        command = json.loads(value)
        if (
            not isinstance(command, list)
            or not command
            or any(not isinstance(arg, str) or "\x00" in arg for arg in command)
            or not command[0].strip()
        ):
            raise ValueError(
                "command must be a nonempty JSON array of strings with an executable first"
            )
        return command
    except ValueError as exc:
        raise argparse.ArgumentTypeError(str(exc)) from exc


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "entry",
        nargs="?",
        help="sampler executable, module:Class or /path/module.py:Class",
    )
    parser.add_argument(
        "--command",
        type=json_command,
        help='GammaBoard command as a JSON argument array, e.g. ["python", "-u", "worker.py"]; alternative to entry',
    )
    parser.add_argument(
        "--cwd",
        help="worker working directory (default: current directory); use the same directory as your run config",
    )
    parser.add_argument(
        "--init-args",
        type=json_object,
        default={},
        help="source arguments as JSON or @file; passed unchanged",
    )
    parser.add_argument(
        "--stage-init-args",
        type=json_object,
        default=None,
        help="enable stage handoff with these exact JSON arguments or @file; {} means no overrides",
    )
    parser.add_argument(
        "--domain",
        type=json_object,
        help="SDK domain JSON or @file; defaults to two continuous dimensions",
    )
    parser.add_argument(
        "--evaluator-metadata",
        dest="metadata",
        type=json_object,
        default={},
        help="metadata JSON or @file",
    )
    parser.add_argument(
        "--max-samples",
        type=int,
        default=128,
        help="maximum samples per trajectory (replay scenarios run several trajectories)",
    )
    parser.add_argument(
        "--max-calls",
        type=int,
        default=64,
        help="maximum generate calls per trajectory",
    )
    parser.add_argument(
        "--batch-sizes",
        default="1,7,3,16",
        help="comma-separated positive generation limits",
    )
    parser.add_argument(
        "--timeout", type=float, default=60, help="seconds per RPC, including startup"
    )
    parser.add_argument(
        "--time-limit", type=float, default=300, help="overall time budget in seconds"
    )
    parser.add_argument(
        "--compare-replay",
        action="store_true",
        help="also compare restored numerical continuations (off by default)",
    )
    parser.add_argument(
        "--rtol",
        type=float,
        default=0,
        help="explicit relative tolerance for restored floating-point samples",
    )
    parser.add_argument(
        "--atol",
        type=float,
        default=0,
        help="explicit absolute tolerance for restored floating-point samples",
    )
    parser.add_argument(
        "--feedback", choices=("positive", "zero", "signed"), default="positive"
    )
    parser.add_argument(
        "--require-stratified",
        action="store_true",
        help="require complete prefix masses in the supplied stratum domain",
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        help="include worker callback traceback details",
    )
    options = parser.parse_args(argv)
    if (options.entry is None) == (options.command is None):
        parser.error("supply either an entry point or --command")
    # Retain class-mode compatibility. --command also accepts executables
    # whose literal filenames contain a colon, without any guessing.
    if options.entry is not None and ":" not in options.entry:
        if not options.entry.strip() or "\x00" in options.entry:
            parser.error("entry point must not be empty or contain NUL")
        options.command = [options.entry]
    if options.cwd is not None:
        options.cwd = str(Path(options.cwd).resolve())
        if not Path(options.cwd).is_dir():
            parser.error("--cwd must be an existing directory")
    try:
        from gammaboard_process import Domain

        options.batch_sizes = [int(value) for value in options.batch_sizes.split(",")]
        if (
            not options.batch_sizes
            or min(options.batch_sizes) <= 0
            or min(options.max_samples, options.max_calls) <= 0
        ):
            raise ValueError(
                "sample/call budgets and generation limits must be positive"
            )
        if any(
            not math.isfinite(v) or v <= 0
            for v in (options.timeout, options.time_limit)
        ):
            raise ValueError("timeouts must be finite and positive")
        if any(not math.isfinite(v) or v < 0 for v in (options.rtol, options.atol)):
            raise ValueError("replay tolerances must be finite and nonnegative")
        for args in (options.init_args, options.stage_init_args or {}):
            if {"domain", "evaluator_metadata"}.intersection(args):
                raise ValueError(
                    "domain/evaluator_metadata are reserved; use their dedicated options"
                )
        options.domain = Domain.from_dict(
            options.domain
            or {
                "rectangular": {
                    "discrete_cardinalities": [],
                    "continuous_dims": 2,
                    "strata_dims": 0,
                }
            }
        )
        if options.require_stratified and bounded_prefixes(options.domain) == [()]:
            raise ValueError("--require-stratified needs --domain with stratum axes")
    except (ValueError, TypeError, KeyError, ImportError, Unexercised) as exc:
        parser.error(str(exc))
    options.deadline = time.monotonic() + options.time_limit
    return options


def main(argv=None):
    options = parse_args(argv)
    report = Report()
    print(NOTICE)
    print(
        "Entry point:",
        json.dumps(options.command) if options.command is not None else options.entry,
    )
    print("Worker directory:", options.cwd or os.getcwd())
    if options.command is not None:
        print(
            "Executable mode: optional features are checked through the public protocol; Python overrides cannot be inspected."
        )
    print("Domain:", json.dumps(options.domain.to_dict(), sort_keys=True))
    print("Init args:", json.dumps(options.init_args, sort_keys=True))
    print(
        f"Numerical replay: {'enabled' if options.compare_replay else 'disabled'} "
        f"(rtol={options.rtol:g}, atol={options.atol:g}); synthetic feedback={options.feedback}",
        flush=True,
    )
    interrupted = False
    try:
        Suite(options, report).run()
    except KeyboardInterrupt:
        interrupted = True
        report.add(
            "Interrupted", "required", "INCONCLUSIVE", "sampler processes stopped"
        )
    except Exception as exc:  # noqa: BLE001 - preserve a summary and cleanup notice on runner failures
        report.add("Test runner", "required", "FAIL", f"{type(exc).__name__}: {exc}")
    code = report.finish()
    return 130 if interrupted else code


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--_worker":
        worker_main(sys.argv[2])
    else:
        raise SystemExit(main())
