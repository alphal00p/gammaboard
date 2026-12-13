"""Shared evaluator descriptors, requested channels and unweighted sample output."""

import json
import math
from dataclasses import dataclass
from typing import Any

import numpy as np

from . import _native as backend
from .domain import Domain

EVALUATION_PROTOCOL = backend.EVALUATION_PROTOCOL


@dataclass
class EvaluatorDescriptor:
    domain: Domain
    components: list[str]
    observables: bool = False
    details: bool = False
    diagnostics: bool = False
    # "real", "imag", "abs", "abs_sq", or {"component": name}.
    scalar_projection: str | dict | None = None
    observable_schema: dict | None = None

    def __post_init__(self):
        if isinstance(self.domain, dict):
            self.domain = Domain.from_dict(self.domain)
        self.domain.validate()
        self.components = list(self.components)
        backend.validate_descriptor(json.dumps(self.to_dict()))

    def to_dict(self):
        result = {
            "domain": self.domain.to_dict(),
            "components": self.components,
            "observables": self.observables,
            "details": self.details,
            "diagnostics": self.diagnostics,
        }
        if self.scalar_projection is not None:
            result["scalar_projection"] = self.scalar_projection
        if self.observable_schema is not None:
            result["observable_schema"] = self.observable_schema
        return result


@dataclass(frozen=True)
class EvaluationRequest:
    components: list[str]
    observables: bool = False
    details: bool = False
    diagnostics: bool = False
    weights: Any = None

    def to_dict(self):
        return {
            "components": list(self.components),
            "observables": self.observables,
            "details": self.details,
            "diagnostics": self.diagnostics,
        }

    def to_json(self):
        """The request as the backend takes it."""
        try:
            return json.dumps(self.to_dict())
        except TypeError as error:
            raise ValueError(f"invalid evaluation request: {error}") from error

    def validate(self, descriptor):
        backend.validate_request(self.to_json(), json.dumps(descriptor.to_dict()))


@dataclass(slots=True)
class ObservableContribution:
    """One fully weighted draw from FeynKit, with its shared definition.

    sample is an upstream ObservableSample (anything with to_bytes) or its binary bytes.
    No GammaLoop or FeynKit import is required to forward an opaque contribution.
    """
    definition: dict
    sample: Any

    def to_bytes(self):
        return self.sample if isinstance(self.sample, bytes) else self.sample.to_bytes()


@dataclass(slots=True)
class EvaluationBatch:
    """One output per original input, before host masking and reduction.

    Values and current FeynKit snapshot bundles are unweighted. Sparse
    observable_samples already include request.weights exactly once.
    Values follow request.components (or are a mapping keyed by component name).
    None means unavailable, not measured zero. Fills are coalesced per draw.
    """

    values: Any
    observables: list[dict] | None = None
    details: list[dict] | None = None
    diagnostics: list[dict] | None = None
    observable_samples: list[ObservableContribution] | None = None


DIAGNOSTIC_COUNTS = (
    "count_total",
    "count_double_precision",
    "count_quad_precision",
    "count_arb_precision",
    "count_nan",
    "count_nan_or_unstable",
    "count_loop_momenta_escalated",
    "total_generated_events",
    "total_accepted_events",
)
DIAGNOSTIC_TIMES = (
    "total_eval_time_ms",
    "total_integrand_eval_time_ms",
    "total_evaluator_eval_time_ms",
    "total_parameterization_time_ms",
    "total_event_processing_time_ms",
)
OPTIONAL_TIMES = (
    "total_canonical_sampling_preparation_time_ms",
    "total_canonical_physical_preparation_time_ms",
)


