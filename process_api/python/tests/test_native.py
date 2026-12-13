"""The compiled module: codecs, validation and framing as Python sees them."""

import io
import json
import struct

import numpy as np
import pytest

from gammaboard_process import _native as backend

COUNTS = ("count_total", "count_double_precision", "count_quad_precision", "count_arb_precision",
          "count_nan", "count_nan_or_unstable", "count_loop_momenta_escalated",
          "total_generated_events", "total_accepted_events")
TIMES = ("total_eval_time_ms", "total_integrand_eval_time_ms", "total_evaluator_eval_time_ms",
         "total_parameterization_time_ms", "total_event_processing_time_ms")

RAGGED = {"discrete": {"axis_label": None, "axis_role": "integrand", "branches": [
    {"index": 0, "domain": {"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}},
    {"index": 1, "domain": {"rectangular": {"discrete_cardinalities": [2], "continuous_dims": 2}}},
]}}
RECTANGULAR = {"rectangular": {"discrete_cardinalities": [3], "continuous_dims": 2}}
DESCRIPTOR = {"domain": RECTANGULAR, "components": ["real", "imag"], "observables": True,
              "details": True, "diagnostics": True}
REQUEST = {"components": ["imag", "real"], "observables": True, "details": True, "diagnostics": True}


def test_protocol_constants_come_from_the_rust_sdk():
    assert backend.PROTOCOL == "gammaboard-jsonrpc-v10"
    assert backend.EVALUATION_PROTOCOL == "gammaboard-evaluation-v4"
    assert backend.JSON_RPC_VERSION == "2.0"
    assert type(backend.ERROR_CODE) is int


def arrays(discrete, continuous, weights=None):
    return (np.array(discrete, dtype=np.int64), np.array(continuous, dtype=np.float64),
            None if weights is None else np.array(weights, dtype=np.float64))


def test_valid_batches_are_accepted():
    backend.BatchCodec(json.dumps(RECTANGULAR)).validate(
        2, *arrays([0, 2], [0.1, 0.2, 0.3, 0.4], [1.0, 2.0]), None, None, "sampling")
    backend.BatchCodec(json.dumps(RECTANGULAR)).validate(
        2, *arrays([0, 2], [0.1, 0.2, 0.3, 0.4]), [0, 1, 2], [0, 2, 4], "unit")
    backend.BatchCodec(json.dumps(RAGGED)).validate(
        2, *arrays([0, 1, 1], [0.5, 0.1, 0.2], [0.0, -1.0]), [0, 1, 3], [0, 1, 3], "observable")
    backend.BatchCodec(json.dumps(RECTANGULAR)).validate(0, *arrays([], [], []), None, None, "sampling")


INVALID = {
    "cardinality": (RECTANGULAR, 1, ([3], [0.1, 0.2], [1.0]), None, None, "sampling"),
    "negative branch": (RECTANGULAR, 1, ([-1], [0.1, 0.2], [1.0]), None, None, "sampling"),
    "non-finite coordinate": (RECTANGULAR, 1, ([0], [0.1, float("nan")], [1.0]), None, None, "sampling"),
    "zero sampling weight": (RECTANGULAR, 1, ([0], [0.1, 0.2], [0.0]), None, None, "sampling"),
    "non-finite weight": (RECTANGULAR, 1, ([0], [0.1, 0.2], [float("inf")]), None, None, "observable"),
    "missing weights": (RECTANGULAR, 1, ([0], [0.1, 0.2], None), None, None, "sampling"),
    "unexpected weights": (RECTANGULAR, 1, ([0], [0.1, 0.2], [1.0]), None, None, "unit"),
    "short coordinates": (RECTANGULAR, 2, ([0, 1], [0.1, 0.2], [1.0, 1.0]), None, None, "sampling"),
    "weight count": (RECTANGULAR, 1, ([0], [0.1, 0.2], [1.0, 1.0]), None, None, "sampling"),
    "wrong fixed offsets": (RECTANGULAR, 1, ([0], [0.1, 0.2], [1.0]), None, [0, 1], "sampling"),
    "ragged without offsets": (RAGGED, 1, ([0], [0.5], [1.0]), None, None, "sampling"),
    "decreasing offsets": (RAGGED, 2, ([0, 0], [0.5, 0.5], [1.0, 1.0]), [0, 1, 2], [0, 2, 1], "sampling"),
    "offsets not from zero": (RAGGED, 1, ([0], [0.5], [1.0]), [1, 1], [0, 1], "sampling"),
    "unknown branch": (RAGGED, 1, ([7], [0.5], [1.0]), [0, 1], [0, 1], "sampling"),
    "branch width": (RAGGED, 1, ([0], [0.5, 0.6], [1.0]), [0, 1], [0, 2], "sampling"),
    "incomplete path": (RAGGED, 1, ([1], [0.5, 0.6], [1.0]), [0, 1], [0, 2], "sampling"),
    "unknown mode": (RECTANGULAR, 1, ([0], [0.1, 0.2], [1.0]), None, None, "other"),
}


@pytest.mark.parametrize("case", INVALID)
def test_invalid_batches_are_rejected(case):
    domain, n, parts, discrete_offsets, continuous_offsets, mode = INVALID[case]
    with pytest.raises(ValueError):
        backend.BatchCodec(json.dumps(domain)).validate(
            n, *arrays(*parts), discrete_offsets, continuous_offsets, mode)


def test_descriptor_and_request_validation():
    backend.validate_descriptor(json.dumps(DESCRIPTOR))
    backend.validate_descriptor(json.dumps(DESCRIPTOR | {"scalar_projection": "abs_sq"}))
    backend.validate_descriptor(json.dumps(DESCRIPTOR | {"scalar_projection": {"component": "imag"}}))
    backend.validate_request(json.dumps(REQUEST), json.dumps(DESCRIPTOR))
    for descriptor in (
        DESCRIPTOR | {"components": []},
        DESCRIPTOR | {"components": ["real", "real"]},
        DESCRIPTOR | {"components": ["real", " "]},
        DESCRIPTOR | {"components": ["value"], "scalar_projection": "real"},
        DESCRIPTOR | {"scalar_projection": {"component": "other"}},
        DESCRIPTOR | {"scalar_projection": "phase"},
    ):
        with pytest.raises(ValueError):
            backend.validate_descriptor(json.dumps(descriptor))
    for request in (
        REQUEST | {"components": []},
        REQUEST | {"components": ["real", "real"]},
        REQUEST | {"components": ["other"]},
        REQUEST | {"observables": 1},
    ):
        with pytest.raises(ValueError):
            backend.validate_request(json.dumps(request), json.dumps(DESCRIPTOR))
    with pytest.raises(ValueError, match="unsupported evaluation channel: details"):
        backend.validate_request(json.dumps(REQUEST), json.dumps(DESCRIPTOR | {"details": False}))


def diagnostics(**changes):
    row = dict.fromkeys(COUNTS, 0) | dict.fromkeys(TIMES, 0.5) | {"count_total": 1}
    return row | changes


def encode(request=REQUEST, encoder=None, **channels):
    values = np.array([[1.0, 2.0], [3.0, 4.0]])
    channels = {name: value if isinstance(value, (str, list)) and name == "samples" else value
                for name, value in channels.items()}
    return (encoder or backend.EvaluationEncoder()).encode(json.dumps(request), 2, values, **channels)


def full_channels():
    return dict(
        snapshots=json.dumps([{"histograms": {}, "x": 1.5}, {"histograms": {}, "x": 1e-300}]),
        details=json.dumps([
            {"integrand_value_re": 1.0, "integrand_value_im": -2.0, "parameterization_jacobian": 0.25},
            {"integrand_value_re": 3, "integrand_value_im": 4.5},
        ]),
        diagnostics=json.dumps([
            diagnostics(total_canonical_sampling_preparation_time_ms=1.25),
            diagnostics(count_nan=2, total_accepted_events=7),
        ]),
    )


def test_encoded_rows_decode_to_the_same_channels():
    binary, send = encode(**full_channels())
    assert send is False
    decoded = backend.decode_rows(json.dumps(REQUEST), 2, binary)
    assert decoded[0][0] == [1.0, 2.0]
    assert decoded[0][2]["parameterization_jacobian"] == 0.25
    assert decoded[0][3]["total_canonical_sampling_preparation_time_ms"] == 1.25
    values, observable, details, diagnostic = decoded[1]
    assert values == [3.0, 4.0]
    assert observable[0] == 0 and json.loads(observable[1]) == {"histograms": {}, "x": 1e-300}
    assert details == {"integrand_value_re": 3.0, "integrand_value_im": 4.5,
                       "parameterization_jacobian": None}
    assert diagnostic["count_nan"] == 2 and type(diagnostic["count_nan"]) is int
    assert diagnostic["total_eval_time_ms"] == 0.5
    assert diagnostic["total_canonical_physical_preparation_time_ms"] is None
    for size in (len(binary) - 1, len(binary) + 1):
        with pytest.raises(ValueError):
            backend.decode_rows(json.dumps(REQUEST), 2, binary[:size].ljust(size, b"\0"))


def test_sparse_definition_is_announced_once_and_must_not_change():
    request = {"components": ["imag", "real"], "observables": True}
    encoder = backend.EvaluationEncoder()
    sparse = dict(definition=json.dumps({"name": "energy"}), samples=[b"ab", b""])
    binary, send = encode(request, encoder, **sparse)
    assert send is True
    assert encode(request, encoder, **sparse) == (binary, False)
    rows = backend.decode_rows(json.dumps(request), 2, binary)
    assert [row[1] for row in rows] == [(1, b"ab"), (1, b"")]
    with pytest.raises(ValueError, match="definition changed"):
        encode(request, encoder, definition=json.dumps({"name": "other"}), samples=[b"", b""])


@pytest.mark.parametrize("change", [
    {"snapshots": None},
    {"details": json.dumps([{"integrand_value_re": 1.0, "integrand_value_im": 2.0}])},
    {"diagnostics": json.dumps([diagnostics(count_total=2), diagnostics()])},
    {"diagnostics": json.dumps([diagnostics(count_nan=-1), diagnostics()])},
    {"diagnostics": json.dumps([diagnostics(total_eval_time_ms=-1.0), diagnostics()])},
    {"definition": json.dumps({}), "samples": [b"", b""]},
])
def test_invalid_evaluation_output_is_rejected(change):
    channels = full_channels() | change
    with pytest.raises(ValueError):
        encode(**{name: value for name, value in channels.items() if value is not None})


def test_values_only_response_is_the_raw_matrix():
    binary, send = encode({"components": ["imag", "real"]})
    assert (binary, send) == (struct.pack("<4d", 1.0, 2.0, 3.0, 4.0), False)
    with pytest.raises(ValueError):
        backend.EvaluationEncoder().encode(
            json.dumps({"components": ["real"]}), 1, np.array([float("nan")]))


def frame(body, binary=b"", extra=b""):
    header = b"Content-Length: %d\r\n" % len(body)
    if binary:
        header += b"binary-length: %d\r\n" % len(binary)
    return header + extra + b"\r\n" + body + binary


def test_frames_are_read_back_to_back_until_end_of_input():
    stream = io.BytesIO(
        b"stray text\n\r\n" + frame(b'{"a":1}', b"\x00\x01\x02", b"X-Other: 1\r\n") + frame(b"{}")
        + frame(b"x" * 200_000, b"y" * 300_000)
    )
    reader = backend.FrameReader(stream)
    assert reader.read_frame() == (b'{"a":1}', b"\x00\x01\x02")
    assert reader.read_frame() == (b"{}", b"")
    assert reader.read_frame() == (b"x" * 200_000, b"y" * 300_000)
    assert reader.read_frame() is None


@pytest.mark.parametrize("data,error", [
    (b"Content-Length: 10\r\n\r\nshort", EOFError),
    (b"Content-Length: 2\r\n", EOFError),
    (b"\r\n", EOFError),
    (b"Content-Length: nope\r\n\r\n", ValueError),
    (b"Content-Length: -1\r\n\r\n", ValueError),
    (b"Content-Length: %d\r\n\r\n" % (16 * 1024 * 1024 + 1), ValueError),
    (b"Content-Length: 2\r\nBinary-Length: %d\r\n\r\n{}" % (256 * 1024 * 1024 + 1), ValueError),
    (b"x" * 9000 + b"\r\n", ValueError),
])
def test_malformed_frames_are_rejected(data, error):
    with pytest.raises(error):
        backend.FrameReader(io.BytesIO(data)).read_frame()


def test_exceptions_raised_by_the_stream_propagate():
    class Interrupted(io.BytesIO):
        def read1(self, size=-1):
            raise KeyboardInterrupt

        read = readline = read1

    with pytest.raises(KeyboardInterrupt):
        backend.FrameReader(Interrupted()).read_frame()
