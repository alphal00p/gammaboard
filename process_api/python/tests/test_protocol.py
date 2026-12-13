from gammaboard_process import Domain, Batch
from gammaboard_process.batch_codec import BatchCodec
from gammaboard_process.domain import RectangularDomain
import pytest

from gammaboard_process.protocol import (
    instantiate_user_object,
    normalize_discrete_subspaces,
)


def test_fixed_domain_shapes():
    assert Domain.from_dict(
        {"rectangular": {"discrete_cardinalities": [], "continuous_dims": 3}}
    ).require_rectangular_shape() == ([], 3)
    assert Domain.from_dict(
        {
            "rectangular": {
                "discrete_cardinalities": [2, 4],
                "continuous_dims": 5,
            }
        }
    ).require_rectangular_shape() == ([2, 4], 5)
    assert Domain.from_dict(
        {
            "discrete": {
                "branches": [
                    {
                        "index": 0,
                        "domain": {
                            "rectangular": {
                                "discrete_cardinalities": [],
                                "continuous_dims": 2,
                            }
                        },
                    },
                    {
                        "index": 1,
                        "domain": {
                            "rectangular": {
                                "discrete_cardinalities": [],
                                "continuous_dims": 2,
                            }
                        },
                    },
                ]
            }
        }
    ).require_rectangular_shape() == ([2], 2)


def test_inhomogeneous_domain_and_offsets_are_rejected():
    with pytest.raises(ValueError, match="inhomogeneous"):
        Domain.from_dict(
            {
                "discrete": {
                    "branches": [
                        {
                            "index": 0,
                            "domain": {
                                "rectangular": {
                                    "discrete_cardinalities": [],
                                    "continuous_dims": 1,
                                }
                            },
                        },
                        {
                            "index": 1,
                            "domain": {
                                "rectangular": {
                                    "discrete_cardinalities": [],
                                    "continuous_dims": 2,
                                }
                            },
                        },
                    ]
                }
            }
        ).require_rectangular_shape()
    with pytest.raises(ValueError, match="fixed width 2"):
        _decode_pairs([0, 1, 4])


def test_user_object_initialization_and_restore():
    class Worker:
        def __init__(self, *, domain, evaluator_metadata, scale):
            discrete_cardinalities, continuous_dims = domain.require_rectangular_shape()
            self.values = (
                discrete_cardinalities,
                continuous_dims,
                evaluator_metadata,
                scale,
            )

        @classmethod
        def from_snapshot(
            cls,
            *,
            snapshot,
            domain,
            init_args,
            evaluator_metadata,
        ):
            discrete_cardinalities, continuous_dims = domain.require_rectangular_shape()
            return (
                snapshot,
                discrete_cardinalities,
                continuous_dims,
                init_args,
                evaluator_metadata,
            )

    fresh = instantiate_user_object(
        Worker,
        domain=RectangularDomain(tuple([3]), 2),
        init_args={"scale": 4},
        evaluator_metadata={"process": "demo"},
    )
    assert fresh.values == ([3], 2, {"process": "demo"}, 4)

    restored = instantiate_user_object(
        Worker,
        domain=RectangularDomain(tuple([3]), 2),
        init_args={"scale": 4},
        snapshot={"step": 7},
        evaluator_metadata={"process": "demo"},
    )
    assert restored == ({"step": 7}, [3], 2, {"scale": 4}, {"process": "demo"})

    with pytest.raises(TypeError, match="reserved keys"):
        instantiate_user_object(
            Worker,
            domain=RectangularDomain(tuple([]), 1),
            init_args={"domain": {}},
        )


def test_discrete_subspaces_decode_wire_shape():
    assert normalize_discrete_subspaces(
        {
            "subspaces": [
                {"fixed_dims": [{"dim": 0, "value": 2}]},
                {"fixed_dims": [{"dim": 1, "value": 3}]},
            ]
        }
    ) == [{0: 2}, {1: 3}]


def _decode_pairs(offsets):
    """Two samples of a two-dimensional continuous domain, with optional offsets."""
    import struct

    params = {"nr_samples": 2}
    if offsets is not None:
        params["xs_continuous_offsets"] = offsets
    return BatchCodec(RectangularDomain((), 2)).decode(
        params, struct.pack("<4d", 0.1, 0.2, 0.3, 0.4)
    )


@pytest.mark.parametrize("offsets", [None, [0, 2, 4]])
def test_homogeneous_offsets_may_be_omitted(offsets):
    batch = _decode_pairs(offsets)
    assert batch.xs_continuous.tolist() == [[0.1, 0.2], [0.3, 0.4]]


