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
    for role in ["evaluator", "sampler_aggregator"] {
        let rows:Vec<ReplayRow>=sqlx::query_as(&format!("SELECT p.id,p.run_id,p.worker_id,p.metrics,p.rss_bytes,p.created_at FROM {role}_performance_history p JOIN run_tasks t ON t.id::text=p.metrics->>'task_id' AND t.run_id=p.run_id ORDER BY p.created_at,p.id")).fetch_all(&pool).await?;
        for (id, run, worker, mut metrics, rss, at) in rows {
            // Fixture workers are simulated; sequence zero is the legacy input
            // contract. Native publishers use generation/identity/sequence checks.
            metrics["task_generation"] = json!(0);
            metrics["report_sequence"] = json!(0);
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
