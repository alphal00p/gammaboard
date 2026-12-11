//! Native Symbolica evaluator, Havana training and the PDF image of the trained
//! grid. Needs only PostgreSQL and the default build, so `core` runs it.
use super::*;

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_cli_symbolica_havana_pdf_two_bumps_e2e() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;

    let config = temp_config(
        r#"name = "symbolica-havana-pdf-1d2d-e2e"

[evaluator]
kind = "symbolica"
args = ["x", "y", "z"]

[evaluator.source]
kind = "expression"
expr = "1/((x-1/4)^2+(y-1/4)^2+1/40) + 1/((x-3/4)^2+(y-3/4)^2+1/40) + z"

[evaluator_runner_params]
performance_snapshot_interval_ms = 2000

[sampler_aggregator_runner_params]
performance_snapshot_interval_ms = 2000
min_tick_time_ms = 50
frontend_sync_interval_ms = 2000
db_pool_size = 2

[sampler_aggregator_runner_params.queue]
target_batch_eval_ms = 500.0
max_batch_size = 100000
max_batches_per_tick = 100
max_insert_bundle_size = 5
max_concurrent_insert_tasks = 8
completed_batch_fetch_limit = 100
max_batch_retries = 3

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"
accumulator = "scalar"

[[task_queue]]
name = "havana-train"
kind = "sample"

[task_queue.stop_condition]
max_samples = 200000

[task_queue.sampler.config]
kind = "havana_training"
seed = 0
bins = 64
samples_for_update = 16384
initial_training_rate = 0.1
final_training_rate = 0.001

[[task_queue]]
name = "pdf-2d"
kind = "pdf_adaptation_image"
batch_transforms = []

[task_queue.geometry]
offset = [0.0, 0.0, 0.0]
u_vector = [1.0, 0.0, 0.0]
v_vector = [0.0, 1.0, 0.0]
discrete = []

[task_queue.geometry.u_linspace]
start = 0.0
stop = 1.0
count = 128

[task_queue.geometry.v_linspace]
start = 0.0
stop = 1.0
count = 128
"#,
    );

    // The sampler deletes consumed batches, inputs included, about once a second,
    // so polling `batch_inputs` can miss a batch that is produced, evaluated and
    // consumed between two polls. Keep a copy of every input as it is inserted.
    sqlx::raw_sql(
        "CREATE TABLE e2e_seen_batch_inputs (batch_id bigint, task_id bigint, latent_batch bytea);
         CREATE FUNCTION e2e_keep_batch_input() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO e2e_seen_batch_inputs
             SELECT NEW.batch_id, b.task_id, NEW.latent_batch FROM batches b WHERE b.id = NEW.batch_id;
             RETURN NEW;
         END $$;
         CREATE TRIGGER e2e_keep_batch_input AFTER INSERT ON batch_inputs
         FOR EACH ROW EXECUTE FUNCTION e2e_keep_batch_input();",
    )
    .execute(&harness.pool)
    .await?;
    harness.add_run(&config);
    let run_id = harness.run_id("symbolica-havana-pdf-1d2d-e2e").await?;

    harness.start_nodes(&["w-1", "w-2"]).await?;
    harness.assign_node("w-1", "sampler_aggregator", "symbolica-havana-pdf-1d2d-e2e");
    harness.assign_node("w-2", "evaluator", "symbolica-havana-pdf-1d2d-e2e");

    let pdf_task_id: i64 = sqlx::query_scalar(
        "SELECT id FROM run_tasks WHERE run_id = $1 AND name = 'pdf-2d' LIMIT 1",
    )
    .bind(run_id)
    .fetch_one(&harness.pool)
    .await?;

    let expected_width = 128usize;
    let expected_height = 128usize;
    let expected_points = expected_width * expected_height;
    let mut seen_batch_ids = HashSet::<i64>::new();
    let mut seen_grid_points = HashSet::<(usize, usize)>::new();
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut min_z = f64::INFINITY;
    let mut max_z = f64::NEG_INFINITY;
    let mut observed_points = 0usize;
    let sampling_deadline = Instant::now() + Duration::from_secs(180);
    while seen_grid_points.len() < expected_points {
        // Concurrent insert bundles can commit out of id order: ask for every
        // batch not seen yet, not just those above the highest id seen.
        let seen: Vec<i64> = seen_batch_ids.iter().copied().collect();
        let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            r#"
            SELECT batch_id, latent_batch
            FROM e2e_seen_batch_inputs
            WHERE task_id = $1 AND NOT (batch_id = ANY($2))
            ORDER BY batch_id ASC
            "#,
        )
        .bind(pdf_task_id)
        .bind(&seen)
        .fetch_all(&harness.pool)
        .await?;

        for (batch_id, payload) in rows {
            if !seen_batch_ids.insert(batch_id) {
                continue;
            }
            let latent = gammaboard::core::EvaluationBatch::from_bytes(&payload)?.samples;
            let batch = latent.payload.as_batch()?;
            for point in batch.points() {
                assert_eq!(
                    point.continuous.len(),
                    3,
                    "expected 3 continuous dimensions for symbolica args x,y,z"
                );
                let x = point.continuous[0];
                let y = point.continuous[1];
                let z = point.continuous[2];
                assert!(x.is_finite() && y.is_finite() && z.is_finite());
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                min_z = min_z.min(z);
                max_z = max_z.max(z);
                observed_points += 1;

                let u = (x * (expected_width - 1) as f64).round();
                let v = (y * (expected_height - 1) as f64).round();
                assert!(
                    (u - x * (expected_width - 1) as f64).abs() <= 1e-9,
                    "x={x} is off the 128-point linspace grid"
                );
                assert!(
                    (v - y * (expected_height - 1) as f64).abs() <= 1e-9,
                    "y={y} is off the 128-point linspace grid"
                );
                let u = u as usize;
                let v = v as usize;
                assert!(u < expected_width && v < expected_height);
                seen_grid_points.insert((u, v));
            }
        }

        if Instant::now() >= sampling_deadline {
            anyhow::bail!(
                "timed out while validating evaluator input points: observed_unique={} expected={} observed_points={} observed_batches={}",
                seen_grid_points.len(),
                expected_points,
                observed_points,
                seen_batch_ids.len()
            );
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        seen_grid_points.len(),
        expected_points,
        "did not observe every raster point"
    );
    assert!(observed_points > 0, "expected at least one evaluated point");
    assert!(
        min_x >= -1e-12 && max_x <= 1.0 + 1e-12,
        "x outside [0,1]: min={min_x}, max={max_x}"
    );
    assert!(
        min_y >= -1e-12 && max_y <= 1.0 + 1e-12,
        "y outside [0,1]: min={min_y}, max={max_y}"
    );
    assert!(
        min_z >= -1e-12 && max_z <= 1e-12,
        "z should be fixed at 0: min={min_z}, max={max_z}"
    );

    harness
        .wait_for("all tasks complete", Duration::from_secs(180), || {
            let pool = harness.pool.clone();
            async move {
                let completed: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run_tasks WHERE run_id = $1 AND state = 'completed'",
                )
                .bind(run_id)
                .fetch_one(&pool)
                .await?;
                Ok(completed == 3)
            }
        })
        .await?;
    wait_for_bounded_queue(&harness, run_id, Duration::from_secs(10)).await?;

    let persisted = harness
        .latest_task_persisted_observable(run_id, "pdf-2d")
        .await?;
    let output: PdfAdaptationImagePersistedOutput = serde_json::from_value(persisted)?;

    assert!(
        output
            .reference
            .as_ref()
            .is_some_and(|reference| reference.value.is_finite() && reference.value > 0.0),
        "expected positive global integrand norm in persisted output"
    );

    let width = expected_width;
    let height = expected_height;
    assert_eq!(output.integrand_values.len(), width * height);

    let value_at = |u: usize, v: usize| -> f64 {
        output.integrand_values[v * width + u]
            .map(f64::abs)
            .filter(|value| value.is_finite())
            .unwrap_or(f64::NEG_INFINITY)
    };

    let mut local_maxima = Vec::<(usize, usize, f64)>::new();
    for v in 0..height {
        for u in 0..width {
            let center = value_at(u, v);
            if !center.is_finite() {
                continue;
            }
            let mut is_local_max = true;
            for dv in -1_i32..=1 {
                for du in -1_i32..=1 {
                    if du == 0 && dv == 0 {
                        continue;
                    }
                    let nu = u as i32 + du;
                    let nv = v as i32 + dv;
                    if nu < 0 || nv < 0 || nu >= width as i32 || nv >= height as i32 {
                        continue;
                    }
                    if value_at(nu as usize, nv as usize) > center {
                        is_local_max = false;
                        break;
                    }
                }
                if !is_local_max {
                    break;
                }
            }
            if is_local_max {
                local_maxima.push((u, v, center));
            }
        }
    }

    local_maxima.sort_by(|a, b| b.2.partial_cmp(&a.2).expect("finite maxima values"));
    assert!(
        local_maxima.len() >= 2,
        "expected at least two local maxima, got {}",
        local_maxima.len()
    );

    let first = local_maxima[0];
    let second = local_maxima
        .iter()
        .copied()
        .find(|(u, v, _)| {
            let du = (*u as isize - first.0 as isize).unsigned_abs();
            let dv = (*v as isize - first.1 as isize).unsigned_abs();
            du + dv >= 16
        })
        .ok_or_else(|| anyhow::anyhow!("failed to find a second distinct peak"))?;

    let to_param = |index: usize| -> f64 { index as f64 / (width - 1) as f64 };
    let (t1, s1) = (to_param(first.0), to_param(first.1));
    let (t2, s2) = (to_param(second.0), to_param(second.1));

    let near = |a: f64, b: f64| (a - b).abs() <= 0.08;
    let first_match = near(t1, 0.25) && near(s1, 0.25);
    let second_match = near(t2, 0.75) && near(s2, 0.75);
    let swapped_match = near(t1, 0.75) && near(s1, 0.75) && near(t2, 0.25) && near(s2, 0.25);

    assert!(
        (first_match && second_match) || swapped_match,
        "peak positions mismatch: first=({t1:.4},{s1:.4}) second=({t2:.4},{s2:.4})"
    );

    harness.cleanup().await?;
    Ok(())
}
