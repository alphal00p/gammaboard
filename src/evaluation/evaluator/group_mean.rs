//! Host-side mean over atomic groups of correlated views of one draw.
//!
//! An outer draw packs `views` contiguous child points of `d` continuous
//! coordinates, `n·d` in total, with total weight `W`. The child evaluates every
//! view as a point of total weight `W/n`, and the group emits one sample whose
//! components are the compensated means of the views' unweighted components. The
//! host therefore weights each draw by `W` exactly once and counts one independent
//! sample, for every estimator and batch split. Sparse FeynKit contributions already
//! include each view's weight `W/n` and are assembled into one draw with
//! `combine_same_draw`. See `docs/group-mean.md`.

use crate::Domain;
use crate::core::{EngineError, EvaluatorConfig};
#[cfg(feature = "symbolica")]
use crate::evaluation::observables::{SampleContribution, observable_error};
use crate::evaluation::{
    Batch, CombinationProjection, EvaluationRequest, Evaluator, EvaluatorDescriptor,
    GammaLoopDiagnostics, Point, SampleEvaluation, SampleOutput, WeightFactor, evaluate_requested,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::mem;
use std::num::NonZeroUsize;

/// Label of the factor giving each view its share `1/n` of the draw's weight.
const VIEW_SHARE: &str = "group_view_share";

/// `kind = "group_mean"`: an ordinary `child` evaluator applied to `views`
/// contiguous, correlated views of each draw, whose components are averaged.
///
/// Construction rejects nested groups and child components that are nonlinear
/// functions of a whole draw, which a per-view mean cannot reproduce.
///
/// ```
/// use gammaboard::{Domain, EvaluatorConfig};
///
/// let config: EvaluatorConfig = toml::from_str(
///     "kind = 'group_mean'\nviews = 2\nchild = { kind = 'unit', continuous_dims = 3 }",
/// )?;
/// assert_eq!(config.kind_str(), "group_mean");
/// assert_eq!(config.resolve_domain()?, Domain::continuous(6));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "GroupMeanInput")]
pub struct GroupMeanParams {
    views: NonZeroUsize,
    child: Box<EvaluatorConfig>,
}

/// Unvalidated configuration; see [`GroupMeanParams::new`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupMeanInput {
    views: usize,
    child: Box<EvaluatorConfig>,
}

impl TryFrom<GroupMeanInput> for GroupMeanParams {
    type Error = EngineError;

    fn try_from(input: GroupMeanInput) -> Result<Self, Self::Error> {
        let views = NonZeroUsize::new(input.views).ok_or_else(|| {
            EngineError::invalid_input("group_mean views must be a positive integer")
        })?;
        Self::new(views, *input.child)
    }
}

impl GroupMeanParams {
    /// Groups `views` contiguous views of `child`; see the type-level example.
    ///
    /// # Errors
    /// Rejects a nested `group_mean` and GammaLoop observable components with a
    /// nonlinear projection: a draw's projection applies to its combination, the
    /// mean of its views' combinations, not to each view.
    pub fn new(views: NonZeroUsize, child: EvaluatorConfig) -> Result<Self, EngineError> {
        match &child {
            EvaluatorConfig::GroupMean { .. } => {
                return Err(EngineError::invalid_input(
                    "group_mean cannot wrap another group_mean; one group with the product of \
                     both view counts has the same contiguous layout",
                ));
            }
            EvaluatorConfig::Gammaloop { params } => {
                if let Some((name, component)) = params
                    .observable_components
                    .iter()
                    .find(|(_, component)| component.projection != CombinationProjection::Real)
                {
                    return Err(EngineError::invalid_input(format!(
                        "group_mean cannot average observable component '{name}' view by view: \
                         its {:?} projection applies to the whole draw's combination; \
                         configure projection = \"real\"",
                        component.projection
                    )));
                }
            }
            EvaluatorConfig::Unit { .. }
            | EvaluatorConfig::Symbolica { .. }
            | EvaluatorConfig::ProcessEvaluator { .. } => {}
        }
        Ok(Self {
            views,
            child: Box::new(child),
        })
    }

    /// Number of views per draw.
    pub fn views(&self) -> NonZeroUsize {
        self.views
    }

    /// The evaluator applied to every view.
    pub fn child(&self) -> &EvaluatorConfig {
        &self.child
    }

    /// The packed domain of a child with domain `child`.
    pub(crate) fn domain(&self, child: &Domain) -> Result<Domain, EngineError> {
        GroupMeanEvaluator::packed_domain(self.views, child)
    }

    /// One view's domain within a packed `domain`.
    pub(crate) fn view_domain(&self, domain: &Domain) -> Result<Domain, EngineError> {
        GroupMeanEvaluator::view_domain(self.views, domain)
    }

    /// The child's capabilities over the packed domain.
    pub(crate) fn descriptor(
        &self,
        child: EvaluatorDescriptor,
    ) -> Result<EvaluatorDescriptor, EngineError> {
        GroupMeanEvaluator::packed_descriptor(self.views, child)
    }

    /// The child's metadata, nested so that it cannot describe the packed domain.
    pub(crate) fn metadata(&self, child: JsonValue) -> JsonValue {
        GroupMeanEvaluator::packed_metadata(self.views, child)
    }

