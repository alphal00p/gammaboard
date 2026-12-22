//! Strict rejection and zeroing of flagged GammaLoop rows by a separately built
//! wrapper and the native evaluator. `GAMMABOARD_TEST_GAMMALOOP_STRICT_ARGS` names
//! wrapper arguments without `reject_flagged_rows` or `zero_flagged_rows`, for a state with fixed dimensions and observables
//! whose stability settings flag some but not all of the scanned rows. For example,
//! generate the state with a `rotation_axis` and set one Double level with relative
//! tolerances of `1e-12` through `runtime_overrides`. A separate target keeps this
//! fixture out of `rust_gammaloop_process`'s ignored checks.
#![cfg(feature = "gammaloop")]
use gammaboard::{
    AccumulatorConfig, Batch, Domain, EngineError, EvalBatchOptions, Evaluator, EvaluatorBatch,
    EvaluatorConfig, Point,
};
use serde_json::{Value, json};
use std::{env, fs, process::Command};

/// The process configuration, its wrapper arguments and the described domain.
fn setup() -> anyhow::Result<(EvaluatorConfig, Value, Domain)> {
    let binary = env::var("GAMMABOARD_TEST_GAMMALOOP_PROCESS")?;
    let args_file = env::var("GAMMABOARD_TEST_GAMMALOOP_STRICT_ARGS")?;
    let args: Value = serde_json::from_slice(&fs::read(&args_file)?)?;
    let description = Command::new(&binary)
        .args(["--describe", &args_file])
        .output()?;
    anyhow::ensure!(
        description.status.success(),
        "{}",
        String::from_utf8_lossy(&description.stderr)
    );
    let description: Value = serde_json::from_slice(&description.stdout)?;
    let domain: Domain = serde_json::from_value(description["domain"].clone())?;
    let config = serde_json::from_value(json!({
        "kind":"process_evaluator", "command":[binary], "domain":domain,
        "args":args,
    }))?;
    Ok((config, args, domain))
}

/// Each row's `real` and `imag` values and whether GammaLoop flagged it as NaN or
/// unstable, from a request with diagnostics.
fn flagged_rows(
    evaluator: &mut dyn Evaluator,
    batch: &Batch,
) -> anyhow::Result<(Vec<Vec<f64>>, Vec<bool>)> {
    let (mut values, mut flagged) = (Vec::new(), Vec::new());
    evaluator.eval_samples(batch, &["real".into(), "imag".into()], &mut |sample| {
        let diagnostics = sample
            .diagnostics
            .ok_or_else(|| EngineError::eval("missing diagnostics"))?;
        flagged.push(diagnostics.count_nan_or_unstable > 0);
        values.push(sample.values);
        Ok(())
    })?;
    Ok((values, flagged))
}

