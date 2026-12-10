"""Shared evaluator descriptors, requested channels and unweighted sample output."""

import json
import math
import struct
from dataclasses import dataclass
from typing import Any

import numpy as np

from .domain import Domain

EVALUATION_PROTOCOL = "gammaboard-evaluation-v3"
BINARY_ENCODING = "gammaboard-evaluation-binary-v3"


@dataclass
class EvaluatorDescriptor:
    domain: Domain
    components: list[str]
    observables: bool = False
    details: bool = False
    diagnostics: bool = False
    scalar_projection: str | None = None
    observable_schema: dict | None = None

    def __post_init__(self):
        if isinstance(self.domain, dict):
            self.domain = Domain.from_dict(self.domain)
        self.domain.validate()
        self.components = list(self.components)
        if (
            not self.components
            or any(not isinstance(v, str) or not v.strip() for v in self.components)
            or len(set(self.components)) != len(self.components)
        ):
            raise ValueError("descriptor components must be nonempty and unique")
        if self.scalar_projection is not None and (
            self.scalar_projection not in ("real", "imag", "abs", "abs_sq")
            or not {"real", "imag"} <= set(self.components)
        ):
            raise ValueError(
                "scalar projection requires real/imag components and a supported projection"
            )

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

    def validate(self, descriptor):
        if (
            not self.components
            or len(set(self.components)) != len(self.components)
            or not set(self.components) <= set(descriptor.components)
        ):
            raise ValueError("unsupported evaluation components")
        for field_name in ("observables", "details", "diagnostics"):
            requested = getattr(self, field_name)
            if type(requested) is not bool or (
                requested and not getattr(descriptor, field_name)
            ):
                raise ValueError(f"unsupported evaluation channel: {field_name}")


@dataclass(slots=True)
class ObservableContribution:
    """One fully weighted draw from FeynKit, with its shared definition.

    sample is an upstream ObservableSample (to_bytes/to_json) or its binary bytes.
    No GammaLoop or FeynKit import is required to forward an opaque contribution.
    """
    definition: dict
    sample: Any

    def to_bytes(self):
        return self.sample if isinstance(self.sample, bytes) else self.sample.to_bytes()

    def to_dict(self):
        if isinstance(self.sample, bytes):
            raise ValueError("opaque observable contributions require binary transport")
        value = self.sample.to_json()
        return {"definition": self.definition, "sample": json.loads(value) if isinstance(value, str) else value}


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
    if request.details:
        for d in result.details:
            _float(d["integrand_value_re"])
            _float(d["integrand_value_im"])
            if d.get("parameterization_jacobian") is not None:
                _float(d["parameterization_jacobian"])
    if request.diagnostics:
        for d in result.diagnostics:
            if d["count_total"] != 1:
                raise ValueError("diagnostics must describe one sample")
            for key in DIAGNOSTIC_COUNTS:
                _counter(d[key], (1 << 63) - 1)
            for key in DIAGNOSTIC_TIMES:
                if _float(d[key]) < 0:
                    raise ValueError("negative diagnostic timing")
            for key in OPTIONAL_TIMES:
                if d.get(key) is not None and _float(d[key]) < 0:
                    raise ValueError("negative diagnostic timing")


