//! Transport-independent evaluator capabilities and per-call requirements.
use super::{Batch, Evaluator, ObservableTrainingProjection, SampleOutput};
use crate::{AccumulatorConfig, EngineError};
use std::num::NonZeroUsize;

pub use gammaboard_process::evaluation::EVALUATION_PROTOCOL;

pub use gammaboard_process::{EvaluationRequest, EvaluatorDescriptor};

/// The request an accumulator needs from an evaluator.
pub fn plan(
    descriptor: &EvaluatorDescriptor,
    accumulator: &AccumulatorConfig,
) -> Result<EvaluationRequest, EngineError> {
    let observables = matches!(accumulator, AccumulatorConfig::Gammaloop);
    let components = if observables {
        // A named training component travels beside the complex estimate.
        let training = descriptor
            .scalar_projection
            .as_ref()
            .and_then(ObservableTrainingProjection::component);
        ["real", "imag"]
            .into_iter()
            .chain(training)
            .map(String::from)
            .collect()
    } else {
        accumulator
            .components()
            .unwrap_or(&["value".into()])
            .to_vec()
    };
    let request = descriptor.request(components, observables);
    canonical_request(descriptor, &request)?;
    Ok(request)
}

/// Check one sample of a single evaluation against what `request` asked for, as
/// every process transport emits.
pub fn validate_sample(
    request: &EvaluationRequest,
    sample: &SampleOutput,
) -> Result<(), EngineError> {
    validate_sample_evaluations(request, sample, NonZeroUsize::MIN)
}

/// [`validate_sample`] for one sample formed from `evaluations` evaluations, which
/// its diagnostics must count exactly; see [`Evaluator::evaluations_per_sample`].
pub fn validate_sample_evaluations(
    request: &EvaluationRequest,
    sample: &SampleOutput,
    evaluations: NonZeroUsize,
) -> Result<(), EngineError> {
    if sample.values.len() != request.components.len()
        || sample.values.iter().any(|v| !v.is_finite())
    {
        return Err(EngineError::eval("invalid evaluation value row"));
    }
    if request.details && sample.evaluation.is_none()
        || request.diagnostics && sample.diagnostics.is_none()
    {
        return Err(EngineError::eval(
            "missing requested evaluation details or diagnostics",
        ));
    }
    #[cfg(feature = "symbolica")]
    if sample.observables.is_some() && sample.observable_sample.is_some() {
        return Err(EngineError::eval("mixed observable representations"));
    }
    #[cfg(feature = "symbolica")]
    if request.observables && sample.observables.is_none() && sample.observable_sample.is_none() {
        return Err(EngineError::eval("missing requested observables"));
    }
    #[cfg(not(feature = "symbolica"))]
    if request.observables {
        return Err(EngineError::eval(
            "observables require the symbolica feature",
        ));
    }
    if let Some(detail) = &sample.evaluation
        && (!detail.integrand_value_re.is_finite()
            || !detail.integrand_value_im.is_finite()
            || detail
                .parameterization_jacobian
                .is_some_and(|v| !v.is_finite()))
    {
        return Err(EngineError::eval("non-finite evaluation details"));
    }
    if let Some(diagnostics) = &sample.diagnostics {
        diagnostics
            .validate_evaluations(evaluations.get())
            .map_err(|e| EngineError::eval(e.to_string()))?;
    }
    Ok(())
}

fn canonical_request(
    descriptor: &EvaluatorDescriptor,
    request: &EvaluationRequest,
) -> Result<EvaluationRequest, EngineError> {
    let mut canonical = request.clone();
    if let Some(projection) = &descriptor.scalar_projection
        && !descriptor.components.iter().any(|c| c == "value")
        && request.components.iter().any(|c| c == "value")
    {
        canonical.components.retain(|c| c != "value");
        let required: &[&str] = match projection.component() {
            Some(name) => &[name],
            None => &["real", "imag"],
        };
        for name in required {
            if !canonical.components.iter().any(|c| c == name) {
                canonical.components.push((*name).into());
            }
        }
    }
    canonical
        .validate(descriptor)
        .map_err(|e| EngineError::invalid_input(e.to_string()))?;
    Ok(canonical)
}

