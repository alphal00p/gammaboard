//! Sampler task executor orchestration.
#![allow(clippy::too_many_arguments)]
//!
//! This module owns one active sampler task at a time:
//! - restore/build the sampler and accumulator for that task
//! - enqueue latent batches
//! - fetch completed batches and pass training weights back into the sampler
//! - merge completed batch observables into the current accumulator state
//! - persist lightweight UI sync snapshots and full resume checkpoints

#[cfg(test)]
#[path = "sampler_generation_tests.rs"]
mod generation_tests;

use super::ready_task::ReadyTask;
use crate::core::checkpoint::{AccumulatorCheckpointState, SamplerProgress};
use crate::core::{
    AccumulatorMetricSelector, BatchTransformConfig, EngineError, EvaluatorConfig,
    RunSampleProgress, RunStageSnapshot, RunTask, SamplerAggregatorPerformanceSnapshot,
    SamplerPerformanceMetrics, SamplerQueueTuning, SamplerWorkRollingAverages, SamplerWorkerStore,
    SamplingConfig, StoreError,
};
use crate::core::{SamplerAggregatorCheckpoint, SamplerQueueCheckpoint};
use crate::evaluation::{AccumulatorState, relative_error};
use crate::runners::busy_time::BusyTime;
use crate::runners::process_memory::current_rss_bytes;
use crate::runners::queue::MIN_BATCH_SIZE;
use crate::runners::sampler_io::SamplerIo;
use crate::runners::wall_time_rate::WallTimeRate;
use crate::runners::window_metric::WindowMetric;
use crate::runners::{QueueTickResult, SamplerQueue, SamplerQueueConfig};
use crate::sampling::DiscreteSubspace;
use crate::sampling::{Generation, Sampler};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};
use thiserror::Error;