# Wrong length, nonzero start, and well-formed offsets that miss the fixed width.
@pytest.mark.parametrize("offsets", [[0, 2], [1, 2, 4], [0, 3, 4]])
def test_explicit_homogeneous_offsets_keep_shape_validation(offsets):
    with pytest.raises(ValueError, match="offsets|fixed width|input length"):
        _decode_pairs(offsets)


def test_sampler_binary_frame_handles_strided_endian_and_empty_arrays():
    import struct
    import numpy as np

    codec = BatchCodec(RectangularDomain((2,), 2))

    discrete = np.array([0, 9, 1, 9, 0, 9], dtype=">i8")[::2, None]
    continuous = np.array([[0.1, 0.3, 0.5], [0.2, 0.4, 0.6]], dtype=">f8").T
    weights = np.array([3.0, 2.0, 1.0])[::-1]
    binary = codec.encode(Batch(discrete, continuous, weights), 3, binary=True)[
        "__binary__"
    ]
    assert isinstance(binary, bytes)
    assert binary == struct.pack(
        "<3q9d", 0, 1, 0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 1.0, 2.0, 3.0
    )
    # The returned frame owns its bytes; later callback mutations cannot alter it.
    discrete[:] = 1
    continuous[:] = 42
    weights[:] = 99
    assert binary == struct.pack(
        "<3q9d", 0, 1, 0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 1.0, 2.0, 3.0
    )
    assert BatchCodec(RectangularDomain((), 0)).encode(
        Batch(np.empty((3, 0), dtype=np.int64), np.empty((3, 0)), np.ones(3)),
        3,
        binary=True,
    )["__binary__"] == struct.pack("<3d", 1.0, 1.0, 1.0)


def test_evaluator_and_feedback_callback_arrays_are_independent_and_writable():
    import struct
    import numpy as np
    from unittest.mock import Mock
    from gammaboard_process.runners import _SamplerWorker

    codec = BatchCodec(RectangularDomain((2,), 1))

    binary = struct.pack("<2q2d", 0, 1, 0.25, 0.75)
    first = codec.decode({"nr_samples": 2}, binary)
    second = codec.decode({"nr_samples": 2}, binary)
    for array in (first.xs_discrete, first.xs_continuous):
        assert array.flags.writeable and array.flags.owndata
        array[:] = 0
    np.testing.assert_array_equal(second.xs_discrete, [[0], [1]])
    np.testing.assert_array_equal(second.xs_continuous, [[0.25], [0.75]])
    worker = _SamplerWorker.__new__(_SamplerWorker)
    worker.sampler = Mock()
    payload = struct.pack("<2d", 0.25, 0.75)
    worker.handle("feedback", {"nr_values": 2}, payload)
    retained = worker.sampler.feedback.call_args.args[0]
    retained.unmasked_values[:] = -1
    worker.handle("feedback", {"nr_values": 2}, payload)
    current = worker.sampler.feedback.call_args.args[0]
    assert (
        retained.unmasked_values.flags.writeable
        and retained.unmasked_values.flags.owndata
    )
    np.testing.assert_array_equal(current.values, [0.25, 0.75])


def test_sampler_snapshot_and_partial_pdf_contract():
    from unittest.mock import Mock
    from gammaboard_process.runners import _SamplerWorker

    worker = _SamplerWorker.__new__(_SamplerWorker)
    worker.sampler = Mock()
    worker.codec = BatchCodec(RectangularDomain((), 1))
    worker.sampler_args = {"save_path": "must-not-be-injected"}
    worker.sampler.snapshot.return_value = None
    with pytest.raises(ValueError, match="must not be null"):
        worker.handle("snapshot", {})
    worker.sampler.snapshot.return_value = {}
    assert worker.handle("snapshot", {}) == {"snapshot": {}}
    worker.sampler.pdf.return_value = [1.0, None]
    assert worker.handle(
        "pdf",
        {
            "nr_samples": 2,
            "xs_discrete_row_major": [],
            "xs_continuous_row_major": [0.25, 0.75],
        },
    ) == {"values": [1.0, None]}


