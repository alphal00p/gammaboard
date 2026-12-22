use crate::api::{ApiError, toml_template};
use crate::core::traits::TaskQueueChange;
use crate::core::{
    AccumulatorConfig, AggregationStore, ControlPlaneStore, EvaluatorConfig, RunTask, RunTaskInput,
    RunTaskSpec, RunTaskState, RunTaskStore, SamplerQueueTuning, SourceRefSpec,
};
use crate::core::{IntegrationParams, SamplingConfig};
use crate::evaluation::evaluator::validation_cache::ValidationResources;
use crate::preprocess::{IntegrationDefinition, PreparedRun, RunDefinition, prepare_run};
use crate::provenance::RunProvenance;
use crate::sampling::sampler_aggregator::RasterGeometry;
use crate::stores::RunProgress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use crate::Domain;

const DEFAULT_RUN_CONFIG_TOML: &str = include_str!("../config_defaults/run.toml");

#[derive(Debug, Clone, Serialize)]
pub struct CreatedRun {
    pub run_id: i32,
    pub run_name: String,
    pub tasks_created: usize,
}

#[derive(Debug, Clone)]
pub struct ChildRunRequest {
    pub parent_run_id: i32,
    pub parent_task_id: Option<i64>,
    pub spawn_kind: String,
    pub spawn_label: Option<String>,
    pub run: crate::core::tasks::ChildRunSource,
    pub replacements: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone)]
