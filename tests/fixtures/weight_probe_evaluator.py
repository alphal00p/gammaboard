"""Independent evaluator wire peer for the negotiated `input_weights` capability.

Modes:
- `input_weights` advertises the capability, requires `input_weights=true` and one
  binary64 weight per sample after the coordinates on every request, and returns
  each received weight unchanged as the `weight` component beside the unweighted
  coordinate `value`.
- `legacy` does not advertise it and requires the coordinate-only value layout.
- `malformed` advertises a non-boolean capability, which hosts must reject.

The domain has one continuous coordinate and no discrete axes. Any other request
layout is an explicit error response, so tests observe exactly what was sent. The
`input_weights` mode also satisfies `process_api/check_evaluator.py`.
"""

import json
import math
import struct
import sys

MODE = sys.argv[1]
DOMAIN = {"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}
COMPONENTS = ["value", "weight"] if MODE == "input_weights" else ["value"]


def read_frame():
    lengths = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            if lengths:
                raise EOFError("truncated frame header")
            return None, b""
        line = line.decode("ascii").strip()
        if not line:
            break
        name, _, value = line.partition(":")
        lengths[name.strip().lower()] = int(value)
    request = json.loads(sys.stdin.buffer.read(lengths["content-length"]))
    binary = sys.stdin.buffer.read(lengths.get("binary-length", 0))
    if len(binary) != lengths.get("binary-length", 0):
        raise EOFError("truncated binary block")
    return request, binary


def send(payload, binary=b""):
    body = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n"
    if binary:
        header += f"Binary-Length: {len(binary)}\r\n"
    sys.stdout.buffer.write(f"{header}\r\n".encode("ascii"))
    sys.stdout.buffer.write(body)
    sys.stdout.buffer.write(binary)
    sys.stdout.buffer.flush()


def initialize(params):
    if (
        params.get("protocol") != "gammaboard-jsonrpc-v10"
        or params.get("role") != "evaluator"
    ):
        raise ValueError("unexpected initialization")
    result = {
        "ok": True,
        "evaluation_protocol": "gammaboard-evaluation-v4",
        "descriptor": {"domain": DOMAIN, "components": COMPONENTS},
        "metadata": {},
    }
    if MODE == "input_weights":
        result["input_weights"] = True
    elif MODE == "malformed":
        result["input_weights"] = "true"
    return result


def evaluate(params, binary):
    count = params["nr_samples"]
    outputs = params["outputs"]
    flags = sorted(name for name in params if name.endswith("_weights"))
    expected = ["input_weights"] if MODE == "input_weights" else []
    if flags != expected or any(params[name] is not True for name in flags):
        raise ValueError(f"unexpected weight flags {flags}")
    if any(outputs.get(channel) for channel in ("observables", "details", "diagnostics")):
        raise ValueError("unsupported output selection")
    # Optional offsets must describe the fixed layout: no discrete, one continuous.
    for name, width in (("xs_discrete_offsets", 0), ("xs_continuous_offsets", 1)):
        if name in params and params[name] != [width * i for i in range(count + 1)]:
            raise ValueError(f"{name} do not match the fixed-width layout")
    blocks = 1 + len(flags)
    if len(binary) != 8 * blocks * count:
        raise ValueError(f"{len(binary)} binary bytes for {count} samples")
    numbers = struct.unpack(f"<{blocks * count}d", binary)
    xs, weights = numbers[:count], numbers[count:]
    if not all(math.isfinite(number) for number in numbers):
        raise ValueError("non-finite coordinate or weight")
    # One row of the requested values per sample, in order; the result is `{}`.
    rows = []
    for i in range(count):
        row = {"value": xs[i], "weight": weights[i] if weights else None}
        rows.extend(row[name] for name in outputs["components"])
    return {}, struct.pack(f"<{len(rows)}d", *rows)


while True:
    request, binary = read_frame()
    if request is None:
        break
    try:
        method = request["method"]
        params = request.get("params") or {}
        result_binary = b""
        if method == "initialize":
            result = initialize(params)
        elif method == "evaluate":
            result, result_binary = evaluate(params, binary)
        elif method == "diagnostics":
            result = {"diagnostics": {}}
        else:
            raise ValueError(f"unknown method: {method}")
        send({"jsonrpc": "2.0", "id": request["id"], "result": result}, result_binary)
    except Exception as error:  # Report every invalid request to the host.
        send(
            {
                "jsonrpc": "2.0",
                "id": request.get("id"),
                "error": {
                    "code": -32000,
                    "message": f"{type(error).__name__}: {error}",
                },
            }
        )
