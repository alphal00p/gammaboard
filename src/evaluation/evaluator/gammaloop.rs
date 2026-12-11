pub use super::gammaloop_config::{
    BinSelector, CombinationProjection, GammaLoopParams, ObservableComponent, TrainingProjection,
};
use crate::core::EngineResultExt;
#[cfg(test)]
use crate::{AccumulatorConfig, AccumulatorState, BatchResult};
use gammalooprs::integrands::process::EvaluationTarget;
use std::{any::Any, panic::AssertUnwindSafe};

use gammaloop_api::state::State;
use gammalooprs::initialisation::initialise;
use gammalooprs::integrands::evaluation::EvaluationResult;
use gammalooprs::integrands::process::{
    GaussianReferenceFunction, MomentumSpaceEvaluationInput, ProcessIntegrand,
};
use gammalooprs::model::Model;
#[cfg(test)]
use gammalooprs::settings::RuntimeSettings;
use gammalooprs::settings::runtime::SamplingSettings;
use gammalooprs::utils::F;
use serde_json::{Value as JsonValue, json};
use symbolica::numerical_integration::Sample;

use crate::{
    Batch, EngineError,
    evaluation::{EvalBatchOptions, Evaluator, GammaLoopAccumulatorState},
};

pub struct GammaLoopEvaluator {
    integrand: ProcessIntegrand,
    model: Model,
    metadata: JsonValue,
    descriptor: crate::EvaluatorDescriptor,
    momentum_space: bool,
    graph_groups: Option<Vec<usize>>,
    reference_gaussian: Option<GaussianReferenceFunction>,
    /// Bound against the saved observable definition identified here.
    observable_components: Vec<(String, super::gammaloop_config::BoundObservableComponent)>,
    observable_definition: Option<crate::evaluation::observables::ObservableDefinitionId>,
}

impl GammaLoopEvaluator {
    fn load_integrand_and_model(
        params: &GammaLoopParams,
    ) -> Result<
        (
            ProcessIntegrand,
            Model,
            std::sync::Arc<super::gammaloop_metadata::Description>,
        ),
        EngineError,
    > {
        let description = super::gammaloop_metadata::inspect(params)?;
        crate::activate_symbolica_oem_license().build_err()?;
        initialise().build_err()?;
        let selection = gammalooprs::processes::ProcessLoadSelection {
            integrand_selectors: vec![
                gammalooprs::processes::ProcessLoadIntegrandSelector::Qualified {
                    process_name: description.integrand.process_name.clone(),
                    integrand_name: description.integrand.integrand_name.clone(),
                },
            ],
            ..Default::default()
        };
        let mut state = State::load_at_revision(
            description.path.clone(),
            &description.integrand.saved_revision,
            Some(&selection),
        )
        .build_err()?;
        state
            .activate_loaded_integrand_backends(false)
            .build_err()?;
        // Selective loading renumbers process IDs; names preserve the saved identity.
        let process =
            gammaloop_api::state::ProcessRef::Name(description.integrand.process_name.clone());
        let (process_id, name) = state
            .find_integrand_ref(Some(&process), Some(&description.integrand.integrand_name))
            .build_err()?;
        let model = state
            .resolve_model_for_integrand(process_id, &name)
            .build_err()?;
        let integrand = state
            .process_list
            .get_integrand_mut(process_id, name)
            .build_err()?;
        *integrand.get_mut_settings() =
            serde_json::from_value(description.integrand.effective_settings.clone()).build_err()?;
        let selected = integrand.get_settings().sampling.selected_graph_names();
        let integrand = integrand
            .clone_with_selected_graph_groups(&model, selected)
            .build_err()?;
        Ok((integrand, model, description))
    }

