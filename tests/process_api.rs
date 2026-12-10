//! Real Rust adapters and the Python SDK, without PostgreSQL or a worker fleet.
use gammaboard::core::{AccumulatorConfig, EvaluatorConfig, SamplingConfig, TrainingProjection};
use gammaboard::evaluation::EvaluatorBatch;
use gammaboard::{Batch, Domain, EvalBatchOptions, Point};
use serde_json::{Value, json};
use std::{env, error::Error, fs, path::Path};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn config(role: &str, domain: &Domain, work: usize, stats: &Path) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut command = vec![
        "env".to_owned(),
        "OPENBLAS_NUM_THREADS=1".into(),
        "OMP_NUM_THREADS=1".into(),
    ];
    if let Ok(cpu) = env::var("GAMMABOARD_PROCESS_CHILD_CPU") {
        command.extend(["taskset".into(), "-c".into(), cpu]);
    }
    command.extend([
        env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into()),
        "-u".into(),
        root.join("process_api/python/tests/runtime_fixture.py")
            .display()
            .to_string(),
        role.into(),
    ]);
    let mut definition = json!({"kind":format!("process_{role}"), "command":command,
           "cwd":root, "args":{"work":work,"stats_path":stats}});
    if role == "evaluator" {
        definition["domain"] = json!(domain);
    }
    definition
}

fn accumulator() -> AccumulatorConfig {
    AccumulatorConfig::vector(vec!["value".into()], TrainingProjection::component("value"))
}

#[test]
#[ignore = "requires Python and NumPy; set GAMMABOARD_PROCESS_PYTHON"]
fn process_sampler_checkpoint_notifications_roundtrip() -> Result {
    let directory = tempfile::tempdir()?;
    let domain = Domain::continuous(1);
    let log = directory.path().join("committed.jsonl");
    let mut definition = config("sampler", &domain, 0, &directory.path().join("stats.json"));
    definition["args"]["checkpoint_log_path"] = json!(log);
    let config: SamplingConfig = serde_json::from_value(definition.clone())?;
    let mut sampler = config.create(domain.clone(), None, json!({}))?;
    let state = json!({"artifact_id":"B", "optional":null, "nested":[0,false]});
    sampler.checkpoint_committed(&state)?;
    assert!(
        sampler
            .checkpoint_committed(&json!({"reject_notification":true}))
            .is_err()
    );
    // A callback exception does not kill the SDK process or corrupt later RPCs.
    assert_eq!(sampler.generate(1)?.into_batch()?.nr_samples, 1);
    sampler.checkpoint_committed(&state)?;
    sampler.checkpoint_committed(&json!(false))?;
    let recorded = fs::read_to_string(&log)?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<Vec<Value>, _>>()?;
    assert_eq!(recorded, [state.clone(), state, json!(false)]);
    drop(sampler);

    let command = definition["command"].as_array_mut().unwrap();
    *command.last_mut().unwrap() = json!("unadvertised_sampler");
    let unadvertised_log = directory.path().join("unadvertised.jsonl");
    definition["args"]["checkpoint_log_path"] = json!(unadvertised_log);
    let config: SamplingConfig = serde_json::from_value(definition)?;
    let mut sampler = config.create(domain, None, json!({}))?;
    sampler.checkpoint_committed(&json!({"artifact_id":"ignored"}))?;
    assert!(
        !unadvertised_log.exists(),
        "unadvertised optional RPCs must not be sent"
    );
    assert_eq!(sampler.generate(1)?.into_batch()?.nr_samples, 1);
    Ok(())
}

