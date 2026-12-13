from __future__ import annotations

import json
import os
import sys
import traceback
from typing import Any

from . import _native as backend

PROTOCOL = backend.PROTOCOL
JSON_RPC_VERSION = backend.JSON_RPC_VERSION


class ProtocolIo:
    def __init__(self) -> None:
        # The framed protocol owns the real stdout (fd 1); keep a private copy
        # and route user `print()` to the host log at INFO instead.
        self.stdout = os.fdopen(os.dup(1), "wb", buffering=0)
        # The backend parses frames and enforces the protocol's size limits.
        self.reader = backend.FrameReader(sys.stdin.buffer)
        from .log import install_print_redirect

        install_print_redirect("info")

    def send_frame(self, payload: dict[str, Any], binary: bytes = b"") -> None:
        body = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode(
            "utf-8"
        )
        header = f"Content-Length: {len(body)}\r\n"
        if binary:
            header += f"Binary-Length: {len(binary)}\r\n"
        header += "\r\n"
        self.stdout.write(header.encode("ascii"))
        self.stdout.write(body)
        if binary:
            self.stdout.write(binary)

    def read_frame(self) -> tuple[dict[str, Any], bytes] | None:
        frame = self.reader.read_frame()
        if frame is None:
            return None
        body, binary = frame
        return json.loads(body), binary

    def send_result(
        self, req_id: Any, result: dict[str, Any], binary: bytes = b""
    ) -> None:
        self.send_frame(
            {"jsonrpc": JSON_RPC_VERSION, "id": req_id, "result": result}, binary
        )

    def send_error(self, req_id: Any, exc: BaseException) -> None:
        self.send_frame(
            {
                "jsonrpc": JSON_RPC_VERSION,
                "id": req_id,
                "error": {
                    "code": backend.ERROR_CODE,
                    "message": f"{type(exc).__name__}: {exc}",
                    "data": {"traceback": traceback.format_exc(limit=8)},
                },
            }
        )


def instantiate_user_object(
    target: Any,
    *,
    domain,
    init_args: dict[str, Any],
    snapshot: Any = None,
    evaluator_metadata: Any = None,
) -> Any:
    if not isinstance(init_args, dict):
        raise TypeError("args must be an object")
    if not isinstance(target, type):
        raise TypeError(
            "run_evaluator(...) and run_sampler(...) require passing a class, not an instance"
        )
    if "domain" in init_args or "evaluator_metadata" in init_args:
        raise TypeError(
            "process args must not define reserved keys 'domain' or 'evaluator_metadata'"
        )
    metadata_kwargs = (
        {} if evaluator_metadata is None else {"evaluator_metadata": evaluator_metadata}
    )
    if snapshot is not None:
        from_snapshot = getattr(target, "from_snapshot", None)
        if from_snapshot is None:
            raise TypeError(
                "class must define from_snapshot(...) when restoring from snapshot"
            )
        try:
            return from_snapshot(
                snapshot=snapshot,
                domain=domain,
                init_args=init_args,
                **metadata_kwargs,
            )
        except NotImplementedError as exc:
            raise TypeError(
                "class must override from_snapshot(...) when restoring from snapshot"
            ) from exc
    return target(
        domain=domain,
        **metadata_kwargs,
        **init_args,
    )


def normalize_discrete_subspaces(params: dict[str, Any]) -> list[dict[int, int]]:
    raw_subspaces = params.get("subspaces", [])
    if not isinstance(raw_subspaces, list):
        raise TypeError("subspaces must be an array")
    normalized = []
    for subspace in raw_subspaces:
        if not isinstance(subspace, dict):
            raise TypeError("each subspace must be an object")
        raw = subspace.get("fixed_dims", [])
        if not isinstance(raw, list):
            raise TypeError("subspace.fixed_dims must be an array")
        normalized.append({int(entry["dim"]): int(entry["value"]) for entry in raw})
    return normalized