    #[cfg(test)]
    pub fn resolve_domain_from_params(
        params: GammaLoopParams,
    ) -> Result<crate::Domain, EngineError> {
        Ok(super::gammaloop_metadata::inspect(&params)?.domain.clone())
    }

    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        "unknown panic payload".to_string()
    }

    fn call_external<T, E>(
        label: &str,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, EngineError>
    where
        E: std::fmt::Display,
    {
        // Native integrand code must not leave this thread in flush-to-zero either.
        let _float_environment = crate::utils::float_env::FloatEnvironmentGuard::new(
            &crate::utils::float_env::GAMMALOOP_CALL,
        );
        match std::panic::catch_unwind(AssertUnwindSafe(action)) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(EngineError::eval(format!("{label} failed: {err:#}"))),
            Err(payload) => Err(EngineError::eval(format!(
                "{label} panicked: {}",
                Self::panic_message(payload)
            ))),
        }
    }

    pub fn from_params(params: GammaLoopParams) -> Result<Self, EngineError> {
        match std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<Self, EngineError> {
            let (mut integrand, model, description) = Self::load_integrand_and_model(&params)?;
            let descriptor = description.descriptor(&params)?;
            let observable_components = description.observable_components(&params)?;
            let observable_definition = description
                .integrand
                .observables
                .as_ref()
                .map(|observables| observables.definition.id());
            let reference_gaussian = params
                .reference_gaussian
                .as_ref()
                .map(|reference| reference.for_integrand(&integrand))
                .transpose()
                .build_err()?;
            let mut metadata = description.metadata(&params);
            if let Some(reference) = &reference_gaussian {
                metadata["reference_gaussian"] = json!(reference);
            }
            let graph_groups = (!description.integrand.domain.axes().is_empty()).then(|| {
                description
                    .integrand
                    .domain
                    .branches()
                    .iter()
                    .filter_map(|b| b.evaluation_group.map(|id| id.0))
                    .collect()
            });
            // Native map compilation needs a larger stack, especially in debug
            // builds. Join before returning; evaluation stays on the worker thread.
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("gammaloop-warmup".into())
                    .stack_size(64 * 1024 * 1024)
                    .spawn_scoped(scope, || integrand.warm_up(&model))
                    .build_err()?
                    .join()
                    .map_err(|payload| {
                        EngineError::build(format!(
                            "gammaloop warm-up panicked: {}",
                            Self::panic_message(payload)
                        ))
                    })?
                    .map_err(|err| {
                        EngineError::build(format!("failed to warm up integrand: {err}"))
                    })
            })?;
            Ok(Self {
                integrand,
                model,
                momentum_space: params.momentum_space,
                reference_gaussian,
                metadata,
                descriptor,
                graph_groups,
                observable_components,
                observable_definition,
            })
        })) {
            Ok(result) => result,
            Err(payload) => Err(EngineError::build(format!(
                "gammaloop evaluator initialization panicked: {}",
                Self::panic_message(payload)
            ))),
        }
    }

    fn returned_result_value(result: &EvaluationResult) -> num::Complex<f64> {
        num::Complex::new(result.integrand_result.re.0, result.integrand_result.im.0)
    }

    fn project_result_value(result: &EvaluationResult) -> num::Complex<f64> {
        let mut value = Self::returned_result_value(result);
        if let Some(jac) = result.parameterization_jacobian {
            value *= jac.0;
        }
        value
    }

    fn map_graph_group(&self, mut discrete: Vec<usize>) -> Result<Vec<usize>, EngineError> {
        let Some(graph_groups) = &self.graph_groups else {
            return Ok(discrete);
        };
        let Some(local_group) = discrete.first_mut() else {
            return Err(EngineError::eval(
                "gammaloop graph_groups requires a graph-group discrete coordinate",
            ));
        };
        *local_group = graph_groups.get(*local_group).copied().ok_or_else(|| {
            EngineError::eval(format!(
                "gammaloop graph-group coordinate {} is outside the configured {} groups",
                *local_group,
                graph_groups.len()
            ))
        })?;
        Ok(discrete)
    }

    fn momentum_input(
        &self,
        point: &crate::Point,
    ) -> Result<MomentumSpaceEvaluationInput, EngineError> {
        if !point.continuous.len().is_multiple_of(3) {
            return Err(EngineError::eval(format!(
                "momentum-space evaluation expects point dimension divisible by 3, got {}",
                point.continuous.len()
            )));
        }
        let loop_momenta = point
            .continuous
            .as_chunks::<3>()
            .0
            .iter()
            .map(|coords| gammalooprs::momentum::ThreeMomentum {
                px: F(coords[0]),
                py: F(coords[1]),
                pz: F(coords[2]),
            })
            .collect::<Vec<_>>();
        let discrete_dim = point
            .discrete
            .iter()
            .copied()
            .map(|dim| {
                usize::try_from(dim).map_err(|_| {
                    EngineError::eval(format!("batch has negative discrete index {}", dim))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let discrete_dim = self.map_graph_group(discrete_dim)?;

        let (group_id, orientation, channel_id) = match &self.integrand.get_settings().sampling {
            SamplingSettings::Default(_) | SamplingSettings::MultiChanneling(_) => {
                if !discrete_dim.is_empty() {
                    return Err(EngineError::eval(format!(
                        "integrand does not use discrete graph sampling, but received discrete dimensions {:?}",
                        discrete_dim
                    )));
                }
                (None, None, None)
            }
            SamplingSettings::DiscreteGraphs(_) => {
                let selection = Self::call_external("resolve_discrete_selection", || {
                    self.integrand
                        .resolve_discrete_selection(discrete_dim.as_slice())
                })?;
                (
                    selection.group_id,
                    selection.orientation_id,
                    selection.channel_id,
                )
            }
        };

        Ok(MomentumSpaceEvaluationInput {
            loop_momenta,
            integrator_weight: F(point.total_weight()),
            graph_id: None,
            group_id,
            orientation,
            channel_id,
        })
    }

    fn sampling_point(&self, point: &crate::Point) -> Result<Sample<F<f64>>, EngineError> {
        let cont = point.continuous.iter().map(|&x| F(x)).collect::<Vec<_>>();
        let discrete_dim = point
            .discrete
            .iter()
            .copied()
            .map(|dim| {
                usize::try_from(dim).map_err(|_| {
                    EngineError::eval(format!("batch has negative discrete index {}", dim))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let discrete_dim = self.map_graph_group(discrete_dim)?;
        let expected_dimension = Self::call_external("expected_x_space_dimension", || {
            self.integrand
                .expected_x_space_dimension(discrete_dim.as_slice())
        })?;
        if cont.len() != expected_dimension {
            return Err(EngineError::eval(format!(
                "expected {expected_dimension} x-space coordinates for this selection, got {}",
                cont.len()
            )));
        }
        Ok(havana_sample(
            cont,
            discrete_dim.as_slice(),
            F(point.total_weight()),
        ))
    }

    fn evaluate_native_batch(
        &mut self,
        batch: &Batch,
        components: &[String],
        options: EvalBatchOptions<'_>,
    ) -> Result<Vec<EvaluationResult>, EngineError> {
        if components != ["real", "imag"] && components != ["value"] {
            return Err(EngineError::invalid_input(
                "GammaLoop values require value or real/imag components",
            ));
        }
        options.validate(batch.len(), components)?;
        let mut results = Vec::with_capacity(batch.len());
        for point in batch.points() {
            let result = if self.momentum_space {
                let input = self.momentum_input(point)?;
                Self::call_external("evaluate_momentum_configuration", || {
                    self.integrand
                        .evaluate_momentum_configuration(&self.model, &input, false)
                })?
            } else {
                let sample = self.sampling_point(point)?;
                Self::call_external("evaluate_sample", || match &self.reference_gaussian {
                    // The integration overlay reports its normalized reference
                    // moment in Im. Its configuration forbids native observables.
                    Some(reference) => self
                        .integrand
                        .evaluate_samples_raw(
                            EvaluationTarget::Reference(reference),
                            std::slice::from_ref(&sample),
                            1,
                            false,
                            false,
                            Default::default(),
                        )
                        .map(|mut batch| batch.samples.remove(0)),
                    None => self
                        .integrand
                        .evaluate_samples_raw(
                            EvaluationTarget::Physical(&self.model),
                            std::slice::from_ref(&sample),
                            1,
                            false,
                            false,
                            Default::default(),
                        )
                        .map(|mut batch| batch.samples.remove(0)),
                })?
            };
            let value = Self::project_result_value(&result);
            if !value.re.is_finite() || !value.im.is_finite() {
                return Err(EngineError::eval("non-finite GammaLoop integrand value"));
            }
            results.push(result);
        }
        Ok(results)
    }
}

fn havana_sample(
    cont: Vec<F<f64>>,
    discrete_dimensions: &[usize],
    integrator_weight: F<f64>,
) -> Sample<F<f64>> {
    let mut sample = Sample::Continuous(F(1.0), cont);

    for &discrete_dimension in discrete_dimensions.iter().rev() {
        sample = Sample::Discrete(F(1.0), discrete_dimension, Some(Box::new(sample)));
    }

    set_top_level_sample_weight(&mut sample, integrator_weight);
    sample
}

fn set_top_level_sample_weight(sample: &mut Sample<F<f64>>, integrator_weight: F<f64>) {
    match sample {
        Sample::Continuous(weight, _)
        | Sample::Discrete(weight, _, _)
        | Sample::Uniform(weight, _, _) => *weight = integrator_weight,
    }
}

impl Evaluator for GammaLoopEvaluator {
    fn descriptor(&self) -> crate::EvaluatorDescriptor {
        self.descriptor.clone()
    }
    fn metadata(&self) -> JsonValue {
        self.metadata.clone()
    }
    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &crate::EvaluationRequest,
        emit: &mut dyn FnMut(crate::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        request.validate(&self.descriptor())?;
        enum Output {
            Real,
            Imag,
            Observable(usize),
        }
        let outputs = request
            .components
            .iter()
            .map(|name| match name.as_str() {
                "real" => Ok(Output::Real),
                "imag" => Ok(Output::Imag),
                _ => self
                    .observable_components
                    .iter()
                    .position(|(component, _)| component == name)
                    .map(Output::Observable)
                    .ok_or_else(|| {
                        EngineError::eval(format!("unsupported GammaLoop component {name}"))
                    }),
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Observable components need each draw's events, not its histograms.
        let prepare = request.observables
            || outputs
                .iter()
                .any(|output| matches!(output, Output::Observable(_)));
        let mut observables = if prepare {
            let runtime = Self::call_external("new_observable_accumulator", || {
                self.integrand.new_observable_accumulator()
            })?;
            if !self.observable_components.is_empty()
                && Some(runtime.definition().id()) != self.observable_definition
            {
                return Err(EngineError::eval(
                    "the integrand's observable definition differs from the one its components were bound to",
                ));
            }
            Some(runtime)
        } else {
            None
        };
        for point in batch.points() {
            let results = self.evaluate_native_batch(
                &Batch::new(vec![point.clone()]),
                &["real".into(), "imag".into()],
                EvalBatchOptions::default(),
            )?;
            let result = &results[0];
            let value = Self::project_result_value(result);
            let prepared = observables
                .as_mut()
                .map(|observables| {
                    Self::call_external("prepare_observable_sample", || {
                        observables.prepare_sample(&result.event_groups, &F(point.total_weight()))
                    })
                })
                .transpose()?;
            let mut sample = crate::SampleOutput::values(
                outputs
                    .iter()
                    .map(|output| match output {
                        Output::Real => value.re,
                        Output::Imag => value.im,
                        Output::Observable(index) => self.observable_components[*index].1.value(
                            prepared.as_ref().expect("prepared above"),
                            point.total_weight(),
                        ),
                    })
                    .collect(),
            );
            if request.details {
                sample.evaluation = Some(crate::SampleEvaluation {
                    integrand_value_re: result.integrand_result.re.0,
                    integrand_value_im: result.integrand_result.im.0,
                    parameterization_jacobian: result.parameterization_jacobian.map(|j| j.0),
                });
            }
            if request.diagnostics {
                sample.diagnostics =
                    Some(GammaLoopAccumulatorState::diagnostics_from_evaluation_results(&results));
            }
            if let (true, Some(observables), Some(prepared)) =
                (request.observables, &observables, prepared)
            {
                sample.observable_sample =
                    Some(crate::evaluation::observables::SampleContribution {
                        definition: observables.definition().clone(),
                        sample: prepared,
                    });
            }
            emit(sample)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod acceptance;
#[cfg(test)]
mod tests;
