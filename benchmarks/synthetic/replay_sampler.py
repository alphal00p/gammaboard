"""Read-only fixed stream; feedback barriers preserve draws but never adapt weights."""

import hashlib
import json
from collections import deque

import numpy as np
from gammaboard_process import GenerationStatus, SampleBatch, Sampler, run_sampler


class ReplaySampler(Sampler):
    def __init__(self, *, domain, path, window=0, evaluator_metadata=None):
        with open(path, "rb") as stream:
            raw = stream.read()
        data = json.loads(raw)
        if data["stratification"] is not None:
            raise ValueError(
                "this fixture supports pooled streams; strata cannot be silently dropped"
            )
        self.sha256 = hashlib.sha256(raw).hexdigest()
        self.continuous = np.asarray(
            [p["continuous"] for p in data["samples"]], dtype=np.float64
        )
        self.discrete = np.asarray(
            [p["discrete"] for p in data["samples"]], dtype=np.int64
        )
        self.weights = np.asarray(
            [p["sampler_weight"] for p in data["samples"]], dtype=np.float64
        )
        cards, dims = domain.require_rectangular_shape()
        if self.continuous.shape != (
            len(self.weights),
            dims,
        ) or self.discrete.shape != (len(self.weights), len(cards)):
            raise ValueError("fixture/domain shape mismatch")
        self.window, self.position, self.returned = window, 0, 0
        self.pending = deque()

    def generate(self, max_samples):
        if self.position == len(self.weights):
            return (
                GenerationStatus.WAITING if self.pending else GenerationStatus.FINISHED
            )
        remaining = None
        if self.window:
            remaining = self.window - self.position % self.window
            if self.position and self.position % self.window == 0 and self.pending:
                return GenerationStatus.WAITING
        count = min(
            max_samples, len(self.weights) - self.position, remaining or max_samples
        )
        start = self.position
        self.position += count
        if self.window:
            self.pending.append(count)
        return SampleBatch(
            self.discrete[start : self.position],
            self.continuous[start : self.position],
            self.weights[start : self.position],
            training_remaining=remaining,
        )

    def feedback(self, feedback):
        if not self.pending or len(feedback.values) != self.pending.popleft():
            raise ValueError("feedback draw mismatch")
        self.returned += len(feedback.values)

    def snapshot(self):
        return {
            "position": self.position,
            "returned": self.returned,
            "pending": list(self.pending),
            "sha256": self.sha256,
        }

    @classmethod
    def from_snapshot(cls, *, snapshot, domain, init_args, evaluator_metadata=None):
        result = cls(domain=domain, evaluator_metadata=evaluator_metadata, **init_args)
        if snapshot["sha256"] != result.sha256:
            raise ValueError("replay input changed")
        result.position, result.returned = snapshot["position"], snapshot["returned"]
        result.pending = deque(snapshot["pending"])
        return result

    def diagnostics(self):
        return self.snapshot()


if __name__ == "__main__":
    run_sampler(ReplaySampler)
