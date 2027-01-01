"""Standard-library evaluator of three-momenta, for the `symmetry_quotient` tests.

Branch 0 of the discrete axis takes one momentum and branch 1 two momenta. The
component `value` is a Gaussian of all momenta, `coupled` multiplies it by
`(1 + k1.k2)^2`. With `{"broken": true}` the latter depends on a direction.

With `{"channels": true}` it also offers every optional channel, with observable
snapshots that contain no histogram. `diagnostics` returns the log of all requests: for
each one the weights it carried, as the integers of their bits, or null without weights.
"""

import json
import math
import struct
import sys

LOOPS = [1, 2]
DOMAIN = {
    "discrete": {
        "axis_label": "loops",
        "branches": [
            {
                "index": index,
                "domain": {
                    "rectangular": {
                        "discrete_cardinalities": [],
                        "continuous_dims": 3 * loops,
                    }
                },
            }
            for index, loops in enumerate(LOOPS)
        ],
    }
}


def read_frame():
    lengths = {}
    while line := sys.stdin.buffer.readline():
        line = line.decode("ascii").strip()
        if not line:
            request = json.loads(sys.stdin.buffer.read(lengths["content-length"]))
            return request, sys.stdin.buffer.read(lengths.get("binary-length", 0))
        name, _, value = line.partition(":")
        lengths[name.lower()] = int(value)
    return None, b""


def send(payload, binary=b""):
    body = json.dumps(payload).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\nBinary-Length: {len(binary)}\r\n\r\n"
    sys.stdout.buffer.write(header.encode("ascii") + body + binary)
    sys.stdout.buffer.flush()


# The bundle of a draw that fills nothing, as JSON behind its tag and length.
SNAPSHOT = json.dumps({"definition": None, "histograms": {}}).encode("utf-8")
OBSERVABLES = struct.pack("<BI", 0, len(SNAPSHOT)) + SNAPSHOT
# One evaluation in double precision, without timings.
DIAGNOSTICS = struct.pack("<9q5dBB", 1, 1, 0, 0, 0, 0, 0, 0, 0, *[0.0] * 5, 0, 0)


def received_weights(params, binary):
    """The bits of the weights behind the coordinates, or None if there are none."""
    count = params["nr_samples"]
    start = 8 * (count + params["xs_continuous_offsets"][-1])
    weighted = params.get("observable_weights", False)
    if len(binary) != start + 8 * count * weighted:
        raise ValueError(f"unexpected size {len(binary)} of the binary block")
    return struct.unpack_from(f"<{count}q", binary, start) if weighted else None


def evaluate(params, binary, broken):
    count = params["nr_samples"]
    branches = struct.unpack_from(f"<{count}q", binary)
    offsets = params["xs_continuous_offsets"]
    coordinates = struct.unpack_from(f"<{offsets[-1]}d", binary, 8 * count)
    outputs = params["outputs"]
    rows = []
    for branch, start, end in zip(branches, offsets, offsets[1:]):
        momenta = coordinates[start:end]
        if len(momenta) != 3 * LOOPS[branch]:
            raise ValueError(f"branch {branch} got {len(momenta)} coordinates")
        value = math.exp(-sum(x * x for x in momenta))
        coupling = sum(a * b for a, b in zip(momenta, momenta[3:]))
        coupled = value * (1.0 + coupling) ** 2
        if broken:
            coupled *= 1.0 + 0.1 * momenta[2]
        row = {"value": value, "coupled": coupled}
        components = [row[name] for name in outputs["components"]]
        rows.append(struct.pack(f"<{len(components)}d", *components))
        if outputs["observables"]:
            rows.append(OBSERVABLES)
        if outputs["details"]:
            rows.append(struct.pack("<2dB", value, 0.0, 0))
        if outputs["diagnostics"]:
            rows.append(DIAGNOSTICS)
    return b"".join(rows)


def main():
    broken = False
    log = []
    while True:
        request, binary = read_frame()
        if request is None:
            return
        params = request.get("params") or {}
        output = b""
        if request["method"] == "initialize":
            args = params.get("args") or {}
            broken = bool(args.get("broken"))
            descriptor = {"domain": DOMAIN, "components": ["value", "coupled"]}
            if args.get("channels"):
                descriptor |= {"observables": True, "details": True, "diagnostics": True}
            result = {
                "ok": True,
                "evaluation_protocol": "gammaboard-evaluation-v4",
                "descriptor": descriptor,
                "metadata": {"space": "momenta"},
            }
        elif request["method"] == "evaluate":
            log.append(received_weights(params, binary))
            result, output = {}, evaluate(params, binary, broken)
        else:
            result = {"diagnostics": {"weights": log}}
        send({"jsonrpc": "2.0", "id": request["id"], "result": result}, output)


if __name__ == "__main__":
    main()