class EvaluationEncoder:
    def __init__(self):
        self.schema = None
        self.sent_schema = False

    def encode(self, result, request, values):
        count = len(values)
        validate_batch(result, request, count)
        if not (request.observables or request.details or request.diagnostics):
            return {
                "encoding": BINARY_ENCODING,
                "__binary__": np.ascontiguousarray(values, dtype="<f8").tobytes(),
            }
        data = bytearray()

        def optional(value):
            data.append(int(value is not None))
            if value is not None:
                data.extend(struct.pack("<d", _float(value)))

        for i, row in enumerate(values):
            data.extend(np.asarray(row, dtype="<f8").tobytes())
            if request.observables:
                if result.observable_samples is not None:
                    contribution = result.observable_samples[i]
                    schema = contribution.definition
                    if self.schema is None:
                        self.schema = schema
                    elif self.schema != schema:
                        raise ValueError("observable schema changed")
                    payload = contribution.to_bytes()
                    tag = 1
                else:
                    bundle = result.observables[i]
                    payload = json.dumps(bundle, allow_nan=False, separators=(",", ":")).encode()
                    tag = 0
                data.extend(struct.pack("<BI", tag, len(payload)))
                data.extend(payload)
            if request.details:
                d = result.details[i]
                data.extend(
                    struct.pack("<dd", d["integrand_value_re"], d["integrand_value_im"])
                )
                optional(d.get("parameterization_jacobian"))
            if request.diagnostics:
                d = result.diagnostics[i]
                data.extend(
                    struct.pack(
                        "<9q5d",
                        *[d[key] for key in DIAGNOSTIC_COUNTS],
                        *[d[key] for key in DIAGNOSTIC_TIMES],
                    )
                )
                for key in OPTIONAL_TIMES:
                    optional(d.get(key))
        response = {"encoding": BINARY_ENCODING, "__binary__": bytes(data)}
        if self.schema is not None and not self.sent_schema:
            response["observable_schema"] = self.schema
            self.sent_schema = True
        return response


def json_response(result, request, values):
    validate_batch(result, request, len(values))
    rows = []
    for i, value in enumerate(values):
        row = {"values": value.tolist()}
        for name in ("observables", "details", "diagnostics"):
            if name == "observables" and request.observables and result.observable_samples is not None:
                row["observable_sample"] = result.observable_samples[i].to_dict()
            elif getattr(request, name):
                row[name] = getattr(result, name)[i]
        rows.append(row)
    return {"samples": rows}


class EvaluationDecoder:
    """Decode either selected-output encoding; retain the histogram schema across calls."""

    def __init__(self, schema=None):
        self.schema = schema
        self.received_schema = False

    def decode(self, response, binary, request, count):
        if response.get("encoding") is None:
            if binary or response.get("observable_schema") is not None:
                raise ValueError("unexpected binary/schema in JSON evaluation")
            rows = response.get("samples")
            if not isinstance(rows, list) or len(rows) != count:
                raise ValueError("evaluation result count mismatch")
        else:
            if (
                response["encoding"] != BINARY_ENCODING
                or response.get("samples") is not None
            ):
                raise ValueError("unsupported evaluation encoding")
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
            position = 0

            def read(fmt):
                nonlocal position
                size = struct.calcsize(fmt)
                if position + size > len(binary):
                    raise ValueError("truncated evaluation binary")
                value = struct.unpack_from(fmt, binary, position)
                position += size
                return value

            def optional():
                (tag,) = read("<B")
                if tag not in (0, 1):
                    raise ValueError("invalid optional tag")
                return read("<d")[0] if tag else None

            rows = []
            for _ in range(count):
                row = {"values": list(read("<" + "d" * len(request.components)))}
                if request.observables:
                    tag, size = read("<BI")
                    if size > len(binary) - position:
                        raise ValueError("truncated observable frame")
                    payload = binary[position:position + size]
                    position += size
                    if tag == 0:
                        row["observables"] = json.loads(payload)
                    elif tag == 1:
                        if self.schema is None:
                            raise ValueError("missing observable definition")
                        row["observable_sample"] = ObservableContribution(self.schema, bytes(payload))
                    else:
                        raise ValueError("unsupported observable representation")
                if request.details:
                    re, im = read("<dd")
                    row["details"] = dict(
                        integrand_value_re=re,
                        integrand_value_im=im,
                        parameterization_jacobian=optional(),
                    )
                if request.diagnostics:
                    d = dict(zip(DIAGNOSTIC_COUNTS, read("<9q")))
                    d.update(zip(DIAGNOSTIC_TIMES, read("<5d")))
                    d.update((key, optional()) for key in OPTIONAL_TIMES)
                    row["diagnostics"] = d
                rows.append(row)
            if position != len(binary):
                raise ValueError("trailing evaluation binary")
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
