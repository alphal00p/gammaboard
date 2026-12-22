//! Acceptance tests using a separately built wrapper and an explicit saved state.
//! The first two ignored tests also run on the default, GammaLoop-free host.
use gammaboard::{
    AccumulatorConfig, Batch, Domain, EvalBatchOptions, EvaluatorBatch, EvaluatorConfig, Point,
};
use serde_json::{Value, json};
use std::{env, fs, process::Command};

fn setup() -> anyhow::Result<(EvaluatorConfig, Value, Domain)> {
    let binary = env::var("GAMMABOARD_TEST_GAMMALOOP_PROCESS")?;
    let args_file = env::var("GAMMABOARD_TEST_GAMMALOOP_ARGS")?;
    let args: Value = serde_json::from_slice(&fs::read(&args_file)?)?;
    let description = Command::new(&binary)
        .args(["--describe", &args_file])
        .output()?;
    anyhow::ensure!(
        description.status.success(),
        "{}",
        String::from_utf8_lossy(&description.stderr)
    );
    // The description must be clean JSON even when the native libraries print.
    let description: Value = serde_json::from_slice(&description.stdout)?;
    let domain: Domain = serde_json::from_value(description["domain"].clone())?;
    let config = serde_json::from_value(json!({
        "kind":"process_evaluator", "command":[binary], "domain":domain,
        "args":args,
    }))?;
    Ok((config, args, domain))
}

fn points(domain: &Domain, prefix: Vec<i64>, result: &mut Vec<Point>) {
    match domain {
        Domain::Discrete { branches, .. } => {
            for branch in branches.iter().take(3) {
                let mut path = prefix.clone();
                path.push(branch.index as i64);
                points(&branch.domain, path, result);
            }
        }
        Domain::Rectangular {
            continuous_dims,
            discrete_cardinalities,
            ..
        } => {
            let mut path = prefix;
            path.extend(vec![0; discrete_cardinalities.len()]);
            // Distinct weights expose dropped, unit or reordered input weights: GammaLoop
            // uses them for precision selection and sparse observable contributions.
            let weights = [2.5, 0.1 + 0.2, 1.0e-3, 7.0, 1.0, 0.75, 3.0e-2];
            for (i, weight) in weights.into_iter().enumerate() {
                let xs = (0..*continuous_dims)
                    .map(|j| 0.13 + ((i * 7 + j * 3) % 19) as f64 / 25.)
                    .collect();
                result.push(Point::new(xs, path.clone(), weight));
            }
        }
    }
}

fn batch(domain: &Domain) -> Batch {
    let mut samples = vec![];
    points(domain, vec![], &mut samples);
    Batch::new(samples)
}

fn validate_card(source: &str, evaluator: &EvaluatorConfig) -> anyhow::Result<()> {
    let mut card: toml::Value = toml::from_str(source)?;
    card["evaluator"] = toml::Value::try_from(evaluator)?;
    let definition = gammaboard::api::runs::parse_run_add_config_toml(&toml::to_string(&card)?)?;
    gammaboard::api::runs::validate_run(definition, true)?;
    Ok(())
}

#[test]
#[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_ARGS"]
fn values_roundtrip() -> anyhow::Result<()> {
    let components = vec!["real".into(), "imag".into()];
    let (config, _, domain) = setup()?;
    validate_card(
        include_str!("../process_api/examples/rust_gammaloop/run.toml"),
        &config,
    )?;
    let mut evaluator = config.build()?;
    assert_eq!(evaluator.metadata()["kind"], "gammaloop");
    let batch = batch(&domain);
    let raw = evaluator.eval_values(&batch, &components)?;
    assert_eq!(raw.len(), batch.len() * 2);
    assert!(raw.iter().all(|v| v.is_finite()));
    assert!(
        raw.iter().any(|v| *v != 0.0),
        "fixture must exercise a nonzero integrand"
    );
    assert_eq!(raw, evaluator.eval_values(&batch, &components)?);
    assert!(
        evaluator
            .eval_values(&Batch::new(vec![]), &components)?
            .is_empty()
    );

    let result = evaluator.eval_batch(
        &batch,
        &AccumulatorConfig::FullVector {
            components: components.clone(),
        },
        EvalBatchOptions::default(),
    )?;
    let gammaboard::AccumulatorState::FullVector(result) = result.accumulator else {
        panic!("full vector");
    };
    // The host applies the weights exactly once, after the worker uses them for stability.
    let weighted_once: Vec<f64> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .zip(batch.points())
        .flat_map(|(row, point)| row.iter().map(move |value| value * point.total_weight()))
        .collect();
    assert_eq!(result.values_row_major, weighted_once);
    let mut bad = batch.points().to_vec();
    bad[0].continuous[0] = f64::NAN;
    assert!(
        evaluator
            .eval_values(&Batch::new(bad), &components)
            .is_err()
    );
    assert_eq!(
        raw,
        evaluator.eval_values(&batch, &components)?,
        "bad request must not corrupt subsequent evaluation"
    );
    drop(evaluator);
    let mut wrong_domain = serde_json::to_value(config)?;
    wrong_domain["domain"] = json!(Domain::continuous(999));
    let error = serde_json::from_value::<EvaluatorConfig>(wrong_domain)?
        .build()
        .err()
        .expect("initialization must reject a mismatched domain");
    assert!(
        error.to_string().contains("configured domain differs"),
        "{error}"
    );
    Ok(())
}

