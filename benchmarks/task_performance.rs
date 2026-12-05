#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let database = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: task_performance DATABASE_URL"))?;
    println!(
        "{}",
        gammaboard::benchmark::task_performance::replay(&database).await?
    );
    Ok(())
}
