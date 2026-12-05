import copy
import struct

import numpy as np
import pytest

from gammaboard_process import EvaluationBatch
from gammaboard_process import evaluation


def bundle():
    empty = dict(
        x_min=None, x_max=None, bin_id=None, label=None,
        entry_count=0, sum_weights=0.0, sum_weights_squared=0.0,
        mitigated_fill_count=0,
    )
    histogram = dict(
        kind="continuous", title="Energy", type_description="AL", phase="real",
        value_transform="identity", supports_misbinning_mitigation=True,
        x_min=0.0, x_max=1.0, sample_count=1, log_x_axis=False, log_y_axis=False,
        discrete_min_bin_id=None, discrete_ordering=None,
        bins=[empty | dict(x_min=0.0, x_max=1.0, entry_count=2,
                           sum_weights=-3.0, sum_weights_squared=9.0)],
        underflow_bin=empty | dict(entry_count=1),
        overflow_bin=empty | dict(sum_weights=-0.0),
        statistics=dict(in_range_entry_count=2, nan_value_count=0, mitigated_pair_count=0),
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


def test_layout_reuse_preserves_changed_moments_without_copying_each_sample(monkeypatch):
    first = bundle()
    second = copy.deepcopy(first)
    second["histograms"]["energy_fine"]["bins"][0].update(
        entry_count=1, sum_weights=4.0, sum_weights_squared=16.0
    )
    second["histograms"]["energy_fine"]["statistics"]["in_range_entry_count"] = 1
    encoder = evaluation.EvaluationEncoder()
    initial, request = encode(encoder, first)
    schema = encoder.schema

    def unexpected_copy(_):
        pytest.fail("the unchanged layout must not be deep-copied for another sample")

    with monkeypatch.context() as patch:
        patch.setattr(evaluation.copy, "deepcopy", unexpected_copy)
        subsequent, _ = encode(encoder, second)
    assert encoder.schema is schema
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
def test_layout_changes_are_rejected_even_when_titles_match(change):
    encoder = evaluation.EvaluationEncoder()
    original = bundle()
    encode(encoder, original)
    changed = copy.deepcopy(original)
    histogram = changed["histograms"]["energy_fine"]
    if change == "title":
        histogram["title"] = "New title"
    elif change == "edge":
        histogram["bins"][0]["x_max"] = 0.5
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
    with pytest.raises(ValueError, match="schema changed"):
        encode(encoder, changed)
