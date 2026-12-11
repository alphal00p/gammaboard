use super::{Accumulator, GammaLoopDiagnostics, VectorAccumulatorState};
use crate::core::{AccumulatorMomentConfig, EngineError, RunSpec};
use crate::evaluation::observables::{
    HistogramSnapshot, ObservableAccumulatorBundle, ObservableSnapshotBundle, observable_error,
};
#[cfg(feature = "gammaloop")]
use gammalooprs::integrands::evaluation::{EvaluationResult, StabilityStatus};
#[cfg(feature = "gammaloop")]
use gammalooprs::settings::runtime::Precision;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct GammaLoopAccumulatorState {
    pub bundle: ObservableSnapshotBundle,
    /// Live receiver. The snapshot representation is produced only for publication.
    pub observable_accumulator: Option<ObservableAccumulatorBundle>,
    pub observable_batch: Option<crate::evaluation::observables::BatchContribution>,
    pub estimate: VectorAccumulatorState,
    pub training_projection: crate::evaluation::evaluator::gammaloop::TrainingProjection,
    pub training_auxiliary: Option<Box<super::ScalarAccumulatorState>>,
    pub diagnostics: GammaLoopDiagnostics,
}

impl Default for GammaLoopAccumulatorState {
    fn default() -> Self {
        Self {
            bundle: ObservableSnapshotBundle::default(),
            observable_accumulator: None,
            observable_batch: None,
            estimate: VectorAccumulatorState::from_config(
                vec!["real".to_string(), "imag".to_string()],
                crate::core::TrainingProjection::Norm,
                None,
                // Track up to the 4th moment so the estimate can report a
                // variance-of-variance, and hence an uncertainty on the RSD
                // metric (used by parameter-scan stop conditions).
                AccumulatorMomentConfig::MaxOrder4,
            ),
            diagnostics: GammaLoopDiagnostics::default(),
            training_projection: crate::evaluation::evaluator::gammaloop::TrainingProjection::Abs,
            training_auxiliary: None,
        }
    }
}

impl Serialize for GammaLoopAccumulatorState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut saved = serializer.serialize_struct(
            "GammaLoopAccumulatorState",
            4 + usize::from(self.observable_batch.is_some())
                + usize::from(self.training_auxiliary.is_some()),
        )?;
        if let Some(receiver) = &self.observable_accumulator {
            if receiver.definition.is_some() {
                saved.serialize_field(
                    "observable_receiver",
                    &crate::evaluation::observable_checkpoint::ReceiverView(receiver),
                )?;
            } else {
                saved.serialize_field("bundle", &receiver.snapshot_view())?;
            }
        } else {
            saved.serialize_field("bundle", &self.bundle)?;
        }
        if let Some(batch) = &self.observable_batch {
            saved.serialize_field("observable_batch", batch)?;
        }
        saved.serialize_field("estimate", &self.estimate)?;
        saved.serialize_field("training_projection", &self.training_projection)?;
        if let Some(auxiliary) = &self.training_auxiliary {
            saved.serialize_field("training_auxiliary", auxiliary)?;
        }
        saved.serialize_field("diagnostics", &self.diagnostics)?;
        saved.end()
    }
}