def normalize_values(values, nr_samples, components):
    if isinstance(values, dict):
        values = np.stack(
            [
                np.asarray(values[name], dtype=np.float64).reshape((nr_samples,))
                for name in components
            ],
            axis=1,
        )
    array = np.asarray(values, dtype=np.float64)
    if len(components) == 1 and array.shape == (nr_samples,):
        array = array.reshape((nr_samples, 1))
    if array.shape != (nr_samples, len(components)):
        raise ValueError(
            f"eval returned shape {array.shape}, expected ({nr_samples},) or ({nr_samples}, {len(components)})"
        )
    finite = np.isfinite(array)
    if not finite.all():
        sample, component = np.argwhere(~finite)[0]
        raise ValueError(
            f"sample {sample}, component {components[component]!r}: eval returned non-finite value"
        )
    return array


def _float(value):
    value = float(value)
    if not math.isfinite(value):
        raise ValueError("non-finite evaluation output")
    return value


def _counter(value, maximum=(1 << 64) - 1):
    if type(value) is not int or not 0 <= value <= maximum:
        raise ValueError("invalid evaluation counter")
    return value


def continuous_edge(x_min, x_max, n_bins, index):
    """FeynKit's published edge `(x_max - x_min) * (index / n_bins) + x_min`, exact at both ends."""
    if index == 0:
        return float(x_min)
    if index == n_bins:
        return float(x_max)
    return (x_max - x_min) * (index / n_bins) + x_min


def continuous_bin(value, x_min, x_max, n_bins, include_upper_edge=False):
    """FeynKit's continuous lookup: a bin index, "underflow", "overflow", or None if non-finite.

    A value fills the bin whose published edges enclose it, so a direct
    `int((value - x_min) / width)` can disagree on interior edges.
    """
    if not math.isfinite(value):
        return None
    if value < x_min:
        return "underflow"
    if value >= x_max:
        return n_bins - 1 if value == x_max and include_upper_edge else "overflow"
    index = min(int((value - x_min) / (x_max - x_min) * n_bins), n_bins - 1)
    while value < continuous_edge(x_min, x_max, n_bins, index):
        index -= 1
    while value >= continuous_edge(x_min, x_max, n_bins, index + 1):
        index += 1
    return index


def one_draw_moment(left, right=None):
    """Protocol 3 centered moment for one complete (possibly empty) draw."""
    left = _float(left)
    right = left if right is None else _float(right)
    return {"count": 1, "mean_left": left, "mean_right": right, "co_moment": 0.0}


def _check_draw_moment(moment, left, right):
    if (not isinstance(moment, dict) or type(moment.get("count")) is not int
            or moment["count"] not in (0, 1)):
        raise ValueError("missing or invalid protocol-3 centered moment")
    if moment["count"] == 0 and (left != 0 or right != 0):
        raise ValueError("missing nonzero draw in centered moment")
    if (moment.get("co_moment") != 0 or
            not math.isclose(_float(moment["mean_left"]), left, rel_tol=1e-12) or
            not math.isclose(_float(moment["mean_right"]), right, rel_tol=1e-12)):
        raise ValueError("inconsistent centered moment")


def _check_draw_correlations(histogram):
    """Validate the recording layout before the process encodes the draw."""
    correlations = histogram["correlations"]
    n = len(histogram["bins"])
    mode = correlations["mode"]["type"]
    if (correlations["original_bin_count"] != n or correlations["rebinned"]
            or mode not in {"none", "banded", "full", "dyadic"}):
        raise ValueError("invalid process histogram recording policy")
    rows = correlations["rows"]
    if len(rows) != n + 2:
        raise ValueError("invalid covariance row count")
    for index, row in enumerate(rows):
        width = 0
        if mode == "full":
            width = n + 1 - index
        elif mode == "banded" and index < n:
            width = min(_counter(correlations["mode"]["max_bin_distance"]), n - 1 - index)
        if len(row) != width:
            raise ValueError("invalid covariance row width")
        for moment in row:
            _check_cross_moment(moment)
    leaves = 1 << (n - 1).bit_length() if n and mode == "dyadic" else 1
    if len(correlations["aggregates"]) != leaves - 1:
        raise ValueError("invalid dyadic covariance layout")
    for node, aggregate in enumerate(correlations["aggregates"], start=1):
        level_start = 1 << (node.bit_length() - 1)
        width = leaves // level_start
        start = min((node - level_start) * width, n)
        if aggregate["start"] != start or aggregate["end"] != min(start + width, n):
            raise ValueError("invalid dyadic bin range")
        _check_cross_moment(aggregate["moment"])