#[cfg(feature = "gammaloop")]
#[test]
#[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_ARGS"]
fn native_and_process_agree() -> anyhow::Result<()> {
    let (config, args, domain) = setup()?;
    let native_config = EvaluatorConfig::Gammaloop {
        params: serde_json::from_value(args)?,
    };
    validate_card(
        include_str!("../process_api/examples/rust_gammaloop/run-native.toml"),
        &native_config,
    )?;
    let mut native = native_config.build()?;
    let mut process = config.build()?;
    assert_eq!(native.metadata(), process.metadata());
    let batch = batch(&domain);
    let components = vec!["real".into(), "imag".into()];
    assert_eq!(
        native.eval_values(&batch, &components)?,
        process.eval_values(&batch, &components)?
    );
    drop(process);

    let config = serde_json::to_value(config)?;
    let mut scalar = serde_json::from_value::<EvaluatorConfig>(config.clone())?.build()?;
    assert_eq!(
        native.eval_values(&batch, &["value".into()])?,
        scalar.eval_values(&batch, &["value".into()])?
    );
    drop(scalar);

    let mut process = serde_json::from_value::<EvaluatorConfig>(config.clone())?.build()?;
    // Empty batches before and after schema discovery must be valid.
    process.eval_samples(&Batch::new(vec![]), &components, &mut |_| {
        panic!("empty batch emitted a sample")
    })?;
    let mut expected = Vec::new();
    native.eval_samples(&batch, &components, &mut |sample| {
        expected.push((
            sample.values,
            sample
                .observable_sample
                .map(|contribution| contribution.sample),
        ));
        Ok(())
    })?;
    let mut actual = Vec::new();
    process.eval_samples(&batch, &components, &mut |sample| {
        actual.push((
            sample.values,
            sample
                .observable_sample
                .map(|contribution| contribution.sample),
        ));
        Ok(())
    })?;
    assert_eq!(expected, actual);

    // Sparse contributions already include the outer weight; the host only reduces them.
    let options = EvalBatchOptions::default();
    let expected = native.eval_batch(&batch, &AccumulatorConfig::Gammaloop, options)?;
    let actual = process.eval_batch(&batch, &AccumulatorConfig::Gammaloop, options)?;
    let (
        gammaboard::AccumulatorState::Gammaloop(expected),
        gammaboard::AccumulatorState::Gammaloop(actual),
    ) = (expected.accumulator, actual.accumulator)
    else {
        panic!("observable accumulators");
    };
    assert_eq!(
        serde_json::to_value(expected.snapshot_bundle()?)?,
        serde_json::to_value(actual.snapshot_bundle()?)?
    );
    Ok(())
}

