pub use gammaboard_gammaloop::config::{
    BinSelector, CombinationProjection, GammaLoopParams, ObservableComponent, TrainingProjection,
};

use crate::Domain;
use crate::core::EngineError;
use crate::evaluation::{Batch, Evaluator};

pub struct GammaLoopEvaluator;

impl GammaLoopEvaluator {
    pub fn from_params(_params: GammaLoopParams) -> Result<Self, EngineError> {
        Err(gammaloop_disabled_error())
    }

    pub fn resolve_domain_from_params(_params: GammaLoopParams) -> Result<Domain, EngineError> {
        Err(gammaloop_disabled_error())
    }
}

impl Evaluator for GammaLoopEvaluator {
    fn descriptor(&self) -> crate::EvaluatorDescriptor {
        crate::EvaluatorDescriptor::values(Domain::continuous(0), vec!["value".into()])
    }
    fn evaluate(
        &mut self,
        _: &Batch,
        _: &crate::EvaluationRequest,
        _: &mut dyn FnMut(crate::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        Err(gammaloop_disabled_error())
    }
}

fn gammaloop_disabled_error() -> EngineError {
    EngineError::invalid_input(
        "evaluator.kind = \"gammaloop\" requires a gammaboard build with `--features gammaloop`; \
         this build can run GammaLoop as a process evaluator instead (process_api/examples/rust_gammaloop)",
    )
}
