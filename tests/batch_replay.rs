//! `gammaboard batch replay` against an isolated, migrated database.
//!
//! The fixture reproduces the 2026-12-10 NLO failure with the synthetic unit
//! evaluator: its observable weights are scaled so that the squares of the
//! smaller entries are subnormal, and its build switches the building thread to
//! FTZ/DAZ like a library linked with crtfastmath.o.
#![cfg(all(feature = "symbolica", target_arch = "x86_64"))]

use gammaboard::core::{AccumulatorConfig, WorkQueueStore, next_batch_ids};
use gammaboard::evaluation::observable_diagnostics::MomentLocation;
use gammaboard::runners::batch_replay::{
    ReplayOptions, ReplayOutcome, ReplayReport, ReplayStage, ReplayThread, replay_batch,
};
use gammaboard::utils::float_env::FloatEnvironment;
use gammaboard::{Batch, LatentBatch, PgStore, Point};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::time::{SystemTime, UNIX_EPOCH};

const CARD: &str = r#"
name = "NAME"
[evaluator]
kind = "unit"
continuous_dims = 1
emulate_fast_math_library = true
observables = { histograms = 1, bins = 4, filled_bins_per_sample = 1, weight_scale = 1e-155 }
[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = { max_samples = 64 }
accumulator = { config = "gammaloop" }
sampler = { config = { kind = "naive_monte_carlo", seed = 1 } }
"#;
const RECORDED_ERROR: &str = "observables: non-finite or inconsistent histogram moments";
/// Sampler weights of the draws; zero is an empty draw. Scaled by 1e-155, the
/// entries are 2.6e-158, 1.2e-155 and 3.1e-156, with squares of 1e-315 to
/// 1e-310: in the incident, low-pT bins were filled only by draws with
/// weights between 1e-274 and 1e-140.
const DRAW_WEIGHTS: [f64; 5] = [0.0026, 0.0, 1.2, 0.0, 0.31];
const ENTRIES: usize = 3;
const DRAWS: usize = DRAW_WEIGHTS.len();

fn database_url() -> String {
    std::env::var("GAMMABOARD_TEST_DATABASE_URL")
        .expect("set GAMMABOARD_TEST_DATABASE_URL to an isolated, migrated test database")
}

/// A failed batch whose entries all fall into bin 1.
async fn failed_batch(pool: &PgPool) -> (i32, i64) {
    let store = PgStore::new(pool.clone());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let card = CARD.replace("NAME", &format!("batch-replay-{nanos}"));
    let definition = gammaboard::api::runs::parse_run_add_config_toml(&card).unwrap();
    let run_id = gammaboard::api::runs::create_run(&store, definition)
        .await
        .unwrap()
        .run_id;
    let task_id: i64 =
        sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id = $1 AND name = 'sample'")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let points = DRAW_WEIGHTS
        .iter()
        .map(|&weight| Point::new(vec![0.3], Vec::new(), weight));
    let batch = LatentBatch::from_batch(&Batch::from_iter(points))
        .for_evaluation(AccumulatorConfig::Gammaloop);
    let ids = next_batch_ids(1);
    store
        .insert_batches(run_id, task_id, false, &ids, &[batch])
        .await
        .unwrap();
    sqlx::query(
        "UPDATE batches SET status = 'failed', retry_count = 3, last_error = $2 WHERE id = $1",
    )
    .bind(ids[0])
    .bind(RECORDED_ERROR)
    .execute(pool)
    .await
    .unwrap();
    (run_id, ids[0])
}

/// Everything a replay could conceivably change.
async fn database_state(pool: &PgPool, run_id: i32) -> String {
    sqlx::query_scalar(
        "SELECT concat_ws(' | ',
            (SELECT string_agg(concat_ws(',', id, status, retry_count, reclaim_count, last_error,
                claim_token, claimed_at, completed_at), ';' ORDER BY id) FROM batches WHERE run_id = $1),
            (SELECT count(*) FROM batch_results r JOIN batches b ON b.id = r.batch_id WHERE b.run_id = $1),
            (SELECT string_agg(concat_ws(',', id, state), ';' ORDER BY id) FROM run_tasks WHERE run_id = $1),
            (SELECT count(*) FROM nodes))",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn options(batch_id: i64) -> ReplayOptions {
    ReplayOptions {
        batch_id,
        ..Default::default()
    }
}

fn assert_build_changed_the_environment(report: &ReplayReport) {
    let trace = &report.float_environment;
    let change = trace.build_change.as_ref().expect("the build sets FTZ/DAZ");
    assert!(change.enables_flush_to_zero(), "{change}");
    assert_eq!(trace.before_build, Some(FloatEnvironment::IEEE_DEFAULT));
    assert_eq!(trace.after_build, Some(FloatEnvironment::IEEE_DEFAULT));
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn replay_reproduces_flush_to_zero_failures_without_writing() {
    let url = database_url();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let (run_id, batch_id) = failed_batch(&pool).await;
    let before = database_state(&pool, run_id).await;

    // A guarded worker evaluates with the default environment: valid.
    let report = replay_batch(&url, options(batch_id)).await.unwrap();
    assert_eq!(report.outcome, ReplayOutcome::Valid, "{report:#?}");
    assert_eq!(report.batch.status, "failed");
    assert_eq!(report.batch.last_error.as_deref(), Some(RECORDED_ERROR));
    assert_eq!((report.batch.samples, report.batch.retry_count), (DRAWS, 3));
    assert_eq!(report.evaluator, "unit");
    assert_eq!(report.thread, ReplayThread::Build);
    assert_build_changed_the_environment(&report);
    assert_eq!(
        report.float_environment.evaluation,
        Some(FloatEnvironment::IEEE_DEFAULT)
    );
    assert!(report.inconsistencies.is_empty(), "{report:#?}");
    assert!(report.evaluation_validation.as_ref().unwrap().valid);
    assert!(
        report
            .default_environment_validation
            .as_ref()
            .unwrap()
            .valid
    );
    assert!(report.warnings.is_empty(), "{report:#?}");

    // On a fresh thread as well.
    let report = replay_batch(
        &url,
        ReplayOptions {
            thread: ReplayThread::Fresh,
            ..options(batch_id)
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (report.outcome, report.thread),
        (ReplayOutcome::Valid, ReplayThread::Fresh),
        "{report:#?}"
    );
    assert_build_changed_the_environment(&report);

    // What an unguarded worker did: evaluate under FTZ/DAZ. FTZ drops the
    // subnormal squares, and DAZ reads N·mean² as zero, so the evaluation
    // thread accepts the result. Submission validates with the IEEE default
    // environment and rejects it, as for batch 7536951070391349762 of run 8.
    let ftz = FloatEnvironment::parse("0x9fc0").unwrap();
    let report = replay_batch(
        &url,
        ReplayOptions {
            float_environment: Some(ftz),
            ..options(batch_id)
        },
    )
    .await
    .unwrap();
    assert_eq!(report.outcome, ReplayOutcome::Invalid, "{report:#?}");
    assert_eq!(report.stage, Some(ReplayStage::Validate));
    assert_eq!(report.float_environment.forced, Some(ftz));
    assert_eq!(report.float_environment.evaluation, Some(ftz));
    let error = report.error.as_deref().unwrap();
    assert!(
        error.starts_with(&format!(
            "evaluation error: observables: inconsistent histogram moments: histogram 'synthetic_000000' bin 1 ({ENTRIES} entries in {DRAWS} samples, mean "
        )),
        "{error}"
    );
    assert!(
        error.ends_with("; validating thread: gradual underflow"),
        "{error}"
    );
    assert!(
        report.evaluation_validation.as_ref().unwrap().valid,
        "{report:#?}"
    );
    let default = report.default_environment_validation.as_ref().unwrap();
    assert_eq!(default.error.as_deref(), Some(error));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("submission validation rejects")),
        "{report:#?}"
    );
    let bin = &report.inconsistencies[0];
    assert_eq!(bin.observable, "synthetic_000000");
    assert_eq!(
        bin.location,
        MomentLocation::Bin {
            index: 1,
            flow: None
        }
    );
    assert_eq!((bin.entries, bin.samples), (Some(ENTRIES), DRAWS));
    let mean = DRAW_WEIGHTS.iter().sum::<f64>() * 1e-155 / DRAWS as f64;
    assert!((bin.mean - mean).abs() <= 1e-3 * mean, "{bin:?}");
    assert_eq!(bin.failing, "square", "{bin:?}");
    assert!(
        bin.raw_square == 0.0 && bin.centered_square > 0.0,
        "{bin:?}"
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["outcome"], "invalid");
    assert_eq!(json["float_environment"]["forced"]["mxcsr"], "0x9fc0");
    assert_eq!(json["inconsistencies"][0]["location"]["kind"], "bin");

    // Only GammaLoop evaluators have a state folder, and the batch must exist.
    let error = replay_batch(
        &url,
        ReplayOptions {
            state_folder: Some("states/elsewhere".into()),
            ..options(batch_id)
        },
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("--state-folder applies to GammaLoop"),
        "{error:#}"
    );
    let error = replay_batch(&url, options(i64::MAX)).await.unwrap_err();
    assert!(error.to_string().contains("does not exist"), "{error:#}");

    // The service executable prints the same report as JSON.
    // Its own runtime configuration, so it never falls back to the default
    // database URL.
    let scratch = tempfile::tempdir().unwrap();
    let runtime = include_str!("../src/config_defaults/runtime.toml").replace(
        "url = \"postgresql://postgres@127.0.0.1:5400/gammaboard_db\"",
        &format!("url = {url:?}"),
    );
    assert!(runtime.contains(&url));
    std::fs::write(scratch.path().join("runtime.toml"), runtime).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gammaboard"))
        .current_dir(scratch.path())
        .args(["--database-url", &url, "--json", "batch", "replay"])
        .arg(batch_id.to_string())
        .args(["--thread", "fresh", "--mxcsr", "0x9fc0"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(printed["outcome"], "invalid", "{printed}");
    assert_eq!(printed["thread"], "fresh");
    assert_eq!(printed["batch"]["id"], batch_id);
    assert!(
        printed["float_environment"]["build_change"]["summary"]
            .as_str()
            .unwrap()
            .contains("FTZ off -> on"),
        "{printed}"
    );

    assert_eq!(database_state(&pool, run_id).await, before);
}
