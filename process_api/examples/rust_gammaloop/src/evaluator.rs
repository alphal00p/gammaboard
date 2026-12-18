//! One loaded GammaLoop integrand, evaluated point by point.
use crate::config::{BoundObservableComponent, GammaLoopParams};
use crate::metadata::{self, Description};
use crate::row_failure::{AcceptedFailures, FlaggedRows, RowFailure, WarningSink, locate};
use crate::{Error, ResultExt as _};
use feynkit_observables::{ObservableBundleDefinition, ObservableDefinitionId, ObservableSample};
use gammaboard_process::{EvaluatorDescriptor, Row, SampleDetails, SampleDiagnostics};
use gammaloop_api::state::State;
use gammalooprs::initialisation::initialise;
use gammalooprs::integrands::evaluation::EvaluationResult;
use gammalooprs::integrands::process::{
    EvaluationTarget, GaussianReferenceFunction, MomentumSpaceEvaluationInput, ProcessIntegrand,
};
use gammalooprs::model::Model;
use gammalooprs::settings::runtime::{Precision, SamplingSettings};
use gammalooprs::utils::F;
use serde_json::{Value as JsonValue, json};
use std::{any::Any, panic::AssertUnwindSafe};
use symbolica::numerical_integration::Sample;

pub struct GammaLoopEvaluator {
    integrand: ProcessIntegrand,
    model: Model,
    metadata: JsonValue,
    descriptor: EvaluatorDescriptor,
    momentum_space: bool,
    graph_groups: Option<Vec<usize>>,
    reference_gaussian: Option<GaussianReferenceFunction>,
    /// Bound against the saved observable definition identified here.
    observable_components: Vec<(String, BoundObservableComponent)>,
    observable_definition: Option<ObservableDefinitionId>,
    /// See [`GammaLoopParams::reject_flagged_rows`].
    reject_flagged_rows: bool,
    /// See [`GammaLoopParams::zero_flagged_rows`].
    zero_flagged_rows: bool,
    /// Also receives the accepted- or zeroed-row warnings; see
    /// [`Self::set_warning_sink`].
    warning_sink: Option<Box<WarningSink>>,
}

/// One evaluated point.
pub struct PointOutput<'a> {
    /// The requested components, without the point's weight.
    pub values: Vec<f64>,
    pub result: &'a EvaluationResult,
    /// The weighted sparse contribution and its definition, when requested.
    pub observable: Option<(&'a ObservableBundleDefinition, ObservableSample)>,
    /// Whether [`GammaLoopParams::zero_flagged_rows`] replaced this flagged row:
    /// `values` are zero, `observable` is an empty draw, and [`Self::details`]
    /// reports a zero integrand beside the returned Jacobian. `result` is the
    /// row's own evaluation, which the diagnostics still count.
    pub zeroed: bool,
}

impl<'a> PointOutput<'a> {
    /// The output that [`GammaLoopParams::zero_flagged_rows`] emits for a flagged
    /// `result`: zero for each of the `width` requested components and, with the
    /// observable `definition` of an observable request, an empty draw that
    /// advances the draw count without filling a bin.
    pub(crate) fn zeroed(
        width: usize,
        result: &'a EvaluationResult,
        definition: Option<&'a ObservableBundleDefinition>,
    ) -> Result<Self, Error> {
        let observable = definition
            .map(|definition| {
                ObservableSample::new(definition, Vec::new())
                    .map(|empty| (definition, empty))
                    .map_err(|error| {
                        Error::eval(format!(
                            "failed to prepare an empty observable draw: {error}"
                        ))
                    })
            })
            .transpose()?;
        Ok(Self {
            values: vec![0.0; width],
            result,
            observable,
            zeroed: true,
        })
    }

    /// The raw integrand value and its parameterization Jacobian; zero for a
    /// [zeroed](Self::zeroed) row.
    pub fn details(&self) -> SampleDetails {
        let mut details = details(self.result);
        if self.zeroed {
            details.integrand_value_re = 0.0;
            details.integrand_value_im = 0.0;
        }
        details
    }

    /// Counters and timings of the row's evaluation, flagged rows included.
    pub fn diagnostics(&self) -> SampleDiagnostics {
        diagnostics(self.result)
    }
}