#[test]
#[ignore = "requires Python and NumPy; set GAMMABOARD_PROCESS_PYTHON"]
fn process_api_roundtrips() -> Result {
    let directory = tempfile::tempdir()?;
    let domain = Domain::rectangular_with_cardinalities(6, [3]);
    let evaluator: EvaluatorConfig = serde_json::from_value(config(
        "evaluator",
        &domain,
        0,
        &directory.path().join("eval.json"),
    ))?;
    let sampler: SamplingConfig = serde_json::from_value(config(
        "sampler",
        &domain,
        0,
        &directory.path().join("sampler.json"),
    ))?;
    let mut evaluator = evaluator.build()?;
    let metadata = evaluator.metadata();
    assert_eq!(metadata, json!({"space":"coordinates", "dims":6}));
    let mut sampler = sampler.create(domain, None, metadata.clone())?;
    assert_eq!(sampler.snapshot()?["evaluator_metadata"], metadata);
    let mut count = 0;
    let mut total = 0.;
    for size in [1, 17, 4096] {
        let latent = sampler
            .generate(size)
            .and_then(|generated| generated.into_batch())?;
        assert_eq!(latent.nr_samples, size);
        let batch = latent.payload.into_batch()?;
        for (i, point) in batch.points().iter().enumerate() {
            assert_eq!(point.continuous, vec![0.5; 6]);
            assert_eq!(point.discrete, vec![(i % 3) as i64]);
            assert_eq!(point.total_weight(), 2.);
        }
        let result = evaluator.eval_batch(
            &batch,
            &accumulator(),
            EvalBatchOptions {
                require_training_values: true,
                stratification: None,
            },
        )?;
        let values = result.feedback.unwrap();
        let expected: Vec<_> = (0..size).map(|i| (0.5 + (i % 3) as f64) * 2.).collect();
        assert_eq!(
            values.values().as_ref(),
            expected,
            "feedback must include the sampling weight exactly once"
        );
        let collected = evaluator.eval_batch(
            &batch,
            &AccumulatorConfig::FullVector {
                components: vec!["value".into()],
            },
            EvalBatchOptions {
                require_training_values: false,
                stratification: None,
            },
        )?;
        let gammaboard::AccumulatorState::FullVector(collected) = collected.accumulator else {
            panic!("full vector result");
        };
        assert_eq!(collected.values_row_major, expected);
        sampler.feedback(&values)?;
        count += size;
        total += values.values().iter().sum::<f64>();
        assert_eq!(sampler.diagnostics(), json!({"count":count,"total":total}));

        assert_eq!(
            sampler.persisted_output()?,
            Some(json!({"count":count,"total":total}))
        );
        assert_eq!(evaluator.diagnostics(), json!({"count":0,"total":0.0}));
        assert!(
            evaluator
                .eval_batch(
                    &batch,
                    &accumulator(),
                    EvalBatchOptions {
                        require_training_values: false,
                        stratification: None
                    }
                )?
                .feedback
                .is_none()
        );
    }
    assert!(sampler.generate(0).is_err());
    let bad = Batch::new(vec![Point::new(vec![f64::NAN; 6], vec![0], 1.)]);
    assert!(
        evaluator
            .eval_batch(
                &bad,
                &accumulator(),
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: None
                }
            )
            .is_err()
    );
    let good = Batch::new(vec![Point::new(vec![0.5; 6], vec![0], 1.)]);
    assert!(
        evaluator
            .eval_batch(
                &good,
                &accumulator(),
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: None
                }
            )
            .is_ok(),
        "worker survives a rejected request"
    );
    drop((evaluator, sampler));
    for role in ["eval", "sampler"] {
        let stats: Value =
            serde_json::from_slice(&fs::read(directory.path().join(format!("{role}.json")))?)?;
        assert!(
            stats["timings"].is_object(),
            "graceful shutdown must flush callback evidence"
        );
    }
    Ok(())
}

