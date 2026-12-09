#![allow(clippy::too_many_arguments)]

mod controller;
mod controller_output;
mod full_accumulator;
mod hyperparameter_tuning;
mod integration_campaign;
pub(crate) mod observable;
mod parameter_scan;
pub(super) mod pdf_adaptation;
pub(crate) mod sample;
mod strata;

use crate::core::{
    AccumulatorConfig, AccumulatorSourceSpec, BatchTransformConfig, EngineError, RunTask,
    RunTaskSpec, SampleStopCondition, SamplerSourceSpec, SamplingConfig,
};
use crate::evaluation::AccumulatorState;
use crate::server::panels::{
    PanelHistoryMode, PanelKind, PanelResponse, PanelSpec, PanelState, PanelUpdate, PanelWidth,
    append_panel, key_value, key_value_panel, merge_panel_state, replace_panel, sized_panel_spec,
};
use crate::stores::{TaskOutputSnapshot, TaskStageSnapshot};
use serde_json::Value as JsonValue;

const DEFAULT_HISTORY_POINT_BUDGET: usize = 256;
const EMPTY_HISTORY_CURSOR_SNAPSHOT_ID: i64 = 0;

type CurrentProjectorFn =
    dyn for<'a> Fn(&TaskPanelContext<'a>) -> Result<Option<PanelState>, EngineError> + Send + Sync;
type HistoryProjectorFn = dyn for<'a> Fn(&TaskPanelHistoryContext<'a>) -> Result<Option<PanelState>, EngineError>
    + Send
    + Sync;

pub struct TaskPanelProjector {
    spec: PanelSpec,
    current_source_policy: TaskPanelCurrentSourcePolicy,
    current: Box<CurrentProjectorFn>,
    history: Box<HistoryProjectorFn>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TaskPanelCurrentSourcePolicy {
    /// Prefer the live accumulator, then the stage snapshot, then persisted output.
    #[default]
    StageFirst,
    /// Prefer the live accumulator, then persisted output, then the stage snapshot.
    PersistedFirst,
    /// Prefer persisted output even when a live accumulator is available.
    PersistedAlways,
}

#[derive(Clone, Copy)]
pub enum TaskPanelCurrentSource<'a> {
    Runtime(&'a AccumulatorState),
    StageSnapshot(&'a TaskStageSnapshot),
    Persisted(&'a JsonValue),
    Empty,
}

impl TaskPanelCurrentSource<'_> {
    pub fn accumulator(&self) -> Option<&AccumulatorState> {
        match self {
            Self::Runtime(accumulator) => Some(accumulator),
            Self::StageSnapshot(snapshot) => Some(&snapshot.observable_state),
            Self::Persisted(_) | Self::Empty => None,
        }
    }

    pub fn persisted(&self) -> Option<&JsonValue> {
        match self {
            Self::Persisted(value) => Some(value),
            Self::Runtime(_) | Self::StageSnapshot(_) | Self::Empty => None,
        }
    }
}

pub struct TaskPanelContext<'a> {
    pub task: &'a RunTask,
    pub source: TaskPanelCurrentSource<'a>,
    pub panel_state: &'a JsonValue,
    pub run_target: Option<&'a JsonValue>,
    pub run_target_error: Option<&'a JsonValue>,
    pub completed_samples_per_second: Option<f64>,
    pub eta_seconds: Option<f64>,
    pub sampler_engine_diagnostics: Option<&'a JsonValue>,
}

impl TaskPanelContext<'_> {
    pub fn selected_value(&self, panel_id: &str) -> Option<&str> {
        self.panel_state
            .as_object()
            .and_then(|state| state.get(panel_id))
            .and_then(JsonValue::as_str)
    }
}

pub struct TaskPanelHistoryContext<'a> {
    pub snapshot: &'a TaskOutputSnapshot,
    pub decoded: std::cell::OnceCell<Result<AccumulatorState, EngineError>>,
}

pub struct TaskPanelSource {
    projectors: Vec<TaskPanelProjector>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskPanelCursor {
    pub snapshot_id: Option<i64>,
    pub downsample_level: u8,
    pub history_revision: i64,
}

impl TaskPanelProjector {
    pub fn spec(&self) -> &PanelSpec {
        &self.spec
    }

    pub fn current(&self, ctx: &TaskPanelContext<'_>) -> Result<Option<PanelState>, EngineError> {
        (self.current)(ctx)
    }

    fn current_source_policy(&self) -> TaskPanelCurrentSourcePolicy {
        self.current_source_policy
    }

    pub fn history(
        &self,
        ctx: &TaskPanelHistoryContext<'_>,
    ) -> Result<Option<PanelState>, EngineError> {
        (self.history)(ctx)
    }
}

pub fn panel_projector(
    spec: PanelSpec,
    current: impl for<'a> Fn(&TaskPanelContext<'a>) -> Result<Option<PanelState>, EngineError>
    + Send
    + Sync
    + 'static,
    history: impl for<'a> Fn(&TaskPanelHistoryContext<'a>) -> Result<Option<PanelState>, EngineError>
    + Send
    + Sync
    + 'static,
) -> TaskPanelProjector {
    panel_projector_with_source(
        spec,
        TaskPanelCurrentSourcePolicy::StageFirst,
        current,
        history,
    )
}

pub fn panel_projector_with_source(
    spec: PanelSpec,
    current_source_policy: TaskPanelCurrentSourcePolicy,
    current: impl for<'a> Fn(&TaskPanelContext<'a>) -> Result<Option<PanelState>, EngineError>
    + Send
    + Sync
    + 'static,
    history: impl for<'a> Fn(&TaskPanelHistoryContext<'a>) -> Result<Option<PanelState>, EngineError>
    + Send
    + Sync
    + 'static,
) -> TaskPanelProjector {
    TaskPanelProjector {
        spec,
        current_source_policy,
        current: Box::new(current),
        history: Box::new(history),
    }
}

fn project_current_panels(
    projectors: &[TaskPanelProjector],
    task: &RunTask,
    panel_state: &JsonValue,
    run_target: Option<&JsonValue>,
    run_target_error: Option<&JsonValue>,
    completed_samples_per_second: Option<f64>,
    eta_seconds: Option<f64>,
    sampler_engine_diagnostics: Option<&JsonValue>,
    current_accumulator: Option<&AccumulatorState>,
    latest_stage_snapshot: Option<&TaskStageSnapshot>,
    latest_persisted_snapshot: Option<&TaskOutputSnapshot>,
) -> Result<Vec<PanelState>, EngineError> {
    projectors
        .iter()
        .filter_map(|projector| {
            let source = resolve_current_source(
                task,
                current_accumulator,
                latest_stage_snapshot,
                latest_persisted_snapshot,
                projector.current_source_policy(),
            );
            projector
                .current(&TaskPanelContext {
                    task,
                    source,
                    panel_state,
                    run_target,
                    run_target_error,
                    completed_samples_per_second,
                    eta_seconds,
                    sampler_engine_diagnostics,
                })
                .transpose()
        })
        .collect()
}

fn project_history_panels(
    projectors: &[TaskPanelProjector],
    ctx: &TaskPanelHistoryContext<'_>,
) -> Result<Vec<PanelState>, EngineError> {
    projectors
        .iter()
        .filter(|projector| projector.spec.history != PanelHistoryMode::None)
        .filter_map(|projector| projector.history(ctx).transpose())
        .collect()
}