impl GammaLoopEvaluator {
    fn load_integrand_and_model(
        params: &GammaLoopParams,
    ) -> Result<(ProcessIntegrand, Model, std::sync::Arc<Description>), Error> {
        let description = metadata::inspect(params)?;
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

    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        "unknown panic payload".to_string()
    }

    /// Call into GammaLoop: restore the floating-point environment afterwards
    /// and turn panics and errors into evaluation errors.
    pub fn call_external<T, E>(
        label: &str,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, Error>
    where
        E: std::fmt::Display,
    {
        // Native integrand code must not leave this thread in flush-to-zero either.
        let _float_environment = crate::fp::Guard::new("gammaloop call");
        match std::panic::catch_unwind(AssertUnwindSafe(action)) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(Error::eval(format!("{label} failed: {err:#}"))),
            Err(payload) => Err(Error::eval(format!(
                "{label} panicked: {}",
                Self::panic_message(payload)
            ))),
        }
    }

    pub fn from_params(params: GammaLoopParams) -> Result<Self, Error> {
        match std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<Self, Error> {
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
                        Error::build(format!(
                            "gammaloop warm-up panicked: {}",
                            Self::panic_message(payload)
                        ))
                    })?
                    .map_err(|err| Error::build(format!("failed to warm up integrand: {err}")))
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
                reject_flagged_rows: params.reject_flagged_rows,
                zero_flagged_rows: params.zero_flagged_rows,
                warning_sink: None,
            })
        })) {
            Ok(result) => result,
            Err(payload) => Err(Error::build(format!(
                "gammaloop evaluator initialization panicked: {}",
                Self::panic_message(payload)
            ))),
        }
    }

    pub fn returned_result_value(result: &EvaluationResult) -> num::Complex<f64> {
        num::Complex::new(result.integrand_result.re.0, result.integrand_result.im.0)
    }

    /// The integrand value including its parameterization Jacobian.
    pub fn project_result_value(result: &EvaluationResult) -> num::Complex<f64> {
        let mut value = Self::returned_result_value(result);
        if let Some(jac) = result.parameterization_jacobian {
            value *= jac.0;
        }
        value
    }

    fn map_graph_group(&self, mut discrete: Vec<usize>) -> Result<Vec<usize>, Error> {
        let Some(graph_groups) = &self.graph_groups else {
            return Ok(discrete);
        };
        let Some(local_group) = discrete.first_mut() else {
            return Err(Error::eval(
                "gammaloop graph_groups requires a graph-group discrete coordinate",
            ));
        };
        *local_group = graph_groups.get(*local_group).copied().ok_or_else(|| {
            Error::eval(format!(
                "gammaloop graph-group coordinate {} is outside the configured {} groups",
                *local_group,
                graph_groups.len()
            ))
        })?;
        Ok(discrete)
    }

    fn momentum_input(&self, point: &Row<'_>) -> Result<MomentumSpaceEvaluationInput, Error> {
        if !point.continuous.len().is_multiple_of(3) {
            return Err(Error::eval(format!(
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
                usize::try_from(dim)
                    .map_err(|_| Error::eval(format!("batch has negative discrete index {}", dim)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let discrete_dim = self.map_graph_group(discrete_dim)?;

        let (group_id, orientation, channel_id) = match &self.integrand.get_settings().sampling {
            SamplingSettings::Default(_) | SamplingSettings::MultiChanneling(_) => {
                if !discrete_dim.is_empty() {
                    return Err(Error::eval(format!(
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
            integrator_weight: F(point.weight),
            graph_id: None,
            group_id,
            orientation,
            channel_id,
        })
    }

    fn sampling_point(&self, point: &Row<'_>) -> Result<Sample<F<f64>>, Error> {
        let cont = point.continuous.iter().map(|&x| F(x)).collect::<Vec<_>>();
        let discrete_dim = point
            .discrete
            .iter()
            .copied()
            .map(|dim| {
                usize::try_from(dim)
                    .map_err(|_| Error::eval(format!("batch has negative discrete index {}", dim)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let discrete_dim = self.map_graph_group(discrete_dim)?;
        let expected_dimension = Self::call_external("expected_x_space_dimension", || {
            self.integrand
                .expected_x_space_dimension(discrete_dim.as_slice())
        })?;
        if cont.len() != expected_dimension {
            return Err(Error::eval(format!(
                "expected {expected_dimension} x-space coordinates for this selection, got {}",
                cont.len()
            )));
        }
        Ok(havana_sample(
            cont,
            discrete_dim.as_slice(),
            F(point.weight),
        ))
    }

    /// Evaluate one point. Non-finite values are errors.
    pub fn evaluate_point(&mut self, point: &Row<'_>) -> Result<EvaluationResult, Error> {
        let result = self.evaluate_unchecked(point)?;
        let value = Self::project_result_value(&result);
        if !value.re.is_finite() || !value.im.is_finite() {
            return Err(Error::eval("non-finite GammaLoop integrand value"));
        }
        Ok(result)
    }

    /// Copies warnings about accepted or zeroed NaN or unstable rows to `sink` as plain
    /// `WARN …` lines, besides logging them. Failed writes do not interrupt
    /// evaluation.
    pub fn set_warning_sink(&mut self, sink: Box<WarningSink>) {
        self.warning_sink = Some(sink);
    }

    /// GammaLoop's result for one point, unchecked; `evaluate` classifies each row.
    fn evaluate_unchecked(&mut self, point: &Row<'_>) -> Result<EvaluationResult, Error> {
        Ok(if self.momentum_space {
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
        })
    }

    /// The loaded integrand and its model, for direct GammaLoop calls.
    pub fn parts(&mut self) -> (&mut ProcessIntegrand, &Model) {
        (&mut self.integrand, &self.model)
    }

    pub fn descriptor(&self) -> &EvaluatorDescriptor {
        &self.descriptor
    }

    /// Whether every request fails at the first row that GammaLoop flags as NaN
    /// or unstable; see [`GammaLoopParams::reject_flagged_rows`].
    pub fn reject_flagged_rows(&self) -> bool {
        self.reject_flagged_rows
    }

    /// Whether every request replaces a row that GammaLoop flags as NaN or
    /// unstable by zero; see [`GammaLoopParams::zero_flagged_rows`].
    pub fn zero_flagged_rows(&self) -> bool {
        self.zero_flagged_rows
    }

    pub fn metadata(&self) -> &JsonValue {
        &self.metadata
    }

    /// Evaluate `points` in order, handing each result to `emit`.
    ///
    /// `components` are `real`, `imag` or configured observable components.
    /// With `observables`, every output carries the draw's sparse contribution,
    /// already weighted by the point's weight.
    ///
    /// A row that GammaLoop flags as NaN or unstable is replaced by zero in every
    /// request with [`GammaLoopParams::zero_flagged_rows`]. Otherwise it fails a
    /// request for named observable components, or any request with
    /// [`GammaLoopParams::reject_flagged_rows`], and is kept and logged by its row
    /// and input hash in the remaining requests. A nonfinite value always fails. Evaluation errors
    /// of a row carry the same `row=… point_sha256=…` locator.
    pub fn evaluate<'a, E: From<Error>>(
        &mut self,
        points: impl IntoIterator<Item = Row<'a>>,
        components: &[String],
        observables: bool,
        emit: &mut dyn FnMut(PointOutput<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        enum Output {
            Real,
            Imag,
            Observable(usize),
        }
        let outputs = components
            .iter()
            .map(|name| match name.as_str() {
                "real" => Ok(Output::Real),
                "imag" => Ok(Output::Imag),
                _ => self
                    .observable_components
                    .iter()
                    .position(|(component, _)| component == name)
                    .map(Output::Observable)
                    .ok_or_else(|| Error::eval(format!("unsupported GammaLoop component {name}"))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let named_components = outputs
            .iter()
            .any(|output| matches!(output, Output::Observable(_)));
        let flagged = FlaggedRows::new(
            named_components,
            self.reject_flagged_rows,
            self.zero_flagged_rows,
        );
        // Observable components need each draw's events, not its histograms.
        let prepare = observables || named_components;
        let mut accumulator = if prepare {
            let runtime = Self::call_external("new_observable_accumulator", || {
                self.integrand.new_observable_accumulator()
            })?;
            if !self.observable_components.is_empty()
                && Some(runtime.definition().id()) != self.observable_definition
            {
                return Err(Error::eval(
                    "the integrand's observable definition differs from the one its components were bound to",
                )
                .into());
            }
            Some(runtime)
        } else {
            None
        };
        let mut accepted_failures = AcceptedFailures::new(flagged);
        for (row, point) in points.into_iter().enumerate() {
            let result = self
                .evaluate_unchecked(&point)
                .map_err(|error| locate(error, row, &point))?;
            let value = Self::project_result_value(&result);
            // Valid rows only pay for this classification; it precedes observable preparation.
            if let Some(failure) = RowFailure::of(&result, value) {
                if let Some(error) = failure.rejection(flagged, row, &point) {
                    return Err(error.into());
                }
                accepted_failures.record(failure, row, &point, self.warning_sink.as_deref_mut());
                if flagged == FlaggedRows::Zero {
                    // Never prepare the flagged result: an unstable row may still
                    // carry inaccurate events and smooth bins. An empty draw
                    // advances the draw count without filling a bin.
                    let definition = accumulator
                        .as_ref()
                        .filter(|_| observables)
                        .map(|accumulator| accumulator.definition());
                    emit(
                        PointOutput::zeroed(outputs.len(), &result, definition)
                            .map_err(|error| locate(error, row, &point))?,
                    )?;
                    continue;
                }
            }
            let prepared = accumulator
                .as_mut()
                .map(|accumulator| {
                    // Fills the smooth-reference observable from its bins and
                    // sums Quad/Arb results at their evaluation precision.
                    Self::call_external("prepare_observable_sample", || {
                        result.prepare_observable_sample(accumulator, &F(point.weight))
                    })
                })
                .transpose()
                .map_err(|error| locate(error, row, &point))?;
            let values = outputs
                .iter()
                .map(|output| match output {
                    Output::Real => Ok(value.re),
                    Output::Imag => Ok(value.im),
                    Output::Observable(index) => self.observable_components[*index]
                        .1
                        .value(prepared.as_ref().expect("prepared above"), point.weight),
                })
                .collect::<Result<Vec<_>, Error>>()
                .map_err(|error| locate(error, row, &point))?;
            emit(PointOutput {
                values,
                result: &result,
                observable: match (observables, &accumulator, prepared) {
                    (true, Some(accumulator), Some(sample)) => {
                        Some((accumulator.definition(), sample))
                    }
                    _ => None,
                },
                zeroed: false,
            })?;
        }
        accepted_failures.finish(self.warning_sink.as_deref_mut());
        Ok(())
    }
}

/// The nested Havana sample of one point, carrying its weight at the top level.
pub fn havana_sample(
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

/// The raw integrand value and its parameterization Jacobian.
pub fn details(result: &EvaluationResult) -> SampleDetails {
    SampleDetails {
        integrand_value_re: result.integrand_result.re.0,
        integrand_value_im: result.integrand_result.im.0,
        parameterization_jacobian: result.parameterization_jacobian.map(|j| j.0),
    }
}

/// Counters and timings of one evaluation.
pub fn diagnostics(result: &EvaluationResult) -> SampleDiagnostics {
    let metadata = &result.evaluation_metadata;
    let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1000.0;
    let stability = metadata.stability_results.last();
    let precision = stability.map_or(Precision::Double, |entry| entry.precision);
    SampleDiagnostics {
        count_total: 1,
        count_double_precision: i64::from(precision == Precision::Double),
        count_quad_precision: i64::from(precision == Precision::Quad),
        count_arb_precision: i64::from(precision == Precision::Arb),
        count_nan: i64::from(metadata.is_nan),
        count_nan_or_unstable: i64::from(crate::is_nan_or_unstable(result)),
        count_loop_momenta_escalated: i64::from(metadata.loop_momenta_escalation.is_some()),
        total_generated_events: metadata.generated_event_count as i64,
        total_accepted_events: metadata.accepted_event_count as i64,
        total_eval_time_ms: ms(metadata.total_timing),
        total_integrand_eval_time_ms: ms(metadata.integrand_evaluation_time),
        total_evaluator_eval_time_ms: ms(metadata.evaluator_evaluation_time),
        total_parameterization_time_ms: ms(metadata.parameterization_time),
        total_event_processing_time_ms: ms(metadata.event_processing_time),
        total_canonical_sampling_preparation_time_ms: Some(ms(
            metadata.canonical_sampling_preparation_time
        )),
        total_canonical_physical_preparation_time_ms: Some(ms(
            metadata.canonical_physical_preparation_time
        )),
    }
}
