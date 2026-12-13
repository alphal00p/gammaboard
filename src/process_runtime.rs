#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::EngineError;
use crate::evaluation::Batch;
use crate::resources::primary_resource_root;
use gammaboard_process::batch::{BatchCodec, JsonBatch, Weights};
use serde_json::Value;

/// Shared launch configuration for all process-backed roles.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessConfig {
    pub command: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default = "default_process_args")]
    pub args: Value,
    #[serde(default = "crate::process_worker::default_process_shutdown_grace_seconds")]
    pub shutdown_grace_seconds: u64,
}

impl ProcessConfig {
    pub fn validate(&self) -> Result<(), EngineError> {
        if self.command.is_empty() {
            return Err(EngineError::build("process command must not be empty"));
        }
        if !self.args.is_object() {
            return Err(EngineError::build(
                "process args must be a TOML table / JSON object",
            ));
        }
        Ok(())
    }
}

pub(crate) fn default_process_args() -> Value {
    Value::Object(serde_json::Map::new())
}

/// A batch request in the JSON representation.
#[derive(serde::Serialize)]
pub(crate) struct BatchParams {
    pub(crate) nr_samples: usize,
    #[serde(flatten)]
    pub(crate) batch: JsonBatch,
}

/// Decode and validate a worker's JSON batch of `nr_samples` weighted samples.
pub(crate) fn decode_process_batch(
    response: Value,
    nr_samples: usize,
    codec: &BatchCodec,
    adapter: &str,
) -> Result<Batch, EngineError> {
    let invalid =
        |error: String| EngineError::engine(format!("invalid process {adapter} batch: {error}"));
    let batch: JsonBatch = serde_json::from_value(response).map_err(|e| invalid(e.to_string()))?;
    let batch = codec
        .decode_json(nr_samples, batch, Weights::Sampling)
        .map_err(|e| invalid(e.into()))?;
    Ok(Batch::from(&batch))
}

pub(crate) fn build_process_worker_command(
    runtime_command: &[String],
    runtime_cwd: Option<&str>,
    label: &str,
) -> Result<Command, EngineError> {
    if runtime_command.is_empty() {
        return Err(EngineError::build(
            "process runtime command must not be empty",
        ));
    }
    let resources_root = absolute_path(&primary_resource_root().map_err(|err| {
        EngineError::build(format!("process runtime requires a resource root: {err}"))
    })?)?;
    let workdir = expand_runtime_path(runtime_cwd.unwrap_or("$resources"), &resources_root)?;
    if runtime_cwd.is_none() {
        std::fs::create_dir_all(&workdir).map_err(|e| {
            EngineError::build(format!(
                "cannot create default process workdir {}: {e}; configure an explicit cwd",
                workdir.display()
            ))
        })?;
    }
    if !workdir.is_dir() {
        return Err(EngineError::build(format!(
            "process runtime workdir is not a directory: '{}'",
            workdir.display()
        )));
    }

    let program = expand_runtime_value(&runtime_command[0], &resources_root);
    if program.trim().is_empty() {
        return Err(EngineError::build(
            "process runtime program must not be empty",
        ));
    }
    let resolved_args = runtime_command[1..]
        .iter()
        .map(|arg| expand_runtime_value(arg, &resources_root))
        .collect::<Vec<_>>();

    tracing::info!(
        worker = label,
        program = %program,
        workdir = %workdir.display(),
        "resolved process runtime command"
    );

    let mut command = Command::new(program);
    command.current_dir(&workdir);
    command.args(&resolved_args);
    // Process workers must not receive terminal signals intended for GammaBoard.
    // GammaBoard owns their lifecycle and shuts down the isolated process group.
    isolate_process_command(&mut command);
    command.env("GAMMABOARD_PROCESS_RUNTIME", "command");
    command.env("GAMMABOARD_PROCESS_WORKER", label);
    Ok(command)
}

fn isolate_process_command(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
}

fn expand_runtime_path(raw: &str, resources_root: &Path) -> Result<PathBuf, EngineError> {
    let expanded = expand_runtime_value(raw, resources_root);
    let path = PathBuf::from(expanded);
    absolute_path(&path)
}

fn expand_runtime_value(raw: &str, resources_root: &Path) -> String {
    raw.replace("$resources", &resources_root.display().to_string())
}

fn absolute_path(path: &Path) -> Result<PathBuf, EngineError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| EngineError::build(format!("failed to resolve current dir: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{expand_runtime_value, isolate_process_command};
    use std::path::Path;
    #[cfg(unix)]
    use std::process::Command;

    #[test]
    fn process_config_deserializes_command_and_args() {
        let params: super::ProcessConfig = toml::from_str(
            "command = ['python', '-u', 'worker.py']\ncwd = '$resources'\nargs = { scale = 2.0 }",
        )
        .unwrap();
        assert_eq!(params.command, ["python", "-u", "worker.py"]);
        assert_eq!(params.cwd.as_deref(), Some("$resources"));
        assert_eq!(params.args, serde_json::json!({"scale": 2.0}));
        params.validate().unwrap();
    }

    #[test]
    fn expands_resources_placeholder_only() {
        let resources = Path::new("/tmp/gammaboard/resources");

        assert_eq!(
            expand_runtime_value("$resources/runtime.sif:$resources", resources),
            "/tmp/gammaboard/resources/runtime.sif:/tmp/gammaboard/resources"
        );
        assert_eq!(
            expand_runtime_value("relative/path", resources),
            "relative/path"
        );
        assert_eq!(
            expand_runtime_value("/opt/worker.py", resources),
            "/opt/worker.py"
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_commands_start_in_an_isolated_process_group() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("sleep 10");
        isolate_process_command(&mut command);
        let mut child = command.spawn().expect("spawn isolated worker");
        let pid = child.id() as libc::pid_t;

        assert_eq!(unsafe { libc::getpgid(pid) }, pid);

        let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = child.wait();
    }
}
