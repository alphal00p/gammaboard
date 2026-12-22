//! Saved-state acceptance exercises the real GammaLoop maps and observable runtime.
use super::*;
use crate::evaluation::EvaluatorBatch;
use crate::evaluation::{Accumulator, Point};
use gammaloop_api::state::GraphImportOptions;
use gammalooprs::settings::runtime::Precision;
use gammalooprs::{
    graph::Graph, model::ModelGammaLoopExt, settings::GlobalSettings, utils::load_generic_model,
};
use std::sync::OnceLock;

fn fixture() -> &'static std::path::Path {
    static STATE: OnceLock<tempfile::TempDir> = OnceLock::new();
    STATE
        .get_or_init(|| {
            // Retain an explicitly requested fresh fixture for pipeline benchmarks.
            generate_fixture("", "", std::env::var_os("GAMMABOARD_TEST_STATE_OUTPUT"))
        })
        .path()
}

/// Generates and saves the scalar bubble with `extra_global` and `extra_runtime`
/// appended to its generation and runtime settings TOML, also to `output` if
/// given. Settings that metadata inspection cannot override, such as
/// `subtraction`, must be generated.
fn generate_fixture(
    extra_global: &str,
    extra_runtime: &str,
    output: Option<std::ffi::OsString>,
) -> tempfile::TempDir {
    crate::activate_symbolica_oem_license().unwrap();
    initialise().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let mut state = State::new_test();
    state.model = load_generic_model("scalars");
    state.model_parameters = state.model.default_param_card();
    state
        .import_graphs(
            Graph::from_dot(
                r#"
            digraph sampling_cut_bubble {
                final_state="scalar_1,scalar_1";
                num=1; edge [pdg=1001]; node [num=1];
                ext [style=invis, is_cut=0];
                ext -> a [id=0];
                a -> b [id=1, lmb_id=0];
                a -> b [id=2];
                b -> ext [id=3];
            }
        "#,
                &state.model,
            )
            .unwrap(),
            GraphImportOptions {
                process_name: Some("acceptance".into()),
                process_id: None,
                process_definition: None,
                integrand_name: Some("default".into()),
                overwrite: false,
                append: false,
            },
        )
        .unwrap();
    let global: GlobalSettings = toml::from_str(
        &(r#"
            [n_cores]
            generate = 1
            compile = 1
            [generation]
            override_lmb_heuristics = true
            [generation.uv]
            subtract_uv = false
            generate_integrated = false
            [generation.evaluator]
            compile = false
            summed = false
            summed_function_map = true
            iterative_orientation_optimization = false
        "#
        .to_owned()
            + extra_global),
    )
    .unwrap();
    let runtime: RuntimeSettings = toml::from_str(
        &(r#"
            [general]
            evaluator_method = "SummedFunctionMap"
            integral_unit = "none"
            enable_cache = false
            [kinematics]
            e_cm = 5.0
            [kinematics.externals]
            type = "constant"
            [kinematics.externals.data]
            momenta = [[5.0, 0.0, 0.0, 0.0]]
            helicities = ["summed_averaged"]
            [sampling]
            graphs = "summed"
            orientations = "summed"
            sampling_multichanneling = true
            sampling_channels = "summed"
            sampling_channel_weight = "map_density"
            default_channel_selection = ["ordinary", "cut"]
            [sampling.channel_definitions.sampling_cut_bubble.ordinary]
            around = "lmb(1)"
            parent_lmb = [1]
            [sampling.channel_definitions.sampling_cut_bubble.cut]
            around = "phase_space(cut(1,2))"
            parent_lmb = [1]
            subspace_lmb = [1]
            radial_profile = "lu_h"
        "#
        .to_owned()
            + extra_runtime),
    )
    .unwrap();
    // Upstream map/evaluator construction needs a larger stack in debug builds.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, || {
                state.generate_integrands(&global, (&runtime).into())
            })
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
    });
    state.save(temp.path(), true, false).unwrap();
    if let Some(output) = output {
        state
            .save(std::path::Path::new(&output), false, true)
            .unwrap();
    }
    temp
}

fn params(reference: bool, sampled_channels: bool) -> GammaLoopParams {
    GammaLoopParams {
        state_folder: fixture().to_path_buf(),
        integrand_name: Some("default".into()),
        reference_gaussian: reference
            .then(|| GaussianReferenceFunction::new(1.5, vec![0.2, -0.3, 0.1]).unwrap()),
        runtime_overrides: if sampled_channels {
            json!({"sampling":{"graphs":"monte_carlo","sampling_channels":"monte_carlo"}})
        } else {
            JsonValue::Null
        },
        ..Default::default()
    }
}

fn halton(mut index: usize, base: usize) -> f64 {
    let (mut value, mut factor) = (0.0, 1.0);
    while index > 0 {
        factor /= base as f64;
        value += factor * (index % base) as f64;
        index /= base;
    }
    value
}

