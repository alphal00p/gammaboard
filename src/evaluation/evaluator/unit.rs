#[cfg(test)]
use crate::AccumulatorState;
use crate::Domain;
use crate::core::EngineError;
use crate::evaluation::{Batch, Evaluator};
use crate::utils::synthetic_timing::{TimingModel, TimingStats};
#[cfg(test)]
use crate::{AccumulatorConfig, EvalBatchOptions};
use serde::{Deserialize, Serialize};

#[cfg(feature = "symbolica")]
#[path = "unit_observables.rs"]
mod observables;

/// Synthetic evaluator returning one, or a selected continuous coordinate.
pub struct UnitEvaluator {
    domain: Domain,
    value_coordinate: Option<usize>,
    fail_on_batch_nrs: Vec<usize>,
    timing: TimingModel,
    sample_cost: UnitSampleCost,
    cpu_iterations_per_sample: u64,
    eval_batches_total: usize,
    timing_stats: TimingStats,
    observables: Option<UnitObservablesParams>,
    observable_samples: u64,
    #[cfg(feature = "symbolica")]
    observable_runtime: Option<observables::SyntheticObservables>,
}

impl UnitEvaluator {
    pub fn new(domain: Domain, fail_on_batch_nrs: Vec<usize>, timing: TimingModel) -> Self {
        Self {
            domain,
            value_coordinate: None,
            fail_on_batch_nrs,
            timing,
            sample_cost: UnitSampleCost::default(),
            cpu_iterations_per_sample: 0,
            eval_batches_total: 0,
            timing_stats: TimingStats::default(),
            observables: None,
            observable_samples: 0,
            #[cfg(feature = "symbolica")]
            observable_runtime: None,
        }
    }

    pub fn from_params(params: UnitEvaluatorParams) -> Result<Self, EngineError> {
        params.validate()?;
        if params.fail_on_build {
            return Err(EngineError::build("unit evaluator injected build failure"));
        }
        let mut evaluator = Self::new(
            Domain::rectangular(params.continuous_dims, params.discrete_dims),
            params.fail_on_batch_nrs,
            params.timing,
        );
        evaluator.cpu_iterations_per_sample = params.cpu_iterations_per_sample;
        evaluator.value_coordinate = params.value_coordinate;
        evaluator.sample_cost = params.sample_cost;
        evaluator.observables = params.observables;
        if params.emulate_fast_math_library {
            emulate_crtfastmath()?;
        }
        Ok(evaluator)
    }
}

/// What the `crtfastmath.o` constructor does to the thread loading a library.
fn emulate_crtfastmath() -> Result<(), EngineError> {
    use crate::utils::float_env::FpControl;
    const FTZ_DAZ: u32 = 0x8040;
    let current = FpControl::current()
        .ok_or_else(|| EngineError::build("unit emulate_fast_math_library requires x86-64"))?;
    FpControl::from_mxcsr(current.mxcsr() | FTZ_DAZ)
        .apply()
        .map_err(EngineError::build)
}