def _check_draw_geometry(histogram):
    """Snapshots must publish FeynKit's edges and flow bins; the host rejects other layouts."""
    upper = histogram.get("include_upper_edge")
    if type(upper) is not bool:
        raise ValueError("observable snapshots require a boolean include_upper_edge")
    if histogram["kind"] != "continuous":
        if upper:
            raise ValueError("discrete histograms cannot include an upper edge")
        flows = (None, None), (None, None)
    else:
        x_min, x_max, bins = _float(histogram["x_min"]), _float(histogram["x_max"]), histogram["bins"]
        for index, b in enumerate(bins):
            if (b["x_min"] != continuous_edge(x_min, x_max, len(bins), index)
                    or b["x_max"] != continuous_edge(x_min, x_max, len(bins), index + 1)):
                raise ValueError(
                    f"bin {index} edges differ from (x_max - x_min) * (i / n_bins) + x_min; "
                    "use continuous_edge"
                )
        flows = (None, x_min), (x_max, None)
    # Continuous underflow ends at x_min and overflow starts at x_max; discrete flows have no edges.
    for name, (low, high) in zip(("underflow_bin", "overflow_bin"), flows):
        b = histogram[name]
        if (b["x_min"], b["x_max"], b["bin_id"]) != (low, high, None):
            raise ValueError(f"{name} must span x_min={low}, x_max={high} without a bin_id")


def _check_cross_moment(moment):
    centered = moment.get("centered", {})
    left, right = _float(centered["mean_left"]), _float(centered["mean_right"])
    _check_draw_moment(centered, left, right)
    if not math.isclose(left * right, _float(moment["sum"]) + _float(moment["pending"]), rel_tol=1e-12):
        raise ValueError("invalid one-draw covariance product")


def validate_batch(result, request, count):
    for name in ("observables", "details", "diagnostics"):
        rows = getattr(result, name)
        if name == "observables" and result.observable_samples is not None:
            if rows is not None:
                raise ValueError("mixed observable representations")
            rows = result.observable_samples
            if any(not isinstance(row, ObservableContribution) for row in rows):
                raise ValueError("invalid sparse observable contribution")
        if getattr(request, name) and (
            rows is None or len(rows) != count or any(row is None for row in rows)
        ):
            raise ValueError(f"missing or invalid per-sample {name}")
    if request.observables and result.observable_samples is None:
        for bundle in result.observables:
            for histogram in bundle["histograms"].values():
                if "correlations" not in histogram:
                    raise ValueError("observable snapshots require the current FeynKit statistics schema")
                _check_draw_correlations(histogram)
                _counter(histogram["sample_count"])
                if histogram["sample_count"] != 1:
                    raise ValueError(
                        "observable output must describe exactly one sample"
                    )
                for count in histogram["statistics"].values():
                    _counter(count)
                _check_draw_geometry(histogram)
                for b in [
                    *histogram["bins"],
                    histogram["underflow_bin"],
                    histogram["overflow_bin"],
                ]:
                    w, square = (
                        _float(b["sum_weights"]),
                        _float(b["sum_weights_squared"]),
                    )
                    if not math.isclose(square, w * w, rel_tol=1e-12, abs_tol=0):
                        raise ValueError(
                            "observable second moment must square the complete sample contribution"
                        )
                    _check_draw_moment(b.get("centered"), w, w)
                    entries = _counter(b["entry_count"])
                    if _counter(b["mitigated_fill_count"]) > entries:
                        raise ValueError("mitigated fills exceed bin entries")
                    if entries == 0 and (w != 0 or square != 0):
                        raise ValueError("a bin without entries must have zero weight and moments")
                for total in ("in_range_total", "including_flows_total"):
                    moment = histogram["correlations"][total]
                    # Validate the producer's centered mean against its recorded square.
                    # Summing bins here could use a different floating-point order.
                    centered = moment.get("centered", {})
                    mean = _float(centered.get("mean_left", float("nan")))
                    _check_draw_moment(centered, mean, mean)
                    if not math.isclose(mean * mean, moment["sum"] + moment["pending"], rel_tol=1e-12):
                        raise ValueError("inconsistent inclusive moment")