/// Shared task/configuration projection; neither process workers nor native
/// numerical backends apply outer weights or implement their own scalar-task semantics.
/// Sparse observable contributions have their own explicitly weighted contract.
pub fn evaluate_requested<T: Evaluator + ?Sized>(
    evaluator: &mut T,
    batch: &Batch,
    request: &EvaluationRequest,
    emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let descriptor = evaluator.descriptor();
    let canonical = canonical_request(&descriptor, request)?;
    let projection = descriptor.scalar_projection;
    let remap = canonical.components != request.components;
    // Only diagnostics count the evaluations behind a sample.
    let evaluations = if canonical.diagnostics {
        evaluator.evaluations_per_sample()
    } else {
        NonZeroUsize::MIN
    };
    let mut count = 0;
    evaluator.evaluate(batch, &canonical, &mut |mut sample| {
        count += 1;
        if count > batch.len() {
            return Err(EngineError::eval("too many evaluation outputs"));
        }
        validate_sample_evaluations(&canonical, &sample, evaluations)?;
        if remap {
            let at = |name: &str| canonical.components.iter().position(|c| c == name);
            sample.values = request
                .components
                .iter()
                .map(|name| {
                    if name == "value" {
                        // canonical_request added the projection's inputs.
                        let projection = projection.as_ref().expect("validated scalar projection");
                        match projection.component() {
                            Some(component) => sample.values[at(component).unwrap()],
                            None => projection
                                .project(
                                    sample.values[at("real").unwrap()],
                                    sample.values[at("imag").unwrap()],
                                )
                                .expect("complex scalar projection"),
                        }
                    } else {
                        sample.values[at(name).unwrap()]
                    }
                })
                .collect();
        }
        validate_sample_evaluations(request, &sample, evaluations)?;
        emit(sample)
    })?;
    if count != batch.len() {
        return Err(EngineError::eval("missing evaluation outputs"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        rows: usize,
    }
    impl Evaluator for Fixture {
        fn descriptor(&self) -> EvaluatorDescriptor {
            let mut d = EvaluatorDescriptor::complex(
                crate::Domain::continuous(1),
                ObservableTrainingProjection::Real,
            );
            d.details = true;
            d
        }
        fn evaluate(
            &mut self,
            _: &Batch,
            request: &EvaluationRequest,
            emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            for _ in 0..self.rows {
                let mut sample = SampleOutput::values(
                    request
                        .components
                        .iter()
                        .map(|c| if c == "real" { 6. } else { 0. })
                        .collect(),
                );
                if request.details {
                    sample.evaluation = Some(super::super::SampleEvaluation {
                        integrand_value_re: 2.,
                        integrand_value_im: 0.,
                        parameterization_jacobian: Some(3.),
                    });
                }
                emit(sample)?;
            }
            Ok(())
        }
    }
    #[test]
    fn central_projection_does_not_apply_informational_jacobian_again() {
        use crate::{EvalBatchOptions, EvaluatorBatch, Point};
        let batch = Batch::new(vec![Point::new(vec![0.5], vec![], 5.)]);
        let request = EvaluationRequest {
            components: vec!["value".into(), "imag".into()],
            observables: false,
            details: true,
            diagnostics: false,
        };
        evaluate_requested(&mut Fixture { rows: 1 }, &batch, &request, &mut |s| {
            assert_eq!(s.values, vec![6., 0.]);
            assert_eq!(s.evaluation.unwrap().parameterization_jacobian, Some(3.));
            Ok(())
        })
        .unwrap();
        let result = Fixture { rows: 1 }
            .eval_batch(
                &batch,
                &AccumulatorConfig::FullVector {
                    components: vec!["value".into()],
                },
                EvalBatchOptions::default(),
            )
            .unwrap();
        let crate::AccumulatorState::FullVector(state) = result.accumulator else {
            panic!()
        };
        assert_eq!(state.values_row_major, vec![30.]);
        for rows in [0, 2] {
            assert!(
                evaluate_requested(&mut Fixture { rows }, &batch, &request, &mut |_| Ok(()))
                    .is_err()
            );
        }
    }
}