    /// See [`EvaluatorConfig::set_gammaloop_state_folder`]. Only the folder
    /// changes, so the child stays a valid group member.
    pub(crate) fn set_gammaloop_state_folder(&mut self, folder: std::path::PathBuf) -> bool {
        self.child.set_gammaloop_state_folder(folder)
    }

    /// Caches a process child's discovery; see [`EvaluatorConfig::discover`].
    pub(crate) fn discover(&mut self) -> Result<EvaluatorDescriptor, EngineError> {
        let child = self.child.discover()?;
        self.descriptor(child)
    }
}

/// Evaluates the views of every packed draw with the child and emits their mean.
pub(crate) struct GroupMeanEvaluator {
    views: NonZeroUsize,
    view_dims: usize,
    evaluations: NonZeroUsize,
    descriptor: EvaluatorDescriptor,
    child: Box<dyn Evaluator>,
}

impl GroupMeanEvaluator {
    /// Only [`EvaluatorConfig::build_native`] calls this, inside the build's one
    /// floating-point observation: building the child with its own observation
    /// would restore and discard what loading it changed.
    pub(crate) fn new(params: &GroupMeanParams) -> Result<Self, EngineError> {
        Self::with_child(params.views, params.child.build_native()?)
    }

    fn with_child(views: NonZeroUsize, child: Box<dyn Evaluator>) -> Result<Self, EngineError> {
        let child_descriptor = child.descriptor();
        let view_dims = Self::view_dims(&child_descriptor.domain)?;
        let descriptor = Self::packed_descriptor(views, child_descriptor)?;
        let evaluations = views
            .checked_mul(child.evaluations_per_sample())
            .ok_or_else(|| EngineError::build("group_mean evaluation count overflows"))?;
        Ok(Self {
            views,
            view_dims,
            evaluations,
            descriptor,
            child,
        })
    }

    /// Coordinates of one view. Views are contiguous continuous blocks, so the
    /// child's and the packed domains must be purely continuous and nonempty.
    fn view_dims(domain: &Domain) -> Result<usize, EngineError> {
        match domain {
            Domain::Rectangular {
                strata_dims: 0,
                discrete_cardinalities,
                continuous_dims,
            } if discrete_cardinalities.is_empty() && *continuous_dims > 0 => Ok(*continuous_dims),
            _ => Err(EngineError::invalid_input(format!(
                "group_mean views need a purely continuous domain with at least one coordinate, \
                 got {domain:?}"
            ))),
        }
    }

    fn packed_domain(views: NonZeroUsize, child: &Domain) -> Result<Domain, EngineError> {
        Self::view_dims(child)?
            .checked_mul(views.get())
            .map(Domain::continuous)
            .ok_or_else(|| EngineError::invalid_input("group_mean dimension overflows"))
    }

    fn view_domain(views: NonZeroUsize, domain: &Domain) -> Result<Domain, EngineError> {
        let dims = Self::view_dims(domain)?;
        if !dims.is_multiple_of(views.get()) {
            return Err(EngineError::invalid_input(format!(
                "a group_mean domain of {dims} coordinates does not split into {views} views"
            )));
        }
        Ok(Domain::continuous(dims / views))
    }

    fn packed_descriptor(
        views: NonZeroUsize,
        child: EvaluatorDescriptor,
    ) -> Result<EvaluatorDescriptor, EngineError> {
        let descriptor = EvaluatorDescriptor {
            domain: Self::packed_domain(views, &child.domain)?,
            ..child
        };
        descriptor.validate().map_err(EngineError::build)?;
        Ok(descriptor)
    }

    fn packed_metadata(views: NonZeroUsize, child: JsonValue) -> JsonValue {
        json!({"kind": "group_mean", "views": views, "child": child})
    }

    /// Splits every packed draw into its views. A view keeps the draw's weight
    /// factors and adds the share `1/n`, so its total weight is `W/n`: native
    /// stability checks and sparse observable fills see the view's true share.
    fn view_batch(&self, batch: &Batch) -> Result<Batch, EngineError> {
        let views = self.views.get();
        let width = self.view_dims * views;
        let fraction = 1.0 / views as f64;
        let share = WeightFactor::new(VIEW_SHARE, fraction);
        let mut points = Vec::with_capacity(batch.len() * views);
        for (index, point) in batch.points().iter().enumerate() {
            if !point.discrete.is_empty() || point.continuous.len() != width {
                return Err(EngineError::eval(format!(
                    "group_mean sample {index} has {} continuous and {} discrete coordinates; \
                     {views} views of {} need {width} continuous coordinates only",
                    point.continuous.len(),
                    point.discrete.len(),
                    self.view_dims
                )));
            }
            // Losing a nonzero share here would zero the observable contribution
            // while leaving the outer scalar weight intact.
            let weight = point.total_weight();
            if !weight.is_finite() || (weight != 0.0 && weight * fraction == 0.0) {
                return Err(EngineError::eval(format!(
                    "group_mean draw {index} has an unrepresentable view weight"
                )));
            }
            for view in point.continuous.chunks_exact(self.view_dims) {
                let mut weight_factors = point.weight_factors.clone();
                weight_factors.push(share.clone());
                points.push(Point {
                    continuous: view.to_vec(),
                    discrete: Vec::new(),
                    weight_factors,
                });
            }
        }
        Ok(Batch::new(points))
    }
}

impl Evaluator for GroupMeanEvaluator {
    fn descriptor(&self) -> EvaluatorDescriptor {
        self.descriptor.clone()
    }

