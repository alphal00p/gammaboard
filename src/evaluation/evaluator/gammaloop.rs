//! The in-process GammaLoop backend: the worker crate's evaluator behind the
//! host's evaluator trait.
pub use super::gammaloop_config::{
    BinSelector, CombinationProjection, GammaLoopParams, ObservableComponent, TrainingProjection,
};
use crate::core::EngineResultExt;
#[cfg(test)]
use crate::{AccumulatorConfig, AccumulatorState, BatchResult};
use crate::{Batch, EngineError, evaluation::Evaluator};
use gammaboard_process::Row;
// The tests below reach these through `use super::*`.
use serde_json::Value as JsonValue;
#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::evaluation::{EvalBatchOptions, GammaLoopAccumulatorState},
    gammaboard_gammaloop::havana_sample,
    gammaloop_api::state::State,
    gammalooprs::initialisation::initialise,
    gammalooprs::integrands::evaluation::EvaluationResult,
    gammalooprs::integrands::process::{
        EvaluationTarget, GaussianReferenceFunction, MomentumSpaceEvaluationInput, ProcessIntegrand,
    },
    gammalooprs::model::Model,
    gammalooprs::settings::RuntimeSettings,
    gammalooprs::settings::runtime::SamplingSettings,
    gammalooprs::utils::F,
    serde_json::json,
    symbolica::numerical_integration::Sample,
};

pub struct GammaLoopEvaluator {
    inner: gammaboard_gammaloop::GammaLoopEvaluator,
    descriptor: crate::EvaluatorDescriptor,
}

impl GammaLoopEvaluator {
    pub fn from_params(mut params: GammaLoopParams) -> Result<Self, EngineError> {
        params.state_folder =
            crate::resources::resolve_resource_path(&params.state_folder).build_err()?;
        crate::activate_symbolica_oem_license().build_err()?;
        let inner = gammaboard_gammaloop::GammaLoopEvaluator::from_params(params)?;
        let descriptor = super::gammaloop_metadata::host_descriptor(inner.descriptor().clone());
        Ok(Self { inner, descriptor })
    }

    #[cfg(test)]
    pub fn resolve_domain_from_params(
        params: GammaLoopParams,
    ) -> Result<crate::Domain, EngineError> {
        Ok(super::gammaloop_metadata::inspect(&params)?.domain.clone())
    }

    #[cfg(test)]
    fn evaluate_native_batch(
        &mut self,
        batch: &Batch,
        components: &[String],
        options: EvalBatchOptions<'_>,
    ) -> Result<Vec<EvaluationResult>, EngineError> {
        options.validate(batch.len(), components)?;
        batch
            .points()
            .iter()
            .map(|point| {
                Ok(self.inner.evaluate_point(&Row {
                    discrete: &point.discrete,
                    continuous: &point.continuous,
                    weight: point.total_weight(),
                })?)
            })
            .collect()
    }

    #[cfg(test)]
    fn project_result_value(result: &EvaluationResult) -> num::Complex<f64> {
        gammaboard_gammaloop::GammaLoopEvaluator::project_result_value(result)
    }

    #[cfg(test)]
    fn call_external<T, E: std::fmt::Display>(
        label: &str,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, EngineError> {
        Ok(gammaboard_gammaloop::GammaLoopEvaluator::call_external(
            label, action,
        )?)
    }
}

impl Evaluator for GammaLoopEvaluator {
    fn descriptor(&self) -> crate::EvaluatorDescriptor {
        self.descriptor.clone()
    }
    fn metadata(&self) -> JsonValue {
        self.inner.metadata().clone()
    }
    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &crate::EvaluationRequest,
        emit: &mut dyn FnMut(crate::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        request.validate(&self.descriptor)?;
        let points = batch.points().iter().map(|point| Row {
            discrete: &point.discrete,
            continuous: &point.continuous,
            weight: point.total_weight(),
        });
        self.inner.evaluate(
            points,
            &request.components,
            request.observables,
            &mut |point| {
                let mut sample = crate::SampleOutput::values(point.values);
                if request.details {
                    let details = gammaboard_gammaloop::details(point.result);
                    sample.evaluation = Some(crate::SampleEvaluation {
                        integrand_value_re: details.integrand_value_re,
                        integrand_value_im: details.integrand_value_im,
                        parameterization_jacobian: details.parameterization_jacobian,
                    });
                }
                if request.diagnostics {
                    sample.diagnostics =
                        Some(gammaboard_gammaloop::diagnostics(point.result).into());
                }
                if let Some((definition, contribution)) = point.observable {
                    sample.observable_sample =
                        Some(crate::evaluation::observables::SampleContribution {
                            definition: definition.clone(),
                            sample: contribution,
                        });
                }
                emit(sample)
            },
        )
    }
}

#[cfg(test)]
mod acceptance;
#[cfg(test)]
mod tests;
