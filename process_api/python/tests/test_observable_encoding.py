import copy
import json
from pathlib import Path
import struct

import numpy as np
import pytest

from gammaboard_process import EvaluationBatch
from gammaboard_process import evaluation


def bundle():
    empty = dict(centered=evaluation.one_draw_moment(0),
        x_min=None, x_max=None, bin_id=None, label=None,
        entry_count=0, sum_weights=0.0, sum_weights_squared=0.0,
        mitigated_fill_count=0,
    )
    histogram = dict(
        correlations=dict(original_bin_count=1, mode={"type":"none"}, estimator={"type":"unmodified"}, rebinned=False, rows=[[],[],[]], aggregates=[], in_range_total={"sum":9.,"pending":0.,"centered":evaluation.one_draw_moment(-3)}, including_flows_total={"sum":9.,"pending":0.,"centered":evaluation.one_draw_moment(-3)}),
        kind="continuous", title="Energy", type_description="AL", phase="real",
        value_transform="identity", supports_misbinning_mitigation=True,
        x_min=0.0, x_max=1.0, include_upper_edge=False, sample_count=1, log_x_axis=False, log_y_axis=False,
        discrete_min_bin_id=None, discrete_ordering=None,
        bins=[empty | dict(x_min=0.0, x_max=1.0, entry_count=2,
                           centered=evaluation.one_draw_moment(-3), sum_weights=-3.0, sum_weights_squared=9.0)],
        underflow_bin=empty | dict(entry_count=1),
        overflow_bin=empty | dict(sum_weights=-0.0),
        statistics=dict(in_range_entry_count=2, nan_value_count=0, mitigated_cluster_count=0),
    )
    # Equal titles are distinct observables; names and bin layouts remain significant.
    coarse = copy.deepcopy(histogram)
    coarse["bins"][0]["x_max"] = 2.0
    coarse["x_max"] = 2.0
    return {"histograms": {"energy_fine": histogram, "energy_coarse": coarse}}


def encode(encoder, histogram):
    values = np.asarray([[1.25, -2.0]])
    request = evaluation.EvaluationRequest(["real", "imag"], observables=True)
    result = EvaluationBatch(values, observables=[histogram])
    return encoder.encode(result, request, values), request


def test_self_contained_snapshots_preserve_changed_moments():
    first = bundle()
    second = copy.deepcopy(first)
    second["histograms"]["energy_fine"]["bins"][0].update(
        entry_count=1, centered=evaluation.one_draw_moment(4), sum_weights=4.0, sum_weights_squared=16.0
    )
    second["histograms"]["energy_fine"]["statistics"]["in_range_entry_count"] = 1
    for total in ("in_range_total", "including_flows_total"):
        second["histograms"]["energy_fine"]["correlations"][total].update(sum=16., centered=evaluation.one_draw_moment(4))
    encoder = evaluation.EvaluationEncoder()
    initial, request = encode(encoder, first)
    subsequent, _ = encode(encoder, second)
    assert encoder.schema is None
    assert "observable_schema" not in initial
    assert "observable_schema" not in subsequent
    decoder = evaluation.EvaluationDecoder()
    for response, expected in [(initial, first), (subsequent, second)]:
        rows = decoder.decode(response, response["__binary__"], request, 1)
        assert rows[0]["values"] == [1.25, -2.0]
        assert rows[0]["observables"] == expected
        histograms = rows[0]["observables"]["histograms"]
        assert set(histograms) == {"energy_fine", "energy_coarse"}
        assert struct.pack("<d", histograms["energy_fine"]["overflow_bin"]["sum_weights"]) == struct.pack("<d", -0.0)


