//! Acceptance tests using a separately built wrapper and an explicit saved state.
//! Also run values_roundtrip with --no-default-features to exercise a GammaLoop-free host.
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
            for i in 0..7 {
                let xs = (0..*continuous_dims)
                    .map(|j| 0.13 + ((i * 7 + j * 3) % 19) as f64 / 25.)
                    .collect();
                result.push(Point::new(xs, path.clone(), 2.5));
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
    assert_eq!(
        result.values_row_major,
        raw.iter().map(|v| v * 2.5).collect::<Vec<_>>()
    );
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

    for format in ["binary", "json"] {
        let mut selected = config.clone();
        selected["command"]
            .as_array_mut()
            .unwrap()
            .extend([json!("--observable-format"), json!(format)]);
        let mut process = serde_json::from_value::<EvaluatorConfig>(selected)?.build()?;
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
    }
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
    for format in ["binary", "json"] {
        let mut selected = serde_json::to_value(&config)?;
        selected["command"]
            .as_array_mut()
            .unwrap()
            .extend([json!("--observable-format"), json!(format)]);
        let mut process = serde_json::from_value::<EvaluatorConfig>(selected)?.build()?;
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
            let collect =
                |evaluator: &mut dyn gammaboard::Evaluator| -> anyhow::Result<Vec<Value>> {
                    let mut rows = Vec::new();
                    gammaboard::evaluate_requested(evaluator, &batch, &request, &mut |sample| {
                        let definition =
                            sample.observable_sample.as_ref().map(|s| s.definition.id());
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
    let mut reference = None;
    for format in ["binary", "json"] {
        let mut selected = serde_json::to_value(&config)?;
        selected["command"]
            .as_array_mut()
            .unwrap()
            .extend([json!("--observable-format"), json!(format)]);
        let mut evaluator = serde_json::from_value::<EvaluatorConfig>(selected)?.build()?;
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
        let mut payload = serde_json::to_value(&snapshot)?;
        payload["definition"] = json!(snapshot.definition.as_ref().unwrap().id());
        if let Some(reference) = &reference {
            assert_eq!(&payload, reference);
        } else {
            reference = Some(payload);
        }
    }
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