fn project_snapshot_history_panels(
    projectors: &[TaskPanelProjector],
    snapshots: &[TaskOutputSnapshot],
) -> Result<Vec<Vec<PanelState>>, EngineError> {
    snapshots
        .iter()
        .rev()
        .map(|snapshot| {
            project_history_panels(
                projectors,
                &TaskPanelHistoryContext {
                    snapshot,
                    decoded: Default::default(),
                },
            )
        })
        .collect()
}

impl RunTaskSpec {
    fn panel_projectors(
        &self,
        effective_accumulator_config: Option<AccumulatorConfig>,
    ) -> Result<Vec<TaskPanelProjector>, EngineError> {
        if matches!(self, Self::IntegrationCampaign { .. }) {
            let mut projectors = integration_campaign::projectors();
            projectors.push(task_summary_projector(effective_accumulator_config));
            return Ok(projectors);
        }
        let mut projectors = vec![task_summary_projector(effective_accumulator_config.clone())];
        projectors.extend(match self {
            Self::SetAccumulator { .. } => Vec::new(),
            Self::Sample { .. } => effective_accumulator_config
                .map(sample::projectors)
                .unwrap_or_default(),
            Self::Image {
                geometry,
                display,
                accumulator,
                ..
            } => {
                full_accumulator::image_projectors(geometry.clone(), *display, accumulator.clone())
            }
            Self::PdfAdaptationImage { geometry, .. } => {
                pdf_adaptation::projectors(geometry.clone())
            }
            Self::PdfAdaptationPlotLine { geometry, .. } => {
                pdf_adaptation::line_projectors(geometry.clone())
            }
            Self::PlotLine {
                geometry,
                display,
                accumulator,
                ..
            } => full_accumulator::line_projectors(geometry.clone(), *display, accumulator.clone()),
            Self::ParameterScan { .. } => parameter_scan::projectors(),
            Self::HyperparameterTuning { .. } => hyperparameter_tuning::projectors(),
            Self::IntegrationCampaign { .. } => integration_campaign::projectors(),
        });
        Ok(projectors)
    }
}