#[test]
#[ignore = "requires GAMMABOARD_TEST_GAMMALOOP_PROCESS and GAMMABOARD_TEST_GAMMALOOP_STRICT_ARGS"]
fn strict_native_and_process_evaluators_reject_the_same_flagged_row() -> anyhow::Result<()> {
    let (config, args, domain) = setup()?;
    anyhow::ensure!(
        args.get("reject_flagged_rows").is_none(),
        "the strict fixture arguments must leave reject_flagged_rows unset"
    );
    anyhow::ensure!(
        args.get("zero_flagged_rows").is_none(),
        "the strict fixture arguments must leave zero_flagged_rows unset"
    );
    let dimensions = domain
        .fixed_continuous_dims()
        .ok_or_else(|| anyhow::anyhow!("the strict fixture needs fixed dimensions"))?;
    let depth = domain
        .fixed_discrete_depth()
        .ok_or_else(|| anyhow::anyhow!("the strict fixture needs a fixed depth"))?;
    let discrete = vec![0; depth];
    let scan = Batch::new(
        (0..24)
            .map(|i| {
                let xs = (0..dimensions)
                    .map(|j| 0.13 + ((i * 7 + j * 3) % 19) as f64 / 25.)
                    .collect();
                Point::new(xs, discrete.clone(), 0.1 + 0.2)
            })
            .collect(),
    );
    let native_config = |args: &Value| -> anyhow::Result<EvaluatorConfig> {
        Ok(EvaluatorConfig::Gammaloop {
            params: serde_json::from_value(args.clone())?,
        })
    };
    let mut native = native_config(&args)?.build()?;
    let mut process = config.build()?;
    anyhow::ensure!(
        native.descriptor().observables,
        "the strict fixture needs observables"
    );

    // By default, flagged rows keep their finite values, with or without diagnostics.
    let (values, flags) = flagged_rows(&mut *native, &scan)?;
    assert_eq!(
        (values.clone(), flags.clone()),
        flagged_rows(&mut *process, &scan)?
    );
    let first = flags
        .iter()
        .position(|&flagged| flagged)
        .ok_or_else(|| anyhow::anyhow!("the strict fixture must flag a scanned row"))?;
    anyhow::ensure!(
        flags.contains(&false),
        "the strict fixture must leave a scanned row unflagged"
    );
    let components = ["real".to_string(), "imag".to_string()];
    let flat: Vec<f64> = values.iter().flatten().copied().collect();
    assert!(flat.iter().all(|value| value.is_finite()));
    assert_eq!(native.eval_values(&scan, &components)?, flat);
    assert_eq!(process.eval_values(&scan, &components)?, flat);

    let mut strict_args = args.clone();
    strict_args["reject_flagged_rows"] = json!(true);
    let mut strict_config = serde_json::to_value(&config)?;
    strict_config["args"] = strict_args.clone();
    let mut strict_native = native_config(&strict_args)?.build()?;
    let mut strict_process = serde_json::from_value::<EvaluatorConfig>(strict_config)?.build()?;
    let mut metadata = native.metadata();
    assert!(metadata.get("reject_flagged_rows").is_none());
    metadata["reject_flagged_rows"] = json!(true);
    assert_eq!(strict_native.metadata(), metadata);
    assert_eq!(strict_process.metadata(), metadata);
    assert_eq!(strict_process.descriptor(), process.descriptor());

    // Values-only, scalar and histogram requests fail at the first flagged row, before
    // returning any output. The same batch fails again: the rejection is deterministic.
    let options = EvalBatchOptions::default();
    let mut messages = Vec::new();
    for evaluator in [&mut strict_native, &mut strict_process] {
        let errors = [
            evaluator.eval_values(&scan, &components).err(),
            evaluator.eval_values(&scan, &["value".into()]).err(),
            evaluator
                .eval_batch(&scan, &AccumulatorConfig::scalar(), options)
                .err(),
            evaluator
                .eval_batch(&scan, &AccumulatorConfig::Gammaloop, options)
                .err(),
            evaluator.eval_values(&scan, &components).err(),
        ];
        let mut evaluator_messages = Vec::new();
        for error in errors {
            let message = error
                .ok_or_else(|| anyhow::anyhow!("a strict request accepted a flagged row"))?
                .to_string();
            assert!(
                message.contains("GammaLoop flagged its result as")
                    && message.contains(&format!("row={first} point_sha256="))
                    && message.contains("; reject_flagged_rows is set"),
                "{message}"
            );
            evaluator_messages.push(message);
        }
        messages.push(evaluator_messages);
    }
    // The host adds worker context, including recent stderr, to the native message.
    for (native_message, process_message) in messages[0].iter().zip(&messages[1]) {
        assert!(
            native_message.ends_with("; reject_flagged_rows is set")
                && native_message.matches("point_sha256=").count() == 1,
            "{native_message}"
        );
        let cause = native_message
            .strip_prefix("evaluation error: ")
            .unwrap_or(native_message.as_str());
        assert!(
            process_message.contains(cause),
            "{process_message} lacks {cause}"
        );
    }

    // Both strict evaluators remain usable and agree with the default on unflagged rows.
    let unflagged: Vec<usize> = (0..flags.len()).filter(|&row| !flags[row]).collect();
    let stable = Batch::new(
        unflagged
            .iter()
            .map(|&row| scan.points()[row].clone())
            .collect(),
    );
    let stable_values: Vec<f64> = unflagged
        .iter()
        .flat_map(|&row| values[row].clone())
        .collect();
    let expected = native.eval_batch(&stable, &AccumulatorConfig::Gammaloop, options)?;
    let gammaboard::AccumulatorState::Gammaloop(expected) = expected.accumulator else {
        panic!("observable accumulator");
    };
    let expected = serde_json::to_value(expected.snapshot_bundle()?)?;
    for evaluator in [&mut strict_native, &mut strict_process] {
        assert_eq!(evaluator.eval_values(&stable, &components)?, stable_values);
        let actual = evaluator.eval_batch(&stable, &AccumulatorConfig::Gammaloop, options)?;
        let gammaboard::AccumulatorState::Gammaloop(actual) = actual.accumulator else {
            panic!("observable accumulator");
        };
        assert_eq!(serde_json::to_value(actual.snapshot_bundle()?)?, expected);
    }

    // zero_flagged_rows replaces exactly the flagged rows by zero in both
    // evaluators, keeps the others and still counts the flagged rows.
    let with_args = |args: &Value| -> anyhow::Result<EvaluatorConfig> {
        let mut config = serde_json::to_value(&config)?;
        config["args"] = args.clone();
        Ok(serde_json::from_value(config)?)
    };
    let mut zero_args = args.clone();
    zero_args["zero_flagged_rows"] = json!(true);
    let mut zero_native = native_config(&zero_args)?.build()?;
    let mut zero_process = with_args(&zero_args)?.build()?;
    let mut metadata = native.metadata();
    assert!(metadata.get("zero_flagged_rows").is_none());
    metadata["zero_flagged_rows"] = json!(true);
    assert_eq!(zero_native.metadata(), metadata);
    assert_eq!(zero_process.metadata(), metadata);
    assert_eq!(zero_process.descriptor(), process.descriptor());
    let zeroed: Vec<Vec<f64>> = values
        .iter()
        .zip(&flags)
        .map(|(row, &flagged)| {
            if flagged {
                vec![0.0; row.len()]
            } else {
                row.clone()
            }
        })
        .collect();
    let zeroed_flat: Vec<f64> = zeroed.iter().flatten().copied().collect();
    let flagged_count = flags.iter().filter(|&&flagged| flagged).count();
    let expected_histograms = expected["histograms"].as_object().unwrap();
    let mut zero_bundles = Vec::new();
    for evaluator in [&mut zero_native, &mut zero_process] {
        assert_eq!(
            flagged_rows(&mut **evaluator, &scan)?,
            (zeroed.clone(), flags.clone())
        );
        assert_eq!(evaluator.eval_values(&scan, &components)?, zeroed_flat);
        let batch = evaluator.eval_batch(&scan, &AccumulatorConfig::Gammaloop, options)?;
        let gammaboard::AccumulatorState::Gammaloop(state) = batch.accumulator else {
            panic!("observable accumulator");
        };
        assert_eq!(
            state.diagnostics.count_nan_or_unstable,
            i64::try_from(flagged_count)?
        );
        let bundle = serde_json::to_value(state.snapshot_bundle()?)?;
        // Every scanned row is a draw, and only the zeroed ones fill nothing.
        let histograms = bundle["histograms"].as_object().unwrap();
        assert_eq!(histograms.len(), expected_histograms.len());
        for (name, histogram) in histograms {
            assert_eq!(histogram["sample_count"], json!(scan.len()), "{name}");
            let expected_bins = expected_histograms[name]["bins"].as_array().unwrap();
            let actual_bins = histogram["bins"].as_array().unwrap();
            assert_eq!(actual_bins.len(), expected_bins.len(), "{name}");
            for (actual_bin, expected_bin) in actual_bins.iter().zip(expected_bins) {
                assert_eq!(
                    actual_bin["sum_weights"], expected_bin["sum_weights"],
                    "{name}: {actual_bin}"
                );
                assert_eq!(
                    actual_bin["sum_weights_squared"], expected_bin["sum_weights_squared"],
                    "{name}: {actual_bin}"
                );
            }
        }
        zero_bundles.push(bundle);
    }
    assert_eq!(zero_bundles[0], zero_bundles[1]);

    // Rejecting and zeroing are mutually exclusive in both evaluators.
    let mut both_args = zero_args.clone();
    both_args["reject_flagged_rows"] = json!(true);
    for result in [
        native_config(&both_args).and_then(|config| Ok(config.build()?)),
        with_args(&both_args).and_then(|config| Ok(config.build()?)),
    ] {
        let message = match result {
            Ok(_) => anyhow::bail!("conflicting flagged-row settings were accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            message.contains("reject_flagged_rows and zero_flagged_rows are mutually exclusive"),
            "{message}"
        );
    }
    Ok(())
}
