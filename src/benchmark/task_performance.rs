//! Private-fixture replay for dashboard load measurements. Uses production
//! publication, with the fixture's recorded timestamps instead of wall-clock now.
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub async fn replay(database_url: &str) -> Result<Value> {
    let pool = crate::stores::get_pg_pool(database_url, 4).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    ensure!(
        name.starts_with("dashboard_bench_"),
        "fixture replay requires a dashboard_bench_* database"
    );
    type ReplayRow = (i64, i32, String, Value, Option<i64>, DateTime<Utc>);
    let mut count = 0;
    let started = std::time::Instant::now();
    let mut sequences = std::collections::BTreeMap::new();
    for role in ["evaluator", "sampler_aggregator"] {
        let rows:Vec<ReplayRow>=sqlx::query_as(&format!("SELECT p.id,p.run_id,p.worker_id,p.metrics,p.rss_bytes,p.created_at FROM {role}_performance_history p JOIN run_tasks t ON t.id::text=p.metrics->>'task_id' AND t.run_id=p.run_id ORDER BY p.created_at,p.id")).fetch_all(&pool).await?;
        for (id, run, worker, mut metrics, rss, at) in rows {
            let task = metrics["task_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("fixture task ID missing"))?
                .to_owned();
            let (sequence, epoch_start) = sequences
                .entry((role, worker.clone(), task.clone()))
                .or_insert((0u64, at));
            *sequence += 1;
            metrics["task_generation"] = json!(0);
            metrics["report_sequence"] = json!(*sequence);
            metrics["epoch"] = json!(format!("fixture:{role}:{worker}:{task}"));
            metrics["node_uuid"] = json!(worker);
            metrics["epoch_started_at"] = json!(*epoch_start);
            metrics["progress_baseline"] = json!(0);
            sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 day',$2,$3) ON CONFLICT(name) DO UPDATE SET uuid=EXCLUDED.uuid,lease_expires_at=EXCLUDED.lease_expires_at,active_run_id=EXCLUDED.active_run_id,active_role=EXCLUDED.active_role")
                .bind(&worker).bind(run).bind(role).execute(&pool).await?;
            let snapshot = crate::core::WorkerPerformanceSnapshot {
                run_id: run,
                node_name: worker,
                metrics,
                rss_bytes: rss,
            };
            crate::stores::performance::record_at(&pool, role, &snapshot, Some(at)).await?;
            sqlx::query(&format!(
                "DELETE FROM {role}_performance_history WHERE id=$1"
            ))
            .bind(id)
            .execute(&pool)
            .await?;
            count += 1;
        }
    }
    pool.close().await;
    Ok(json!({"reports":count,"seconds":started.elapsed().as_secs_f64()}))
}