fn task_summary_projector(
    effective_accumulator_config: Option<AccumulatorConfig>,
) -> TaskPanelProjector {
    panel_projector(
        sized_panel_spec(
            "task_summary",
            "Task Summary",
            PanelKind::KeyValue,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        move |ctx| {
            Ok(Some(key_value_panel(
                "task_summary",
                build_task_summary_entries(ctx, effective_accumulator_config.clone()),
            )))
        },
        |_ctx| Ok(None),
    )
}

fn build_task_summary_entries(
    ctx: &TaskPanelContext<'_>,
    effective_accumulator_config: Option<AccumulatorConfig>,
) -> Vec<crate::server::panels::KeyValueEntry> {
    let task = ctx.task;
    let mut entries = vec![
        key_value("state", "State", task.state.as_str()),
        key_value("kind", "Kind", task.task.kind_str()),
        key_value(
            "cpu_hours",
            "Allocated Core-hours",
            task.cpu_seconds_including_children / 3600.0,
        ),
    ];

    if let Some(reason) = task.failure_reason.as_deref()
        && !reason.is_empty()
    {
        entries.push(key_value("failure", "Failure", reason));
    }

    match &task.task {
        RunTaskSpec::SetAccumulator { accumulator } => {
            entries.push(key_value(
                "accumulator",
                "Accumulator",
                accumulator_label(accumulator),
            ));
        }
        RunTaskSpec::Sample {
            estimator,
            stop_condition,
            sampler,
            accumulator,
            ..
        } => {
            entries.push(key_value(
                "estimator",
                "Estimator",
                serde_json::json!(estimator),
            ));
            entries.push(key_value(
                "samples",
                "Samples",
                progress_label(task.nr_completed_samples, task.task.nr_expected_samples()),
            ));
            entries.push(key_value(
                "stop_condition",
                "Stop",
                sample_stop_condition_label(stop_condition),
            ));
            entries.push(key_value(
                "sampler",
                "Sampler",
                sampler_source_label(sampler.as_ref()),
            ));
            entries.push(key_value(
                "accumulator",
                "Accumulator",
                sample_accumulator_label(accumulator.as_ref(), effective_accumulator_config),
            ));
            if let Some(rate) = ctx.completed_samples_per_second {
                entries.push(key_value(
                    "rate",
                    "Accepted Rate (last 60 s)",
                    format!("{rate:.2} samples/s"),
                ));
            }
            if let Some(eta_seconds) = ctx.eta_seconds {
                entries.push(key_value(
                    "eta",
                    "ETA",
                    format_duration_seconds(eta_seconds),
                ));
            }
            if let Some(label) =
                batch_transforms_label(task.task.batch_transforms_config().as_deref())
            {
                entries.push(key_value("batch_transforms", "Transforms", label));
            }
        }
        RunTaskSpec::Image {
            geometry,
            accumulator,
            batch_transforms,
            ..
        } => {
            entries.push(key_value(
                "points",
                "Points",
                progress_label(task.nr_completed_samples, Some(geometry.nr_points() as i64)),
            ));
            entries.push(key_value(
                "geometry",
                "Geometry",
                format!(
                    "{} x {}",
                    geometry.u_linspace.count, geometry.v_linspace.count
                ),
            ));
            entries.push(key_value(
                "accumulator",
                "Accumulator",
                plot_accumulator_label(accumulator),
            ));
            if let Some(label) = batch_transforms_label(batch_transforms.as_deref()) {
                entries.push(key_value("batch_transforms", "Transforms", label));
            }
        }
        RunTaskSpec::PdfAdaptationImage {
            geometry,
            sampler,
            batch_transforms,
        } => {
            entries.push(key_value(
                "points",
                "Points",
                progress_label(task.nr_completed_samples, Some(geometry.nr_points() as i64)),
            ));
            entries.push(key_value(
                "geometry",
                "Geometry",
                format!(
                    "{} x {}",
                    geometry.u_linspace.count, geometry.v_linspace.count
                ),
            ));
            entries.push(key_value(
                "sampler_source",
                "Sampler Source",
                source_ref_label(task.task.sample_sampler_source()),
            ));
            if let Some(label) = sampler_source_override_label(sampler.as_ref()) {
                entries.push(key_value("sampler", "Sampler", label));
            }
            if let Some(label) = batch_transforms_label(batch_transforms.as_deref()) {
                entries.push(key_value("batch_transforms", "Transforms", label));
            }
        }
        RunTaskSpec::PdfAdaptationPlotLine {
            geometry,
            sampler,
            batch_transforms,
        } => {
            entries.push(key_value(
                "points",
                "Points",
                progress_label(task.nr_completed_samples, Some(geometry.nr_points() as i64)),
            ));
            entries.push(key_value("geometry", "Geometry", geometry.linspace.count));
            entries.push(key_value(
                "sampler_source",
                "Sampler Source",
                source_ref_label(task.task.sample_sampler_source()),
            ));
            if let Some(label) = sampler_source_override_label(sampler.as_ref()) {
                entries.push(key_value("sampler", "Sampler", label));
            }
            if let Some(label) = batch_transforms_label(batch_transforms.as_deref()) {
                entries.push(key_value("batch_transforms", "Transforms", label));
            }
        }
        RunTaskSpec::PlotLine {
            geometry,
            accumulator,
            batch_transforms,
            ..
        } => {
            entries.push(key_value(
                "points",
                "Points",
                progress_label(task.nr_completed_samples, Some(geometry.nr_points() as i64)),
            ));
            entries.push(key_value("geometry", "Geometry", geometry.linspace.count));
            entries.push(key_value(
                "accumulator",
                "Accumulator",
                plot_accumulator_label(accumulator),
            ));
            if let Some(label) = batch_transforms_label(batch_transforms.as_deref()) {
                entries.push(key_value("batch_transforms", "Transforms", label));
            }
        }
        RunTaskSpec::ParameterScan {
            parameters,
            max_concurrent_runs,
            ..
        } => {
            entries.push(key_value("parameters", "Parameters", parameters.len()));
            if let Some(points) = task.task.nr_expected_samples() {
                entries.push(key_value("points", "Points", points));
            }
            entries.push(key_value(
                "max_concurrent_runs",
                "Concurrency",
                *max_concurrent_runs,
            ));
        }
        RunTaskSpec::HyperparameterTuning {
            parameters,
            max_concurrent_trials,
            ..
        } => {
            entries.push(key_value("parameters", "Parameters", parameters.len()));
            if let Some(trials) = task.task.nr_expected_samples() {
                entries.push(key_value("trials", "Trials", trials));
            }
            entries.push(key_value(
                "max_concurrent_trials",
                "Concurrency",
                *max_concurrent_trials,
            ));
        }
        RunTaskSpec::IntegrationCampaign {
            children,
            allocation,
            stop_condition,
            ..
        } => {
            entries.push(key_value("children", "Sub-runs", children.len()));
            entries.push(key_value(
                "max_active_runs",
                "Concurrency",
                allocation.max_active_runs,
            ));
            entries.push(key_value(
                "allocation_window_samples",
                "Allocation Window",
                allocation.allocation_window_samples,
            ));
            entries.push(key_value(
                "min_samples_per_child",
                "Pilot Minimum / Sub-run",
                allocation.min_samples_per_child,
            ));
            entries.push(key_value(
                "min_total_samples",
                "Minimum Total Samples",
                stop_condition.min_total_samples,
            ));
            if let Some(maximum) = stop_condition.max_total_samples {
                entries.push(key_value("max_total_samples", "Sample Cap", maximum));
            }
            if let Some(target) = stop_condition.absolute_error {
                entries.push(key_value("absolute_error", "Absolute Error Target", target));
            }
            if let Some(target) = stop_condition.relative_error {
                entries.push(key_value("relative_error", "Relative Error Target", target));
            }
        }
    }

    entries
}

fn format_duration_seconds(seconds: f64) -> String {
    let seconds = seconds.max(0.0).round() as i64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn progress_label(current: i64, total: Option<i64>) -> String {
    match total {
        Some(total) => format!("{current} / {total}"),
        None => current.to_string(),
    }
}

fn sample_stop_condition_label(stop: &SampleStopCondition) -> String {
    let mut parts = Vec::new();
    if let Some(max_samples) = stop.max_samples {
        parts.push(format!("max_samples={max_samples}"));
    }
    if let Some(value) = stop.absolute_error {
        parts.push(format!(
            "abs_error<={value}{}",
            stop.metric
                .as_ref()
                .map(|selector| format!(
                    "{:?}.{}",
                    selector.name,
                    selector
                        .component
                        .as_deref()
                        .unwrap_or("training_projection")
                ))
                .map(|label| format!(" ({label})"))
                .unwrap_or_default()
        ));
    }
    if let Some(value) = stop.relative_error {
        parts.push(format!(
            "rel_error<={value}{}",
            stop.metric
                .as_ref()
                .map(|selector| format!(
                    "{:?}.{}",
                    selector.name,
                    selector
                        .component
                        .as_deref()
                        .unwrap_or("training_projection")
                ))
                .map(|label| format!(" ({label})"))
                .unwrap_or_default()
        ));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(", ")
    }
}

fn sampler_source_label(source: Option<&SamplerSourceSpec>) -> String {
    match source {
        Some(SamplerSourceSpec::Config { config }) => sampler_config_label(config).into(),
        Some(SamplerSourceSpec::FromStage { config, from_stage }) => {
            format!("{} from {from_stage}", sampler_config_label(config))
        }
        Some(SamplerSourceSpec::FromName { from_name }) => format!("from {from_name}"),
        Some(SamplerSourceSpec::Latest(_)) | None => "latest".to_string(),
    }
}

fn sample_accumulator_label(
    source: Option<&AccumulatorSourceSpec>,
    effective: Option<AccumulatorConfig>,
) -> String {
    match source {
        Some(
            AccumulatorSourceSpec::Config { config }
            | AccumulatorSourceSpec::FromStage { config, .. },
        ) => accumulator_label(config).to_string(),
        Some(AccumulatorSourceSpec::FromName { from_name }) => format!("from {from_name}"),
        Some(AccumulatorSourceSpec::Latest(_)) | None => effective
            .as_ref()
            .map(accumulator_label)
            .unwrap_or("latest")
            .to_string(),
    }
}

fn batch_transforms_label(batch_transforms: Option<&[BatchTransformConfig]>) -> Option<String> {
    let batch_transforms = batch_transforms?;
    if batch_transforms.is_empty() {
        Some("cleared".to_string())
    } else {
        Some(
            batch_transforms
                .iter()
                .map(batch_transform_label)
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn batch_transform_label(config: &BatchTransformConfig) -> &'static str {
    match config {
        BatchTransformConfig::UnitBall { .. } => "unit_ball",
        BatchTransformConfig::Spherical { .. } => "spherical",
        BatchTransformConfig::ProcessBatchTransform { .. } => "process_batch_transform",
    }
}

fn source_ref_label(source: Option<crate::core::SourceRefSpec>) -> String {
    match source {
        Some(crate::core::SourceRefSpec::Latest) => "latest".to_string(),
        Some(crate::core::SourceRefSpec::FromName(name)) => format!("from {name}"),
        None => "-".to_string(),
    }
}

fn sampler_source_override_label(source: Option<&SamplerSourceSpec>) -> Option<String> {
    match source {
        Some(SamplerSourceSpec::Config { config }) => {
            Some(sampler_config_label(config).to_string())
        }
        _ => None,
    }
}

fn sampler_config_label(config: &SamplingConfig) -> &'static str {
    match config {
        SamplingConfig {
            sampler: crate::core::SamplerConfig::NaiveMonteCarlo { .. },
            ..
        } => "naive_monte_carlo",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::RasterPlane { .. },
            ..
        } => "raster_plane",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::RasterLine { .. },
            ..
        } => "raster_line",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::PdfAdaptationRasterPlane { .. },
            ..
        } => "pdf_adaptation_raster_plane",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::PdfAdaptationRasterLine { .. },
            ..
        } => "pdf_adaptation_raster_line",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::HavanaTraining { .. },
            ..
        } => "havana_training",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::HavanaInference { .. },
            ..
        } => "havana_inference",
        SamplingConfig {
            sampler: crate::core::SamplerConfig::ProcessSampler { .. },
            ..
        } => "process_sampler",
    }
}