#[cfg(feature = "gammaloop")]
#[test]
#[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_ARGS"]
fn discovered_contract_supports_mixed_requests_and_full_details() -> anyhow::Result<()> {
    let (config, args, domain) = setup()?;
    let mut value = serde_json::to_value(config)?;
    value.as_object_mut().unwrap().remove("domain");
    let mut config: EvaluatorConfig = serde_json::from_value(value)?;
    let descriptor = config.discover()?;
    assert_eq!(descriptor.domain, domain);
    assert!(descriptor.observables && descriptor.details && descriptor.diagnostics);
    let native_config = EvaluatorConfig::Gammaloop {
        params: serde_json::from_value(args)?,
    };
    let mut native = native_config.build()?;
    let batch = batch(&domain);
    let mut process = config.build()?;
    // Exercise changing order/subsets and returning to observables after a values-only call.
    for (components, observables, details, diagnostics) in [
        (vec!["imag", "real"], true, true, true),
        (vec!["value"], false, false, false),
        (vec!["imag"], false, true, true),
        (vec!["real", "imag"], true, true, true),
    ] {
        let request = gammaboard::EvaluationRequest {
            components: components.into_iter().map(str::to_owned).collect(),
            observables,
            details,
            diagnostics,
        };
        let collect = |evaluator: &mut dyn gammaboard::Evaluator| -> anyhow::Result<Vec<Value>> {
            let mut rows = Vec::new();
            gammaboard::evaluate_requested(evaluator, &batch, &request, &mut |sample| {
                let definition = sample.observable_sample.as_ref().map(|s| s.definition.id());
                let mut row = serde_json::to_value(sample).unwrap();
                if let Some(id) = definition {
                    row["observable_sample"]["definition"] = json!(id);
                }
                if diagnostics {
                    let d = row["diagnostics"].as_object_mut().unwrap();
                    assert_eq!(d["count_total"], 1);
                    for (name, value) in d.iter() {
                        if name.ends_with("_ms") && !value.is_null() {
                            assert!(value.as_f64().unwrap() >= 0.);
                        }
                    }
                    // Wall-clock timings are measured separately, never numerically equal.
                    d.retain(|name, _| !name.ends_with("_ms"));
                }
                rows.push(row);
                Ok(())
            })?;
            Ok(rows)
        };
        assert_eq!(collect(native.as_mut())?, collect(process.as_mut())?);
    }
    Ok(())
}

#[cfg(feature = "symbolica")]
#[test]
#[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_ARGS"]
fn standalone_observable_host_preserves_sparse_statistics() -> anyhow::Result<()> {
    // This also runs with only `symbolica`: the host must not need GammaLoop.
    let (config, _, domain) = setup()?;
    let batch = batch(&domain);
    let mut evaluator = config.build()?;
    let result = evaluator.eval_batch(
        &batch,
        &AccumulatorConfig::Gammaloop,
        EvalBatchOptions::default(),
    )?;
    let gammaboard::AccumulatorState::Gammaloop(state) = result.accumulator else {
        panic!("observable accumulator")
    };
    assert!(
        state.observable_batch.is_some(),
        "workers return sparse deltas"
    );
    assert!(
        state.bundle.histograms.is_empty(),
        "workers do not materialize receivers"
    );
    let snapshot = state.snapshot_bundle()?;
    assert!(
        !snapshot.histograms.is_empty(),
        "use a fixture with observables"
    );
    assert!(
        snapshot
            .histograms
            .values()
            .all(|histogram| histogram.sample_count == batch.len())
    );
    Ok(())
}

#[cfg(feature = "gammaloop")]
#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database and the matching GammaLoop process/state"]
async fn native_and_process_publications_restore_the_same_observables() -> anyhow::Result<()> {
    use gammaboard::core::{AggregationPublication, AggregationStore, WorkQueueStore};
    let (process, args, domain) = setup()?;
    let native = EvaluatorConfig::Gammaloop {
        params: serde_json::from_value(args)?,
    };
    let pool = sqlx::PgPool::connect(&env::var("GAMMABOARD_TEST_DATABASE_URL")?).await?;
    let store = gammaboard::PgStore::new(pool.clone());
    let samples = batch(&domain);
    let mut expected = None;
    for cfg in [native, process] {
        let worker = format!("protocol3-{}", uuid::Uuid::new_v4());
        let run: i32 =
            sqlx::query_scalar("INSERT INTO runs(name,point_spec) VALUES($1,$2) RETURNING id")
                .bind(&worker)
                .bind(json!(domain))
                .fetch_one(&pool)
                .await?;
        let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,'{\"kind\":\"sample\",\"stop_condition\":{\"max_samples\":100}}','','active') RETURNING id").bind(run).fetch_one(&pool).await?;
        sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 hour',$2,'evaluator')").bind(&worker).bind(run).execute(&pool).await?;
        let batch_id = task * 1000;
        let packet = gammaboard::LatentBatch::from_batch(&samples)
            .for_evaluation(AccumulatorConfig::Gammaloop);
        store
            .insert_batches(run, task, false, &[batch_id], &[packet])
            .await?;
        let claim = store.claim_batch(run, &worker, &worker).await?.unwrap();
        anyhow::ensure!(claim.batch_id == batch_id);
        let mut evaluator = cfg.build()?;
        let result = evaluator.eval_batch(
            &claim.latent_batch.payload.into_batch()?,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: false,
                stratification: None,
            },
        )?;
        store
            .submit_batch_results(batch_id, &worker, &worker, &result, 1.)
            .await?;
        let fetched = store
            .fetch_completed_batches(run, task, 1, true, None)
            .await?
            .pop()
            .unwrap();
        let mut receiver = gammaboard::AccumulatorState::empty_gammaloop();
        receiver.merge(fetched.result.accumulator)?;
        store
            .publish_aggregation(
                run,
                task,
                AggregationPublication {
                    current: receiver.to_json()?,
                    output: None,
                    publish_current: true,
                },
                1,
                1.,
            )
            .await?;
        let restarted = gammaboard::PgStore::new(pool.clone());
        let restored = gammaboard::AccumulatorState::from_json(
            &restarted.load_current_accumulator(run).await?.unwrap(),
        )?;
        let hist = restored.gammaloop().unwrap().snapshot_bundle()?;
        hist.validate()?;
        assert_eq!(hist, receiver.gammaloop().unwrap().snapshot_bundle()?);
        if let Some(other) = &expected {
            assert_eq!(&hist, other);
        } else {
            expected = Some(hist);
        }
        sqlx::query("DELETE FROM nodes WHERE name=$1")
            .bind(worker)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(run)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

