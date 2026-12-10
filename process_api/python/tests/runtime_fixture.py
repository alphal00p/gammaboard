"""Shared correctness/overhead fixture, served by the production Python SDK."""

import atexit
from functools import wraps
import json
import os
from pathlib import Path
import sys
import time

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from gammaboard_process import SampleBatch, EvaluationBatch, EvaluatorDescriptor, run_evaluator, run_sampler


def timed(method):
    @wraps(method)
    def call(self, *args):
        start = time.perf_counter()
        result = method(self, *args)
        elapsed = time.perf_counter() - start
        self.timings.setdefault(method.__name__, []).append(elapsed)
        return result

    return call


class Fixture:
    def __init__(
        self,
        *,
        domain,
        work=0,
        stats_path=None,
        evaluator_metadata=None,
        feedback=True,
        benchmark=False,
        checkpoint_log_path=None,
    ):
        self.domain = domain
        discrete_cardinalities, continuous_dims = domain.require_rectangular_shape()
        self.dims = continuous_dims
        self.cards = discrete_cardinalities
        self.evaluator_metadata = evaluator_metadata
        self.work = work
        self.feedback_enabled = feedback
        self.benchmark = benchmark
        self.rng = np.random.default_rng(1234)
        self.timings = {}
        self.count = 0
        self.total = 0.0
        self.checkpoint_log_path = checkpoint_log_path
        if stats_path:
            atexit.register(
                lambda: Path(stats_path).write_text(
                    json.dumps(
                        dict(
                            timings=self.timings,
                            cpus=sorted(os.sched_getaffinity(0)),
                            numpy_version=np.__version__,
                        )
                    )
                )
            )

    def transform(self, values):
        values = np.array(values, dtype=np.float64, copy=True)
        for _ in range(self.work):
            np.sin(values, out=values)
        return values

    def descriptor(self):
        return EvaluatorDescriptor(self.domain, ["value"])

    @timed
    def evaluate(self, xs_discrete, xs_continuous, request):
        values = self.transform(xs_continuous[:, 0])
        if self.cards:
            values += xs_discrete.sum(axis=1)
        return EvaluationBatch(values)

    @timed
    def generate(self, max_samples):
        nr_samples = max_samples
        values = self.transform(
            self.rng.random(nr_samples) if self.benchmark else np.full(nr_samples, 0.5)
        )
        discrete = np.empty((nr_samples, len(self.cards)), dtype=np.int64)
        for i, cardinality in enumerate(self.cards):
            discrete[:, i] = np.arange(nr_samples) % cardinality
        return SampleBatch(
            discrete,
            np.repeat(values[:, None], self.dims, axis=1),
            np.full(nr_samples, 2.0),
            training_remaining=(10**12 - self.count) if self.feedback_enabled else None,
        )

    @timed
    def feedback(self, feedback):
        values = feedback.values
        self.count += len(values)
        self.total += float(self.transform(values).sum())

    def metadata(self):
        return {"space": "coordinates", "dims": self.dims}

    def snapshot(self):
        return dict(
            count=self.count,
            total=self.total,
            rng=self.rng.bit_generator.state,
            evaluator_metadata=self.evaluator_metadata,
        )

    def checkpoint_committed(self, *, snapshot):
        if isinstance(snapshot, dict) and snapshot.get("reject_notification"):
            raise RuntimeError("notification rejected for test")
        if self.checkpoint_log_path:
            with open(self.checkpoint_log_path, "a") as output:
                output.write(json.dumps(snapshot) + "\n")

    @classmethod
    def from_snapshot(cls, *, snapshot, domain, init_args, evaluator_metadata=None):
        self.domain = domain
        discrete_cardinalities, continuous_dims = domain.require_rectangular_shape()
        instance = cls(
            domain=domain, evaluator_metadata=evaluator_metadata, **init_args
        )
        instance.count = snapshot["count"]
        instance.total = snapshot["total"]
        instance.rng.bit_generator.state = snapshot["rng"]
        return instance

    def diagnostics(self):
        return dict(count=self.count, total=self.total)

    def persisted_output(self):
        return dict(count=self.count, total=self.total)


if __name__ == "__main__":
    if sys.argv[1] == "unadvertised_sampler":
        from gammaboard_process.runners import _SamplerWorker

        class UnadvertisedWorker(_SamplerWorker):
            def handle(self, method, params, req_binary=b""):
                if method == "checkpoint_committed":
                    raise RuntimeError("worker received an unadvertised notification")
                response = super().handle(method, params, req_binary)
                if method == "initialize":
                    response.pop("checkpoint_committed")
                return response

        UnadvertisedWorker(Fixture).run()
    else:
        {"evaluator": run_evaluator, "sampler": run_sampler}[sys.argv[1]](Fixture)