fn accumulator_label(config: &AccumulatorConfig) -> &'static str {
    if *config == AccumulatorConfig::scalar() {
        "scalar (one vector component)"
    } else {
        config.kind_str()
    }
}

fn plot_accumulator_label(kind: &crate::core::PlotAccumulatorKind) -> &'static str {
    match kind {
        crate::core::PlotAccumulatorKind::Scalar => "scalar",
        crate::core::PlotAccumulatorKind::Vector => "complex",
        crate::core::PlotAccumulatorKind::Components(_) => "named components",
    }
}

impl TaskPanelSource {
    pub fn for_campaign(
        workers: &[crate::core::RegisteredNode],
        publishing_core_hours: std::collections::BTreeMap<i32, f64>,
        child_targets: std::collections::BTreeMap<i32, crate::core::target::RunTarget>,
    ) -> Self {
        let mut projectors = integration_campaign::projectors_for_workers(
            workers,
            publishing_core_hours,
            child_targets,
        );
        projectors.push(task_summary_projector(None));
        Self { projectors }
    }

    pub fn new(
        task_spec: &RunTaskSpec,
        effective_accumulator_config: Option<AccumulatorConfig>,
    ) -> Result<Self, EngineError> {
        Ok(Self {
            projectors: task_spec.panel_projectors(effective_accumulator_config)?,
        })
    }

    pub fn panel_specs(&self) -> Vec<PanelSpec> {
        self.projectors
            .iter()
            .map(|projector| projector.spec().clone())
            .collect()
    }

    pub fn available_sections(&self, has_strata: bool) -> Vec<&'static str> {
        ["result", "observables", "strata", "diagnostics", "summary"]
            .into_iter()
            .filter(|section| {
                (*section != "strata" || has_strata)
                    && self.projectors.iter().any(|p| {
                        !matches!(p.spec.kind, PanelKind::Progress)
                            && task_panel_section(&p.spec.panel_id) == *section
                    })
            })
            .collect()
    }

    pub fn select_section(mut self, section: Option<&str>, history_only: bool) -> Self {
        self.projectors.retain(|projector| {
            if history_only && projector.spec.history == PanelHistoryMode::None {
                return false;
            }
            let Some(section) = section else {
                return true;
            };
            if matches!(projector.spec.kind, PanelKind::Progress) {
                return section != "summary";
            }
            task_panel_section(&projector.spec.panel_id) == section
        });
        self
    }

    pub fn needs_history(&self) -> bool {
        self.projectors
            .iter()
            .any(|projector| projector.spec().history != PanelHistoryMode::None)
    }

    pub fn build_response(
        &self,
        source_id: String,
        requested_cursor: TaskPanelCursor,
        task: &RunTask,
        panel_state: &JsonValue,
        run_target: Option<&JsonValue>,
        run_target_error: Option<&JsonValue>,
        completed_samples_per_second: Option<f64>,
        eta_seconds: Option<f64>,
        sampler_engine_diagnostics: Option<&JsonValue>,
        current_accumulator: Option<&AccumulatorState>,
        latest_stage_snapshot: Option<&TaskStageSnapshot>,
        latest_persisted_snapshot: Option<&TaskOutputSnapshot>,
        full_history_snapshots: &[TaskOutputSnapshot],
        delta_history_snapshots: &[TaskOutputSnapshot],
    ) -> Result<PanelResponse, EngineError> {
        let current_panels = project_current_panels(
            &self.projectors,
            task,
            panel_state,
            run_target,
            run_target_error,
            completed_samples_per_second,
            eta_seconds,
            sampler_engine_diagnostics,
            current_accumulator,
            latest_stage_snapshot,
            latest_persisted_snapshot,
        )?;
        let panels = self.panel_specs();
        let (updates, target_level) = if requested_cursor.snapshot_id.is_some() {
            let delta_history_panels =
                project_snapshot_history_panels(&self.projectors, delta_history_snapshots)?;
            let mut updates = incremental_updates(&panels, current_panels, delta_history_panels);
            downsample_append_updates(&panels, &mut updates, requested_cursor.downsample_level);
            (updates, requested_cursor.downsample_level)
        } else {
            let full_history_panels =
                project_snapshot_history_panels(&self.projectors, full_history_snapshots)?;
            compacted_full_updates(&panels, current_panels, full_history_panels)
        };
        let cursor_snapshot_id = latest_persisted_snapshot
            .and_then(|snapshot| snapshot.id.parse::<i64>().ok())
            .or(requested_cursor.snapshot_id)
            .or_else(|| {
                self.needs_history()
                    .then_some(EMPTY_HISTORY_CURSOR_SNAPSHOT_ID)
            });
        let cursor = format_cursor(TaskPanelCursor {
            snapshot_id: cursor_snapshot_id,
            downsample_level: target_level,
            history_revision: requested_cursor.history_revision,
        });

        Ok(PanelResponse::new(
            source_id,
            cursor,
            if requested_cursor.snapshot_id.is_some() {
                Vec::new()
            } else {
                panels
            },
            updates,
            if should_poll_task_output(task.state) {
                Some(super::resources::polling::task_ms(
                    "result",
                    matches!(task.task, RunTaskSpec::IntegrationCampaign { .. }),
                    false,
                ))
            } else {
                None
            },
        ))
    }
}

fn task_panel_section(panel_id: &str) -> &'static str {
    match panel_id {
        "task_summary" => "summary",
        "gammaloop_histogram_bundle" | "campaign_histograms" | "discrete_projection_bundle" => {
            "observables"
        }
        "strata" | "stratum_results" => "strata",
        "gammaloop_evaluation_diagnostics"
        | "gammaloop_evaluation_timing"
        | "max_weight_points"
        | "max_weight_summary" => "diagnostics",
        _ => "result",
    }
}

fn should_poll_task_output(state: crate::core::RunTaskState) -> bool {
    matches!(
        state,
        crate::core::RunTaskState::Pending | crate::core::RunTaskState::Active
    )
}

fn resolve_current_source<'a>(
    task: &RunTask,
    current_accumulator: Option<&'a AccumulatorState>,
    latest_stage_snapshot: Option<&'a TaskStageSnapshot>,
    latest_persisted_snapshot: Option<&'a TaskOutputSnapshot>,
    policy: TaskPanelCurrentSourcePolicy,
) -> TaskPanelCurrentSource<'a> {
    if policy == TaskPanelCurrentSourcePolicy::PersistedAlways
        && let Some(snapshot) = latest_persisted_snapshot
    {
        return TaskPanelCurrentSource::Persisted(&snapshot.persisted_output);
    }
    if matches!(task.state, crate::core::RunTaskState::Active)
        && let Some(accumulator) = current_accumulator
    {
        return TaskPanelCurrentSource::Runtime(accumulator);
    }
    match policy {
        TaskPanelCurrentSourcePolicy::StageFirst => {
            if let Some(snapshot) = latest_stage_snapshot {
                return TaskPanelCurrentSource::StageSnapshot(snapshot);
            }
            if let Some(snapshot) = latest_persisted_snapshot {
                return TaskPanelCurrentSource::Persisted(&snapshot.persisted_output);
            }
        }
        TaskPanelCurrentSourcePolicy::PersistedFirst
        | TaskPanelCurrentSourcePolicy::PersistedAlways => {
            if let Some(snapshot) = latest_persisted_snapshot {
                return TaskPanelCurrentSource::Persisted(&snapshot.persisted_output);
            }
            if let Some(snapshot) = latest_stage_snapshot {
                return TaskPanelCurrentSource::StageSnapshot(snapshot);
            }
        }
    }
    TaskPanelCurrentSource::Empty
}