/// `group_mean` over native and process GammaLoop children, against the same views
/// evaluated alone and averaged by hand.
#[cfg(feature = "gammaloop")]
mod group_mean {
    use super::{batch, setup};
    use anyhow::{Result, ensure};
    use gammaboard::evaluation::GroupMeanParams;
    use gammaboard::evaluation::observables::{BinContribution, HistogramStatisticsSnapshot};
    use gammaboard::{
        AccumulatorConfig, Batch, BatchResult, Domain, EvalBatchOptions, EvaluationRequest,
        Evaluator, EvaluatorBatch, EvaluatorConfig, ObservableTrainingProjection, Point,
        SampleOutput, TrainingProjection, evaluate_requested,
    };
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::num::NonZeroUsize;

    /// Views per packed draw.
    const VIEWS: usize = 3;

    /// Bound relative to the summed magnitudes. Plain and compensated sums, and the view
    /// weights `W/n` and `W·(1/n)`, agree far more closely, while lost, repeated or
    /// misassigned weights and views change results by O(1).
    const TOLERANCE: f64 = 1e-12;

    /// A mean of view terms and the mean of their magnitudes, which bounds its rounding.
    #[derive(Clone, Copy, Default)]
    struct Mean {
        value: f64,
        scale: f64,
    }

    impl Mean {
        fn add(&mut self, term: f64) {
            self.value += term;
            self.scale += term.abs();
        }
    }

    /// Sparse fills of one bin summed over views or draws; `scale` sums their magnitudes.
    #[derive(Default)]
    struct Fill {
        weight: f64,
        scale: f64,
        entries: usize,
        mitigated: usize,
    }

    impl Fill {
        fn add(&mut self, other: &Self) {
            self.weight += other.weight;
            self.scale += other.scale;
            self.entries += other.entries;
            self.mitigated += other.mitigated;
        }
    }

    impl From<&BinContribution> for Fill {
        fn from(bin: &BinContribution) -> Self {
            Self {
                weight: bin.weight,
                scale: bin.weight.abs(),
                entries: bin.entry_count,
                mitigated: bin.mitigated_fill_count,
            }
        }
    }

    /// The sample `group_mean` must emit for one draw, formed from its views evaluated
    /// alone, each as a point carrying the weight share `W/n`.
    #[derive(Default)]
    struct ManualDraw {
        /// Means of `[real, imag]` and of the Jacobian-weighted integrand details.
        values: [Mean; 2],
        details: [Mean; 2],
        counters: [i64; 9],
        /// Fills coalesced by observable and bin index; flow bins follow the bins.
        fills: BTreeMap<(usize, usize), Fill>,
        statistics: BTreeMap<usize, HistogramStatisticsSnapshot>,
    }

