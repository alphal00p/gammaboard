//! Service executable: local bootstrap, offline maintenance, and worker execution.
//! Ordinary management commands are handled by the lightweight client crate.
pub mod auth;
pub mod benchmark;
pub mod db;
pub mod instance;
pub mod service;
use service as local;
pub mod management;
pub mod node;
pub mod shared;
mod shutdown_signal;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gammaboard::runtime_context::{RuntimeContext, RuntimeOverrides};
use std::path::PathBuf;
#[derive(Debug, Parser)]
#[command(
    name = "gammaboard",
    version,
    about = "GammaBoard service and worker executable; use gb for management"
)]
pub struct Cli {
    #[arg(long, global = true)]
    instance: Option<PathBuf>,
    #[arg(long, global = true)]
    allow_local_processes: bool,
    #[arg(long, global = true, default_value = "runtime.toml")]
    runtime_config: PathBuf,
    #[arg(long, global = true)]
    database_url: Option<String>,
    #[arg(long = "resource-root", global = true)]
    resource_roots: Vec<String>,
    #[arg(long, global = true, default_value_t = 0)]
    port_offset: u16,
    #[arg(long, global = true)]
    postgres_trusted_network: bool,
    #[arg(long, short = 'q', global = true)]
    quiet: bool,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}
impl Cli {
    pub fn json_output_requested(&self) -> bool {
        self.json
    }
}
pub fn format_error_json(code: &str, message: impl std::fmt::Display) -> String {
    serde_json::json!({"error":{"code":code,"message":message.to_string()}}).to_string()
}
#[derive(Debug, Subcommand)]
enum Command {
    Start(local::StartArgs),
    Restart(gammaboard_client::cli::StartupOptions),
    Db(db::DbArgs),
    Node {
        #[command(subcommand)]
        command: NodeCommand,
    },
    Auth(auth::AuthArgs),
    Benchmark(benchmark::BenchmarkArgs),
    BuildInfo,
    /// Validate deployment configuration without starting services.
    CheckConfig,
    /// Validate or probe a run on this host.
    CheckRun {
        file: PathBuf,
        #[arg(long)]
        probe: bool,
    },
    /// Inspect stored batches without changing them.
    Batch {
        #[command(subcommand)]
        command: BatchCommand,
    },
}
#[derive(Debug, Subcommand)]
enum NodeCommand {
    Run(node::NodeRunArgs),
}
#[derive(Debug, Subcommand)]
enum BatchCommand {
    /// Evaluate a stored batch again with its task's evaluator, read-only.
    Replay {
        batch_id: i64,
        /// Use this GammaLoop state instead of the evaluator's configured one.
        #[arg(long)]
        state_folder: Option<PathBuf>,
        /// Evaluate on the evaluator's build thread or on a fresh thread.
        #[arg(long, default_value = "build", value_parser = ["build", "fresh"])]
        thread: String,
        /// Load this MXCSR control value (hex, e.g. 0x9fc0) before evaluating.
        #[arg(long)]
        mxcsr: Option<String>,
    },
}
pub fn dispatch(cli: Cli) -> Result<()> {
    let worker = matches!(cli.command, Command::Node { .. });
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(if worker { 1 } else { 4 })
        .enable_all()
        .build()?
        .block_on(dispatch_async(cli))
}
async fn dispatch_async(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Auth(args) => return auth::run_auth_command(args),
        Command::BuildInfo => {
            shared::print_json(&gammaboard::provenance::build_info());
            return Ok(());
        }

        _ => {}
    }
    let explicit_runtime =
        cli.runtime_config != std::path::Path::new("runtime.toml") || cli.database_url.is_some();
    let selected = cli.instance.or_else(|| {
        (!explicit_runtime && PathBuf::from("gammaboard.toml").is_file())
            .then(|| PathBuf::from("gammaboard.toml"))
    });
    let mut instance = selected
        .as_deref()
        .map(instance::Instance::load)
        .transpose()?;
    if let Some(instance) = &mut instance {
        let origins = match &cli.command {
            Command::Start(args) => &args.allowed_origins,
            Command::Restart(args) => &args.allowed_origins,
            _ => &Vec::new(),
        };
        for origin in origins {
            let origin = gammaboard::server::normalize_browser_origin(origin)?;
            if !instance.server.allowed_origins.contains(&origin) {
                instance.server.allowed_origins.push(origin);
            }
        }
    }
    match cli.command {
        Command::Start(args) => {
            return local::start(
                instance
                    .as_ref()
                    .context("start requires --instance FILE")?,
                args,
                cli.allow_local_processes,
            )
            .await;
        }
        Command::Restart(mut args) => {
            let instance = instance
                .as_ref()
                .context("restart requires --instance FILE")?;
            instance
                .require_local_processes(cli.allow_local_processes, "restart local services")?;
            let started = std::time::Instant::now();
            local::stop(
                instance,
                local::StopArgs {
                    wait: false,
                    timeout: Some(args.timeout),
                },
            )
            .await?;
            args.timeout = args
                .timeout
                .checked_sub(started.elapsed())
                .context("restart deadline elapsed after shutdown; instance was not restarted")?;
            return local::start(
                instance,
                local::StartArgs {
                    component: None,
                    options: args,
                },
                cli.allow_local_processes,
            )
            .await;
        }
        Command::CheckConfig => {
            shared::print_json(
                &instance
                    .as_ref()
                    .context("check-config requires --instance FILE")?
                    .redacted()?,
            );
            Ok(())
        }
        Command::CheckRun { file, probe } => {
            let snapshot = tempfile::tempdir()?;
            {
                let instance = instance
                    .as_ref()
                    .context("local run validation requires --instance FILE")?;
                instance.require_local_processes(
                    cli.allow_local_processes,
                    "validate a run on this host (descriptor discovery may execute an evaluator)",
                )?;
                instance.write_snapshot(snapshot.path())?;
                RuntimeContext::load(
                    snapshot.path().join("runtime.toml"),
                    RuntimeOverrides::default(),
                )?;
            }
            let definition = gammaboard::api::runs::load_run_add_config_file(&file)?;
            shared::print_json(&gammaboard::api::runs::validate_run(definition, probe)?);
            Ok(())
        }
        Command::Db(args) => {
            let instance = instance.as_ref().context("database administration requires --instance FILE; use gb local db with an explicit deployment")?;
            if instance.managed_database
                && !matches!(
                    args.command,
                    db::DbCommand::Status
                        | db::DbCommand::Stop
                        | db::DbCommand::Backup { .. }
                        | db::DbCommand::Purge { .. }
                )
            {
                instance.require_local_processes(
                    cli.allow_local_processes,
                    "perform local database maintenance",
                )?;
            }
            return management::database(instance, args).await;
        }
        command => {
            let snapshot = tempfile::tempdir()?;
            let path = if let Some(instance) = instance {
                instance.write_snapshot(snapshot.path())?;
                snapshot.path().join("runtime.toml")
            } else {
                cli.runtime_config
            };
            let runtime = RuntimeContext::load(
                path,
                RuntimeOverrides {
                    database_url: cli.database_url,
                    resource_roots: cli.resource_roots,
                    port_offset: cli.port_offset,
                    postgres_trusted_network: cli.postgres_trusted_network,
                },
            )?
            .with_local_processes(cli.allow_local_processes);
            match command {
                Command::Node {
                    command: NodeCommand::Run(args),
                } => {
                    runtime.require_local_processes("run a local worker")?;
                    node::run_node(args, runtime.runtime_config(), cli.quiet).await
                }
                Command::Benchmark(args) => {
                    runtime.require_local_processes("run a local benchmark")?;
                    benchmark::run(args, runtime.runtime_config()).await
                }
                Command::Batch {
                    command:
                        BatchCommand::Replay {
                            batch_id,
                            state_folder,
                            thread,
                            mxcsr,
                        },
                } => {
                    use gammaboard::runners::batch_replay;
                    runtime.require_local_processes(
                        "replay a batch on this host (building its evaluator may start external processes)",
                    )?;
                    let options = batch_replay::ReplayOptions {
                        batch_id,
                        state_folder,
                        thread: thread.parse().map_err(anyhow::Error::msg)?,
                        float_environment: mxcsr
                            .as_deref()
                            .map(gammaboard::utils::float_env::FloatEnvironment::parse)
                            .transpose()
                            .map_err(anyhow::Error::msg)?,
                    };
                    let report =
                        batch_replay::replay_batch(&runtime.runtime_config().database.url, options)
                            .await?;
                    shared::print_json(&report);
                    Ok(())
                }
                _ => unreachable!(),
            }
        }
    }
}
