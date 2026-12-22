//! Tests that need a GammaLoop state or Apptainer. `scripts/test_e2e.sh physics`
//! runs this module (Apptainer only in `container` mode); `core` skips it. Tests
//! that need only PostgreSQL live in other modules so core keeps them.
use super::*;

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege, apptainer, and a working unprivileged Apptainer build setup"]
async fn full_stack_cli_rust_apptainer_process_evaluator_e2e() -> anyhow::Result<()> {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let example_dir = manifest_dir.join("process_api/examples/rust_evaluator");
    let image_path = example_dir.join("runtime.sif");
    let _ = std::fs::remove_file(&image_path);
    let _image_cleanup = RemoveFileOnDrop(image_path.clone());

    let build_output = std::process::Command::new("apptainer")
        .arg("build")
        .arg("--force")
        .arg(&image_path)
        .arg("apptainer.def")
        .current_dir(&example_dir)
        .output()?;
    anyhow::ensure!(
        build_output.status.success(),
        "apptainer build failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_output.stdout),
        String::from_utf8_lossy(&build_output.stderr)
    );

    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["w-1", "w-2"]).await?;

    let config = temp_config(&format!(
        r#"
name = "rust-apptainer-process-evaluator-e2e"

[evaluator]
kind = "process_evaluator"
command = ["apptainer", "exec", "{}", "rust-evaluator-worker"]
domain = {{ discrete = {{ axis_label = "d0", branches = [
  {{ index = 0, domain = {{ rectangular = {{ discrete_cardinalities = [], continuous_dims = 3 }} }} }},
  {{ index = 1, domain = {{ discrete = {{ axis_label = "d1", branches = [
    {{ index = 0, domain = {{ rectangular = {{ discrete_cardinalities = [], continuous_dims = 1 }} }} }},
    {{ index = 1, domain = {{ rectangular = {{ discrete_cardinalities = [5], continuous_dims = 5 }} }} }},
  ] }} }} }},
] }} }}
args = {{ masses = [0.25, 0.50, 0.75], widths = [0.04, 0.06, 0.05], channel_weights = [1.0, 0.7, 1.3] }}

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"

[task_queue.accumulator]
kind = "vector"
components = ["value"]
training_projection = {{ kind = "component", name = "value" }}

[[task_queue]]
name = "sample-a"
kind = "sample"
stop_condition = {{ max_samples = 64 }}
sampler = {{ config = {{ kind = "naive_monte_carlo" }} }}
"#,
        "../process_api/examples/rust_evaluator/runtime.sif"
    ));

    harness.add_run(&config);
    let run_id = harness
        .run_id("rust-apptainer-process-evaluator-e2e")
        .await?;

    harness.assign_node(
        "w-1",
        "sampler_aggregator",
        "rust-apptainer-process-evaluator-e2e",
    );
    harness.assign_node("w-2", "evaluator", "rust-apptainer-process-evaluator-e2e");

    harness
        .wait_for(
            "rust apptainer process evaluator task completes",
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

    let completed_samples: i64 =
        sqlx::query_scalar("SELECT nr_completed_samples FROM runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&harness.pool)
            .await?;
    assert!(completed_samples >= 64);

    harness.cleanup().await?;
    Ok(())
}

#[cfg(feature = "gammaloop")]
#[tokio::test]
#[ignore = "requires postgres and GAMMABOARD_TEST_REFERENCE_STATE from the acceptance fixture"]
async fn full_stack_gammaloop_reference_training_and_inference() -> anyhow::Result<()> {
    let state_folder = std::env::var_os("GAMMABOARD_TEST_REFERENCE_STATE").ok_or_else(|| {
        anyhow::anyhow!(
            "physics profile requires GAMMABOARD_TEST_REFERENCE_STATE from the acceptance fixture"
        )
    })?;
    let state_folder =
        toml::Value::String(state_folder.into_string().map_err(|_| {
            anyhow::anyhow!("GAMMABOARD_TEST_REFERENCE_STATE must be a UTF-8 path")
        })?)
        .to_string();
    let mut harness = FullStackHarness::new().await?;
    let config = temp_config(&format!(
        r#"
name = "gammaloop-reference-e2e"
[evaluator]
kind = "gammaloop"
state_folder = {state_folder}
integrand_name = "default"
reference_gaussian = {{ width = 1.5, center = [0.2, -0.3, 0.1] }}
# Metadata discovery refuses preprocessing commands; sampling switches are data-only overrides.
[evaluator.runtime_overrides.sampling]
graphs = "monte_carlo"
sampling_channels = "monte_carlo"
[[task_queue]]
name = "train"
kind = "sample"
publish_result = false
stop_condition = {{ max_samples = 512 }}
accumulator = {{ config = "gammaloop" }}
sampler = {{ config = {{ kind = "havana_training", seed = 21, bins = 16, samples_for_update = 128 }} }}
[[task_queue]]
name = "infer"
kind = "sample"
stop_condition = {{ max_samples = 2048 }}
accumulator = {{ config = "gammaloop" }}
sampler = {{ config = {{ kind = "havana_inference" }} }}
[sampler_aggregator_runner_params.queue]
max_batch_size = 64
fixed_batch_size = 64

"#
    ));
    harness.add_run(&config);
    let run_id = harness.run_id("gammaloop-reference-e2e").await?;
    harness
        .start_nodes(&["reference-s", "reference-e1", "reference-e2"])
        .await?;
    harness.assign_node(
        "reference-s",
        "sampler_aggregator",
        "gammaloop-reference-e2e",
    );
    harness.assign_node("reference-e1", "evaluator", "gammaloop-reference-e2e");
    harness.assign_node("reference-e2", "evaluator", "gammaloop-reference-e2e");
    harness
        .wait_for(
            "reference training and inference complete",
            Duration::from_secs(120),
            || async {
                let rows: Vec<(String, Option<String>)> =
                    sqlx::query_as("SELECT state, failure_reason FROM run_tasks WHERE run_id=$1")
                        .bind(run_id)
                        .fetch_all(&harness.pool)
                        .await?;
                for (state, reason) in &rows {
                    anyhow::ensure!(state != "failed", "reference task failed: {reason:?}");
                }
                Ok(rows.len() == 2 && rows.iter().all(|(state, _)| state == "completed"))
            },
        )
        .await?;
    let state: gammaboard::evaluation::GammaLoopAccumulatorState = serde_json::from_value(
        harness
            .run_current_accumulator(run_id)
            .await?
            .expect("reference accumulator"),
    )?;
    assert_eq!(state.diagnostics.count_total, 2048);
    assert_eq!(state.diagnostics.count_nan_or_unstable, 0);
    for (label, mean, stderr) in [
        ("normalization", state.real_mean(), state.real_stderr()),
        ("moment", state.imag_mean(), state.imag_stderr()),
    ] {
        let stderr = stderr.expect("sufficient inference samples");
        eprintln!("reference inference {label}: {mean:.6} +/- {stderr:.6}");
        assert!(stderr.is_finite() && stderr < 0.15);
        assert!(
            (mean - 1.0).abs() < 6.0 * stderr,
            "{label}: {mean} +/- {stderr}"
        );
    }
    harness.cleanup().await
}

#[cfg(feature = "gammaloop")]
#[tokio::test]
#[ignore = "requires postgres and GAMMABOARD_TEST_REFERENCE_STATE from the acceptance fixture"]
async fn evaluator_restarts_its_process_for_another_gammaloop_state() -> anyhow::Result<()> {
    let source = std::env::var_os("GAMMABOARD_TEST_REFERENCE_STATE").ok_or_else(|| {
        anyhow::anyhow!("requires GAMMABOARD_TEST_REFERENCE_STATE from the acceptance fixture")
    })?;
    // Two copies of one state are two states to the process: loading the
    // second needs a fresh evaluator process.
    let copies = tempfile::tempdir()?;
    let mut harness = FullStackHarness::new().await?;
    for name in ["a", "b"] {
        let copy = copies.path().join(name);
        let status = std::process::Command::new("cp")
            .arg("-a")
            .arg(&source)
            .arg(&copy)
            .status()?;
        anyhow::ensure!(status.success(), "copying the reference state failed");
        let state_folder = toml::Value::String(
            copy.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("state copy path must be UTF-8"))?,
        );
        harness.add_run(&temp_config(&format!(
            r#"
name = "state-restart-{name}"
[evaluator]
kind = "gammaloop"
state_folder = {state_folder}
integrand_name = "default"
[evaluator.runtime_overrides.sampling]
graphs = "monte_carlo"
sampling_channels = "monte_carlo"
[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = {{ max_samples = 256 }}
accumulator = {{ config = "gammaloop" }}
sampler = {{ config = {{ kind = "naive_monte_carlo" }} }}
[sampler_aggregator_runner_params.queue]
max_batch_size = 64
fixed_batch_size = 64
"#
        )));
    }
    harness.start_nodes(&["restart-s", "restart-e"]).await?;
    let evaluator_pid = || {
        harness
            .children
            .iter()
            .find(|managed| managed.label == "restart-e")
            .and_then(|managed| managed.child.id())
    };
    let node_uuid = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT uuid FROM nodes WHERE name = 'restart-e'")
            .fetch_one(&pool)
            .await
    };
    let pid = evaluator_pid().expect("evaluator process is running");
    let uuid = node_uuid(harness.pool.clone()).await?;
    for name in ["a", "b"] {
        let run = format!("state-restart-{name}");
        let run_id = harness.run_id(&run).await?;
        harness.assign_node("restart-s", "sampler_aggregator", &run);
        harness.assign_node("restart-e", "evaluator", &run);
        harness
            .wait_for(
                format!("{run} completes"),
                Duration::from_secs(180),
                || async {
                    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                        "SELECT state, failure_reason FROM run_tasks WHERE run_id = $1",
                    )
                    .bind(run_id)
                    .fetch_all(&harness.pool)
                    .await?;
                    for (state, reason) in &rows {
                        anyhow::ensure!(state != "failed", "{run} task failed: {reason:?}");
                    }
                    Ok(!rows.is_empty() && rows.iter().all(|(state, _)| state == "completed"))
                },
            )
            .await?;
    }
    // The restart replaced the program in place, under the same node identity.
    assert_eq!(evaluator_pid(), Some(pid));
    assert_eq!(node_uuid(harness.pool.clone()).await?, uuid);
    let restarts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM runtime_logs
         WHERE node_name = 'restart-e' AND message = 'restarting node process'",
    )
    .fetch_one(&harness.pool)
    .await?;
    assert_eq!(restarts, 1);
    harness.cleanup().await
}

