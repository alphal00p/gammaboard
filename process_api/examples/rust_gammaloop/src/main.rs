//! GammaLoop as a GammaBoard process evaluator.
use clap::Parser;
use gammaboard_gammaloop::{GammaLoopParams, Worker, metadata};
use gammaboard_process::evaluation::EVALUATION_PROTOCOL;
use gammaboard_process::serve_evaluator;
use serde_json::json;
use std::{error::Error, io::Write, path::PathBuf};

#[derive(Parser)]
#[command(about = "GammaLoop evaluator over GammaBoard's stdio process protocol")]
struct Args {
    /// Read GammaLoop parameters from JSON and print the inferred domain and metadata.
    #[arg(long, value_name = "ARGS_JSON")]
    describe: Option<PathBuf>,
}

/// GammaBoard's Symbolica application license. Unlicensed Symbolica admits one
/// thread per Unix user and aborts when another of that user's processes holds it.
fn activate_symbolica() -> Result<(), String> {
    use symbolica::license::LicenseManager;
    if option_env!("NO_SYMBOLICA_OEM_LICENSE").is_none() {
        return LicenseManager::set_application_key(
            "SO-422-gammaboard-2028.01.01-WNE74AQ3JKIKBGPTELBWRVQBQX3WG7I6UXPDBE6CT5QYMPDDKA5TI57D2RST5D7NIKSNILKFUA7KGE7YBCFWVB3MD2FHRZQYQ4K76AA",
            "gammaboard",
        )
        .map_err(|error| format!("failed to activate Symbolica: {error}"));
    }
    if LicenseManager::is_licensed() {
        Ok(())
    } else {
        Err("no valid Symbolica 3 license is configured; set SYMBOLICA_LICENSE".to_owned())
    }
}

// Native libraries may print during initialization, compilation or evaluation.
// Keep a private protocol descriptor and redirect all ordinary stdout to stderr.
#[cfg(unix)]
fn protocol_stdout() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    std::io::stdout().flush()?;
    // SAFETY: duplicate an existing descriptor; File owns the new descriptor.
    let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let output = unsafe { std::fs::File::from_raw_fd(fd) };
    // SAFETY: both standard descriptors are open; no Rust references are invalidated.
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(output)
}

#[cfg(not(unix))]
fn protocol_stdout() -> std::io::Result<std::fs::File> {
    Err(std::io::Error::other(
        "this worker requires Unix stdout redirection",
    ))
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let mut writer = protocol_stdout()?;
    activate_symbolica()?;
    let Some(path) = args.describe else {
        let mut reader = std::io::stdin().lock();
        serve_evaluator::<Worker>(&mut reader, &mut writer)?;
        return Ok(());
    };
    let params: GammaLoopParams = serde_json::from_slice(&std::fs::read(path)?)?;
    if !params.state_folder.is_absolute() {
        return Err("state_folder must be absolute".into());
    }
    let description = metadata::inspect(&params)?;
    let descriptor = description.descriptor(&params)?;
    serde_json::to_writer_pretty(
        &mut writer,
        &json!({
            "domain": descriptor.domain,
            "metadata": description.metadata(&params),
            "descriptor": descriptor,
            "evaluation_protocol": EVALUATION_PROTOCOL,
        }),
    )?;
    writeln!(writer)?;
    Ok(())
}