    impl ManualDraw {
        fn new(views: &[SampleOutput; VIEWS]) -> Self {
            let mut draw = Self::default();
            for view in views {
                for (mean, &term) in draw.values.iter_mut().zip(&view.values) {
                    mean.add(term);
                }
                let details = view.evaluation.expect("requested details");
                let jacobian = details.parameterization_jacobian.unwrap_or(1.0);
                let terms = [details.integrand_value_re, details.integrand_value_im];
                for (mean, term) in draw.details.iter_mut().zip(terms) {
                    mean.add(term * jacobian);
                }
                let diagnostics = view.diagnostics.as_ref().expect("requested diagnostics");
                add_counters(&mut draw.counters, counters(diagnostics));
                let contribution = view
                    .observable_sample
                    .as_ref()
                    .expect("requested observables");
                for histogram in contribution.sample.histograms() {
                    let index = histogram.observable_index;
                    add_statistics(
                        draw.statistics.entry(index).or_default(),
                        &histogram.statistics,
                    );
                    for bin in &histogram.bins {
                        draw.fills
                            .entry((index, bin.index))
                            .or_default()
                            .add(&Fill::from(bin));
                    }
                }
            }
            for mean in draw.values.iter_mut().chain(&mut draw.details) {
                mean.value /= VIEWS as f64;
                mean.scale /= VIEWS as f64;
            }
            draw
        }
    }

    /// Integer diagnostics, which add up over views and draws; timings are measured.
    fn counters(diagnostics: &gammaboard_process::SampleDiagnostics) -> [i64; 9] {
        [
            diagnostics.count_total,
            diagnostics.count_double_precision,
            diagnostics.count_quad_precision,
            diagnostics.count_arb_precision,
            diagnostics.count_nan,
            diagnostics.count_nan_or_unstable,
            diagnostics.count_loop_momenta_escalated,
            diagnostics.total_generated_events,
            diagnostics.total_accepted_events,
        ]
    }

    fn add_counters(total: &mut [i64; 9], counts: [i64; 9]) {
        for (sum, count) in total.iter_mut().zip(counts) {
            *sum += count;
        }
    }

    fn add_statistics(
        total: &mut HistogramStatisticsSnapshot,
        other: &HistogramStatisticsSnapshot,
    ) {
        total.in_range_entry_count += other.in_range_entry_count;
        total.nan_value_count += other.nan_value_count;
        total.mitigated_cluster_count += other.mitigated_cluster_count;
    }

    fn assert_close(actual: f64, expected: f64, scale: f64, what: &str) {
        assert!(
            (actual - expected).abs() <= TOLERANCE * scale,
            "{what}: {actual:e} differs from {expected:e} at scale {scale:e}"
        );
    }

    /// The training projection of a draw's mean, with a bound on its magnitude.
    fn project(projection: &ObservableTrainingProjection, [re, im]: [Mean; 2]) -> (f64, f64) {
        match projection {
            ObservableTrainingProjection::Real => (re.value, re.scale),
            ObservableTrainingProjection::Imag => (im.value, im.scale),
            ObservableTrainingProjection::Abs => (re.value.hypot(im.value), re.scale + im.scale),
            ObservableTrainingProjection::AbsSq => (
                re.value * re.value + im.value * im.value,
                (re.scale + im.scale).powi(2),
            ),
            ObservableTrainingProjection::Component(name) => {
                panic!("this check projects complex means, not the component {name}")
            }
        }
    }

    /// One emitted draw against the same draw formed by hand.
    fn assert_draw(group: &str, index: usize, expected: &ManualDraw, actual: &SampleOutput) {
        let what = |quantity: &str| format!("{group} group, draw {index}: {quantity}");
        for (&value, mean) in actual.values.iter().zip(&expected.values) {
            assert_close(value, mean.value, mean.scale, &what("mean value"));
        }
        let details = actual.evaluation.expect("requested details");
        // The views' Jacobians are already applied; the packed draw has none of its own.
        assert_eq!(
            details.parameterization_jacobian,
            None,
            "{}",
            what("Jacobian")
        );
        let terms = [details.integrand_value_re, details.integrand_value_im];
        for (value, mean) in terms.into_iter().zip(&expected.details) {
            assert_close(value, mean.value, mean.scale, &what("mean detail"));
        }
        let diagnostics = actual.diagnostics.as_ref().expect("requested diagnostics");
        assert_eq!(
            counters(diagnostics),
            expected.counters,
            "{}",
            what("diagnostics")
        );
        let sample = &actual
            .observable_sample
            .as_ref()
            .expect("requested observables")
            .sample;
        let statistics: Vec<_> = sample
            .histograms()
            .iter()
            .map(|histogram| (histogram.observable_index, &histogram.statistics))
            .collect();
        let expected_statistics: Vec<_> = expected
            .statistics
            .iter()
            .map(|(&index, statistics)| (index, statistics))
            .collect();
        assert_eq!(
            statistics,
            expected_statistics,
            "{}",
            what("histogram statistics")
        );
        // Every bin appears once, in order, with the summed fills of all views.
        let bins: Vec<_> = sample
            .histograms()
            .iter()
            .flat_map(|histogram| {
                let index = histogram.observable_index;
                histogram
                    .bins
                    .iter()
                    .map(move |bin| ((index, bin.index), bin))
            })
            .collect();
        let keys: Vec<_> = bins.iter().map(|&(key, _)| key).collect();
        let expected_keys: Vec<_> = expected.fills.keys().copied().collect();
        assert_eq!(keys, expected_keys, "{}", what("coalesced bins"));
        for ((_, bin), fill) in bins.iter().zip(expected.fills.values()) {
            assert_close(bin.weight, fill.weight, fill.scale, &what("bin weight"));
            assert_eq!(
                (bin.entry_count, bin.mitigated_fill_count),
                (fill.entries, fill.mitigated),
                "{}",
                what("bin counts")
            );
        }
    }