@pytest.mark.parametrize("change", ["title", "edge", "name", "label", "axis", "flow", "metadata", "statistics"])
def test_self_contained_snapshots_preserve_layout_changes(change):
    encoder = evaluation.EvaluationEncoder()
    original = bundle()
    encode(encoder, original)
    changed = copy.deepcopy(original)
    histogram = changed["histograms"]["energy_fine"]
    if change == "title":
        histogram["title"] = "New title"
    elif change == "edge":
        histogram["x_max"] = histogram["bins"][0]["x_max"] = 0.5
    elif change == "name":
        changed["histograms"]["energy_other"] = changed["histograms"].pop("energy_fine")
    elif change == "label":
        histogram["bins"][0]["label"] = "new label"
    elif change == "axis":
        histogram["log_y_axis"] = True
    elif change == "flow":
        histogram["underflow_bin"]["label"] = "new flow label"
    elif change == "metadata":
        histogram["custom_metadata"] = "preserve unknown immutable fields"
    else:
        histogram["statistics"]["custom_counter"] = 0
    response, request = encode(encoder, changed)
    rows = evaluation.EvaluationDecoder().decode(response, response["__binary__"], request, 1)
    assert rows[0]["observables"] == changed


def test_snapshot_requires_explicit_correlation_statistics():
    value = bundle()
    del value["histograms"]["energy_fine"]["correlations"]
    with pytest.raises(ValueError, match="current FeynKit statistics schema"):
        encode(evaluation.EvaluationEncoder(), value)


def test_protocol5_golden_preserves_feynkit_centered_moments():
    # Produced by a FeynKit retained receiver from one synthetic unit-evaluator draw at bd9ace3043.
    path = Path(__file__).with_name("fixtures") / "feynkit-v5-one-draw.json"
    snapshot = json.loads(path.read_text())
    encoded, request = encode(evaluation.EvaluationEncoder(), snapshot)
    row, = evaluation.EvaluationDecoder().decode(encoded, encoded["__binary__"], request, 1)
    assert row["observables"] == snapshot
    next(iter(snapshot["histograms"].values()))["bins"][0]["centered"]["co_moment"] = -1.0
    with pytest.raises(ValueError, match="centered moment"):
        encode(evaluation.EvaluationEncoder(), snapshot)


@pytest.mark.parametrize("change, message", [
    ("weight", "without entries"),
    ("mitigated", "mitigated fills"),
    ("grid", "edges differ"),
    ("upper", "include_upper_edge"),
])
def test_snapshot_rejects_layouts_the_host_rejects(change, message):
    value = bundle()
    histogram = value["histograms"]["energy_fine"]
    if change == "weight":
        histogram["overflow_bin"].update(
            sum_weights=1.0, sum_weights_squared=1.0, centered=evaluation.one_draw_moment(1))
    elif change == "mitigated":
        histogram["bins"][0]["mitigated_fill_count"] = 3
    elif change == "grid":
        histogram["x_max"] = 2.0
    else:
        del histogram["include_upper_edge"]
    with pytest.raises(ValueError, match=message):
        encode(evaluation.EvaluationEncoder(), value)


@pytest.mark.parametrize("value, x_min, x_max, n_bins, upper, expected", [
    # Direct index arithmetic rounds these across a published edge.
    (-2.0**-55, -1.0, 1.0, 2, False, 0),
    (15 / 22, 0.0, 1.0, 22, False, 15),
    (np.nextafter(15 / 22, 0), 0.0, 1.0, 22, False, 14),
    (3 / 20, 0.0, 1.0, 20, False, 3),
    (1.0, -1.0, 1.0, 2, False, "overflow"),
    (1.0, -1.0, 1.0, 2, True, 1),
    (-1.0, -1.0, 1.0, 2, True, 0),
    (np.nextafter(-1.0, -2.0), -1.0, 1.0, 2, True, "underflow"),
    (float("nan"), 0.0, 1.0, 4, False, None),
])
def test_continuous_lookup_matches_published_edges(value, x_min, x_max, n_bins, upper, expected):
    assert evaluation.continuous_bin(value, x_min, x_max, n_bins, upper) == expected
    if isinstance(expected, int):
        assert (evaluation.continuous_edge(x_min, x_max, n_bins, expected) <= value
                <= evaluation.continuous_edge(x_min, x_max, n_bins, expected + 1))
