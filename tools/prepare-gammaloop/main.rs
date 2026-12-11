//! Run the bundled example or a custom card with GammaBoard's pinned GammaLoop, without a server.
use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use gammaloop_api::{
    StateLoadOption,
    commands::{run::PreparedCommand, save::SaveState},
    state::{CommandHistory, RunHistory},
};

#[derive(Debug, Parser)]
#[command(about = "Prepare a fresh GammaLoop state from the bundled example or a runcard")]
struct Args {
    /// Output directory for the bundled gg -> HHH example.
    #[arg(conflicts_with_all = ["card", "output"])]
    destination: Option<PathBuf>,
    /// GammaLoop card, resolved relative to --cwd.
    #[arg(long)]
    card: Option<PathBuf>,
    /// Working directory for the card and all relative GammaLoop paths.
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    /// GammaLoop command to run after the card's top-level commands.
    #[arg(long)]
    command: Option<String>,
    /// Override the card's state folder; relative to --cwd. Must not exist.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Parse the card and selected commands and print paths without executing them.
    #[arg(long)]
    check: bool,
}

struct Prepared {
    _bundled_assets: Option<tempfile::TempDir>,
    cwd: PathBuf,
    card: Option<PathBuf>,
    output: PathBuf,
    history: RunHistory,
    command: Option<CommandHistory>,
}

fn prepare(args: &Args) -> Result<Prepared> {
    let cwd = args
        .cwd
        .canonicalize()
        .with_context(|| format!("cannot resolve working directory {}", args.cwd.display()))?;
    ensure!(cwd.is_dir(), "working directory must be a directory");
    let card = args
        .card
        .as_ref()
        .map(|card| {
            cwd.join(card)
                .canonicalize()
                .with_context(|| format!("cannot resolve card {}", cwd.join(card).display()))
        })
        .transpose()?;
    // Both modes use the same parser, validation and save/quit execution path.
    let bundled = if card.is_none() {
        let dir = tempfile::tempdir()?;
        let assets = dir.path().join("tools/prepare-gammaloop");
        std::fs::create_dir_all(&assets)?;
        std::fs::write(
            assets.join("gg-hhh-gl15.dot"),
            include_bytes!("gg-hhh-gl15.dot"),
        )?;
        std::fs::write(
            dir.path().join("generation.toml"),
            include_bytes!("generation.toml"),
        )?;
        Some(dir)
    } else {
        None
    };
    let history_path = card
        .clone()
        .unwrap_or_else(|| bundled.as_ref().unwrap().path().join("generation.toml"));
    let history = RunHistory::load(&history_path).map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let default_output = if card.is_some() {
        history.cli_settings.state.folder.clone()
    } else {
        PathBuf::from("resources/states/showcase/gg_hhh")
    };
    let output = std::path::absolute(
        cwd.join(
            args.output
                .as_deref()
                .or(args.destination.as_deref())
                .unwrap_or(&default_output),
        ),
    )?;
    require_fresh_output(&output)?;
    let command = args
        .command
        .as_deref()
        .or_else(|| card.is_none().then_some("run generate"))
        .map(CommandHistory::from_raw_string)
        .transpose()?;
    // Use GammaLoop's own expansion for named blocks and their variables.
    for command in history.commands.iter().chain(command.iter()) {
        PreparedCommand::prepare(command.clone(), &history, 1)
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    }
    ensure!(
        !history.commands.is_empty() || command.is_some(),
        "card has no top-level commands; select a block with --command 'run BLOCK'"
    );
    Ok(Prepared {
        cwd: bundled.as_ref().map_or(cwd, |dir| dir.path().to_owned()),
        _bundled_assets: bundled,
        card,
        output,
        history,
        command,
    })
}

fn require_fresh_output(output: &Path) -> Result<()> {
    ensure!(
        !output.try_exists()?,
        "{} already exists; choose a fresh state folder or --output",
        output.display()
    );
    Ok(())
}

fn execute(prepared: Prepared) -> Result<()> {
    require_fresh_output(&prepared.output)?;
    // Load a blank session without boot commands. Applying the card explicitly
    // lets us honor save/quit control flow, which StateLoadOption::load rejects
    // when quit occurs inside its boot card.
    let mut loaded = StateLoadOption {
        state_folder: Some(prepared.output.clone()),
        ..Default::default()
    }
    .load()
    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    loaded.cli_settings = prepared.history.cli_settings.clone();
    loaded.cli_settings.state.folder = prepared.output.clone();
    loaded.run_history.cli_settings = loaded.cli_settings.clone();
    let mut flow = loaded
        .cli_session()
        .apply_boot_run_history(&prepared.history, &prepared.history, false)
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    if flow.is_continue()
        && let Some(command) = prepared.command
    {
        flow = loaded
            .cli_session()
            .execute_command(command)
            .map_err(|e| anyhow::anyhow!("{e:#}"))?
            .flow;
    }
    let save = match flow {
        ControlFlow::Break(save) => save,
        // Cards can save intermediate generation stages before configuring
        // observables. Persist the final session as the native CLI does.
        ControlFlow::Continue(()) => SaveState {
            override_state: Some(true),
            ..Default::default()
        },
    };
    save.save(
        &mut loaded.state,
        &loaded.run_history,
        &loaded.default_runtime_settings,
        &loaded.cli_settings,
    )
    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    ensure!(
        prepared.output.join("state_manifest.toml").is_file(),
        "no state was saved at {}; include 'save state' in the card or selected command",
        prepared.output.display()
    );
    println!("Prepared GammaLoop state at {}", prepared.output.display());
    // Compiler and flags of the integrand libraries, read back by evaluator
    // builds and run validation. A state without it is still usable.
    use gammaboard::evaluation::gammaloop_provenance;
    match gammaloop_provenance::record(&prepared.output, "prepare_gammaloop") {
        Ok(provenance) => {
            for line in gammaloop_provenance::describe(&provenance) {
                println!("{line}");
            }
        }
        Err(err) => eprintln!(
            "Warning: compiler provenance was not recorded in {}: {err}",
            prepared.output.display()
        ),
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    gammaboard::activate_symbolica_oem_license()?;
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || -> Result<()> {
            gammalooprs::initialisation::initialise().map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let prepared = prepare(&args)?;
            println!("Working directory: {}", prepared.cwd.display());
            println!(
                "Card: {}",
                prepared.card.as_ref().map_or_else(
                    || "(bundled gg -> HHH example)".into(),
                    |card| card.display().to_string()
                )
            );
            println!("State folder: {}", prepared.output.display());
            println!(
                "Command: {}",
                args.command.as_deref().unwrap_or(if args.card.is_some() {
                    "(card only)"
                } else {
                    "run generate"
                })
            );
            if args.check {
                println!("Card and command syntax checked; no commands executed.");
                return Ok(());
            }
            // Set the process cwd once, before card commands can spawn workers.
            std::env::set_current_dir(&prepared.cwd)?;
            execute(prepared)
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("GammaLoop preparation thread panicked"))?
}

#[cfg(test)]
mod tests;