def test_observable_outputs_are_unweighted_and_one_per_input(monkeypatch):
    import numpy as np
    from gammaboard_process import EvaluationBatch, Evaluator, EvaluatorDescriptor, RectangularDomain
    from gammaboard_process import runners
    from gammaboard_process.protocol import PROTOCOL

    class ObservableEvaluator(Evaluator):
        def __init__(self, **kwargs):
            pass

        def descriptor(self):
            return EvaluatorDescriptor(RectangularDomain((), 1), ["real", "imag"], observables=True)

        def evaluate(self, discrete, continuous, request):
            assert all(
                a.flags.writeable and a.flags.owndata for a in (discrete, continuous)
            )
            return EvaluationBatch(
                np.column_stack((continuous[:, 0], np.zeros(len(continuous)))),
                [{"histograms": {}} for _ in continuous],
            )

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    worker = runners._EvaluatorWorker(ObservableEvaluator)
    worker.handle(
        "initialize",
        {
            "protocol": PROTOCOL,
            "role": "evaluator",
            "domain": {
                "rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}
            },
            "args": {},
        },
    )
    binary = np.array([0.25, 0.75], dtype="<f8").tobytes()
    result = worker.handle("evaluate", {"nr_samples": 2, "outputs": {"components": ["real", "imag"], "observables": True}}, binary)
    from gammaboard_process.evaluation import EvaluationDecoder, EvaluationRequest

    rows = EvaluationDecoder().decode(
        result, result["__binary__"], EvaluationRequest(["real", "imag"], observables=True), 2
    )
    np.testing.assert_array_equal([v for row in rows for v in row["values"]], [0.25, 0, 0.75, 0])
    assert all(row["observables"] == {"histograms": {}} for row in rows)
    with pytest.raises(ValueError, match="input length"):
        worker.handle("evaluate", {"nr_samples": 2, "outputs": {"components": ["real", "imag"], "observables": True}}, binary + binary)
    original = worker.evaluator.evaluate
    for invalid in ["missing", "aggregate", "nonfinite"]:

        def broken(*args, invalid=invalid):
            result = original(*args)
            if invalid == "missing":
                result.observables.pop()
            elif invalid == "aggregate":
                result.observables[0] = {"histograms": {"x": {"sample_count": 2}}}
            else:
                result.values[0, 0] = np.nan
            return result

        worker.evaluator.evaluate = broken
        with pytest.raises(ValueError):
            worker.handle("evaluate", {"nr_samples": 2, "outputs": {"components": ["real", "imag"], "observables": True}}, binary)


def test_sampler_requires_restoration_at_initialization(monkeypatch):
    from gammaboard_process import runners
    from gammaboard_process.protocol import PROTOCOL

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)

    class Sampler:
        pass

    worker = runners._SamplerWorker(Sampler)
    with pytest.raises(TypeError, match="from_snapshot"):
        worker.handle(
            "initialize",
            {
                "protocol": PROTOCOL,
                "role": "sampler",
                "domain": {
                    "rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}
                },
            },
        )


def test_optional_sampler_hooks_have_defaults_and_unknown_methods_fail(monkeypatch):
    from gammaboard_process import runners

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    worker = runners._SamplerWorker(None)
    worker.sampler = type("Sampler", (), {})()
    assert worker.handle("persisted_output", {}) == {"output": None}
    assert worker.handle("checkpoint_committed", {"snapshot": {}}) == {"ok": True}
    from gammaboard_process import Sampler

    assert Sampler.checkpoint_committed(worker.sampler, snapshot={}) is None
    assert "checkpoint_committed" not in Sampler.__abstractmethods__
    with pytest.raises(ValueError, match="unknown method"):
        worker.handle("no_such_method", {})


# A falsy snapshot is still a snapshot; only null is rejected.
@pytest.mark.parametrize("snapshot", [{"artifact_id": "B", "optional": None}, False])
def test_checkpoint_notification_passes_exact_payload_by_keyword_and_can_repeat(snapshot):
    from gammaboard_process.runners import _SamplerWorker

    received = []

    class Receiver:
        def checkpoint_committed(self, *, snapshot):
            received.append(snapshot)

    worker = _SamplerWorker.__new__(_SamplerWorker)
    worker.sampler = Receiver()
    for _ in range(2):
        assert worker.handle("checkpoint_committed", {"snapshot": snapshot}) == {"ok": True}
    assert received == [snapshot, snapshot]
    for params in [{}, {"snapshot": None}]:
        with pytest.raises(ValueError, match="non-null snapshot"):
            worker.handle("checkpoint_committed", params)


def test_checkpoint_notification_errors_are_reported_without_poisoning_worker():
    from gammaboard_process.runners import _SamplerWorker

    class Receiver:
        def checkpoint_committed(self, *, snapshot):
            raise RuntimeError("cleanup failed")

        def diagnostics(self):
            return {"alive": True}

    worker = _SamplerWorker.__new__(_SamplerWorker)
    worker.sampler = Receiver()
    with pytest.raises(RuntimeError, match="cleanup failed"):
        worker.handle("checkpoint_committed", {"snapshot": {}})
    assert worker.handle("diagnostics", {}) == {"diagnostics": {"alive": True}}


