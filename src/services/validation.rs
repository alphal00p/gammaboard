use crate::core::EngineError;
use crate::preprocess::RunDefinition;
use crate::process_runtime::build_process_worker_command;
use serde_json::Value;
use std::path::Path;

pub(crate) fn validate_resources(config: &RunDefinition) -> Result<(), EngineError> {
    let Some(config) = config.integration() else {
        return Ok(());
    };
    validate_integration_resources(&config.params, &config.task_queue)
}

pub(crate) fn validate_integration_resources(
    params: &crate::core::IntegrationParams,
    tasks: &[crate::core::RunTaskInput],
) -> Result<(), EngineError> {
    if let Some(evaluator) = &params.evaluator {
        validate_value(&serde_json::to_value(evaluator).unwrap(), "evaluator")?;
    }
    for (index, task) in tasks.iter().enumerate() {
        validate_value(
            &serde_json::to_value(task).unwrap(),
            &format!("task_queue[{index}]"),
        )?;
    }
    Ok(())
}

fn validate_value(value: &Value, field: &str) -> Result<(), EngineError> {
    if let Some(kind) = value.get("kind").and_then(Value::as_str) {
        if matches!(
            kind,
            "process_sampler"
                | "process_evaluator"
                | "process_materializer"
                | "process_batch_transform"
        ) {
            let argv: Vec<String> =
                serde_json::from_value(value.get("command").cloned().unwrap_or(Value::Null))
                    .map_err(|err| EngineError::build(format!("{field}.command: {err}")))?;
            let command =
                build_process_worker_command(&argv, value.get("cwd").and_then(Value::as_str), kind)
                    .map_err(|err| EngineError::build(format!("{field}: {err}")))?;
            validate_executable(
                command.get_program(),
                command.get_current_dir().unwrap_or(Path::new(".")),
            )
            .map_err(|err| EngineError::build(format!("{field}.command[0]: {err}")))?;
        }
        if kind == "gammaloop" && value.get("state_folder").is_some() {
            let evaluator: crate::EvaluatorConfig = serde_json::from_value(value.clone())
                .map_err(|err| EngineError::build(format!("{field}: {err}")))?;
            evaluator
                .resolve_descriptor()
                .map_err(|err| EngineError::build(format!("{field}: {err}")))?;
        }
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if !matches!(key.as_str(), "args" | "constants" | "replacements") {
                    validate_value(child, &format!("{field}.{key}"))?;
                }
            }
        }
        Value::Array(values) => {
            for (i, child) in values.iter().enumerate() {
                validate_value(child, &format!("{field}[{i}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_executable(program: &std::ffi::OsStr, cwd: &Path) -> Result<(), String> {
    let path = Path::new(program);
    let candidates = if path.components().count() > 1 || path.is_absolute() {
        vec![cwd.join(path)]
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|entry| cwd.join(entry).join(path))
            .collect()
    };
    if candidates.iter().any(|path| {
        let Ok(meta) = path.metadata() else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    }) {
        return Ok(());
    }
    Err(format!(
        "executable {:?} was not found or is not executable (working directory {})",
        program,
        cwd.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_executable_reports_program_and_workdir() {
        let err = validate_executable(std::ffi::OsStr::new("./missing-worker"), Path::new("/tmp"))
            .unwrap_err();
        assert!(err.contains("missing-worker") && err.contains("/tmp"));
    }
    #[cfg(feature = "gammaloop")]
    #[test]
    fn missing_state_reports_metadata_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let err = validate_value(
            &serde_json::json!({"kind":"gammaloop","state_folder":temp.path()}),
            "evaluator",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("evaluator") && err.contains("metadata"),
            "{err}"
        );
    }
}
