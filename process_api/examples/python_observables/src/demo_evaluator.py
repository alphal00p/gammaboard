from __future__ import annotations

import numpy as np
from gammaboard_process import (
    EvaluationBatch,
    Evaluator,
    EvaluatorDescriptor,
    RectangularDomain,
)

from gammaboard_process.evaluation import continuous_bin, continuous_edge, one_draw_moment

N_BINS = 20
X_MIN, X_MAX = 0.0, 1.0


def _f(x: np.ndarray) -> np.ndarray:
    """Toy integrand f(x) = 6x(1-x), integral = 1."""
    return 6.0 * x * (1.0 - x)


def _histogram_snapshot(xs: np.ndarray, weights: np.ndarray, mask: np.ndarray) -> dict:
    # FeynKit publishes and classifies with these edges; the host rejects other grids.
    bins = [
        {
            "x_min": continuous_edge(X_MIN, X_MAX, N_BINS, i),
            "x_max": continuous_edge(X_MIN, X_MAX, N_BINS, i + 1),
            "bin_id": None,
            "label": None,
            "entry_count": 0,
            "sum_weights": 0.0,
            "sum_weights_squared": 0.0,
            "mitigated_fill_count": 0,
        }
        for i in range(N_BINS)
    ]
    underflow = {
        "x_min": None,
        "x_max": X_MIN,
        "bin_id": None,
        "label": None,
        "entry_count": 0,
        "sum_weights": 0.0,
        "sum_weights_squared": 0.0,
        "mitigated_fill_count": 0,
    }
    overflow = {**underflow, "x_min": X_MAX, "x_max": None}
    in_range = 0
    for x, w, matched in zip(xs.tolist(), weights.tolist(), mask.tolist()):
        if not matched:
            continue
        idx = continuous_bin(x, X_MIN, X_MAX, N_BINS)
        if idx is None:
            continue
        if idx == "underflow":
            underflow["entry_count"] += 1
            underflow["sum_weights"] += w
            underflow["sum_weights_squared"] += w * w
        elif idx == "overflow":
            overflow["entry_count"] += 1
            overflow["sum_weights"] += w
            overflow["sum_weights_squared"] += w * w
        else:
            bins[idx]["entry_count"] += 1
            bins[idx]["sum_weights"] += w
            bins[idx]["sum_weights_squared"] += w * w
            in_range += 1
    # This producer emits the complete current FeynKit snapshot schema. One
    # draw's inclusive second moment is computed here, not repaired by the host.
    in_range_weight = sum(b["sum_weights"] for b in bins)
    total_weight = in_range_weight + underflow["sum_weights"] + overflow["sum_weights"]
    for bin_ in [*bins, underflow, overflow]:
        weight = bin_["sum_weights"]
        bin_["sum_weights_squared"] = weight * weight
        bin_["centered"] = one_draw_moment(weight)
    return {
        "correlations": {"original_bin_count": N_BINS, "mode": {"type": "none"},
            "estimator": {"type": "unmodified"}, "rebinned": False, "rows": [[] for _ in range(N_BINS + 2)], "aggregates": [],
            "in_range_total": {"centered": one_draw_moment(in_range_weight), "sum": in_range_weight**2, "pending": 0.0},
            "including_flows_total": {"centered": one_draw_moment(total_weight), "sum": total_weight**2, "pending": 0.0}},
        "kind": "continuous",
        "title": "x",
        "type_description": "HwU",
        "phase": "real",
        "value_transform": "identity",
        "supports_misbinning_mitigation": False,
        "x_min": X_MIN,
        "x_max": X_MAX,
        "include_upper_edge": False,
        "sample_count": len(xs),
        "log_x_axis": False,
        "log_y_axis": False,
        "discrete_min_bin_id": None,
        "discrete_ordering": None,
        "bins": bins,
        "underflow_bin": underflow,
        "overflow_bin": overflow,
        "statistics": {
            "in_range_entry_count": in_range,
            "nan_value_count": 0,
            "mitigated_cluster_count": 0,
        },
    }


class PolynomialEvaluator(Evaluator):
    """f(x)=6x(1-x) with one unweighted histogram contribution per draw."""

    def __init__(self, *, domain=None):
        self.domain = domain or RectangularDomain((), 1)
        if self.domain.require_rectangular_shape() != ([], 1):
            raise ValueError("polynomial expects one continuous coordinate")

    def descriptor(self):
        return EvaluatorDescriptor(
            self.domain, ["real", "imag"], observables=True, scalar_projection="real"
        )

    def evaluate(self, xs_discrete, xs_continuous, request):
        x = xs_continuous[:, 0]
        values = _f(x)
        return EvaluationBatch(
            values={"real": values, "imag": np.zeros(len(x))},
            observables=[
                {
                    "definition": None,
                    "histograms": {
                        "x": _histogram_snapshot(
                            np.asarray([position]),
                            np.asarray([value]),
                            np.asarray([True]),
                        )
                    }
                }
                for position, value in zip(x, values)
            ]
            if request.observables
            else None,
        )