#[test]
fn reference_maps_preserve_normalization_moments_and_channel_selection() {
    for sampled in [false, true] {
        let config = params(true, sampled);
        let domain = GammaLoopEvaluator::resolve_domain_from_params(config.clone()).unwrap();
        let mut evaluator = GammaLoopEvaluator::from_params(config).unwrap();
        assert_eq!(domain, evaluator.domain());
        assert_eq!(
            evaluator.metadata()["sampling_channels"][0]["entries"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let start = std::time::Instant::now();
        let n = 4096;
        let mut total = GammaLoopAccumulatorState::default();
        // Stratify both channels at the same cube points; average their sum once per draw.
        // Each MC branch receives its reciprocal selection probability (2).
        for first in (1..=n).step_by(256) {
            let points = (first..first + 256).flat_map(|i| {
                let continuous = [2, 3, 5].map(|base| halton(i, base)).to_vec();
                (0..if sampled { 2 } else { 1 }).map(move |channel| {
                    Point::new(
                        continuous.clone(),
                        if sampled { vec![0, channel] } else { vec![] },
                        if sampled { 2.0 } else { 1.0 },
                    )
                })
            });
            let result = evaluator
                .eval_materialized(
                    &Batch::from_iter(points),
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions {
                        require_training_values: false,
                        stratification: None,
                    },
                )
                .unwrap();
            let AccumulatorState::Gammaloop(state) = result.accumulator else {
                panic!("GammaLoop accumulator")
            };
            total.merge_in_place(*state).unwrap();
        }
        eprintln!(
            "reference sampled_channels={sampled}: normalization={:.6}, moment={:.6}, samples={}, elapsed={:?}",
            total.real_mean(),
            total.imag_mean(),
            total.sample_count(),
            start.elapsed()
        );
        assert_eq!(total.diagnostics.count_nan_or_unstable, 0);
        // Deterministic quadrature tolerances, not IID confidence intervals.
        assert!(
            (total.real_mean() - 1.0).abs() < 0.04,
            "normalization {}",
            total.real_mean()
        );
        assert!(
            (total.imag_mean() - 1.0).abs() < 0.04,
            "moment {}",
            total.imag_mean()
        );
    }
}

fn histogram_params() -> GammaLoopParams {
    let mut config = params(false, true);
    config.runtime_overrides["quantities"] = json!({"graph_id":{"type":"graph_id"}});
    config.runtime_overrides["observables"] = json!({"graphs":{"title":"graph","type_description":"acceptance","quantity":"graph_id","phase":"real","kind":"discrete","domain":{"type":"graph_ids"},"labels":{"type":"graph_name"}}});
    config
}

#[test]
fn physical_histograms_and_training_feedback_apply_outer_weights_once() {
    let mut evaluator = GammaLoopEvaluator::from_params(histogram_params()).unwrap();
    let options = EvalBatchOptions {
        require_training_values: true,
        stratification: None,
    };
    let mut singles = GammaLoopAccumulatorState::default();
    let mut expected = Vec::new();
    let points: Vec<_> = [0.3, 0.5, 0.7]
        .into_iter()
        .enumerate()
        .map(|(i, x)| Point::new(vec![x, 0.41, 0.61], vec![0, (i % 2) as i64], (i + 2) as f64))
        .collect();
    for point in &points {
        let unit = Point::new(point.continuous.clone(), point.discrete.clone(), 1.0);
        let unit = evaluator
            .eval_materialized(
                &Batch::new(vec![unit]),
                &AccumulatorConfig::Gammaloop,
                options,
            )
            .unwrap();
        let AccumulatorState::Gammaloop(unit_state) = unit.accumulator else {
            panic!()
        };
        assert!(unit_state.real_mean().is_finite() && unit_state.real_mean() != 0.0);
        expected.push(unit_state.real_mean() * point.total_weight());
        let weighted = evaluator
            .eval_materialized(
                &Batch::new(vec![point.clone()]),
                &AccumulatorConfig::Gammaloop,
                options,
            )
            .unwrap();
        let AccumulatorState::Gammaloop(weighted_state) = weighted.accumulator else {
            panic!()
        };
        let unit_hist = &unit_state.bundle.histograms["graphs"];
        let weighted_hist = &weighted_state.bundle.histograms["graphs"];
        for (a, b) in unit_hist.bins.iter().zip(&weighted_hist.bins) {
            let expected_sum = a.sum_weights * point.total_weight();
            assert!((b.sum_weights - expected_sum).abs() < expected_sum.abs() * 1e-10);
            let expected_squared = a.sum_weights_squared * point.total_weight().powi(2);
            assert!(
                (b.sum_weights_squared - expected_squared).abs() < expected_squared.abs() * 1e-10
            );
        }
        singles.merge_in_place(*weighted_state).unwrap();
    }
    let batch = Batch::new(points);
    for mode in [
        AccumulatorConfig::Gammaloop,
        AccumulatorConfig::scalar(),
        AccumulatorConfig::Empty,
    ] {
        let result = evaluator.eval_materialized(&batch, &mode, options).unwrap();
        for (actual, expected) in result
            .feedback
            .as_ref()
            .unwrap()
            .values()
            .iter()
            .zip(&expected)
        {
            assert!(
                (actual - expected).abs() < expected.abs() * 1e-10,
                "{actual} != {expected}"
            );
        }
        if let AccumulatorState::Gammaloop(state) = result.accumulator {
            assert_eq!(state.bundle.histograms["graphs"].sample_count, 3);
            assert_eq!(
                serde_json::to_value(&state.bundle).unwrap(),
                serde_json::to_value(singles.snapshot_bundle().unwrap()).unwrap()
            );
        }
    }
    // A failed batch must not contaminate the next native observable batch.
    assert!(
        evaluator
            .evaluate_native_batch(
                &Batch::new(vec![Point::new(vec![], vec![0, 0], 1.0)]),
                &["real".into(), "imag".into()],
                EvalBatchOptions::default(),
            )
            .is_err()
    );
    let recovered = evaluator
        .eval_materialized(&batch, &AccumulatorConfig::Gammaloop, options)
        .unwrap();
    let AccumulatorState::Gammaloop(recovered) = recovered.accumulator else {
        panic!()
    };
    assert_eq!(
        serde_json::to_value(recovered.bundle).unwrap(),
        serde_json::to_value(singles.snapshot_bundle().unwrap()).unwrap()
    );
}

/// Flagged rows need a prepared rotated state; `tests/rust_gammaloop_strict.rs`
/// rejects them in both execution paths.
#[test]
fn rejecting_flagged_rows_keeps_unflagged_results_and_records_the_setting() {
    let config = histogram_params();
    let mut default = GammaLoopEvaluator::from_params(config.clone()).unwrap();
    let mut strict = GammaLoopEvaluator::from_params(GammaLoopParams {
        reject_flagged_rows: true,
        ..config
    })
    .unwrap();
    assert!(!default.inner.reject_flagged_rows());
    assert!(strict.inner.reject_flagged_rows());
    let mut metadata = default.metadata();
    assert!(metadata.get("reject_flagged_rows").is_none());
    metadata["reject_flagged_rows"] = json!(true);
    assert_eq!(strict.metadata(), metadata);
    assert_eq!(strict.descriptor(), default.descriptor());
    let batch = Batch::new(
        [0.3, 0.5, 0.7]
            .into_iter()
            .enumerate()
            .map(|(i, x)| Point::new(vec![x, 0.41, 0.61], vec![0, (i % 2) as i64], (i + 2) as f64))
            .collect(),
    );
    let components = ["real".to_string(), "imag".to_string()];
    let mut results = Vec::new();
    for evaluator in [&mut default, &mut strict] {
        let result = evaluator
            .eval_materialized(
                &batch,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions::default(),
            )
            .unwrap();
        let AccumulatorState::Gammaloop(state) = result.accumulator else {
            panic!("GammaLoop accumulator")
        };
        assert_eq!(
            state.diagnostics.count_nan_or_unstable, 0,
            "this comparison needs rows that GammaLoop does not flag"
        );
        results.push((
            evaluator.eval_values(&batch, &components).unwrap(),
            evaluator.eval_values(&batch, &["value".into()]).unwrap(),
            {
                // Other tests describing states switch GammaLoop's process-global
                // default-visibility policy; hold it off for a stable comparison.
                let _defaults = gammalooprs::utils::serde_utils::ShowDefaultsGuard::new(false);
                serde_json::to_value(&state.bundle).unwrap()
            },
            state.real_mean().to_bits(),
            state.imag_mean().to_bits(),
        ));
    }
    assert_eq!(results[0], results[1]);
    // An evaluation error leaves the strict evaluator usable.
    assert!(
        strict
            .eval_values(
                &Batch::new(vec![Point::new(vec![], vec![0, 0], 1.0)]),
                &components
            )
            .is_err()
    );
    assert_eq!(
        strict.eval_values(&batch, &components).unwrap(),
        results[0].0
    );
}

#[test]
fn observable_components_train_without_histograms_and_match_them() {
    let mut params = histogram_params();
    params.observable_components = [(
        "bubble".to_string(),
        ObservableComponent {
            observable: "graphs".into(),
            // The graph's inferred `graph_name` label.
            bins: vec![("sampling_cut_bubble".into(), 1.0)],
            projection: CombinationProjection::Real,
        },
    )]
    .into();
    params.training_projection = TrainingProjection::Component("bubble".into());
    let mut evaluator = GammaLoopEvaluator::from_params(params).unwrap();
    assert_eq!(
        evaluator.descriptor().components,
        ["real", "imag", "bubble"]
    );
    let options = EvalBatchOptions {
        require_training_values: true,
        stratification: None,
    };
    let batch = Batch::new(
        [0.3, 0.5, 0.7]
            .into_iter()
            .enumerate()
            .map(|(i, x)| Point::new(vec![x, 0.41, 0.61], vec![0, (i % 2) as i64], (i + 2) as f64))
            .collect(),
    );
    let native = evaluator
        .eval_materialized(&batch, &AccumulatorConfig::Gammaloop, options)
        .unwrap();
    let trained = native.feedback.as_ref().unwrap().values().to_vec();
    let AccumulatorState::Gammaloop(state) = native.accumulator else {
        panic!()
    };
    // The component's weighted values are exactly what the selected bin records.
    let filled = state.bundle.histograms["graphs"].bins[0].sum_weights;
    assert!(filled != 0.0);
    assert!((trained.iter().sum::<f64>() - filled).abs() <= filled.abs() * 1e-12);
    assert_eq!(
        state.training_statistics().unwrap().count,
        batch.len() as i64
    );
    // Vector and scalar tasks train on the same values without observable data.
    for mode in [
        AccumulatorConfig::vector(
            vec!["bubble".into()],
            crate::core::TrainingProjection::component("bubble"),
        ),
        AccumulatorConfig::scalar(),
    ] {
        let result = evaluator.eval_materialized(&batch, &mode, options).unwrap();
        assert_eq!(result.feedback.as_ref().unwrap().values(), trained);
        assert!(matches!(result.accumulator, AccumulatorState::Vector(_)));
    }
}

#[test]
fn observable_bins_use_conditional_statistics_and_keep_pooled_reference() {
    use crate::core::{StratificationConfig, StratificationPlan};
    use crate::evaluation::accumulator::StratifiedAccumulatorState;
    fn close(a: f64, b: f64) {
        assert!(
            (a - b).abs() < 1e-9 * a.abs().max(b.abs()).max(1e-12),
            "{a} != {b}"
        );
    }
    let mut config = histogram_params();
    config.training_projection = TrainingProjection::Real;
    let mut evaluator = GammaLoopEvaluator::from_params(config).unwrap();
    let bases: Vec<_> = [0.3, 0.5, 0.7]
        .into_iter()
        .enumerate()
        .map(|(i, x)| Point::new(vec![x, 0.41, 0.61], vec![0, (i % 2) as i64], 1.))
        .collect();
    let units: Vec<_> = bases
        .iter()
        .map(|point| {
            let result = evaluator
                .eval_materialized(
                    &Batch::new(vec![point.clone()]),
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions::default(),
                )
                .unwrap();
            result.accumulator.gammaloop().unwrap().clone()
        })
        .collect();
    let values: Vec<_> = units
        .iter()
        .map(|s| vec![s.real_mean(), s.imag_mean()])
        .collect();
    assert_ne!(values[0], values[2]);
    let plan = StratificationPlan {
        proposal_id: "stratified-physics".into(),
        partition: StratificationConfig::Voronoi {
            domain: crate::Domain::strata(vec![2]),
            centers: vec![values[0].clone(), values[2].clone()]
                .into_iter()
                .enumerate()
                .map(|(k, c)| (vec![k as i64], c))
                .collect(),
            scales: None,
        },
        probabilities: Some(vec![0.25, 0.75]),
        components: vec!["real".into(), "imag".into()],
    };
    let labels: Vec<_> = (0..128).map(|i| (i / 3) % 2).collect();
    let points: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(i, &k)| {
            let mut p = bases[i % 3].clone();
            p = Point::new(
                p.continuous,
                p.discrete,
                (i % 3 + 2) as f64 / plan.probabilities.as_ref().unwrap()[k],
            );
            p
        })
        .collect();
    let batch = Batch::new(points);
    let whole = evaluator
        .eval_materialized(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: true,
                stratification: Some((&plan, &labels)),
            },
        )
        .unwrap();
    let AccumulatorState::Stratified(state) = &whole.accumulator else {
        panic!("expected stratified")
    };
    assert_eq!(state.sample_count(), 128);
    let mut expected = [vec![], vec![]];
    let histogram = &state.pooled.as_ref().unwrap().bundle.histograms["graphs"];
    assert_eq!(histogram.sample_count, 128);
    let mut sums = vec![0.; histogram.bins.len()];
    let mut squares = sums.clone();
    for (i, (&k, point)) in labels.iter().zip(batch.points()).enumerate() {
        let f = &values[i % 3];
        let matched = plan.partition.classify(f).unwrap() == k;
        let w = point.total_weight();
        let weighted = if matched { w * f[0] } else { 0. };
        close(whole.feedback.as_ref().unwrap().values()[i], weighted);
        close(
            whole.feedback.as_ref().unwrap().unmasked_values[i],
            w * f[0],
        );
        expected[k].push(weighted * plan.probabilities.as_ref().unwrap()[k]);
        if matched {
            for (b, bin) in units[i % 3].bundle.histograms["graphs"]
                .bins
                .iter()
                .enumerate()
            {
                // A native draw's correlated events are summed before squaring.
                close(bin.sum_weights_squared, bin.sum_weights.powi(2));
                sums[b] += w * bin.sum_weights;
                squares[b] += w * w * bin.sum_weights_squared;
            }
        }
    }
    let mut covariance = 0.;
    for (k, samples) in expected.iter().enumerate() {
        let n = samples.len() as f64;
        let mean = samples.iter().sum::<f64>() / n;
        let m2 = samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>();
        close(state.strata[k].mean[0], mean);
        close(state.strata[k].m2[0], m2);
        covariance += m2 / (n * (n - 1.));
    }
    close(state.covariance().unwrap()[0], covariance);
    for (i, bin) in histogram.bins.iter().enumerate() {
        close(bin.sum_weights, sums[i]);
        close(bin.sum_weights_squared, squares[i]);
    }
    let estimates =
        crate::evaluation::observable_estimates::sum_snapshots(&state.histograms).unwrap();
    assert_eq!(state.histograms.len(), 2);
    for b in 0..histogram.bins.len() {
        let mut total_mean = 0.;
        let mut total_variance = 0.;
        for (k, stratum) in state.histograms.iter().enumerate() {
            let samples: Vec<_> = labels
                .iter()
                .enumerate()
                .filter(|(_, label)| **label == k)
                .map(|(i, _)| {
                    if plan.partition.classify(&values[i % 3]).unwrap() == k {
                        units[i % 3].bundle.histograms["graphs"].bins[b].sum_weights
                            * batch.points()[i].total_weight()
                            * plan.probabilities.as_ref().unwrap()[k]
                    } else {
                        0.
                    }
                })
                .collect();
            let n = samples.len() as f64;
            let mean = samples.iter().sum::<f64>() / n;
            total_mean += mean;
            total_variance +=
                samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n * (n - 1.));
            assert_eq!(stratum.histograms["graphs"].sample_count, samples.len());
            close(
                stratum.histograms["graphs"].bins[b].average(samples.len()),
                mean,
            );
        }
        close(
            estimates.histograms()["graphs"]
                .bin(b)
                .unwrap()
                .mean
                .unwrap(),
            total_mean,
        );
        close(
            estimates.histograms()["graphs"]
                .bin(b)
                .unwrap()
                .error
                .unwrap(),
            total_variance.sqrt(),
        );
    }
    assert!((state.mean().unwrap()[0] - state.pooled.as_ref().unwrap().real_mean()).abs() > 1e-12);
    let mut merged =
        StratifiedAccumulatorState::new(plan.clone(), AccumulatorConfig::Gammaloop).unwrap();
    for (points, labels) in batch.points().chunks(17).zip(labels.chunks(17)) {
        let chunk = evaluator
            .eval_materialized(
                &Batch::new(points.to_vec()),
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: Some((&plan, labels)),
                },
            )
            .unwrap();
        let AccumulatorState::Stratified(part) = chunk.accumulator else {
            panic!()
        };
        merged.merge(*part).unwrap();
    }
    let restored: StratifiedAccumulatorState =
        serde_json::from_value(serde_json::to_value(merged).unwrap()).unwrap();
    close(restored.mean().unwrap()[0], state.mean().unwrap()[0]);
    close(
        restored.covariance().unwrap()[0],
        state.covariance().unwrap()[0],
    );
    for (a, b) in restored
        .pooled
        .as_ref()
        .unwrap()
        .snapshot_bundle()
        .unwrap()
        .histograms["graphs"]
        .bins
        .iter()
        .zip(&histogram.bins)
    {
        close(a.sum_weights, b.sum_weights);
        close(a.sum_weights_squared, b.sum_weights_squared);
    }
    let restored_estimates = crate::evaluation::observable_estimates::sum_snapshots(
        &restored.conditional_histograms().unwrap(),
    )
    .unwrap();
    for i in 0..estimates.histograms()["graphs"].layout().bins().len() {
        let a = restored_estimates.histograms()["graphs"].bin(i).unwrap();
        let b = estimates.histograms()["graphs"].bin(i).unwrap();
        close(a.mean.unwrap(), b.mean.unwrap());
        close(a.error.unwrap(), b.error.unwrap());
    }
    let misses: Vec<_> = (0..batch.len())
        .map(|i| 1 - plan.partition.classify(&values[i % 3]).unwrap())
        .collect();
    let missed = evaluator
        .eval_materialized(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: true,
                stratification: Some((&plan, &misses)),
            },
        )
        .unwrap();
    let AccumulatorState::Stratified(missed) = missed.accumulator else {
        panic!()
    };
    assert_eq!(missed.sample_count(), 128);
    assert!(missed.covariance().is_none());
    let h = &missed.pooled.as_ref().unwrap().bundle.histograms["graphs"];
    assert_eq!(h.sample_count, 128);
    assert!(
        h.bins
            .iter()
            .all(|b| b.sum_weights == 0. && b.sum_weights_squared == 0. && b.entry_count == 0)
    );
    let mut malformed = state.as_ref().clone();
    malformed
        .pooled
        .as_mut()
        .unwrap()
        .bundle
        .histograms
        .get_mut("graphs")
        .unwrap()
        .sample_count -= 1;
    assert!(
        serde_json::from_value::<StratifiedAccumulatorState>(
            serde_json::to_value(&malformed).unwrap()
        )
        .is_err()
    );
    let mut destination = state.as_ref().clone();
    let before = serde_json::to_value(&destination).unwrap();
    assert!(destination.merge(malformed).is_err());
    assert_eq!(serde_json::to_value(destination).unwrap(), before);
    let training_plan = StratificationPlan {
        probabilities: None,
        ..plan
    };
    let trained = evaluator
        .eval_materialized(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: true,
                stratification: Some((&training_plan, &labels)),
            },
        )
        .unwrap();
    assert_eq!(trained.feedback, whole.feedback);
    assert_eq!(
        serde_json::to_value(&trained.accumulator.gammaloop().unwrap().bundle).unwrap(),
        serde_json::to_value(&state.pooled.as_ref().unwrap().bundle).unwrap()
    );
}

