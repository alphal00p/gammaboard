"""Sample-keyed sleep fixture; the last coordinate stores seconds of work."""

import math
import os
import time

import numpy as np
from gammaboard_process import (
    EvaluationBatch,
    Evaluator,
    EvaluatorDescriptor,
    RectangularDomain,
    run_evaluator,
)


class FixedCostEvaluator(Evaluator):
    def __init__(self, *, domain=None, dimensions=6):
        self.domain = domain or RectangularDomain((), dimensions)
        self.factor = float(os.environ.get("GAMMABOARD_BENCH_COST_FACTOR", "1"))
        if not math.isfinite(self.factor) or not 0 < self.factor <= 100:
            raise ValueError("invalid benchmark worker speed factor")
        self.base_seconds = self.requested_seconds = self.actual_seconds = 0.0
        self.samples = 0

    def descriptor(self):
        return EvaluatorDescriptor(self.domain, ["value"])

    def evaluate(self, xs_discrete, xs_continuous, request):
        costs = xs_continuous[:, -1]
        if np.any(~np.isfinite(costs)) or np.any((costs < 0) | (costs > 0.01)):
            raise ValueError("sample cost must be in [0, 0.01] seconds")
        base = float(np.sum(costs))
        delay = base * self.factor
        started = time.perf_counter()
        if delay:
            time.sleep(delay)
        self.actual_seconds += time.perf_counter() - started
        self.base_seconds += base
        self.requested_seconds += delay
        self.samples += len(costs)
        return EvaluationBatch({"value": np.ones(len(costs))})

    def diagnostics(self):
        return {
            "samples": self.samples,
            "base_seconds": self.base_seconds,
            "requested_seconds": self.requested_seconds,
            "actual_seconds": self.actual_seconds,
            "worker_cost_factor": self.factor,
        }


if __name__ == "__main__":
    run_evaluator(FixedCostEvaluator)