class EvaluationEncoder:
    """Encode evaluate responses; the sparse definition is sent once."""

    def __init__(self):
        self.schema = None
        self._encoder = backend.EvaluationEncoder()

    def encode(self, result, request, values):
        count = len(values)
        validate_batch(result, request, count)
        channels = {}
        if request.observables:
            if result.observable_samples is not None:
                definitions = [c.definition for c in result.observable_samples]
                if definitions:
                    if any(d != definitions[0] for d in definitions) or self.schema not in (None, definitions[0]):
                        raise ValueError("observable schema changed")
                    self.schema = definitions[0]
                channels["definition"] = _dumps(self.schema)
                channels["samples"] = [c.to_bytes() for c in result.observable_samples]
            else:
                channels["snapshots"] = _dumps(result.observables)
        for name in ("details", "diagnostics"):
            if getattr(request, name):
                channels[name] = _dumps(getattr(result, name))
        binary, send_schema = self._encoder.encode(
            request.to_json(),
            count,
            np.require(values, dtype=np.float64, requirements=["C_CONTIGUOUS", "ALIGNED"]),
            **channels,
        )
        response = {"__binary__": binary}
        if send_schema:
            response["observable_schema"] = self.schema
        return response


def _dumps(value):
    try:
        return json.dumps(value, allow_nan=False, separators=(",", ":"))
    except TypeError as error:
        raise ValueError(f"evaluation output is not JSON: {error}") from error


class EvaluationDecoder:
    """Decode evaluate responses; retain the histogram schema across calls."""

    def __init__(self, schema=None):
        self.schema = schema
        self.received_schema = False

    def decode(self, response, binary, request, count):
        schema = response.get("observable_schema")
        if schema is not None:
            if self.received_schema or (
                self.schema is not None and self.schema != schema
            ):
                raise ValueError("observable schema changed or repeated")
            if "histograms" in schema:
                raise ValueError("observable_schema must be a sparse definition")
            self.schema = schema
            self.received_schema = True
        rows = []
        for values, observable, details, diagnostics in backend.decode_rows(
            request.to_json(), count, binary
        ):
            row = {"values": values}
            if observable is not None:
                tag, payload = observable
                if tag == 0:
                    row["observables"] = json.loads(payload)
                elif tag == 1:
                    if self.schema is None:
                        raise ValueError("missing observable definition")
                    row["observable_sample"] = ObservableContribution(self.schema, payload)
                else:
                    raise ValueError("unsupported observable representation")
            if details is not None:
                row["details"] = details
            if diagnostics is not None:
                row["diagnostics"] = diagnostics
            rows.append(row)
        result = EvaluationBatch(
            values=np.asarray([r["values"] for r in rows], dtype=float).reshape(
                count, len(request.components)
            ),
            **{
                name: [r.get(name) for r in rows] if getattr(request, name) else None
                for name in ("observables", "details", "diagnostics")
            },
        )
        if request.observables and rows and "observable_sample" in rows[0]:
            result.observables = None
            result.observable_samples = [row["observable_sample"] for row in rows]
        normalize_values(result.values, count, request.components)
        validate_batch(result, request, count)
        return rows
