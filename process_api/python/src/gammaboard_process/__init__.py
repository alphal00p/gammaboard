from importlib import import_module

try:
    import_module("._native", __name__)
except ImportError as error:
    raise ImportError(
        "gammaboard_process needs its compiled module, which is built on installation: "
        "run `python -m pip install ./process_api/python`, or with `-e` when the package "
        "is imported from a source checkout (PYTHONPATH=process_api/python/src)"
    ) from error

from .domain import (
    Domain,
    RectangularDomain,
    DiscreteDomain,
    DomainBranch,
    DiscreteAxisRole,
)
from .feedback import Feedback, StratumAssignments
from .abc import BatchTransform, Evaluator, Materializer, Sampler
from .batches import Batch, GenerationStatus, SampleBatch
from .evaluation import EvaluatorDescriptor, EvaluationRequest, EvaluationBatch, ObservableContribution
from .log import log
from .runners import run_batch_transform, run_evaluator, run_materializer, run_sampler

__all__ = [
    "Domain",
    "RectangularDomain",
    "DiscreteDomain",
    "DomainBranch",
    "DiscreteAxisRole",
    "Feedback",
    "StratumAssignments",
    "GenerationStatus",
    "Batch",
    "BatchTransform",
    "Evaluator",
    "EvaluatorDescriptor",
    "EvaluationRequest",
    "EvaluationBatch",
    "ObservableContribution",
    "Materializer",
    "SampleBatch",
    "Sampler",
    "log",
    "run_batch_transform",
    "run_evaluator",
    "run_materializer",
    "run_sampler",
]
