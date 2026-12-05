"""Replay a bounded fixed stream with feedback barriers and no adaptation."""

import hashlib
import json
from collections import deque

import numpy as np
from gammaboard_process import GenerationStatus, SampleBatch, Sampler, run_sampler


class FixedSampler(Sampler):
    def __init__(self, *, domain, path, samples, window=0, evaluator_metadata=None):
        with open(path, "rb") as source:
            raw = source.read()
        data = json.loads(raw)
        if data.get("stratification") is not None:
            raise ValueError("fixed fixture requires explicit pooled input")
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
        cards, dimensions = domain.require_rectangular_shape()
        if (
            not len(self.weights)
            or self.continuous.shape != (len(self.weights), dimensions)
            or self.discrete.shape != (len(self.weights), len(cards))
        ):
            raise ValueError("fixture/domain shape mismatch")
        if any(
            np.any((self.discrete[:, i] < 0) | (self.discrete[:, i] >= card))
            for i, card in enumerate(cards)
        ):
            raise ValueError("fixture/domain cardinality mismatch")
        if samples < 1 or window < 0:
            raise ValueError("positive budget and nonnegative window required")
        self.samples, self.window = samples, window
        self.position = self.returned = 0
        self.pending = deque()

    def generate(self, max_samples):
        if self.position == self.samples:
            return (
                GenerationStatus.WAITING if self.pending else GenerationStatus.FINISHED
            )
        remaining = None
        if self.window:
            if self.position and self.position % self.window == 0 and self.pending:
                return GenerationStatus.WAITING
            remaining = min(
                self.window - self.position % self.window, self.samples - self.position
            )
        count = min(max_samples, self.samples - self.position, remaining or max_samples)
        indices = np.arange(self.position, self.position + count) % len(self.weights)
        self.position += count
        if self.window:
            self.pending.append(count)
        return SampleBatch(
            self.discrete[indices],
            self.continuous[indices],
            self.weights[indices],
            training_remaining=remaining,
        )

    def feedback(self, feedback):
        if not self.pending or len(feedback.values) != self.pending.popleft():
            raise ValueError("feedback does not match the original draw")
        self.returned += len(feedback.values)

    def snapshot(self):
        return {
            "sha256": self.sha256,
            "position": self.position,
            "returned": self.returned,
            "pending": list(self.pending),
        }

    @classmethod
    def from_snapshot(cls, *, snapshot, domain, init_args, evaluator_metadata=None):
        result = cls(domain=domain, evaluator_metadata=evaluator_metadata, **init_args)
        if snapshot["sha256"] != result.sha256:
            raise ValueError("fixed input changed")
        result.position = snapshot["position"]
        result.returned = snapshot["returned"]
        result.pending = deque(snapshot["pending"])
        return result

    def diagnostics(self):
        return self.snapshot()


if __name__ == "__main__":
    run_sampler(FixedSampler)
