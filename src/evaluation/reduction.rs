//! Runtime-owned weighting and reduction of independent sample outputs.
use super::{AccumulatorState, Batch, BatchResult, EvalBatchOptions, Evaluator};
use crate::core::{AccumulatorConfig, EngineError};

/// One original draw. Numerical values and current observable snapshots are unweighted;
/// sparse observable contributions already include the outer weight. Both are
/// masked and reduced by the host after coalescing correlated fills per bin.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SampleOutput {
    pub values: Vec<f64>,
    #[serde(default, rename = "details", skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<super::SampleEvaluation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<gammaboard_process::SampleDiagnostics>,
    #[cfg(feature = "symbolica")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observables: Option<crate::evaluation::observables::ObservableSnapshotBundle>,
    #[cfg(feature = "symbolica")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observable_sample: Option<crate::evaluation::observables::SampleContribution>,
}
impl SampleOutput {
    pub fn values(values: Vec<f64>) -> Self {
        Self {
            values,
            evaluation: None,
            diagnostics: None,
            #[cfg(feature = "symbolica")]
            observables: None,
            #[cfg(feature = "symbolica")]
            observable_sample: None,
        }
    }
}

pub(super) fn evaluate_batch<T: Evaluator + ?Sized>(
    evaluator: &mut T,
    batch: &Batch,
    config: &AccumulatorConfig,
    options: EvalBatchOptions<'_>,
) -> Result<BatchResult, EngineError> {
    let native = matches!(config, AccumulatorConfig::Gammaloop);
    let components = if native {
        vec!["real".into(), "imag".into()]
    } else {
        config.components().unwrap_or(&["value".into()]).to_vec()
    };
    options.validate(batch.len(), &components)?;
    let conditional = options.stratification.and_then(|(plan, labels)| {
        plan.probabilities
            .as_deref()
            .map(|probabilities| (labels, probabilities))
    });
    let projection = evaluator.training_projection();
    let mut observable = native.then(|| super::GammaLoopAccumulatorState {
        training_projection: projection.clone(),
        training_auxiliary: matches!(
            projection,
            super::ObservableTrainingProjection::AbsSq
                | super::ObservableTrainingProjection::Component(_)
        )
        .then(|| {
            Box::new(super::ScalarAccumulatorState::from_config(
                None,
                crate::core::AccumulatorMomentConfig::MaxOrder4,
            ))
        }),
        ..Default::default()
    });
    let mut raw = Vec::with_capacity(batch.len() * components.len());
    let mut feedback =
        (native && options.require_training_values).then(|| Vec::with_capacity(batch.len()));
    let mut training_moments = options.stratification.map(|(plan, _)| {
        vec![super::accumulator::TrainingMoments::default(); plan.partition.centers().len()]
    });
    #[cfg(feature = "symbolica")]
    let mut histograms = Vec::new();
    #[cfg(feature = "symbolica")]
    let mut sparse: Option<super::observables::EventProcessingRuntime> = None;
    #[cfg(feature = "symbolica")]
    let mut sparse_strata: Vec<super::observables::EventProcessingRuntime> = Vec::new();
    let mut count = 0;
    let request = super::contract::plan(&evaluator.descriptor(), config)?;
    super::evaluate_requested(evaluator, batch, &request, &mut |sample| {
        let point = batch
            .points()
            .get(count)
            .ok_or_else(|| EngineError::eval("evaluator emitted more results than inputs"))?;
        if sample.values.len() != request.components.len()
            || sample.values.iter().any(|x| !x.is_finite())
        {
            return Err(EngineError::eval("invalid per-sample evaluator values"));
        }
        // The native request may append a named training component; estimates,
        // strata and partitions use real and imag only.
        let estimated = &sample.values[..components.len()];
        if let Some(state) = &mut observable {
            let assignment = options.stratum_assignment(count, estimated)?;
            let matched = assignment.is_none_or(|(a, b)| a == b);
            let gated = if matched { estimated } else { &[0.; 2] };
            state.estimate.ingest_vector_with_details(
                gated,
                point,
                sample.evaluation.as_ref(),
                assignment,
            )?;
            let projected = match projection.component() {
                // `plan` requests the training component after real and imag.
                Some(_) => sample.values[2],
                None => projection
                    .project(estimated[0], estimated[1])
                    .expect("complex training projection"),
            };
            if let Some(moments) = &mut training_moments {
                let label = options.stratification.expect("partitioned diagnostics").1[count];
                moments[label].add(if matched {
                    projected * point.total_weight()
                } else {
                    0.0
                })?;
            }
            if let Some(aux) = &mut state.training_auxiliary {
                aux.add_sample_without_discrete_projection(
                    if matched { projected } else { 0. },
                    point,
                )?;
            }
            if let Some(values) = &mut feedback {
                values.push(projected * point.total_weight());
            }
            if let Some(diagnostics) = sample.diagnostics {
                state.diagnostics.merge_in_place(diagnostics.into());
            }
            #[cfg(feature = "symbolica")]
            {
                if let Some(contribution) = sample.observable_sample {
                    use super::observables::observable_error;
                    if sample.observables.is_some() || (count > 0 && sparse.is_none()) {
                        return Err(EngineError::eval("mixed observable representations"));
                    }
                    if sparse.is_none() {
                        if let Some((_, probabilities)) = conditional {
                            sparse_strata = probabilities
                                .iter()
                                .map(|_| contribution.definition.worker())
                                .collect();
                        }
                        sparse = Some(contribution.definition.worker());
                    }
                    // Validate before masking, without forming second moments prematurely.
                    let sample = if matched {
                        contribution.sample
                    } else {
                        contribution
                            .sample
                            .validate(&contribution.definition)
                            .map_err(observable_error)?;
                        super::observables::ObservableSample::new(
                            &contribution.definition,
                            Vec::new(),
                        )
                        .map_err(observable_error)?
                    };
                    sparse
                        .as_mut()
                        .unwrap()
                        .accumulate_contribution(&sample)
                        .map_err(observable_error)?;
                    if let Some((labels, _)) = conditional {
                        sparse_strata[labels[count]]
                            .accumulate_contribution(&sample)
                            .map_err(observable_error)?;
                    }
                } else {
                    if sparse.is_some() {
                        return Err(EngineError::eval("mixed observable representations"));
                    }
                    let mut bundle = sample.observables.ok_or_else(|| {
                        EngineError::eval("observable evaluator must emit one bundle per sample")
                    })?;
                    validate_sample_bundle(&bundle)?;
                    if count == 0 {
                        state.bundle =
                            super::GammaLoopAccumulatorState::empty_layout(&bundle, false)?;
                        if let Some((_, probabilities)) = conditional {
                            histograms = vec![state.bundle.clone(); probabilities.len()];
                        }
                    }
                    if !matched {
                        bundle = super::GammaLoopAccumulatorState::empty_layout(&bundle, true)?;
                    }
                    rescale_bundle(&mut bundle, point.total_weight())?;
                    state
                        .bundle
                        .merge_in_place(&bundle)
                        .map_err(|e| EngineError::eval(e.to_string()))?;
                    if let Some((labels, probabilities)) = conditional {
                        let k = labels[count];
                        rescale_bundle(&mut bundle, probabilities[k])?;
                        histograms[k]
                            .merge_in_place(&bundle)
                            .map_err(|e| EngineError::eval(e.to_string()))?;
                    }
                }
            }
            #[cfg(not(feature = "symbolica"))]
            return Err(EngineError::eval(
                "observable reduction requires the symbolica feature",
            ));
        }
        raw.extend_from_slice(estimated);
        count += 1;
        Ok(())
    })?;
    if count != batch.len() {
        return Err(EngineError::eval(
            "evaluator must emit exactly one result per input",
        ));
    }
    let result = if let Some(mut state) = observable {
        #[cfg(feature = "symbolica")]
        if let Some(mut worker) = sparse {
            state.observable_batch = Some(super::observables::BatchContribution {
                definition: worker.definition().clone(),
                delta: worker.take_delta(),
            });
        }
        state.estimate.partition = options.partition_diagnostics(&raw, 2)?;
        if let Some(partition) = &mut state.estimate.partition {
            partition.training_moments = training_moments;
        }
        state.validate_stratified_samples(count as i64)?;
        state.validate_values()?;
        let accumulator = if conditional.is_some() {
            let result = super::stratification::accumulate_values(
                batch,
                &components,
                &raw,
                config,
                EvalBatchOptions {
                    require_training_values: false,
                    ..options
                },
            )?;
            let AccumulatorState::Stratified(mut stratified) = result.accumulator else {
                unreachable!()
            };
            stratified.pooled = Some(Box::new(state));
            #[cfg(feature = "symbolica")]
            {
                stratified.histograms = histograms;
                stratified.histogram_batches = sparse_strata
                    .into_iter()
                    .map(|mut worker| super::observables::BatchContribution {
                        definition: worker.definition().clone(),
                        delta: worker.take_delta(),
                    })
                    .collect();
            }
            stratified.validate()?;
            AccumulatorState::Stratified(stratified)
        } else {
            AccumulatorState::Gammaloop(Box::new(state))
        };
        BatchResult::new(options.feedback(feedback, &raw, 2)?, accumulator)
    } else {
        super::stratification::accumulate_values(batch, &components, &raw, config, options)?
    };
    result.validate_for_batch(batch.len(), options.require_training_values)?;
    Ok(result)
}

