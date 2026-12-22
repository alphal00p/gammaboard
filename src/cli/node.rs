mod binary64_preflight;

use super::shared::with_cli_store;
use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use gammaboard::{
    config::RuntimeConfig,
    core::NodeCapabilities,
    runners::{NODE_UUID_ENV, NodeExit, NodeRunner, NodeRunnerConfig},
};
use std::time::Duration;
#[derive(Debug, Args)]
pub struct NodeRunArgs {
    #[arg(long)]
    name: String,
    #[arg(long, default_value_t = 3)]
    max_start_failures: u32,
    #[arg(long = "capability", value_parser = parse_capability, value_name = "KEY=VALUE")]
    capabilities: Vec<(String, u64)>,
}

fn parse_capability(raw: &str) -> Result<(String, u64), String> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| "capability must use KEY=VALUE".to_string())?;
    let key = key.trim();
    if key.is_empty() {
        return Err("capability key must not be empty".to_string());
    }
    if !key
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(
            "capability key may only contain ASCII letters, numbers, '_' and '-'".to_string(),
        );
    }
    let value = value
        .trim()
        .parse::<u64>()
        .map_err(|err| format!("capability value must be an unsigned integer: {err}"))?;
    Ok((key.to_string(), value))
}

fn capabilities_from_pairs(pairs: Vec<(String, u64)>) -> Result<NodeCapabilities> {
    let mut capabilities = NodeCapabilities::new();
    for (key, value) in pairs {
        if capabilities.insert(key.clone(), value).is_some() {
            bail!("duplicate capability key: {key}");
        }
    }
    Ok(capabilities)
}

pub async fn run_node(args: NodeRunArgs, config: &RuntimeConfig, quiet: bool) -> Result<()> {
    let node_name = args.name.clone();
    let capabilities = capabilities_from_pairs(args.capabilities)?;
    // Reject faulty arithmetic before registration, regardless of the future role.
    binary64_preflight::preflight()
        .with_context(|| format!("node '{node_name}' refuses to start"))?;
    println!(
        "starting node runner: name={} max_start_failures={} capabilities={:?}",
        node_name, args.max_start_failures, capabilities
    );
    let span = tracing::span!(
        tracing::Level::TRACE,
        "node-run",
        source = "worker",
        node_name = %node_name
    );
    // One connection holds the controller guard; another serves heartbeats and queries.
    with_cli_store(config, 2, quiet, span, |store| async move {
        let mut node_runner = NodeRunner::new(
            store,
            config.database.url.clone(),
            node_name,
            NodeRunnerConfig {
                max_consecutive_start_failures: args.max_start_failures,
                capabilities,
                ..NodeRunnerConfig::default()
            },
        );
        if let Some(node_uuid) = std::env::var_os(NODE_UUID_ENV) {
            let node_uuid = node_uuid
                .into_string()
                .ok()
                .filter(|value| uuid::Uuid::parse_str(value).is_ok())
                .ok_or_else(|| anyhow!("{NODE_UUID_ENV} must be a UUID"))?;
            node_runner = node_runner.with_node_uuid(node_uuid);
        }
        match node_runner.run().await? {
            NodeExit::Stopped => Ok(()),
            NodeExit::Restart { node_uuid } => {
                gammaboard::tracing::flush_runtime_logs(Duration::from_secs(2)).await;
                Err(exec_same_process(&node_uuid))
            }
        }
    })
    .await
}

/// Replace this process with a fresh run of the same executable and arguments,
/// keeping `node_uuid`. The PID stays, so supervisors and batch jobs see no exit.
/// Returns only if the replacement fails.
#[cfg(unix)]
fn exec_same_process(node_uuid: &str) -> anyhow::Error {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let program = match gammaboard::runtime_context::self_executable() {
        Ok(program) => program,
        Err(err) => return anyhow!("failed to locate the node executable for a restart: {err}"),
    };
    let mut args = std::env::args_os();
    let mut command = std::process::Command::new(program);
    if let Some(arg0) = args.next() {
        command.arg0(arg0);
    }
    let err = command.args(args).env(NODE_UUID_ENV, node_uuid).exec();
    anyhow!("failed to restart the node process: {err}")
}

#[cfg(not(unix))]
fn exec_same_process(_node_uuid: &str) -> anyhow::Error {
    anyhow!("restarting a node process needs a Unix platform; start the node again")
}