#[test]
fn reference_rejects_physics_observables_and_momentum_input() {
    let mut config = params(true, false);
    config.momentum_space = true;
    assert!(
        GammaLoopEvaluator::from_params(config)
            .err()
            .unwrap()
            .to_string()
            .contains("requires x-space")
    );
    let invalid: Result<GammaLoopParams, _> =
        serde_json::from_value(json!({"reference_gaussian": {"width": 0.0}}));
    assert!(invalid.is_err());
    let mut config = histogram_params();
    config.reference_gaussian = params(true, false).reference_gaussian;
    assert!(
        GammaLoopEvaluator::from_params(config)
            .err()
            .unwrap()
            .to_string()
            .contains("disable physical selectors and observables")
    );
}

#[test]
fn quad_override_uses_native_stability_levels_and_preserves_the_reference_value() {
    let config = params(true, true);
    let mut double = GammaLoopEvaluator::from_params(config.clone()).unwrap();
    let mut quad = GammaLoopEvaluator::from_params(GammaLoopParams {
        use_f128: true,
        ..config
    })
    .unwrap();
    assert!(
        quad.inner
            .parts()
            .0
            .get_settings()
            .stability
            .levels
            .iter()
            .all(|level| level.precision != Precision::Double)
    );
    let batch = Batch::new(vec![Point::new(vec![0.5, 0.4, 0.6], vec![0, 0], 2.0)]);
    let expected = double
        .evaluate_native_batch(
            &batch,
            &["real".into(), "imag".into()],
            EvalBatchOptions::default(),
        )
        .unwrap();
    let actual = quad
        .evaluate_native_batch(
            &batch,
            &["real".into(), "imag".into()],
            EvalBatchOptions::default(),
        )
        .unwrap();
    let expected = GammaLoopEvaluator::project_result_value(&expected[0]);
    let actual = GammaLoopEvaluator::project_result_value(&actual[0]);
    assert!(expected.re > 0.0 && expected.im > 0.0);
    assert!((actual - expected).norm() < expected.norm() * 1e-8);
}