def test_pdf_and_discrete_mass_return_contracts():
    import numpy as np
    from gammaboard_process.runners import _probabilities

    for mass in [False, True]:
        assert _probabilities(None, 3, mass=mass) is None
        assert _probabilities([0.0, None, 1.0], 3, mass=mass) == [0.0, None, 1.0]
        assert _probabilities(np.array([0.25, 0.75]), 2, mass=mass) == [0.25, 0.75]
        assert _probabilities(np.array([None, 0.5], dtype=object), 2, mass=mass) == [None, 0.5]
        for invalid in [[-0.1], [np.nan], [np.inf]]:
            with pytest.raises(ValueError, match="invalid normalized"):
                _probabilities(invalid, 1, mass=mass)
        with pytest.raises(ValueError, match="size mismatch"):
            _probabilities([0.5], 2, mass=mass)
    assert _probabilities([2.0], 1, mass=False) == [2.0]
    with pytest.raises(ValueError, match="invalid normalized"):
        _probabilities([2.0], 1, mass=True)


def test_materializer_and_transform_share_batch_type(monkeypatch):
    from gammaboard_process import Batch, Materializer, BatchTransform, runners
    from gammaboard_process.protocol import PROTOCOL

    class Materialize(Materializer):
        def __init__(self, **kwargs):
            pass

        def materialize_batch(self, latent_batch):
            return Batch([[]], [[latent_batch["x"]]], [2.0])

    class Transform(BatchTransform):
        def __init__(self, **kwargs):
            pass

        def transform_batch(self, discrete, continuous, weights):
            continuous *= 2
            weights *= 3
            return Batch(discrete, continuous, weights)

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)
    materializer = runners._MaterializerWorker(Materialize)
    transform = runners._BatchTransformWorker(Transform)
    for worker, role in [
        (materializer, "materializer"),
        (transform, "batch_transform"),
    ]:
        worker.handle(
            "initialize",
            {
                "protocol": PROTOCOL,
                "role": role,
                "domain": {
                    "rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}
                },
            },
        )
    batch = materializer.handle(
        "materialize_batch", {"nr_samples": 1, "latent_batch": {"x": 0.25}}
    )
    result = transform.handle("transform_batch", {"nr_samples": 1, **batch})
    assert result["xs_continuous_row_major"] == [0.5]
    assert result["weights"] == [6.0]


def test_invalid_evaluator_component_rejects_the_whole_response():
    from gammaboard_process.evaluation import normalize_values

    with pytest.raises(ValueError, match="sample 1, component 'imag'.*non-finite"):
        normalize_values([[1.0, 2.0], [3.0, float("nan")]], 2, ["real", "imag"])


def test_sampler_stage_handoff_is_distinct_from_exact_recovery(monkeypatch):
    from gammaboard_process import runners
    from gammaboard_process.protocol import PROTOCOL

    monkeypatch.setattr(runners, "ProtocolIo", lambda: None)

    class Sampler:
        def __init__(self, **kwargs):
            self.produced = 0
            self.model = kwargs.get("model", 1)

        @classmethod
        def from_snapshot(cls, *, snapshot, **kwargs):
            result = cls(**kwargs)
            result.produced = snapshot["produced"]
            result.model = snapshot["model"]
            return result

        @classmethod
        def from_stage(cls, *, source_state, source_args, **kwargs):
            result = cls(**kwargs)
            result.model = source_state["model"]
            return result

    worker = runners._SamplerWorker(Sampler)
    params = {
        "protocol": PROTOCOL,
        "role": "sampler",
        "domain": {
            "rectangular": {"discrete_cardinalities": [2], "continuous_dims": 1}
        },
        "args": {},
    }
    worker.handle(
        "initialize",
        {
            **params,
            "initialization": {
                "kind": "restore",
                "state": {"model": 7, "produced": 50},
            },
        },
    )
    assert (worker.sampler.model, worker.sampler.produced) == (7, 50)
    worker.handle(
        "initialize",
        {
            **params,
            "initialization": {
                "kind": "from_stage",
                "source_state": {"model": 7, "produced": 50},
                "source_args": {},
            },
        },
    )
    assert (worker.sampler.model, worker.sampler.produced) == (7, 0)
    assert worker.handle("initialize", {**params, "initialization": {"kind": "fresh"}}) == {
        "ok": True, "checkpoint_committed": True,
    }
    assert worker.sampler.produced == 0
    with pytest.raises(ValueError, match="tagged"):
        worker.handle("initialize", params)
    with pytest.raises(ValueError, match="non-null"):
        worker.handle(
            "initialize",
            {**params, "initialization": {"kind": "restore", "state": None}},
        )