/// Slices through loop momenta in GeV, with the setting that fails flagged points.
#[cfg(feature = "gammaloop")]
#[tokio::test]
#[ignore = "requires postgres and GAMMABOARD_TEST_REFERENCE_STATE from the acceptance fixture"]
async fn full_stack_gammaloop_momentum_slices() -> anyhow::Result<()> {
    use super::raster_slices::{exported_rasters, raster_point, raster_value, wait_for_run_tasks};
    let state_folder = std::env::var("GAMMABOARD_TEST_REFERENCE_STATE")?;
    let state_folder = toml::Value::String(state_folder).to_string();
    let config = |name: &str, stability: &str| {
        temp_config(&format!(
            r#"
name = "{name}"
[evaluator]
kind = "gammaloop"
state_folder = {state_folder}
integrand_name = "default"
momentum_space = true
reject_flagged_rows = true
[evaluator.runtime_overrides.quantities.graph_id]
type = "graph_id"
[evaluator.runtime_overrides.observables.graphs]
quantity = "graph_id"
kind = "discrete"
domain = {{ type = "graph_ids" }}
labels = {{ type = "graph_name" }}
{stability}
[evaluator.observable_components]
M0 = {{ observable = "graphs", bins = [["sampling_cut_bubble", 3.0]] }}
M1 = {{ observable = "graphs", bins = [["sampling_cut_bubble", -2.0]] }}
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 8
max_batch_retries = 1
[[task_queue]]
name = "ray"
kind = "plot_line"
display = "components"
accumulator = {{ components = ["real", "M0", "M1"] }}
[task_queue.geometry]
offset = [0.0, 0.5, -0.25]
direction = [1.0, 0.0, 0.0]
linspace = {{ start = -40.0, stop = 40.0, count = 33 }}
[[task_queue]]
name = "plane"
kind = "image"
accumulator = {{ components = ["real", "M0", "M1"] }}
[task_queue.geometry]
offset = [0.0, 0.0, 0.75]
u_vector = [1.0, 0.0, 0.0]
v_vector = [0.0, 1.0, 0.0]
u_linspace = {{ start = -30.0, stop = 30.0, count = 9 }}
v_linspace = {{ start = -12.0, stop = 12.0, count = 5 }}
"#
        ))
    };
    let mut harness = FullStackHarness::new().await?;
    harness.start_nodes(&["slice-s", "slice-e"]).await?;
    for (name, stability) in [
        ("momentum-slices", ""),
        (
            "momentum-slices-flagged",
            r#"
[evaluator.runtime_overrides.stability]
rotation_axis = [{ type = "euler_angles", alpha = 0.1, beta = 0.2, gamma = 0.3 }]
levels = [{ precision = "Double", required_precision_for_re = 1e-18, required_precision_for_im = 1e-18, escalate_for_large_weight_threshold = -1.0 }]
"#,
        ),
    ] {
        harness.add_run(&config(name, stability));
        let run = harness.run_id(name).await?;
        harness.assign_node("slice-s", "sampler_aggregator", name);
        harness.assign_node("slice-e", "evaluator", name);
        if stability.is_empty() {
            wait_for_run_tasks(&harness, run).await?;
            for (raster, total) in exported_rasters(&harness, name)?.iter().zip([33, 45]) {
                assert_eq!(
                    (&raster["complete"], &raster["total"]),
                    (&json!(true), &json!(total))
                );
                let mut outside = 0;
                for i in 0..total {
                    outside += usize::from(raster_point(raster, i)[0].abs() > 1.0);
                    let [real, m0, m1] =
                        ["real", "M0", "M1"].map(|name| raster_value(raster, name, i));
                    assert!((m0 - 3.0 * real).abs() <= 1e-11 * m0.abs());
                    assert!((m1 + 2.0 * real).abs() <= 1e-11 * m1.abs());
                }
                assert!(outside > total / 2 && raster_value(raster, "real", total / 2) != 0.0);
            }
        } else {
            wait_for_task_failed_and_run_unassigned(&harness, run, Duration::from_secs(120))
                .await?;
            // The point's error reaches the export; nothing stands in for its value.
            let raster = &exported_rasters(&harness, name)?[0];
            assert_eq!(
                (&raster["state"], &raster["complete"]),
                (&json!("failed"), &json!(false))
            );
            let reason = raster["failure_reason"].as_str().unwrap_or_default();
            assert!(
                reason.contains("GammaLoop flagged its result as")
                    && reason.contains("point_sha256="),
                "{reason}"
            );
            let values = raster["values"]["real"].as_array().unwrap();
            let known = values.iter().filter(|value| !value.is_null()).count();
            assert_eq!(
                (json!(known), values.len()),
                (raster["evaluated"].clone(), 33)
            );
            assert!(known < 33);
        }
    }
    harness.cleanup().await
}
