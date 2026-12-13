import struct

import numpy as np
import pytest
from gammaboard_process import (
    EvaluationBatch,
    Evaluator,
    EvaluatorDescriptor,
    RectangularDomain,
    runners,
)
from gammaboard_process.evaluation import (
    DIAGNOSTIC_COUNTS,
    DIAGNOSTIC_TIMES,
)
from gammaboard_process.protocol import PROTOCOL


class Selected(Evaluator):
    def __init__(self, *, domain):
        self.domain = domain or RectangularDomain((), 1)

    def descriptor(self):
        return EvaluatorDescriptor(
            self.domain,
            ["real", "imag"],
            details=True,
            diagnostics=True,
            scalar_projection="abs",
        )

    def evaluate(self, discrete, continuous, request):
        n = len(continuous)
        return EvaluationBatch(
            {"real": continuous[:, 0], "imag": -continuous[:, 0]},
            details=[
                {
                    "integrand_value_re": 2.0,
                    "integrand_value_im": -2.0,
                    "parameterization_jacobian": 3.0,
                }
            ]
            * n
            if request.details
            else None,
            diagnostics=[
                dict.fromkeys(DIAGNOSTIC_COUNTS, 0)
                | dict.fromkeys(DIAGNOSTIC_TIMES, 0.0)
                | {"count_total": 1}
            ]
            * n
            if request.diagnostics
            else None,
        )


def test_discovery_selection_and_optional_channels(monkeypatch):
    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    worker = runners._EvaluatorWorker(Selected)
    reply = worker.handle(
        "initialize", {"protocol": PROTOCOL, "role": "evaluator", "args": {}}
    )
    assert reply["descriptor"]["domain"] == RectangularDomain((), 1).to_dict()
    assert reply["evaluation_protocol"] == "gammaboard-evaluation-v4"
    payload = np.asarray([6.0], dtype="<f8").tobytes()
    request = {
        "nr_samples": 1,
        "outputs": {
            "components": ["imag", "real"],
            "details": True,
            "diagnostics": True,
        },
    }
    reply = worker.handle("evaluate", request, payload)
    assert "encoding" not in reply and "samples" not in reply
    binary = reply["__binary__"]
    assert struct.unpack_from("<4dBd", binary) == (-6.0, 6.0, 2.0, -2.0, 1, 3.0)
    assert struct.unpack_from("<q", binary, 41) == (1,)
    assert binary[-2:] == b"\0\0"  # unavailable optional timings, not known zero
    values = worker.handle(
        "evaluate", {"nr_samples": 1, "outputs": {"components": ["real"]}}, payload
    )
    assert values == {"__binary__": payload}
    with pytest.raises(ValueError, match="unsupported"):
        worker.handle(
            "evaluate",
            {"nr_samples": 1, "outputs": {"components": ["real"], "observables": True}},
            payload,
        )


def test_sparse_observable_requests_forward_outer_weights_once(monkeypatch):
    from gammaboard_process import ObservableContribution

    class Sparse(Evaluator):
        def __init__(self, *, domain):
            self.domain = domain or RectangularDomain((), 1)

        def descriptor(self):
            return EvaluatorDescriptor(self.domain, ["real", "imag"], observables=True)

        def evaluate(self, discrete, continuous, request):
            np.testing.assert_array_equal(request.weights, [-2.0, 0.0, 3.0])
            # The SDK forwards opaque upstream bytes; scientific validation is on the host.
            samples = [ObservableContribution({"version": 1}, b"sample" + bytes([i])) for i in range(3)]
            request.weights[0] = 99.0  # callback-owned storage, independent of the request bytes
            return EvaluationBatch(np.column_stack((continuous[:, 0], np.zeros(3))), observable_samples=samples)

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    worker = runners._EvaluatorWorker(Sparse)
    worker.handle("initialize", {"protocol": PROTOCOL, "role": "evaluator", "args": {}})
    payload = np.array([0.1, 0.2, 0.3, -2.0, 0.0, 3.0], dtype="<f8").tobytes()
    params = {"nr_samples": 3, "observable_weights": True,
              "outputs": {"components": ["real", "imag"], "observables": True}}
    for _ in range(2):
        reply = worker.handle("evaluate", params, payload)
        assert struct.unpack_from("<ddBI", reply["__binary__"]) == (0.1, 0.0, 1, 7)
        assert reply["__binary__"][21:28] == b"sample\0"
    bad = np.array([0.1, 0.2, 0.3, -2.0, np.nan, 3.0], dtype="<f8").tobytes()
    with pytest.raises(ValueError, match="non-finite observable weight"):
        worker.handle("evaluate", params, bad)