    fn metadata(&self) -> JsonValue {
        Self::packed_metadata(self.views, self.child.metadata())
    }

    fn diagnostics(&mut self) -> JsonValue {
        self.child.diagnostics()
    }

    fn evaluations_per_sample(&self) -> NonZeroUsize {
        self.evaluations
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        // The shared descriptor rejects a synthetic `value`, so the child is never
        // asked for per-view projections: the host projects the group mean instead.
        request
            .validate(&self.descriptor)
            .map_err(EngineError::invalid_input)?;
        let views = self.view_batch(batch)?;
        let mut group = ViewMean::new(request, self.views);
        // Some evaluators return a finite placeholder for an invalid value.
        // Keeping the other views could expose an arbitrarily large residual.
        // Check every view even on values-only requests. Only forward counters
        // if the outer caller requested them.
        let mut inner = request.clone();
        inner.diagnostics = self.descriptor.diagnostics;
        let mut draw = 0;
        evaluate_requested(self.child.as_mut(), &views, &inner, &mut |view| {
            if let Some(d) = &view.diagnostics
                && (d.count_nan > 0 || d.count_nan_or_unstable > 0)
            {
                return Err(EngineError::eval(format!(
                    "group_mean draw {draw} view {} is nonfinite or unstable",
                    group.received
                )));
            }
            if let Some(sample) = group.add(view)? {
                emit(sample)?;
                draw += 1;
            }
            Ok(())
        })
    }
}

/// The validated views of the draw being assembled.
struct ViewMean {
    views: usize,
    width: usize,
    received: usize,
    /// Row-major unweighted components of the received views.
    values: Vec<f64>,
    /// Each view's integrand value including its parameterization Jacobian.
    details: Option<Vec<f64>>,
    diagnostics: Option<GammaLoopDiagnostics>,
    #[cfg(feature = "symbolica")]
    observables: Option<Vec<SampleContribution>>,
}

impl ViewMean {
    fn new(request: &EvaluationRequest, views: NonZeroUsize) -> Self {
        let views = views.get();
        let width = request.components.len();
        Self {
            views,
            width,
            received: 0,
            values: Vec::with_capacity(views * width),
            details: request.details.then(|| Vec::with_capacity(2 * views)),
            diagnostics: request.diagnostics.then(GammaLoopDiagnostics::default),
            #[cfg(feature = "symbolica")]
            observables: request.observables.then(|| Vec::with_capacity(views)),
        }
    }

    /// Records one view, already validated against the request, and returns the
    /// group's sample after its last view.
    fn add(&mut self, view: SampleOutput) -> Result<Option<SampleOutput>, EngineError> {
        self.values.extend_from_slice(&view.values);
        if let Some(details) = &mut self.details {
            let detail = view
                .evaluation
                .ok_or_else(|| EngineError::eval("group_mean view lacks requested details"))?;
            let jacobian = detail.parameterization_jacobian.unwrap_or(1.0);
            details.extend([
                detail.integrand_value_re * jacobian,
                detail.integrand_value_im * jacobian,
            ]);
        }
        if let Some(diagnostics) = &mut self.diagnostics {
            // Timings and precision counts refer to the underlying evaluations.
            diagnostics.merge_in_place(
                view.diagnostics
                    .ok_or_else(|| {
                        EngineError::eval("group_mean view lacks requested diagnostics")
                    })?
                    .into(),
            );
        }
        #[cfg(feature = "symbolica")]
        if let Some(contributions) = &mut self.observables {
            if view.observables.is_some() {
                return Err(EngineError::eval(
                    "group_mean combines sparse observable contributions only; the child \
                     emitted an unweighted per-draw snapshot bundle",
                ));
            }
            let contribution = view
                .observable_sample
                .ok_or_else(|| EngineError::eval("group_mean view lacks requested observables"))?;
            // FeynKit omits invalid fills and increments this counter. A
            // subtotal with missing entries can break a cancellation even
            // when the view's scalar value is finite.
            if let Some(histogram) = contribution
                .sample
                .histograms()
                .iter()
                .find(|h| h.statistics.nan_value_count != 0)
            {
                return Err(EngineError::eval(format!(
                    "group_mean view {} histogram {} dropped {} invalid fills",
                    self.received, histogram.observable_index, histogram.statistics.nan_value_count
                )));
            }
            contributions.push(contribution);
        }
        self.received += 1;
        if self.received < self.views {
            return Ok(None);
        }
        self.finish().map(Some)
    }

    fn finish(&mut self) -> Result<SampleOutput, EngineError> {
        let mut sample = SampleOutput::values(
            (0..self.width)
                .map(|column| Self::mean(&self.values, self.width, column))
                .collect(),
        );
        if let Some(details) = &mut self.details {
            // Views carry their own Jacobians; the packed draw has none of its own.
            sample.evaluation = Some(SampleEvaluation {
                integrand_value_re: Self::mean(details, 2, 0),
                integrand_value_im: Self::mean(details, 2, 1),
                parameterization_jacobian: None,
            });
            details.clear();
        }
        sample.diagnostics = self.diagnostics.as_mut().map(mem::take).map(Into::into);
        #[cfg(feature = "symbolica")]
        if let Some(contributions) = &mut self.observables {
            let parts = mem::take(contributions);
            let definition = parts
                .first()
                .map(|part| part.definition.clone())
                .ok_or_else(|| EngineError::eval("group_mean draw has no observable views"))?;
            // Each view is weighted by W/n; the assembled draw counts once.
            let combined = definition
                .combine_same_draw(parts.iter().map(|part| &part.sample))
                .map_err(observable_error)?;
            sample.observable_sample = Some(SampleContribution {
                definition,
                sample: combined,
            });
        }
        self.values.clear();
        self.received = 0;
        Ok(sample)
    }