trait MaterializedTestBatch: crate::Evaluator {
    fn eval_materialized(
        &mut self,
        batch: &Batch,
        config: &AccumulatorConfig,
        options: EvalBatchOptions<'_>,
    ) -> Result<BatchResult, crate::EngineError> {
        let mut result = self.eval_batch(batch, config, options)?;
        match &mut result.accumulator {
            AccumulatorState::Gammaloop(state) => state.materialize_observables()?,
            AccumulatorState::Stratified(state) => {
                state.histograms = state.conditional_histograms()?;
                state.histogram_batches.clear();
                if let Some(pooled) = &mut state.pooled {
                    pooled.materialize_observables()?;
                }
            }
            _ => (),
        }
        Ok(result)
    }
}
impl<T: crate::Evaluator + ?Sized> MaterializedTestBatch for T {}

#[test]
fn finite_out_of_domain_draws_count_but_bad_shapes_and_nonfinite_inputs_fail() {
    let mut evaluator = GammaLoopEvaluator::from_params(histogram_params()).unwrap();
    let domain = evaluator.domain();
    let dimensions = domain.fixed_continuous_dims().unwrap();
    let discrete = vec![0; domain.fixed_discrete_depth().unwrap()];
    let points = [-1.0, 0.0, 1.0, 2.0]
        .into_iter()
        .map(|boundary| {
            let mut coordinates = vec![0.5; dimensions];
            coordinates[0] = boundary;
            Point::new(coordinates, discrete.clone(), 3.0)
        })
        .collect();
    let output = evaluator
        .eval_materialized(
            &Batch::new(points),
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions::default(),
        )
        .unwrap();
    let state = output.accumulator.gammaloop().unwrap();
    assert_eq!(state.sample_count(), 4);
    assert_eq!(state.bundle.histograms["graphs"].sample_count, 4);
    assert_eq!(state.real_mean(), 0.0);
    for invalid in [
        vec![f64::NAN; dimensions],
        vec![f64::INFINITY; dimensions],
        vec![],
    ] {
        assert!(
            evaluator
                .eval_values(
                    &Batch::new(vec![Point::new(invalid, discrete.clone(), 1.0)]),
                    &["real".into()]
                )
                .is_err()
        );
    }
    let mut bad = discrete;
    bad[0] = 99;
    assert!(
        evaluator
            .eval_values(
                &Batch::new(vec![Point::new(vec![0.0; dimensions], bad, 1.0)]),
                &["real".into()]
            )
            .is_err()
    );
}

mod momentum_slices {
    //! `plot_line` and `image` tasks over loop momenta in GeV.
    use super::*;
    use crate::{
        EvaluatorConfig,
        api::raster::{RasterExport, tests as raster},
        core::RunTaskState,
    };

    /// Every cut of the bubble emits two back-to-back scalars, so the bins of the
    /// leading `Px` and the graph's single bin split the same weight differently.
    fn momentum_params() -> GammaLoopParams {
        let mut config = histogram_params();
        config.momentum_space = true;
        config
            .runtime_overrides
            .as_object_mut()
            .unwrap()
            .remove("sampling");
        config.runtime_overrides["quantities"]["px"] =
            json!({"type":"particle","pdgs":[1001],"quantity":"Px"});
        config.runtime_overrides["observables"]["px"] = json!({
            "quantity":"px","entry_selection":"leading_only",
            "x_min":-5.0,"x_max":5.0,"n_bins":2
        });
        let component = |observable: &str, bins| ObservableComponent {
            observable: observable.into(),
            bins,
            projection: CombinationProjection::Real,
        };
        let graph = |weight| vec![("sampling_cut_bubble".into(), weight)];
        config.observable_components = [
            ("bare".to_string(), component("graphs", graph(3.0))),
            ("ct".to_string(), component("graphs", graph(-2.0))),
            ("net".to_string(), component("graphs", graph(1.0))),
            ("left".to_string(), component("px", vec![(0.into(), 1.0)])),
            ("right".to_string(), component("px", vec![(1.into(), 1.0)])),
        ]
        .into();
        config
    }

