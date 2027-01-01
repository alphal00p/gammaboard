use super::{Batch, BatchResult};
use crate::Domain;
use crate::core::{AccumulatorConfig, EngineError};
use crate::sampling::LatentBatch;
use serde_json::{Value as JsonValue, json};

#[derive(Debug, Clone, Copy, Default)]
pub struct EvalBatchOptions<'a> {
    pub require_training_values: bool,
    pub stratification: Option<(&'a crate::core::StratificationPlan, &'a [usize])>,
}

impl EvalBatchOptions<'_> {
    pub fn stratum_assignment(
        &self,
        index: usize,
        values: &[f64],
    ) -> Result<Option<super::batch::StratumPair<'_>>, EngineError> {
        self.stratification
            .map(|(plan, labels)| {
                let requested = *labels
                    .get(index)
                    .ok_or_else(|| EngineError::eval("missing stratum assignment"))?;
                let actual = plan.partition.classify(values)?;
                Ok((
                    plan.partition.prefix(requested),
                    plan.partition.prefix(actual),
                ))
            })
            .transpose()
    }

    pub fn partition_diagnostics(
        &self,
        raw: &[f64],
        width: usize,
    ) -> Result<Option<super::accumulator::PartitionDiagnostics>, EngineError> {
        self.stratification
            .map(|(plan, labels)| {
                if width == 0 || raw.len() != width * labels.len() {
                    return Err(EngineError::eval("partition diagnostic layout mismatch"));
                }
                let mut diagnostics = super::accumulator::PartitionDiagnostics {
                    partition: plan.partition.clone(),
                    attempts: vec![0; plan.partition.centers().len()],
                    matches: vec![0; plan.partition.centers().len()],
                    training_moments: None,
                    feedback_samples: if self.require_training_values {
                        labels.len() as u64
                    } else {
                        0
                    },
                };
                for (&requested, values) in labels.iter().zip(raw.chunks_exact(width)) {
                    diagnostics.attempts[requested] += 1;
                    diagnostics.matches[requested] +=
                        u64::from(plan.partition.classify(values)? == requested);
                }
                diagnostics.validate(labels.len() as i64)?;
                Ok(diagnostics)
            })
            .transpose()
    }

    pub fn feedback(
        &self,
        unmasked_values: Option<Vec<f64>>,
        raw: &[f64],
        width: usize,
    ) -> Result<Option<crate::sampling::Feedback>, EngineError> {
        unmasked_values
            .map(|values| {
                let mut feedback = crate::sampling::Feedback::from(values);
                if let Some((plan, labels)) = self.stratification {
                    if width == 0
                        || raw.len() != labels.len() * width
                        || feedback.len() != labels.len()
                    {
                        return Err(EngineError::eval(
                            "training feedback/stratum sample count mismatch",
                        ));
                    }
                    feedback.strata = Some(crate::sampling::StratumAssignments {
                        prefixes: plan.partition.prefixes().cloned().collect(),
                        requested: labels.to_vec(),
                        actual: raw
                            .chunks_exact(width)
                            .map(|row| plan.partition.classify(row))
                            .collect::<Result<_, _>>()?,
                    });
                }
                feedback.validate().map_err(EngineError::eval)?;
                Ok(feedback)
            })
            .transpose()
    }

    pub fn validate(&self, samples: usize, components: &[String]) -> Result<(), EngineError> {
        if let Some((plan, labels)) = self.stratification {
            plan.validate()?;
            if labels.len() != samples
                || plan.components != components
                || labels.iter().any(|&k| k >= plan.partition.centers().len())
            {
                return Err(EngineError::eval("stratification batch layout mismatch"));
            }
        }
        Ok(())
    }
}

pub trait Evaluator: Send {
    fn descriptor(&self) -> super::EvaluatorDescriptor;
    fn domain(&self) -> Domain {
        self.descriptor().domain
    }
    fn metadata(&self) -> JsonValue {
        json!({})
    }
    fn diagnostics(&mut self) -> JsonValue {
        json!({})
    }

    /// The components that determine all others, which startup checks compare. Only an
    /// evaluator with aliases that are not valid for every value overrides this.
    fn verification_components(&self) -> Vec<String> {
        self.descriptor().components
    }

    /// Whether `"real"` and `"imag"` are the two parts of one complex output, so that
    /// rounding noise in one part scales with the complex modulus, rather than independent
    /// named components. A projection that selects one named component says nothing about
    /// the others, so an evaluator that offers it beside a complex output overrides this.
    fn has_complex_output(&self) -> bool {
        self.descriptor()
            .scalar_projection
            .is_some_and(|projection| projection.component().is_none())
    }

    /// Checks made once, before the first evaluation, that evaluate the evaluator
    /// itself. A build runs them after it has restored the floating-point environment,
    /// which loading native code may change, and discards the evaluator if they fail.
    /// A wrapper also runs those of the evaluator it wraps.
    fn verify_startup(&mut self) -> Result<(), EngineError> {
        Ok(())
    }

    /// The single implementation hook. Components are descriptor names; callers
    /// use evaluate_requested for configuration-level scalar projections.
    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &super::EvaluationRequest,
        emit: &mut dyn FnMut(super::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError>;

    /// Convenience collector, implemented through the same evaluation contract.
    fn eval_values(
        &mut self,
        batch: &Batch,
        components: &[String],
    ) -> Result<Vec<f64>, EngineError> {
        let mut values = Vec::new();
        super::evaluate_requested(
            self,
            batch,
            &super::EvaluationRequest::values(components.to_vec()),
            &mut |sample| {
                values.extend(sample.values);
                Ok(())
            },
        )?;
        if values.len() != batch.len() * components.len() {
            return Err(EngineError::eval("incorrect evaluation result count"));
        }
        Ok(values)
    }
    /// Convenience collector for consumers wanting all available channels.
    fn eval_samples(
        &mut self,
        batch: &Batch,
        components: &[String],
        emit: &mut dyn FnMut(super::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let d = self.descriptor();
        let request = super::EvaluationRequest {
            components: components.to_vec(),
            observables: d.observables,
            details: d.details,
            diagnostics: d.diagnostics,
        };
        super::evaluate_requested(self, batch, &request, emit)
    }
    fn training_projection(&self) -> super::ObservableTrainingProjection {
        self.descriptor()
            .scalar_projection
            .unwrap_or(super::ObservableTrainingProjection::Abs)
    }
}

/// Runtime-owned reduction. The blanket implementation prevents evaluators
/// from overriding weighting, sample accounting, or stratification.
pub trait EvaluatorBatch: Evaluator {
    fn eval_batch(
        &mut self,
        batch: &Batch,
        accumulator: &AccumulatorConfig,
        options: EvalBatchOptions,
    ) -> Result<BatchResult, EngineError>;
}
impl<T: Evaluator + ?Sized> EvaluatorBatch for T {
    fn eval_batch(
        &mut self,
        batch: &Batch,
        accumulator: &AccumulatorConfig,
        options: EvalBatchOptions,
    ) -> Result<BatchResult, EngineError> {
        super::reduction::evaluate_batch(self, batch, accumulator, options)
    }
}

pub trait Materializer: Send {
    fn validate_domain(&self, _domain: &Domain) -> Result<(), EngineError> {
        Ok(())
    }

    fn materialize_batch(&mut self, latent_batch: &LatentBatch) -> Result<Batch, EngineError>;
}

pub trait BatchTransform: Send {
    fn validate_domain(&self, _domain: &Domain) -> Result<(), EngineError> {
        Ok(())
    }

    fn apply(&mut self, batch: Batch) -> Result<Batch, EngineError>;
}
