//! Isolated campaign-controller timing. The caller owns the private fixture.
use gammaboard::{
    PgStore, core::RunTaskStore, runners::integration_campaign::IntegrationCampaignRunner,
};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(
        args.len() == 4,
        "usage: campaign_tick DATABASE_URL RUN_ID TASK_ID"
    );
    let pool = gammaboard::stores::get_pg_pool(&args[1], 4).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    anyhow::ensure!(
        name.starts_with("dashboard_bench_"),
        "use a disposable dashboard_bench_* database"
    );
    let store = PgStore::new(pool);
    let task = store
        .load_run_task(args[3].parse()?)
        .await?
        .ok_or_else(|| anyhow::anyhow!("task not found"))?;
    let mut runner = IntegrationCampaignRunner::new(store.clone(), args[2].parse()?, task);
    let start = std::time::Instant::now();
    runner.tick().await?;
    let elapsed = start.elapsed().as_secs_f64();
    let task = store.load_run_task(args[3].parse()?).await?.unwrap();
    let output = serde_json::to_value(task.controller_output)?;
    println!(
        "{}",
        serde_json::json!({"seconds":elapsed,"results":output["combined_measurement"]})
    );
    Ok(())
}