    /// Neumaier-compensated mean of one column, so that cancelling views keep
    /// their small remainder. If partial sums overflow, a power-of-two prescale
    /// leaves room for every term, as for FeynKit's cluster means.
    fn mean(rows: &[f64], width: usize, column: usize) -> f64 {
        let entries = || rows.iter().skip(column).step_by(width).copied();
        let sum = |scale: f64| {
            let (mut total, mut correction) = (0.0_f64, 0.0_f64);
            for value in entries() {
                let value = value / scale;
                let next = total + value;
                correction += if total.abs() >= value.abs() {
                    (total - next) + value
                } else {
                    (value - next) + total
                };
                total = next;
            }
            total + correction
        };
        let count = rows.len() / width;
        let total = sum(1.0);
        if total.is_finite() {
            total / count as f64
        } else {
            let scale = count.next_power_of_two() as f64;
            sum(scale) * (scale / count as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{AccumulatorConfig, TrainingProjection};
    use crate::evaluation::{
        AccumulatorState, EvalBatchOptions, EvaluatorBatch, ObservableTrainingProjection,
        ScalarAccumulatorState,
    };
    use std::slice;

    /// `real = 2x − 1` is odd and `imag = x² − x` even under `x → 1 − x`;
    /// `weight` reports the view's total weight. Details split each value into an
    /// integrand and a Jacobian of two. Views with `x > 1/2` use higher precision.
    struct Views {
        count_total: i64,
    }

    fn views() -> Views {
        Views { count_total: 1 }
    }

    impl Evaluator for Views {
        fn descriptor(&self) -> EvaluatorDescriptor {
            let mut descriptor = EvaluatorDescriptor::complex(
                Domain::continuous(1),
                ObservableTrainingProjection::Abs,
            );
            descriptor.components.push("weight".into());
            descriptor.details = true;
            descriptor.diagnostics = true;
            descriptor
        }

        fn evaluate(
            &mut self,
            batch: &Batch,
            request: &EvaluationRequest,
            emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            for point in batch.points() {
                let x = point.continuous[0];
                let mut sample = SampleOutput::values(
                    request
                        .components
                        .iter()
                        .map(|name| match name.as_str() {
                            "real" => 2.0 * x - 1.0,
                            "imag" => x * x - x,
                            "weight" => point.total_weight(),
                            _ => unreachable!("validated request"),
                        })
                        .collect(),
                );
                if request.details {
                    sample.evaluation = Some(SampleEvaluation {
                        integrand_value_re: x - 0.5,
                        integrand_value_im: (x * x - x) / 2.0,
                        parameterization_jacobian: Some(2.0),
                    });
                }
                if request.diagnostics {
                    sample.diagnostics = Some(
                        GammaLoopDiagnostics {
                            count_total: self.count_total,
                            count_quad_precision: i64::from(x > 0.5),
                            count_double_precision: i64::from(x <= 0.5),
                            total_eval_time_ms: 1.0,
                            total_generated_events: 2,
                            total_accepted_events: 1,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
                emit(sample)?;
            }
            Ok(())
        }
    }

    fn group(views: usize, child: impl Evaluator + 'static) -> GroupMeanEvaluator {
        GroupMeanEvaluator::with_child(NonZeroUsize::new(views).unwrap(), Box::new(child)).unwrap()
    }

    fn draws(views: &[&[f64]], weights: &[f64]) -> Batch {
        views
            .iter()
            .zip(weights)
            .map(|(coordinates, &weight)| Point::new(coordinates.to_vec(), vec![], weight))
            .collect()
    }

    fn component(state: &AccumulatorState, name: &str) -> ScalarAccumulatorState {
        let AccumulatorState::Vector(state) = state else {
            panic!("vector accumulator")
        };
        state.component(name).unwrap().state.clone()
    }

    #[test]
    fn configuration_roundtrips_and_forwards_the_child() {
        let config: EvaluatorConfig = toml::from_str(
            r#"
kind = "group_mean"
views = 3

[child]
kind = "unit"
continuous_dims = 2
"#,
        )
        .unwrap();
        let EvaluatorConfig::GroupMean { params } = &config else {
            panic!("group_mean configuration")
        };
        assert_eq!(params.views().get(), 3);
        assert_eq!(params.child().kind_str(), "unit");
        assert_eq!(config.kind_str(), "group_mean");
        let stored = serde_json::to_value(&config).unwrap();
        assert_eq!(stored["kind"], "group_mean");
        assert_eq!(stored["views"], 3);
        assert_eq!(stored["child"]["kind"], "unit");
        assert_eq!(
            serde_json::from_value::<EvaluatorConfig>(stored).unwrap(),
            config
        );
        assert!(!config.needs_discovery());
        assert_eq!(config.resolve_domain().unwrap(), Domain::continuous(6));
        let evaluator = config.build().unwrap();
        let child = params.child().build().unwrap();
        assert_eq!(evaluator.domain(), Domain::continuous(6));
        assert_eq!(evaluator.evaluations_per_sample().get(), 3);
        assert_eq!(
            evaluator.descriptor().components,
            child.descriptor().components
        );
        assert_eq!(config.resolve_descriptor().unwrap(), evaluator.descriptor());
        assert_eq!(
            config.descriptor_for_domain(Domain::continuous(6)).unwrap(),
            evaluator.descriptor()
        );
        let metadata = config.resolve_metadata().unwrap();
        assert_eq!(metadata, evaluator.metadata());
        assert_eq!(
            metadata,
            json!({"kind": "group_mean", "views": 3, "child": child.metadata()})
        );
        config
            .validate_accumulator_config(&AccumulatorConfig::scalar(), &Domain::continuous(6))
            .unwrap();
    }

    #[test]
    fn invalid_configurations_fail_explicitly() {
        let unit = "child = { kind = 'unit', continuous_dims = 1 }";
        for (card, message) in [
            (format!("views = 0\n{unit}"), "positive integer"),
            (format!("views = 2\nstride = 1\n{unit}"), "unknown field"),
            ("views = 2".into(), "child"),
            (
                "views = 2\nchild = { kind = 'group_mean', views = 2, \
                 child = { kind = 'unit', continuous_dims = 1 } }"
                    .into(),
                "cannot wrap another group_mean",
            ),
            (
                "views = 2\nchild = { kind = 'gammaloop', state_folder = '/missing', \
                 observable_components = { afb = { observable = 'b', bins = [[0, 1.0]], \
                 projection = 'abs_sq' } } }"
                    .into(),
                "whole draw's combination",
            ),
        ] {
            let error = toml::from_str::<EvaluatorConfig>(&format!("kind = 'group_mean'\n{card}"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{error}");
        }
        // Linear observable components are averaged view by view.
        toml::from_str::<EvaluatorConfig>(
            "kind = 'group_mean'\nviews = 2\nchild = { kind = 'gammaloop', \
             state_folder = '/missing', observable_components = { afb = { observable = 'b', \
             bins = [[0, 1.0], [1, -1.0]] } } }",
        )
        .unwrap();
        for child in [
            "{ kind = 'unit', continuous_dims = 1, discrete_dims = 1 }",
            "{ kind = 'unit', continuous_dims = 0 }",
        ] {
            let config: EvaluatorConfig =
                toml::from_str(&format!("kind = 'group_mean'\nviews = 2\nchild = {child}"))
                    .unwrap();
            for error in [
                config.resolve_domain().unwrap_err(),
                config.build().err().unwrap(),
            ] {
                assert!(error.to_string().contains("purely continuous"), "{error}");
            }
        }
        let config: EvaluatorConfig =
            toml::from_str(&format!("kind = 'group_mean'\nviews = 2\n{unit}")).unwrap();
        for domain in [
            Domain::continuous(3),
            Domain::continuous(0),
            Domain::rectangular(2, 1),
        ] {
            assert!(config.descriptor_for_domain(domain).is_err());
        }
    }

    #[test]
    fn packed_draws_average_unweighted_views_carrying_their_weight_share() {
        let mut evaluator = group(2, views());
        let batch = draws(&[&[0.25, 0.5], &[0.75, 0.75]], &[8.0, -2.0]);
        let components: [String; 3] = ["real".into(), "imag".into(), "weight".into()];
        assert_eq!(
            evaluator.eval_values(&batch, &components).unwrap(),
            [-0.25, -0.21875, 4.0, 0.5, -0.1875, -1.0]
        );
        for point in [
            Point::new(vec![0.5], vec![], 1.0),
            Point::new(vec![0.5; 3], vec![], 1.0),
            Point::new(vec![0.5, 0.5], vec![0], 1.0),
        ] {
            let error = evaluator
                .eval_values(&Batch::new(vec![point]), &["real".into()])
                .unwrap_err();
            assert!(error.to_string().contains("group_mean sample 0"), "{error}");
        }
        // A synthetic `value` is the projection of the mean, never a mean of
        // per-view projections, and is never forwarded to the child.
        let antithetic = draws(&[&[0.25, 0.75]], &[1.0]);
        assert_eq!(
            evaluator
                .eval_values(&antithetic, &["value".into()])
                .unwrap(),
            [0.1875]
        );
        assert!(
            evaluator
                .evaluate(
                    &antithetic,
                    &EvaluationRequest::values(["value"]),
                    &mut |_| Ok(())
                )
                .is_err()
        );
    }

    #[test]
    fn identical_views_keep_the_ungrouped_error_and_antithetic_views_cancel() {
        let xs = [0.125, 0.25, 0.375, 0.625, 0.875];
        let weights = [1.0, 2.0, 0.5, 4.0, 1.5];
        let config = AccumulatorConfig::vector(
            vec!["real".into(), "imag".into()],
            TrainingProjection::component("real"),
        );
        let options = EvalBatchOptions {
            require_training_values: true,
            stratification: None,
        };
        let single: Vec<&[f64]> = xs.iter().map(slice::from_ref).collect();
        let ungrouped = views()
            .eval_batch(&draws(&single, &weights), &config, options)
            .unwrap();
        let identical: Vec<[f64; 2]> = xs.iter().map(|&x| [x, x]).collect();
        let antithetic: Vec<[f64; 2]> = xs.iter().map(|&x| [x, 1.0 - x]).collect();
        let packed = |pairs: &[[f64; 2]]| {
            let pairs: Vec<&[f64]> = pairs.iter().map(|pair| pair.as_slice()).collect();
            group(2, views())
                .eval_batch(&draws(&pairs, &weights), &config, options)
                .unwrap()
        };
        let identical = packed(&identical);
        let antithetic = packed(&antithetic);
        for (result, name) in [
            (&identical, "real"),
            (&identical, "imag"),
            (&antithetic, "imag"),
        ] {
            let (grouped, reference) = (
                component(&result.accumulator, name),
                component(&ungrouped.accumulator, name),
            );
            // Repeated views add no information: the error does not shrink.
            assert_eq!(grouped.count, xs.len() as i64);
            assert_eq!(grouped.sum_weighted_value, reference.sum_weighted_value);
            assert_eq!(grouped.sum_sq, reference.sum_sq);
            assert_eq!(grouped.stderr(), reference.stderr());
        }
        assert_eq!(identical.feedback, ungrouped.feedback);
        // The odd part cancels exactly within each draw.
        let real = component(&antithetic.accumulator, "real");
        assert_eq!((real.sum_weighted_value, real.sum_sq), (0.0, 0.0));
        assert_eq!(real.stderr(), Some(0.0));
        assert!(component(&ungrouped.accumulator, "real").stderr().unwrap() > 0.0);
        assert!(
            antithetic
                .feedback
                .unwrap()
                .unmasked_values
                .iter()
                .all(|&value| value == 0.0)
        );
    }

    #[test]
    fn training_projects_the_group_mean() {
        let xs = [0.125, 0.25, 0.375];
        let weights = [2.0, 0.5, 3.0];
        let pairs: Vec<[f64; 2]> = xs.iter().map(|&x| [x, 1.0 - x]).collect();
        let pairs: Vec<&[f64]> = pairs.iter().map(|pair| pair.as_slice()).collect();
        let result = group(2, views())
            .eval_batch(
                &draws(&pairs, &weights),
                &AccumulatorConfig::scalar(),
                EvalBatchOptions {
                    require_training_values: true,
                    stratification: None,
                },
            )
            .unwrap();
        // `abs` of the mean (0, x² − x), not the mean of per-view magnitudes.
        let expected: Vec<f64> = xs
            .iter()
            .zip(weights)
            .map(|(&x, weight)| (x * x - x).abs() * weight)
            .collect();
        assert_eq!(result.feedback.unwrap().unmasked_values, expected);
        assert_eq!(result.accumulator.sample_count(), xs.len() as i64);
    }

    #[test]
    fn diagnostics_and_details_describe_every_evaluated_view() {
        let request = EvaluationRequest {
            components: vec!["real".into(), "imag".into()],
            observables: false,
            details: true,
            diagnostics: true,
        };
        let batch = draws(&[&[0.25, 0.75, 0.875], &[0.125; 3]], &[1.0, 1.0]);
        let mut evaluator = group(3, views());
        assert_eq!(evaluator.evaluations_per_sample().get(), 3);
        let mut samples = Vec::new();
        evaluate_requested(&mut evaluator, &batch, &request, &mut |sample| {
            samples.push(sample);
            Ok(())
        })
        .unwrap();
        let quad: Vec<i64> = samples
            .iter()
            .map(|sample| sample.diagnostics.as_ref().unwrap().count_quad_precision)
            .collect();
        assert_eq!(quad, [2, 0]);
        for sample in &samples {
            let diagnostics = sample.diagnostics.as_ref().unwrap();
            assert_eq!(diagnostics.count_total, 3);
            assert_eq!(diagnostics.total_eval_time_ms, 3.0);
            assert_eq!(
                (
                    diagnostics.total_generated_events,
                    diagnostics.total_accepted_events
                ),
                (6, 3)
            );
            // The views' Jacobians are already applied to the packed integrand.
            let details = sample.evaluation.unwrap();
            assert_eq!(details.parameterization_jacobian, None);
            assert_eq!(
                [details.integrand_value_re, details.integrand_value_im],
                [sample.values[0], sample.values[1]]
            );
        }
        // Ordinary evaluators still describe exactly one evaluation per sample,
        // and grouped children must too.
        let single = draws(&[&[0.5]], &[1.0]);
        assert!(
            evaluate_requested(
                &mut Views { count_total: 3 },
                &single,
                &request,
                &mut |_| Ok(())
            )
            .is_err()
        );
        assert!(
            evaluate_requested(
                &mut group(3, Views { count_total: 3 }),
                &batch,
                &request,
                &mut |_| Ok(())
            )
            .is_err()
        );
    }

    #[test]
    fn a_nonzero_view_weight_must_be_representable() {
        let mut evaluator = group(2, views());
        let components = ["weight".to_string()];
        let quantum = f64::from_bits(1);
        for invalid in [quantum, -quantum, f64::INFINITY] {
            let batch = draws(&[&[0.1, 0.9]], &[invalid]);
            assert!(evaluator.eval_values(&batch, &components).is_err());
        }
        let batch = draws(&[&[0.1, 0.9], &[0.2, 0.8]], &[0.0, 2.0 * quantum]);
        assert_eq!(
            evaluator.eval_values(&batch, &components).unwrap(),
            [0.0, quantum]
        );
    }

    #[test]
    fn a_zeroed_or_unstable_view_cannot_leave_an_unpaired_contribution() {
        struct UnreliableView(bool);
        impl Evaluator for UnreliableView {
            fn descriptor(&self) -> EvaluatorDescriptor {
                views().descriptor()
            }

            fn evaluate(
                &mut self,
                batch: &Batch,
                request: &EvaluationRequest,
                emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
            ) -> Result<(), EngineError> {
                let mut index = 0;
                views().evaluate(batch, request, &mut |mut row| {
                    if index == 1 {
                        if self.0 {
                            row.values.fill(0.0);
                        }
                        if let Some(d) = &mut row.diagnostics {
                            d.count_nan = i64::from(self.0);
                            d.count_nan_or_unstable = 1;
                        }
                    }
                    index += 1;
                    emit(row)
                })
            }
        }

        let batch = draws(&[&[0.25, 0.75]], &[1e6]);
        for nan in [false, true] {
            for diagnostics in [false, true] {
                let mut evaluator = group(2, UnreliableView(nan));
                let mut request = EvaluationRequest::values(["real"]);
                request.diagnostics = diagnostics;
                let mut emitted = 0;
                let error = evaluate_requested(&mut evaluator, &batch, &request, &mut |_| {
                    emitted += 1;
                    Ok(())
                })
                .unwrap_err();
                assert_eq!(emitted, 0);
                assert!(error.to_string().contains("draw 0 view 1"));
            }
        }

        let request = EvaluationRequest::values(["real"]);
        evaluate_requested(&mut group(2, views()), &batch, &request, &mut |row| {
            assert_eq!(row.values, [0.0]);
            assert!(row.diagnostics.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn arbitrary_batch_splits_reproduce_the_whole_batch() {
        let packed: Vec<[f64; 3]> = (0..9)
            .map(|i| {
                let x = (f64::from(i) + 0.5) / 9.0;
                [x, 1.0 - x, x * x]
            })
            .collect();
        let packed: Vec<&[f64]> = packed.iter().map(|draw| draw.as_slice()).collect();
        let weights: Vec<f64> = (0..9).map(|i| 1.0 + f64::from(i)).collect();
        let batch = draws(&packed, &weights);
        let config =
            AccumulatorConfig::vector(vec!["real".into(), "imag".into()], TrainingProjection::Norm);
        let evaluate = |batch: &Batch| {
            group(3, views())
                .eval_batch(batch, &config, EvalBatchOptions::default())
                .unwrap()
                .accumulator
        };
        let whole = evaluate(&batch);
        assert_eq!(whole.sample_count(), 9);
        for split in [1, 2, 4] {
            let mut parts = batch
                .points()
                .chunks(split)
                .map(|points| evaluate(&Batch::new(points.to_vec())));
            let mut merged = parts.next().unwrap();
            for part in parts {
                merged.merge(part).unwrap();
            }
            assert_eq!(merged.sample_count(), 9);
            for name in ["real", "imag"] {
                let (split, reference) = (component(&merged, name), component(&whole, name));
                assert!((split.mean() - reference.mean()).abs() < 1e-12);
                assert!((split.stderr().unwrap() - reference.stderr().unwrap()).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn compensated_means_keep_cancelling_remainders_and_survive_overflow() {
        assert_eq!(ViewMean::mean(&[1e16, 1.0, -1e16, 1.0], 1, 0), 0.5);
        assert_eq!(ViewMean::mean(&[f64::MAX, f64::MAX], 1, 0), f64::MAX);
        // Columns of row-major views are averaged independently.
        assert_eq!(ViewMean::mean(&[1.0, 10.0, 3.0, 30.0], 2, 1), 20.0);
    }

    #[cfg(feature = "symbolica")]
    mod sparse {
        use super::*;
        use crate::evaluation::BatchResult;
        use crate::evaluation::observables::{
            BinContribution, HistogramSample, HistogramStatisticsSnapshot,
            ObservableBundleDefinition, ObservableSample,
        };

        fn definition(bins: usize) -> ObservableBundleDefinition {
            ObservableBundleDefinition::new(
                &serde_json::from_value(json!({
                    "quantities": {"x": {"type": "particle", "pdgs": [1], "quantity": "Px"}},
                    "observables": {"h": {"quantity": "x", "x_min": 0., "x_max": 1., "n_bins": bins}}
                }))
                .unwrap(),
            )
            .unwrap()
        }

        /// Fills bin 0 of `h` with `±` the view's weight: `+` below one half.
        /// `dense` emits unweighted snapshot bundles; views cycle through `definitions`.
        struct Signs {
            definitions: Vec<ObservableBundleDefinition>,
            dense: bool,
            emitted: usize,
            invalid_view: Option<usize>,
        }

        fn signs() -> Signs {
            Signs {
                definitions: vec![definition(1)],
                dense: false,
                emitted: 0,
                invalid_view: None,
            }
        }

        impl Evaluator for Signs {
            fn descriptor(&self) -> EvaluatorDescriptor {
                let mut descriptor = EvaluatorDescriptor::complex(
                    Domain::continuous(1),
                    ObservableTrainingProjection::Real,
                );
                descriptor.observables = true;
                descriptor.diagnostics = true;
                descriptor
            }

            fn evaluate(
                &mut self,
                batch: &Batch,
                request: &EvaluationRequest,
                emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
            ) -> Result<(), EngineError> {
                for point in batch.points() {
                    let sign = if point.continuous[0] < 0.5 { 1.0 } else { -1.0 };
                    let definition = &self.definitions[self.emitted % self.definitions.len()];
                    self.emitted += 1;
                    let weight = if self.dense {
                        1.0
                    } else {
                        point.total_weight()
                    };
                    let sample = ObservableSample::new(
                        definition,
                        vec![HistogramSample {
                            observable_index: 0,
                            bins: vec![BinContribution {
                                index: 0,
                                weight: sign * weight,
                                entry_count: 1,
                                mitigated_fill_count: 0,
                            }],
                            statistics: HistogramStatisticsSnapshot {
                                in_range_entry_count: 1,
                                nan_value_count: usize::from(
                                    self.invalid_view == Some(self.emitted - 1),
                                ),
                                ..Default::default()
                            },
                        }],
                    )
                    .map_err(observable_error)?;
                    let mut output = SampleOutput::values(
                        request
                            .components
                            .iter()
                            .map(|name| if name == "real" { sign } else { 0.0 })
                            .collect(),
                    );
                    if request.diagnostics {
                        output.diagnostics = Some(
                            GammaLoopDiagnostics {
                                count_total: 1,
                                ..Default::default()
                            }
                            .into(),
                        );
                    }
                    if request.observables && self.dense {
                        let mut receiver = definition.accumulator();
                        receiver
                            .accumulate_sample(&sample)
                            .map_err(observable_error)?;
                        output.observables = Some(receiver.snapshot_bundle());
                    } else if request.observables {
                        output.observable_sample = Some(SampleContribution {
                            definition: definition.clone(),
                            sample,
                        });
                    }
                    emit(output)?;
                }
                Ok(())
            }
        }

        fn histogram_moments(result: &BatchResult) -> (f64, f64, usize) {
            let bundle = result
                .accumulator
                .gammaloop()
                .unwrap()
                .snapshot_bundle()
                .unwrap();
            let histogram = &bundle.histograms["h"];
            (
                histogram.bins[0].sum_weights,
                histogram.bins[0].sum_weights_squared,
                histogram.sample_count,
            )
        }

        #[test]
        fn views_fill_with_their_share_and_draws_count_once() {
            // Signs per draw: (+, +), (+, −), (−, −), (−, +).
            let batch = draws(
                &[
                    &[0.25, 0.375],
                    &[0.25, 0.75],
                    &[0.625, 0.875],
                    &[0.75, 0.125],
                ],
                &[8.0, 4.0, 2.0, 0.5],
            );
            let result = group(2, signs())
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions {
                        require_training_values: true,
                        stratification: None,
                    },
                )
                .unwrap();
            assert_eq!(
                result.feedback.as_ref().unwrap().unmasked_values,
                [8.0, 0.0, -2.0, 0.0]
            );
            let state = result.accumulator.gammaloop().unwrap();
            assert_eq!(state.diagnostics.count_total, 8);
            // Each view fills ±W/2; second moments square whole draws, so
            // cancelling views contribute nothing: 8² + 2².
            assert_eq!(histogram_moments(&result), (6.0, 68.0, 4));
        }

        #[test]
        fn a_partial_histogram_cannot_cancel_a_complete_view() {
            let child = Signs {
                invalid_view: Some(1),
                ..signs()
            };
            let batch = draws(&[&[0.25, 0.75]], &[2.0]);
            let error = group(2, child)
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions::default(),
                )
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("view 1 histogram 0 dropped 1 invalid"),
                "{error}"
            );
        }

        #[test]
        fn one_view_reproduces_the_child() {
            let batch = draws(&[&[0.25], &[0.75], &[0.125]], &[8.0, 4.0, -2.0]);
            let options = EvalBatchOptions {
                require_training_values: true,
                stratification: None,
            };
            let grouped = group(1, signs())
                .eval_batch(&batch, &AccumulatorConfig::Gammaloop, options)
                .unwrap();
            let plain = signs()
                .eval_batch(&batch, &AccumulatorConfig::Gammaloop, options)
                .unwrap();
            assert_eq!(grouped.feedback, plain.feedback);
            assert_eq!(histogram_moments(&grouped), histogram_moments(&plain));
            assert_eq!(histogram_moments(&grouped), (2.0, 84.0, 3));
        }

        #[test]
        fn snapshot_bundles_and_mixed_definitions_are_rejected() {
            let batch = draws(&[&[0.25, 0.75]], &[1.0]);
            for (child, message) in [
                (
                    Signs {
                        dense: true,
                        ..signs()
                    },
                    "snapshot bundle",
                ),
                (
                    Signs {
                        definitions: vec![definition(1), definition(2)],
                        ..signs()
                    },
                    "observables",
                ),
            ] {
                let error = group(2, child)
                    .eval_batch(
                        &batch,
                        &AccumulatorConfig::Gammaloop,
                        EvalBatchOptions::default(),
                    )
                    .unwrap_err();
                assert!(error.to_string().contains(message), "{error}");
            }
            // Value-only requests never ask the child for observables.
            assert_eq!(
                group(2, signs())
                    .eval_values(&batch, &["real".into()])
                    .unwrap(),
                [0.0]
            );
        }
    }
}