    fn slice(
        config: &EvaluatorConfig,
        spec: &str,
    ) -> Result<(RasterExport, Box<dyn Evaluator>), EngineError> {
        let task = raster::task(spec, RunTaskState::Completed);
        let mut evaluator = config.build()?;
        let rows = raster::evaluate(&task, evaluator.as_mut(), usize::MAX)?;
        let export = RasterExport::new(&task, Some(&rows), true).unwrap();
        assert!(export.complete);
        Ok((export, evaluator))
    }

    /// Reevaluates every exported coordinate on its own.
    fn assert_matches_points(export: &RasterExport, evaluator: &mut dyn Evaluator) {
        for (i, x) in export.coordinates.as_ref().unwrap().iter().enumerate() {
            let point = Point::new(x.clone(), vec![], 1.0);
            let direct = evaluator
                .eval_values(&Batch::new(vec![point]), &export.components)
                .unwrap();
            let stored: Vec<_> = export
                .components
                .iter()
                .map(|name| export.values[name][i].unwrap())
                .collect();
            assert_eq!(stored, direct, "point {i} at {x:?}");
        }
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-11 * a.abs().max(b.abs()), "{a} != {b}");
    }

    const LINE: &str = r#"
        kind = "plot_line"
        display = "components"
        accumulator = { components = ["real", "bare", "ct", "net", "left", "right"] }
        [geometry]
        offset = [0.0, 0.5, -0.25]
        direction = [1.0, 0.0, 0.0]
        linspace = { start = -40.0, stop = 40.0, count = 41 }
    "#;

    #[test]
    fn lines_and_images_resolve_components_at_unbounded_momenta() {
        let config = EvaluatorConfig::Gammaloop {
            params: momentum_params(),
        };
        assert_eq!(
            config.resolve_domain().unwrap(),
            crate::Domain::continuous(3)
        );
        let image = r#"
            kind = "image"
            accumulator = { components = ["net", "real", "bare", "ct", "left", "right"] }
            [geometry]
            offset = [0.0, 0.0, 0.75]
            u_vector = [1.0, 0.0, 0.0]
            v_vector = [0.0, 0.6, 0.8]
            u_linspace = { start = -30.0, stop = 30.0, count = 7 }
            v_linspace = { start = -12.0, stop = 12.0, count = 5 }
        "#;
        for spec in [LINE, image] {
            let (export, mut evaluator) = slice(&config, spec).unwrap();
            assert_matches_points(&export, evaluator.as_mut());
            assert!(
                export
                    .coordinates
                    .as_ref()
                    .unwrap()
                    .iter()
                    .flatten()
                    .any(|x| !(0.0..=1.0).contains(x))
            );
            let mut nonzero = 0;
            for i in 0..export.total {
                let [real, bare, ct, net, left, right] =
                    ["real", "bare", "ct", "net", "left", "right"]
                        .map(|name| export.values[name][i].unwrap());
                nonzero += usize::from(real != 0.0);
                // Event weights carry the full integrand, also without a cube map.
                close(net, real);
                close(bare, 3.0 * net);
                close(ct, -2.0 * net);
                close(left + right, net);
            }
            assert!(nonzero > export.total / 2);
        }
        // The rest-frame bubble depends on the size of the loop momentum alone.
        let (line, _) = slice(&config, LINE).unwrap();
        for i in 0..line.total {
            close(
                line.values["real"][i].unwrap(),
                line.values["real"][line.total - 1 - i].unwrap(),
            );
        }
    }

    #[test]
    fn group_mean_lines_average_packed_momenta() {
        let child = EvaluatorConfig::Gammaloop {
            params: momentum_params(),
        };
        let config = EvaluatorConfig::GroupMean {
            params: crate::evaluation::evaluator::GroupMeanParams::new(
                std::num::NonZeroUsize::new(2).unwrap(),
                child.clone(),
            )
            .unwrap(),
        };
        let spec = r#"
            kind = "plot_line"
            accumulator = { components = ["real", "net", "left"] }
            [geometry]
            offset = [0.0, 0.5, 0.0, 1.0, 0.0, 2.0]
            direction = [1.0, 0.0, 0.0, 0.0, -2.0, 0.0]
            linspace = { start = -20.0, stop = 20.0, count = 9 }
        "#;
        let (export, mut group) = slice(&config, spec).unwrap();
        assert_matches_points(&export, group.as_mut());
        let mut child = child.build().unwrap();
        for (i, x) in export.coordinates.as_ref().unwrap().iter().enumerate() {
            let views = x
                .chunks(3)
                .map(|view| Point::new(view.to_vec(), vec![], 1.0));
            let values = child
                .eval_values(&Batch::from_iter(views), &export.components)
                .unwrap();
            for (column, name) in export.components.iter().enumerate() {
                let mean = (values[column] + values[column + 3]) / 2.0;
                close(export.values[name][i].unwrap(), mean);
            }
        }
    }

    #[test]
    fn flagged_points_fail_slices_that_reject_them() {
        let mut params = momentum_params();
        // Rounding separates the rotated evaluations of most points.
        params.runtime_overrides["stability"] = json!({
            "rotation_axis":[{"type":"euler_angles","alpha":0.1,"beta":0.2,"gamma":0.3}],
            "levels":[{
                "precision":"Double","required_precision_for_re":1e-18,
                "required_precision_for_im":1e-18,"escalate_for_large_weight_threshold":-1.0
            }]
        });
        let values_only = LINE.replace(
            r#"["real", "bare", "ct", "net", "left", "right"]"#,
            r#"["real", "imag"]"#,
        );
        let config = |reject_flagged_rows| EvaluatorConfig::Gammaloop {
            params: GammaLoopParams {
                reject_flagged_rows,
                ..params.clone()
            },
        };
        let (permissive, _) = slice(&config(false), &values_only).unwrap();
        assert!(
            permissive.values["real"]
                .iter()
                .flatten()
                .all(|v| v.is_finite())
        );
        // Named components never accept a flagged point, with or without the setting.
        for (reject, spec) in [(true, values_only.as_str()), (true, LINE), (false, LINE)] {
            let Err(error) = slice(&config(reject), spec) else {
                panic!("a flagged point was accepted")
            };
            let message = error.to_string();
            assert!(
                message.contains("GammaLoop flagged its result as")
                    && message.contains("point_sha256="),
                "{message}"
            );
        }
        // Stable points are unaffected by the setting.
        let stable = |reject| {
            let params = GammaLoopParams {
                reject_flagged_rows: reject,
                ..momentum_params()
            };
            slice(&EvaluatorConfig::Gammaloop { params }, &values_only)
                .unwrap()
                .0
        };
        assert_eq!(stable(true), stable(false));
    }

    /// Single-pass smooth-reference moments over all selected `Px` entries.
    /// GammaLoop fills the three-bin `moments` histogram from its smooth bins,
    /// not the events.
    mod smooth_moments {
        use super::*;

        /// The forward-backward reference ratio subtracted in `residual_afb`.
        const A0: f64 = 0.375;
        const MOMENTS: [&str; 3] = ["M0", "M1", "M2"];
        /// Every component as `(name, [(moment, weight)])`.
        const COMBINATIONS: [(&str, &[(usize, f64)]); 7] = [
            ("M0", &[(0, 1.0)]),
            ("M1", &[(1, 1.0)]),
            ("M2", &[(2, 1.0)]),
            ("sigma_T", &[(0, -1.0), (2, 5.0)]),
            ("sigma_L", &[(0, 2.0), (2, -5.0)]),
            ("sigma_A", &[(1, 2.0)]),
            ("residual_afb", &[(0, -A0), (1, 1.5)]),
        ];

        /// Moments `1/2`, `Px²` and `P2(Px)` of both scalars, `Px` in GeV, beside
        /// the events' `graphs` observable. Moments fill every selected object,
        /// and the scalars are back to back, so odd polynomials would cancel and
        /// the halved constant makes `M0`, the default primary bin, the integrand.
        const SMOOTH_RUNTIME: &str = r#"
            [quantities.graph_id]
            type = "graph_id"
            [observables.graphs]
            title = "graph"
            type_description = "acceptance"
            quantity = "graph_id"
            phase = "real"
            kind = "discrete"
            domain = { type = "graph_ids" }
            labels = { type = "graph_name" }
            [quantities.moments]
            type = "particle"
            pdgs = [1001]
            computation = "moments"
            quantity = "Px"
            moments = { basis = "polynomials", coefficients = [[0.5], [0.0, 0.0, 1.0], [-0.5, 0.0, 1.5]] }
            [observables.moments]
            quantity = "moments"
            domain = { type = "moments" }
            covariance = { type = "full" }
            [subtraction.smooth_reference]
            observable = "moments"
        "#;

        /// Smooth reference subtraction weights the counterterms of thresholds
        /// that are cuts, which the shared fixture skips.
        const SMOOTH_GENERATION: &str = r#"
            [generation.threshold_subtraction]
            enable_thresholds = true
            skip_thresholds_that_are_cuts = false
        "#;

        /// Smooth reference subtraction is part of the prepared state: metadata
        /// inspection does not accept it as a runtime override.
        fn smooth_fixture() -> &'static std::path::Path {
            static STATE: OnceLock<tempfile::TempDir> = OnceLock::new();
            STATE
                .get_or_init(|| generate_fixture(SMOOTH_GENERATION, SMOOTH_RUNTIME, None))
                .path()
        }

        fn moment_params() -> GammaLoopParams {
            let mut config = GammaLoopParams {
                state_folder: smooth_fixture().to_path_buf(),
                integrand_name: Some("default".into()),
                momentum_space: true,
                ..Default::default()
            };
            config.observable_components.insert(
                "net".into(),
                ObservableComponent {
                    observable: "graphs".into(),
                    bins: vec![("sampling_cut_bubble".into(), 1.0)],
                    projection: CombinationProjection::Real,
                },
            );
            config
                .observable_components
                .extend(COMBINATIONS.iter().map(|(name, bins)| {
                    let bins = bins
                        .iter()
                        .map(|&(moment, weight)| (BinSelector::Index(moment), weight))
                        .collect();
                    let component = ObservableComponent {
                        observable: "moments".into(),
                        bins,
                        projection: CombinationProjection::Real,
                    };
                    (name.to_string(), component)
                }));
            config
        }

        /// Checks `value` against `Σ λ_k m_k` of component `index`, relative
        /// to the size of its terms rather than of their possibly cancelling sum.
        fn assert_combination(value: f64, index: usize, m: [f64; 3]) {
            let (name, terms) = COMBINATIONS[index];
            let expected: f64 = terms.iter().map(|&(k, w)| w * m[k]).sum();
            let scale: f64 = terms.iter().map(|&(k, w)| (w * m[k]).abs()).sum();
            assert!(
                (value - expected).abs() <= 1e-14 * scale,
                "{name}: {value} != {expected}"
            );
        }

        fn names(components: &[&str]) -> Vec<String> {
            components.iter().map(|name| name.to_string()).collect()
        }

        #[test]
        fn components_read_each_moment_once_from_the_smooth_bins() {
            let all = names(&COMBINATIONS.map(|(name, _)| name));
            for use_f128 in [false, true] {
                let mut evaluator = GammaLoopEvaluator::from_params(GammaLoopParams {
                    use_f128,
                    ..moment_params()
                })
                .unwrap();
                for x in [[3.0, 0.5, -0.25], [-7.0, 2.0, 1.0], [0.4, -1.5, 6.0]] {
                    let unit = Point::new(x.to_vec(), vec![], 1.0);
                    let result = evaluator
                        .evaluate_native_batch(
                            &Batch::new(vec![unit.clone()]),
                            &["real".into(), "imag".into()],
                            EvalBatchOptions::default(),
                        )
                        .unwrap()
                        .remove(0);
                    let precision = result.evaluation_metadata.stability_results.last();
                    assert_eq!(
                        precision.map(|level| level.precision),
                        Some(if use_f128 {
                            Precision::Quad
                        } else {
                            Precision::Double
                        })
                    );
                    let bins = &result
                        .smooth_bins
                        .as_ref()
                        .expect("smooth reference subtraction reports its bins")
                        .bins;
                    assert_eq!(bins.len(), 5, "three moments and two empty flows");
                    let m = [0, 1, 2].map(|k| bins[k].re.0);
                    assert!(m.iter().all(|moment| *moment != 0.0), "{m:?}");
                    // A unit draw reads every moment exactly: Quad moments are
                    // summed natively and rounded once, like the reported bins.
                    let unit = evaluator
                        .eval_values(&Batch::new(vec![unit]), &names(&MOMENTS))
                        .unwrap();
                    assert_eq!(unit, m, "use_f128 = {use_f128}");
                    // The sampler weight is divided out again, never applied twice.
                    for weight in [0.1, 3.0] {
                        let weighted = Point::new(x.to_vec(), vec![], weight);
                        let values = evaluator
                            .eval_values(&Batch::new(vec![weighted]), &all)
                            .unwrap();
                        for (index, value) in values.into_iter().enumerate() {
                            assert_combination(value, index, m);
                        }
                    }
                }
            }
        }

        #[test]
        fn lines_and_images_slice_moments_and_their_combinations() {
            let config = EvaluatorConfig::Gammaloop {
                params: moment_params(),
            };
            let line = r#"
                kind = "plot_line"
                display = "components"
                accumulator = { components = ["real", "net", "M0", "M1", "M2", "sigma_T", "sigma_L", "sigma_A", "residual_afb"] }
                [geometry]
                offset = [0.0, 0.5, -0.25]
                direction = [1.0, 0.0, 0.0]
                linspace = { start = -40.0, stop = 40.0, count = 41 }
            "#;
            let image = r#"
                kind = "image"
                accumulator = { components = ["sigma_T", "real", "net", "M0", "M1", "M2", "sigma_L", "sigma_A", "residual_afb"] }
                [geometry]
                offset = [0.0, 0.0, 0.75]
                u_vector = [1.0, 0.0, 0.0]
                v_vector = [0.0, 0.6, 0.8]
                u_linspace = { start = -30.0, stop = 30.0, count = 7 }
                v_linspace = { start = -12.0, stop = 12.0, count = 5 }
            "#;
            for spec in [line, image] {
                let (export, mut evaluator) = slice(&config, spec).unwrap();
                assert_matches_points(&export, evaluator.as_mut());
                let mut nonzero = 0;
                for i in 0..export.total {
                    let value = |name: &str| export.values[name][i].unwrap();
                    let m = MOMENTS.map(value);
                    nonzero += usize::from(m[1] != 0.0);
                    // The primary integrand is M0, which the events also carry.
                    close(m[0], value("real"));
                    close(m[0], value("net"));
                    for (index, (name, _)) in COMBINATIONS.iter().enumerate() {
                        assert_combination(value(name), index, m);
                    }
                }
                assert!(nonzero > export.total / 2);
            }
        }

        #[test]
        fn group_mean_lines_average_moment_components() {
            let child = EvaluatorConfig::Gammaloop {
                params: GammaLoopParams {
                    reject_flagged_rows: true,
                    ..moment_params()
                },
            };
            let config = EvaluatorConfig::GroupMean {
                params: crate::evaluation::evaluator::GroupMeanParams::new(
                    std::num::NonZeroUsize::new(2).unwrap(),
                    child.clone(),
                )
                .unwrap(),
            };
            let spec = r#"
                kind = "plot_line"
                accumulator = { components = ["M0", "M1", "M2", "sigma_T", "residual_afb"] }
                [geometry]
                offset = [0.0, 0.5, 0.0, 1.0, 0.0, 2.0]
                direction = [1.0, 0.0, 0.0, 0.0, -2.0, 0.0]
                linspace = { start = -20.0, stop = 20.0, count = 9 }
            "#;
            let (export, mut group) = slice(&config, spec).unwrap();
            assert_matches_points(&export, group.as_mut());
            let mut child = child.build().unwrap();
            let columns = export.components.len();
            for (i, x) in export.coordinates.as_ref().unwrap().iter().enumerate() {
                let views = x
                    .chunks(3)
                    .map(|view| Point::new(view.to_vec(), vec![], 1.0));
                let values = child
                    .eval_values(&Batch::from_iter(views), &export.components)
                    .unwrap();
                for (column, name) in export.components.iter().enumerate() {
                    let mean = (values[column] + values[column + columns]) / 2.0;
                    close(export.values[name][i].unwrap(), mean);
                }
            }
        }

        #[test]
        fn gammaloop_accumulator_keeps_the_full_moment_covariance() {
            let mut evaluator = GammaLoopEvaluator::from_params(moment_params()).unwrap();
            let points: Vec<_> = (0..6)
                .map(|i| {
                    let t = f64::from(i);
                    let x = vec![3.0 * t - 7.0, 0.5 + 0.3 * t, 1.0 - 0.45 * t];
                    Point::new(x, vec![], 0.5 + 0.25 * t)
                })
                .collect();
            let batch = Batch::new(points.clone());
            let values = evaluator.eval_values(&batch, &names(&MOMENTS)).unwrap();
            // Each draw contributes w·M_k to moment k.
            let draws: Vec<[f64; 3]> = values
                .chunks(3)
                .zip(&points)
                .map(|(m, point)| [0, 1, 2].map(|k| m[k] * point.total_weight()))
                .collect();
            let n = draws.len() as f64;
            let mean = [0, 1, 2].map(|k| draws.iter().map(|draw| draw[k]).sum::<f64>() / n);
            let covariance = |k: usize, l: usize| {
                draws
                    .iter()
                    .map(|draw| (draw[k] - mean[k]) * (draw[l] - mean[l]))
                    .sum::<f64>()
                    / (n * (n - 1.0))
            };
            let accumulate = |evaluator: &mut GammaLoopEvaluator, batch: &Batch| {
                let result = evaluator
                    .eval_materialized(
                        batch,
                        &AccumulatorConfig::Gammaloop,
                        EvalBatchOptions::default(),
                    )
                    .unwrap();
                let AccumulatorState::Gammaloop(state) = result.accumulator else {
                    panic!("GammaLoop accumulator")
                };
                state
            };
            let state = accumulate(&mut evaluator, &batch);
            let histogram = &state.bundle.histograms["moments"];
            assert_eq!(histogram.sample_count, points.len());
            assert_eq!(histogram.bins.len(), 3);
            for (k, bin) in histogram.bins.iter().enumerate() {
                close(bin.sum_weights, mean[k] * n);
                for l in 0..3 {
                    let actual = histogram.covariance(k, l).unwrap();
                    let expected = covariance(k, l);
                    let scale = (covariance(k, k) * covariance(l, l)).sqrt();
                    assert!(
                        (actual - expected).abs() <= 1e-12 * scale,
                        "cov({k}, {l}) = {actual} != {expected}"
                    );
                }
            }
            // M0 and the events' graph bin carry the same weight, once.
            close(
                histogram.bins[0].sum_weights,
                state.bundle.histograms["graphs"].bins[0].sum_weights,
            );
            // Per-draw states merge into the same full covariance.
            let mut merged = GammaLoopAccumulatorState::default();
            for point in points {
                let single = accumulate(&mut evaluator, &Batch::new(vec![point]));
                merged.merge_in_place(*single).unwrap();
            }
            let merged = merged.snapshot_bundle().unwrap();
            let merged = &merged.histograms["moments"];
            assert_eq!(merged.sample_count, histogram.sample_count);
            for k in 0..3 {
                close(merged.bins[k].sum_weights, histogram.bins[k].sum_weights);
                for l in 0..3 {
                    close(
                        merged.covariance(k, l).unwrap(),
                        histogram.covariance(k, l).unwrap(),
                    );
                }
            }
        }

        #[test]
        fn unstable_moments_beyond_the_primary_flag_their_rows() {
            // At x = 0 the line crosses Px = 0, where M1 = 2w·Px² vanishes exactly
            // and a rotation perturbs it relatively far beyond 1e-10. The primary
            // M0 depends on |k| only and passes.
            let stability = json!({
                "rotation_axis":[{"type":"euler_angles","alpha":0.1,"beta":0.2,"gamma":0.3}],
                "levels":[{
                    "precision":"Double","required_precision_for_re":1e-10,
                    "required_precision_for_im":1e-10,"escalate_for_large_weight_threshold":-1.0
                }]
            });
            let with_stability = |mut params: GammaLoopParams, reject_flagged_rows| {
                params.runtime_overrides["stability"] = stability.clone();
                params.reject_flagged_rows = reject_flagged_rows;
                params
            };
            let checked = |params, reject_flagged_rows| EvaluatorConfig::Gammaloop {
                params: with_stability(params, reject_flagged_rows),
            };
            let line = |components: &str| {
                format!(
                    r#"
                    kind = "plot_line"
                    accumulator = {{ components = {components} }}
                    [geometry]
                    offset = [0.0, 0.5, -0.25]
                    direction = [1.0, 0.0, 0.0]
                    linspace = {{ start = -2.0, stop = 2.0, count = 5 }}
                "#
                )
            };
            let values_only = line(r#"["real", "imag"]"#);
            let moments = line(r#"["M0", "M1", "M2"]"#);
            let flagged = |result: Result<(RasterExport, Box<dyn Evaluator>), EngineError>| {
                let Err(error) = result else {
                    panic!("a flagged point was accepted")
                };
                error.to_string()
            };
            // Without smooth moments every primary value passes the strict check.
            let (plain, _) = slice(&checked(momentum_params(), true), &values_only).unwrap();
            // With them, the same primary values are kept with a warning by default.
            let (kept, _) = slice(&checked(moment_params(), false), &values_only).unwrap();
            for i in 0..plain.total {
                close(
                    kept.values["real"][i].unwrap(),
                    plain.values["real"][i].unwrap(),
                );
            }
            // Only the point at Px = 0 is flagged.
            let mut strict =
                GammaLoopEvaluator::from_params(with_stability(moment_params(), true)).unwrap();
            for x in [-2.0, -1.0, 0.0, 1.0, 2.0] {
                let point = Point::new(vec![x, 0.5, -0.25], vec![], 1.0);
                let result = strict.eval_values(&Batch::new(vec![point]), &names(&["real"]));
                assert_eq!(result.is_err(), x == 0.0, "x = {x}: {result:?}");
            }
            // A strict call, any moment component and a group mean reject the row.
            for (reject, spec) in [(true, &values_only), (false, &moments), (true, &moments)] {
                let message = flagged(slice(&checked(moment_params(), reject), spec));
                assert!(
                    message.contains("GammaLoop flagged its result as unstable"),
                    "{message}"
                );
            }
            let group = EvaluatorConfig::GroupMean {
                params: crate::evaluation::evaluator::GroupMeanParams::new(
                    std::num::NonZeroUsize::new(2).unwrap(),
                    checked(moment_params(), false),
                )
                .unwrap(),
            };
            let group_line = r#"
                kind = "plot_line"
                accumulator = { components = ["real", "imag"] }
                [geometry]
                offset = [0.0, 0.5, -0.25, 1.0, 0.0, 2.0]
                direction = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
                linspace = { start = -2.0, stop = 2.0, count = 5 }
            "#;
            let message = flagged(slice(&group, group_line));
            assert!(message.contains("is nonfinite or unstable"), "{message}");

            // zero_flagged_rows replaces exactly the flagged row by zero, for
            // values, named components and histograms, and keeps the others.
            let zeroing = |params: GammaLoopParams| {
                let mut params = with_stability(params, false);
                params.zero_flagged_rows = true;
                params
            };
            let mut components = names(&["real", "imag", "net"]);
            components.extend(names(&COMBINATIONS.map(|(name, _)| name)));
            #[derive(Clone, Default)]
            struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Sink {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let sink = Sink::default();
            let mut zeroed = GammaLoopEvaluator::from_params(zeroing(moment_params())).unwrap();
            zeroed.inner.set_warning_sink(Box::new(sink.clone()));
            let mut accepting =
                GammaLoopEvaluator::from_params(with_stability(moment_params(), false)).unwrap();
            let xs = [-2.0, -1.0, 0.0, 1.0, 2.0];
            let points: Vec<_> = xs
                .iter()
                .enumerate()
                .map(|(i, &x)| Point::new(vec![x, 0.5, -0.25], vec![], 0.5 + 0.25 * i as f64))
                .collect();
            let mut rows = Vec::new();
            zeroed
                .eval_samples(&Batch::new(points.clone()), &components, &mut |row| {
                    rows.push(row);
                    Ok(())
                })
                .unwrap();
            assert_eq!(rows.len(), xs.len());
            for ((row, point), x) in rows.iter().zip(&points).zip(xs) {
                let flagged = row.diagnostics.as_ref().unwrap().count_nan_or_unstable;
                assert_eq!(flagged, i64::from(x == 0.0), "x = {x}");
                let details = row.evaluation.unwrap();
                let contribution = row.observable_sample.as_ref().unwrap();
                if x == 0.0 {
                    assert!(row.values.iter().all(|&value| value == 0.0), "{row:?}");
                    assert_eq!(
                        (details.integrand_value_re, details.integrand_value_im),
                        (0.0, 0.0)
                    );
                    assert!(contribution.sample.histograms().is_empty());
                    // The accepting evaluator keeps a nonzero primary value there.
                    let kept = accepting
                        .eval_values(&Batch::new(vec![point.clone()]), &names(&["real"]))
                        .unwrap();
                    assert_ne!(kept, [0.0]);
                } else {
                    let single = Batch::new(vec![point.clone()]);
                    assert_eq!(
                        row.values,
                        accepting.eval_values(&single, &components).unwrap(),
                        "x = {x}"
                    );
                    assert!(!contribution.sample.histograms().is_empty());
                }
            }
            let warnings = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
            assert_eq!(warnings.lines().count(), 1, "{warnings}");
            assert!(
                warnings.starts_with(
                    "WARN zeroed a GammaLoop result flagged as NaN or unstable row=2 point_sha256="
                ) && warnings.trim_end().ends_with("failure=unstable"),
                "{warnings}"
            );

            // The histograms count the zeroed draw without filling it.
            let accumulate = |evaluator: &mut dyn Evaluator, points: Vec<Point>| {
                let result = evaluator
                    .eval_batch(
                        &Batch::new(points),
                        &AccumulatorConfig::Gammaloop,
                        EvalBatchOptions::default(),
                    )
                    .unwrap();
                let AccumulatorState::Gammaloop(state) = result.accumulator else {
                    panic!("GammaLoop accumulator")
                };
                state
            };
            let all = accumulate(&mut zeroed, points.clone());
            let stable: Vec<_> = points
                .iter()
                .zip(xs)
                .filter(|(_, x)| *x != 0.0)
                .map(|(point, _)| point.clone())
                .collect();
            let reference = accumulate(&mut accepting, stable);
            assert_eq!(all.diagnostics.count_nan_or_unstable, 1);
            assert_eq!(reference.diagnostics.count_nan_or_unstable, 0);
            let (all, reference) = (
                all.snapshot_bundle().unwrap(),
                reference.snapshot_bundle().unwrap(),
            );
            for name in ["moments", "graphs"] {
                let (histogram, expected) = (&all.histograms[name], &reference.histograms[name]);
                assert_eq!(histogram.sample_count, xs.len(), "{name}");
                assert_eq!(expected.sample_count, xs.len() - 1, "{name}");
                for (bin, expected) in histogram.bins.iter().zip(&expected.bins) {
                    close(bin.sum_weights, expected.sum_weights);
                }
            }

            // Component-projected GammaLoop training emits 0.0 at x = 0 alongside empty fills.
            let mut projected_params = zeroing(moment_params());
            projected_params.training_projection = TrainingProjection::Component("M1".into());
            let mut projected = EvaluatorConfig::Gammaloop {
                params: projected_params,
            }
            .build()
            .unwrap();
            let trained = projected
                .eval_batch(
                    &Batch::new(points.clone()),
                    &AccumulatorConfig::Gammaloop,
                    EvalBatchOptions {
                        require_training_values: true,
                        ..EvalBatchOptions::default()
                    },
                )
                .unwrap();
            let AccumulatorState::Gammaloop(trained_state) = trained.accumulator else {
                panic!("GammaLoop accumulator")
            };
            assert_eq!(trained_state.diagnostics.count_nan_or_unstable, 1);
            let training_feedback = trained.feedback.expect("training values");
            let training_values = training_feedback.values();
            assert_eq!(training_values.len(), xs.len());
            for (i, x) in xs.into_iter().enumerate() {
                if x == 0.0 {
                    assert_eq!(training_values[i], 0.0);
                } else {
                    let single = Batch::new(vec![points[i].clone()]);
                    let expected = accepting.eval_values(&single, &names(&["M1"])).unwrap()[0]
                        * points[i].total_weight();
                    close(training_values[i], expected);
                }
            }

            // Lines of values and moment components succeed with zero at x = 0.
            for spec in [&values_only, &moments] {
                let (export, _) = slice(
                    &EvaluatorConfig::Gammaloop {
                        params: zeroing(moment_params()),
                    },
                    spec,
                )
                .unwrap();
                for (i, x) in xs.into_iter().enumerate() {
                    let point = Point::new(vec![x, 0.5, -0.25], vec![], 1.0);
                    let expected = if x == 0.0 {
                        vec![0.0; export.components.len()]
                    } else {
                        accepting
                            .eval_values(&Batch::new(vec![point]), &export.components)
                            .unwrap()
                    };
                    let stored: Vec<_> = export
                        .components
                        .iter()
                        .map(|name| export.values[name][i].unwrap())
                        .collect();
                    assert_eq!(stored, expected, "x = {x}");
                }
            }

            // A group mean still rejects a zeroed view: its partner would be unpaired.
            let group = EvaluatorConfig::GroupMean {
                params: crate::evaluation::evaluator::GroupMeanParams::new(
                    std::num::NonZeroUsize::new(2).unwrap(),
                    EvaluatorConfig::Gammaloop {
                        params: zeroing(moment_params()),
                    },
                )
                .unwrap(),
            };
            let message = flagged(slice(&group, group_line));
            assert!(message.contains("is nonfinite or unstable"), "{message}");
        }
    }
}