    /// The host's reduction of the draws: feedback `W·projection(mean)`, one sample and
    /// whole-draw moments per draw, and the diagnostics of every evaluated view.
    fn assert_batch(
        group: &str,
        draws: &[ManualDraw],
        packed: &Batch,
        projection: &ObservableTrainingProjection,
        names: &[&str],
        result: &BatchResult,
    ) -> Result<()> {
        let weights = packed.weights();
        let feedback = result.feedback.as_ref().expect("requested training values");
        assert_eq!(
            feedback.unmasked_values.len(),
            draws.len(),
            "{group} group: feedback"
        );
        for ((&value, draw), weight) in feedback.unmasked_values.iter().zip(draws).zip(&weights) {
            let (projected, scale) = project(projection, draw.values);
            let what = format!("{group} group: feedback");
            assert_close(value, weight * projected, weight.abs() * scale, &what);
        }
        assert_eq!(result.accumulator.sample_count(), draws.len() as i64);
        let state = result
            .accumulator
            .gammaloop()
            .expect("observable accumulator");
        for (component, name) in ["real", "imag"].into_iter().enumerate() {
            let what = |quantity: &str| format!("{group} group, {name} estimate: {quantity}");
            let stream = &state
                .estimate
                .component(name)
                .expect("complex estimate")
                .state;
            let (mut sum, mut sum_sq, mut scale) = (0.0, 0.0, 0.0);
            for (draw, weight) in draws.iter().zip(&weights) {
                let mean = draw.values[component];
                let weighted = weight.abs() * mean.value;
                sum += weighted;
                sum_sq += weighted * weighted;
                scale += weight.abs() * mean.scale;
            }
            assert_eq!(stream.count, draws.len() as i64, "{}", what("draw count"));
            assert_close(stream.sum_weighted_value, sum, scale, &what("sum"));
            // Moments square whole draws, never single views.
            assert_close(
                stream.sum_sq,
                sum_sq,
                scale * scale,
                &what("sum of squares"),
            );
        }
        let mut total = [0; 9];
        for draw in draws {
            add_counters(&mut total, draw.counters);
        }
        assert_eq!(
            counters(&state.diagnostics.clone().into()),
            total,
            "{group} group: diagnostics"
        );
        let evaluations = (VIEWS * draws.len()) as i64;
        assert_eq!(state.diagnostics.count_total, evaluations);
        let snapshot = state.snapshot_bundle()?;
        let histograms: Vec<_> = snapshot.histograms.keys().map(String::as_str).collect();
        assert_eq!(histograms, names, "{group} group: histograms");
        for (index, name) in names.iter().enumerate() {
            let what = |quantity: &str| format!("{group} group, histogram {name}: {quantity}");
            let histogram = &snapshot.histograms[*name];
            assert_eq!(
                histogram.sample_count,
                draws.len(),
                "{}",
                what("draw count")
            );
            let mut statistics = HistogramStatisticsSnapshot::default();
            for draw in draws {
                if let Some(other) = draw.statistics.get(&index) {
                    add_statistics(&mut statistics, other);
                }
            }
            assert_eq!(histogram.statistics, statistics, "{}", what("statistics"));
            // Sparse indices B and B + 1 are the underflow and overflow bins.
            let bins = histogram
                .bins
                .iter()
                .chain([&histogram.underflow_bin, &histogram.overflow_bin]);
            for (bin_index, bin) in bins.enumerate() {
                let mut fills = Fill::default();
                let (mut sum_sq, mut scale_sq) = (0.0, 0.0);
                for fill in draws
                    .iter()
                    .filter_map(|draw| draw.fills.get(&(index, bin_index)))
                {
                    fills.add(fill);
                    sum_sq += fill.weight * fill.weight;
                    scale_sq += fill.scale * fill.scale;
                }
                assert_close(bin.sum_weights, fills.weight, fills.scale, &what("bin sum"));
                // Second moments square whole draws, never single views.
                assert_close(
                    bin.sum_weights_squared,
                    sum_sq,
                    scale_sq,
                    &what("bin squares"),
                );
                assert_eq!(
                    (bin.entry_count, bin.mitigated_fill_count),
                    (fills.entries, fills.mitigated),
                    "{}",
                    what("bin counts")
                );
            }
        }
        Ok(())
    }