const MAX_BATCH_SIZE_DOWN_FACTOR: f64 = 0.25;
const TASK_CONFIG_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const CHECKPOINT_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const PERFORMANCE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Integrand-coordinate marginals sum disjoint joint queries over every stratum
/// prefix. Prefix lengths may differ, so there is no single dimension offset.
fn integrand_mass_queries(
    subspaces: &[DiscreteSubspace],
    partition: Option<&crate::core::StratificationConfig>,
) -> (usize, Vec<DiscreteSubspace>) {
    let prefixes = partition
        .map(|p| p.prefixes().cloned().collect::<Vec<_>>())
        .unwrap_or_else(|| vec![vec![]]);
    let queries = subspaces
        .iter()
        .flat_map(|subspace| {
            prefixes.iter().map(|prefix| {
                let fixed_dims = prefix
                    .iter()
                    .copied()
                    .enumerate()
                    .chain(
                        subspace
                            .fixed_dims
                            .iter()
                            .map(|(&dim, &value)| (dim + prefix.len(), value)),
                    )
                    .collect();
                DiscreteSubspace { fixed_dims }
            })
        })
        .collect();
    (prefixes.len(), queries)
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SamplerAggregatorRunnerParams {
    pub performance_snapshot_interval_ms: u64,
    pub min_tick_time_ms: u64,
    pub frontend_sync_interval_ms: u64,
    /// Optional cadence for full observable snapshots; progress keeps its own cadence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observable_sync_interval_ms: Option<u64>,
    /// Background sampler I/O threads, fixed for the lifetime of the runner.
    #[serde(default = "default_sampler_io_threads")]
    pub io_threads: NonZeroUsize,
    #[serde(default = "default_sampler_db_pool_size")]
    pub db_pool_size: u32,
    pub queue: SamplerQueueConfig,
}

fn default_sampler_io_threads() -> NonZeroUsize {
    NonZeroUsize::MIN
}

fn default_sampler_db_pool_size() -> u32 {
    crate::runners::MAX_SAMPLER_DB_CONNECTIONS
}

#[derive(Debug, Clone, Default)]
struct SamplerWindowState {
    eval_ms_per_sample: WindowMetric,
    eval_ms_per_batch: WindowMetric,
    training_ingest_ms_per_sample: WindowMetric,
    completed_training_ingest_ms: WindowMetric,
    produce_ms_per_sample: WindowMetric,
    reclaim_ms: WindowMetric,
    queue_counts_ms: WindowMetric,
    completed_merge_ingest_ms: WindowMetric,
    persist_accumulator_ms: WindowMetric,
    completed_delete_ms: WindowMetric,
    produce_ms: WindowMetric,
    progress_sync_ms: WindowMetric,
    performance_sync_ms: WindowMetric,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointKind {
    Initial,
    Periodic,
    Stage,
}

impl SamplerAggregatorCheckpoint {
    pub fn reduced_carryover_batch_size(&self, max_batch_size: usize) -> usize {
        let reduced =
            ((self.queue.batch_size_current as f64) * MAX_BATCH_SIZE_DOWN_FACTOR).round() as usize;
        reduced.clamp(MIN_BATCH_SIZE.min(max_batch_size), max_batch_size)
    }
}

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Store failures keep their classification (database, fenced writes, retried
/// activation) for the node supervisor; engine failures are internal errors.
impl From<RunnerError> for StoreError {
    fn from(error: RunnerError) -> Self {
        match error {
            RunnerError::Store(error) => error,
            error => StoreError::store(error.to_string()),
        }
    }
}

pub struct SamplerAggregatorRunner<S> {
    epoch: String,
    epoch_started_at: chrono::DateTime<chrono::Utc>,
    report_sequence: u64,
    /// Built but not yet acknowledged. Its counter windows were already taken
    /// from the queue and sampler, so a failed report is resent, not replaced.
    pending_performance: Option<SamplerAggregatorPerformanceSnapshot>,
    performance_publish: Option<tokio::task::JoinHandle<Result<(), StoreError>>>,
    last_performance_attempt_at: Instant,
    progress_baseline: i64,
    run_id: i32,
    node_name: String,
    task: RunTask,
    sampler: Box<dyn Sampler>,
    observable_state: AccumulatorState,
    /// Every batch is checked against it before merging.
    declared_observables: Option<crate::evaluation::accumulator::DeclaredObservables>,
    evaluation_plan: Option<crate::core::StratificationPlan>,
    evaluator_config: EvaluatorConfig,
    sampler_config: SamplingConfig,
    batch_transforms: Vec<BatchTransformConfig>,
    store: S,
    params: SamplerAggregatorRunnerParams,
    nr_produced_samples: i64,
    nr_completed_samples: i64,
    performance_snapshot_interval: Duration,
    frontend_sync_interval: Duration,
    last_snapshot_at: Instant,
    last_frontend_sync_at: Instant,
    last_progress_sync_at: Instant,
    last_checkpoint_at: Instant,
    last_checkpoint_samples: i64,
    last_checkpoint_attempt_at: Option<Instant>,
    pending_checkpoint_notification: Option<PendingCheckpointNotification>,
    pending_aggregation_flush: Option<PendingAggregationFlushTask>,
    pending_accumulators: VecDeque<crate::runners::queue::PreparedBatch>,
    pipeline_error: Option<String>,
    runtime_state: SamplerProgress,
    completed_samples_per_second: f64,
    eta_seconds: Option<f64>,
    initial_round_trip_snapshot_pending: bool,
    pending_persisted_completed_batches: i32,
    window_state: SamplerWindowState,
    queue: SamplerQueue<S>,
    base_queue_config: SamplerQueueConfig,
    last_task_config_refresh_at: Instant,
    waiting_for_campaign_budget: bool,
    drain_requested: bool,
    drain_saved: bool,
    drain_revision: Option<i64>,
    last_drain_poll: Option<Instant>,
    campaign_managed: Option<bool>,
    busy: BusyTime,
    node_uuid: String,
    sampler_uptime_started_at: Instant,
    completed_rate: WallTimeRate,
    // Drop after the queue and pending task handles.
    io: SamplerIo,
}

struct CompletedIngestStats {
    completed_batches: usize,
    completed_samples_delta: i64,
}

fn collect_discrete_mass_subspaces(
    state: &AccumulatorState,
    config: &crate::core::DiscreteProjectionConfig,
    bin_limit: usize,
) -> Result<Vec<(String, Vec<i64>, DiscreteSubspace)>, EngineError> {
    let mut out = Vec::new();
    if let AccumulatorState::Vector(state) = state {
        for (stream_name, component) in state.streams() {
            if !discrete_projection_includes_stream(config, stream_name) {
                continue;
            }
            collect_discrete_mass_subspaces_from_bins(
                &component.discrete_bins,
                config,
                bin_limit,
                Some(stream_name),
                &mut out,
            )?;
        }
    }
    Ok(out)
}

fn discrete_projection_includes_stream(
    config: &crate::core::DiscreteProjectionConfig,
    stream: &str,
) -> bool {
    config.streams.is_empty() || config.streams.iter().any(|candidate| candidate == stream)
}

fn collect_discrete_mass_subspaces_from_bins(
    bins: &BTreeMap<String, crate::evaluation::accumulator::DiscreteProjectionBinState>,
    config: &crate::core::DiscreteProjectionConfig,
    bin_limit: usize,
    component_name: Option<&str>,
    out: &mut Vec<(String, Vec<i64>, DiscreteSubspace)>,
) -> Result<(), EngineError> {
    for item in &config.items {
        let projection_name = component_name
            .map(|component| format!("{}.{}", item.name, component))
            .unwrap_or_else(|| item.name.clone());
        let mut seen = BTreeSet::<Vec<i64>>::new();
        for bin in bins.values() {
            if !discrete_matches_fixed_dims(&bin.discrete, item)? {
                continue;
            }
            let Some(key) = discrete_projection_key(&bin.discrete, item) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            if seen.len() > bin_limit {
                break;
            }
            let mut fixed_dims = BTreeMap::new();
            for (raw_dim, value) in &item.fixed_dims {
                let dim = raw_dim.parse::<usize>().map_err(|_| {
                    EngineError::engine(format!(
                        "discrete projection '{}' fixed dimension '{}' is not a non-negative integer dimension index",
                        item.name, raw_dim
                    ))
                })?;
                fixed_dims.insert(dim, *value);
            }
            for (dim, value) in item.dims.iter().zip(key.iter()) {
                fixed_dims.insert(*dim, *value);
            }
            out.push((
                projection_name.clone(),
                key,
                DiscreteSubspace { fixed_dims },
            ));
        }
    }
    Ok(())
}

fn discrete_matches_fixed_dims(
    discrete: &[i64],
    item: &crate::core::NamedDiscreteProjection,
) -> Result<bool, EngineError> {
    for (raw_dim, fixed_value) in &item.fixed_dims {
        let dim = raw_dim.parse::<usize>().map_err(|_| {
            EngineError::engine(format!(
                "discrete projection '{}' fixed dimension '{}' is not a non-negative integer dimension index",
                item.name, raw_dim
            ))
        })?;
        let Some(actual) = discrete.get(dim) else {
            return Ok(false);
        };
        if actual != fixed_value {
            return Ok(false);
        }
    }
    Ok(true)
}

fn discrete_projection_key(
    discrete: &[i64],
    item: &crate::core::NamedDiscreteProjection,
) -> Option<Vec<i64>> {
    item.dims
        .iter()
        .map(|dim| discrete.get(*dim).copied())
        .collect()
}

fn discrete_key_label(key: &[i64]) -> String {
    serde_json::to_string(key).unwrap_or_else(|_| "[]".to_string())
}

fn metric_selector_label(selector: &AccumulatorMetricSelector) -> String {
    match &selector.component {
        Some(component) => format!("{component}.{:?}", selector.name),
        None => format!("{:?}", selector.name),
    }
}

struct PendingAggregationFlushTask {
    flushed_completed_batches: i32,
    cleared_initial_round_trip: bool,
    handle: ReadyTask<Result<Duration, StoreError>>,
}

#[derive(Debug, Clone, Copy)]
struct StopConditionStatus {
    reached: bool,
    max_samples_reached: bool,
    absolute_error_reached: bool,
    relative_error_reached: bool,
    min_samples_reached: bool,
}

struct PendingCheckpointNotification {
    snapshot: JsonValue,
    last_attempt_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, Default)]
struct EvaluatorFleetSnapshot {
    active_count: usize,
    avg_rss_bytes: Option<i64>,
    total_rss_bytes: Option<i64>,
}

fn no_progress_is_terminal(
    stop_reached: bool,
    open_batch_count: usize,
    failed_batches: i64,
    completed_batches: usize,
    produced_batches: usize,
    sampler_wants_to_produce: bool,
    active_evaluator_count: Option<usize>,
) -> bool {
    !stop_reached
        && open_batch_count == 0
        && failed_batches == 0
        && completed_batches == 0
        && produced_batches == 0
        && !(sampler_wants_to_produce && active_evaluator_count == Some(0))
}

impl<S> SamplerAggregatorRunner<S>
where
    S: SamplerWorkerStore + Clone + Send + Sync + 'static,
{
    fn performance_metrics(
        &self,
        sampler: SamplerWorkRollingAverages,
        queue: crate::core::SamplerQueueRuntimeMetrics,
        completed_samples_total: i64,
        sampler_uptime_ms: f64,
        evaluator_fleet: EvaluatorFleetSnapshot,
        engine_diagnostics: JsonValue,
    ) -> SamplerPerformanceMetrics {
        SamplerPerformanceMetrics {
            worker: crate::core::WorkerReportContext {
                database_traffic: self.store.database_traffic(self.task.id),
                report_sequence: self.report_sequence + 1,
                task_generation: self.task.performance_generation,
                epoch_started_at: Some(self.epoch_started_at),
                progress_baseline: self.progress_baseline,
                node_uuid: self.node_uuid.clone(),
                busy: self.busy.snapshot(),
                epoch: self.epoch.clone(),
                task_id: Some(self.task.id.to_string()),
            },
            engine_diagnostics,
            queue_config: self.params.queue.clone(),
            target_pending_batches: self
                .queue
                .target_pending_batches(evaluator_fleet.active_count),
            buffered_generated_samples: self.runtime_state.generation.pending_samples(),
            pending_accumulator_batches: self.pending_accumulators.len(),
            checkpoint_state: self.runtime_state.accumulator_checkpoint_state,
            produced_batches_total: self.runtime_state.produced_batches_total,
            produced_samples_total: self.runtime_state.produced_samples_total,
            ingested_batches_total: self.runtime_state.ingested_batches_total,
            ingested_samples_total: self.runtime_state.ingested_samples_total,
            completed_samples_total,
            sampler_uptime_ms,
            completed_samples_per_second: self.completed_samples_per_second,
            eta_seconds: self.eta_seconds,
            batch_size_current: self.queue.current_batch_size(),
            active_evaluator_count: Some(evaluator_fleet.active_count),
            avg_evaluator_rss_bytes: evaluator_fleet.avg_rss_bytes,
            total_evaluator_rss_bytes: evaluator_fleet.total_rss_bytes,
            sampler,
            queue,
        }
    }

    pub fn new(
        store: S,
        run_id: i32,
        node_name: impl Into<String>,
        node_uuid: impl Into<String>,
        mut task: RunTask,
        mut sampler: Box<dyn Sampler>,
        mut observable_state: AccumulatorState,
        evaluator_config: EvaluatorConfig,
        evaluator_domain: &crate::Domain,
        sampler_config: SamplingConfig,
        batch_transforms: Vec<BatchTransformConfig>,
        params: SamplerAggregatorRunnerParams,
        base_queue_config: SamplerQueueConfig,
        initial_batch_size: usize,
        run_progress: RunSampleProgress,
        resume_snapshot: Option<SamplerAggregatorCheckpoint>,
    ) -> Result<Self, StoreError> {
        if let Some(policy) = task.task.checkpoint_policy() {
            policy.validate().map_err(StoreError::invalid_input)?;
        }
        evaluator_config
            .validate_accumulator_config(&observable_state.config(), evaluator_domain)
            .map_err(|e| StoreError::store(e.to_string()))?;
        let declared_observables = evaluator_config
            .declared_descriptor(evaluator_domain)
            .and_then(|descriptor| {
                descriptor
                    .as_ref()
                    .map(crate::evaluation::accumulator::DeclaredObservables::from_descriptor)
                    .transpose()
            })
            .map_err(|e| StoreError::store(e.to_string()))?;
        let evaluation_plan = crate::evaluation::stratification::prepare_estimator(
            &task.task,
            &sampler_config,
            &mut *sampler,
            &mut observable_state,
            resume_snapshot.is_some(),
        )
        .map_err(|e| StoreError::store(e.to_string()))?;
        let io = SamplerIo::new(params.io_threads)?;
        let mut runtime_state;
        let queue_checkpoint;
        let max_batch_size = params.queue.max_batch_size.max(MIN_BATCH_SIZE);
        let has_resume_snapshot = resume_snapshot.is_some();
        if let Some(snapshot) = resume_snapshot {
            task.nr_produced_samples = snapshot.produced_samples();
            task.nr_completed_samples = snapshot.completed_samples;
            runtime_state = snapshot.runtime_state;
            queue_checkpoint = snapshot.queue;
        } else {
            runtime_state = SamplerProgress::default();
            queue_checkpoint = SamplerQueueCheckpoint {
                batch_size_current: initial_batch_size.clamp(MIN_BATCH_SIZE, max_batch_size),
                ..SamplerQueueCheckpoint::default()
            };
        }
        runtime_state.sampler_uptime_ms_accumulated = runtime_state
            .sampler_uptime_ms_accumulated
            .max(run_progress.sampler_runner_uptime_ms);

        let nr_produced_samples = task.nr_produced_samples;
        let nr_completed_samples = task.nr_completed_samples;
        if !has_resume_snapshot && nr_completed_samples > 0 {
            runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
        }

        let performance_snapshot_interval =
            Duration::from_millis(params.performance_snapshot_interval_ms);
        let frontend_sync_interval = Duration::from_millis(params.frontend_sync_interval_ms);
        let now = Instant::now();
        let task_id = task.id;
        let progress_baseline = task.nr_completed_samples;
        let queue = SamplerQueue::new(
            store.clone(),
            run_id,
            task_id,
            params.queue.clone(),
            queue_checkpoint,
            io.handle().clone(),
        );

        Ok(Self {
            waiting_for_campaign_budget: false,
            drain_requested: false,
            drain_saved: false,
            drain_revision: None,
            last_drain_poll: None,
            campaign_managed: None,
            run_id,
            epoch: uuid::Uuid::new_v4().to_string(),
            epoch_started_at: chrono::Utc::now(),
            report_sequence: 0,
            pending_performance: None,
            performance_publish: None,
            last_performance_attempt_at: now,
            progress_baseline,
            node_name: node_name.into(),
            task,
            sampler,
            observable_state,
            declared_observables,
            evaluation_plan,
            evaluator_config,
            sampler_config,
            batch_transforms,
            store,
            params,
            nr_produced_samples: run_progress.nr_produced_samples.max(nr_produced_samples),
            nr_completed_samples: run_progress.nr_completed_samples.max(nr_completed_samples),
            performance_snapshot_interval,
            frontend_sync_interval,
            last_snapshot_at: now,
            last_frontend_sync_at: now,
            last_progress_sync_at: now,
            // Recovery starts at the saved boundary. Prior-stage uptime and
            // accumulator samples must not shorten this task's first interval.
            last_checkpoint_at: now,
            last_checkpoint_samples: nr_completed_samples,
            last_checkpoint_attempt_at: None,
            pending_checkpoint_notification: None,
            pending_aggregation_flush: None,
            pending_accumulators: VecDeque::new(),
            pipeline_error: None,
            runtime_state,
            completed_samples_per_second: 0.0,
            eta_seconds: None,
            initial_round_trip_snapshot_pending: false,
            pending_persisted_completed_batches: 0,
            window_state: SamplerWindowState::default(),
            busy: queue.busy.clone(),
            queue,
            base_queue_config,
            last_task_config_refresh_at: now
                .checked_sub(TASK_CONFIG_REFRESH_INTERVAL)
                .unwrap_or(now),
            node_uuid: node_uuid.into(),
            sampler_uptime_started_at: now,
            completed_rate: WallTimeRate::new(now),
            io,
        })
    }

    fn current_sampler_uptime_ms(&self) -> f64 {
        self.runtime_state.sampler_uptime_ms_accumulated
            + self
                .sampler_uptime_started_at
                .elapsed()
                .as_secs_f64()
                .mul_add(1000.0, 0.0)
    }

    fn checkpoint_sampler_uptime_now(&mut self) -> f64 {
        let uptime_ms = self.current_sampler_uptime_ms();
        self.runtime_state.sampler_uptime_ms_accumulated = uptime_ms;
        self.sampler_uptime_started_at = Instant::now();
        uptime_ms
    }

    pub(crate) fn wake_notification(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.queue.wake_notification()
    }

    pub fn params(&self) -> &SamplerAggregatorRunnerParams {
        &self.params
    }

    fn effective_queue_config_for_tuning(
        &self,
        queue_tuning: Option<&SamplerQueueTuning>,
    ) -> SamplerQueueConfig {
        let mut effective = self.base_queue_config.clone();
        if let Some(queue_tuning) = queue_tuning {
            effective.apply_tuning(queue_tuning);
        }
        effective
    }

    async fn refresh_live_queue_tuning(&mut self) -> Result<(), RunnerError> {
        if self.last_task_config_refresh_at.elapsed() < TASK_CONFIG_REFRESH_INTERVAL {
            return Ok(());
        }
        self.last_task_config_refresh_at = Instant::now();
        let Some(active_task) = self.store.load_active_run_task(self.run_id).await? else {
            return Ok(());
        };
        if active_task.id != self.task.id {
            return Ok(());
        }
        let next_tuning = active_task.task.sample_queue_tuning().cloned();
        let current_tuning = self.task.task.sample_queue_tuning().cloned();
        if next_tuning == current_tuning {
            return Ok(());
        }
        self.task
            .task
            .set_sample_queue_tuning(next_tuning.clone())
            .map_err(|err| RunnerError::Engine(EngineError::invalid_input(err)))?;
        let next_queue_config = self.effective_queue_config_for_tuning(next_tuning.as_ref());
        self.params.queue = next_queue_config.clone();
        self.queue.apply_config(next_queue_config);
        Ok(())
    }

    fn take_sampler_window_snapshot(&mut self) -> SamplerWorkRollingAverages {
        SamplerWorkRollingAverages {
            eval_ms_per_sample: self.window_state.eval_ms_per_sample.snapshot_and_reset(),
            eval_ms_per_batch: self.window_state.eval_ms_per_batch.snapshot_and_reset(),
            training_ingest_ms_per_sample: self
                .window_state
                .training_ingest_ms_per_sample
                .snapshot_and_reset(),
            completed_training_ingest_ms: self
                .window_state
                .completed_training_ingest_ms
                .snapshot_and_reset(),
            produce_ms_per_sample: self.window_state.produce_ms_per_sample.snapshot_and_reset(),
            reclaim_ms: self.window_state.reclaim_ms.snapshot_and_reset(),
            queue_counts_ms: self.window_state.queue_counts_ms.snapshot_and_reset(),
            completed_merge_ingest_ms: self
                .window_state
                .completed_merge_ingest_ms
                .snapshot_and_reset(),
            persist_accumulator_ms: self
                .window_state
                .persist_accumulator_ms
                .snapshot_and_reset(),
            completed_delete_ms: self.window_state.completed_delete_ms.snapshot_and_reset(),
            produce_ms: self.window_state.produce_ms.snapshot_and_reset(),
            progress_sync_ms: self.window_state.progress_sync_ms.snapshot_and_reset(),
            performance_sync_ms: self.window_state.performance_sync_ms.snapshot_and_reset(),
        }
    }

    fn active_sample_remaining_budget(&self) -> Result<Option<usize>, RunnerError> {
        let Some(target) = self.task.task.sample_stop_condition().map_or_else(
            || self.task.task.nr_expected_samples(),
            |condition| condition.max_samples,
        ) else {
            return Ok(None);
        };
        let remaining = target
            .saturating_sub(self.task.nr_produced_samples)
            .saturating_sub(self.runtime_state.generation.pending_samples() as i64);
        if remaining < 0 {
            return Err(RunnerError::Engine(EngineError::engine(format!(
                "run {} task {} produced sample count exceeded target: produced={} target={}",
                self.run_id,
                self.task.id,
                self.task.nr_produced_samples,
                remaining + self.task.nr_produced_samples
            ))));
        }
        Ok(usize::try_from(remaining).ok())
    }

    fn stop_condition_status(&self) -> Result<StopConditionStatus, RunnerError> {
        if self.task.task.sample_stop_condition().is_none() {
            let reached = self
                .task
                .task
                .nr_expected_samples()
                .is_some_and(|target| self.task.nr_completed_samples >= target);
            return Ok(StopConditionStatus {
                reached,
                max_samples_reached: reached,
                absolute_error_reached: false,
                relative_error_reached: false,
                min_samples_reached: true,
            });
        }
        let stop_condition = self.task.task.sample_stop_condition().ok_or_else(|| {
            RunnerError::Engine(EngineError::engine(format!(
                "run {} task {} missing sample stop_condition",
                self.run_id, self.task.id
            )))
        })?;
        let projected = crate::evaluation::accumulator::metrics::estimate_for_stop(
            &self.observable_state,
            stop_condition.metric.as_ref(),
            Some(self.completed_samples_per_second),
        )
        .map_err(RunnerError::Engine)?;
        let coverage_ready = self.observable_state.uncertainty_ready();
        let min_samples_reached = coverage_ready
            && stop_condition
                .min_samples
                .is_none_or(|target| self.task.nr_completed_samples >= target);
        if min_samples_reached
            && (stop_condition.absolute_error.is_some() || stop_condition.relative_error.is_some())
            && projected.is_none()
        {
            let target = stop_condition
                .metric
                .as_ref()
                .map(metric_selector_label)
                .unwrap_or_else(|| "default mean".to_string());
            return Err(RunnerError::Engine(EngineError::engine(format!(
                "run {} task {} stop_condition target {} is incompatible with accumulator {} or has no uncertainty",
                self.run_id,
                self.task.id,
                target,
                self.observable_state.kind_str()
            ))));
        }

        let max_samples_reached = stop_condition
            .max_samples
            .is_some_and(|target| self.task.nr_completed_samples >= target);
        let absolute_error_reached =
            stop_condition
                .absolute_error
                .zip(projected)
                .is_some_and(|(target, estimate)| {
                    min_samples_reached && estimate.error.is_finite() && estimate.error <= target
                });
        let relative_error_reached =
            stop_condition
                .relative_error
                .zip(projected)
                .is_some_and(|(target, estimate)| {
                    let relative = relative_error(estimate.value, estimate.error);
                    min_samples_reached && relative.is_finite() && relative <= target
                });
        Ok(StopConditionStatus {
            reached: max_samples_reached || absolute_error_reached || relative_error_reached,
            max_samples_reached,
            absolute_error_reached,
            relative_error_reached,
            min_samples_reached,
        })
    }

    fn estimate_eta_seconds_for_current_state(
        &self,
        completed_samples_per_second: f64,
    ) -> Option<f64> {
        let stop_condition = self.task.task.sample_stop_condition()?;
        if !completed_samples_per_second.is_finite() || completed_samples_per_second <= 0.0 {
            return None;
        }
        let projected = crate::evaluation::accumulator::metrics::estimate_for_stop(
            &self.observable_state,
            stop_condition.metric.as_ref(),
            Some(self.completed_samples_per_second),
        )
        .ok()
        .flatten();
        let completed_samples = self.task.nr_completed_samples.max(0) as f64;
        let mut etas = Vec::new();
        if let Some(max_samples) = stop_condition.max_samples {
            let remaining = (max_samples as f64 - completed_samples).max(0.0);
            etas.push(remaining / completed_samples_per_second);
        }
        if let (Some(target), Some(projected)) = (stop_condition.absolute_error, projected) {
            if projected.error <= target {
                etas.push(0.0);
            } else if completed_samples > 0.0
                && projected.error.is_finite()
                && target.is_finite()
                && target > 0.0
            {
                let required_total = completed_samples * (projected.error / target).powi(2);
                let remaining = (required_total - completed_samples).max(0.0);
                etas.push(remaining / completed_samples_per_second);
            }
        }
        if let (Some(target), Some(projected)) = (stop_condition.relative_error, projected) {
            let current_relative = relative_error(projected.value, projected.error);
            if current_relative <= target {
                etas.push(0.0);
            } else if completed_samples > 0.0
                && current_relative.is_finite()
                && target.is_finite()
                && target > 0.0
            {
                let required_total = completed_samples * (current_relative / target).powi(2);
                let remaining = (required_total - completed_samples).max(0.0);
                etas.push(remaining / completed_samples_per_second);
            }
        }
        etas.into_iter().reduce(f64::min)
    }

    pub fn task_id(&self) -> i64 {
        self.task.id
    }

    pub fn task_state(&self) -> &RunTask {
        &self.task
    }

    pub(crate) async fn save_initial_checkpoint(&mut self) -> Result<(), RunnerError> {
        self.persist_sampler_checkpoint(CheckpointKind::Initial)
            .await?;
        Ok(())
    }

    pub async fn tick(&mut self) -> Result<bool, RunnerError> {
        crate::runners::activity::context(self.run_id, self.task.id);
        crate::runners::activity::set("waiting");
        self.notify_checkpoint_committed();
        self.refresh_live_queue_tuning().await?;
        if self
            .last_drain_poll
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            let revision = self.store.run_drain_revision(self.run_id).await?;
            if revision != self.drain_revision {
                self.drain_saved = false;
            }
            self.drain_revision = revision;
            self.drain_requested = revision.is_some();
            self.last_drain_poll = Some(Instant::now());
        }
        self.queue.pause_fetch(
            self.pending_accumulators.len() >= self.params.queue.completed_batch_fetch_limit.max(1),
        );
        let QueueTickResult {
            completed,
            queue_counts: queue_before_tick,
            queue_snapshot_duration,
            reclaim_duration,
            completed_cleanup_duration,
        } = self.queue.tick().await?;
        if let Some(duration) = reclaim_duration {
            self.window_state.reclaim_ms.observe_duration(duration);
        }
        if let Some(duration) = completed_cleanup_duration {
            self.window_state
                .completed_delete_ms
                .observe_duration(duration);
        }
        self.window_state
            .queue_counts_ms
            .observe_duration(queue_snapshot_duration);
        crate::runners::activity::set("updating sampler");
        let received_results = !completed.is_empty();
        if let Err(error) = self.accept_completed_feedback(completed) {
            self.pipeline_error = Some(error.to_string());
            return Err(error);
        }
        crate::runners::activity::set("producing samples");
        // Deliver a complete draw's feedback and start the next draw before
        // merging its full observable payload. The durable cursor stays behind.
        let produce_started = Instant::now();
        let (produced_batches, sampler_wants_to_produce) = self.produce(queue_before_tick).await?;
        self.window_state
            .produce_ms
            .observe_duration(produce_started.elapsed());

        let ingest_stats = self.merge_ready_accumulators(false).await?;
        if ingest_stats.completed_batches > 0 {
            crate::runners::activity::completed_batch();
        }
        // Results are announced only while the sampler waits for them: at a
        // feedback barrier, even while it still merges earlier results, or
        // after a tick with nothing else to do.
        if self.runtime_state.generation.waiting_for_feedback()
            || self.runtime_state.accumulator_checkpoint_state
                == AccumulatorCheckpointState::WaitingForInitialRoundTrip
            || (produced_batches == 0 && !received_results && ingest_stats.completed_batches == 0)
        {
            self.queue.waiting_for_results();
        }
        let queue_before_produce = crate::core::BatchQueueCounts {
            completed: queue_before_tick
                .completed
                .saturating_sub(ingest_stats.completed_batches as i64),
            ..queue_before_tick
        };
        self.update_completed_samples_per_second(ingest_stats.completed_samples_delta);

        // Credit allocation depends on observed completions. Publish a drained
        // window immediately instead of idling for the normal dashboard timer.
        let publish_budget_window = self.waiting_for_campaign_budget
            && ingest_stats.completed_samples_delta > 0
            && self.pending_accumulators.is_empty()
            && !self.runtime_state.generation.has_outstanding()
            // The cached counts may still include the batches just merged.
            // A drained campaign window must publish now to receive new credit.
            && self.queue.fresh_counts().await?.open() == 0;
        self.flush_aggregation(publish_budget_window).await?;

        let progress_sync_started = Instant::now();
        self.flush_progress_sync(publish_budget_window).await?;
        self.window_state
            .progress_sync_ms
            .observe_duration(progress_sync_started.elapsed());

        let performance_sync_started = Instant::now();
        self.flush_performance_snapshot(false).await?;
        let publication_time = performance_sync_started.elapsed();
        self.window_state
            .performance_sync_ms
            .observe_duration(publication_time);
        crate::runners::activity::set("waiting");
        if self.drain_requested
            && produced_batches == 0
            && queue_before_produce.open() == 0
            && !self.runtime_state.generation.has_pending()
            && !self.runtime_state.generation.has_outstanding()
        {
            // Do not complete the task: this is a resumable scheduling boundary.
            if !self.drain_saved {
                self.persist_sampler_checkpoint(CheckpointKind::Periodic)
                    .await?;
                self.store
                    .acknowledge_run_drain(
                        self.run_id,
                        self.drain_revision.expect("draining revision"),
                    )
                    .await?;
                self.drain_saved = true;
            }
            return Ok(false);
        }
        let finished = self.check_tick_terminal_state(
            queue_before_produce,
            ingest_stats.completed_batches,
            produced_batches,
            sampler_wants_to_produce,
        )?;
        // Completion publishes its own final checkpoint. Otherwise snapshot
        // between ticks, with sampler mutation suspended until the save ends.
        if !finished {
            self.maybe_checkpoint().await?;
        }
        Ok(finished)
    }

    fn periodic_checkpoint_due(&self) -> bool {
        let Some(policy) = self.task.task.checkpoint_policy() else {
            return false;
        };
        let completed = self
            .task
            .nr_completed_samples
            .saturating_sub(self.last_checkpoint_samples)
            .max(0) as u64;
        (policy.interval_seconds > 0.0
            && self.last_checkpoint_at.elapsed().as_secs_f64() >= policy.interval_seconds)
            || (policy.interval_samples > 0 && completed >= policy.interval_samples)
    }

    async fn maybe_checkpoint(&mut self) -> Result<(), RunnerError> {
        if !self.periodic_checkpoint_due()
            || self
                .last_checkpoint_attempt_at
                .is_some_and(|at| at.elapsed() < CHECKPOINT_RETRY_INTERVAL)
        {
            return Ok(());
        }
        self.last_checkpoint_attempt_at = Some(Instant::now());
        match self
            .persist_sampler_checkpoint(CheckpointKind::Periodic)
            .await
        {
            Ok(()) => {
                tracing::info!(
                    run_id = self.run_id,
                    task_id = self.task.id,
                    completed_samples = self.task.nr_completed_samples,
                    "periodic recovery checkpoint saved"
                );
                self.cleanup_after_checkpoint().await?;
            }
            Err(RunnerError::Store(error)) if error.is_database_error() => {
                // Retain the last successful baseline and let sampling continue.
                // Only committed checkpoints can authorize consumed-row cleanup.
                tracing::warn!(run_id=self.run_id,task_id=self.task.id,error=%error,"periodic checkpoint failed; retrying after 30 seconds");
            }
            Err(error) => return Err(error),
        }
        crate::runners::activity::set("waiting");
        Ok(())
    }

    fn check_tick_terminal_state(
        &self,
        queue_before_produce: crate::core::BatchQueueCounts,
        completed_batches: usize,
        produced_batches: usize,
        sampler_wants_to_produce: bool,
    ) -> Result<bool, RunnerError> {
        let open_batch_count = (queue_before_produce
            .open()
            .saturating_add(produced_batches as i64))
        .max(0) as usize;
        let stop_status = self.stop_condition_status()?;
        let active_evaluator_count = self
            .queue
            .diagnostics_snapshot()
            .and_then(|snapshot| snapshot.active_evaluator_count);
        if !self.runtime_state.generation.finished
            && self.pending_accumulators.is_empty()
            && !self.waiting_for_campaign_budget
            && no_progress_is_terminal(
                stop_status.reached,
                open_batch_count,
                queue_before_produce.failed,
                completed_batches,
                produced_batches,
                sampler_wants_to_produce,
                active_evaluator_count,
            )
        {
            return Err(RunnerError::Engine(EngineError::engine(format!(
                "run {} task {} cannot make further progress: stop condition not reached (min_samples_reached={}, max_samples_reached={}, absolute_error_reached={}, relative_error_reached={}) and sampler produced no new batches",
                self.run_id,
                self.task.id,
                stop_status.min_samples_reached,
                stop_status.max_samples_reached,
                stop_status.absolute_error_reached,
                stop_status.relative_error_reached
            ))));
        }

        Ok(
            (stop_status.reached || self.runtime_state.generation.finished)
                && self.pending_accumulators.is_empty()
                && open_batch_count == 0
                && !self.runtime_state.generation.has_outstanding(),
        )
    }

    /// One save lifecycle for activation, periodic recovery, pause and completion.
    /// Periodic saves replace the active recovery boundary without adding stages.
    async fn persist_sampler_checkpoint(
        &mut self,
        kind: CheckpointKind,
    ) -> Result<(), RunnerError> {
        if let Some(error) = &self.pipeline_error {
            return Err(RunnerError::Store(StoreError::retry_activation(format!(
                "cannot checkpoint an incomplete result pipeline: {error}"
            ))));
        }
        crate::runners::activity::set("saving checkpoint");
        self.store.record_checkpoint_status(self.run_id, &json!({
            "state":"saving", "task_id":self.task.id, "save_started_at":chrono::Utc::now(), "error":null,
            "trigger":match kind { CheckpointKind::Initial=>"initial", CheckpointKind::Periodic=>"periodic", CheckpointKind::Stage=>"stage" }
        })).await?;
        let result: Result<(), RunnerError> = async {
            self.queue.flush().await?;
            if kind != CheckpointKind::Initial {
                self.drain_local_work_on_stop().await?;
                self.flush_aggregation(true).await?;
                self.flush_performance_snapshot(true).await?;
                self.flush_progress_sync(true).await?;
            }
            self.checkpoint_sampler_uptime_now();
            let checkpoint = SamplerAggregatorCheckpoint {
                performance_generation: self.task.performance_generation,
                format_version: crate::compatibility::MODEL_VERSION,
                completed_samples: self.task.nr_completed_samples,
                task_id: self.task.id,
                output_snapshot_id: None,
                batches_completed: 0,
                sampler_snapshot: self
                    .sampler_config
                    .snapshot(&mut *self.sampler)
                    .map_err(RunnerError::Engine)?,
                observable_state: self.observable_state.clone(),
                runtime_state: self.runtime_state.clone(),
                queue: self.queue.checkpoint(),
            };
            let stage = if kind == CheckpointKind::Stage {
                Some(RunStageSnapshot {
                    id: None,
                    run_id: self.run_id,
                    task_id: Some(self.task.id),
                    name: self.task.name.clone(),
                    sequence_nr: Some(self.task.sequence_nr),
                    // Retained consumed results are recovery history, not open work.
                    queue_empty: self.queue.fresh_counts().await?.open() == 0
                        && !self.runtime_state.generation.has_outstanding(),
                    sampler_snapshot: Some(checkpoint.sampler_snapshot.clone()),
                    observable_state: Some(checkpoint.observable_state.clone()),
                    evaluator: Some(self.evaluator_config.clone()),

                    batch_transforms: self.batch_transforms.clone(),
                })
            } else {
                None
            };
            let _io = self.busy.io();
            // A failed COMMIT can have an uncertain outcome. Once we attempt a
            // newer save, never retry an older notification that could tell the
            // sampler to discard the newer artifact. Recovery resolves ambiguity.
            self.pending_checkpoint_notification = None;
            self.store
                .save_sampler_checkpoint(self.run_id, &checkpoint, stage.as_ref())
                .await?;
            self.last_checkpoint_at = Instant::now();
            self.last_checkpoint_samples = checkpoint.completed_samples;
            self.last_checkpoint_attempt_at = None;
            self.pending_checkpoint_notification = Some(PendingCheckpointNotification {
                snapshot: checkpoint.sampler_snapshot.state,
                last_attempt_at: None,
            });
            self.notify_checkpoint_committed();
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            let _ = self.store.record_checkpoint_status(self.run_id, &json!({
                "state":"failed", "task_id":self.task.id, "failed_at":chrono::Utc::now(), "error":error.to_string()
            })).await;
        }
        // Include the checkpoint/publication transfer itself in the final report.
        // A reporting outage must not turn a committed checkpoint into a failed save.
        if let Err(error) = self.flush_performance_snapshot(true).await {
            tracing::warn!(%error,"could not report checkpoint resource usage");
        }
        result
    }

    /// Notifications are advisory: callback failure must not turn a committed
    /// checkpoint into a failed save or reset its cadence. Retry in order while
    /// this runner remains active; a newer save supersedes the pending notice.
    fn notify_checkpoint_committed(&mut self) {
        let Some(pending) = self.pending_checkpoint_notification.as_mut() else {
            return;
        };
        if pending
            .last_attempt_at
            .is_some_and(|at| at.elapsed() < CHECKPOINT_RETRY_INTERVAL)
        {
            return;
        }
        let _io = self.busy.io();
        match self.sampler.checkpoint_committed(&pending.snapshot) {
            Ok(()) => self.pending_checkpoint_notification = None,
            Err(error) => {
                pending.last_attempt_at = Some(Instant::now());
                tracing::warn!(
                    run_id = self.run_id,
                    task_id = self.task.id,
                    error = %error,
                    "checkpoint is committed but sampler notification failed; retrying while active"
                );
            }
        }
    }

    async fn drain_local_work_on_stop(&mut self) -> Result<(), RunnerError> {
        loop {
            let completed = self.queue.get_processed_ready().await?;
            if completed.is_empty() {
                break;
            }
            self.accept_completed_feedback(completed)
                .inspect_err(|error| {
                    self.pipeline_error = Some(error.to_string());
                })?;
        }
        self.merge_ready_accumulators(true).await?;
        self.queue.finish_background_maintenance().await?;
        Ok(())
    }

    pub async fn persist_state(&mut self) -> Result<(), RunnerError> {
        // Task completion already published its final checkpoint. The supervisor
        // still calls stop to release the role; do not snapshot it a second time.
        if self.task.state == crate::core::RunTaskState::Completed {
            return Ok(());
        }
        self.persist_sampler_checkpoint(CheckpointKind::Stage)
            .await?;
        self.cleanup_after_checkpoint().await
    }

    async fn cleanup_after_checkpoint(&mut self) -> Result<(), RunnerError> {
        // Cleanup is bounded maintenance after durable publication, not part of saving.
        if let Some(duration) = self.queue.cleanup_completed_batches().await? {
            self.window_state
                .completed_delete_ms
                .observe_duration(duration);
        }
        Ok(())
    }

    async fn flush_aggregation(&mut self, force: bool) -> Result<(), RunnerError> {
        if force {
            // A final write must follow the pending write, otherwise the older
            // accumulator can land after the checkpoint and batches get counted twice.
            if let Some(task) = self.pending_aggregation_flush.take() {
                self.consume_aggregation_flush_task(task).await?;
            }
        } else {
            self.drain_finished_aggregation_flush().await?;
        }
        if !self.aggregation_flush_due(force) {
            return Ok(());
        }
        if !force && self.pending_aggregation_flush.is_some() {
            return Ok(());
        }

        let persist_snapshot = force
            || self.initial_round_trip_snapshot_pending
            || self.pending_persisted_completed_batches > 0;
        if !persist_snapshot {
            self.last_frontend_sync_at = Instant::now();
            return Ok(());
        }
        let cleared_initial_round_trip = persist_snapshot;
        let observable = self.observable_state.clone();
        let sampler_output =
            if persist_snapshot && !matches!(observable, AccumulatorState::Stratified(_)) {
                self.sampler.persisted_output()?
            } else {
                None
            };
        let flushed_completed_batches = self.pending_persisted_completed_batches;
        let busy = self.busy.clone();
        let store = self.store.clone();
        let run_id = self.run_id;
        let task_id = self.task.id;
        let sampler_uptime_ms = self.current_sampler_uptime_ms();
        let wake = self.queue.wake_notification();
        let handle = ReadyTask::spawn(self.io.handle(), wake, async move {
            let _io = busy.io();
            let started = Instant::now();
            let publication = tokio::task::spawn_blocking(move || {
                Ok::<_, StoreError>(crate::core::AggregationPublication {
                    current: observable
                        .to_json()
                        .map_err(|e| StoreError::store(e.to_string()))?,
                    output: sampler_output,
                    publish_current: persist_snapshot,
                })
            })
            .await
            .map_err(|e| StoreError::store(format!("observable publication worker: {e}")))??;
            store
                .publish_aggregation(
                    run_id,
                    task_id,
                    publication,
                    flushed_completed_batches,
                    sampler_uptime_ms,
                )
                .await?;
            Ok(started.elapsed())
        });
        self.last_frontend_sync_at = Instant::now();
        let task = PendingAggregationFlushTask {
            flushed_completed_batches,
            cleared_initial_round_trip,
            handle,
        };
        if force {
            self.consume_aggregation_flush_task(task).await?;
        } else {
            self.pending_aggregation_flush = Some(task);
        }
        Ok(())
    }

    async fn drain_finished_aggregation_flush(&mut self) -> Result<(), RunnerError> {
        let Some(task) = self.pending_aggregation_flush.as_ref() else {
            return Ok(());
        };
        if !task.handle.is_finished() {
            return Ok(());
        }
        let task = self
            .pending_aggregation_flush
            .take()
            .expect("checked pending aggregation flush");
        self.consume_aggregation_flush_task(task).await
    }

    async fn consume_aggregation_flush_task(
        &mut self,
        task: PendingAggregationFlushTask,
    ) -> Result<(), RunnerError> {
        match task.handle.await {
            Ok(Ok(duration)) => {
                self.window_state
                    .persist_accumulator_ms
                    .observe_duration(duration);
                if task.cleared_initial_round_trip {
                    self.initial_round_trip_snapshot_pending = false;
                }
                self.pending_persisted_completed_batches = self
                    .pending_persisted_completed_batches
                    .saturating_sub(task.flushed_completed_batches);
                Ok(())
            }
            Ok(Err(err)) => Err(RunnerError::Store(err)),
            Err(err) => Err(RunnerError::Store(StoreError::store(format!(
                "sampler aggregation flush task failed: {err}"
            )))),
        }
    }

    pub async fn complete_task(&mut self) -> Result<(), RunnerError> {
        self.persist_state().await?;
        let measurement_output = match crate::services::measurement::extract_task_measurement(
            &self.store,
            self.run_id,
            &self.task,
        )
        .await
        {
            Ok(measurement) => crate::core::TaskMeasurementOutput::Completed {
                results: measurement.results,
            },
            Err(err) => crate::core::TaskMeasurementOutput::Failed {
                reason: err.to_string(),
            },
        };
        self.store
            .persist_task_measurement_output(self.task.id, &measurement_output)
            .await?;
        self.store.complete_run_task(self.task.id).await?;
        self.task.state = crate::core::RunTaskState::Completed;
        Ok(())
    }

    pub async fn fail_task(&mut self, reason: &str) -> Result<(), RunnerError> {
        self.store.fail_run_task(self.task.id, reason).await?;
        Ok(())
    }

    fn accept_completed_feedback(
        &mut self,
        completed: Vec<crate::runners::queue::PreparedBatch>,
    ) -> Result<(), RunnerError> {
        // Reject the whole received prefix before applying any model feedback.
        for batch in &completed {
            if batch.task_id != self.task.id
                || batch.feedback.is_some() != batch.requires_training_values
            {
                return Err(EngineError::engine(
                    "completed batch has incompatible task or feedback metadata",
                )
                .into());
            }
            if let Some(values) = &batch.feedback {
                values.validate().map_err(EngineError::eval)?;
                if values.len() != batch.batch_size {
                    return Err(
                        EngineError::engine("completed feedback sample count mismatch").into(),
                    );
                }
            }
        }
        for batch in completed {
            self.queue.observe_training_result(&batch);
            // Metadata is ready before the accumulator decoder. Use every
            // accepted packet's cost before feedback can open the next draw;
            // completion counters and checkpoint cursors still follow merging.
            if let Some(ms) = batch.total_eval_time_ms
                && batch.batch_size > 0
            {
                self.window_state.eval_ms_per_batch.observe(ms);
                self.window_state
                    .eval_ms_per_sample
                    .observe_weighted(ms / batch.batch_size as f64, batch.batch_size);
                self.queue
                    .observe_completed_eval_batch(batch.batch_size, ms);
            }
            crate::utils::pipeline_trace::event(
                "handoff",
                batch.task_id,
                batch.batch_id,
                batch.batch_size,
            );
            if let Some(values) = &batch.feedback {
                let assembled = {
                    let _compute = self.busy.compute();
                    self.runtime_state.generation.accept_feedback(values)?
                };
                if let Some(values) = assembled {
                    let started = Instant::now();
                    {
                        let _compute = self.busy.compute();
                        let _trace = crate::utils::pipeline_trace::Span::new(
                            "feedback",
                            self.task.id,
                            self.runtime_state.ingested_samples_total,
                            values.len(),
                        );
                        self.sampler.feedback(&values)?;
                    }
                    let milliseconds = started.elapsed().as_secs_f64() * 1000.0;
                    self.window_state
                        .completed_training_ingest_ms
                        .observe(milliseconds);
                    self.window_state
                        .training_ingest_ms_per_sample
                        .observe_weighted(milliseconds / values.len() as f64, values.len());
                    self.runtime_state.ingested_batches_total += 1;
                    self.runtime_state.ingested_samples_total += values.len() as i64;
                    self.queue.feedback_arrived();
                }
            }
            self.pending_accumulators.push_back(batch);
        }
        Ok(())
    }

    async fn merge_ready_accumulators(
        &mut self,
        wait: bool,
    ) -> Result<CompletedIngestStats, RunnerError> {
        if let Some(error) = &self.pipeline_error {
            return Err(EngineError::engine(error.clone()).into());
        }
        let mut stats = CompletedIngestStats {
            completed_batches: 0,
            completed_samples_delta: 0,
        };
        let mut merge_ms = 0.0;
        while self
            .pending_accumulators
            .front()
            .is_some_and(|b| wait || b.accumulator.is_finished())
        {
            let pending = self.pending_accumulators.pop_front().unwrap();
            let batch = match pending.finish().await {
                Ok(batch) => batch,
                Err(error) => {
                    self.pipeline_error = Some(error.to_string());
                    return Err(error.into());
                }
            };
            let started = Instant::now();
            let outcome = {
                let _compute = self.busy.compute();
                let _trace = crate::utils::pipeline_trace::Span::new(
                    "merge",
                    self.task.id,
                    batch.batch_id,
                    batch.batch_size,
                );
                self.declared_observables
                    .as_ref()
                    .map_or(Ok(()), |declared| declared.check(&batch.result.accumulator))
                    .map_err(|error| {
                        EngineError::engine(format!("batch {}: {error}", batch.batch_id))
                    })
                    .and_then(|()| self.observable_state.merge(batch.result.accumulator))
            };
            if let Err(error) = outcome {
                self.pipeline_error = Some(error.to_string());
                return Err(error.into());
            }
            merge_ms += started.elapsed().as_secs_f64() * 1000.0;
            self.nr_completed_samples += batch.batch_size as i64;
            self.task.nr_completed_samples += batch.batch_size as i64;
            self.pending_persisted_completed_batches += 1;
            self.queue.mark_merged(batch.batch_id);
            stats.completed_batches += 1;
            stats.completed_samples_delta += batch.batch_size as i64;
            if self.runtime_state.accumulator_checkpoint_state
                == AccumulatorCheckpointState::WaitingForInitialRoundTrip
            {
                self.initial_round_trip_snapshot_pending = true;
            }
            self.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
        }
        if stats.completed_batches > 0 {
            self.window_state
                .completed_merge_ingest_ms
                .observe(merge_ms);
        }
        Ok(stats)
    }

    async fn produce(
        &mut self,
        queue_before_produce: crate::core::BatchQueueCounts,
    ) -> Result<(usize, bool), RunnerError> {
        self.waiting_for_campaign_budget = false;
        if self.pending_accumulators.len() >= self.params.queue.completed_batch_fetch_limit.max(1)
            || self.runtime_state.generation.waiting_for_feedback()
        {
            return Ok((0, true));
        }
        if self.runtime_state.accumulator_checkpoint_state
            == AccumulatorCheckpointState::WaitingForInitialRoundTrip
        {
            return Ok((0, true));
        }
        if !self.runtime_state.generation.has_pending() {
            if self.drain_requested {
                self.waiting_for_campaign_budget = true;
                return Ok((0, true));
            }
            if self.runtime_state.generation.finished {
                return Ok((0, false));
            }
            let budget = self.active_sample_remaining_budget()?;
            if budget == Some(0) || self.stop_condition_status()?.reached {
                return Ok((0, false));
            }
            if !self.queue.needs_generation(queue_before_produce).await? {
                return Ok((0, true));
            }
            // Parentage and the controller definition are immutable. Ordinary
            // runs pay this lookup once, rather than on every sampler draw.
            let allowance = if self.campaign_managed == Some(false) {
                None
            } else {
                let value = self
                    .store
                    .campaign_sample_allowance(self.run_id, self.task.id)
                    .await?;
                self.campaign_managed = Some(value.is_some());
                value
            };
            let campaign_remaining = allowance.map(|allowance| {
                allowance
                    .saturating_sub(self.task.nr_produced_samples)
                    .max(0) as usize
            });
            if campaign_remaining == Some(0) {
                // The controller grants another window after observing progress.
                // Waiting for credits is not sampler exhaustion or a failed task.
                self.waiting_for_campaign_budget = true;
                return Ok((0, true));
            }
            let max_samples = self
                .params
                .queue
                .max_generation_size
                .get()
                .min(budget.unwrap_or(usize::MAX))
                .min(campaign_remaining.unwrap_or(usize::MAX));
            let started = Instant::now();
            let mut generate_trace = crate::utils::pipeline_trace::Span::new(
                "generate",
                self.task.id,
                self.nr_produced_samples,
                0,
            );
            let generated = {
                let _compute = self.busy.compute();
                self.sampler.generate(max_samples)?
            };
            if let Generation::Batch { ref batch, .. } = generated {
                generate_trace.samples(batch.nr_samples);
            }
            drop(generate_trace);
            match generated {
                Generation::Waiting => return Ok((0, false)),
                Generation::Finished => {
                    self.runtime_state.generation.finished = true;
                    return Ok((0, false));
                }
                Generation::Batch {
                    batch,
                    training_remaining,
                } => {
                    let _compute = self.busy.compute();
                    if batch.nr_samples == 0
                        || batch.nr_samples > max_samples
                        || training_remaining.is_some_and(|n| batch.nr_samples > n)
                    {
                        return Err(EngineError::engine(
                            "sampler returned a draw outside its budget or training window",
                        )
                        .into());
                    }
                    let generated_samples = batch.nr_samples;
                    let guided = self
                        .queue
                        .begin_training_draw(generated_samples, training_remaining);
                    if let Some(remaining) = training_remaining {
                        crate::utils::pipeline_trace::event(
                            if guided {
                                "schedule_guided"
                            } else {
                                "schedule_uniform"
                            },
                            self.task.id,
                            self.nr_produced_samples,
                            remaining,
                        );
                    }
                    self.runtime_state
                        .generation
                        .buffer_draw(batch, training_remaining)?;
                    if training_remaining.is_some() {
                        self.runtime_state.generation.record_draw(generated_samples);
                    }
                    self.window_state.produce_ms_per_sample.observe_weighted(
                        started.elapsed().as_secs_f64() * 1000.0 / generated_samples as f64,
                        generated_samples,
                    );
                }
            }
        }
        let (slots, chunk_size) = if self.runtime_state.accumulator_checkpoint_state
            == AccumulatorCheckpointState::NeedsInitialRoundTrip
        {
            self.runtime_state.accumulator_checkpoint_state =
                AccumulatorCheckpointState::WaitingForInitialRoundTrip;
            (1, MIN_BATCH_SIZE)
        } else {
            (
                self.params.queue.max_batches_per_tick,
                self.queue
                    .production_batch_size(self.runtime_state.generation.training_remaining()),
            )
        };
        Ok((self.enqueue_generated(slots, chunk_size)?, true))
    }

    fn enqueue_generated(&mut self, slots: usize, chunk_size: usize) -> Result<usize, RunnerError> {
        let _trace = crate::utils::pipeline_trace::Span::new(
            "packetize",
            self.task.id,
            self.nr_produced_samples,
            0,
        );
        let _compute = self.busy.compute();
        let requires_feedback = self.runtime_state.generation.requires_feedback();
        let guided = requires_feedback
            && self.queue.guided_training()
            && self.runtime_state.accumulator_checkpoint_state == AccumulatorCheckpointState::Ready;
        let batches = if guided {
            let mut batches = Vec::new();
            for _ in 0..slots {
                if !self.runtime_state.generation.has_pending() {
                    break;
                }
                let size = self
                    .queue
                    .production_batch_size(self.runtime_state.generation.training_remaining());
                batches.extend(self.runtime_state.generation.take_batches(1, size)?);
            }
            batches
        } else {
            self.runtime_state
                .generation
                .take_batches(slots, chunk_size)?
        };
        let count = batches.len();
        let accumulator = self.observable_state.config();
        let samples = batches
            .iter()
            .map(|batch| batch.nr_samples as i64)
            .sum::<i64>();
        self.runtime_state.produced_batches_total += count as i64;
        self.runtime_state.produced_samples_total += samples;
        self.nr_produced_samples += samples;
        self.task.nr_produced_samples += samples;
        self.queue.ingest(
            batches
                .into_iter()
                .map(|batch| {
                    let mut work = batch.for_evaluation(accumulator.clone());
                    work.stratification = self.evaluation_plan.clone();
                    work.allow_prefetch = !guided;
                    work
                })
                .collect(),
            requires_feedback,
        );
        Ok(count)
    }

    fn progress_sync_due(&self, force: bool) -> bool {
        force
            || self.frontend_sync_interval.is_zero()
            || self.last_progress_sync_at.elapsed() >= self.frontend_sync_interval
    }

    fn aggregation_flush_due(&self, force: bool) -> bool {
        let interval = Duration::from_millis(
            self.params
                .observable_sync_interval_ms
                .unwrap_or(self.params.frontend_sync_interval_ms),
        );
        force
            || self.initial_round_trip_snapshot_pending
            || interval.is_zero()
            || self.last_frontend_sync_at.elapsed() >= interval
    }

    fn performance_snapshot_due(&self, force: bool) -> bool {
        force
            || self.performance_snapshot_interval.is_zero()
            || self.last_snapshot_at.elapsed() >= self.performance_snapshot_interval
    }

    async fn flush_progress_sync(&mut self, force: bool) -> Result<(), RunnerError> {
        if !self.progress_sync_due(force) {
            return Ok(());
        }
        let _io = self.busy.io();
        self.store
            .update_run_task_progress(
                self.task.id,
                self.task.nr_produced_samples,
                self.task.nr_completed_samples,
            )
            .await?;
        self.store
            .save_run_sample_progress(
                self.run_id,
                self.nr_produced_samples,
                self.nr_completed_samples,
                self.current_sampler_uptime_ms(),
            )
            .await?;
        self.last_progress_sync_at = Instant::now();
        Ok(())
    }

    /// Telemetry publishes in the background and never holds up the tick. A
    /// forced report (checkpoints, stage ends, shutdown) waits for its commit.
    async fn flush_performance_snapshot(&mut self, force: bool) -> Result<(), RunnerError> {
        self.collect_performance_publish(force).await;
        if self.performance_publish.is_some() {
            return Ok(());
        }
        if self.pending_performance.is_some() {
            if !force && self.last_performance_attempt_at.elapsed() < PERFORMANCE_RETRY_INTERVAL {
                return Ok(());
            }
            self.publish_pending_performance(force).await?;
            if !force {
                return Ok(());
            }
        }
        if !self.performance_snapshot_due(force) {
            return Ok(());
        }

        let mut engine_diagnostics = self.sampler.diagnostics();
        if let Some(discrete_mass) = self.discrete_mass_diagnostics()? {
            match &mut engine_diagnostics {
                JsonValue::Object(object) => {
                    object.insert("discrete_mass".to_string(), discrete_mass);
                }
                other => {
                    engine_diagnostics = json!({
                        "sampler": other.clone(),
                        "discrete_mass": discrete_mass,
                    });
                }
            }
        }
        let mut queue_runtime = self.queue.runtime_metrics();
        queue_runtime.rolling = self.queue.take_metrics_snapshot();
        let sampler_runtime = self.take_sampler_window_snapshot();
        let evaluator_fleet = self.evaluator_fleet_snapshot().await?;

        let snapshot = SamplerAggregatorPerformanceSnapshot {
            run_id: self.run_id,
            node_name: self.node_name.clone(),
            metrics: self.performance_metrics(
                sampler_runtime,
                queue_runtime,
                self.task.nr_completed_samples,
                self.current_sampler_uptime_ms(),
                evaluator_fleet,
                engine_diagnostics,
            ),
            rss_bytes: current_rss_bytes(),
        };
        self.pending_performance = Some(snapshot);
        self.last_snapshot_at = Instant::now();
        self.publish_pending_performance(force).await
    }

    async fn publish_pending_performance(&mut self, wait: bool) -> Result<(), RunnerError> {
        let Some(snapshot) = self.pending_performance.clone() else {
            return Ok(());
        };
        self.last_performance_attempt_at = Instant::now();
        if wait {
            self.store
                .record_sampler_performance_snapshot(&snapshot)
                .await?;
            self.performance_published();
            return Ok(());
        }
        let store = self.store.clone();
        // On the IO runtime, so a long sampler computation cannot starve it.
        self.performance_publish = Some(
            self.io
                .handle()
                .spawn(async move { store.record_sampler_performance_snapshot(&snapshot).await }),
        );
        Ok(())
    }

    fn performance_published(&mut self) {
        self.report_sequence += 1;
        self.pending_performance = None;
    }

    /// A failed background report stays pending and is resent; a forced flush
    /// then sends it itself and returns its error.
    async fn collect_performance_publish(&mut self, wait: bool) {
        let Some(handle) = &self.performance_publish else {
            return;
        };
        if !wait && !handle.is_finished() {
            return;
        }
        let handle = self.performance_publish.take().unwrap();
        let error = match handle.await {
            Ok(Ok(())) => return self.performance_published(),
            Ok(Err(error)) => error.to_string(),
            Err(error) => format!("performance report task failed: {error}"),
        };
        tracing::warn!(run_id = self.run_id, %error,
            "sampler performance report failed; resending it");
    }

    fn discrete_mass_diagnostics(&mut self) -> Result<Option<JsonValue>, RunnerError> {
        let Some(config) = self
            .observable_state
            .config()
            .discrete_projections()
            .cloned()
        else {
            return Ok(None);
        };
        let projected =
            collect_discrete_mass_subspaces(&self.observable_state, &config, config.bin_limit())?;
        if projected.is_empty() {
            return Ok(None);
        }
        let subspaces = projected
            .iter()
            .map(|(_, _, subspace)| subspace.clone())
            .collect::<Vec<_>>();
        let (width, queries) = integrand_mass_queries(
            &subspaces,
            self.evaluation_plan.as_ref().map(|p| &p.partition),
        );
        let mapping_known = self.sampler_config.materializer.is_none()
            && !self
                .batch_transforms
                .iter()
                .any(|t| matches!(t, BatchTransformConfig::ProcessBatchTransform { .. }));
        let joint = if mapping_known {
            self.sampler.discrete_mass_batch(&queries)?
        } else {
            vec![None; queries.len()]
        };
        if joint.len() != queries.len() {
            return Err(
                crate::core::EngineError::engine("discrete mass response length mismatch").into(),
            );
        }
        let values = joint.chunks_exact(width).map(|group| {
            group
                .iter()
                .copied()
                .try_fold(0.0, |sum, value| value.map(|v| sum + v))
        });
        let mut projections = serde_json::Map::new();
        for ((projection_name, key, _), value) in projected.into_iter().zip(values) {
            let entry = projections
                .entry(projection_name)
                .or_insert_with(|| JsonValue::Object(serde_json::Map::new()));
            if let JsonValue::Object(object) = entry {
                object.insert(
                    discrete_key_label(&key),
                    value.map(JsonValue::from).unwrap_or(JsonValue::Null),
                );
            }
        }
        Ok(Some(json!({
            "schema": "gammaboard-discrete-mass-v1",
            "projections": projections,
        })))
    }

    async fn evaluator_fleet_snapshot(&self) -> Result<EvaluatorFleetSnapshot, RunnerError> {
        let (active_count, rss_sum, rss_count) = self.store.evaluator_fleet(self.run_id).await?;
        let avg_rss_bytes = if rss_count > 0 {
            Some((rss_sum / rss_count as i64).max(0))
        } else {
            None
        };
        let total_rss_bytes = if rss_count > 0 {
            Some(rss_sum.max(0))
        } else {
            None
        };
        Ok(EvaluatorFleetSnapshot {
            active_count,
            avg_rss_bytes,
            total_rss_bytes,
        })
    }

    fn update_completed_samples_per_second(&mut self, completed_samples_delta: i64) {
        // Observe at the same point each tick so production, training, syncing
        // and the outer worker sleep all contribute to elapsed wall time.
        let rate = self
            .completed_rate
            .observe(Instant::now(), completed_samples_delta.max(0) as f64);
        self.completed_samples_per_second = rate;
        // The rate already averages a full wall-time window. Further smoothing
        // ETA independently would make it inconsistent with the displayed rate.
        self.eta_seconds = self.estimate_eta_seconds_for_current_state(rate);
    }
}

#[cfg(test)]
mod tests {
    use super::{SamplerAggregatorCheckpoint, SamplerProgress, no_progress_is_terminal};
    use crate::core::SamplerQueueCheckpoint;
    use crate::sampling::SavedSampler;

    #[test]
    fn integrand_mass_queries_marginalize_ragged_stratum_prefixes() {
        use super::integrand_mass_queries;
        use crate::{DiscreteAxisRole, Domain, DomainBranch};
        use crate::{DiscreteSubspace, SamplingConfig};
        let leaf = Domain::strata(vec![]);
        let domain = Domain::Discrete {
            axis_label: None,
            axis_role: DiscreteAxisRole::Stratum,
            branches: vec![
                DomainBranch::new(0, leaf.clone()),
                DomainBranch::new(
                    1,
                    Domain::Discrete {
                        axis_label: None,
                        axis_role: DiscreteAxisRole::Stratum,
                        branches: [0, 1, 3]
                            .into_iter()
                            .map(|i| DomainBranch::new(i, leaf.clone()))
                            .collect(),
                    },
                ),
            ],
        };
        let partition = crate::core::StratificationConfig::Voronoi {
            centers: domain
                .stratum_prefixes()
                .unwrap()
                .into_iter()
                .enumerate()
                .map(|(i, prefix)| (prefix, vec![i as f64]))
                .collect(),
            domain,
            scales: None,
        };
        let subspaces = [DiscreteSubspace {
            fixed_dims: [(0, 2)].into(),
        }];
        let (width, queries) = integrand_mass_queries(&subspaces, Some(&partition));
        assert_eq!(width, 4);
        assert_eq!(queries[0].fixed_dims, [(0, 0), (1, 2)].into());
        assert_eq!(queries[3].fixed_dims, [(0, 1), (1, 3), (2, 2)].into());
        let mut config: SamplingConfig =
            serde_json::from_value(json!({"kind":"naive_monte_carlo"})).unwrap();
        config.stratification = Some(partition);
        let mut sampler = config
            .create(
                Domain::rectangular_with_cardinalities(1, [4]),
                None,
                json!({}),
            )
            .unwrap();
        let values = sampler.discrete_mass_batch(&queries).unwrap();
        assert!(
            (values
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .unwrap()
                .iter()
                .sum::<f64>()
                - 0.25)
                .abs()
                < 1e-14
        );
    }
    use serde_json::json;

    #[test]
    fn carryover_batch_size_is_reduced_and_clamped() {
        let snapshot = SamplerAggregatorCheckpoint {
            performance_generation: 0,
            format_version: crate::compatibility::MODEL_VERSION,
            completed_samples: 0,
            task_id: 1,
            output_snapshot_id: None,
            batches_completed: 0,
            sampler_snapshot: SavedSampler {
                version: crate::compatibility::MODEL_VERSION,
                config: crate::core::SamplingConfig {
                    stratification: None,
                    sampler: crate::core::SamplerConfig::NaiveMonteCarlo {
                        params: Default::default(),
                    },
                    materializer: None,
                    transforms: None,
                },
                state: json!({}),
            },
            observable_state: crate::evaluation::AccumulatorState::from_config(
                &crate::AccumulatorConfig::scalar(),
            ),
            runtime_state: SamplerProgress::default(),
            queue: SamplerQueueCheckpoint {
                batch_size_current: 128,
                ..SamplerQueueCheckpoint::default()
            },
        };

        assert_eq!(snapshot.reduced_carryover_batch_size(512), 32);
        assert_eq!(snapshot.reduced_carryover_batch_size(24), 24);
        assert_eq!(snapshot.reduced_carryover_batch_size(8), 8);
        assert_eq!(snapshot.reduced_carryover_batch_size(1), 1);
    }

    #[test]
    fn fresh_task_does_not_skip_initial_round_trip_due_to_run_level_progress() {
        let mut runtime_state = SamplerProgress::default();
        let task_completed_samples = 0_i64;
        let has_resume_snapshot = false;

        if !has_resume_snapshot && task_completed_samples > 0 {
            runtime_state.accumulator_checkpoint_state = super::AccumulatorCheckpointState::Ready;
        }

        assert_eq!(
            runtime_state.accumulator_checkpoint_state,
            super::AccumulatorCheckpointState::NeedsInitialRoundTrip
        );
    }

    #[test]
    fn no_progress_waits_for_a_newly_assigned_evaluator() {
        assert!(!no_progress_is_terminal(false, 0, 0, 0, 0, true, Some(0)));
        assert!(no_progress_is_terminal(false, 0, 0, 0, 0, true, Some(1)));
        assert!(no_progress_is_terminal(false, 0, 0, 0, 0, false, None));
    }
}
