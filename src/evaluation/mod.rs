pub mod accumulator;
pub mod accumulator_payload;
pub mod contract;
#[cfg(feature = "symbolica")]
pub(crate) mod observable_checkpoint;
#[cfg(feature = "symbolica")]
pub(crate) mod observable_estimates;
#[cfg(feature = "symbolica")]
pub mod observables;
pub mod wire;
pub use contract::{EvaluationRequest, EvaluatorDescriptor, evaluate_requested};
pub(crate) mod batch;
pub(crate) mod evaluator;
#[cfg(feature = "gammaloop")]
pub mod gammaloop_provenance;
pub mod stratification;
pub(crate) mod traits;

pub use accumulator::{
    Accumulator, AccumulatorState, EmptyAccumulatorState, FullAccumulatorProgress,
    FullVectorAccumulatorState, GammaLoopAccumulatorDigest, GammaLoopAccumulatorState,
    GammaLoopDiagnostics, IngestScalar, IngestVector, NamedScalarAccumulator,
    ScalarAccumulatorState, VectorAccumulatorState, extract_accumulator_metric,
    extract_accumulator_metric_with_runtime, relative_error,
};
pub use batch::{
    Batch, BatchError, BatchResult, DiagnosticSample, Point, SampleEvaluation, WeightFactor,
};
pub use evaluator::gammaloop::TrainingProjection as ObservableTrainingProjection;
pub use evaluator::gammaloop::{BinSelector, CombinationProjection, ObservableComponent};
pub use evaluator::{
    BuildReport, GammaLoopParams, NamedAxis, ProcessEvaluatorParams, SymbolicaParams, SymmetryAxis,
    SymmetryMode, SymmetryQuotientParams, SymmetrySphereMap, SymmetryVerificationConfig,
    UnitEvaluatorParams, UnitObservablesParams,
};
mod reduction;
pub use reduction::SampleOutput;
pub use traits::{BatchTransform, EvalBatchOptions, Evaluator, EvaluatorBatch, Materializer};
