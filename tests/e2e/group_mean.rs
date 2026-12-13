//! `group_mean` through the real API, worker admission, queue and PostgreSQL.
//!
//! `tests/fixtures/packed_draws.py` packs two views of a two-coordinate unit
//! child into each draw. Their values `c ± t` cancel to a signed group mean `c`,
//! so counting the views as independent rows would overstate the uncertainty.
//! The sampler rejects any feedback other than `w * c` per draw, in draw order.
use super::*;
use anyhow::Context;
use gammaboard::evaluation::AccumulatorState;
use std::env;

const DRAWS: usize = 509;

/// The child values of both views of draw `k` and its weight, as packed by
/// `tests/fixtures/packed_draws.py`. Dyadic values make every sum exact.
fn draw(k: usize) -> ([f64; 2], f64) {
    let c = ((k % 9) as f64 - 3.0) / 8.0;
    let t = ((k % 7) as f64 + 1.0) / 2.0;
    ([c + t, c - t], 2_f64.powi((k % 4) as i32 - 1))
}

/// Standard error of the mean of independent `values`.
fn standard_error(values: &[f64]) -> f64 {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (variance / n).sqrt()
}

#[tokio::test]
#[ignore = "requires disposable postgres with CREATE DATABASE privilege"]
async fn group_mean_counts_draws_and_weights_each_mean_once() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let python = env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/packed_draws.py");
    let config = temp_config(&format!(
        r#"
name = "group-mean"
[evaluator]
kind = "group_mean"
views = 2
child = {{ kind = "unit", continuous_dims = 2, value_coordinate = 1 }}
[sampler_aggregator_runner_params]
min_tick_time_ms = 1
frontend_sync_interval_ms = 50
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 7
max_generation_size = 29
[[task_queue]]
name = "packed"
kind = "sample"
stop_condition = {{ max_samples = {DRAWS} }}
accumulator = {{ config = "scalar" }}
sampler = {{ config = {{ kind = "process_sampler", command = [{python:?}, "-u", {fixture:?}] }} }}
"#
    ));
    harness.add_run(&config);
    let run = harness.run_id("group-mean").await?;
    harness.start_nodes(&["gm-s", "gm-e1", "gm-e2"]).await?;
    // Admission places one complete group: a sampler and both evaluators.
    let start = harness
        .cli()
        .args(["--json", "run", "start", &run.to_string()])
        .assert()
        .success();
    let receipt: JsonValue = serde_json::from_slice(&start.get_output().stdout)?;
    let mut roles: Vec<&str> = receipt["start"]["assignments"]
        .as_array()
        .context("admission receipt")?
        .iter()
        .filter_map(|assignment| assignment["role"].as_str())
        .collect();
    roles.sort_unstable();
    assert_eq!(roles, ["evaluator", "evaluator", "sampler_aggregator"]);
    harness
        .wait_for(
            "group_mean stage completes",
            Duration::from_secs(90),
            || async {
                let (state, failure): (String, Option<String>) =
                    sqlx::query_as("SELECT state, failure_reason FROM run_tasks WHERE run_id=$1")
                        .bind(run)
                        .fetch_one(&harness.pool)
                        .await?;
                // A rejected feedback assertion of the sampler surfaces here.
                anyhow::ensure!(state != "failed", "group_mean stage failed: {failure:?}");
                Ok(state == "completed")
            },
        )
        .await?;
    // Budgets and counts refer to draws, not to the 2 * DRAWS child evaluations.
    let draws = DRAWS as i64;
    let stage: (i64, i64) = sqlx::query_as(
        "SELECT nr_produced_samples, nr_completed_samples FROM run_tasks WHERE run_id=$1",
    )
    .bind(run)
    .fetch_one(&harness.pool)
    .await?;
    assert_eq!(stage, (draws, draws));
    assert_eq!(harness.run_sample_progress(run).await?, (draws, draws));
    let observable = harness
        .run_current_accumulator(run)
        .await?
        .context("published group_mean result")?;
    let AccumulatorState::Vector(state) = AccumulatorState::from_json(&observable)? else {
        anyhow::bail!("expected the scalar accumulator: {observable}");
    };
    let host = &state.component("value").context("value component")?.state;
    // One weighted group mean per draw, and the views as if they were independent rows.
    let (groups, rows): (Vec<f64>, Vec<[f64; 2]>) = (0..DRAWS)
        .map(|k| {
            let ([a, b], weight) = draw(k);
            (weight * ((a + b) / 2.0), [weight * a, weight * b])
        })
        .unzip();
    // Exact in any order: a doubled, missing or per-view weight changes these sums.
    assert_eq!(host.count, draws);
    assert_eq!(host.sum_weighted_value, groups.iter().sum::<f64>());
    assert_eq!(host.sum_sq, groups.iter().map(|g| g * g).sum::<f64>());
    assert_eq!(host.mean(), groups.iter().sum::<f64>() / DRAWS as f64);
    let expected = standard_error(&groups);
    let error = host.stderr().context("grouped uncertainty")?;
    assert!(
        (error - expected).abs() < 1e-12 * expected,
        "{error} != {expected}"
    );
    // The views cancel within each draw, which independent rows would ignore.
    let rows = standard_error(&rows.concat());
    assert!(
        rows > 4.0 * expected,
        "row error {rows} vs grouped {expected}"
    );
    harness.cleanup().await
}
