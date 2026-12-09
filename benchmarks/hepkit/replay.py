"""Fixed conditional-domain stream, optional feedback barriers, no adaptation."""
import hashlib
import json
from pathlib import Path
from collections import deque
from gammaboard_process import GenerationStatus, SampleBatch, Sampler, run_sampler


class Replay(Sampler):
    def __init__(self, *, domain, path, samples, window=0, strata=False, evaluator_metadata=None):
        raw = Path(path).read_bytes()
        self.sha256 = hashlib.sha256(raw).hexdigest()
        data = json.loads(raw)
        self.points = data["samples"]
        self.strata = strata
        self.samples, self.window = samples, window
        if not self.points or samples < 1 or window < 0:
            raise ValueError("invalid fixture or budget")
        for i, p in enumerate(self.points):
            domain.validate_point(([i % 4] if strata else []) + p["discrete"], p["continuous"])
        self.position = self.returned = self.calls = self.feedback_calls = 0
        self.pending = deque()

    def generate(self, max_samples):
        if self.position == self.samples:
            return GenerationStatus.WAITING if self.pending else GenerationStatus.FINISHED
        remaining = None
        if self.window:
            if self.position and self.position % self.window == 0 and self.pending:
                return GenerationStatus.WAITING
            remaining = min(self.window - self.position % self.window, self.samples - self.position)
        count = min(max_samples, self.samples - self.position, remaining or max_samples)
        indices = range(self.position, self.position + count)
        points = [self.points[i % len(self.points)] for i in indices]
        ds = [([i % 4] if self.strata else []) + p["discrete"] for i, p in zip(indices, points)]
        self.position += count
        self.calls += 1
        if self.window:
            self.pending.append(count)
        return SampleBatch(ds, [p["continuous"] for p in points],
                           [p["sampler_weight"] * (4 if self.strata else 1) for p in points],
                           training_remaining=remaining)

    def feedback(self, feedback):
        if not self.pending or len(feedback.values) != self.pending.popleft():
            raise ValueError("feedback differs from the original draw")
        self.returned += len(feedback.values)
        self.feedback_calls += 1

    def discrete_mass(self, subspaces):
        return [0.25 if self.strata and set(s) == {0} and 0 <= s[0] < 4 else
                (1.0 if not s else None) for s in subspaces]

    def snapshot(self):
        return dict(sha256=self.sha256, position=self.position, returned=self.returned,
                    calls=self.calls, feedback_calls=self.feedback_calls, pending=list(self.pending))

    def diagnostics(self):
        return self.snapshot()

    @classmethod
    def from_snapshot(cls, *, snapshot, domain, init_args, evaluator_metadata=None):
        result = cls(domain=domain, evaluator_metadata=evaluator_metadata, **init_args)
        if snapshot["sha256"] != result.sha256:
            raise ValueError("input stream changed")
        for key in ["position", "returned", "calls", "feedback_calls"]:
            setattr(result, key, snapshot[key])
        result.pending = deque(snapshot["pending"])
        return result

    @classmethod
    def from_stage(cls, *, source_state, source_args, init_args, domain, evaluator_metadata=None):
        return cls(domain=domain, evaluator_metadata=evaluator_metadata, **(source_args | init_args))


if __name__ == "__main__":
    run_sampler(Replay)