    /// Packs the varying-weight points as views into draws of nonuniform outer weight
    /// `W` and compares both groups with the views evaluated alone at weight `W/n`.
    #[test]
    #[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_ARGS"]
    fn children_match_manually_averaged_views() -> Result<()> {
        let (process, args, domain) = setup()?;
        let singles = batch(&domain).into_points();
        let dims = singles[0].continuous.len();
        ensure!(
            domain == Domain::continuous(dims),
            "group_mean views need a purely continuous fixture, got {domain:?}"
        );
        // Distinct views, views reused at other positions and weights, and identical
        // copies. One outer weight has two factors, as after a batch transform.
        let layout: [([usize; VIEWS], f64, f64); 4] = [
            ([0, 1, 2], 2.5, 1.0),
            ([3, 4, 5], 0.1 + 0.2, 1.0),
            ([6, 0, 3], 1.75, 4.0),
            ([2, 2, 2], 1.0e-3, 1.0),
        ];
        let packed: Batch = layout
            .into_iter()
            .map(|(views, sampler_weight, jacobian)| {
                let coordinates = views
                    .iter()
                    .flat_map(|&view| singles[view].continuous.iter().copied())
                    .collect();
                let mut point = Point::new(coordinates, vec![], sampler_weight);
                point.add_weight_factor("transform_jacobian", jacobian);
                point
            })
            .collect();
        // Each view alone is an ordinary point carrying the share W/n of its draw's weight.
        let views: Batch = packed
            .points()
            .iter()
            .flat_map(|draw| {
                let weight = draw.total_weight() / VIEWS as f64;
                draw.continuous
                    .chunks_exact(dims)
                    .map(move |view| Point::new(view.to_vec(), vec![], weight))
            })
            .collect();
        let request = EvaluationRequest {
            components: vec!["real".into(), "imag".into()],
            observables: true,
            details: true,
            diagnostics: true,
        };
        let evaluate =
            |evaluator: &mut dyn Evaluator, points: &Batch| -> Result<Vec<SampleOutput>> {
                let mut samples = Vec::with_capacity(points.len());
                evaluate_requested(evaluator, points, &request, &mut |sample| {
                    samples.push(sample);
                    Ok(())
                })?;
                Ok(samples)
            };
        let native_config = EvaluatorConfig::Gammaloop {
            params: serde_json::from_value(args)?,
        };
        let mut native = native_config.build()?;
        let reference = evaluate(native.as_mut(), &views)?;
        let (groups, remainder) = reference.as_chunks::<VIEWS>();
        assert!(remainder.is_empty());
        let expected: Vec<_> = groups.iter().map(ManualDraw::new).collect();
        for draw in &expected {
            // Otherwise dropped weights or repeated divisions could go unnoticed.
            ensure!(
                draw.values.iter().any(|mean| mean.value != 0.0)
                    && draw.fills.values().any(|fill| fill.weight != 0.0),
                "the fixture must give every draw nonzero values and observable fills"
            );
        }
        let contribution = reference[0]
            .observable_sample
            .as_ref()
            .expect("requested observables");
        let names: Vec<&str> = contribution
            .definition
            .histograms()
            .map(|(name, _)| name)
            .collect();
        let projection = native.training_projection();
        let metadata = json!({"kind": "group_mean", "views": VIEWS, "child": native.metadata()});
        drop(native);
        let mut native_samples: Option<Vec<SampleOutput>> = None;
        let view_count = NonZeroUsize::new(VIEWS).expect("a positive view count");
        for (label, child) in [("native", native_config), ("process", process)] {
            let mut group = EvaluatorConfig::GroupMean {
                params: GroupMeanParams::new(view_count, child)?,
            }
            .build()?;
            assert_eq!(group.domain(), Domain::continuous(VIEWS * dims));
            assert_eq!(group.evaluations_per_sample(), view_count);
            assert_eq!(group.metadata(), metadata);
            let samples = evaluate(group.as_mut(), &packed)?;
            for (index, (draw, sample)) in expected.iter().zip(&samples).enumerate() {
                assert_draw(label, index, draw, sample);
            }
            let options = EvalBatchOptions {
                require_training_values: true,
                stratification: None,
            };
            let result = group.eval_batch(&packed, &AccumulatorConfig::Gammaloop, options)?;
            assert_batch(label, &expected, &packed, &projection, &names, &result)?;
            if let Some(native_samples) = &native_samples {
                // Both children see identical view points, so the process wrapper
                // reproduces the native group bit for bit.
                for (native, process) in native_samples.iter().zip(&samples) {
                    assert_eq!(native.values, process.values);
                    assert_eq!(native.evaluation, process.evaluation);
                    assert_eq!(
                        native.diagnostics.as_ref().map(counters),
                        process.diagnostics.as_ref().map(counters)
                    );
                    assert_eq!(
                        native.observable_sample.as_ref().map(|c| &c.sample),
                        process.observable_sample.as_ref().map(|c| &c.sample)
                    );
                }
            } else {
                native_samples = Some(samples);
            }
        }
        Ok(())
    }