#[test]
#[cfg(feature = "symbolica")]
#[ignore = "requires Python and NumPy; set GAMMABOARD_PROCESS_PYTHON"]
fn gammaloop_process_preserves_weights_and_feedback_options() -> Result {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config: EvaluatorConfig = serde_json::from_value(json!({
        "kind": "process_evaluator", "domain": Domain::continuous(1),
        "cwd": root,
        "command": ["env", format!("PYTHONPATH={}:{}", root.join("process_api/python/src").display(),
            root.join("process_api/examples/python_observables/src").display()),
            env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into()),
            "-c", "from demo_evaluator import PolynomialEvaluator; from gammaboard_process import run_evaluator; run_evaluator(PolynomialEvaluator)"]
    }))?;
    let mut evaluator = config.build()?;
    let batch = Batch::new(vec![
        Point::new(vec![0.25], vec![], 2.),
        Point::new(vec![0.75], vec![], 3.),
    ]);
    for required in [true, false] {
        let result = evaluator.eval_batch(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: required,
                stratification: None,
            },
        )?;
        let gammaboard::AccumulatorState::Gammaloop(state) = result.accumulator else {
            panic!("GammaLoop state")
        };
        assert_eq!(state.estimate.components[0].state.sum_weighted_value, 5.625);
        assert_eq!(
            result.feedback.as_ref().map(|f| f.values().into_owned()),
            required.then(|| vec![2.25, 3.375])
        );
    }
    let plan = gammaboard::core::StratificationPlan {
        proposal_id: "process-stratified".into(),
        partition: gammaboard::core::StratificationConfig::Voronoi {
            domain: gammaboard::Domain::strata(vec![2]),
            centers: vec![vec![0., 0.], vec![1.5, 0.]]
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
    let batch = Batch::new(
        labels
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                Point::new(
                    vec![[0.1, 0.5, 0.9][i % 3]],
                    vec![],
                    1. / plan.probabilities.as_ref().unwrap()[k],
                )
            })
            .collect(),
    );
    let result = evaluator.eval_batch(
        &batch,
        &AccumulatorConfig::Gammaloop,
        EvalBatchOptions {
            require_training_values: true,
            stratification: Some((&plan, &labels)),
        },
    )?;
    let gammaboard::AccumulatorState::Stratified(state) = result.accumulator else {
        panic!("stratified state")
    };
    let pooled = state.pooled.as_ref().unwrap();
    let histogram = &pooled.bundle.histograms["x"];
    let mut sum = 0.;
    let mut sums = [0.; 20];
    let mut squares = [0.; 20];
    let mut conditional = [0.; 2];
    let mut counts = [0; 2];
    for (i, (&k, point)) in labels.iter().zip(batch.points()).enumerate() {
        let x = point.continuous[0];
        let f = 6. * x * (1. - x);
        let hit = (f > 0.75) == (k == 1);
        let contribution = if hit { point.total_weight() * f } else { 0. };
        assert_eq!(result.feedback.as_ref().unwrap().values()[i], contribution);
        assert_eq!(
            result.feedback.as_ref().unwrap().unmasked_values[i],
            point.total_weight() * f
        );
        sum += contribution;
        let b = (x * 20.) as usize;
        sums[b] += contribution;
        squares[b] += contribution * contribution;
        conditional[k] += contribution * plan.probabilities.as_ref().unwrap()[k];
        counts[k] += 1;
    }
    assert_eq!(histogram.sample_count, 128);
    assert!((pooled.real_mean() - sum / 128.).abs() < 1e-12);
    for (i, b) in histogram.bins.iter().enumerate() {
        assert!((b.sum_weights - sums[i]).abs() < 1e-12);
        assert!((b.sum_weights_squared - squares[i]).abs() < 1e-12);
    }
    assert!(
        (state.mean().unwrap()[0]
            - conditional[0] / counts[0] as f64
            - conditional[1] / counts[1] as f64)
            .abs()
            < 1e-12
    );
    use gammaboard::evaluation::observables::IndependentEstimateLayout;
    let snapshots = state.conditional_histograms()?;
    let mut estimates =
        IndependentEstimateLayout::from_snapshots(&snapshots)?.into_accumulator()?;
    for snapshot in &snapshots {
        let contribution = estimates.layout().contribution(snapshot, 1.)?;
        estimates.add_contribution(&contribution)?;
    }
    for bin in 0..20 {
        let mut mean = 0.;
        let mut variance = 0.;
        for (k, snapshot) in snapshots.iter().enumerate() {
            let values: Vec<_> = labels
                .iter()
                .zip(batch.points())
                .filter(|(label, _)| **label == k)
                .map(|(_, point)| {
                    let x = point.continuous[0];
                    let f = 6. * x * (1. - x);
                    if (x * 20.) as usize == bin && (f > 0.75) == (k == 1) {
                        f
                    } else {
                        0.
                    }
                })
                .collect();
            let n = values.len() as f64;
            let m = values.iter().sum::<f64>() / n;
            mean += m;
            variance += values.iter().map(|v| (v - m).powi(2)).sum::<f64>() / (n * (n - 1.));
            assert_eq!(snapshot.histograms["x"].sample_count, values.len());
        }
        assert!((estimates.histograms()["x"].bin(bin)?.mean.unwrap() - mean).abs() < 1e-12);
        assert!(
            (estimates.histograms()["x"].bin(bin)?.error.unwrap() - variance.sqrt()).abs() < 1e-10
        );
    }
    assert!(state.covariance().is_some());
    Ok(())
}

#[cfg(feature = "symbolica")]
#[test]
#[ignore = "requires Python and NumPy; set GAMMABOARD_PROCESS_PYTHON"]
fn selected_python_evaluator_discovers_domain_and_switches_output_channels() -> Result {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config: EvaluatorConfig = serde_json::from_value(json!({
        "kind":"process_evaluator", "command":["env".to_owned(), format!("PYTHONPATH={}",root.join("process_api/python/src").display()), env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_|"python3".into()),
        "-u",root.join("process_api/examples/python_observables/src/run_evaluator.py")],"cwd":root,
    }))?;
    assert_eq!(config.resolve_domain()?, Domain::continuous(1));
    let mut evaluator = config.build()?;
    let batch = Batch::new(vec![
        Point::new(vec![0.25], vec![], 2.),
        Point::new(vec![0.75], vec![], 3.),
    ]);
    for _ in 0..2 {
        assert_eq!(
            evaluator.eval_values(&batch, &["value".into()])?,
            vec![1.125, 1.125]
        );
        let reduced = evaluator.eval_batch(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions::default(),
        )?;
        let gammaboard::AccumulatorState::Gammaloop(state) = reduced.accumulator else {
            panic!()
        };
        assert_eq!(
            state.diagnostics.count_total, 0,
            "unavailable diagnostics must remain unavailable"
        );
        let h = &state.bundle.histograms["x"];
        assert_eq!(h.sample_count, 2);
        assert_eq!(h.bins.iter().map(|b| b.sum_weights).sum::<f64>(), 5.625);
        assert_eq!(
            h.bins.iter().map(|b| b.sum_weights_squared).sum::<f64>(),
            2.25_f64.powi(2) + 3.375_f64.powi(2)
        );
        assert_eq!(
            evaluator.eval_values(&batch, &["imag".into(), "real".into()])?,
            vec![0., 1.125, 0., 1.125]
        );
    }
    Ok(())
}
