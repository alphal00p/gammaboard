//! Python SDK workers through the full stack. These need only PostgreSQL and a
//! Python with the SDK and NumPy, so `scripts/test_e2e.sh core` runs them.
use super::*;

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege and Python with the SDK"]
async fn full_stack_cli_python_tutorial_workers_e2e() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["w-1", "w-2"]).await?;

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let evaluator_dir = manifest_dir.join("process_api/examples/python_evaluator");
    let evaluator_python =
        std::env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
    let process_api_python = manifest_dir.join("process_api/python/src");
    let sampler_src = manifest_dir.join("process_api/examples/python_sampler/src");
    let sampler_pythonpath = format!("{}:{}", process_api_python.display(), sampler_src.display());
    let config = temp_config(&format!(
        r#"
name = "python-tutorial-workers-e2e"

[evaluator]
kind = "process_evaluator"
command = ["env", "PYTHONPATH={}", "{}", "-u", "-m", "run_evaluator"]
cwd = "{}"
domain = {{ rectangular = {{ discrete_cardinalities = [2, 3], continuous_dims = 2 }} }}
args = {{ scale = 1.0, bias = 0.0, freq_u = 2.0, freq_v = 1.25 }}

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"

[task_queue.accumulator]
kind = "vector"
components = ["value"]
training_projection = {{ kind = "component", name = "value" }}

[task_queue.accumulator.discrete_projections]
[[task_queue.accumulator.discrete_projections.items]]
name = "spin"
dims = [0]
fixed_dims = {{}}

[[task_queue.accumulator.discrete_projections.items]]
name = "channel_for_spin_0"
dims = [1]
fixed_dims = {{ "0" = 0 }}

[[task_queue]]
name = "sample-a"
kind = "sample"
stop_condition = {{ max_samples = 64 }}
sampler = {{ config = {{ kind = "process_sampler", command = ["env", "PYTHONPATH={sampler_pythonpath}", "{evaluator_python}", "-u", "-m", "run_sampler"], args = {{ seed = 13, training_samples = 64, feedback_window = 8 }} }} }}

"#,
        process_api_python.display(),
        evaluator_python,
        evaluator_dir.join("src").display(),
    ));

    harness.add_run(&config);
    let run_id = harness.run_id("python-tutorial-workers-e2e").await?;

    harness.assign_node("w-1", "sampler_aggregator", "python-tutorial-workers-e2e");
    harness.assign_node("w-2", "evaluator", "python-tutorial-workers-e2e");

    harness
        .wait_for(
            "Python tutorial task completes",
            Duration::from_secs(120),
            || async {
                let (state, failure_reason): (String, Option<String>) = sqlx::query_as(
                    "SELECT state, failure_reason FROM run_tasks WHERE run_id = $1 AND name = 'sample-a'",
                )
                .bind(run_id)
                .fetch_one(&harness.pool)
                .await?;
                anyhow::ensure!(
                    state != "failed",
                    "sample-a failed: {}",
                    failure_reason.unwrap_or_else(|| "no failure_reason".to_string())
                );
                Ok(state == "completed")
            },
        )
        .await?;

    harness
        .wait_for(
            "Python tutorial sampler checkpoint is persisted",
            Duration::from_secs(30),
            || async { Ok(harness.run_sampler_checkpoint(run_id).await?.is_some()) },
        )
        .await?;

    let completed_samples: i64 =
        sqlx::query_scalar("SELECT nr_completed_samples FROM runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&harness.pool)
            .await?;
    assert!(completed_samples >= 64);

    harness.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege and python+numpy"]
async fn full_stack_cli_python_observables_process_api_e2e() -> anyhow::Result<()> {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let example_dir = manifest_dir.join("process_api/examples/python_observables");
    let python = std::env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
    let process_api_python = manifest_dir.join("process_api/python/src");
    let pythonpath = format!(
        "{}:{}",
        process_api_python.display(),
        example_dir.join("src").display()
    );

    let preflight_output = tokio::time::timeout(
        Duration::from_secs(30),
        TokioCommand::new(&python)
            .args(["-c", "import run_evaluator"])
            .env("PYTHONPATH", &pythonpath)
            .current_dir(example_dir.join("src"))
            .output(),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "timed out preflighting python_observables runtime with {} using PYTHONPATH={}",
            python,
            pythonpath
        )
    })??;
    anyhow::ensure!(
        preflight_output.status.success(),
        "failed to preflight python_observables runtime with {} using PYTHONPATH={}\nstdout:\n{}\nstderr:\n{}",
        python,
        pythonpath,
        String::from_utf8_lossy(&preflight_output.stdout),
        String::from_utf8_lossy(&preflight_output.stderr)
    );

    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["w-1", "w-2"]).await?;

    let run_name = format!("python-observables-e2e-{}", unique_suffix());
    let config = temp_config(&format!(
        r#"
name = "{run_name}"

[evaluator]
kind = "process_evaluator"
command = ["env", "PYTHONPATH={pythonpath}", "{python}", "-u", "-m", "run_evaluator"]
cwd = "{}"
domain = {{ rectangular = {{ discrete_cardinalities = [], continuous_dims = 1 }} }}

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"

[task_queue.accumulator]
kind = "gammaloop"

[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = {{ max_samples = 8 }}
accumulator = "latest"
sampler = {{ config = {{ kind = "naive_monte_carlo", seed = 0 }} }}

[task_queue.queue_tuning]
max_batch_size = 8
target_batch_eval_ms = 1.0
"#,
        example_dir.join("src").display()
    ));

    harness.add_run(&config);
    let run_id = harness.run_id(&run_name).await?;
    harness.assign_node("w-1", "sampler_aggregator", &run_name);
    harness.assign_node("w-2", "evaluator", &run_name);

    sleep(Duration::from_secs(3)).await;
    let (startup_state, startup_failure): (String, Option<String>) = sqlx::query_as(
        "SELECT state, failure_reason FROM run_tasks WHERE run_id = $1 AND name = 'sample'",
    )
    .bind(run_id)
    .fetch_one(&harness.pool)
    .await?;
    anyhow::ensure!(
        startup_state != "failed",
        "sample failed during startup: {}",
        startup_failure.unwrap_or_else(|| "no failure_reason".to_string())
    );

    harness
        .wait_for("synthetic observable sample completes", Duration::from_secs(15), || {
            let pool = harness.pool.clone();
            async move {
                let (state, failure_reason): (String, Option<String>) = sqlx::query_as(
                    "SELECT state, failure_reason FROM run_tasks WHERE run_id = $1 AND name = 'sample'",
                )
                .bind(run_id)
                .fetch_one(&pool)
                .await?;
                anyhow::ensure!(
                    state != "failed",
                    "sample failed: {}",
                    failure_reason.unwrap_or_else(|| "no failure_reason".to_string())
                );
                Ok(state == "completed")
            }
        })
        .await?;

    let observable = harness
        .run_current_accumulator(run_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing current GammaLoop observable"))?;
    let real_count = observable
        .pointer("/estimate/components/0/state/count")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let histogram_sample_count = observable
        .pointer("/bundle/histograms/x/sample_count")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    assert!(
        real_count >= 8,
        "expected real estimate count >= 8, got {real_count}; observable={observable}"
    );
    assert!(
        histogram_sample_count >= 8,
        "expected x histogram sample_count >= 8, got {histogram_sample_count}; observable={observable}"
    );

    let persisted = harness
        .latest_task_persisted_observable(run_id, "sample")
        .await?;
    assert_eq!(
        persisted
            .pointer("/bundle/histograms/x/title")
            .and_then(JsonValue::as_str),
        Some("x")
    );

    harness.cleanup().await?;
    Ok(())
}