pub struct AppendedTasks {
    pub tasks: Vec<RunTask>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PausedRun {
    pub run_id: i32,
    pub run_name: String,
    pub assignments_cleared: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemovedRun {
    pub run_id: i32,
    pub run_name: String,
}

#[derive(Debug, Clone)]
pub struct RemovedPendingTask {
    pub run_id: i32,
    pub task_id: i64,
}

#[derive(Debug, Clone)]
pub struct UpdatedTaskQueueTuning {
    pub run_id: i32,
    pub task: RunTask,
}

#[derive(Debug, Clone, Serialize)]
struct RunDefinitionToml {
    name: String,
    #[serde(flatten)]
    integration_params: IntegrationParams,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_error: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    task_queue: Vec<RunTaskInput>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskQueueFile {
    pub task: Option<RunTaskInput>,
    pub task_queue: Option<Vec<RunTaskInput>>,
}

impl TaskQueueFile {
    /// Normalizes accepted task-file shapes into a single ordered task list.
    pub fn into_tasks(self) -> Vec<RunTaskInput> {
        let mut tasks = Vec::new();
        if let Some(task) = self.task {
            tasks.push(task);
        }
        if let Some(task_queue) = self.task_queue {
            tasks.extend(task_queue);
        }
        tasks
    }
}

/// Parses run-add TOML, merging it over the default run config.
pub fn parse_run_add_config_toml(raw: &str) -> Result<RunDefinition, ApiError> {
    super::run_definition::parse(raw, BTreeMap::new(), None)
}

pub fn parse_run_add_config_toml_from_base(
    raw: &str,
    base: &Path,
) -> Result<RunDefinition, ApiError> {
    super::run_definition::parse(raw, BTreeMap::new(), Some(base))
}

pub fn load_run_add_config_file(path: &Path) -> Result<RunDefinition, ApiError> {
    let raw = fs::read_to_string(path)
        .map_err(|e| ApiError::BadRequest(format!("{}: {e}", path.display())))?;
    super::run_definition::parse(&raw, BTreeMap::new(), path.parent())
}

pub(super) fn parse_integration_value(
    overlay: toml::Value,
) -> Result<IntegrationDefinition, ApiError> {
    let overlay_has_evaluator = toml_has_key(&overlay, "evaluator");
    let mut merged = read_default_run_add_toml()?;
    merge_toml(&mut merged, overlay);
    if !overlay_has_evaluator {
        remove_toml_key(&mut merged, "evaluator");
    }
    merged
        .try_into()
        .map_err(|e| ApiError::BadRequest(format!("invalid integration definition: {e}")))
}

/// Parses task-append TOML supporting `task`, `task_queue`, or both.
pub fn parse_task_queue_toml(raw: &str) -> Result<TaskQueueFile, ApiError> {
    let value: toml::Value =
        toml::from_str(raw).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if let Some(task) = value.get("task") {
        super::run_definition::validate_integration_task(task)?;
    }
    if let Some(tasks) = value.get("task_queue").and_then(toml::Value::as_array) {
        for task in tasks {
            super::run_definition::validate_integration_task(task)?;
        }
    }
    toml_template::parse_templated_toml(raw, "run-task payload")
}

#[derive(Debug, Serialize)]
pub struct RunValidation {
    pub name: String,
    pub tasks_validated: usize,
    pub runtime_probes: usize,
    /// Distinct evaluator-state warnings, such as GammaLoop libraries compiled
    /// with fast-math by GCC < 13 or a probe whose build changed the
    /// floating-point environment. Warnings do not fail validation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Validate using the same preflight as creation, without touching the database.
pub fn validate_run(config: RunDefinition, probe: bool) -> Result<RunValidation, ApiError> {
    let processed = prepare_run(config)?;
    let domain = processed.domain.clone();
    let mut context = prepared_context(&processed)?;
    let tasks = &processed.task_queue;
    let mut probes = 0;
    let mut warnings = Vec::new();
    let mut warn = |new: Vec<String>| {
        for warning in new {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    };
    for (index, task) in tasks.iter().enumerate() {
        context.validate_task(task)?;
        if probe {
            for child in super::run_definition::preflight_children(&task.task)? {
                let child = validate_run(child, true)?;
                probes += child.runtime_probes;
                warn(child.warnings);
            }
        }
        let probed = probe && task.task.runs_on_sampler_worker();
        if !probed && let Some(evaluator) = context.current_evaluator.as_ref() {
            // Recorded provenance only; nothing is loaded.
            warn(evaluator.state_warnings(None));
        }
        if probed {
            let (evaluator, report) = context
                .current_evaluator
                .as_ref()
                .ok_or_else(|| ApiError::BadRequest(format!("task_queue[{index}]: no evaluator")))?
                .build_with_report();
            warn(report.warnings);
            let evaluator = evaluator.map_err(|err| {
                ApiError::BadRequest(format!("task_queue[{index}].evaluator probe: {err}"))
            })?;
            if evaluator.domain() != domain {
                return Err(ApiError::BadRequest(format!(
                    "task_queue[{index}]: probed evaluator domain differs from run domain"
                )));
            }
            if let Some(sampler) = task
                .task
                .sample_sampler_config()
                .or_else(|| task.task.sampler_config())
            {
                sampler.validate_backend_availability()?;
                let needs_handoff = matches!(
                    &sampler.sampler,
                    crate::core::SamplerConfig::HavanaInference { .. }
                        | crate::core::SamplerConfig::PdfAdaptationRasterPlane { .. }
                        | crate::core::SamplerConfig::PdfAdaptationRasterLine { .. }
                ) || matches!(
                    &task.task,
                    crate::core::RunTaskSpec::Sample {
                        sampler: Some(crate::core::tasks::StageSourceSpec::FromStage { .. }),
                        ..
                    }
                );
                if !needs_handoff {
                    let _runtime = sampler
                        .create(
                            domain.clone(),
                            task.task
                                .nr_expected_samples()
                                .and_then(|n| usize::try_from(n).ok()),
                            evaluator.metadata(),
                        )
                        .map_err(|err| {
                            ApiError::BadRequest(format!(
                                "task_queue[{index}].sampler probe: {err}"
                            ))
                        })?;
                    let materializer = sampler.build_materializer(&domain, None)?;
                    materializer.validate_domain(&sampler.sampling_domain(&domain)?)?;
                }
            }
            for transform in task.task.batch_transforms_config().unwrap_or_default() {
                transform.build(&domain)?;
            }
            probes += 1;
        }
    }
    Ok(RunValidation {
        name: processed.name,
        tasks_validated: tasks.len(),
        runtime_probes: probes,
        warnings,
    })
}

/// Creates a run, persists the root stage snapshot, and appends initial tasks if provided.
pub async fn create_run(
    store: &(impl ControlPlaneStore + AggregationStore + RunTaskStore),
    config: RunDefinition,
) -> Result<CreatedRun, ApiError> {
    create_run_with_parent(store, config, None).await
}

async fn create_run_with_parent(
    store: &(impl ControlPlaneStore + AggregationStore + RunTaskStore),
    config: RunDefinition,
    parent: Option<&crate::core::traits::RunParentMetadata>,
) -> Result<CreatedRun, ApiError> {
    let processed = blocking_validation(move || {
        let processed = prepare_run(config)?;
        prepared_context(&processed)?.validate_batch(&processed.task_queue)?;
        Ok(processed)
    })
    .await?;
    let domain = &processed.domain;
    let resolved_integration_params = &processed.integration_params;
    let mut integration_params =
        serde_json::to_value(resolved_integration_params).map_err(|err| {
            ApiError::Internal(format!("failed to serialize integration_params: {err}"))
        })?;
    integration_params["run_kind"] = serde_json::json!(processed.kind);
    let initial_tasks = &processed.task_queue;
    let initial_stage_snapshot = &processed.initial_stage;

    let run_toml = &processed.original_toml;
    let effective_toml = if processed.kind != "integration" {
        toml::to_string(&processed.effective_document)
            .map_err(|e| ApiError::Internal(e.to_string()))?
    } else {
        canonical_run_toml(
            &processed.name,
            resolved_integration_params,
            processed.target.as_ref(),
            processed.target_error.as_ref(),
            initial_tasks,
        )?
    };
    let provenance = serde_json::to_value(RunProvenance::capture(
        Some(processed.original_toml.clone()),
        effective_toml,
    ))
    .map_err(|err| ApiError::Internal(format!("failed to serialize run provenance: {err}")))?;

    let run_id = store
        .create_run(
            &processed.name,
            run_toml,
            &provenance,
            &integration_params,
            processed.target.as_ref(),
            processed.target_error.as_ref(),
            domain,
            initial_stage_snapshot,
            initial_tasks,
            parent,
        )
        .await?;

    Ok(CreatedRun {
        run_id,
        run_name: processed.name,
        tasks_created: initial_tasks.len(),
    })
}

pub async fn create_child_run(
    store: &(impl ControlPlaneStore + AggregationStore + RunTaskStore),
    request: ChildRunRequest,
) -> Result<CreatedRun, ApiError> {
    let spawn_kind = request.spawn_kind.trim();
    if spawn_kind.is_empty() {
        return Err(ApiError::BadRequest(
            "child run spawn_kind must be non-empty".to_string(),
        ));
    }
    let config = super::run_definition::instantiate_child(request.run, request.replacements, None)?;
    create_run_with_parent(
        store,
        config,
        Some(&crate::core::traits::RunParentMetadata {
            run_id: request.parent_run_id,
            task_id: request.parent_task_id,
            spawn_kind: spawn_kind.to_owned(),
            spawn_label: request.spawn_label,
        }),
    )
    .await
}

fn canonical_run_toml(
    name: &str,
    integration_params: &IntegrationParams,
    target: Option<&serde_json::Value>,
    target_error: Option<&serde_json::Value>,
    task_queue: &[RunTaskInput],
) -> Result<String, ApiError> {
    toml::to_string(&RunDefinitionToml {
        name: name.to_string(),
        integration_params: integration_params.clone(),
        target: target.cloned().filter(|value| !value.is_null()),
        target_error: target_error.cloned(),
        task_queue: task_queue.to_vec(),
    })
    .map_err(|err| ApiError::Internal(format!("failed to serialize run TOML: {err}")))
}

/// Appends validated tasks to an existing run.
pub async fn append_tasks(
    store: &(impl AggregationStore + crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    task_file: TaskQueueFile,
) -> Result<AppendedTasks, ApiError> {
    let tasks = task_file.into_tasks();
    let run = load_run_progress(store, run_id).await?;
    ensure_editable_queue(&run)?;
    for task in &tasks {
        if matches!(
            task.task,
            crate::core::RunTaskSpec::ParameterScan { .. }
                | crate::core::RunTaskSpec::HyperparameterTuning { .. }
                | crate::core::RunTaskSpec::IntegrationCampaign { .. }
        ) {
            return Err(ApiError::BadRequest(
                "controllers must be defined as run kinds".into(),
            ));
        }
    }
    let integration_params_value = run
        .integration_params
        .clone()
        .ok_or_else(|| ApiError::Internal(format!("run {run_id} is missing integration_params")))?;
    let integration_params: IntegrationParams = serde_json::from_value(integration_params_value)
        .map_err(|err| {
            ApiError::Internal(format!(
                "run {run_id} has invalid integration_params payload: {err}"
            ))
        })?;
    let domain = run
        .domain
        .clone()
        .ok_or_else(|| ApiError::Internal(format!("run {run_id} is missing domain")))?;
    let existing = store.list_run_tasks(run_id).await?;
    let (validation_existing, validation_tasks) = (existing.clone(), tasks.clone());
    blocking_validation(move || {
        if run.spawn_kind.as_deref() == Some("integration_campaign") {
            let mut next = validation_existing
                .iter()
                .map(task_definition)
                .collect::<Vec<_>>();
            next.extend(validation_tasks);
            validate_queue_definition(&run, &next)
        } else {
            crate::services::validation::validate_integration_resources(
                &integration_params,
                &validation_tasks,
            )?;
            TaskPreflightContext::from_existing_tasks(
                &validation_existing,
                integration_params.evaluator,
                domain,
            )?
            .validate_batch(&validation_tasks)
        }
    })
    .await?;
    if tasks.is_empty() {
        return Err(ApiError::BadRequest("provide at least one task".into()));
    }
    let tasks = store
        .apply_task_queue_change(run_id, &existing, TaskQueueChange::Append(tasks))
        .await?;
    Ok(AppendedTasks { tasks })
}

/// Pauses the owning pool, retaining membership for resume.
pub async fn pause_run(
    store: &(impl ControlPlaneStore + crate::core::RunReadStore),
    run_id: i32,
) -> Result<PausedRun, ApiError> {
    let run = crate::api::nodes::worker_pool_run(store, run_id).await?;
    let run_id = run.run_id;
    let assignments_cleared = store.pause_worker_pool(run_id).await?;
    Ok(PausedRun {
        run_id,
        run_name: run.run_name,
        assignments_cleared,
    })
}

/// Removes a run and its dependent data.
pub async fn remove_run(
    store: &(impl ControlPlaneStore + crate::core::RunReadStore),
    run_id: i32,
) -> Result<RemovedRun, ApiError> {
    let run = load_run_progress(store, run_id).await?;
    if run.parent_run_id.is_some() && run.spawn_kind.as_deref() == Some("integration_campaign") {
        return Err(ApiError::BadRequest(
            "delete this child through its campaign's Edit children tab".into(),
        ));
    }
    store.remove_run(run_id).await?;
    Ok(RemovedRun {
        run_id,
        run_name: run.run_name,
    })
}

/// Removes a pending task from a run.
pub async fn remove_pending_task(
    store: &(impl crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    task_id: i64,
) -> Result<RemovedPendingTask, ApiError> {
    let run = load_run_progress(store, run_id).await?;
    ensure_editable_queue(&run)?;
    let tasks = store.list_run_tasks(run_id).await?;
    let definitions = tasks
        .iter()
        .filter(|task| task.id != task_id)
        .map(task_definition)
        .collect::<Vec<_>>();
    let accepted = tasks.clone();
    blocking_validation(move || validate_queue_using_accepted(&run, &definitions, &accepted))
        .await?;
    store
        .apply_task_queue_change(run_id, &tasks, TaskQueueChange::Remove { task_id })
        .await?;
    Ok(RemovedPendingTask { run_id, task_id })
}

pub async fn update_task_queue_tuning(
    store: &(impl crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    task_id: i64,
    queue_tuning: Option<SamplerQueueTuning>,
) -> Result<UpdatedTaskQueueTuning, ApiError> {
    let run = load_run_progress(store, run_id).await?;
    ensure_editable_queue(&run)?;
    if let Some(queue_tuning) = queue_tuning.as_ref() {
        queue_tuning
            .validate()
            .map_err(|err| ApiError::BadRequest(format!("invalid queue_tuning: {err}")))?;
    }
    let task = store
        .update_run_task_queue_tuning(run_id, task_id, queue_tuning)
        .await?;
    Ok(UpdatedTaskQueueTuning { run_id, task })
}

/// Export the complete current definition, independently of execution status.
pub async fn export_run_definition(
    store: &(impl crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
) -> Result<String, ApiError> {
    let run = load_run_progress(store, run_id).await?;
    if run.kind() != "integration" {
        // Controller documents contain frozen child definitions, not their execution records.
        let raw = run
            .provenance
            .get("effective_toml")
            .and_then(serde_json::Value::as_str)
            .or(run.run_toml.as_deref())
            .ok_or_else(|| ApiError::Internal("controller run is missing its definition".into()))?;
        let mut document: toml::Value =
            toml::from_str(raw).map_err(|err| ApiError::Internal(err.to_string()))?;
        if let Some(table) = document.as_table_mut() {
            table.remove("gammaboard");
            if run.kind() == "integration_campaign" {
                for task in store.list_run_tasks(run_id).await? {
                    if let crate::core::RunTaskSpec::IntegrationCampaign {
                        mut children,
                        allocation,
                        stop_condition,
                        ..
                    } = task.task
                    {
                        let runs = store
                            .get_child_runs_for_task(run_id, task.id, "integration_campaign")
                            .await?;
                        for child in &mut children {
                            if let Some(run) = runs
                                .iter()
                                .find(|run| run.spawn_label.as_deref() == Some(child.name.as_str()))
                            {
                                child.run = crate::core::tasks::ChildRunSource::Inline(
                                    Box::pin(export_run_definition(store, run.run_id)).await?,
                                );
                                child.replacements.clear();
                            }
                        }
                        table.insert(
                            "children".into(),
                            toml::Value::try_from(children)
                                .map_err(|e| ApiError::Internal(e.to_string()))?,
                        );
                        table.insert(
                            "allocation".into(),
                            toml::Value::try_from(allocation)
                                .map_err(|e| ApiError::Internal(e.to_string()))?,
                        );
                        table.insert(
                            "stop_condition".into(),
                            toml::Value::try_from(stop_condition)
                                .map_err(|e| ApiError::Internal(e.to_string()))?,
                        );
                    }
                }
            }
        }
        return toml::to_string_pretty(&document)
            .map_err(|err| ApiError::Internal(err.to_string()));
    }
    let params: IntegrationParams =
        serde_json::from_value(run.integration_params.ok_or_else(|| {
            ApiError::Internal(format!("run {run_id} has no integration parameters"))
        })?)
        .map_err(|err| ApiError::Internal(err.to_string()))?;
    let tasks = store
        .list_run_tasks(run_id)
        .await?
        .iter()
        .map(task_definition)
        .collect::<Vec<_>>();
    canonical_run_toml(
        &run.run_name,
        &params,
        run.target.as_ref(),
        run.target_error.as_ref(),
        &tasks,
    )
}

/// Duplication edits a definition and uses the ordinary creation path.
pub fn rename_run_definition(raw: &str, name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("run name must not be empty".into()));
    }
    let mut document: toml::Value =
        toml::from_str(raw).map_err(|err| ApiError::BadRequest(err.to_string()))?;
    document["name"] = toml::Value::String(name.to_owned());
    toml::to_string_pretty(&document).map_err(|err| ApiError::Internal(err.to_string()))
}

/// Keep the edited draft, choosing a fresh name only when its name is already used.
pub async fn prepare_run_duplicate(
    store: &impl crate::core::RunReadStore,
    mut config: RunDefinition,
) -> Result<RunDefinition, ApiError> {
    let base = config.name.clone();
    let mut suffix = 1;
    while !store.get_runs_by_name(&config.name).await?.is_empty() {
        config.name = copy_name(&base, suffix);
        suffix += 1;
    }
    config.original_toml = rename_run_definition(&config.original_toml, &config.name)?;
    config.effective_document["name"] = toml::Value::String(config.name.clone());
    Ok(config)
}

fn copy_name(base: &str, suffix: usize) -> String {
    if suffix == 1 {
        format!("{base}-copy")
    } else {
        format!("{base}-copy-{suffix}")
    }
}

fn available_task_name(name: &str, tasks: &[RunTask]) -> String {
    let mut candidate = name.to_owned();
    let mut suffix = 1;
    while tasks.iter().any(|task| task.name == candidate) {
        candidate = copy_name(name, suffix);
        suffix += 1;
    }
    candidate
}

pub async fn append_task_duplicate(
    store: &(impl AggregationStore + crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    draft: TaskQueueFile,
) -> Result<AppendedTasks, ApiError> {
    let mut tasks = draft.into_tasks();
    if tasks.len() != 1 {
        return Err(ApiError::BadRequest(
            "duplicating requires exactly one task".into(),
        ));
    }
    let mut task = tasks.remove(0);
    if let Some(name) = &task.name {
        task.name = Some(available_task_name(
            name,
            &store.list_run_tasks(run_id).await?,
        ));
    }
    append_tasks(
        store,
        run_id,
        TaskQueueFile {
            task: Some(task),
            task_queue: None,
        },
    )
    .await
}

pub(crate) fn task_definition(task: &RunTask) -> RunTaskInput {
    RunTaskInput {
        name: Some(task.name.clone()),
        task: task.task.clone(),
    }
}

pub async fn export_task_definition(
    store: &(impl crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    task_id: i64,
    duplicate: bool,
) -> Result<String, ApiError> {
    let run = load_run_progress(store, run_id).await?;
    if run.kind() != "integration" {
        return Err(ApiError::BadRequest(
            "export the controller run definition instead".into(),
        ));
    }
    let tasks = store.list_run_tasks(run_id).await?;
    let task = tasks
        .iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| ApiError::NotFound(format!("task {task_id} not found in run {run_id}")))?;
    let mut definition = task_definition(task);
    if duplicate {
        definition.name = Some(available_task_name(&task.name, &tasks));
    }
    crate::core::canonical_task_toml(&definition).map_err(|err| ApiError::Internal(err.to_string()))
}

fn ensure_editable_queue(run: &RunProgress) -> Result<(), ApiError> {
    if run.archived {
        return Err(ApiError::BadRequest(
            "archived result runs are read-only".into(),
        ));
    }
    if run.kind() != "integration" {
        return Err(ApiError::BadRequest(
            "only integration runs have an editable task queue".into(),
        ));
    }
    if run.parent_run_id.is_some() && run.spawn_kind.as_deref() != Some("integration_campaign") {
        return Err(ApiError::BadRequest("this task queue is managed by its parent; duplicate the child as a standalone run to edit it".into()));
    }
    Ok(())
}

/// Replace a pending definition, preserving history and validating downstream sources.
pub async fn edit_pending_task(
    store: &(impl crate::core::RunReadStore + RunTaskStore),
    run_id: i32,
    task_id: i64,
    raw: &str,
    expected_raw: &str,
) -> Result<(), ApiError> {
    let run = load_run_progress(store, run_id).await?;
    ensure_editable_queue(&run)?;
    let tasks = store.list_run_tasks(run_id).await?;
    let current = tasks
        .iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| ApiError::NotFound(format!("task {task_id} not found in run {run_id}")))?;
    if current.state != RunTaskState::Pending {
        return Err(ApiError::BadRequest(
            "only pending tasks can be edited".into(),
        ));
    }
    let parse_one = |raw: &str| -> Result<RunTaskInput, ApiError> {
        let mut tasks = parse_task_queue_toml(raw)?.into_tasks();
        if tasks.len() != 1 {
            return Err(ApiError::BadRequest(
                "editing requires exactly one task".into(),
            ));
        }
        Ok(tasks.remove(0))
    };
    let expected = parse_one(expected_raw)?;
    let encode = |task: RunTaskInput| {
        serde_json::to_value(task).map_err(|err| ApiError::Internal(err.to_string()))
    };
    if encode(expected)? != encode(task_definition(current))? {
        return Err(ApiError::BadRequest(
            "task definition changed; reopen the editor before saving".into(),
        ));
    }
    let mut replacement = parse_one(raw)?;
    replacement.name.get_or_insert_with(|| current.name.clone());
    let definitions = tasks
        .iter()
        .map(|task| {
            if task.id == task_id {
                replacement.clone()
            } else {
                task_definition(task)
            }
        })
        .collect::<Vec<_>>();
    blocking_validation(move || validate_queue_definition(&run, &definitions)).await?;
    store
        .apply_task_queue_change(
            run_id,
            &tasks,
            TaskQueueChange::Replace {
                task_id,
                task: Box::new(replacement),
            },
        )
        .await?;
    Ok(())
}

pub(crate) fn validate_queue_definition(
    run: &RunProgress,
    tasks: &[RunTaskInput],
) -> Result<(), ApiError> {
    validate_queue(run, tasks, None)
}

/// Eligibility/removal may reuse domains of configurations already accepted into this queue.
/// New configurations still go through discovery; task dependencies are always revalidated.
pub(crate) fn validate_queue_using_accepted(
    run: &RunProgress,
    tasks: &[RunTaskInput],
    accepted: &[RunTask],
) -> Result<(), ApiError> {
    validate_queue(run, tasks, Some(accepted))
}

fn validate_queue(
    run: &RunProgress,
    tasks: &[RunTaskInput],
    accepted: Option<&[RunTask]>,
) -> Result<(), ApiError> {
    if run.spawn_kind.as_deref() == Some("integration_campaign")
        && !tasks.iter().any(|task| {
            matches!(
                task.task,
                crate::core::RunTaskSpec::Sample {
                    publish_result: true,
                    ..
                }
            )
        })
    {
        return Err(ApiError::BadRequest(
            "a campaign child must retain a publishing sample task".into(),
        ));
    }
    let params: IntegrationParams = serde_json::from_value(
        run.integration_params
            .clone()
            .ok_or_else(|| ApiError::Internal("run has no integration parameters".into()))?,
    )
    .map_err(|err| ApiError::Internal(err.to_string()))?;
    let domain = run
        .domain
        .clone()
        .ok_or_else(|| ApiError::Internal("run has no domain".into()))?;
    if accepted.is_none() {
        crate::services::validation::validate_integration_resources(&params, tasks)?;
    }
    let mut context =
        TaskPreflightContext::from_existing_tasks(&[], params.evaluator.clone(), domain)?;
    if let Some(accepted) = accepted {
        context.validated_evaluators.extend(params.evaluator);
        context.validated_evaluators.extend(
            accepted
                .iter()
                .filter_map(|task| task.task.evaluator_config()),
        );
    }
    if run.spawn_kind.as_deref() == Some("integration_campaign") {
        campaign_schema(&mut context, tasks).map(|_| ())
    } else {
        context.validate_batch(tasks)
    }
}

fn prepared_context(prepared: &PreparedRun) -> Result<TaskPreflightContext, ApiError> {
    let mut context = TaskPreflightContext::from_existing_tasks(
        &[],
        prepared.integration_params.evaluator.clone(),
        prepared.domain.clone(),
    )?;
    // The initial domain was discovered during preparation, including a task-local evaluator.
    context
        .validated_evaluators
        .extend(prepared.integration_params.evaluator.clone().or_else(|| {
            prepared
                .task_queue
                .iter()
                .find_map(|task| task.task.evaluator_config())
        }));
    Ok(context)
}

pub(crate) fn prepared_campaign_schema(prepared: &PreparedRun) -> Result<Vec<String>, ApiError> {
    campaign_schema(&mut prepared_context(prepared)?, &prepared.task_queue)
}

fn campaign_schema(
    context: &mut TaskPreflightContext,
    tasks: &[RunTaskInput],
) -> Result<Vec<String>, ApiError> {
    let mut schema = None;
    for task in tasks {
        context.validate_task(task)?;
        if matches!(
            task.task,
            crate::core::RunTaskSpec::Sample {
                publish_result: true,
                ..
            }
        ) {
            let accumulator = context
                .current_accumulator
                .as_ref()
                .ok_or_else(|| ApiError::BadRequest("publishing task has no accumulator".into()))?;
            let mut components = match accumulator {
                AccumulatorConfig::Gammaloop => vec!["real".to_string(), "imag".to_string()],
                _ => accumulator
                    .components()
                    .ok_or_else(|| {
                        ApiError::BadRequest(
                            "publishing accumulator has no combinable components".into(),
                        )
                    })?
                    .to_vec(),
            };
            components.sort();
            if schema
                .as_ref()
                .is_some_and(|previous| *previous != components)
            {
                return Err(ApiError::BadRequest(
                    "publishing tasks change the campaign component schema".into(),
                ));
            }
            schema = Some(components);
        }
    }
    schema.ok_or_else(|| ApiError::BadRequest("child has no publishing task".into()))
}

pub(crate) fn validation_resources(
    params: &IntegrationParams,
    tasks: &[RunTaskInput],
) -> Result<ValidationResources, ApiError> {
    let mut resources = ValidationResources::default();
    if let Some(evaluator) = &params.evaluator {
        resources.include(evaluator)?;
    }
    for evaluator in tasks.iter().filter_map(|task| task.task.evaluator_config()) {
        resources.include(&evaluator)?;
    }
    Ok(resources)
}

pub(crate) async fn blocking_validation<T: Send + 'static>(
    validate: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(validate)
        .await
        .map_err(|error| ApiError::Internal(format!("validation failed: {error}")))?
}

struct TaskPreflightContext {
    known_names: BTreeSet<String>,
    prior_sourceable_names: BTreeSet<String>,
    effective_accumulator_by_name: BTreeMap<String, AccumulatorConfig>,
    effective_evaluator_by_name: BTreeMap<String, EvaluatorConfig>,
    current_accumulator: Option<AccumulatorConfig>,
    current_sampling: Option<SamplingConfig>,
    latest_havana_sampling: Option<SamplingConfig>,
    sampling_by_name: BTreeMap<String, SamplingConfig>,
    current_evaluator: Option<EvaluatorConfig>,
    next_sequence: i32,
    run_domain: Domain,
    validated_evaluators: Vec<EvaluatorConfig>,
}

impl TaskPreflightContext {
    fn from_existing_tasks(
        existing_tasks: &[RunTask],
        evaluator: Option<EvaluatorConfig>,
        run_domain: Domain,
    ) -> Result<Self, ApiError> {
        let known_names = existing_tasks
            .iter()
            .map(|task| task.name.clone())
            .collect::<BTreeSet<_>>();
        let prior_sourceable_names = existing_tasks
            .iter()
            .map(|task| task.name.clone())
            .collect::<BTreeSet<_>>();
        let next_sequence = existing_tasks
            .iter()
            .map(|task| task.sequence_nr)
            .max()
            .unwrap_or(0)
            + 1;
        let mut context = Self {
            known_names,
            prior_sourceable_names,
            effective_accumulator_by_name: BTreeMap::new(),
            effective_evaluator_by_name: BTreeMap::new(),
            current_accumulator: None,
            current_sampling: None,
            latest_havana_sampling: None,
            sampling_by_name: BTreeMap::new(),
            current_evaluator: evaluator.clone(),
            next_sequence,
            run_domain,
            validated_evaluators: Vec::new(),
        };
        let mut ordered_tasks = existing_tasks.iter().collect::<Vec<_>>();
        ordered_tasks.sort_by_key(|task| (task.sequence_nr, task.id));
        for task in ordered_tasks {
            context.record_existing_task(task)?;
        }
        Ok(context)
    }

    fn validate_batch(&mut self, tasks: &[RunTaskInput]) -> Result<(), ApiError> {
        for task in tasks {
            self.validate_task(task)?;
        }
        Ok(())
    }

    fn validate_task(&mut self, task: &RunTaskInput) -> Result<(), ApiError> {
        task.validate()
            .map_err(|err| ApiError::BadRequest(format!("invalid task entry: {err}")))?;
        for source_name in task.task.source_task_names() {
            if !self.prior_sourceable_names.contains(&source_name) {
                return Err(ApiError::BadRequest(format!(
                    "task source from_name='{}' does not reference a prior task in this run",
                    source_name
                )));
            }
        }
        let task_name = task
            .name
            .clone()
            .unwrap_or_else(|| crate::core::generated_task_name(&task.task, self.next_sequence));
        if !self.known_names.insert(task_name.clone()) {
            return Err(ApiError::BadRequest(format!(
                "task name '{}' is duplicated in this run",
                task_name
            )));
        }
        let effective_accumulator = self.resolve_effective_accumulator(task)?;
        // Only compute tasks consume evaluator stage state. Controller executions
        // orchestrate child runs and never inherit the parent evaluator.
        let effective_evaluator = if task.task.runs_on_sampler_worker() {
            Some(self.resolve_effective_evaluator(task)?)
        } else {
            None
        };
        if let Some(effective_evaluator) = effective_evaluator.as_ref() {
            self.validate_evaluator_domain(effective_evaluator)?;
        }
        // These rasters feed the evaluator directly, so a slice that does not select
        // a concrete leaf of its domain is already known to fail in the sampler.
        match &task.task {
            RunTaskSpec::Image { geometry, .. } => geometry
                .validate_domain(&self.run_domain)
                .map_err(|err| err.to_string())
                .and_then(|()| {
                    self.run_domain
                        .validate_point_parts(&geometry.discrete, &geometry.offset)
                }),
            RunTaskSpec::PlotLine { geometry, .. } => geometry
                .validate_domain(&self.run_domain)
                .map_err(|err| err.to_string())
                .and_then(|()| {
                    self.run_domain
                        .validate_point_parts(&geometry.discrete, &geometry.offset)
                }),
            _ => Ok(()),
        }
        .map_err(|err| ApiError::BadRequest(format!("task '{task_name}': {err}")))?;
        if let Some(config) = effective_accumulator.as_ref() {
            if task.task.is_controller() {
                // Controllers own no evaluator or accumulator stage state.
            } else if task.task.runs_in_control_plane() {
                if let Some(effective_evaluator) = self.current_evaluator.as_ref() {
                    self.validate_accumulator_against_evaluator(effective_evaluator, config)?;
                }
            } else {
                let Some(effective_evaluator) = effective_evaluator.as_ref() else {
                    return Err(ApiError::BadRequest(format!(
                        "task '{}' defines an accumulator but has no effective evaluator configuration",
                        task_name
                    )));
                };
                self.validate_accumulator_against_evaluator(effective_evaluator, config)?;
            }
        }
        self.validate_sampling(task, &task_name, effective_accumulator.as_ref())?;
        self.prior_sourceable_names.insert(task_name.clone());
        if let Some(effective_evaluator) = effective_evaluator {
            self.effective_evaluator_by_name
                .insert(task_name.clone(), effective_evaluator.clone());
            self.current_evaluator = Some(effective_evaluator);
        }
        if let Some(config) = effective_accumulator {
            self.effective_accumulator_by_name
                .insert(task_name, config.clone());
            self.current_accumulator = Some(config);
        }
        self.next_sequence += 1;
        Ok(())
    }

    fn record_existing_task(&mut self, task: &RunTask) -> Result<(), ApiError> {
        let input = RunTaskInput {
            name: Some(task.name.clone()),
            task: task.task.clone(),
        };
        if !input.task.runs_in_control_plane() {
            let effective_evaluator = self.resolve_effective_evaluator(&input)?;
            self.effective_evaluator_by_name
                .insert(task.name.clone(), effective_evaluator.clone());
            self.current_evaluator = Some(effective_evaluator);
        }
        let effective_accumulator = self.resolve_effective_accumulator(&input)?;
        self.validate_sampling(&input, &task.name, effective_accumulator.as_ref())?;
        if let Some(config) = effective_accumulator {
            self.effective_accumulator_by_name
                .insert(task.name.clone(), config.clone());
            self.current_accumulator = Some(config);
        }
        Ok(())
    }

    fn validate_sampling(
        &mut self,
        task: &RunTaskInput,
        name: &str,
        accumulator: Option<&AccumulatorConfig>,
    ) -> Result<(), ApiError> {
        use crate::core::tasks::StageSourceSpec;
        let crate::core::RunTaskSpec::Sample {
            sampler,
            estimator,
            accumulator: accumulator_source,
            ..
        } = &task.task
        else {
            return Ok(());
        };
        let mut sampling = match sampler {
            Some(StageSourceSpec::Config { config }) => Some(config.clone()),
            Some(StageSourceSpec::FromStage { config, from_stage }) => {
                let source = self.sampling_by_name.get(from_stage).ok_or_else(|| {
                    ApiError::BadRequest("sampler handoff has no source configuration".into())
                })?;
                if config.stratification.is_some() && config.stratification != source.stratification
                {
                    return Err(ApiError::BadRequest(
                        "changing the Voronoi partition requires retraining".into(),
                    ));
                }
                let mut resolved = config.clone();
                resolved.stratification = source.stratification.clone();
                Some(resolved)
            }
            Some(StageSourceSpec::FromName { from_name: source }) => {
                self.sampling_by_name.get(source).cloned()
            }
            _ => self.current_sampling.clone(),
        };
        if let Some(config) = &mut sampling {
            if matches!(sampler, Some(StageSourceSpec::Config { .. }))
                && matches!(
                    config.sampler,
                    crate::core::SamplerConfig::HavanaInference { .. }
                )
                && config.stratification.is_none()
            {
                config.stratification = self
                    .latest_havana_sampling
                    .as_ref()
                    .and_then(|c| c.stratification.clone());
            }
            if let Some(partition) = &config.stratification {
                let accumulator = accumulator.ok_or_else(|| {
                    ApiError::BadRequest("stratification requires an accumulator".into())
                })?;
                partition.validate_accumulator(accumulator)?;
                config.sampling_domain(&self.run_domain)?;
            }
        }
        if *estimator == crate::core::Estimator::Stratified {
            if sampling.as_ref().is_none_or(|s| s.stratification.is_none()) {
                return Err(ApiError::BadRequest(
                    "stratified estimation requires a sampling partition".into(),
                ));
            }
            if !matches!(accumulator_source, Some(StageSourceSpec::Config { .. })) {
                return Err(ApiError::BadRequest(
                    "stratified inference requires an explicit fresh accumulator".into(),
                ));
            }
            if accumulator.is_some_and(|config| config.discrete_projections().is_some()) {
                return Err(ApiError::BadRequest("stratified inference uses per-stratum diagnostics instead of discrete_projections".into()));
            }
        }
        if let Some(sampling) = sampling {
            if matches!(
                sampling.sampler,
                crate::core::SamplerConfig::HavanaTraining { .. }
                    | crate::core::SamplerConfig::HavanaInference { .. }
            ) {
                self.latest_havana_sampling = Some(sampling.clone());
            }
            self.sampling_by_name.insert(name.into(), sampling.clone());
            self.current_sampling = Some(sampling);
        }
        Ok(())
    }

    fn resolve_effective_evaluator(
        &self,
        task: &RunTaskInput,
    ) -> Result<EvaluatorConfig, ApiError> {
        if let Some(config) = task.task.evaluator_config() {
            return Ok(config);
        }

        match task.task.evaluator_source() {
            Some(SourceRefSpec::Latest) | None => self.current_evaluator.clone().ok_or_else(|| {
                ApiError::BadRequest(
                    "task has no effective evaluator configuration; set one explicitly first"
                        .to_string(),
                )
            }),
            Some(SourceRefSpec::FromName(source_name)) => self
                .effective_evaluator_by_name
                .get(&source_name)
                .cloned()
                .ok_or_else(|| {
                    ApiError::BadRequest(format!(
                        "task references evaluator source task '{}' but no effective evaluator is available from it",
                        source_name
                    ))
                }),
        }
    }

    fn resolve_effective_accumulator(
        &self,
        task: &RunTaskInput,
    ) -> Result<Option<AccumulatorConfig>, ApiError> {
        if let Some(config) = task
            .task
            .new_accumulator_config()
            .map_err(|err| ApiError::BadRequest(format!("invalid task entry: {err}")))?
        {
            return Ok(Some(config));
        }

        match task.task.accumulator_config_source() {
            Some(SourceRefSpec::Latest) => {
                self.current_accumulator
                    .clone()
                    .ok_or_else(|| {
                        ApiError::BadRequest(concat!(
                        "task has no effective accumulator configuration; set one explicitly ",
                        "first or add a prior accumulator-producing task"
                    ).to_string())
                    })
                    .map(Some)
            }
            Some(SourceRefSpec::FromName(source_name)) => self
                .effective_accumulator_by_name
                .get(&source_name)
                .cloned()
                .ok_or_else(|| {
                    ApiError::BadRequest(format!(
                        "task references accumulator source task '{source_name}' \
                         but no effective accumulator is available from it"
                    ))
                })
                .map(Some),
            None => Ok(None),
        }
    }

    fn validate_accumulator_against_evaluator(
        &self,
        evaluator: &EvaluatorConfig,
        config: &AccumulatorConfig,
    ) -> Result<(), ApiError> {
        evaluator
            .validate_accumulator_config(config, &self.run_domain)
            .map_err(|err| ApiError::BadRequest(err.to_string()))?;
        Ok(())
    }

    fn validate_evaluator_domain(&mut self, evaluator: &EvaluatorConfig) -> Result<(), ApiError> {
        if self.validated_evaluators.contains(evaluator) {
            return Ok(());
        }
        let evaluator_domain = evaluator
            .resolve_domain()
            .map_err(|err| ApiError::BadRequest(err.to_string()))?;
        if evaluator_domain != self.run_domain {
            return Err(ApiError::BadRequest(format!(
                "task evaluator domain {:?} does not match run domain {:?}",
                evaluator_domain, self.run_domain
            )));
        }
        self.validated_evaluators.push(evaluator.clone());
        Ok(())
    }
}

async fn load_run_progress(
    store: &impl crate::core::RunReadStore,
    run_id: i32,
) -> Result<RunProgress, ApiError> {
    store
        .get_run_progress(run_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("run {run_id} not found")))
}

fn read_default_run_add_toml() -> Result<toml::Value, ApiError> {
    toml::from_str(DEFAULT_RUN_CONFIG_TOML).map_err(|err| {
        ApiError::Internal(format!("failed parsing embedded default run config: {err}"))
    })
}

fn merge_toml(base: &mut toml::Value, overlay: toml::Value) {
    // Defaults belong to a tagged variant. Replacing an evaluator kind must not
    // carry unit-only fields into Symbolica or a process evaluator.
    if base.get("kind").is_some()
        && overlay.get("kind").is_some()
        && base.get("kind") != overlay.get("kind")
    {
        *base = overlay;
        return;
    }

    match (base, overlay) {
        (toml::Value::Table(base_table), toml::Value::Table(overlay_table)) => {
            for (key, value) in overlay_table {
                if let Some(base_value) = base_table.get_mut(&key) {
                    merge_toml(base_value, value);
                } else {
                    base_table.insert(key, value);
                }
            }
        }
        (base_value, overlay_value) => {
            *base_value = overlay_value;
        }
    }
}

fn toml_has_key(value: &toml::Value, key: &str) -> bool {
    value
        .as_table()
        .is_some_and(|table| table.contains_key(key))
}

fn remove_toml_key(value: &mut toml::Value, key: &str) {
    if let Some(table) = value.as_table_mut() {
        table.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{RunTaskSpec, SampleStopCondition, SamplerSourceSpec, SamplingConfig};
    use crate::evaluation::UnitEvaluatorParams;
    use crate::sampling::NaiveMonteCarloSamplerParams;

    fn scalar_unit_evaluator() -> EvaluatorConfig {
        EvaluatorConfig::Unit {
            params: UnitEvaluatorParams::default(),
        }
    }

    #[test]
    fn definition_export_contains_configuration_without_execution_metadata() {
        let config = prepare_run(parse_run_add_config_toml(
            "name = 'definition'\ntarget = { kind = 'scalar', value = 1.25 }\ntarget_error = 0.03\n[evaluator]\nkind = 'unit'\n",
        ).unwrap()).unwrap();
        let raw = canonical_run_toml(
            &config.name,
            &config.integration_params,
            config.target.as_ref(),
            config.target_error.as_ref(),
            &[],
        )
        .unwrap();
        let renamed = rename_run_definition(&raw, "copy").unwrap();
        let restored = parse_run_add_config_toml(&renamed).unwrap();
        assert_eq!(restored.name, "copy");
        assert_eq!(restored.target, config.target);
        assert_eq!(restored.target_error, config.target_error);
        let document: toml::Value = toml::from_str(&renamed).unwrap();
        assert!(document.get("gammaboard").is_none());
    }

    #[test]
    fn toml_1_1_runcard_preserves_multiline_input_and_round_trips_effective_config() {
        let raw = r#"
replacements = {
    samples = 20_000, # Comments and trailing commas inside inline tables.
    sampler = {
        kind = "naive_monte_carlo",
        seed = 42,
    },
}
name = "multiline-runcard"
evaluator = {
    kind = "unit",
    continuous_dims = 1,
    discrete_dims = 0,
}
task_queue = [{
    kind = "sample",
    stop_condition = {
        max_samples = "$(samples:10)",
    },
    accumulator = { config = "scalar", },
    sampler = {
        config = '$(sampler:{ kind = "naive_monte_carlo" })',
    },
}]
"#;
        let parsed = parse_run_add_config_toml(raw).expect("TOML 1.1 run config");
        let tasks = &parsed.integration().unwrap().task_queue;
        let RunTaskSpec::Sample {
            stop_condition,
            sampler: Some(SamplerSourceSpec::Config { config }),
            ..
        } = &tasks[0].task
        else {
            panic!("expected sample task with sampler config");
        };
        assert_eq!(stop_condition.max_samples, Some(20_000));
        assert_eq!(serde_json::to_value(config).unwrap()["seed"], 42);

        let processed = prepare_run(parsed).expect("preprocess multiline run");
        let params = &processed.integration_params;
        let tasks = &processed.task_queue;
        assert_eq!(
            processed.original_toml, raw,
            "reproduction must preserve the submitted layout and comments"
        );
        let canonical = canonical_run_toml(
            &processed.name,
            params,
            processed.target.as_ref(),
            processed.target_error.as_ref(),
            tasks,
        )
        .expect("serialize effective run");
        let restored = prepare_run(parse_run_add_config_toml(&canonical).unwrap()).unwrap();
        assert_eq!(restored.name, processed.name);
        assert_eq!(
            serde_json::to_value(restored.integration_params).unwrap(),
            serde_json::to_value(params).unwrap()
        );
        assert_eq!(
            serde_json::to_value(restored.task_queue).unwrap(),
            serde_json::to_value(tasks).unwrap()
        );
    }

    #[test]
    fn toml_1_1_task_append_accepts_nested_multiline_inline_tables() {
        let raw = r#"
replacements = {
    samples = 20_000,
}
task = {
    name = "multiline-task",
    kind = "sample",
    stop_condition = { max_samples = "$(samples:10)", },
    accumulator = { config = "scalar", },
    sampler = {
        config = {
            kind = "naive_monte_carlo", # Nested tables allow comments too.
        },
    },
}
"#;
        let tasks = parse_task_queue_toml(raw).unwrap().into_tasks();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name.as_deref(), Some("multiline-task"));
        let RunTaskSpec::Sample { stop_condition, .. } = &tasks[0].task else {
            panic!("expected sample task");
        };
        assert_eq!(stop_condition.max_samples, Some(20_000));
        let canonical = crate::core::canonical_task_toml(&tasks[0]).unwrap();
        let restored = parse_task_queue_toml(&canonical).unwrap().into_tasks();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(tasks).unwrap()
        );
    }

    #[test]
    fn parse_run_add_expands_typed_top_level_replacements() {
        let raw = r#"
replacements = { run_name = "templated-run", samples = 12, enabled_failures = [1, 2] }

name = '$(run_name:"fallback-run")'

[evaluator]
kind = "unit"
continuous_dims = "$(continuous_dims:1)"
discrete_dims = 0
fail_on_batch_nrs = "$(enabled_failures:[])"

[[task_queue]]
kind = "sample"
stop_condition = { max_samples = "$(samples:8)" }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#;
        let config = parse_run_add_config_toml(raw).expect("templated run config");

        assert_eq!(config.name, "templated-run");
        assert_eq!(config.original_toml, raw);
        let Some(EvaluatorConfig::Unit { params }) =
            config.integration().unwrap().params.evaluator.clone()
        else {
            panic!("expected unit evaluator");
        };
        assert_eq!(params.continuous_dims, 1);
        assert_eq!(params.fail_on_batch_nrs, vec![1, 2]);
        let tasks = &config.integration().unwrap().task_queue;
        let RunTaskSpec::Sample { stop_condition, .. } = &tasks[0].task else {
            panic!("expected sample task");
        };
        assert_eq!(stop_condition.max_samples, Some(12));
    }

    #[test]
    fn stored_run_toml_preserves_original_submitted_text() {
        let raw = r#"

replacements = { run_name = "stored-template", samples = 12 }

name = '$(run_name:"fallback-run")'

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0

[[task_queue]]
kind = "sample"
stop_condition = { max_samples = "$(samples:8)" }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#;
        let processed =
            prepare_run(parse_run_add_config_toml(raw).expect("run config")).expect("preprocess");
        let stored = processed.original_toml;

        assert_eq!(stored, raw);
    }

    #[test]
    fn parse_task_queue_expands_typed_top_level_replacements() {
        let tasks = parse_task_queue_toml(
            r#"
replacements = { task_name = "templated-sample", samples = 16 }

[task]
name = '$(task_name:"fallback-sample")'
kind = "sample"
stop_condition = { max_samples = "$(samples:8)" }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#,
        )
        .expect("templated task config")
        .into_tasks();

        assert_eq!(tasks[0].name.as_deref(), Some("templated-sample"));
        let RunTaskSpec::Sample { stop_condition, .. } = &tasks[0].task else {
            panic!("expected sample task");
        };
        assert_eq!(stop_condition.max_samples, Some(16));
    }

    #[test]
    fn parse_run_add_accepts_task_level_evaluator_sources() {
        let config = parse_run_add_config_toml(
            r#"name = "task-evaluators"

[evaluator]
kind = "symbolica"
args = ["x"]

[evaluator.source]
kind = "expression"
expr = "1"

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"
accumulator = "scalar"

[[task_queue]]
name = "sample-a"
kind = "sample"
accumulator = "latest"

[task_queue.stop_condition]
max_samples = 8

[task_queue.evaluator.config]
kind = "symbolica"
args = ["x"]

[task_queue.evaluator.config.source]
kind = "expression"
expr = "x"

[task_queue.sampler.config]
kind = "naive_monte_carlo"

[[task_queue]]
name = "sample-b"
kind = "sample"
sampler = "latest"
accumulator = "latest"

[task_queue.stop_condition]
max_samples = 8

[task_queue.evaluator]
from_name = "sample-a"
"#,
        )
        .expect("task-level evaluator config");

        assert_eq!(config.integration().unwrap().task_queue.len(), 3);
    }

    #[test]
    fn parse_run_add_accepts_parameter_scan_task() {
        let config = parse_run_add_config_toml(
            r#"
kind = "parameter_scan"
name = "scan-parent"
max_concurrent_runs = 2
parameters = [
    { name = "scale", linspace = { start = 1.0, stop = 3.0, count = 3 } },
]

[measurement]
source_task = "sample"

[child]
run = '''
name = "child-$(scale:1)"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0

[[task_queue]]
name = "sample"
kind = "sample"

[task_queue.stop_condition]
max_samples = 4

[task_queue.measurement]
selection = { kind = 'all_component_means' }

[task_queue.accumulator]
config = "scalar"

[task_queue.sampler.config]
kind = "naive_monte_carlo"
'''
"#,
        )
        .expect("run config");

        let RunTaskSpec::ParameterScan {
            parameters,
            max_concurrent_runs,
            ..
        } = config.controller().unwrap()
        else {
            panic!("expected parameter scan task");
        };
        let parameter = parameters.first().expect("parameter");
        assert_eq!(parameter.name, "scale");
        assert_eq!(
            parameter.values().expect("values"),
            vec![
                toml::Value::Float(1.0),
                toml::Value::Float(2.0),
                toml::Value::Float(3.0),
            ]
        );
        assert_eq!(*max_concurrent_runs, 2);
    }

    #[test]
    fn parse_run_add_accepts_multi_parameter_scan_task() {
        let config = parse_run_add_config_toml(
            r#"
kind = "parameter_scan"
name = "scan-parent"
max_concurrent_runs = 2

[[parameters]]
name = "scale"
values = [
    1,
    2,
]

[[parameters]]
name = "offset"
values = [
    0.0,
    1.0,
]

[measurement]
source_task = "sample"

[child]
run = '''
name = "child"
'''
"#,
        )
        .expect("run config");

        let RunTaskSpec::ParameterScan { parameters, .. } = config.controller().unwrap() else {
            panic!("expected parameter scan task");
        };
        assert_eq!(parameters.len(), 2);
        assert_eq!(parameters[0].name, "scale");
        assert_eq!(parameters[1].name, "offset");
    }

    #[test]
    fn parse_run_add_rejects_task_level_evaluator_domain_changes() {
        let config = parse_run_add_config_toml(
            r#"name = "bad-task-evaluator-domain"

[evaluator]
kind = "symbolica"
args = ["x"]

[evaluator.source]
kind = "expression"
expr = "1"

[[task_queue]]
kind = "sample"

[task_queue.stop_condition]
max_samples = 8

[task_queue.evaluator.config]
kind = "symbolica"
args = ["x", "y"]

[task_queue.evaluator.config.source]
kind = "expression"
expr = "x + y"

[task_queue.sampler.config]
kind = "naive_monte_carlo"

[task_queue.accumulator]
config = "scalar"
"#,
        )
        .expect("run config");
        let mut context = TaskPreflightContext::from_existing_tasks(
            &[],
            config.integration().unwrap().params.evaluator.clone(),
            Domain::continuous(1),
        )
        .expect("context");
        let err = context
            .validate_batch(&config.integration().unwrap().task_queue)
            .expect_err("domain-changing evaluator should fail");

        assert!(err.to_string().contains("does not match run domain"));
    }

    #[test]
    fn bundled_run_and_task_templates_parse_after_replacement_expansion() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        // User templates share these directories. In a checkout, only tracked
        // cards are bundled fixtures; source archives already contain the catalog.
        let tracked = root.join(".git").exists().then(|| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args(["ls-files", "-z", "--", "resources/templates"])
                .output()
                .expect("list bundled templates");
            assert!(output.status.success());
            output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| std::path::PathBuf::from(std::str::from_utf8(name).unwrap()))
                .collect::<BTreeSet<_>>()
        });
        for directory in ["resources/templates/runs", "resources/templates/tasks"] {
            for name in crate::api::templates::list_templates(&root.join(directory)).unwrap() {
                if tracked
                    .as_ref()
                    .is_some_and(|paths| !paths.contains(&Path::new(directory).join(&name)))
                {
                    continue;
                }
                if !cfg!(feature = "gammaloop")
                    && directory == "resources/templates/runs"
                    && name.starts_with("gammaloop")
                {
                    continue;
                }
                let path = root.join(directory).join(&name);
                if directory.ends_with("tasks") {
                    parse_task_queue_toml(&fs::read_to_string(&path).unwrap())
                        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                } else {
                    // The dashboard submits template text relative to the catalog
                    // root, including when the selected template is in a folder.
                    parse_run_add_config_toml_from_base(
                        &fs::read_to_string(&path).unwrap(),
                        &root.join(directory),
                    )
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                }
            }
        }
        for path in [
            "process_api/examples/python_observables/run.toml",
            "process_api/examples/python_observables/run-stratified.toml",
            "process_api/examples/python_sampler/run.toml",
            "process_api/examples/python_evaluator/run.toml",
            "process_api/examples/rust_evaluator/run.toml",
        ] {
            load_run_add_config_file(&root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    #[test]
    fn parse_run_add_accepts_accumulator_discrete_projections() {
        let config = parse_run_add_config_toml(
            r#"
name = "histogram-config"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 2

[[task_queue]]
name = "accumulator"
kind = "set_accumulator"

[task_queue.accumulator]
kind = "scalar"

[task_queue.accumulator.discrete_projections]
normalization = "conditional_mean"

[[task_queue.accumulator.discrete_projections.items]]
name = "channel_for_spin_0"
dims = [1]
fixed_dims = { "0" = 0 }
"#,
        )
        .expect("run config");

        let RunTaskSpec::SetAccumulator { accumulator } =
            &config.integration().unwrap().task_queue[0].task
        else {
            panic!("expected set_accumulator");
        };
        let projections = accumulator
            .discrete_projections()
            .expect("projection config");
        assert_eq!(
            projections.normalization,
            crate::core::DiscreteProjectionNormalization::ConditionalMean
        );
    }

    #[test]
    fn parse_run_add_accepts_unit_evaluator_multiple_fail_batches() {
        let config = parse_run_add_config_toml(
            r#"
name = "unit-fail-batches"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0
fail_on_batch_nrs = [1, 2, 3]

[[task_queue]]
kind = "sample"
stop_condition = { max_samples = 8 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#,
        )
        .expect("run config");

        let Some(EvaluatorConfig::Unit { params }) =
            config.integration().unwrap().params.evaluator.clone()
        else {
            panic!("expected unit evaluator");
        };
        assert_eq!(params.fail_on_batch_nrs, vec![1, 2, 3]);
    }

    #[test]
    fn parse_run_add_accepts_naive_monte_carlo_materializer_failure() {
        let config = parse_run_add_config_toml(
            r#"
name = "materializer-failure"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0

[[task_queue]]
kind = "sample"
stop_condition = { max_samples = 8 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo", fail_on_materialize_batch_nr = 1 } }
"#,
        )
        .expect("run config");

        let tasks = &config.integration().unwrap().task_queue;
        let RunTaskSpec::Sample {
            sampler: Some(SamplerSourceSpec::Config { config }),
            ..
        } = &tasks[0].task
        else {
            panic!("expected sample task with sampler config");
        };
        let SamplingConfig {
            sampler: crate::core::SamplerConfig::NaiveMonteCarlo { params, .. },
            ..
        } = config
        else {
            panic!("expected naive monte carlo config");
        };
        assert_eq!(params.fail_on_materialize_batch_nr, Some(1));
    }

    fn sample_task(accumulator: Option<crate::core::AccumulatorSourceSpec>) -> RunTaskInput {
        RunTaskInput {
            name: None,
            task: RunTaskSpec::Sample {
                estimator: crate::core::Estimator::Pooled,
                publish_result: true,
                stop_condition: SampleStopCondition {
                    max_samples: Some(10),
                    ..SampleStopCondition::default()
                },
                measurement: None,
                evaluator: None,
                sampler: Some(SamplerSourceSpec::Config {
                    config: SamplingConfig {
                        stratification: None,
                        sampler: crate::core::SamplerConfig::NaiveMonteCarlo {
                            params: NaiveMonteCarloSamplerParams::default(),
                        },
                        materializer: None,
                        transforms: None,
                    },
                }),
                accumulator,
                queue_tuning: None,
                checkpoint: Default::default(),
                batch_transforms: None,
            },
        }
    }

    #[test]
    fn preflight_rejects_first_sample_without_accumulator_state() {
        let mut context = TaskPreflightContext::from_existing_tasks(
            &[],
            Some(scalar_unit_evaluator()),
            Domain::rectangular(1, 0),
        )
        .expect("context");
        let error = context
            .validate_batch(&[sample_task(None)])
            .expect_err("missing accumulator should fail");
        assert!(
            error
                .to_string()
                .contains("task has no effective accumulator configuration")
        );
    }

    #[test]
    fn default_tuning_and_scan_children_publish_the_requested_metric() {
        for file in ["tetrahedron-tuning.toml", "tetrahedron-scan.toml"] {
            let config = load_run_add_config_file(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("resources/templates/runs")
                    .join(file),
            )
            .unwrap();
            let (requested, child) = match config.controller().unwrap() {
                RunTaskSpec::HyperparameterTuning {
                    objective, child, ..
                } => (objective, child),
                RunTaskSpec::ParameterScan {
                    measurement, child, ..
                } => (measurement, child),
                _ => panic!("controller"),
            };
            let child = super::super::run_definition::instantiate_child(
                child.run.clone(),
                child.replacements.clone(),
                None,
            )
            .unwrap();
            let tasks = &child.integration().unwrap().task_queue;
            assert_eq!(
                tasks.len(),
                2,
                "controller children should finish at inference"
            );
            let source = tasks
                .iter()
                .find(|t| t.name.as_deref() == Some(requested.source_task.as_str()))
                .unwrap();
            let RunTaskSpec::Sample {
                measurement: Some(actual),
                ..
            } = &source.task
            else {
                panic!("explicit child measurement")
            };
            assert_eq!(actual, &requested.measurement);
        }
    }

    #[test]
    fn default_campaign_averages_independent_tetrahedron_replicas() {
        let config = load_run_add_config_file(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("resources/templates/runs/tetrahedron-campaign.toml"),
        )
        .unwrap();
        let Some(RunTaskSpec::IntegrationCampaign {
            children,
            allocation,
            measurement,
            ..
        }) = config.controller()
        else {
            panic!("campaign")
        };
        assert_eq!(children.len(), 2);
        assert_eq!(
            measurement.selection,
            crate::core::MeasurementSelection::AllComponentMeans
        );
        assert_eq!(allocation.max_active_runs, 2);
        assert_eq!(children.iter().map(|c| c.coefficient).sum::<f64>(), 1.0);
        let definitions = children
            .iter()
            .map(|child| {
                super::super::run_definition::instantiate_child(
                    child.run.clone(),
                    child.replacements.clone(),
                    None,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let mut seeds = Vec::new();
        let mut inference_seeds = Vec::new();
        for child in &definitions {
            let integration = child.integration().unwrap();
            assert!(matches!(
                integration.params.evaluator,
                Some(crate::core::EvaluatorConfig::Symbolica { .. })
            ));
            let RunTaskSpec::Sample {
                sampler: Some(crate::core::tasks::StageSourceSpec::Config { config }),
                ..
            } = &integration.task_queue[0].task
            else {
                panic!("training stage")
            };
            let crate::core::SamplerConfig::HavanaTraining { params } = &config.sampler else {
                panic!("training sampler")
            };
            seeds.push(params.seed);
            let inference = serde_json::to_value(&integration.task_queue[1].task).unwrap();
            inference_seeds.push(inference.pointer("/sampler/config/seed").unwrap().clone());
        }
        assert_ne!(seeds[0], seeds[1]);
        assert_ne!(inference_seeds[0], inference_seeds[1]);
    }

    #[test]
    fn task_local_evaluator_establishes_run_domain_without_top_level_evaluator() {
        let config = parse_run_add_config_toml(
            r#"
name = "task-local-domain"

[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = { max_samples = 8 }
evaluator = { config = { kind = "unit", continuous_dims = 2, discrete_dims = 0 } }
sampler = { config = { kind = "naive_monte_carlo" } }
accumulator = { config = "scalar" }
"#,
        )
        .expect("task-local evaluator config");
        assert!(config.integration().unwrap().params.evaluator.is_none());
        let processed = prepare_run(config).expect("preprocessing");
        assert_eq!(processed.domain, Domain::rectangular(2, 0));
    }

    #[test]
    fn group_mean_run_samples_packed_views_and_rejects_discrete_children() {
        let raw = r#"
name = "group-mean"

[evaluator]
kind = "group_mean"
views = 2
child = { kind = "unit", continuous_dims = 2 }

[[task_queue]]
kind = "sample"
stop_condition = { max_samples = 8 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#;
        let processed = prepare_run(parse_run_add_config_toml(raw).unwrap()).unwrap();
        assert_eq!(processed.domain, Domain::continuous(4));
        let validation = validate_run(parse_run_add_config_toml(raw).unwrap(), true).unwrap();
        assert_eq!(validation.runtime_probes, 1);

        let discrete = raw.replace(
            "continuous_dims = 2",
            "continuous_dims = 2, discrete_dims = 1",
        );
        let error = prepare_run(parse_run_add_config_toml(&discrete).unwrap())
            .expect_err("discrete views must be rejected");
        assert!(error.to_string().contains("purely continuous"), "{error}");
    }

    #[test]
    fn parse_run_add_allows_controller_only_run_without_root_evaluator() {
        let config = parse_run_add_config_toml(
            r#"
kind = "parameter_scan"
name = "controller-only"

[[parameters]]
name = "scale"
values = [
    1,
]

[measurement]
source_task = "sample"

[child]
run = '''
name = "child"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0
'''
"#,
        )
        .expect("controller-only run config");
        assert!(config.integration().is_none());
        prepare_run(config).expect("controller-only preprocessing");
    }

    #[test]
    fn preflight_rejects_compute_task_without_effective_evaluator() {
        let mut context =
            TaskPreflightContext::from_existing_tasks(&[], None, Domain::continuous(0))
                .expect("context");
        let error = context
            .validate_batch(&[RunTaskInput {
                name: Some("sample".to_string()),
                task: RunTaskSpec::Sample {
                    estimator: crate::core::Estimator::Pooled,
                    publish_result: true,
                    stop_condition: SampleStopCondition {
                        max_samples: Some(10),
                        ..SampleStopCondition::default()
                    },
                    measurement: None,
                    evaluator: None,
                    sampler: Some(SamplerSourceSpec::Config {
                        config: SamplingConfig {
                            stratification: None,
                            sampler: crate::core::SamplerConfig::NaiveMonteCarlo {
                                params: NaiveMonteCarloSamplerParams::default(),
                            },
                            materializer: None,
                            transforms: None,
                        },
                    }),
                    accumulator: Some(crate::core::AccumulatorSourceSpec::Config {
                        config: AccumulatorConfig::scalar(),
                    }),
                    queue_tuning: None,
                    checkpoint: Default::default(),
                    batch_transforms: None,
                },
            }])
            .expect_err("missing evaluator should fail");
        assert!(
            error
                .to_string()
                .contains("task has no effective evaluator configuration")
        );
    }

    #[test]
    fn preflight_accepts_sample_after_set_accumulator() {
        let mut context = TaskPreflightContext::from_existing_tasks(
            &[],
            Some(scalar_unit_evaluator()),
            Domain::rectangular(1, 0),
        )
        .expect("context");
        context
            .validate_batch(&[
                RunTaskInput {
                    name: Some("prep".to_string()),
                    task: RunTaskSpec::SetAccumulator {
                        accumulator: AccumulatorConfig::scalar(),
                    },
                },
                sample_task(None),
            ])
            .expect("set_accumulator should establish accumulator state");
    }

    #[test]
    fn preflight_rejects_incompatible_gammaloop_accumulator_for_scalar_evaluator() {
        let mut context = TaskPreflightContext::from_existing_tasks(
            &[],
            Some(scalar_unit_evaluator()),
            Domain::rectangular(1, 0),
        )
        .expect("context");
        let error = context
            .validate_batch(&[RunTaskInput {
                name: Some("prep".to_string()),
                task: RunTaskSpec::SetAccumulator {
                    accumulator: AccumulatorConfig::Gammaloop,
                },
            }])
            .expect_err("gammaloop accumulator should fail for scalar unit evaluator");
        assert!(
            error
                .to_string()
                .contains("unsupported evaluation components")
        );
    }

    #[test]
    fn preflight_rejects_slices_outside_the_run_domain_shape() {
        let preflight = |geometry: &str| {
            let task = toml::from_str::<RunTaskInput>(&format!(
                "name = 'slice'\nkind = 'plot_line'\naccumulator = 'scalar'\n[geometry]\n{geometry}"
            ))
            .unwrap();
            TaskPreflightContext::from_existing_tasks(
                &[],
                Some(scalar_unit_evaluator()),
                Domain::rectangular(1, 0),
            )
            .unwrap()
            .validate_batch(&[task])
        };
        // Coordinates need not lie in the unit cube.
        preflight(
            "offset = [-400.0]\ndirection = [1.0]\nlinspace = { start = -500.0, stop = 500.0, count = 5 }",
        )
        .unwrap();
        for geometry in [
            "offset = [0.0, 0.0]\ndirection = [1.0, 0.0]\nlinspace = { start = 0.0, stop = 1.0, count = 5 }",
            "offset = [0.0]\ndirection = [1.0]\ndiscrete = [0]\nlinspace = { start = 0.0, stop = 1.0, count = 5 }",
        ] {
            let error = preflight(geometry).unwrap_err();
            assert!(
                matches!(error, ApiError::BadRequest(_)) && error.to_string().contains("'slice'"),
                "{error}"
            );
        }
    }
}