fn full_updates(
    specs: &[PanelSpec],
    current_panels: Vec<PanelState>,
    history_panels: Vec<Vec<PanelState>>,
) -> Vec<PanelUpdate> {
    let mut state_by_id = panel_state_map(current_panels);
    for panels in history_panels {
        for panel in panels {
            let panel_id = panel.panel_id().to_string();
            if history_mode_for(specs, &panel_id) != PanelHistoryMode::Append {
                continue;
            }
            if let Some(existing) = state_by_id.get_mut(&panel_id) {
                merge_panel_state(existing, panel);
            } else {
                state_by_id.insert(panel_id, panel);
            }
        }
    }
    state_by_id.into_values().map(replace_panel).collect()
}

fn compacted_full_updates(
    specs: &[PanelSpec],
    current_panels: Vec<PanelState>,
    history_panels: Vec<Vec<PanelState>>,
) -> (Vec<PanelUpdate>, u8) {
    let mut updates = full_updates(specs, current_panels, history_panels);
    let level = target_downsample_level(specs, &updates);
    downsample_append_updates(specs, &mut updates, level);
    (updates, level)
}

fn incremental_updates(
    specs: &[PanelSpec],
    current_panels: Vec<PanelState>,
    history_panels: Vec<Vec<PanelState>>,
) -> Vec<PanelUpdate> {
    let mut updates = current_panels
        .iter()
        .filter(|panel| history_mode_for(specs, panel.panel_id()) == PanelHistoryMode::None)
        .cloned()
        .map(replace_panel)
        .collect::<Vec<_>>();

    let mut delta_by_id = std::collections::BTreeMap::new();
    for panel in current_panels {
        let panel_id = panel.panel_id().to_string();
        if history_mode_for(specs, &panel_id) != PanelHistoryMode::Append {
            continue;
        }
        if let Some(existing) = delta_by_id.get_mut(&panel_id) {
            merge_panel_state(existing, panel);
        } else {
            delta_by_id.insert(panel_id, panel);
        }
    }
    for panels in history_panels {
        for panel in panels {
            let panel_id = panel.panel_id().to_string();
            if history_mode_for(specs, &panel_id) != PanelHistoryMode::Append {
                continue;
            }
            if let Some(existing) = delta_by_id.get_mut(&panel_id) {
                merge_panel_state(existing, panel);
            } else {
                delta_by_id.insert(panel_id, panel);
            }
        }
    }
    updates.extend(delta_by_id.into_values().map(append_panel));
    updates
}

fn downsample_append_updates(specs: &[PanelSpec], updates: &mut [PanelUpdate], level: u8) {
    if level == 0 {
        return;
    }
    for update in updates {
        if history_mode_for(specs, update.panel.panel_id()) == PanelHistoryMode::Append {
            downsample_panel_state(&mut update.panel, level);
        }
    }
}

fn panel_state_map(panels: Vec<PanelState>) -> std::collections::BTreeMap<String, PanelState> {
    panels
        .into_iter()
        .map(|panel| (panel.panel_id().to_string(), panel))
        .collect()
}

fn history_mode_for(specs: &[PanelSpec], panel_id: &str) -> PanelHistoryMode {
    specs
        .iter()
        .find(|spec| spec.panel_id == panel_id)
        .map(|spec| spec.history.clone())
        .unwrap_or(PanelHistoryMode::None)
}

fn target_downsample_level(specs: &[PanelSpec], updates: &[PanelUpdate]) -> u8 {
    updates
        .iter()
        .filter(|update| {
            history_mode_for(specs, update.panel.panel_id()) == PanelHistoryMode::Append
        })
        .filter_map(|update| history_point_count(&update.panel))
        .map(required_downsample_level)
        .max()
        .unwrap_or(0)
}

fn required_downsample_level(point_count: usize) -> u8 {
    let mut level = 0u8;
    let mut visible_points = point_count;
    while visible_points > DEFAULT_HISTORY_POINT_BUDGET {
        level = level.saturating_add(1);
        visible_points = visible_points.div_ceil(2);
    }
    level
}

fn history_point_count(panel: &PanelState) -> Option<usize> {
    match panel {
        PanelState::Strata { frames, .. } => Some(frames.len()),
        PanelState::ScalarTimeseries { points, .. } => Some(points.len()),
        PanelState::MultiTimeseries { series, .. } => Some(
            series
                .iter()
                .map(|item| item.points.len())
                .max()
                .unwrap_or(0),
        ),
        _ => None,
    }
}

fn downsample_panel_state(panel: &mut PanelState, level: u8) {
    if level == 0 {
        return;
    }
    let stride = 1usize << level;
    match panel {
        PanelState::Strata { frames, .. } => {
            let last = frames.last().cloned();
            *frames = frames.iter().step_by(stride).cloned().collect();
            if let Some(last) = last
                && frames.last().is_none_or(|f| f.samples != last.samples)
            {
                frames.push(last);
            }
        }
        PanelState::ScalarTimeseries { points, .. } => {
            *points = downsample_points(points, stride);
        }
        PanelState::MultiTimeseries { series, .. } => {
            for item in series {
                item.points = downsample_points(&item.points, stride);
            }
        }
        _ => {}
    }
}

fn downsample_points(
    points: &[crate::server::panels::PlotPoint],
    stride: usize,
) -> Vec<crate::server::panels::PlotPoint> {
    if stride <= 1 || points.len() <= DEFAULT_HISTORY_POINT_BUDGET {
        return points.to_vec();
    }

    let mut compacted = points
        .iter()
        .enumerate()
        .filter(|(index, _)| index % stride == 0)
        .map(|(_, point)| point.clone())
        .collect::<Vec<_>>();

    if let Some(last) = points.last() {
        let needs_last = compacted
            .last()
            .is_none_or(|point| point.x != last.x || point.y != last.y);
        if needs_last {
            compacted.push(last.clone());
        }
    }
    compacted
}

pub fn parse_cursor(cursor: Option<&str>) -> Result<TaskPanelCursor, String> {
    let Some(cursor) = cursor else {
        return Ok(TaskPanelCursor::default());
    };
    let mut parts = cursor.split(':');
    let snapshot_id = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("invalid after_cursor={cursor:?}"))?
        .parse::<i64>()
        .map_err(|_| format!("invalid after_cursor={cursor:?}"))?;
    let downsample_level = match parts.next() {
        Some(value) if !value.is_empty() => value
            .parse::<u8>()
            .map_err(|_| format!("invalid after_cursor={cursor:?}"))?,
        _ => 0,
    };
    let history_revision = parts
        .next()
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|_| format!("invalid after_cursor={cursor:?}"))
        })
        .transpose()?
        .unwrap_or(0);
    if parts.next().is_some() || history_revision < 0 {
        return Err(format!("invalid after_cursor={cursor:?}"));
    }
    Ok(TaskPanelCursor {
        snapshot_id: Some(snapshot_id),
        downsample_level,
        history_revision,
    })
}

