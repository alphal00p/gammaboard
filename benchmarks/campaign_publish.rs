//! Writes campaign fixture data through GammaBoard's own store paths, so the
//! private database holds what a live deployment would. Reads JSON lines on
//! stdin, one record each:
//!
//! - `{"kind":"result","run","task","state","uptime_ms"}`: a sampler publication;
//! - `{"kind":"stage","run","task","state","evaluator"}`: a finished stage;
//! - `{"kind":"report","role","run","worker","metrics","rss","at"}`: a worker
//!   performance report at its recorded time.
//!
//! The caller owns the database, the run/task rows and the leases reports need.
use anyhow::Context;
use gammaboard::core::{AggregationPublication, AggregationStore, RunStageSnapshot};
use serde_json::{Value, json};
use std::io::BufRead;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let database = std::env::args()
        .nth(1)
        .context("usage: campaign_publish DATABASE_URL < records.jsonl")?;
    let pool = gammaboard::stores::get_pg_pool(&database, 4).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    anyhow::ensure!(
        name.starts_with("dashboard_bench_"),
        "use a disposable dashboard_bench_* database"
    );
    let store = gammaboard::PgStore::new(pool.clone());
    let started = std::time::Instant::now();
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let r: Value = serde_json::from_str(&line)?;
        let kind = r["kind"].as_str().context("record kind")?;
        let run = r["run"].as_i64().context("record run")? as i32;
        match kind {
            "result" => {
                let publication = AggregationPublication {
                    current: r["state"].clone(),
                    output: None,
                    publish_current: true,
                };
                let task = r["task"].as_i64().context("result task")?;
                let uptime = r["uptime_ms"].as_f64().unwrap_or(0.);
                store
                    .publish_aggregation(run, task, publication, 0, uptime)
                    .await?;
            }
            "stage" => {
                let snapshot = RunStageSnapshot {
                    id: None,
                    run_id: run,
                    task_id: r["task"].as_i64(),
                    name: "infer".into(),
                    sequence_nr: Some(0),
                    queue_empty: true,
                    sampler_snapshot: None,
                    observable_state: Some(gammaboard::AccumulatorState::from_json(&r["state"])?),
                    evaluator: Some(serde_json::from_value(r["evaluator"].clone())?),
                    batch_transforms: Vec::new(),
                };
                store.save_run_stage_snapshot(&snapshot).await?;
            }
            "report" => {
                let report = gammaboard::core::WorkerPerformanceSnapshot {
                    run_id: run,
                    node_name: r["worker"].as_str().context("report worker")?.to_owned(),
                    metrics: r["metrics"].clone(),
                    rss_bytes: r["rss"].as_i64(),
                };
                let at = r["at"].as_str().context("report time")?.parse()?;
                let role = r["role"].as_str().context("report role")?;
                gammaboard::benchmark::record_performance(&pool, role, &report, at).await?;
            }
            other => anyhow::bail!("unknown record kind {other}"),
        }
        *counts.entry(kind.to_owned()).or_default() += 1;
    }
    pool.close().await;
    println!(
        "{}",
        json!({"records": counts, "seconds": started.elapsed().as_secs_f64()})
    );
    Ok(())
}
