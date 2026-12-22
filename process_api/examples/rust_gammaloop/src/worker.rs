//! The evaluator as a process-protocol role.
use crate::{GammaLoopEvaluator, GammaLoopParams};
use gammaboard_process::evaluation::Observables;
use gammaboard_process::{
    Batch, Domain, EvaluationBatch, EvaluationRequest, Evaluator, EvaluatorDescriptor, Result,
    ensure,
};
use serde_json::Value;

/// A GammaLoop evaluator configured by the run card's `args`, which are
/// [`GammaLoopParams`] with an absolute `state_folder`.
///
/// Activate the Symbolica license before constructing one.
pub struct Worker {
    evaluator: GammaLoopEvaluator,
}

impl Evaluator for Worker {
    /// GammaLoop's stability checks and precision selection use each point's
    /// total weight, so every request must carry it, not only observable ones;
    /// unit weights would silently change the precision selection.
    const INPUT_WEIGHTS: bool = true;

    fn new(domain: Option<&Domain>, args: Value) -> Result<Self> {
        let params: GammaLoopParams = serde_json::from_value(args)?;
        ensure!(
            params.state_folder.is_absolute(),
            "args.state_folder must be an absolute path on the worker host"
        );
        // Loading compiled integrands must not leave this thread in flush-to-zero.
        let guard = crate::fp::Guard::new("evaluator build");
        let mut evaluator = GammaLoopEvaluator::from_params(params)?;
        drop(guard);
        // Accepted or zeroed NaN or unstable rows also reach the host as plain stderr lines.
        evaluator.set_warning_sink(Box::new(std::io::stderr()));
        let actual = &evaluator.descriptor().domain;
        ensure!(
            domain.is_none_or(|expected| expected == actual),
            "configured domain differs from the GammaLoop domain; use --describe to obtain it: {}",
            serde_json::to_string(actual)?
        );
        Ok(Self { evaluator })
    }

    fn descriptor(&self) -> EvaluatorDescriptor {
        self.evaluator.descriptor().clone()
    }

    fn metadata(&self) -> Value {
        self.evaluator.metadata().clone()
    }

    fn evaluate(&mut self, batch: &Batch, request: &EvaluationRequest) -> Result<EvaluationBatch> {
        let mut values = Vec::with_capacity(batch.len() * request.components.len());
        let mut sample_details = request.details.then(Vec::new);
        let mut sample_diagnostics = request.diagnostics.then(Vec::new);
        let mut definition = None;
        let mut samples = Vec::new();
        let failed = |error: &dyn std::fmt::Display| crate::Error::eval(error.to_string());
        self.evaluator.evaluate(
            batch.rows(),
            &request.components,
            request.observables,
            &mut |point| -> std::result::Result<(), crate::Error> {
                if let Some(rows) = &mut sample_details {
                    rows.push(point.details());
                }
                if let Some(rows) = &mut sample_diagnostics {
                    rows.push(point.diagnostics());
                }
                values.extend(point.values);
                if let Some((shared, sample)) = point.observable {
                    if definition.is_none() {
                        // Every batch must send the same definition JSON.
                        definition = Some(
                            crate::metadata::to_value_without_defaults(shared)
                                .map_err(|e| failed(&e))?,
                        );
                    }
                    samples.push(sample.to_bytes().map_err(|e| failed(&e))?);
                }
                Ok(())
            },
        )?;
        Ok(EvaluationBatch {
            values,
            // An empty batch has no contribution to take the definition from.
            observables: request.observables.then_some(match definition {
                Some(definition) => Observables::Samples {
                    definition,
                    samples,
                },
                None => Observables::Snapshots(Vec::new()),
            }),
            details: sample_details,
            diagnostics: sample_diagnostics,
        })
    }
}