#[cfg(feature = "symbolica")]
fn rescale_bundle(
    bundle: &mut crate::evaluation::observables::ObservableSnapshotBundle,
    factor: f64,
) -> Result<(), EngineError> {
    for histogram in bundle.histograms.values_mut() {
        histogram
            .rescale(factor)
            .map_err(super::observables::observable_error)?;
    }
    Ok(())
}

#[cfg(feature = "symbolica")]
pub(super) fn validate_sample_bundle(
    bundle: &crate::evaluation::observables::ObservableSnapshotBundle,
) -> Result<(), EngineError> {
    bundle
        .validate()
        .map_err(super::observables::observable_error)?;
    for histogram in bundle.histograms.values() {
        if histogram.sample_count != 1 {
            return Err(EngineError::eval(
                "observable output must describe exactly one sample",
            ));
        }
        for bin in histogram
            .bins
            .iter()
            .chain([&histogram.underflow_bin, &histogram.overflow_bin])
        {
            let squared = bin.sum_weights * bin.sum_weights;
            if !squared.is_finite()
                || !bin.sum_weights_squared.is_finite()
                || (squared - bin.sum_weights_squared).abs()
                    > 1e-12 * squared.max(f64::MIN_POSITIVE)
            {
                return Err(EngineError::eval(
                    "observable second moment must square the complete sample contribution",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "symbolica"))]
mod tests {
    use super::*;
    use crate::evaluation::EvaluatorBatch;
    use crate::evaluation::observables::{
        HistogramAccumulatorState, ObservablePhase, ObservableSnapshotBundle,
        ObservableValueTransform,
    };
    use crate::{Domain, Point};

    struct Fixture {
        extra: isize,
        bad_moment: bool,
    }
    impl Evaluator for Fixture {
        fn descriptor(&self) -> crate::EvaluatorDescriptor {
            let mut d = crate::EvaluatorDescriptor::complex(
                Domain::continuous(1),
                super::super::ObservableTrainingProjection::Abs,
            );
            d.observables = true;
            d.details = false;
            d
        }
        fn evaluate(
            &mut self,
            batch: &Batch,
            _: &crate::EvaluationRequest,
            emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            for i in 0..(batch.len() as isize + self.extra).max(0) as usize {
                let i = batch.points()[i % batch.len()].continuous[0] as usize;
                let mut histogram = HistogramAccumulatorState::continuous(
                    feynkit_observables::ContinuousHistogramConfig {
                        title: "observable".into(),
                        type_description: "HwU".into(),
                        phase: ObservablePhase::Real,
                        value_transform: ObservableValueTransform::Identity,
                        x_min: 0.,
                        x_max: 1.,
                        log_x_axis: false,
                        log_y_axis: false,
                        include_upper_edge: false,
                        n_bins: 1,
                    },
                )
                .unwrap();
                let g = (i % 7) as f64 - 2.;
                // Several correlated fills from one draw, including flow bins.
                histogram
                    .fill_continuous_sample(&[(0.5, 10.), (0.5, g - 10.), (-1., 2. * g), (2., -g)])
                    .unwrap();
                let mut histogram = histogram.snapshot();
                if self.bad_moment {
                    histogram.bins[0].sum_weights_squared += 1.;
                }
                let mut sample =
                    SampleOutput::values(vec![if i.is_multiple_of(4) { -1. } else { 1. }, 0.]);
                sample.observables = Some(ObservableSnapshotBundle {
                    definition: None,
                    histograms: [("g".into(), histogram)].into(),
                });
                emit(sample)?;
            }
            Ok(())
        }
    }
    fn fixture() -> Fixture {
        Fixture {
            extra: 0,
            bad_moment: false,
        }
    }
    fn plan() -> crate::core::StratificationPlan {
        crate::core::StratificationPlan {
            proposal_id: "observables".into(),
            partition: crate::core::StratificationConfig::Voronoi {
                domain: Domain::strata(vec![2]),
                centers: [(vec![0], vec![-1., 0.]), (vec![1], vec![1., 0.])].into(),
                scales: None,
            },
            probabilities: Some(vec![0.2, 0.8]),
            components: vec!["real".into(), "imag".into()],
        }
    }
    #[test]
    fn sparse_and_dense_draws_apply_outer_weights_and_stratum_probabilities_once() {
        use crate::evaluation::observables::*;
        struct SingleBin {
            definition: ObservableBundleDefinition,
            sparse: bool,
        }
        impl Evaluator for SingleBin {
            fn descriptor(&self) -> crate::EvaluatorDescriptor {
                fixture().descriptor()
            }
            fn evaluate(
                &mut self,
                batch: &Batch,
                _: &crate::EvaluationRequest,
                emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
            ) -> Result<(), EngineError> {
                for point in batch.points() {
                    let value = point.continuous[0];
                    let weight = if self.sparse {
                        point.total_weight()
                    } else {
                        1.
                    };
                    let sample = ObservableSample::new(
                        &self.definition,
                        vec![HistogramSample {
                            observable_index: 0,
                            bins: vec![BinContribution {
                                index: 0,
                                weight,
                                entry_count: 1,
                                mitigated_fill_count: 0,
                            }],
                            statistics: HistogramStatisticsSnapshot {
                                in_range_entry_count: 1,
                                ..Default::default()
                            },
                        }],
                    )
                    .unwrap();
                    let mut output = SampleOutput::values(vec![value, 0.]);
                    if self.sparse {
                        output.observable_sample = Some(SampleContribution {
                            definition: self.definition.clone(),
                            sample,
                        });
                    } else {
                        let mut receiver = self.definition.accumulator();
                        receiver.accumulate_sample(&sample).unwrap();
                        output.observables = Some(receiver.snapshot_bundle());
                    }
                    emit(output)?;
                }
                Ok(())
            }
        }
        let definition=ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},"observables":{"h":{"quantity":"x","x_min":0.,"x_max":1.,"n_bins":1}}})).unwrap()).unwrap();
        let mut plan = plan();
        plan.probabilities = Some(vec![0.25, 0.75]);
        let config = AccumulatorConfig::Gammaloop;
        for (values, weights, expected) in [
            (vec![-1.], vec![16.], 16.),
            (vec![1.], vec![16.], 0.),
            (vec![-1.], vec![0.], 0.),
            (vec![-1.], vec![-2.], -2.),
        ] {
            let labels = vec![0; values.len()];
            let batch = Batch::from_iter(
                values
                    .into_iter()
                    .zip(weights)
                    .map(|(value, weight)| Point::new(vec![value], vec![], weight)),
            );
            for sparse in [false, true] {
                let mut evaluator = SingleBin {
                    definition: definition.clone(),
                    sparse,
                };
                let mut numeric = vec![];
                evaluator
                    .evaluate(
                        &batch,
                        &crate::EvaluationRequest::values(["real", "imag"]),
                        &mut |row| {
                            numeric.push(row.values[0]);
                            Ok(())
                        },
                    )
                    .unwrap();
                assert_eq!(numeric[0], batch.points()[0].continuous[0]);
                // Signed and zero outer weights are valid for pooled observables.
                // The stratified estimator requires positive proposal weights.
                if batch.points()[0].total_weight() <= 0. {
                    let result = evaluator
                        .eval_batch(&batch, &config, EvalBatchOptions::default())
                        .unwrap();
                    let histogram = result
                        .accumulator
                        .gammaloop()
                        .unwrap()
                        .snapshot_bundle()
                        .unwrap();
                    assert_eq!(histogram.histograms["h"].bins[0].sum_weights, expected);
                    assert_eq!(histogram.histograms["h"].sample_count, 1);
                    continue;
                }
                let result = evaluator
                    .eval_batch(
                        &batch,
                        &config,
                        EvalBatchOptions {
                            require_training_values: true,
                            stratification: Some((&plan, &labels)),
                        },
                    )
                    .unwrap();
                let AccumulatorState::Stratified(state) = result.accumulator else {
                    unreachable!()
                };
                let pooled = state.pooled.as_ref().unwrap().snapshot_bundle().unwrap();
                let conditional = state.conditional_histograms().unwrap();
                assert_eq!(pooled.histograms["h"].bins[0].sum_weights, expected);
                assert_eq!(
                    conditional[0].histograms["h"].bins[0].sum_weights,
                    expected * 0.25
                );
                assert_eq!(conditional[0].histograms["h"].sample_count, 1);
                assert_eq!(conditional[1].histograms["h"].sample_count, 0);
            }
        }
    }
    #[test]
    fn arbitrary_observables_flows_merges_and_exports_use_conditional_errors() {
        let plan = plan();
        let labels: Vec<_> = (0..128).map(|i| usize::from(i >= 48)).collect();
        let points: Vec<_> = labels
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                Point::new(
                    vec![i as f64],
                    vec![],
                    2. / plan.probabilities.as_ref().unwrap()[k],
                )
            })
            .collect();
        let whole = fixture()
            .eval_batch(
                &Batch::new(points.clone()),
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: Some((&plan, &labels)),
                },
            )
            .unwrap();
        let mut merged = AccumulatorState::Stratified(Box::new(
            super::super::accumulator::StratifiedAccumulatorState::new(
                plan.clone(),
                AccumulatorConfig::Gammaloop,
            )
            .unwrap(),
        ));
        for (points, labels) in points.chunks(11).zip(labels.chunks(11)) {
            let part = fixture()
                .eval_batch(
                    &Batch::new(points.to_vec()),
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions {
                        require_training_values: false,
                        stratification: Some((&plan, labels)),
                    },
                )
                .unwrap();
            merged.merge(part.accumulator).unwrap();
            // Recovery in the middle of processing preserves each population.
            merged = serde_json::from_value(serde_json::to_value(&merged).unwrap()).unwrap();
        }
        let expected: Vec<Vec<f64>> = (0..2)
            .map(|k| {
                labels
                    .iter()
                    .enumerate()
                    .filter(|(_, label)| **label == k)
                    .map(|(i, _)| {
                        if usize::from(!i.is_multiple_of(4)) == k {
                            2. * ((i % 7) as f64 - 2.)
                        } else {
                            0.
                        }
                    })
                    .collect()
            })
            .collect();
        let mean: f64 = expected
            .iter()
            .map(|v| v.iter().sum::<f64>() / v.len() as f64)
            .sum();
        let variance: f64 = expected
            .iter()
            .map(|v| {
                let n = v.len() as f64;
                let mean = v.iter().sum::<f64>() / n;
                v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n * (n - 1.))
            })
            .sum();
        for state in [&whole.accumulator, &merged] {
            crate::evaluation::accumulator_payload::queue_roundtrip(state);
            let payload = crate::services::results::observable_payload(state).unwrap();
            let h = &payload["histograms"]["g"];
            assert_eq!(h["stratum_sample_counts"], serde_json::json!([48, 80]));
            for (bin, factor) in [
                (&h["bins"][0], 1.),
                (&h["underflow_bin"], 2.),
                (&h["overflow_bin"], -1.),
            ] {
                assert!((bin["estimate"]["mean"].as_f64().unwrap() - mean * factor).abs() < 1e-12);
                assert!(
                    (bin["estimate"]["error"].as_f64().unwrap() - variance.sqrt() * factor.abs())
                        .abs()
                        < 1e-12
                );
            }
            for (k, values) in expected.iter().enumerate() {
                let n = values.len() as f64;
                let s = values.iter().sum::<f64>();
                let q = values.iter().map(|v| v * v).sum::<f64>();
                let p = plan.probabilities.as_ref().unwrap()[k];
                let bin = &h["strata"][k]["bins"][0];
                assert!((bin["estimate"]["mean"].as_f64().unwrap() - s / n).abs() < 1e-12);
                assert!(
                    (bin["estimate"]["error"].as_f64().unwrap()
                        - ((q - s * s / n) / (n * (n - 1.))).sqrt())
                    .abs()
                        < 1e-12
                );
                assert!((bin["pooled"]["mean"].as_f64().unwrap() - s / (p * 128.)).abs() < 1e-12);
                assert!(
                    (bin["pooled"]["error"].as_f64().unwrap()
                        - ((q - s * s / 128.) / (128. * 127.)).sqrt() / p)
                        .abs()
                        < 1e-12
                );
                assert_eq!(
                    payload["strata"][k]["sample_count"].as_u64().unwrap(),
                    values.len() as u64
                );
            }
            let exported = crate::services::results::histogram_hwu(&payload).unwrap();
            let row: Vec<f64> = exported
                .lines()
                .find(|l| l.starts_with("  "))
                .unwrap()
                .split_whitespace()
                .map(|s| s.parse().unwrap())
                .collect();
            assert!((row[2] - mean).abs() < 1e-8);
            assert!((row[3] - variance.sqrt()).abs() < 1e-8);
            let combined = crate::services::results::combine_independent_observables(&[
                ("left", 2., Some(state)),
                ("right", -1., Some(state)),
            ])
            .unwrap();
            assert!(
                (combined["histograms"]["g"]["bins"][0]["value"]
                    .as_f64()
                    .unwrap()
                    - mean)
                    .abs()
                    < 1e-12
            );
            assert!(
                (combined["histograms"]["g"]["bins"][0]["error"]
                    .as_f64()
                    .unwrap()
                    - (5. * variance).sqrt())
                .abs()
                    < 1e-12
            );
        }
    }
    #[test]
    fn result_count_and_sample_moments_are_enforced_before_publication() {
        let batch = Batch::new(vec![Point::new(vec![0.], vec![], 1.); 2]);
        for mut evaluator in [
            Fixture {
                extra: -1,
                bad_moment: false,
            },
            Fixture {
                extra: 1,
                bad_moment: false,
            },
            Fixture {
                extra: 0,
                bad_moment: true,
            },
        ] {
            assert!(
                evaluator
                    .eval_batch(
                        &batch,
                        &AccumulatorConfig::Gammaloop,
                        EvalBatchOptions::default()
                    )
                    .is_err()
            );
        }
        let plan = plan();
        let result = fixture()
            .eval_batch(
                &batch,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: Some((&plan, &[0, 0])),
                },
            )
            .unwrap();
        let payload = crate::services::results::observable_payload(&result.accumulator).unwrap();
        assert!(payload["histograms"]["g"]["bins"][0]["estimate"]["mean"].is_null());
        assert!(payload["histograms"]["g"]["bins"][0]["estimate"]["error"].is_null());
        assert!(crate::services::results::histogram_hwu(&payload).is_err());
    }

    mod observable_components {
        use super::*;
        use crate::evaluation::Accumulator;
        use crate::evaluation::evaluator::gammaloop::{
            BinSelector, CombinationProjection, ObservableComponent, TrainingProjection,
        };
        use crate::evaluation::observables::*;

        /// Two-bin hemispheres `b` beside an unrelated histogram `a`.
        fn definition() -> ObservableBundleDefinition {
            ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({
                "quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},
                "observables":{
                    "a":{"quantity":"x","x_min":0.,"x_max":1.,"n_bins":3},
                    "b":{"quantity":"x","x_min":-1.,"x_max":1.,"n_bins":2,"include_upper_edge":true}}
            })).unwrap()).unwrap()
        }

        /// F − B over `b`.
        fn afb(projection: CombinationProjection) -> ObservableComponent {
            ObservableComponent {
                observable: "b".into(),
                bins: vec![(1.into(), 1.0), (0.into(), -1.0)],
                projection,
            }
        }

        fn index(definition: &ObservableBundleDefinition, name: &str) -> usize {
            definition
                .histograms()
                .position(|(candidate, _)| candidate == name)
                .unwrap()
        }

        /// Draw `i` fills `b` with these unweighted `(bin, value)` pairs; `None`
        /// leaves `b` absent while `a` still records the draw.
        const DRAWS: [Option<&[(usize, f64)]>; 4] = [
            Some(&[(0, 1.0), (1, 3.0)]),
            None,
            Some(&[(0, 2.0), (3, 7.0)]),
            Some(&[(1, 5.0)]),
        ];

        /// Mirrors the GammaLoop evaluator: `afb` is formed from each draw's
        /// prepared sample, which is only emitted when histograms are requested.
        struct Hemispheres {
            definition: ObservableBundleDefinition,
            projection: TrainingProjection,
            afb: ObservableComponent,
            requests: Vec<crate::EvaluationRequest>,
        }

        impl Hemispheres {
            fn new(projection: TrainingProjection, afb: CombinationProjection) -> Self {
                Self {
                    definition: definition(),
                    projection,
                    afb: self::afb(afb),
                    requests: Vec::new(),
                }
            }
        }

        impl Evaluator for Hemispheres {
            fn descriptor(&self) -> crate::EvaluatorDescriptor {
                let mut d = crate::EvaluatorDescriptor::complex(
                    Domain::continuous(1),
                    self.projection.clone(),
                );
                d.components.push("afb".into());
                d.observables = true;
                d
            }
            fn evaluate(
                &mut self,
                batch: &Batch,
                request: &crate::EvaluationRequest,
                emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
            ) -> Result<(), EngineError> {
                self.requests.push(request.clone());
                let afb = self
                    .afb
                    .bind("afb", &self.definition)
                    .map_err(EngineError::eval)?;
                let (a, b) = (index(&self.definition, "a"), index(&self.definition, "b"));
                for point in batch.points() {
                    let weight = point.total_weight();
                    let fill = |observable_index, bins: &[(usize, f64)]| HistogramSample {
                        observable_index,
                        bins: bins
                            .iter()
                            .map(|&(index, value)| BinContribution {
                                index,
                                weight: value * weight,
                                entry_count: 1,
                                mitigated_fill_count: 0,
                            })
                            .collect(),
                        statistics: HistogramStatisticsSnapshot {
                            in_range_entry_count: bins.iter().filter(|(i, _)| *i < 2).count(),
                            ..Default::default()
                        },
                    };
                    let mut histograms = vec![fill(a, &[(1, 1.0)])];
                    if let Some(bins) = DRAWS[point.continuous[0] as usize] {
                        histograms.push(fill(b, bins));
                    }
                    histograms.sort_by_key(|histogram| histogram.observable_index);
                    let sample = ObservableSample::new(&self.definition, histograms)
                        .map_err(observable_error)?;
                    let mut output = SampleOutput::values(
                        request
                            .components
                            .iter()
                            .map(|name| match name.as_str() {
                                "real" => Ok(100.0),
                                "imag" => Ok(-100.0),
                                "afb" => afb.value(&sample, weight).map_err(EngineError::from),
                                _ => unreachable!("validated request"),
                            })
                            .collect::<Result<Vec<_>, EngineError>>()?,
                    );
                    if request.observables {
                        output.observable_sample = Some(SampleContribution {
                            definition: self.definition.clone(),
                            sample,
                        });
                    }
                    emit(output)?;
                }
                Ok(())
            }
        }

        fn batch(draws: &[(usize, f64)]) -> Batch {
            Batch::from_iter(
                draws
                    .iter()
                    .map(|&(draw, weight)| Point::new(vec![draw as f64], vec![], weight)),
            )
        }

        fn evaluate(
            evaluator: &mut Hemispheres,
            config: &AccumulatorConfig,
            draws: &[(usize, f64)],
        ) -> Result<BatchResult, EngineError> {
            evaluator.eval_batch(
                &batch(draws),
                config,
                EvalBatchOptions {
                    require_training_values: true,
                    stratification: None,
                },
            )
        }

        fn gammaloop_state(
            projection: TrainingProjection,
            draws: &[(usize, f64)],
        ) -> crate::evaluation::GammaLoopAccumulatorState {
            let mut evaluator = Hemispheres::new(projection, CombinationProjection::Real);
            evaluate(&mut evaluator, &AccumulatorConfig::Gammaloop, draws)
                .unwrap()
                .accumulator
                .gammaloop()
                .unwrap()
                .clone()
        }

        // Unweighted F − B per draw: 3 − 1, absent, −2 (overflow unselected), 5.
        const SIGNED: [(usize, f64); 5] = [(0, 2.0), (1, 4.0), (2, 0.5), (3, -3.0), (0, 0.0)];
        const PROJECTIONS: [(CombinationProjection, [f64; 5]); 3] = [
            (CombinationProjection::Real, [2.0, 0.0, -2.0, 5.0, 0.0]),
            (CombinationProjection::Abs, [2.0, 0.0, 2.0, 5.0, 0.0]),
            // w·c², not (w·c)².
            (CombinationProjection::AbsSq, [4.0, 0.0, 4.0, 25.0, 0.0]),
        ];

        fn feedback(unweighted: &[f64]) -> Vec<f64> {
            SIGNED
                .iter()
                .zip(unweighted)
                .map(|(&(_, weight), value)| value * weight)
                .collect()
        }

        /// Plain statistics of these unweighted values at the [`SIGNED`] draws.
        fn reference(unweighted: &[f64]) -> crate::evaluation::ScalarAccumulatorState {
            let mut reference = crate::evaluation::ScalarAccumulatorState::plain();
            for (&(draw, weight), &value) in SIGNED.iter().zip(unweighted) {
                reference
                    .add_sample(value, &Point::new(vec![draw as f64], vec![], weight))
                    .unwrap();
            }
            reference
        }

        #[test]
        fn gammaloop_accumulators_train_on_the_component_beside_the_complex_estimate() {
            let real_mean = gammaloop_state(TrainingProjection::Real, &SIGNED).real_mean();
            for (projection, unweighted) in PROJECTIONS {
                let mut evaluator =
                    Hemispheres::new(TrainingProjection::Component("afb".into()), projection);
                let result =
                    evaluate(&mut evaluator, &AccumulatorConfig::Gammaloop, &SIGNED).unwrap();
                assert_eq!(evaluator.requests[0].components, ["real", "imag", "afb"]);
                assert!(evaluator.requests[0].observables);
                assert_eq!(
                    result.feedback.as_ref().unwrap().unmasked_values,
                    feedback(&unweighted)
                );
                let state = result.accumulator.gammaloop().unwrap();
                let reference = reference(&unweighted);
                let training = state.training_statistics().unwrap();
                assert_eq!(training.count, SIGNED.len() as i64);
                assert_eq!(training.mean(), reference.mean());
                assert_eq!(training.ess(), reference.ess());
                // The cross-section estimate does not depend on the projection.
                assert_eq!(state.real_mean(), real_mean);
                assert!(state.observable_batch.is_some());
            }
        }

        #[test]
        fn vector_and_scalar_accumulators_train_on_the_component_without_histograms() {
            for (projection, unweighted) in PROJECTIONS {
                for component in ["afb", "value"] {
                    let config = AccumulatorConfig::Vector {
                        components: vec![component.into()],
                        training_projection: crate::core::TrainingProjection::component(component),
                        discrete_projections: None,
                        moments: Default::default(),
                    };
                    let mut evaluator =
                        Hemispheres::new(TrainingProjection::Component("afb".into()), projection);
                    let result = evaluate(&mut evaluator, &config, &SIGNED).unwrap();
                    // A scalar `value` is the named training component.
                    assert_eq!(evaluator.requests[0].components, ["afb"]);
                    assert!(!evaluator.requests[0].observables);
                    assert_eq!(
                        result.feedback.as_ref().unwrap().unmasked_values,
                        feedback(&unweighted)
                    );
                    let AccumulatorState::Vector(state) = &result.accumulator else {
                        panic!("vector accumulators carry no observable data")
                    };
                    assert_eq!(
                        state.component(component).unwrap().state.mean(),
                        reference(&unweighted).mean()
                    );
                }
            }
        }

        #[test]
        fn cross_observable_components_train_on_the_complete_combination() {
            // `b`'s forward bin less half of `a`'s middle bin, which every draw fills
            // with 1: 3 − ½, `b` absent, `b`'s forward bin unfilled, 5 − ½.
            const CROSS: [(CombinationProjection, [f64; 5]); 3] = [
                (CombinationProjection::Real, [2.5, -0.5, -0.5, 4.5, 0.0]),
                (CombinationProjection::Abs, [2.5, 0.5, 0.5, 4.5, 0.0]),
                (CombinationProjection::AbsSq, [6.25, 0.25, 0.25, 20.25, 0.0]),
            ];
            let vector = AccumulatorConfig::vector(
                vec!["afb".into()],
                crate::core::TrainingProjection::component("afb"),
            );
            for (projection, unweighted) in CROSS {
                let mut evaluator = Hemispheres {
                    afb: ObservableComponent {
                        observable: "b".into(),
                        bins: vec![(BinSelector::qualified("a", 1), -0.5), (1.into(), 1.0)],
                        projection,
                    },
                    ..Hemispheres::new(TrainingProjection::Component("afb".into()), projection)
                };
                let native =
                    evaluate(&mut evaluator, &AccumulatorConfig::Gammaloop, &SIGNED).unwrap();
                let separate = evaluate(&mut evaluator, &vector, &SIGNED).unwrap();
                for result in [&native, &separate] {
                    assert_eq!(
                        result.feedback.as_ref().unwrap().unmasked_values,
                        feedback(&unweighted)
                    );
                }
                let reference = reference(&unweighted);
                let training = native
                    .accumulator
                    .gammaloop()
                    .unwrap()
                    .training_statistics()
                    .unwrap();
                assert_eq!(training.mean(), reference.mean());
                let AccumulatorState::Vector(state) = &separate.accumulator else {
                    panic!("vector accumulators carry no observable data")
                };
                assert_eq!(
                    state.component("afb").unwrap().state.mean(),
                    reference.mean()
                );
            }
        }

        #[test]
        fn merges_and_roundtrips_only_with_the_identical_projection() {
            let afb = || TrainingProjection::Component("afb".into());
            let whole = gammaloop_state(afb(), &[(0, 2.0), (2, 0.5)]);
            let mut merged = gammaloop_state(afb(), &[(0, 2.0)]);
            merged
                .merge_in_place(gammaloop_state(afb(), &[(2, 0.5)]))
                .unwrap();
            assert_eq!(
                merged.training_statistics().unwrap().mean(),
                whole.training_statistics().unwrap().mean()
            );
            let restored: crate::evaluation::GammaLoopAccumulatorState =
                serde_json::from_value(merged.to_persistent_json().unwrap()).unwrap();
            assert_eq!(restored.training_projection, afb());
            assert_eq!(
                restored.training_statistics().unwrap().mean(),
                whole.training_statistics().unwrap().mean()
            );
            // Definitions render through FeynKit's process-global default-field mode,
            // which concurrent tests may toggle; compare the statistics without them.
            let statistics = |state: &crate::evaluation::GammaLoopAccumulatorState| {
                fn strip(value: &mut serde_json::Value) {
                    match value {
                        serde_json::Value::Object(map) => {
                            map.remove("definition");
                            map.values_mut().for_each(strip);
                        }
                        serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
                        _ => {}
                    }
                }
                let mut value = state.to_persistent_json().unwrap();
                strip(&mut value);
                value
            };
            for other in [TrainingProjection::Real, TrainingProjection::AbsSq] {
                let mut receiver = restored.clone();
                let before = statistics(&receiver);
                assert!(
                    receiver
                        .merge_in_place(gammaloop_state(other, &[(3, 1.0)]))
                        .is_err()
                );
                assert_eq!(statistics(&receiver), before);
            }
        }

        #[test]
        fn frozen_strata_report_training_ess_from_the_component() {
            let draws = [(0, 2.0), (1, 4.0), (2, 0.5), (3, 1.0)];
            // Every value (100, −100) lies in stratum 1; the draw labelled 0 misses.
            let plan = plan();
            let result = Hemispheres::new(
                TrainingProjection::Component("afb".into()),
                CombinationProjection::Real,
            )
            .eval_batch(
                &batch(&draws),
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: true,
                    stratification: Some((&plan, &[1, 1, 1, 0])),
                },
            )
            .unwrap();
            let AccumulatorState::Stratified(state) = result.accumulator else {
                unreachable!()
            };
            // Stratum 1 holds weighted values 2·2, 4·0 and 0.5·(−2); the miss is zero.
            let expected = 5.0_f64.powi(2) / (3.0 * 17.0);
            let ess = state.training_ess_by_stratum();
            assert_eq!(ess[0], Some(0.0));
            assert!((ess[1].unwrap() - expected).abs() < 1e-15, "{ess:?}");
            assert!((state.training_ess().unwrap() - 0.75 * expected).abs() < 1e-15);
        }

        #[test]
        fn configuration_keeps_labels_and_names_components() {
            let card = r#"
                training_projection = { component = "afb" }
                [observable_components]
                afb = { observable = "c", bins = [["down", 1.0], [0, -1.0]] }
                afb_sq = { observable = "c", bins = [["down", 1.0], [0, -1.0]], projection = "abs_sq" }
            "#;
            let params: crate::evaluation::GammaLoopParams = toml::from_str(card).unwrap();
            assert_eq!(
                params.training_projection,
                TrainingProjection::Component("afb".into())
            );
            // Tasks store the configuration as written, so labels reach the dashboard.
            let stored = serde_json::to_value(&params).unwrap();
            assert_eq!(
                stored["observable_components"]["afb"],
                serde_json::json!({"observable":"c","bins":[["down",1.0],[0,-1.0]],"projection":"real"})
            );
            assert_eq!(
                serde_json::from_value::<crate::evaluation::GammaLoopParams>(stored).unwrap(),
                params
            );
            let descriptor = crate::EvaluatorConfig::Gammaloop {
                params: params.clone(),
            }
            .descriptor_for_domain(Domain::continuous(1))
            .unwrap();
            assert_eq!(descriptor.components, ["real", "imag", "afb", "afb_sq"]);
            assert_eq!(
                descriptor.scalar_projection,
                Some(TrainingProjection::Component("afb".into()))
            );
            for (card, message) in [
                (
                    r#"observable_components = { afb = { observable = "b", bins = [[0, 1.0]], projection = "imag" } }"#,
                    "identically zero",
                ),
                (
                    r#"observable_components = { afb = { observable = "b", bins = [[-1, 1.0]] } }"#,
                    "flows are B and B + 1",
                ),
            ] {
                let error = toml::from_str::<crate::evaluation::GammaLoopParams>(card)
                    .err()
                    .unwrap();
                assert!(error.to_string().contains(message), "{error}");
            }
            for (card, message) in [
                (
                    r#"observable_components = { real = { observable = "b", bins = [[0, 1.0]] } }"#,
                    "differ from real, imag and value",
                ),
                (
                    r#"training_projection = { component = "afb" }"#,
                    "not one of the evaluator's observable_components",
                ),
                (
                    r#"observable_components = { afb = { observable = "b", bins = [] } }"#,
                    "at least one weighted bin",
                ),
            ] {
                let params = toml::from_str(card).unwrap();
                let error = crate::EvaluatorConfig::Gammaloop { params }
                    .descriptor_for_domain(Domain::continuous(1))
                    .unwrap_err();
                assert!(error.to_string().contains(message), "{error}");
            }
            // The documented training-phase accumulators.
            #[derive(serde::Deserialize)]
            struct Task {
                accumulator: crate::core::tasks::StageSourceSpec<AccumulatorConfig>,
            }
            for (card, expected) in [
                (
                    r#"accumulator = { config = { kind = "vector", components = ["afb"], training_projection = { kind = "component", name = "afb" } } }"#,
                    AccumulatorConfig::vector(
                        vec!["afb".into()],
                        crate::core::TrainingProjection::component("afb"),
                    ),
                ),
                (
                    r#"accumulator = { config = "scalar" }"#,
                    AccumulatorConfig::scalar(),
                ),
            ] {
                let task: Task = toml::from_str(card).unwrap();
                assert!(matches!(
                    task.accumulator,
                    crate::core::tasks::StageSourceSpec::Config { config } if config == expected
                ));
            }
            // Accumulator states persist the projection through both codecs.
            for codec in ["json", "bincode"] {
                let value = TrainingProjection::Component("afb".into());
                let restored: TrainingProjection = if codec == "json" {
                    serde_json::from_value(serde_json::to_value(&value).unwrap()).unwrap()
                } else {
                    let bytes =
                        bincode::serde::encode_to_vec(&value, bincode::config::standard()).unwrap();
                    bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                        .unwrap()
                        .0
                };
                assert_eq!(restored, value);
            }
        }

        #[test]
        fn qualified_components_validate_when_configured_and_average_only_linearly() {
            let grouped = |projection: &str| {
                toml::from_str::<crate::EvaluatorConfig>(&format!(
                    "kind = 'group_mean'\nviews = 2\nchild = {{ kind = 'gammaloop', \
                     state_folder = '/missing', observable_components = {{ ratio = {{ \
                     observable = 'b', bins = [[1, 1.0], [{{ observable = 'a', bin = 1 }}, -0.5]], \
                     projection = '{projection}' }} }} }}"
                ))
            };
            // Views average a linear combination of their observables exactly.
            grouped("real").unwrap();
            for projection in ["abs", "abs_sq"] {
                let error = grouped(projection).unwrap_err();
                assert!(
                    error.to_string().contains("whole draw's combination"),
                    "{error}"
                );
            }
            for (bins, message) in [
                (
                    "[[{ observable = ' ', bin = 0 }, 1.0]]",
                    "needs an observable for bin 0 of ' '",
                ),
                ("[[{ observable = 'a', bin = '' }, 1.0]]", "empty bin label"),
                (
                    "[[{ observable = 'a', bin = 1 }, 1.0], [{ observable = 'a', bin = 1 }, 2.0]]",
                    "repeats bin 1 of 'a'",
                ),
                (
                    "[[{ observable = 'a', bin = 1 }, inf]]",
                    "non-finite weight for bin 1 of 'a'",
                ),
            ] {
                let params = toml::from_str(&format!(
                    "observable_components = {{ ratio = {{ observable = 'b', bins = {bins} }} }}"
                ))
                .unwrap();
                let error = crate::EvaluatorConfig::Gammaloop { params }
                    .descriptor_for_domain(Domain::continuous(1))
                    .unwrap_err();
                assert!(error.to_string().contains(message), "{error}");
            }
        }
    }
}