impl<'de> Deserialize<'de> for GammaLoopAccumulatorState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Saved {
            #[serde(default)]
            bundle: ObservableSnapshotBundle,
            #[serde(default)]
            observable_receiver: Option<crate::evaluation::observable_checkpoint::SavedReceiver>,
            #[serde(default)]
            observable_batch: Option<crate::evaluation::observables::BatchContribution>,
            estimate: VectorAccumulatorState,
            training_projection: crate::evaluation::evaluator::gammaloop::TrainingProjection,
            #[serde(default)]
            training_auxiliary: Option<Box<super::ScalarAccumulatorState>>,
            #[serde(default)]
            diagnostics: GammaLoopDiagnostics,
        }
        let saved = Saved::deserialize(deserializer)?;
        if saved.observable_receiver.is_some()
            && (!saved.bundle.histograms.is_empty() || saved.observable_batch.is_some())
        {
            return Err(serde::de::Error::custom(
                "mixed observable checkpoint representations",
            ));
        }
        Ok(Self {
            bundle: saved.bundle,
            observable_accumulator: saved
                .observable_receiver
                .map(|r| r.restore())
                .transpose()
                .map_err(serde::de::Error::custom)?,
            observable_batch: saved.observable_batch,
            estimate: saved.estimate,
            training_projection: saved.training_projection,
            training_auxiliary: saved.training_auxiliary,
            diagnostics: saved.diagnostics,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GammaLoopAccumulatorDigest {
    pub histogram_count: usize,
    pub sample_count: i64,
    pub primary_histogram_name: Option<String>,
    pub primary_histogram_title: Option<String>,
    pub real_mean: f64,
    pub imag_mean: f64,
    pub real_error: Option<f64>,
    pub imag_error: Option<f64>,
}

impl GammaLoopAccumulatorState {
    #[cfg(feature = "gammaloop")]
    pub fn diagnostics_from_evaluation_results(
        results: &[EvaluationResult],
    ) -> GammaLoopDiagnostics {
        let mut diagnostics = GammaLoopDiagnostics {
            total_canonical_sampling_preparation_time_ms: Some(0.0),
            total_canonical_physical_preparation_time_ms: Some(0.0),
            ..Default::default()
        };
        for result in results {
            diagnostics.count_total += 1;
            *diagnostics
                .total_canonical_sampling_preparation_time_ms
                .as_mut()
                .unwrap() += result
                .evaluation_metadata
                .canonical_sampling_preparation_time
                .as_secs_f64()
                * 1000.0;
            *diagnostics
                .total_canonical_physical_preparation_time_ms
                .as_mut()
                .unwrap() += result
                .evaluation_metadata
                .canonical_physical_preparation_time
                .as_secs_f64()
                * 1000.0;
            diagnostics.total_eval_time_ms +=
                result.evaluation_metadata.total_timing.as_secs_f64() * 1000.0;
            diagnostics.total_integrand_eval_time_ms += result
                .evaluation_metadata
                .integrand_evaluation_time
                .as_secs_f64()
                * 1000.0;
            diagnostics.total_evaluator_eval_time_ms += result
                .evaluation_metadata
                .evaluator_evaluation_time
                .as_secs_f64()
                * 1000.0;
            diagnostics.total_parameterization_time_ms += result
                .evaluation_metadata
                .parameterization_time
                .as_secs_f64()
                * 1000.0;
            diagnostics.total_event_processing_time_ms += result
                .evaluation_metadata
                .event_processing_time
                .as_secs_f64()
                * 1000.0;
            diagnostics.total_generated_events +=
                result.evaluation_metadata.generated_event_count as i64;
            diagnostics.total_accepted_events +=
                result.evaluation_metadata.accepted_event_count as i64;
            if result.evaluation_metadata.is_nan {
                diagnostics.count_nan += 1;
            }
            if result.evaluation_metadata.loop_momenta_escalation.is_some() {
                diagnostics.count_loop_momenta_escalated += 1;
            }
            let final_stability = result.evaluation_metadata.stability_results.last();
            if result.evaluation_metadata.is_nan
                || final_stability
                    .map(|entry| matches!(entry.status, StabilityStatus::Unstable(_)))
                    .unwrap_or(false)
            {
                diagnostics.count_nan_or_unstable += 1;
            }
            match final_stability
                .map(|entry| entry.precision)
                .unwrap_or(Precision::Double)
            {
                Precision::Double => diagnostics.count_double_precision += 1,
                Precision::Quad => diagnostics.count_quad_precision += 1,
                Precision::Arb => diagnostics.count_arb_precision += 1,
            }
        }
        diagnostics
    }

    pub fn empty_layout(
        bundle: &ObservableSnapshotBundle,
        masked: bool,
    ) -> Result<ObservableSnapshotBundle, EngineError> {
        use crate::evaluation::observables::{
            HistogramSnapshotKind, ObservableSample, observable_error,
        };
        if let Some(definition) = &bundle.definition {
            let mut worker = definition.worker();
            if masked {
                worker
                    .accumulate_contribution(
                        &ObservableSample::new(definition, vec![]).map_err(observable_error)?,
                    )
                    .map_err(observable_error)?;
            }
            return worker.snapshot_bundle().map_err(observable_error);
        }
        // Unbound process layouts: the receiver conversion rejects any grid that
        // would change when republished, so producers must emit the crate's edges.
        let mut result = bundle
            .clone()
            .into_accumulator_bundle()
            .map_err(observable_error)?;
        for histogram in result.histograms.values_mut() {
            // Draining clears the source while retaining its layout, estimator and
            // covariance recording mode. Zero scaling first keeps the transient
            // doubled population finite; it never reaches the result.
            histogram.rescale(0.).map_err(observable_error)?;
            let mut scratch = histogram.clone();
            scratch.drain_from(histogram).map_err(observable_error)?;
            if masked {
                match histogram.kind() {
                    HistogramSnapshotKind::Continuous => histogram.fill_continuous_sample(&[]),
                    HistogramSnapshotKind::Discrete => histogram.fill_discrete_sample(&[]),
                }
                .map_err(observable_error)?;
            }
        }
        Ok(result.snapshot_bundle())
    }

    pub fn snapshot_bundle(&self) -> Result<ObservableSnapshotBundle, EngineError> {
        if let Some(receiver) = &self.observable_accumulator {
            return Ok(receiver.snapshot_bundle());
        }
        let mut snapshot = self.bundle.clone();
        if let Some(batch) = &self.observable_batch {
            batch.merge_into(&mut snapshot)?;
        }
        Ok(snapshot)
    }

    pub fn materialize_observables(&mut self) -> Result<(), EngineError> {
        self.bundle = self.snapshot_bundle()?;
        self.observable_batch = None;
        self.observable_accumulator = None;
        Ok(())
    }

    /// Resume a saved snapshot once, or initialize from the first sparse batch.
    pub(super) fn retain_observables(&mut self) -> Result<(), EngineError> {
        if self.observable_accumulator.is_none() {
            self.observable_accumulator = Some(self.restore_observables()?);
            self.observable_batch = None;
            self.bundle = ObservableSnapshotBundle::default();
        }
        Ok(())
    }

    fn restore_observables(&self) -> Result<ObservableAccumulatorBundle, EngineError> {
        if let Some(batch) = &self.observable_batch {
            let mut receiver = batch.definition.accumulator();
            receiver
                .merge_delta(&batch.delta)
                .map_err(|error| batch.rejected(error))?;
            Ok(receiver)
        } else {
            self.bundle
                .clone()
                .into_accumulator_bundle()
                .map_err(observable_error)
        }
    }

    pub fn merge_in_place(&mut self, other: Self) -> Result<(), EngineError> {
        self.validate_values()?;
        other.validate_values()?;
        // The first batch establishes the externally supplied observable schema.
        if self.histogram_count() == 0 && self.estimate.projection().state.count == 0 {
            let mut first = other;
            if first.observable_batch.is_some() {
                first.retain_observables()?;
            }
            *self = first;
            return Ok(());
        }
        // Stage only scalar/diagnostic moments. Histogram preflight below borrows
        // the retained receiver and commits without copying its bins.
        let mut estimate = self.estimate.clone();
        estimate.merge(other.estimate.clone())?;
        self.validate_training_statistics(&other)?;
        if let Some(batch) = &other.observable_batch {
            let mut restored = if self.observable_accumulator.is_none() {
                Some(self.restore_observables()?)
            } else {
                None
            };
            self.observable_accumulator
                .as_mut()
                .or(restored.as_mut())
                .unwrap()
                .prepare_merge_delta(&batch.delta)
                .map_err(|error| batch.rejected(error))?
                .commit();
            if let Some(receiver) = restored {
                self.observable_accumulator = Some(receiver);
                self.observable_batch = None;
                self.bundle = ObservableSnapshotBundle::default();
            }
        } else {
            // Accumulated-state imports use the same checked, retained receiver.
            let mut restored = if self.observable_accumulator.is_none() {
                Some(self.restore_observables()?)
            } else {
                None
            };
            let receiver = self
                .observable_accumulator
                .as_mut()
                .or(restored.as_mut())
                .unwrap();
            if let Some(source) = &other.observable_accumulator {
                receiver
                    .prepare_merge_accumulator(source)
                    .map_err(observable_error)?
                    .commit();
            } else {
                // Borrowed preflight; dense producers must emit the crate's grid.
                receiver
                    .prepare_merge_snapshot(&other.bundle)
                    .map_err(observable_error)?
                    .commit();
            }
            if let Some(receiver) = restored {
                self.observable_accumulator = Some(receiver);
                self.observable_batch = None;
                self.bundle = ObservableSnapshotBundle::default();
            }
        }
        self.merge_training_statistics(&other);
        self.estimate = estimate;
        self.diagnostics.merge_in_place(other.diagnostics);
        Ok(())
    }

    pub fn histogram_count(&self) -> usize {
        if let Some(receiver) = &self.observable_accumulator {
            return receiver.histograms.len();
        }
        if let Some(batch) = &self.observable_batch {
            return batch.definition.histograms().len();
        }

        self.bundle.histograms.len()
    }

    pub fn primary_histogram_name(&self) -> Option<&str> {
        if let Some(receiver) = &self.observable_accumulator {
            return receiver
                .histograms
                .iter()
                .find(|(_, h)| h.discrete_ordering().is_some())
                .or_else(|| receiver.histograms.iter().next_back())
                .map(|(name, _)| name.as_str());
        }
        if let Some(batch) = &self.observable_batch {
            return batch
                .definition
                .histograms()
                .find(|(_, h)| h.discrete_ordering.is_some())
                .or_else(|| batch.definition.histograms().next())
                .map(|(name, _)| name);
        }

        // Prefer an explicitly ordered or tagged histogram if present, otherwise
        // fall back to the histogram with the largest sample_count, then to the
        // first map entry.
        if let Some((name, _)) = self
            .bundle
            .histograms
            .iter()
            .find(|(_, h)| h.discrete_ordering.is_some())
        {
            return Some(name.as_str());
        }
        if let Some((name, _)) = self
            .bundle
            .histograms
            .iter()
            .max_by_key(|(_, h)| h.sample_count)
        {
            return Some(name.as_str());
        }
        self.bundle
            .histograms
            .iter()
            .next()
            .map(|(name, _)| name.as_str())
    }

    fn primary_histogram_title(&self) -> Option<&str> {
        let name = self.primary_histogram_name()?;
        if let Some(receiver) = &self.observable_accumulator {
            return receiver.histograms.get(name).map(|h| h.title());
        }
        if let Some(batch) = &self.observable_batch {
            return batch
                .definition
                .histograms()
                .find(|(key, _)| *key == name)
                .map(|(_, h)| h.title.as_str());
        }

        self.bundle.histograms.get(name).map(|h| h.title.as_str())
    }

    pub fn primary_histogram(&self) -> Option<HistogramSnapshot> {
        if let Some(receiver) = &self.observable_accumulator {
            return receiver
                .histograms
                .get(self.primary_histogram_name()?)
                .map(|h| h.snapshot());
        }
        if let Some((_, hist)) = self
            .bundle
            .histograms
            .iter()
            .find(|(_, h)| h.discrete_ordering.is_some())
        {
            return Some(hist.clone());
        }
        if let Some((_, hist)) = self
            .bundle
            .histograms
            .iter()
            .max_by_key(|(_, h)| h.sample_count)
        {
            return Some(hist.clone());
        }
        self.bundle.histograms.values().next().cloned()
    }
}

impl Accumulator for GammaLoopAccumulatorState {
    type Persistent = Self;
    type Digest = GammaLoopAccumulatorDigest;

    fn sample_count(&self) -> i64 {
        self.estimate.sample_count()
    }

    fn merge(&mut self, other: Self) -> Result<(), EngineError> {
        self.merge_in_place(other)
    }

    fn get_persistent(&self) -> Self::Persistent {
        self.clone()
    }

    fn to_persistent_json(&self) -> Result<serde_json::Value, EngineError> {
        // Serialize the retained receiver by reference; do not clone its dense
        // storage before taking the publication snapshot.
        serde_json::to_value(self).map_err(|error| EngineError::build(error.to_string()))
    }

    fn get_digest(&self, _run_spec: &RunSpec) -> Result<Self::Digest, EngineError> {
        Ok(GammaLoopAccumulatorDigest {
            histogram_count: self.histogram_count(),
            sample_count: self.sample_count(),
            primary_histogram_name: self.primary_histogram_name().map(str::to_string),
            primary_histogram_title: self.primary_histogram_title().map(str::to_owned),
            real_mean: self.real_mean(),
            imag_mean: self.imag_mean(),
            real_error: self.real_stderr(),
            imag_error: self.imag_stderr(),
        })
    }
}

impl From<GammaLoopAccumulatorState> for GammaLoopAccumulatorDigest {
    fn from(state: GammaLoopAccumulatorState) -> Self {
        Self {
            histogram_count: state.histogram_count(),
            sample_count: state.sample_count(),
            primary_histogram_name: state.primary_histogram_name().map(str::to_string),
            primary_histogram_title: state.primary_histogram_title().map(str::to_owned),
            real_mean: state.real_mean(),
            imag_mean: state.imag_mean(),
            real_error: state.real_stderr(),
            imag_error: state.imag_stderr(),
        }
    }
}

pub(super) fn validate_histogram_bundle(
    bundle: &ObservableSnapshotBundle,
) -> Result<(), EngineError> {
    bundle
        .validate()
        .map_err(crate::evaluation::observables::observable_error)
}

#[cfg(test)]
mod tests {
    use super::GammaLoopAccumulatorState;
    use crate::evaluation::observables::{
        ObservablePhase, ObservableSnapshotBundle, ObservableValueTransform,
    };
    use crate::evaluation::{Accumulator, VectorAccumulatorState};
    use std::collections::BTreeMap;

    #[test]
    fn dense_process_grids_must_publish_the_crate_edges() {
        let make = || {
            let mut state = GammaLoopAccumulatorState::default();
            let mut histogram =
                crate::evaluation::observables::HistogramAccumulatorState::continuous(
                    feynkit_observables::ContinuousHistogramConfig {
                        title: "x".into(),
                        type_description: "HwU".into(),
                        phase: ObservablePhase::Real,
                        value_transform: ObservableValueTransform::Identity,
                        x_min: 0.,
                        x_max: 1.,
                        log_x_axis: false,
                        log_y_axis: false,
                        include_upper_edge: false,
                        n_bins: 20,
                    },
                )
                .unwrap();
            for weight in [1., 3.] {
                histogram.fill_continuous_sample(&[(0.12, weight)]).unwrap();
                state
                    .estimate
                    .ingest_vector(&[weight, 0.], &crate::Point::new(vec![0.12], vec![], 1.))
                    .unwrap();
            }
            state
                .bundle
                .histograms
                .insert("x".into(), histogram.snapshot());
            state
        };
        let with_edges = |edge: &dyn Fn(usize) -> f64| {
            let mut state = make();
            for (i, bin) in state
                .bundle
                .histograms
                .get_mut("x")
                .unwrap()
                .bins
                .iter_mut()
                .enumerate()
            {
                bin.x_min = Some(edge(i));
                bin.x_max = Some(edge(i + 1));
            }
            state
        };
        let mut left = make();
        // A producer using the published formula (max - min) * (i / B) + min merges.
        left.merge_in_place(with_edges(&|i| (1. - 0.) * (i as f64 / 20.) + 0.))
            .unwrap();
        assert_eq!(left.sample_count(), 4);
        let snapshot = left.snapshot_bundle().unwrap();
        assert_eq!(snapshot.histograms["x"].bins[2].sum_weights, 8.);
        assert_eq!(snapshot.histograms["x"].bins[2].sum_weights_squared, 20.);
        // i * ((max - min) / B) + min differs by one binary64 spacing at bin 2 and
        // is rejected without changing either the estimate or the histogram.
        let rounded = with_edges(&|i| i as f64 * 0.05);
        assert_ne!(
            snapshot.histograms["x"].bins[2].x_max,
            rounded.bundle.histograms["x"].bins[2].x_max
        );
        let before = left.to_persistent_json().unwrap();
        assert!(left.merge_in_place(rounded).is_err());
        assert_eq!(left.to_persistent_json().unwrap(), before);
    }

    fn state(
        histogram_sum_weights: f64,
        histogram_sum_weights_squared: f64,
        histogram_sample_count: usize,
        estimate_real_sum: f64,
        estimate_real_sq_sum: f64,
        estimate_count: i64,
    ) -> GammaLoopAccumulatorState {
        let mut histogram = crate::evaluation::observables::HistogramAccumulatorState::continuous(
            feynkit_observables::ContinuousHistogramConfig {
                title: "pt".into(),
                type_description: "HwU".into(),
                phase: ObservablePhase::Real,
                value_transform: ObservableValueTransform::Identity,
                x_min: 0.0,
                x_max: 1.0,
                log_x_axis: false,
                log_y_axis: false,
                include_upper_edge: false,
                n_bins: 1,
            },
        )
        .unwrap();
        if histogram_sample_count == 1 {
            histogram
                .fill_continuous_sample(&[(0.5, histogram_sum_weights)])
                .unwrap();
        } else {
            let half = histogram_sum_weights / 2.0;
            let spread = (histogram_sum_weights_squared / 2.0 - half * half).sqrt();
            histogram
                .fill_continuous_sample(&[(0.5, half + spread)])
                .unwrap();
            histogram
                .fill_continuous_sample(&[(0.5, half - spread)])
                .unwrap();
            for _ in 2..histogram_sample_count {
                histogram.fill_continuous_sample(&[]).unwrap();
            }
        }
        let histogram = histogram.snapshot();
        GammaLoopAccumulatorState {
            bundle: ObservableSnapshotBundle {
                definition: None,
                histograms: BTreeMap::from([("pt".into(), histogram)]),
            },
            estimate: test_estimate(estimate_real_sum, estimate_real_sq_sum, estimate_count),
            ..Default::default()
        }
    }

    fn test_estimate(sum: f64, sum_sq: f64, count: i64) -> VectorAccumulatorState {
        let mut estimate = VectorAccumulatorState::from_config(
            vec!["real".to_string(), "imag".to_string()],
            crate::core::TrainingProjection::Norm,
            None,
            Default::default(),
        );
        estimate.components[0].state.count = count;
        estimate.components[0].state.sum_weighted_value = sum;
        estimate.components[0].state.sum_abs = sum.abs();
        estimate.components[0].state.sum_sq = sum_sq;
        estimate.components[1].state.count = count;
        estimate.projection_mut().state.count = count;
        estimate.projection_mut().state.sum_weighted_value = sum.abs();
        estimate.projection_mut().state.sum_abs = sum.abs();
        estimate.projection_mut().state.sum_sq = sum_sq;
        estimate
    }

    #[test]
    fn empty_state_accepts_first_non_empty_merge() {
        let mut left = GammaLoopAccumulatorState::default();
        let right = state(4.0, 20.0, 2, 6.0, 20.0, 2);

        left.merge(right.clone()).unwrap();

        assert_eq!(left.histogram_count(), 1);
        assert_eq!(left.sample_count(), 2);
        assert_eq!(left.real_mean(), 3.0);
        assert_eq!(left.primary_histogram_name(), Some("pt"));
    }

    #[test]
    fn compact_payload_preserves_complete_observables_and_distinct_names() {
        let mut original = state(4.0, 20.0, 2, 6.0, 20.0, 2);
        original
            .bundle
            .histograms
            .insert("pt_fine".into(), original.bundle.histograms["pt"].clone());
        let original = crate::AccumulatorState::Gammaloop(Box::new(original));
        crate::evaluation::accumulator_payload::queue_roundtrip(&original);
        let payload = crate::evaluation::accumulator_payload::encode(&original).unwrap();
        let restored = crate::evaluation::accumulator_payload::AccumulatorPayload::Compact(payload)
            .decode()
            .unwrap();
        assert_eq!(restored.to_json().unwrap(), original.to_json().unwrap());
    }

    #[test]
    fn cleared_bundle_preserves_layout_and_zeros_counts() {
        let original = state(4.0, 20.0, 2, 6.0, 20.0, 2).bundle;

        let cleared = GammaLoopAccumulatorState::empty_layout(&original, false).unwrap();

        let histogram = cleared.histograms.get("pt").unwrap();
        assert_eq!(histogram.title, "pt");
        assert_eq!(histogram.type_description, "HwU");
        assert_eq!(histogram.sample_count, 0);
        assert_eq!(histogram.bins[0].entry_count, 0);
        assert_eq!(histogram.bins[0].sum_weights, 0.0);
        assert_eq!(histogram.bins[0].sum_weights_squared, 0.0);
        assert_eq!(histogram.statistics.in_range_entry_count, 0);
    }

    #[test]
    fn merge_combines_bundle_and_estimate() {
        let mut left = state(4.0, 20.0, 2, 6.0, 20.0, 2);
        let right = state(2.0, 4.0, 1, 1.0, 1.0, 1);

        left.merge(right).unwrap();

        assert_eq!(left.sample_count(), 3);
        assert_eq!(left.real_mean(), 7.0 / 3.0);
        assert_eq!(
            left.primary_histogram()
                .expect("primary histogram")
                .sample_count,
            3
        );
    }
    #[test]
    fn histogram_overflow_rejects_the_complete_merge() {
        let mut left = state(0.0, 1.2e308, 2, 0.0, 1.2e308, 2);
        let before = left.to_persistent_json().unwrap();
        let right = left.clone();
        assert!(left.merge(right).is_err());
        assert_eq!(left.to_persistent_json().unwrap(), before);
        let mut invalid = state(1.0, 1.0, 1, 1.0, 1.0, 1);
        invalid.bundle.histograms.get_mut("pt").unwrap().bins[0].sum_weights = f64::NAN;
        assert!(invalid.validate_values().is_err());
    }
}
