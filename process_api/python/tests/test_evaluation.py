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


def test_input_weights_opt_in_reaches_every_request_and_legacy_requests_are_unchanged(
    monkeypatch,
):
    from gammaboard_process import ObservableContribution

    seen = []

    class Weighted(Evaluator):
        input_weights = True

        def __init__(self, *, domain):
            self.domain = domain or RectangularDomain((), 1)

        def descriptor(self):
            return EvaluatorDescriptor(self.domain, ["real", "imag"], observables=True)

        def evaluate(self, discrete, continuous, request):
            seen.append(request.weights.copy())
            request.weights[:] = 99.0  # callback-owned, independent of later requests
            n = len(continuous)
            return EvaluationBatch(
                {"real": continuous[:, 0], "imag": -continuous[:, 0]},
                observable_samples=[ObservableContribution({"version": 1}, b"s")] * n
                if request.observables
                else None,
            )

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    worker = runners._EvaluatorWorker(Weighted)
    init = {"protocol": PROTOCOL, "role": "evaluator", "args": {}}
    assert worker.handle("initialize", init)["input_weights"] is True
    xs = [0.125, 0.25, 0.375, 0.5]
    weights = [0.1 + 0.2, -0.0, 5e-324, -1.25e-3]
    payload = np.array(xs + weights, dtype="<f8").tobytes()
    values = {
        "nr_samples": 4,
        "input_weights": True,
        "outputs": {"components": ["real", "imag"]},
    }
    observables = values | {"outputs": {"components": ["real"], "observables": True}}
    for params in (values, observables):
        for _ in range(2):  # repeated requests, values returned unweighted
            reply = worker.handle("evaluate", params, payload)
            if not params["outputs"].get("observables"):
                rows = struct.unpack("<8d", reply["__binary__"])
                assert list(rows[0::2]) == xs
            assert [w.hex() for w in seen.pop()] == [w.hex() for w in weights]
    empty = worker.handle("evaluate", values | {"nr_samples": 0}, b"")
    assert empty["__binary__"] == b"" and seen.pop().shape == (0,)
    coordinates = payload[:32]
    nan = np.array(xs[:3] + weights[:3] + [np.nan], dtype="<f8").tobytes()
    inf = np.array([0.5, np.inf], dtype="<f8").tobytes()
    unflagged = {k: v for k, v in values.items() if k != "input_weights"}
    for params, binary, message in [
        (unflagged, coordinates, "missing input weights"),
        (values | {"input_weights": False}, coordinates, "missing input weights"),
        (unflagged | {"observable_weights": True}, payload, "missing input weights"),
        (
            values | {"observable_weights": True},
            payload,
            "unexpected observable weights",
        ),
        (values | {"input_weights": 1}, payload, "unexpected input weights"),
        (values | {"input_weights": "true"}, payload, "unexpected input weights"),
        (values, coordinates, "invalid evaluator input length"),  # missing block
        (values, payload[:-8], "invalid evaluator input length"),
        (values, payload + b"\0" * 8, "invalid evaluator input length"),
        (values | {"nr_samples": 1}, b"", "truncated input weights"),
        (values, nan, "non-finite input weight"),
        (values | {"nr_samples": 1}, inf, "non-finite input weight"),
    ]:
        with pytest.raises(ValueError, match=message):
            worker.handle("evaluate", params, binary)
    assert not seen
    worker.handle("evaluate", values, payload)  # recovers after rejected requests
    assert [w.hex() for w in seen.pop()] == [w.hex() for w in weights]

    for capability in (1, "true", None):
        bad = type("Bad", (Weighted,), {"input_weights": capability})
        with pytest.raises(TypeError, match="input_weights must be a boolean"):
            runners._EvaluatorWorker(bad).handle("initialize", init)

    # Without the opt-in nothing is advertised and the legacy layout is required.
    legacy = runners._EvaluatorWorker(Selected)
    assert "input_weights" not in legacy.handle("initialize", init)
    plain = {"nr_samples": 1, "outputs": {"components": ["real"]}}
    assert legacy.handle("evaluate", plain, payload[:8])["__binary__"] == payload[:8]
    for params, binary in [
        (plain | {"input_weights": True}, payload[:8] + payload[32:40]),
        (plain | {"input_weights": True}, payload[:8]),
        (plain | {"nr_samples": 0, "input_weights": True}, b""),
        (plain | {"observable_weights": True}, payload[:8] + payload[32:40]),
    ]:
        with pytest.raises(ValueError, match="unexpected (input|observable) weights"):
            legacy.handle("evaluate", params, binary)
