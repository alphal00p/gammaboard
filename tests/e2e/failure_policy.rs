use super::*;
use anyhow::Context;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn failure_policy() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["s", "e"]).await?;
    // One batch isolates retry limits from scheduling. The last case instead fails
    // its eighth batch for good while most of its 64 batches are still queued, so
    // the task failure must discard them. Every case starts fresh engines, but
    // shares the database and idle worker processes.
    for (name, evaluator, sampler, retries, failure) in [
        ("sampler", "", ", fail_on_produce_batch_nr = 1", 0, Some("")),
        (
            "materializer",
            "",
            ", fail_on_materialize_batch_nr = 1",
            1,
            None,
        ),
        ("evaluate-once", "fail_on_batch_nrs = [1]", "", 1, None),
        ("evaluate-twice", "fail_on_batch_nrs = [1,2]", "", 2, None),
        (
            "evaluate-exhausted",
            "fail_on_batch_nrs = [1,2,3]",
            "",
            3,
            Some("3/3"),
        ),
        (
            "build",
            "fail_on_build = true",
            "",
            0,
            Some("unit evaluator injected build failure"),
        ),
        (
            "exhausted-with-queued-work",
            "fail_on_batch_nrs = [8]\ntiming = { per_sample_seconds = 0.001 }",
            "",
            1,
            Some("1/1"),
        ),
    ] {
        eprintln!("failure policy: {name}");
        let (batches, max_retries) = match name {
            "exhausted-with-queued-work" => (64, 1),
            _ => (1, 3),
        };
        let samples: i64 = 32 * batches;
        harness.add_run(&temp_config(&format!(
            r#"
name = "{name}"
[evaluator]
kind = "unit"
{evaluator}
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 32
max_batch_retries = {max_retries}
[[task_queue]]
kind = "sample"
stop_condition = {{ max_samples = {samples} }}
accumulator = {{ config = "scalar" }}
sampler = {{ config = {{ kind = "naive_monte_carlo" {sampler} }} }}
"#
        )));
        let run = harness.run_id(name).await?;
        harness.assign_node("s", "sampler_aggregator", name);
        harness.assign_node("e", "evaluator", name);
        if retries > 0 {
            wait_for_batch_retry_count(&harness, run, retries, Duration::from_secs(30)).await?;
        }
        if let Some(reason) = failure {
            wait_for_task_failed_and_run_unassigned(&harness, run, Duration::from_secs(30)).await?;
            let actual: String =
                sqlx::query_scalar("SELECT failure_reason FROM run_tasks WHERE run_id=$1")
                    .bind(run)
                    .fetch_one(&harness.pool)
                    .await?;
            anyhow::ensure!(
                !actual.is_empty() && actual.contains(reason),
                "{name}: {actual}"
            );
            if retries == max_retries {
                wait_for_failed_batch(&harness, run, Duration::from_secs(10)).await?;
            }
        } else {
            wait_for_task_state(&harness, run, "completed", Duration::from_secs(30)).await?;
            anyhow::ensure!(
                harness.run_sample_progress(run).await? == (samples, samples),
                "{name}: retry changed counts"
            );
            let failed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM batches WHERE run_id=$1 AND status='failed'",
            )
            .bind(run)
            .fetch_one(&harness.pool)
            .await?;
            anyhow::ensure!(
                failed == 0,
                "{name}: recovered batch left permanently failed"
            );
        }
        wait_for_bounded_queue(&harness, run, Duration::from_secs(10))
            .await
            .with_context(|| format!("failure policy case {name}"))?;
    }
    harness.cleanup().await
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Python with NumPy"]
async fn invalid_results_publish_neither_progress_nor_feedback() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["s", "e"]).await?;
    let python = std::env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invalid_evaluator.py");
    for process in [false, true] {
        for training in [false, true] {
            let name = format!("invalid-{process}-{training}");
            let evaluator = if process {
                format!(
                    r#"kind = "process_evaluator"
command = [{python:?}, {fixture:?}]
domain = {{ rectangular = {{ continuous_dims = 1, discrete_cardinalities = [] }} }}"#
                )
            } else {
                "kind = 'symbolica'\nsource = {kind='expression',expr='10^200'}\nargs = ['x']"
                    .into()
            };
            let accumulator = if process {
                r#"{ kind = "vector", components = ["value"], training_projection = { kind = "component", name = "value" } }"#
            } else {
                "'scalar'"
            };
            let window = if training { 4 } else { 0 };
            harness.add_run(&temp_config(&format!(
                r#"
name = "{name}"
[evaluator]
{evaluator}
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 4
max_batch_retries = 1
[[task_queue]]
kind = "sample"
stop_condition = {{ max_samples = 4 }}
accumulator = {{ config = {accumulator} }}
sampler = {{ config = {{ kind = "naive_monte_carlo", training_window_samples = {window} }} }}
"#
            )));
            let run = harness.run_id(&name).await?;
            harness.assign_node("s", "sampler_aggregator", &name);
            harness.assign_node("e", "evaluator", &name);
            wait_for_task_failed_and_run_unassigned(&harness, run, Duration::from_secs(30)).await?;
            let reason: String =
                sqlx::query_scalar("SELECT failure_reason FROM run_tasks WHERE run_id=$1")
                    .bind(run)
                    .fetch_one(&harness.pool)
                    .await?;
            anyhow::ensure!(
                reason.contains("non-finite second moment"),
                "{name}: {reason}"
            );
            anyhow::ensure!(
                harness.run_sample_progress(run).await?.1 == 0,
                "invalid batch advanced progress"
            );
            // A failed task discards its completed rows too, so counting them proves
            // nothing. The invalid result must have failed its batch instead, and
            // the queue keeps failed rows with their error.
            wait_for_bounded_queue(&harness, run, Duration::from_secs(10))
                .await
                .with_context(|| format!("invalid result case {name}"))?;
            let rejected: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM batches WHERE run_id=$1 AND status='failed'
                 AND last_error LIKE '%non-finite second moment%'",
            )
            .bind(run)
            .fetch_one(&harness.pool)
            .await?;
            anyhow::ensure!(rejected > 0, "{name}: invalid batch was not rejected");
            let checkpoint = harness
                .run_sampler_checkpoint(run)
                .await?
                .expect("initial checkpoint");
            anyhow::ensure!(
                checkpoint["sampler_snapshot"]["state"]["returned_samples"] == 0,
                "invalid feedback reached sampler: {checkpoint}"
            );
        }
    }
    harness.cleanup().await
}