impl UnitEvaluator {
    fn should_fail_on_batch(&self, batch_nr: usize) -> bool {
        self.fail_on_batch_nrs
            .iter()
            .any(|n| *n > 0 && *n == batch_nr)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct UnitEvaluatorParams {
    pub continuous_dims: usize,
    pub discrete_dims: usize,
    /// Return x[index] instead of one; useful for varied benchmark feedback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_coordinate: Option<usize>,
    #[serde(default)]
    pub fail_on_batch_nrs: Vec<usize>,
    #[serde(default)]
    pub fail_on_build: bool,
    #[serde(default)]
    pub timing: TimingModel,
    /// Additional sample-keyed delay, invariant under batch splitting and assignment.
    pub sample_cost: UnitSampleCost,
    /// Fixed arithmetic work, independent of clocks and worker count.
    pub cpu_iterations_per_sample: u64,
    /// Synthetic histogram layout and per-sample occupancy. Requires gammaloop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observables: Option<UnitObservablesParams>,
    /// Turn on flush-to-zero and denormals-are-zero while building, as loading a
    /// library linked with `crtfastmath.o` does (x86-64 only). Exercises the
    /// floating-point guard; see `crate::utils::float_env`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub emulate_fast_math_library: bool,
}

/// Reproducible stragglers keyed by sample coordinates, never batch number.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct UnitSampleCost {
    pub slow_fraction: f64,
    pub slow_seconds: f64,
    pub seed: u64,
}
impl UnitSampleCost {
    fn validate(&self) -> Result<(), EngineError> {
        if !self.slow_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.slow_fraction)
            || !self.slow_seconds.is_finite()
            || !(0.0..=60.0).contains(&self.slow_seconds)
        {
            return Err(EngineError::invalid_input(
                "sample_cost requires fraction in [0,1] and seconds in [0,60]",
            ));
        }
        Ok(())
    }
    fn duration(&self, batch: &Batch) -> std::time::Duration {
        if self.slow_fraction == 0.0 || self.slow_seconds == 0.0 {
            return std::time::Duration::ZERO;
        }
        let count = batch
            .points()
            .iter()
            .filter(|p| {
                let mut key = self.seed ^ 0x9e3779b97f4a7c15u64;
                for bits in p
                    .continuous
                    .iter()
                    .map(|v| v.to_bits())
                    .chain(p.discrete.iter().map(|v| *v as u64))
                {
                    key ^= bits;
                    key = (key ^ (key >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                    key = (key ^ (key >> 27)).wrapping_mul(0x94d049bb133111eb);
                    key ^= key >> 31;
                }
                ((key >> 11) as f64) / ((1u64 << 53) as f64) < self.slow_fraction
            })
            .count();
        std::time::Duration::from_secs_f64(self.slow_seconds) * count as u32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct UnitObservablesParams {
    pub histograms: usize,
    pub bins: usize,
    pub filled_bins_per_sample: usize,
    /// Vary the relative contributions to exercise less compressible payloads.
    pub vary_weights: bool,
    pub seed: u64,
    /// Multiply every observable weight, e.g. by 1e-155 to make second moments subnormal.
    #[serde(skip_serializing_if = "is_one")]
    pub weight_scale: f64,
}

fn is_one(value: &f64) -> bool {
    *value == 1.0
}

impl Default for UnitObservablesParams {
    fn default() -> Self {
        Self {
            histograms: 1,
            bins: 64,
            filled_bins_per_sample: 1,
            vary_weights: false,
            seed: 0,
            weight_scale: 1.0,
        }
    }
}

impl UnitEvaluatorParams {
    pub(crate) fn validate(&self) -> Result<(), EngineError> {
        self.timing.validate()?;
        self.sample_cost.validate()?;
        if self
            .value_coordinate
            .is_some_and(|i| i >= self.continuous_dims)
        {
            return Err(EngineError::invalid_input(
                "unit value_coordinate must be smaller than continuous_dims",
            ));
        }
        if let Some(config) = &self.observables {
            if config.histograms == 0
                || config.bins == 0
                || config.filled_bins_per_sample == 0
                || config.filled_bins_per_sample > config.bins
                || config
                    .histograms
                    .checked_mul(config.bins)
                    .is_none_or(|n| n > 1_000_000)
                || !config.weight_scale.is_finite()
                || config.weight_scale <= 0.0
            {
                return Err(EngineError::invalid_input(
                    "unit observables require positive histogram/bin counts, 1 <= filled_bins_per_sample <= bins, at most 1,000,000 total bins and a finite positive weight_scale",
                ));
            }
            #[cfg(not(feature = "symbolica"))]
            return Err(EngineError::build(
                "unit observables require the symbolica feature",
            ));
        }
        Ok(())
    }

    pub(crate) fn descriptor(&self, domain: Domain) -> crate::EvaluatorDescriptor {
        descriptor(domain, self.observables.is_some())
    }
}

fn descriptor(domain: Domain, observables: bool) -> crate::EvaluatorDescriptor {
    let components = if observables {
        vec!["value", "real", "imag"]
    } else {
        vec!["value"]
    };
    let mut descriptor = crate::EvaluatorDescriptor::values(domain, components);
    descriptor.observables = observables;
    descriptor
}

impl Default for UnitEvaluatorParams {
    fn default() -> Self {
        Self {
            continuous_dims: 1,
            discrete_dims: 0,
            value_coordinate: None,
            fail_on_batch_nrs: Vec::new(),
            fail_on_build: false,
            timing: TimingModel::default(),
            sample_cost: UnitSampleCost::default(),
            cpu_iterations_per_sample: 0,
            observables: None,
            emulate_fast_math_library: false,
        }
    }
}

impl Evaluator for UnitEvaluator {
    fn metadata(&self) -> serde_json::Value {
        serde_json::json!({"synthetic":true,"kind":"unit","timing":self.timing,"sample_cost":self.sample_cost,"cpu_iterations_per_sample":self.cpu_iterations_per_sample,"value_coordinate":self.value_coordinate,"observables":self.observables})
    }

    fn diagnostics(&mut self) -> serde_json::Value {
        serde_json::json!({"synthetic":true,"timing":self.timing_stats,"observable_samples":self.observable_samples})
    }

    fn descriptor(&self) -> crate::EvaluatorDescriptor {
        descriptor(self.domain.clone(), self.observables.is_some())
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &crate::EvaluationRequest,
        emit: &mut dyn FnMut(crate::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        request
            .validate(&self.descriptor())
            .map_err(EngineError::invalid_input)?;
        #[cfg(feature = "symbolica")]
        if request.observables && self.observable_runtime.is_none() {
            self.observable_runtime =
                Some(observables::template(self.observables.as_ref().unwrap())?);
        }
        for (_point, value) in batch.points().iter().zip(self.calculate_values(batch)?) {
            #[allow(unused_mut)]
            let mut output = crate::SampleOutput::values(
                request
                    .components
                    .iter()
                    .map(|component| if component == "imag" { 0.0 } else { value })
                    .collect(),
            );
            #[cfg(feature = "symbolica")]
            if request.observables {
                output.observable_sample = Some(observables::sample(
                    self.observable_runtime.as_mut().unwrap(),
                    self.observables.as_ref().unwrap(),
                    _point,
                    value,
                )?);
                self.observable_samples += 1;
            }
            emit(output)?;
        }
        Ok(())
    }
}

impl UnitEvaluator {
    fn calculate_values(&mut self, batch: &Batch) -> Result<Vec<f64>, EngineError> {
        self.eval_batches_total = self.eval_batches_total.saturating_add(1);
        if self.should_fail_on_batch(self.eval_batches_total) {
            return Err(EngineError::eval(format!(
                "unit evaluator injected failure on batch {}",
                self.eval_batches_total
            )));
        }
        // Hash batch endpoints and size: stable across worker assignment/retries.
        let mut key = batch.len() as u64;
        for point in batch
            .points()
            .first()
            .into_iter()
            .chain(batch.points().last())
        {
            for bits in point
                .continuous
                .iter()
                .map(|x| x.to_bits())
                .chain(point.discrete.iter().map(|x| *x as u64))
            {
                key = (key ^ bits).wrapping_mul(0x100000001b3);
            }
        }
        self.timing.wait(batch.len(), key, &mut self.timing_stats)?;
        let extra = self.sample_cost.duration(batch);
        if !extra.is_zero() {
            let start = std::time::Instant::now();
            std::thread::sleep(extra);
            self.timing_stats.requested_seconds += extra.as_secs_f64();
            self.timing_stats.actual_seconds += start.elapsed().as_secs_f64();
        }
        cpu_work(self.cpu_iterations_per_sample, batch.len());
        let values = match self.value_coordinate {
            None => vec![1.0; batch.len()],
            Some(index) => batch
                .points()
                .iter()
                .map(|point| {
                    point.continuous.get(index).copied().ok_or_else(|| {
                        EngineError::eval("unit value_coordinate is missing from the sample")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        Ok(values)
    }
}

/// Fixed work rather than a wall-clock spin, so contention remains measurable.
pub(crate) fn cpu_work(iterations: u64, samples: usize) {
    if iterations == 0 {
        return;
    }
    let mut value = std::hint::black_box(0x9e3779b97f4a7c15_u64);
    for _ in 0..samples {
        for _ in 0..iterations {
            value = value.wrapping_mul(6364136223846793005).rotate_left(17) ^ 1442695040888963407;
        }
        std::hint::black_box(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluation::EvaluatorBatch;
    use crate::evaluation::{Batch, Point};

    #[test]
    fn sample_cost_is_invariant_under_packetization() {
        let cost = UnitSampleCost {
            slow_fraction: 0.1,
            slow_seconds: 0.001,
            seed: 42,
        };
        let points: Vec<_> = (0..1000)
            .map(|i| Point::new(vec![i as f64 / 1000.0], vec![], 1.0))
            .collect();
        let whole = cost.duration(&Batch::from_iter(points.clone()));
        let split: std::time::Duration = points
            .chunks(37)
            .map(|p| cost.duration(&Batch::from_iter(p.to_vec())))
            .sum();
        assert_eq!(whole, split);
        assert!(whole.as_millis() > 70 && whole.as_millis() < 130);
        assert!(
            UnitSampleCost {
                slow_fraction: f64::NAN,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn invalid_observable_workloads_are_rejected_during_discovery() {
        for (histograms, bins, filled_bins_per_sample) in [
            (0, 8, 1),
            (1, 0, 1),
            (1, 8, 0),
            (1, 8, 9),
            (1_000_001, 1, 1),
        ] {
            let config = crate::EvaluatorConfig::Unit {
                params: UnitEvaluatorParams {
                    observables: Some(UnitObservablesParams {
                        histograms,
                        bins,
                        filled_bins_per_sample,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            };
            assert!(config.resolve_descriptor().is_err());
            assert!(config.build().is_err());
        }
        #[cfg(not(feature = "symbolica"))]
        assert!(
            UnitEvaluator::from_params(UnitEvaluatorParams {
                observables: Some(Default::default()),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[cfg(feature = "symbolica")]
    #[test]
    fn synthetic_observables_preserve_totals_occupancy_and_sample_identity() {
        let batch = Batch::from_iter([
            Point::new(vec![0.25], vec![], 2.0),
            Point::new(vec![0.75], vec![], 3.0),
        ]);
        for vary_weights in [false, true] {
            let config = UnitEvaluatorParams {
                value_coordinate: Some(0),
                observables: Some(UnitObservablesParams {
                    histograms: 3,
                    bins: 16,
                    filled_bins_per_sample: 4,
                    vary_weights,
                    seed: 42,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut evaluator = UnitEvaluator::from_params(config.clone()).unwrap();
            let values = crate::EvaluationRequest::values(["value"]);
            evaluator
                .evaluate(&batch, &values, &mut |sample| {
                    assert!(sample.observables.is_none());
                    Ok(())
                })
                .unwrap();
            assert!(
                evaluator.observable_runtime.is_none(),
                "values-only must not construct histograms"
            );
            assert_eq!(evaluator.observable_samples, 0);
            let request = crate::evaluation::contract::plan(
                &evaluator.descriptor(),
                &AccumulatorConfig::Gammaloop,
            )
            .unwrap();
            let mut all = Vec::new();
            evaluator
                .evaluate(&batch, &request, &mut |sample| {
                    let contribution = sample.observable_sample.as_ref().unwrap();
                    let mut receiver = contribution.definition.accumulator();
                    receiver.accumulate_sample(&contribution.sample).unwrap();
                    let snapshot = receiver.snapshot_bundle();
                    for histogram in snapshot.histograms.values() {
                        assert_eq!(histogram.bins.len(), 16);
                        assert_eq!(
                            histogram.bins.iter().filter(|b| b.entry_count > 0).count(),
                            4
                        );
                        assert_eq!(histogram.sample_count, 1);
                        assert!(
                            (histogram.bins.iter().map(|b| b.sum_weights).sum::<f64>()
                                - sample.values[0] * batch.points()[all.len()].total_weight())
                            .abs()
                                < 1e-14
                        );
                        for bin in &histogram.bins {
                            assert_eq!(bin.sum_weights_squared, bin.sum_weights.powi(2));
                        }
                    }
                    all.push((
                        sample.values,
                        contribution.sample.clone(),
                        contribution.definition.id(),
                    ));
                    Ok(())
                })
                .unwrap();
            let mut split = Vec::new();
            for point in batch.points().iter().rev() {
                let mut fresh = UnitEvaluator::from_params(config.clone()).unwrap();
                fresh
                    .evaluate(&Batch::new(vec![point.clone()]), &request, &mut |sample| {
                        let contribution = sample.observable_sample.unwrap();
                        split.push((
                            sample.values,
                            contribution.sample,
                            contribution.definition.id(),
                        ));
                        Ok(())
                    })
                    .unwrap();
            }
            split.reverse();
            assert_eq!(
                all, split,
                "histograms must be independent of batching and worker assignment"
            );
            let result = evaluator
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions {
                        require_training_values: true,
                        stratification: None,
                    },
                )
                .unwrap();
            assert_eq!(result.feedback.unwrap().values().as_ref(), &[0.5, 2.25]);
            let AccumulatorState::Gammaloop(state) = result.accumulator else {
                panic!()
            };
            for histogram in state.bundle.histograms.values() {
                assert_eq!(histogram.sample_count, 2);
                assert!(
                    (histogram.bins.iter().map(|b| b.sum_weights).sum::<f64>() - 2.75).abs()
                        < 1e-14
                );
            }
        }
    }

    #[test]
    fn coordinate_values_are_weighted_once_with_optional_feedback() {
        let batch = Batch::from_iter([
            Point::new(vec![0.5, 0.125], Vec::new(), 2.0),
            Point::new(vec![0.5, 0.75], Vec::new(), 3.0),
        ]);
        let mut evaluator = UnitEvaluator::from_params(UnitEvaluatorParams {
            continuous_dims: 2,
            value_coordinate: Some(1),
            ..Default::default()
        })
        .unwrap();
        for require_training_values in [false, true] {
            let result = evaluator
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::scalar(),
                    EvalBatchOptions {
                        require_training_values,
                        stratification: None,
                    },
                )
                .unwrap();
            assert_eq!(
                result.feedback.as_ref().map(|f| f.values().into_owned()),
                require_training_values.then(|| vec![0.25, 2.25])
            );
            let full = evaluator
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::FullVector {
                        components: vec!["value".into()],
                    },
                    EvalBatchOptions {
                        require_training_values,
                        stratification: None,
                    },
                )
                .unwrap();
            assert_eq!(full.feedback, result.feedback);
            let AccumulatorState::FullVector(full) = full.accumulator else {
                panic!()
            };
            assert_eq!(full.values_row_major, vec![0.25, 2.25]);
            let AccumulatorState::Vector(accumulator) = result.accumulator else {
                panic!("expected vector accumulator");
            };
            assert_eq!(accumulator.components[0].state.count, 2);
            assert_eq!(accumulator.components[0].state.sum_weighted_value, 2.5);
        }
    }

    #[test]
    fn coordinate_requires_a_matching_continuous_dimension() {
        assert!(
            UnitEvaluator::from_params(UnitEvaluatorParams {
                value_coordinate: Some(1),
                ..Default::default()
            })
            .is_err()
        );
        let mut evaluator = UnitEvaluator::from_params(UnitEvaluatorParams {
            value_coordinate: Some(0),
            ..Default::default()
        })
        .unwrap();
        let batch = Batch::from_iter([Point::new(Vec::new(), Vec::new(), 1.0)]);
        assert!(
            evaluator
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::scalar(),
                    EvalBatchOptions {
                        require_training_values: true,
                        stratification: None
                    }
                )
                .is_err()
        );
    }

    #[test]
    fn eval_batch_returns_weighted_ones_for_scalar_observable() {
        let batch = Batch::from_iter([
            Point::new(vec![0.0], Vec::new(), 2.0),
            Point::new(vec![1.0], Vec::new(), 3.0),
        ]);
        let mut evaluator =
            UnitEvaluator::new(Domain::continuous(1), Vec::new(), TimingModel::default());

        let result = evaluator
            .eval_batch(
                &batch,
                &AccumulatorConfig::scalar(),
                EvalBatchOptions {
                    require_training_values: true,
                    stratification: None,
                },
            )
            .expect("result");

        assert_eq!(
            result.feedback.as_ref().map(|f| f.values().into_owned()),
            Some(vec![2.0, 3.0])
        );
        let AccumulatorState::Vector(accumulator) = result.accumulator else {
            panic!("expected vector accumulator");
        };
        assert_eq!(accumulator.components.len(), 1);
        assert_eq!(accumulator.components[0].name, "value");
        assert_eq!(accumulator.components[0].state.count, 2);
        assert_eq!(accumulator.components[0].state.sum_weighted_value, 5.0);
    }
}
