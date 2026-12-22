//! `plot_line` and `image` slices from run creation to `gb run task raster`.
use super::*;

/// The exported raster of every task of `run`, in task order.
pub(super) fn exported_rasters(
    harness: &FullStackHarness,
    run: &str,
) -> anyhow::Result<Vec<JsonValue>> {
    let output = harness
        .cli()
        .args(["--json", "run", "task", "list", run])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tasks: JsonValue = serde_json::from_slice(&output.stdout)?;
    let tasks = tasks
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("unexpected task list {tasks}"))?;
    let directory = tempfile::tempdir()?;
    tasks
        .iter()
        .enumerate()
        .map(|(i, task)| {
            let id = match &task["id"] {
                JsonValue::String(id) => id.clone(),
                id => id.to_string(),
            };
            let path = directory.path().join(format!("{i}.json"));
            harness
                .cli()
                .args(["run", "task", "raster", run, &id, "--output"])
                .arg(&path)
                .assert()
                .success();
            Ok(serde_json::from_slice(&std::fs::read(path)?)?)
        })
        .collect()
}

/// The value of `component` at point `i`, which must exist.
pub(super) fn raster_value(raster: &JsonValue, component: &str, i: usize) -> f64 {
    raster["values"][component][i]
        .as_f64()
        .unwrap_or_else(|| panic!("{component} at {i} in {raster}"))
}

pub(super) fn raster_point(raster: &JsonValue, i: usize) -> Vec<f64> {
    serde_json::from_value(raster["coordinates"][i].clone()).expect("coordinates")
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn unbounded_component_slices_export_on_their_grid() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let name = "component-slices";
    // Opposite large terms cancel to a small remainder, as bare and counterterm do.
    harness.add_run(&temp_config(&format!(
        r#"
name = "{name}"
[evaluator]
kind = "symbolica"
args = ["x", "y", "z"]
source = {{ kind = "expressions", components = ["bare", "ct", "net"], exprs = ["x*1048576 + y", "-x*1048576", "y"] }}
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 5
[[task_queue]]
name = "ray"
kind = "plot_line"
display = "components"
accumulator = {{ components = ["net", "bare", "ct"] }}
[task_queue.geometry]
offset = [100.0, 0.5, 0.0]
direction = [1.0, 0.25, 0.0]
linspace = {{ start = -500.0, stop = 500.0, count = 41 }}
[[task_queue]]
name = "plane"
kind = "image"
accumulator = {{ components = ["bare", "net"] }}
[task_queue.geometry]
offset = [0.0, 0.0, 3.0]
u_vector = [1.0, 0.0, 0.0]
v_vector = [0.0, 1.0, 0.0]
u_linspace = {{ start = -300.0, stop = 300.0, count = 7 }}
v_linspace = {{ start = -80.0, stop = 80.0, count = 5 }}
"#
    )));
    let run = harness.run_id(name).await?;
    let pending = exported_rasters(&harness, name)?;
    for raster in &pending {
        anyhow::ensure!(raster["state"] == "pending" && raster["evaluated"] == 0);
        anyhow::ensure!(raster["values"]["net"][0].is_null());
    }
    harness.start_nodes(&["s", "e"]).await?;
    harness.assign_node("s", "sampler_aggregator", name);
    harness.assign_node("e", "evaluator", name);
    wait_for_run_tasks(&harness, run).await?;

    let rasters = exported_rasters(&harness, name)?;
    let [line, image] = &rasters[..] else {
        anyhow::bail!("two tasks: {rasters:?}")
    };
    assert_eq!(line["format"], "gammaboard-raster-v1");
    assert_eq!(
        (&line["kind"], &line["task_name"], &line["complete"]),
        (&json!("plot_line"), &json!("ray"), &json!(true))
    );
    assert_eq!(line["shape"], json!([41]));
    assert_eq!(line["components"], json!(["net", "bare", "ct"]));
    for i in 0..41 {
        let t = -500.0 + 25.0 * i as f64;
        assert_eq!(line["axes"][0]["values"][i].as_f64(), Some(t));
        let point = raster_point(line, i);
        assert_eq!(point, [100.0 + t, 0.5 + 0.25 * t, 0.0]);
        assert_eq!(raster_value(line, "net", i), point[1]);
        assert_eq!(raster_value(line, "ct", i), -point[0] * 1048576.0);
        assert_eq!(
            raster_value(line, "bare", i),
            point[0] * 1048576.0 + point[1]
        );
    }
    assert_eq!(image["shape"], json!([5, 7]));
    assert_eq!(
        (&image["axes"][0]["name"], &image["axes"][1]["name"]),
        (&json!("s"), &json!("t"))
    );
    for i in 0..35 {
        let (s, t) = (
            -80.0 + 40.0 * (i / 7) as f64,
            -300.0 + 100.0 * (i % 7) as f64,
        );
        assert_eq!(raster_point(image, i), [t, s, 3.0]);
        assert_eq!(raster_value(image, "net", i), s);
        assert_eq!(raster_value(image, "bare", i), t * 1048576.0 + s);
    }
    // The compact form prints to stdout and leaves out only the points.
    let output = harness
        .cli()
        .args(["--json", "run", "task", "raster", name])
        .arg(image["task_id"].as_str().unwrap())
        .arg("--omit-coordinates")
        .output()?;
    let compact: JsonValue = serde_json::from_slice(&output.stdout)?;
    let mut expected = image.clone();
    expected.as_object_mut().unwrap().remove("coordinates");
    assert_eq!(compact, expected);
    harness.cleanup().await
}

pub(super) async fn wait_for_run_tasks(harness: &FullStackHarness, run: i32) -> anyhow::Result<()> {
    harness
        .wait_for("slices complete", Duration::from_secs(120), || async {
            let rows: Vec<(String, Option<String>)> =
                sqlx::query_as("SELECT state, failure_reason FROM run_tasks WHERE run_id=$1")
                    .bind(run)
                    .fetch_all(&harness.pool)
                    .await?;
            for (state, reason) in &rows {
                anyhow::ensure!(state != "failed", "slice failed: {reason:?}");
            }
            Ok(rows.iter().all(|(state, _)| state == "completed"))
        })
        .await
}
