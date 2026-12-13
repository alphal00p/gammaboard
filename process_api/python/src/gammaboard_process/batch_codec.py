"""One coordinate codec for all roles, supporting rectangular and ragged domains.

NumPy owns the arrays; the backend (the Rust SDK, compiled into `_native`)
validates them in place against the domain.
"""

import json

import numpy as np

from . import _native as backend
from .batches import Batch
from .domain import Domain

_KEYS = ("xs_discrete", "xs_continuous")
_DTYPES = ("<i8", "<f8")


def _borrowable(array, dtype):
    """The array as the native validator can borrow it; a copy only if it must be."""
    return np.require(array, dtype=dtype, requirements=["C_CONTIGUOUS", "ALIGNED"])


class BatchCodec:
    def __init__(self, domain: Domain):
        domain.validate()
        self.domain = domain
        self.widths = domain.fixed_widths()
        self._codec = backend.BatchCodec(json.dumps(domain.to_dict()))

    def _validate(self, n, flats, weights, offsets, mode):
        try:
            self._codec.validate(
                n,
                _borrowable(flats[0], np.int64),
                _borrowable(flats[1], np.float64),
                None if weights is None else _borrowable(weights, np.float64),
                *offsets,
                mode,
            )
        except (TypeError, OverflowError) as error:
            raise ValueError(f"invalid batch layout: {error}") from error

    @staticmethod
    def _count(offsets, n, width, key):
        """How many flat elements the layout announces, before it is validated."""
        if offsets is None:
            if width is None:
                raise ValueError(f"{key}_offsets is required for a ragged domain")
            return n * width
        if not isinstance(offsets, list) or not offsets or type(offsets[-1]) is not int:
            raise ValueError(f"invalid {key}_offsets")
        return offsets[-1]

    @staticmethod
    def _rows(flat, offsets, n, width):
        # Callbacks get arrays they own and may modify.
        if width is not None:
            return np.array(flat.reshape(n, width), copy=True)
        return tuple(
            np.array(flat[a:b], copy=True) for a, b in zip(offsets, offsets[1:])
        )

    def decode(self, params, binary=None, *, weighted=False):
        n = params["nr_samples"]
        if type(n) is not int or n < 0:
            raise ValueError("invalid sample count")
        offsets = [params.get(key + "_offsets") for key in _KEYS]
        if binary is not None:
            counts = [
                self._count(o, n, width, key)
                for o, width, key in zip(offsets, self.widths, _KEYS)
            ]
            if min(counts) < 0 or len(binary) != (sum(counts) + (n if weighted else 0)) * 8:
                raise ValueError("invalid evaluator input length")
            flats = [
                np.frombuffer(binary, dtype="<i8", count=counts[0]),
                np.frombuffer(binary, dtype="<f8", count=counts[1], offset=counts[0] * 8),
            ]
            weights = (
                np.frombuffer(binary, dtype="<f8", count=n, offset=sum(counts) * 8).copy()
                if weighted
                else None
            )
        else:
            flats = [
                np.asarray(params[key + "_row_major"], dtype=dtype)
                for key, dtype in zip(_KEYS, _DTYPES)
            ]
            weights = (
                np.array(params["weights"], dtype=np.float64) if weighted else None
            )
        self._validate(n, flats, weights, offsets, "sampling" if weighted else "unit")
        return Batch(
            *(
                self._rows(flat, o, n, width)
                for flat, o, width in zip(flats, offsets, self.widths)
            ),
            np.ones(n) if weights is None else weights,
        )

    def encode(self, batch, n, *, binary=False):
        if not isinstance(batch, Batch):
            raise TypeError("callback must return Batch")
        weights = np.ascontiguousarray(batch.weights, dtype="<f8")
        if weights.shape != (n,):
            raise ValueError("batch sample count mismatch")
        flats, offsets, response = [], [], {}
        for values, width, dtype, key in zip(
            (batch.xs_discrete, batch.xs_continuous), self.widths, _DTYPES, _KEYS
        ):
            if width is not None:
                flat = np.ascontiguousarray(
                    np.asarray(values, dtype=dtype).reshape(n, width).reshape(-1)
                )
                offsets.append(None)
            else:
                if len(values) != n:
                    raise ValueError("batch row count mismatch")
                rows = tuple(np.asarray(row, dtype=dtype) for row in values)
                if any(row.ndim != 1 for row in rows):
                    raise ValueError("ragged coordinates must be one-dimensional rows")
                row_offsets = [0]
                for row in rows:
                    row_offsets.append(row_offsets[-1] + len(row))
                offsets.append(row_offsets)
                response[key + "_offsets"] = row_offsets
                flat = np.concatenate(rows) if rows else np.empty(0, dtype=dtype)
            flats.append(flat)
        self._validate(n, flats, weights, offsets, "sampling")
        if binary:
            response["__binary__"] = b"".join((flats[0].data, flats[1].data, weights.data))
        else:
            for key, flat in zip(_KEYS, flats):
                response[key + "_row_major"] = flat.tolist()
            response["weights"] = weights.tolist()
        return response
