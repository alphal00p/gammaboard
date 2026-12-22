"""Stdlib process sampler of correlated packed draws for the `group_mean` E2E test.

Draw k packs two views of a two-coordinate child, [k, c + t, k, c - t], with
weight w. The child reads the second coordinate of each view, so the group mean
is the signed c while the views spread by t. All values are dyadic, so every
host sum is exact in any order. Each draw is its own training window, and its
feedback must be exactly w * c: one signed value per draw, weighted once.
"""

import json
import struct
import sys

VIEWS, WIDTH = 2, 2
state = {"produced": 0, "pending": []}


def draw(k):
    """Packed coordinates, weight and expected feedback of draw `k`."""
    c = (k % 9 - 3) / 8
    t = (k % 7 + 1) / 2
    w = 2.0 ** (k % 4 - 1)
    return [k, c + t, k, c - t], w, w * c


def initialize(params, _binary):
    domain = params["domain"]["rectangular"]
    metadata = params["evaluator_metadata"]
    assert params["protocol"] == "gammaboard-jsonrpc-v10"
    assert params["role"] == "sampler"
    assert domain["continuous_dims"] == VIEWS * WIDTH
    assert not domain.get("discrete_cardinalities")
    assert metadata["kind"] == "group_mean" and metadata["views"] == VIEWS
    initialization = params["initialization"]
    if initialization["kind"] == "restore":
        state.update(initialization["state"])
    else:
        assert initialization["kind"] == "fresh", initialization
    return {"ok": True}


def generate(params, _binary):
    size = params["max_samples"]
    start = state["produced"]
    draws = [draw(k) for k in range(start, start + size)]
    state["produced"] += size
    state["pending"].append([start, size])
    numbers = [x for point, _, _ in draws for x in point] + [w for _, w, _ in draws]
    batch = {"kind": "batch", "nr_samples": size, "training_remaining": size}
    return batch, struct.pack(f"<{len(numbers)}d", *numbers)


def feedback(params, binary):
    assert params["stratum_prefixes"] is None and state["pending"], "unsolicited"
    start, size = state["pending"][0]
    values = list(struct.unpack(f"<{len(binary) // 8}d", binary))
    expected = [draw(k)[2] for k in range(start, start + size)]
    assert params["nr_values"] == size and values == expected, (start, values)
    state["pending"].pop(0)
    return {"ok": True}


HANDLERS = {
    "initialize": initialize,
    "generate": generate,
    "feedback": feedback,
    "snapshot": lambda _params, _binary: {"snapshot": state},
    "pdf": lambda _params, _binary: {"values": None},
    "discrete_mass": lambda _params, _binary: {"values": None},
    "diagnostics": lambda _params, _binary: {"diagnostics": {}},
    "persisted_output": lambda _params, _binary: {"output": None},
}


def read_frame():
    lengths = {}
    while line := sys.stdin.buffer.readline().strip():
        name, _, value = line.decode("ascii").partition(":")
        lengths[name.strip().lower()] = int(value)
    if not lengths:
        return None, b""
    request = json.loads(sys.stdin.buffer.read(lengths["content-length"]))
    return request, sys.stdin.buffer.read(lengths.get("binary-length", 0))


def send(payload, binary=b""):
    body = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode()
    header = f"Content-Length: {len(body)}\r\nBinary-Length: {len(binary)}\r\n\r\n"
    sys.stdout.buffer.write(header.encode("ascii") + body + binary)
    sys.stdout.buffer.flush()


def serve():
    while (frame := read_frame())[0] is not None:
        request, binary = frame
        try:
            method = HANDLERS[request["method"]]
            result = method(request.get("params") or {}, binary)
            result, output = result if isinstance(result, tuple) else (result, b"")
            send({"jsonrpc": "2.0", "id": request["id"], "result": result}, output)
        except (AssertionError, KeyError, TypeError, ValueError, struct.error) as error:
            message = f"{type(error).__name__}: {error}"
            failure = {"code": -32000, "message": message}
            send({"jsonrpc": "2.0", "id": request.get("id"), "error": failure})


if __name__ == "__main__":
    serve()
