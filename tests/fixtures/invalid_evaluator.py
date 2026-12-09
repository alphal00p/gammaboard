"""Finite values whose second moment overflows; exercises Rust-side validation."""
from pathlib import Path
import sys

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "process_api/python/src"))
from gammaboard_process import Evaluator, EvaluatorDescriptor, EvaluationBatch, run_evaluator


class OverflowEvaluator(Evaluator):
    def __init__(self, *, domain, **kwargs):
        self.domain = domain

    def descriptor(self):
        return EvaluatorDescriptor(self.domain, ["value"])

    def evaluate(self, xs_discrete, xs_continuous, request):
        return EvaluationBatch(np.full(len(xs_continuous), 1e200))


if __name__ == "__main__":
    run_evaluator(OverflowEvaluator)