fn format_cursor(cursor: TaskPanelCursor) -> Option<String> {
    cursor.snapshot_id.map(|snapshot_id| {
        format!(
            "{snapshot_id}:{}:{}",
            cursor.downsample_level, cursor.history_revision
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{AccumulatorConfig, RunTaskInput, RunTaskState, canonical_task_toml};
    use crate::evaluation::{AccumulatorState, FullVectorAccumulatorState};
    use crate::server::panels::{
        PanelKind, PanelUpdateMode, PlotPoint, panel_spec, scalar_timeseries_panel,
    };
    use chrono::Utc;

    fn inherited_vector_sample_task() -> RunTaskSpec {
        RunTaskSpec::Sample {
            estimator: crate::core::Estimator::Pooled,
            publish_result: true,
            stop_condition: crate::core::SampleStopCondition {
                max_samples: Some(10),
                ..crate::core::SampleStopCondition::default()
            },
            measurement: None,
            evaluator: None,
            sampler: None,
            accumulator: None,
            queue_tuning: None,
            checkpoint: Default::default(),
            batch_transforms: None,
        }
    }

    fn run_task_with_state(task: RunTaskSpec, state: RunTaskState) -> RunTask {
        let name = "plot_line-1".to_string();
        RunTask {
            performance_generation: 0,
            id: 1,
            run_id: 1,
            name: name.clone(),
            sequence_nr: 1,
            task: task.clone(),
            spawned_from_snapshot_id: None,
            state,
            nr_produced_samples: 3,
            nr_completed_samples: 3,
            nr_produced_samples_including_children: 3,
            nr_completed_samples_including_children: 3,
            cpu_seconds: 0.0,
            cpu_seconds_including_children: 0.0,
            failure_reason: None,
            started_at: None,
            completed_at: None,
            failed_at: None,
            created_at: Utc::now(),
            task_toml: canonical_task_toml(&RunTaskInput {
                name: Some(name),
                task,
            })
            .expect("task toml"),
            measurement_output: None,
            controller_output: None,
        }
    }

    fn run_task(task: RunTaskSpec) -> RunTask {
        run_task_with_state(task, RunTaskState::Active)
    }

    fn vector_observable() -> AccumulatorState {
        AccumulatorState::FullVector(FullVectorAccumulatorState {
            components: vec!["real".to_string(), "imag".to_string()],
            values_row_major: vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0],
        })
    }

    #[test]
    fn available_sections_follow_projectors_and_stratum_output() {
        let source = TaskPanelSource::new(
            &inherited_vector_sample_task(),
            Some(AccumulatorConfig::scalar()),
        )
        .unwrap();
        assert_eq!(
            source.available_sections(false),
            vec!["result", "diagnostics", "summary"]
        );
        assert_eq!(
            source.available_sections(true),
            vec!["result", "strata", "diagnostics", "summary"]
        );
        let source = TaskPanelSource::for_campaign(&[], Default::default(), Default::default());
        assert_eq!(
            source.available_sections(true),
            vec!["result", "observables", "summary"]
        );
    }

    #[test]
    fn campaign_child_table_adds_matching_pulls_without_misaligning_other_columns() {
        let mut task = run_task(RunTaskSpec::IntegrationCampaign {
            children: vec![],
            measurement: Default::default(),
            stop_condition: Default::default(),
            allocation: Default::default(),
        });
        let children = [2, 3].into_iter().map(|id| serde_json::json!({
            "name": format!("child-{id}"), "coefficient": -3.0,
            "child_run_id": id, "status": "failed", "selected": false,
            "measurement": {"status":"completed", "results": [
                {"name":"mean", "estimator":"pooled", "component":"real", "value":1.3, "uncertainty":0.3, "sample_count":10},
                {"name":"mean", "estimator":"pooled", "component":"imag", "value":-0.5, "uncertainty":0.2, "sample_count":10}
            ]}
        })).collect::<Vec<_>>();
        task.controller_output = Some(
            serde_json::from_value(serde_json::json!({
                "completed_children":0, "running_children":0, "total_children":2,
                "total_samples":20, "selected_child_run_ids":[], "max_active_runs":2,
                "sampler_workers":0, "evaluator_workers":0, "worker_capacity":0,
                "draining":false, "children":children
            }))
            .unwrap(),
        );
        let target = crate::core::target::RunTarget::parse(
            Some(&serde_json::json!({"components":{"real":0.3,"imag":-0.9}})),
            Some(&serde_json::json!({"real":0.4})),
        )
        .unwrap()
        .unwrap();
        let source = TaskPanelSource::for_campaign(&[], Default::default(), [(2, target)].into());
        let empty = serde_json::json!({});
        let ctx = TaskPanelContext {
            task: &task,
            source: TaskPanelCurrentSource::Empty,
            panel_state: &empty,
            run_target: None,
            run_target_error: None,
            completed_samples_per_second: None,
            eta_seconds: None,
            sampler_engine_diagnostics: None,
        };
        let panel = source
            .projectors
            .iter()
            .find(|p| p.spec().panel_id == "campaign_children")
            .unwrap()
            .current(&ctx)
            .unwrap()
            .unwrap();
        let PanelState::Table {
            columns,
            rows,
            payload,
            ..
        } = panel
        else {
            panic!("expected table")
        };
        for name in ["real pull (σ)", "imag pull (σ)"] {
            let index = columns.iter().position(|c| c == name).unwrap();
            assert!((rows[0][index].as_f64().unwrap() - 2.0).abs() < 1e-12);
            assert!(rows[1][index].is_null());
        }
        assert!(rows.iter().all(|r| r.len() == columns.len()));
        assert_eq!(columns.last().unwrap(), "coeff");
        assert_eq!(rows[0].last().unwrap(), &serde_json::json!(-3.0));
        let payload = payload.unwrap();
        assert_eq!(
            payload["column_formats"]["real pull (σ)"],
            "comparison_decimal"
        );
        assert!(
            payload["absolute_components"]["columns"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| !c.as_str().unwrap().contains("pull"))
        );
    }

    #[test]
    fn campaign_combined_result_compares_real_and_imaginary_targets() {
        let mut task = run_task(RunTaskSpec::IntegrationCampaign {
            children: vec![],
            measurement: Default::default(),
            stop_condition: Default::default(),
            allocation: Default::default(),
        });
        task.controller_output = Some(serde_json::from_value(serde_json::json!({
            "completed_children": 2, "running_children": 0, "total_children": 2,
            "total_samples": 100, "selected_child_run_ids": [],
            "max_active_runs": 2, "sampler_workers": 2, "evaluator_workers": 4, "worker_capacity": 2, "draining": false, "children": [],
            "combined_measurement": {"status": "completed", "results": [
                {"name": "mean","estimator":"pooled","pooled":null, "component": "real", "value": 1.5, "uncertainty": 0.1, "sample_count": 100},
                {"name": "mean","estimator":"pooled","pooled":null, "component": "imag", "value": -0.5, "uncertainty": 0.2, "sample_count": 100}
            ]}
        })).unwrap());
        let target =
            serde_json::json!({"kind": "vector", "components": {"real": 1.4, "imag": -0.7}});
        let target_error = serde_json::json!({"real": 0.1});
        let panel_state = serde_json::json!({});
        let ctx = TaskPanelContext {
            task: &task,
            source: TaskPanelCurrentSource::Empty,
            panel_state: &panel_state,
            run_target: Some(&target),
            run_target_error: Some(&target_error),
            completed_samples_per_second: None,
            eta_seconds: None,
            sampler_engine_diagnostics: None,
        };
        let panel = integration_campaign::projectors()
            .into_iter()
            .find(|projector| projector.spec().panel_id == "campaign_combined_result")
            .unwrap()
            .current(&ctx)
            .unwrap()
            .unwrap();
        let PanelState::KeyValue { entries, .. } = panel else {
            panic!("expected result entries");
        };
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.key != "coverage")
                .take(4)
                .map(|entry| entry.label.as_str())
                .collect::<Vec<_>>(),
            ["Real", "Imag", "Real vs Target", "Imag vs Target"]
        );
        assert_eq!(
            entries
                .iter()
                .find(|e| e.key == "worker_capacity")
                .unwrap()
                .value,
            2
        );
        assert_eq!(entries[0].label, "Partial result");
        let real = &entries
            .iter()
            .find(|e| e.label == "Real vs Target")
            .unwrap()
            .value;
        let imag = &entries
            .iter()
            .find(|e| e.label == "Imag vs Target")
            .unwrap()
            .value;
        assert_eq!(real["target"], 1.4);
        assert_eq!(imag["target"], -0.7);
        assert!((real["delta_sigma"].as_f64().unwrap() - 1.0 / 2.0_f64.sqrt()).abs() < 1e-12);
        assert!((imag["delta_sigma"].as_f64().unwrap() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn campaign_observables_support_uploaded_comparisons() {
        let persisted = serde_json::json!({"observables": {
            "histograms": {"energy": {
                "title": "Energy", "phase": "real", "sample_count": 100,
                "bins": [{"start": 0.0, "stop": 1.0, "value": 2.0, "error": 0.2}]
            }},
            "omitted_incompatible_histograms": ["momentum"]
        }});
        let panel_state = serde_json::json!({});
        for state in [RunTaskState::Active, RunTaskState::Completed] {
            let task = run_task_with_state(
                RunTaskSpec::IntegrationCampaign {
                    children: vec![],
                    measurement: Default::default(),
                    stop_condition: Default::default(),
                    allocation: Default::default(),
                },
                state,
            );
            let panel = integration_campaign::projectors()
                .into_iter()
                .find(|projector| projector.spec().panel_id == "campaign_histograms")
                .unwrap()
                .current(&TaskPanelContext {
                    task: &task,
                    source: TaskPanelCurrentSource::Persisted(&persisted),
                    panel_state: &panel_state,
                    run_target: None,
                    run_target_error: None,
                    completed_samples_per_second: None,
                    eta_seconds: None,
                    sampler_engine_diagnostics: None,
                })
                .unwrap()
                .unwrap();
            let PanelState::Table {
                payload: Some(payload),
                ..
            } = panel
            else {
                panic!("expected combined observables");
            };
            assert_eq!(payload["actions"]["upload_bundle"], true);
            assert_eq!(payload["expands_to"]["kind"], "histogram");
            assert_eq!(
                payload["histograms"],
                persisted["observables"]["histograms"]
            );
            assert_eq!(
                payload["omitted_incompatible_histograms"],
                serde_json::json!(["momentum"])
            );
        }
    }

    #[test]
    fn campaign_layout_places_summary_after_sub_runs_and_observables() {
        let task = RunTaskSpec::IntegrationCampaign {
            children: vec![],
            measurement: Default::default(),
            stop_condition: Default::default(),
            allocation: Default::default(),
        };
        let source = TaskPanelSource::new(&task, None).unwrap();
        let specs = source
            .projectors
            .iter()
            .map(TaskPanelProjector::spec)
            .collect::<Vec<_>>();
        assert_eq!(
            specs
                .iter()
                .map(|spec| spec.label.as_str())
                .collect::<Vec<_>>(),
            [
                "Campaign Progress",
                "Result",
                "Campaign component means",
                "Campaign RSD",
                "Campaign training ESS (sample-weighted)",
                "Campaign Sub-runs",
                "Combined Observables",
                "Task Summary"
            ]
        );
        assert!(matches!(specs[0].width, PanelWidth::Half));
        assert!(matches!(specs[1].width, PanelWidth::Full));
        assert!(
            specs[2..]
                .iter()
                .all(|spec| matches!(spec.width, PanelWidth::Full))
        );
    }

    #[test]
    fn persisted_always_selects_live_derived_result_over_parent_accumulator() {
        let task = run_task(inherited_vector_sample_task());
        let accumulator = AccumulatorState::empty();
        let snapshot = TaskOutputSnapshot {
            sampler_uptime_ms: None,
            id: "9".to_string(),
            run_id: 1,
            task_id: "1".to_string(),
            persisted_output: serde_json::json!({"metrics": []}),
            created_at: None,
        };

        let source = resolve_current_source(
            &task,
            Some(&accumulator),
            None,
            Some(&snapshot),
            TaskPanelCurrentSourcePolicy::PersistedAlways,
        );
        assert!(matches!(source, TaskPanelCurrentSource::Persisted(_)));
    }

    #[test]
    fn persisted_first_uses_saved_output_after_task_completion() {
        let task = run_task_with_state(inherited_vector_sample_task(), RunTaskState::Completed);
        let stage = TaskStageSnapshot {
            id: "8".to_string(),
            run_id: 1,
            task_id: "1".to_string(),
            observable_state: AccumulatorState::empty(),
            created_at: None,
        };
        let persisted = TaskOutputSnapshot {
            sampler_uptime_ms: None,
            id: "9".to_string(),
            run_id: 1,
            task_id: "1".to_string(),
            persisted_output: serde_json::json!({"estimate": {"mean": 2.0}}),
            created_at: None,
        };
        for stage in [None, Some(&stage)] {
            let source = resolve_current_source(
                &task,
                None,
                stage,
                Some(&persisted),
                TaskPanelCurrentSourcePolicy::PersistedFirst,
            );
            assert_eq!(source.persisted(), Some(&persisted.persisted_output));
        }
    }

    #[test]
    fn pdf_responses_include_saved_plots_while_active_and_after_completion() {
        use crate::core::{LineRasterGeometry, Linspace, PlaneRasterGeometry};

        let tasks = [
            RunTaskSpec::PdfAdaptationImage {
                geometry: PlaneRasterGeometry {
                    offset: vec![0.0, 0.0],
                    u_vector: vec![1.0, 0.0],
                    v_vector: vec![0.0, 1.0],
                    u_linspace: Linspace {
                        start: 0.0,
                        stop: 1.0,
                        count: 2,
                    },
                    v_linspace: Linspace {
                        start: 0.0,
                        stop: 1.0,
                        count: 2,
                    },
                    discrete: vec![],
                },
                sampler: None,
                batch_transforms: None,
            },
            RunTaskSpec::PdfAdaptationPlotLine {
                geometry: LineRasterGeometry {
                    offset: vec![0.0],
                    direction: vec![1.0],
                    linspace: Linspace {
                        start: 0.0,
                        stop: 1.0,
                        count: 4,
                    },
                    discrete: vec![],
                },
                sampler: None,
                batch_transforms: None,
            },
        ];
        let accumulator = AccumulatorState::empty();
        let stage = TaskStageSnapshot {
            id: "8".to_string(),
            run_id: 1,
            task_id: "1".to_string(),
            observable_state: AccumulatorState::empty(),
            created_at: None,
        };
        let persisted = TaskOutputSnapshot {
            sampler_uptime_ms: None,
            id: "9".to_string(),
            run_id: 1,
            task_id: "1".to_string(),
            persisted_output: serde_json::json!({
                "processed": 4,
                "integrand_values": [-1.0, 2.0, -3.0, 4.0],
                "pdf_values": [1.0, 2.0, 3.0, 4.0],
            }),
            created_at: None,
        };
        for task in tasks {
            let source = TaskPanelSource::new(&task, None).expect("PDF panel source");
            assert_eq!(source.available_sections(true), vec!["result", "summary"]);
            for state in [RunTaskState::Active, RunTaskState::Completed] {
                let mut run_task = run_task_with_state(task.clone(), state);
                run_task.nr_produced_samples = 4;
                run_task.nr_completed_samples = 4;
                for cursor in [
                    TaskPanelCursor::default(),
                    parse_cursor(Some("9:0")).unwrap(),
                ] {
                    let response = source
                        .build_response(
                            "run:1:task:1".to_string(),
                            cursor,
                            &run_task,
                            &serde_json::json!({}),
                            None,
                            None,
                            None,
                            None,
                            None,
                            (state == RunTaskState::Active).then_some(&accumulator),
                            (state == RunTaskState::Completed).then_some(&stage),
                            Some(&persisted),
                            &[],
                            &[],
                        )
                        .expect("PDF panel response");
                    for descriptor in source.panel_specs() {
                        if matches!(
                            descriptor.kind,
                            PanelKind::Select | PanelKind::PdfComparison
                        ) {
                            continue;
                        }
                        assert!(
                            response
                                .updates
                                .iter()
                                .any(|update| { update.panel.panel_id() == descriptor.panel_id }),
                            "missing {} for {state:?}",
                            descriptor.panel_id
                        );
                    }
                    let comparison = response
                        .updates
                        .iter()
                        .find(|update| update.panel.panel_id() == "pdf_comparison")
                        .expect("shared PDF panel");
                    let PanelState::PdfComparison { data, .. } = &comparison.panel else {
                        panic!("expected PDF comparison")
                    };
                    assert_eq!(data["pdf_values"], serde_json::json!([1.0, 2.0, 3.0, 4.0]));
                }
            }
        }
    }

    #[test]
    fn gammaloop_sample_uses_imag_panel() {
        let task = inherited_vector_sample_task();
        let descriptors = TaskPanelSource::new(&task, Some(AccumulatorConfig::Gammaloop))
            .expect("panel source")
            .panel_specs();
        assert!(
            descriptors
                .iter()
                .any(|panel| panel.panel_id == "imag_estimate_history")
        );
    }

    #[test]
    fn pending_sample_without_effective_accumulator_still_has_summary_panel() {
        let task = inherited_vector_sample_task();
        let descriptors = TaskPanelSource::new(&task, None)
            .expect("panel source")
            .panel_specs();

        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].panel_id, "task_summary");
    }

    #[test]
    fn task_panel_cursor_round_trips_downsample_level() {
        let cursor = parse_cursor(Some("42:3")).expect("cursor should parse");
        assert_eq!(
            cursor,
            TaskPanelCursor {
                snapshot_id: Some(42),
                downsample_level: 3,
                history_revision: 0,
            }
        );
    }

    #[test]
    fn compacted_full_updates_replace_large_append_history_with_downsampled_series() {
        let specs = vec![panel_spec(
            "history",
            "History",
            PanelKind::ScalarTimeseries,
            PanelHistoryMode::Append,
        )];
        let history = (0..300)
            .map(|index| {
                vec![scalar_timeseries_panel(
                    "history",
                    vec![PlotPoint {
                        x: index as f64,
                        y: index as f64,
                        ..Default::default()
                    }],
                )]
            })
            .collect::<Vec<_>>();

        let (updates, level) = compacted_full_updates(&specs, Vec::new(), history);
        let [update] = updates.as_slice() else {
            panic!("expected one update");
        };
        assert!(level > 0);
        assert!(matches!(update.mode, PanelUpdateMode::Replace));
        let PanelState::ScalarTimeseries { points, .. } = &update.panel else {
            panic!("expected scalar history panel");
        };
        assert!(points.len() <= DEFAULT_HISTORY_POINT_BUDGET);
        assert_eq!(points.last().map(|point| point.x), Some(299.0));
    }

    #[test]
    fn build_response_emits_non_null_cursor_for_append_history_without_persisted_snapshots() {
        let task = inherited_vector_sample_task();
        let run_task = run_task(task.clone());
        let accumulator = vector_observable();
        let source = TaskPanelSource::new(
            &task,
            Some(AccumulatorConfig::FullVector {
                components: vec!["real".to_string(), "imag".to_string()],
            }),
        )
        .expect("panel source");

        let response = source
            .build_response(
                "run:1:task:1".to_string(),
                TaskPanelCursor::default(),
                &run_task,
                &JsonValue::Object(Default::default()),
                None,
                None,
                None,
                None,
                None,
                Some(&accumulator),
                None,
                None,
                &[],
                &[],
            )
            .expect("build response");

        assert_eq!(response.cursor.as_deref(), Some("0:0:0"));
    }

    #[test]
    fn build_response_keeps_polling_pending_tasks() {
        let task = inherited_vector_sample_task();
        let run_task = run_task_with_state(task.clone(), RunTaskState::Pending);
        let source = TaskPanelSource::new(
            &task,
            Some(AccumulatorConfig::FullVector {
                components: vec!["real".to_string(), "imag".to_string()],
            }),
        )
        .expect("panel source");

        let response = source
            .build_response(
                "run:1:task:1".to_string(),
                TaskPanelCursor::default(),
                &run_task,
                &JsonValue::Object(Default::default()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                &[],
            )
            .expect("build response");

        assert_eq!(response.poll_after_ms, Some(10000));
    }

    #[test]
    fn build_response_stops_polling_completed_tasks() {
        let task = inherited_vector_sample_task();
        let run_task = run_task_with_state(task.clone(), RunTaskState::Completed);
        let source = TaskPanelSource::new(
            &task,
            Some(AccumulatorConfig::FullVector {
                components: vec!["real".to_string(), "imag".to_string()],
            }),
        )
        .expect("panel source");

        let response = source
            .build_response(
                "run:1:task:1".to_string(),
                TaskPanelCursor::default(),
                &run_task,
                &JsonValue::Object(Default::default()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                &[],
            )
            .expect("build response");

        assert_eq!(response.poll_after_ms, None);
    }
}