    /// A linear combination of two different native histograms must give the
    /// same grouped feedback in scalar training and full observable inference.
    #[test]
    #[ignore = "requires the prepared gg_hhh GammaLoop process fixture"]
    fn grouped_contrast_matches_the_two_native_histograms() -> Result<()> {
        let (process, mut args, domain) = setup()?;
        let plain = EvaluatorConfig::Gammaloop {
            params: serde_json::from_value(args.clone())?,
        };
        let samples = batch(&domain).into_points();
        let mut reference = plain.build()?;
        let mut packed = Vec::new();
        let mut expected = Vec::new();
        let coefficient = -0.375;
        for (j, w) in [0.1 + 0.2, 2.5, 1.0e-3].into_iter().enumerate() {
            let coordinates = &samples[j..j + VIEWS];
            let views: Batch = coordinates
                .iter()
                .map(|p| Point::new(p.continuous.clone(), vec![], w * (1.0 / VIEWS as f64)))
                .collect();
            let result = reference.eval_batch(
                &views,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions::default(),
            )?;
            let stats = result
                .accumulator
                .gammaloop()
                .expect("native histograms")
                .snapshot_bundle()?;
            let a = stats.histograms["graph_re"].bins[0].sum_weights;
            // The fixture has one graph, so graph_re and integral_re carry
            // identical fills. The imaginary histogram makes a swapped lookup visible.
            let b = stats.histograms["integral_im"].bins[0].sum_weights;
            ensure!(
                a != 0.0 && b != 0.0 && a != b,
                "distinct nonzero fills are needed in both histograms"
            );
            expected.push((a + coefficient * b, a.abs() + (coefficient * b).abs()));
            let xs = coordinates
                .iter()
                .flat_map(|p| p.continuous.iter().copied())
                .collect();
            packed.push(Point::new(xs, vec![], w));
        }
        drop(reference);
        let packed = Batch::new(packed);
        args["observable_components"] = json!({
            "contrast": {
                "observable": "graph_re",
                "bins": [[0, 1.0], [{"observable":"integral_im", "bin":0},coefficient]]
            }
        });
        args["training_projection"] = json!({"component":"contrast"});
        let native = EvaluatorConfig::Gammaloop {
            params: serde_json::from_value(args.clone())?,
        };
        let mut external = serde_json::to_value(process)?;
        external["args"] = args;
        let process: EvaluatorConfig = serde_json::from_value(external)?;
        for child in [native, process] {
            let mut evaluator = EvaluatorConfig::GroupMean {
                params: GroupMeanParams::new(NonZeroUsize::new(VIEWS).unwrap(), child)?,
            }
            .build()?;
            for mode in [
                AccumulatorConfig::scalar(),
                AccumulatorConfig::vector(
                    vec!["contrast".into()],
                    TrainingProjection::component("contrast"),
                ),
                AccumulatorConfig::Gammaloop,
            ] {
                let result = evaluator.eval_batch(
                    &packed,
                    &mode,
                    EvalBatchOptions {
                        require_training_values: true,
                        stratification: None,
                    },
                )?;
                assert_eq!(result.accumulator.sample_count(), expected.len() as i64);
                let feedback = result.feedback.as_ref().expect("requested feedback");
                assert_eq!(feedback.unmasked_values.len(), expected.len());
                for (&actual, &(value, scale)) in feedback.unmasked_values.iter().zip(&expected) {
                    assert_close(actual, value, scale, "cross-histogram group feedback");
                }
            }
        }
        Ok(())
    }
}
