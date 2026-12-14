use super::ready_task::ReadyTask;
use crate::core::EvaluationBatch;
use crate::core::SamplerQueueCheckpoint;
use crate::core::{
    BatchQueueCounts, CompletedBatch, InsertBatchesMetrics, SamplerQueueRollingAverages,
    SamplerQueueRuntimeMetrics, SamplerQueueTuning, SamplerWorkerStore, StoreError, next_batch_ids,
};
use crate::runners::busy_time::BusyTime;
use crate::runners::rolling_metric::RollingMetric;
use crate::runners::window_metric::WindowMetric;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;

const RECLAIM_INTERVAL: Duration = Duration::from_secs(1);
const VIEW_RELEASE_INTERVAL: Duration = Duration::from_millis(200);
const VIEW_MAX_AGE_FLOOR: Duration = Duration::from_millis(250);
const VIEW_MAX_AGE_CEILING: Duration = Duration::from_secs(5);
/// One request for result notifications lasts this long; a waiting sampler
/// renews it once less than `RESULT_WAIT_RENEW_BEFORE` is left.
const RESULT_WAIT_WINDOW: Duration = Duration::from_millis(250);
const RESULT_WAIT_RENEW_BEFORE: Duration = Duration::from_millis(100);
const COMPLETED_CLEANUP_INTERVAL: Duration = Duration::from_secs(1);
const COMPLETED_CLEANUP_BATCH_LIMIT: usize = 2048;
pub(crate) const MIN_BATCH_SIZE: usize = 16;
const DEFAULT_BATCH_SIZE_DEADBAND_RATIO: f64 = 0.15;
const DEFAULT_BATCH_SIZE_COOLDOWN_TICKS: u32 = 3;
const DEFAULT_MAX_BATCH_RETRIES: i32 = 3;
const DEFAULT_MAX_BATCH_RECLAIMS: i32 = 10;
// Four packets per worker amortize millisecond queue operations once each
// worker has roughly 200 ms of evaluation in the training window. Below that,
// retaining two rounds avoids making short windows transaction-bound.
const FOUR_ROUND_WINDOW_EVAL_MS_PER_WORKER: f64 = 200.0;
const FINE_WINDOW_EVAL_MS_PER_WORKER: f64 = 1000.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SamplerQueueConfig {
    /// Automatic policy selection applies only to feedback-requesting windows.
    #[serde(default)]
    pub training_scheduling: super::TrainingScheduling,
    /// Estimated useful evaluation work per training packet; zero disables the floor.
    #[serde(
        default = "default_min_training_batch_eval_ms",
        deserialize_with = "deserialize_min_training_batch_eval_ms"
    )]
    pub min_training_batch_eval_ms: f64,
    pub target_batch_eval_ms: f64,
    pub max_batch_size: usize,
    /// Upper bound for each new sampler draw; independent of evaluator batches.
    #[serde(default = "default_max_generation_size")]
    pub max_generation_size: std::num::NonZeroUsize,
    /// Disable adaptation; training boundaries and remaining budgets still cap batches.
    #[serde(default)]
    pub fixed_batch_size: Option<usize>,
    pub max_batches_per_tick: usize,
    pub max_insert_bundle_size: usize,
    pub max_concurrent_insert_tasks: usize,
    pub completed_batch_fetch_limit: usize,
    #[serde(default = "default_max_batch_retries")]
    pub max_batch_retries: i32,
    /// Lost claims (expired evaluator leases) at which a batch, and its task, fail.
    #[serde(default = "default_max_batch_reclaims")]
    pub max_batch_reclaims: i32,
}

impl SamplerQueueConfig {
    pub fn apply_tuning(&mut self, tuning: &SamplerQueueTuning) {
        apply_option(&mut self.training_scheduling, tuning.training_scheduling);
        apply_option(
            &mut self.min_training_batch_eval_ms,
            tuning.min_training_batch_eval_ms,
        );
        apply_option(
            &mut self.fixed_batch_size,
            tuning.fixed_batch_size.map(Some),
        );
        apply_option(&mut self.target_batch_eval_ms, tuning.target_batch_eval_ms);
        apply_option(&mut self.max_batch_size, tuning.max_batch_size);
        apply_option(&mut self.max_generation_size, tuning.max_generation_size);
    }

    fn effective_min_training_batch_eval_ms(&self) -> f64 {
        self.min_training_batch_eval_ms
            .max(0.0)
            .min(self.target_batch_eval_ms.max(0.0))
    }
}

fn default_min_training_batch_eval_ms() -> f64 {
    2.0
}

fn deserialize_min_training_batch_eval_ms<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<f64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if !value.is_finite() || value < 0.0 {
        return Err(serde::de::Error::custom(
            "min_training_batch_eval_ms must be finite and nonnegative",
        ));
    }
    Ok(value)
}

fn default_max_generation_size() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(262_144).unwrap()
}

fn apply_option<T>(destination: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *destination = value;
    }
}

pub struct SamplerQueue<S> {
    run_id: i32,
    task_id: i64,
    store: S,
    config: SamplerQueueConfig,
    checkpoint: SamplerQueueCheckpoint,
    pending_insert: VecDeque<(EvaluationBatch, bool)>,
    ready_processed: VecDeque<PreparedBatch>,
    prefetched: BTreeMap<i64, PreparedBatch>,
    fetch_cursor: Option<i64>,
    decode_slots: Arc<Semaphore>,
    insert_slots: Arc<Semaphore>,
    wake: Arc<Notify>,
    work_hint: Arc<WorkHintState>,
    work_notifier: JoinHandle<()>,
    result_notifier: JoinHandle<()>,
    result_revision: Arc<AtomicU64>,
    /// Until when the database announces results; see `waiting_for_results`.
    result_wait_until: Option<Instant>,
    result_wait_task: Option<ReadyTask<()>>,
    last_fetch_revision: u64,
    last_fetch_before: Option<i64>,
    last_fetch_at: Instant,
    last_counts_at: Instant,
    last_evaluators_at: Instant,
    fetch_paused: bool,
    refresh_counts_before_generation: bool,
    pending_insert_tasks: Vec<PendingInsertTask>,
    insert_error: Option<StoreError>,
    pending_processed_fetch: Option<PendingProcessedFetchTask>,
    pending_completed_cleanup: Option<PendingCompletedCleanupTask>,
    cleanup_backlog: Arc<AtomicBool>,
    cached_db_queue_counts: Option<BatchQueueCounts>,
    cached_tick_queue_counts: Option<BatchQueueCounts>,
    cached_active_evaluator_count: Option<usize>,
    blocker: Option<crate::core::QueueBlocker>,
    last_reclaim_at: Instant,
    last_view_release_at: Instant,
    last_completed_cleanup_at: Instant,
    batch_size_tune_cooldown_remaining: u32,
    eval_ms_per_sample: RollingMetric,
    training_batch_sizing: TrainingBatchSizing,
    training_schedule: super::training_schedule::TrainingSchedule,
    metrics: QueueMetricsState,
    pub(crate) busy: BusyTime,
    io: tokio::runtime::Handle,
}

/// Keep a finite training window divisible across workers, without recursively
/// shrinking chunks as its remaining sample count decreases.
#[derive(Default)]
struct TrainingBatchSizing {
    previous_remaining: Option<usize>,
    evaluators: usize,
    window_samples: usize,
}

impl TrainingBatchSizing {
    fn full_window_size(&self, remaining: usize, evaluators: usize) -> usize {
        if self
            .previous_remaining
            .is_some_and(|previous| remaining <= previous)
            && self.evaluators == evaluators
        {
            self.window_samples
        } else {
            remaining
        }
    }

    fn batch_size(
        &mut self,
        target: usize,
        remaining: Option<usize>,
        evaluators: usize,
        rounds: usize,
        minimum: usize,
    ) -> usize {
        match remaining {
            Some(remaining) if remaining > 0 && evaluators > 0 => {
                self.window_samples = self.full_window_size(remaining, evaluators);
                self.previous_remaining = Some(remaining);
                self.evaluators = evaluators;
                // Rounding the desired size down to the packet cap can leave
                // a partial worker round. Instead add enough complete rounds
                // to fit under that cap, using the original window size so the
                // tail does not recursively shrink. Recompute when tuning
                // changes the target, including after the initial probe.
                let capped_rounds = self
                    .window_samples
                    .div_ceil(target.max(1))
                    .div_ceil(evaluators);
                let packets = evaluators.saturating_mul(rounds.max(capped_rounds).max(1));
                target.min(self.window_samples.div_ceil(packets).max(minimum.max(1)))
            }
            _ => {
                self.previous_remaining = None;
                self.window_samples = 0;
                target
            }
        }
    }
}

/// Work committed since the last work notification.
struct WorkHintState {
    ready: Notify,
    /// Committed batches worth waiting for before notifying: about one round.
    target: AtomicUsize,
    /// Active evaluators; zero until counted.
    evaluators: AtomicUsize,
    committed: std::sync::Mutex<CommittedWork>,
    /// When a batch last went to a view, or the queue started (views of an
    /// earlier sampler may remain).
    last_view_at: std::sync::Mutex<Instant>,
}

impl Default for WorkHintState {
    fn default() -> Self {
        Self {
            ready: Notify::new(),
            target: AtomicUsize::new(1),
            evaluators: AtomicUsize::new(0),
            committed: Default::default(),
            last_view_at: std::sync::Mutex::new(Instant::now()),
        }
    }
}

#[derive(Default)]
struct CommittedWork {
    batches: usize,
    /// One entry per batch placed in an evaluator's view.
    views: Vec<String>,
}

impl WorkHintState {
    fn record(&self, batches: usize, views: &mut Vec<String>) {
        if !views.is_empty() {
            *self.last_view_at.lock().unwrap() = Instant::now();
        }
        let mut committed = self.committed.lock().unwrap();
        committed.batches += batches;
        committed.views.append(views);
        drop(committed);
        self.ready.notify_one();
    }

    fn committed_batches(&self) -> usize {
        self.committed.lock().unwrap().batches
    }
}

async fn notify_committed_work<S: crate::core::WorkQueueStore>(
    store: S,
    run_id: i32,
    state: Arc<WorkHintState>,
) {
    let interval = Duration::from_millis(2);
    let mut last_sent = None;
    loop {
        state.ready.notified().await;
        if state.committed_batches() == 0 {
            continue;
        }
        // Give each worker a chance to claim from the first commit wave. Once
        // the requested work slots are filled, there is no reason to wait longer.
        // A blocked insert must never keep already committed work asleep.
        let deadline = tokio::time::Instant::now() + interval;
        while state.committed_batches() < state.target.load(Ordering::Relaxed).max(1) {
            if tokio::time::timeout_at(deadline, state.ready.notified())
                .await
                .is_err()
            {
                break;
            }
        }
        // Keep the broadcast rate bounded even when many bundles commit at once.
        if let Some(last) = last_sent {
            tokio::time::sleep_until(last + interval).await;
        }
        let CommittedWork { batches, mut views } =
            std::mem::take(&mut *state.committed.lock().unwrap());
        // Batches outside a view are in the shared section. Zero evaluators
        // means the count is not known yet: wake everyone.
        let shared = batches.saturating_sub(views.len());
        views.sort_unstable();
        views.dedup();
        let hint = match state.evaluators.load(Ordering::Relaxed) {
            0 => crate::core::WorkHint::ALL,
            evaluators => crate::core::WorkHint::for_refill(shared, evaluators, views),
        };
        if let Err(error) = store.notify_work_available(run_id, hint).await {
            tracing::warn!(run_id, %error, "work notification failed; evaluators retain their safety poll");
        }
        last_sent = Some(tokio::time::Instant::now());
    }
}

const fn default_max_batch_retries() -> i32 {
    DEFAULT_MAX_BATCH_RETRIES
}

const fn default_max_batch_reclaims() -> i32 {
    DEFAULT_MAX_BATCH_RECLAIMS
}

struct PendingInsertTask {
    first_batch_id: i64,
    batch_count: usize,
    local_pending_at_start: usize,
    db_pending_at_start: Option<i64>,
    bundle: Arc<InsertBundle>,
    retry_attempt: u32,
    // None after a confirmed abort: retry starts only when the live queue is
    // driven again, after the supervisor has checked leases/control requests.
    handle: Option<ReadyTask<Result<InsertBatchesMetrics, StoreError>>>,
}

struct InsertBundle {
    batch_ids: Vec<i64>,
    batches: Vec<EvaluationBatch>,
    requires_training_values: bool,
}

fn insert_retry_delay(attempt: u32) -> Duration {
    if attempt == 0 {
        return Duration::ZERO;
    }
    let base = (100_u64 << (attempt - 1).min(6)).min(5_000);
    Duration::from_millis((base + rand::random_range(0..=base / 4)).min(5_000))
}

type PendingProcessedFetchTask =
    ReadyTask<Result<(crate::core::CompletedWindow, Duration), StoreError>>;

/// The scalar feedback is ready now; decoding/merging the accumulator may finish later.
#[derive(Debug)]
pub struct PreparedBatch {
    pub batch_id: i64,
    pub task_id: i64,
    pub requires_training_values: bool,
    pub batch_size: usize,
    pub feedback: Option<crate::sampling::Feedback>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub total_eval_time_ms: Option<f64>,
    pub worker_uuid: Option<String>,
    pub accumulator: ReadyTask<Result<crate::AccumulatorState, StoreError>>,
}

impl PreparedBatch {
    pub async fn finish(self) -> Result<CompletedBatch, StoreError> {
        let accumulator = self
            .accumulator
            .await
            .map_err(|e| StoreError::store(format!("accumulator decoder: {e}")))??;
        let result = crate::BatchResult::new(self.feedback, accumulator);
        result
            .validate_for_batch(self.batch_size, self.requires_training_values)
            .map_err(|e| StoreError::store(e.to_string()))?;
        Ok(CompletedBatch {
            batch_id: self.batch_id,
            task_id: self.task_id,
            requires_training_values: self.requires_training_values,
            batch_size: self.batch_size,
            result,
            completed_at: self.completed_at,
            total_eval_time_ms: self.total_eval_time_ms,
            worker_uuid: self.worker_uuid,
        })
    }
}

type PendingCompletedCleanupTask = ReadyTask<Result<Duration, StoreError>>;

pub struct QueueTickResult {
    pub completed: Vec<PreparedBatch>,
    pub queue_counts: BatchQueueCounts,
    pub queue_snapshot_duration: Duration,
    pub reclaim_duration: Option<Duration>,
    pub completed_cleanup_duration: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
pub struct QueueDiagnosticsSnapshot {
    pub queue_counts: BatchQueueCounts,
    pub active_evaluator_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct QueueMetricsState {
    fetch_completed_ms: WindowMetric,
    fetch_completed_batches: WindowMetric,
    fetch_completed_prefetch_fill_ratio: WindowMetric,
    insert_bundle_ms: WindowMetric,
    insert_bundle_batches: WindowMetric,
    insert_bundle_ms_per_batch: WindowMetric,
    insert_bundle_serialize_ms: WindowMetric,
    insert_bundle_payload_bytes: WindowMetric,
    insert_bundle_payload_bytes_per_batch: WindowMetric,
    insert_bundle_db_batches_ms: WindowMetric,
    insert_bundle_db_inputs_ms: WindowMetric,
    insert_bundle_commit_ms: WindowMetric,
    insert_bundle_local_pending_at_start: WindowMetric,
    insert_bundle_db_pending_at_start: WindowMetric,
}

impl<S> SamplerQueue<S>
where
    S: SamplerWorkerStore + Clone + Send + Sync + 'static,
{
    pub fn new(
        store: S,
        run_id: i32,
        task_id: i64,
        config: SamplerQueueConfig,
        mut checkpoint: SamplerQueueCheckpoint,
        io: tokio::runtime::Handle,
    ) -> Self {
        // Ids order results. Work issued later must sort after this task's
        // checkpoint cursor, also on a host whose clock is behind.
        if let Some(floor) = checkpoint
            .last_produced_batch_id
            .max(checkpoint.last_completed_batch_id)
        {
            crate::core::raise_batch_id_floor(floor);
        }
        let now = Instant::now();
        let max_batch_size = config.max_batch_size.max(MIN_BATCH_SIZE);
        checkpoint.batch_size_current = config
            .fixed_batch_size
            .unwrap_or(checkpoint.batch_size_current)
            .clamp(MIN_BATCH_SIZE, max_batch_size);
        let wake = Arc::new(Notify::new());
        let work_hint = Arc::new(WorkHintState::default());
        let work_notifier = io.spawn(notify_committed_work(
            store.clone(),
            run_id,
            work_hint.clone(),
        ));
        let result_revision = Arc::new(AtomicU64::new(0));
        let result_notifier =
            {
                let store = store.clone();
                let wake = wake.clone();
                let revision = result_revision.clone();
                io.spawn(async move {
                loop {
                    match store.wait_for_completed(run_id).await {
                        Ok(()) => { revision.fetch_add(1, Ordering::Relaxed); wake.notify_one(); }
                        Err(error) => {
                            tracing::warn!(run_id, %error, "result notification failed; retrying");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            })
            };
        let overdue = now.checked_sub(Duration::from_secs(2)).unwrap_or(now);
        Self {
            insert_slots: Arc::new(Semaphore::new(config.max_concurrent_insert_tasks.max(1))),
            decode_slots: Arc::new(Semaphore::new(2)),
            fetch_cursor: checkpoint.last_completed_batch_id,
            prefetched: BTreeMap::new(),
            wake,
            work_hint,
            work_notifier,
            result_notifier,
            result_revision,
            result_wait_until: None,
            result_wait_task: None,
            last_fetch_revision: 0,
            last_fetch_before: None,
            last_fetch_at: overdue,
            last_counts_at: overdue,
            last_evaluators_at: overdue,
            fetch_paused: false,
            refresh_counts_before_generation: false,
            run_id,
            task_id,
            store,
            config,
            checkpoint,
            pending_insert: VecDeque::new(),
            ready_processed: VecDeque::new(),
            pending_insert_tasks: Vec::new(),
            insert_error: None,
            pending_processed_fetch: None,
            pending_completed_cleanup: None,
            cleanup_backlog: Arc::new(AtomicBool::new(false)),
            cached_db_queue_counts: None,
            cached_tick_queue_counts: None,
            cached_active_evaluator_count: None,
            blocker: None,
            last_reclaim_at: now.checked_sub(RECLAIM_INTERVAL).unwrap_or(now),
            last_view_release_at: now,
            last_completed_cleanup_at: now.checked_sub(COMPLETED_CLEANUP_INTERVAL).unwrap_or(now),
            batch_size_tune_cooldown_remaining: 0,
            eval_ms_per_sample: RollingMetric::default(),
            training_batch_sizing: TrainingBatchSizing::default(),
            training_schedule: Default::default(),
            metrics: QueueMetricsState::default(),
            busy: BusyTime::default(),
            io,
        }
    }

    pub fn config(&self) -> &SamplerQueueConfig {
        &self.config
    }

    pub fn apply_config(&mut self, config: SamplerQueueConfig) {
        if self.config != config {
            self.training_schedule.reset();
        }
        self.config = config;
        self.checkpoint.batch_size_current = self
            .config
            .fixed_batch_size
            .unwrap_or(self.checkpoint.batch_size_current)
            .clamp(MIN_BATCH_SIZE, self.effective_max_batch_size());
        self.batch_size_tune_cooldown_remaining = 0;
    }

    pub fn checkpoint(&self) -> SamplerQueueCheckpoint {
        self.checkpoint.clone()
    }

    pub fn current_batch_size(&self) -> usize {
        self.checkpoint.batch_size_current
    }

    /// Expected evaluation time of one batch at the current size.
    fn batch_eval_time(&self) -> Option<Duration> {
        let ms = self.eval_ms_per_sample.value()?;
        Duration::try_from_secs_f64(ms * self.current_batch_size() as f64 / 1000.0).ok()
    }

    pub fn observe_completed_eval_batch(&mut self, batch_size: usize, total_eval_time_ms: f64) {
        if batch_size == 0 || !total_eval_time_ms.is_finite() || total_eval_time_ms <= 0.0 {
            return;
        }
        self.eval_ms_per_sample
            .observe_batch(total_eval_time_ms, batch_size);
        self.tune_batch_size();
    }

    pub fn runtime_metrics(&self) -> SamplerQueueRuntimeMetrics {
        SamplerQueueRuntimeMetrics {
            blocker: self.blocker.clone(),
            db_pending_batches: self.cached_db_queue_counts.map(|counts| counts.pending),
            db_claimed_batches: self.cached_db_queue_counts.map(|counts| counts.claimed),
            db_completed_batches: self.cached_db_queue_counts.map(|counts| counts.completed),
            local_pending_batches: self.pending_insert.len(),
            local_inflight_insert_tasks: self.pending_insert_tasks.len(),
            active_insert_tasks: self
                .config
                .max_concurrent_insert_tasks
                .max(1)
                .saturating_sub(self.insert_slots.available_permits()),
            local_inflight_insert_batches: self
                .pending_insert_tasks
                .iter()
                .map(|task| task.batch_count)
                .sum(),
            local_ready_processed_batches: self.ready_processed.len(),
            prefetched_completed_batches: self.prefetched.len(),
            rolling: SamplerQueueRollingAverages::default(),
        }
    }

    pub fn take_metrics_snapshot(&mut self) -> SamplerQueueRollingAverages {
        SamplerQueueRollingAverages {
            fetch_completed_ms: self.metrics.fetch_completed_ms.snapshot_and_reset(),
            fetch_completed_batches: self.metrics.fetch_completed_batches.snapshot_and_reset(),
            fetch_completed_prefetch_fill_ratio: self
                .metrics
                .fetch_completed_prefetch_fill_ratio
                .snapshot_and_reset(),
            insert_bundle_ms: self.metrics.insert_bundle_ms.snapshot_and_reset(),
            insert_bundle_batches: self.metrics.insert_bundle_batches.snapshot_and_reset(),
            insert_bundle_ms_per_batch: self
                .metrics
                .insert_bundle_ms_per_batch
                .snapshot_and_reset(),
            insert_bundle_serialize_ms: self
                .metrics
                .insert_bundle_serialize_ms
                .snapshot_and_reset(),
            insert_bundle_payload_bytes: self
                .metrics
                .insert_bundle_payload_bytes
                .snapshot_and_reset(),
            insert_bundle_payload_bytes_per_batch: self
                .metrics
                .insert_bundle_payload_bytes_per_batch
                .snapshot_and_reset(),
            insert_bundle_db_batches_ms: self
                .metrics
                .insert_bundle_db_batches_ms
                .snapshot_and_reset(),
            insert_bundle_db_inputs_ms: self
                .metrics
                .insert_bundle_db_inputs_ms
                .snapshot_and_reset(),
            insert_bundle_commit_ms: self.metrics.insert_bundle_commit_ms.snapshot_and_reset(),
            insert_bundle_local_pending_at_start: self
                .metrics
                .insert_bundle_local_pending_at_start
                .snapshot_and_reset(),
            insert_bundle_db_pending_at_start: self
                .metrics
                .insert_bundle_db_pending_at_start
                .snapshot_and_reset(),
        }
    }

    pub fn last_completed_batch_id(&self) -> Option<i64> {
        self.checkpoint.last_completed_batch_id
    }

    pub async fn queue_counts(&mut self) -> Result<BatchQueueCounts, StoreError> {
        let interval = self
            .batch_eval_time()
            .map(|batch| (batch / 4).clamp(Duration::from_millis(5), Duration::from_millis(250)))
            .unwrap_or(Duration::from_millis(25));
        let counts = if let Some(counts) = self.cached_db_queue_counts
            && self.last_counts_at.elapsed() < interval
        {
            counts
        } else {
            self.db_queue_counts().await?
        };
        Ok(self.queue_counts_with_local_buffer(counts))
    }

    pub(crate) async fn fresh_counts(&mut self) -> Result<BatchQueueCounts, StoreError> {
        let counts = self.db_queue_counts().await?;
        Ok(self.queue_counts_with_local_buffer(counts))
    }

    async fn db_queue_counts(&mut self) -> Result<BatchQueueCounts, StoreError> {
        let _io = self.busy.io();
        let counts = self
            .store
            .get_batch_queue_counts(
                self.run_id,
                Some(self.task_id),
                self.last_completed_batch_id(),
            )
            .await?;
        self.last_counts_at = Instant::now();
        self.refresh_counts_before_generation = false;
        self.cached_db_queue_counts = Some(counts);
        Ok(counts)
    }

    async fn reclaim_abandoned_batches(&self) -> Result<u64, StoreError> {
        let _io = self.busy.io();
        self.store
            .reclaim_abandoned_batches(self.run_id, self.config.max_batch_reclaims)
            .await
    }

    async fn cleanup_consumed_completed_batches(&self) -> Result<u64, StoreError> {
        let _io = self.busy.io();
        let Some(up_to_batch_id) = self.last_completed_batch_id() else {
            return Ok(0);
        };
        self.store
            .cleanup_consumed_completed_batches(
                self.run_id,
                up_to_batch_id,
                COMPLETED_CLEANUP_BATCH_LIMIT,
            )
            .await
    }

    pub async fn tick(&mut self) -> Result<QueueTickResult, StoreError> {
        self.prepare_processed().await?;
        let completed_cleanup_duration = self.drain_finished_completed_cleanup().await?;
        self.ensure_completed_cleanup_if_due();
        let reclaim_duration = self.reclaim_abandoned_batches_if_due().await?;
        self.release_stale_views_if_due().await?;
        let queue_snapshot_started = Instant::now();
        self.refresh_evaluator_count().await?;
        let queue_counts = self.queue_counts().await?;
        let queue_snapshot_duration = queue_snapshot_started.elapsed();
        self.cached_tick_queue_counts = Some(queue_counts);
        // Nothing fallible may follow removing these results. A transient count
        // or maintenance error must retain them for the next sampler tick.
        let completed = self.take_ready_processed();
        self.ensure_processed_prefetch();
        Ok(QueueTickResult {
            completed,
            queue_counts,
            queue_snapshot_duration,
            reclaim_duration,
            completed_cleanup_duration,
        })
    }

    pub async fn cleanup_completed_batches(&mut self) -> Result<Option<Duration>, StoreError> {
        if let Some(task) = self.pending_completed_cleanup.take() {
            let _ = self.consume_completed_cleanup_task(task).await?;
        }
        let Some(_) = self.last_completed_batch_id() else {
            return Ok(None);
        };
        let cleanup_started = Instant::now();
        self.cleanup_consumed_completed_batches().await?;
        self.last_completed_cleanup_at = Instant::now();
        Ok(Some(cleanup_started.elapsed()))
    }

    pub(crate) fn begin_training_draw(&mut self, samples: usize, remaining: Option<usize>) -> bool {
        let mode = if self.config.fixed_batch_size.is_some() {
            super::TrainingScheduling::Uniform
        } else {
            self.config.training_scheduling
        };
        self.training_schedule.begin_draw(
            self.checkpoint.last_produced_batch_id,
            samples,
            remaining,
            self.cached_active_evaluator_count.unwrap_or(0),
            mode,
        )
    }

    pub(crate) fn guided_training(&self) -> bool {
        self.config.fixed_batch_size.is_none() && self.training_schedule.current_is_guided()
    }

    pub(crate) fn observe_training_result(&mut self, batch: &PreparedBatch) {
        if batch.requires_training_values {
            self.training_schedule.observe(
                batch.batch_id,
                batch.batch_size,
                batch.worker_uuid.as_deref(),
                batch.total_eval_time_ms,
                self.cached_active_evaluator_count.unwrap_or(0),
                self.config.effective_min_training_batch_eval_ms(),
            );
        }
    }

    pub(crate) fn production_batch_size(&mut self, training_remaining: Option<usize>) -> usize {
        if self.config.fixed_batch_size.is_some() {
            return self.checkpoint.batch_size_current;
        }
        let evaluators = self.cached_active_evaluator_count.unwrap_or(0);
        if let Some(remaining) = training_remaining
            && self.guided_training()
        {
            let floor = self
                .eval_ms_per_sample
                .value()
                .filter(|ms| *ms > 0.0)
                .map(|ms| (self.config.effective_min_training_batch_eval_ms() / ms).ceil() as usize)
                .unwrap_or(MIN_BATCH_SIZE);
            return super::training_schedule::guided_packet_size(
                remaining,
                evaluators,
                self.checkpoint.batch_size_current,
                floor,
            );
        }
        let work_per_worker_ms = training_remaining
            .filter(|remaining| *remaining > 0 && evaluators > 0)
            .zip(self.eval_ms_per_sample.value())
            .map(|(remaining, ms)| {
                let samples = self
                    .training_batch_sizing
                    .full_window_size(remaining, evaluators);
                ms * samples as f64 / evaluators as f64
            })
            .unwrap_or(0.0);
        // Extra balancing opportunities pay off for costly, variable packets;
        // uniform expensive work needs only the four complete rounds below.
        let fine_window = work_per_worker_ms >= FINE_WINDOW_EVAL_MS_PER_WORKER
            && self
                .eval_ms_per_sample
                .value()
                .is_some_and(|mean| mean > 0.0 && self.eval_ms_per_sample.std_dev() / mean > 0.05);
        let rounds = match self.eval_ms_per_sample.value() {
            _ if fine_window => 16,
            _ if work_per_worker_ms >= FOUR_ROUND_WINDOW_EVAL_MS_PER_WORKER => 4,
            Some(mean) if mean > 0.0 && self.eval_ms_per_sample.std_dev() / mean > 0.5 => 4,
            _ => 2,
        };
        let balanced = self.training_batch_sizing.batch_size(
            self.checkpoint.batch_size_current,
            training_remaining,
            evaluators,
            rounds,
            // A sample-count floor can prevent balancing expensive small
            // windows. The useful-work floor below still limits queue overhead.
            if fine_window { 1 } else { MIN_BATCH_SIZE },
        );
        // Do not turn microsecond work into dozens of database round trips just
        // to occupy every worker. The transport budget and fixed-size override
        // still apply; each draw/window is clipped by GenerationBuffer.
        let useful = match (training_remaining, self.eval_ms_per_sample.value()) {
            (Some(_), Some(ms)) if ms > 0.0 => {
                let minimum_ms = self.config.effective_min_training_batch_eval_ms();
                (minimum_ms / ms).ceil() as usize
            }
            _ => 0,
        };
        balanced.max(useful.min(self.checkpoint.batch_size_current))
    }

    pub(crate) async fn needs_generation(
        &mut self,
        counts: BatchQueueCounts,
    ) -> Result<bool, StoreError> {
        self.refresh_evaluator_count().await?;
        let evaluators = self.cached_active_evaluator_count.unwrap_or(0);
        let counts = if self.refresh_counts_before_generation {
            self.queue_counts().await?
        } else {
            counts
        };
        self.cached_tick_queue_counts = Some(counts);
        Ok(evaluators > 0 && (counts.pending.max(0) as usize) < evaluators)
    }

    async fn refresh_evaluator_count(&mut self) -> Result<(), StoreError> {
        if self.cached_active_evaluator_count.is_none()
            || self.last_evaluators_at.elapsed() >= Duration::from_secs(1)
        {
            let _io = self.busy.io();
            let evaluators = self
                .store
                .count_active_evaluator_nodes(self.run_id)
                .await?
                .max(0) as usize;
            self.cached_active_evaluator_count = Some(evaluators);
            self.work_hint
                .evaluators
                .store(evaluators, Ordering::Relaxed);
            self.last_evaluators_at = Instant::now();
        }
        Ok(())
    }

    pub(crate) fn invalidate_counts(&mut self) {
        self.cached_db_queue_counts = None;
    }
    pub(crate) fn feedback_arrived(&mut self) {
        self.invalidate_counts();
        self.refresh_counts_before_generation = true;
    }
    pub(crate) fn wake_notification(&self) -> Arc<Notify> {
        self.wake.clone()
    }
    pub(crate) fn pause_fetch(&mut self, paused: bool) {
        self.fetch_paused = paused;
    }

    pub fn diagnostics_snapshot(&self) -> Option<QueueDiagnosticsSnapshot> {
        self.cached_tick_queue_counts
            .map(|queue_counts| QueueDiagnosticsSnapshot {
                queue_counts,
                active_evaluator_count: self.cached_active_evaluator_count,
            })
    }

    pub fn target_pending_batches(&self, active_evaluator_count: usize) -> Option<usize> {
        Some(active_evaluator_count)
    }

    pub fn ingest(&mut self, batches: Vec<EvaluationBatch>, requires_feedback: bool) {
        // Each evaluator can hold an active packet and one prefetched packet.
        // Waking a continuously refilled pool after only one round invites
        // empty prefetch claims while the next insertion bundle is committing.
        let committed_round = self
            .cached_active_evaluator_count
            .unwrap_or(2)
            .max(1)
            .saturating_mul(if requires_feedback && self.guided_training() {
                1
            } else {
                2
            })
            .min(self.local_unpersisted_batches() + batches.len())
            .max(1);
        self.work_hint
            .target
            .store(committed_round, Ordering::Relaxed);
        if let Some(remaining) = &mut self.training_batch_sizing.previous_remaining {
            *remaining = remaining
                .saturating_sub(batches.iter().map(|batch| batch.samples.nr_samples).sum());
        }
        self.pending_insert
            .extend(batches.into_iter().map(|batch| (batch, requires_feedback)));
        self.ensure_insert_pump();
    }

    fn local_unpersisted_batches(&self) -> usize {
        self.pending_insert.len()
            + self
                .pending_insert_tasks
                .iter()
                .map(|task| task.batch_count)
                .sum::<usize>()
    }

    fn snapshot_insert_bundle_start_state(&self) -> (usize, Option<i64>) {
        (
            self.pending_insert.len(),
            self.cached_db_queue_counts
                .map(|db_counts| db_counts.pending.max(0)),
        )
    }

    fn observe_insert_bundle_start_state(
        &mut self,
        local_pending_at_start: usize,
        db_pending_at_start: Option<i64>,
    ) {
        self.metrics
            .insert_bundle_local_pending_at_start
            .observe(local_pending_at_start as f64);
        if let Some(db_pending) = db_pending_at_start {
            self.metrics
                .insert_bundle_db_pending_at_start
                .observe(db_pending as f64);
        }
    }

    /// Keep the public result accessor on the same error-safe handoff path as a tick.
    pub async fn get_processed(&mut self) -> Result<Vec<PreparedBatch>, StoreError> {
        Ok(self.tick().await?.completed)
    }

    async fn prepare_processed(&mut self) -> Result<(), StoreError> {
        self.drain_finished_insert().await?;
        self.ensure_insert_pump();
        self.drain_finished_processed_fetch().await?;
        self.ensure_processed_prefetch();

        if !self.ready_processed.is_empty() {
            // Refresh after observing new results, before handing them off. The
            // handoff itself does not change the database queue state.
            self.invalidate_counts();
        }
        Ok(())
    }

    pub(crate) async fn get_processed_ready(&mut self) -> Result<Vec<PreparedBatch>, StoreError> {
        self.drain_finished_insert().await?;
        self.ensure_insert_pump();
        self.drain_finished_processed_fetch().await?;
        if !self.ready_processed.is_empty() {
            self.invalidate_counts();
        }
        Ok(self.take_ready_processed())
    }

    pub(crate) async fn finish_background_maintenance(&mut self) -> Result<(), StoreError> {
        if let Some(task) = self.pending_processed_fetch.take() {
            task.abort();
        }
        if let Some(task) = self.pending_completed_cleanup.take() {
            // Dropping the Rust future does not cancel a PostgreSQL DELETE. Join
            // it before checkpointing or starting another cleanup on these rows.
            self.consume_completed_cleanup_task(task).await?;
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> Result<(), StoreError> {
        let result = self.flush_inserts().await;
        if result.is_err() {
            // A pause/shutdown may drop the queue after a failed flush. Settle
            // other writes first, and retain confirmed-aborted inputs dormant;
            // do not leave detached transactions racing checkpoint recovery.
            while let Some(index) = self
                .pending_insert_tasks
                .iter()
                .position(|task| task.handle.is_some())
            {
                let task = self.pending_insert_tasks.swap_remove(index);
                if let Err(error) = self.consume_insert_task(task).await
                    && self.insert_error.is_some()
                {
                    return Err(error);
                }
            }
        }
        result
    }

    async fn flush_inserts(&mut self) -> Result<(), StoreError> {
        loop {
            self.drain_finished_insert().await?;
            if self.pending_insert_tasks.is_empty() && self.pending_insert.is_empty() {
                break;
            }
            self.ensure_insert_pump();
            if self.pending_insert_tasks.is_empty() {
                break;
            }
            let task = self.pending_insert_tasks.swap_remove(0);
            self.consume_insert_task(task).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn mark_processed(&mut self, processed: &[PreparedBatch]) {
        if let Some(last) = processed.last() {
            self.checkpoint.last_completed_batch_id = Some(last.batch_id);
        }
        self.ensure_completed_cleanup_if_due();
    }

    pub(crate) fn queue_counts_with_local_buffer(
        &self,
        queue_counts: BatchQueueCounts,
    ) -> BatchQueueCounts {
        BatchQueueCounts {
            pending: queue_counts
                .pending
                .saturating_add(self.local_unpersisted_batches() as i64),
            claimed: queue_counts.claimed,
            completed: queue_counts.completed,
            failed: queue_counts.failed,
        }
    }

    /// View batches whose evaluator left, or did not claim them in about two
    /// batch durations, go to the shared section and wake its claimers. An
    /// evaluator only receives view batches while it has a free slot, so this
    /// rarely moves anything.
    async fn release_stale_views_if_due(&mut self) -> Result<(), StoreError> {
        // Every view is at most the ceiling old when released, so once none
        // was handed out for longer than that, there is nothing to release.
        if self.last_view_release_at.elapsed() < VIEW_RELEASE_INTERVAL
            || self.work_hint.last_view_at.lock().unwrap().elapsed()
                > VIEW_MAX_AGE_CEILING + VIEW_RELEASE_INTERVAL
        {
            return Ok(());
        }
        self.last_view_release_at = Instant::now();
        let max_age = self
            .batch_eval_time()
            .map(|batch| batch.saturating_mul(2))
            .unwrap_or(VIEW_MAX_AGE_FLOOR)
            .clamp(VIEW_MAX_AGE_FLOOR, VIEW_MAX_AGE_CEILING);
        let released = {
            let _io = self.busy.io();
            self.store.release_stale_views(self.run_id, max_age).await?
        };
        if released > 0 {
            self.work_hint.record(released as usize, &mut Vec::new());
        }
        Ok(())
    }

    async fn reclaim_abandoned_batches_if_due(&mut self) -> Result<Option<Duration>, StoreError> {
        if self.last_reclaim_at.elapsed() < RECLAIM_INTERVAL {
            return Ok(None);
        }
        let reclaim_started = Instant::now();
        self.reclaim_abandoned_batches().await?;
        let _io = self.busy.io();
        self.blocker = self
            .store
            .get_queue_blocker(self.run_id, self.task_id, self.last_completed_batch_id())
            .await?;
        self.last_reclaim_at = Instant::now();
        Ok(Some(reclaim_started.elapsed()))
    }

    fn ensure_completed_cleanup_if_due(&mut self) {
        if self.pending_completed_cleanup.is_some() {
            return;
        }
        let Some(up_to_batch_id) = self.last_completed_batch_id() else {
            return;
        };
        if self.last_completed_cleanup_at.elapsed() < COMPLETED_CLEANUP_INTERVAL
            && !self.cleanup_backlog.load(Ordering::Relaxed)
        {
            return;
        }
        self.cleanup_backlog.store(false, Ordering::Relaxed);
        let backlog = self.cleanup_backlog.clone();
        let busy = self.busy.clone();
        let store = self.store.clone();
        let run_id = self.run_id;
        self.pending_completed_cleanup =
            Some(ReadyTask::spawn(&self.io, self.wake.clone(), async move {
                let _io = busy.io();
                let started = Instant::now();
                let deleted = store
                    .cleanup_consumed_completed_batches(
                        run_id,
                        up_to_batch_id,
                        COMPLETED_CLEANUP_BATCH_LIMIT,
                    )
                    .await?;
                // Continue bounded chunks while saturated; a fixed 2,048/s cleanup
                // limit otherwise lets fast fixed-packet inference accumulate rows.
                backlog.store(
                    deleted == COMPLETED_CLEANUP_BATCH_LIMIT as u64,
                    Ordering::Relaxed,
                );
                Ok(started.elapsed())
            }));
    }

    async fn drain_finished_completed_cleanup(&mut self) -> Result<Option<Duration>, StoreError> {
        let Some(task) = self.pending_completed_cleanup.as_ref() else {
            return Ok(None);
        };
        if !task.is_finished() {
            return Ok(None);
        }
        let task = self
            .pending_completed_cleanup
            .take()
            .expect("checked pending completed cleanup");
        self.consume_completed_cleanup_task(task).await.map(Some)
    }

    async fn consume_completed_cleanup_task(
        &mut self,
        task: PendingCompletedCleanupTask,
    ) -> Result<Duration, StoreError> {
        match task.await {
            Ok(Ok(duration)) => {
                self.last_completed_cleanup_at = Instant::now();
                Ok(duration)
            }
            Ok(Err(err)) => Err(err),
            Err(err) => Err(StoreError::store(format!(
                "sampler queue completed cleanup task failed: {err}"
            ))),
        }
    }

    fn ensure_processed_prefetch(&mut self) {
        if self.fetch_paused
            || !self.ready_processed.is_empty()
            || self.pending_processed_fetch.is_some()
        {
            return;
        }
        let revision = self.result_revision.load(Ordering::Relaxed);
        // A completion notice can precede collection of the insert ACK. If a
        // previous fetch excluded that bundle, releasing its ordering barrier
        // must trigger another fetch even if no further result notice arrives.
        let before_batch_id = self
            .pending_insert_tasks
            .iter()
            .map(|task| task.first_batch_id)
            .min();
        let barrier_advanced = match (self.last_fetch_before, before_batch_id) {
            (Some(previous), Some(current)) => current > previous,
            (Some(_), None) => true,
            _ => false,
        };
        if self.last_fetch_at.elapsed() < Duration::from_millis(50)
            && revision == self.last_fetch_revision
            && !barrier_advanced
        {
            return;
        }
        self.last_fetch_at = Instant::now();
        self.last_fetch_revision = revision;
        self.last_fetch_before = before_batch_id;
        let busy = self.busy.clone();
        let store = self.store.clone();
        let run_id = self.run_id;
        let task_id = self.task_id;
        let fetch_limit = self.config.completed_batch_fetch_limit.max(1);
        let after_batch_id = self.fetch_cursor;
        // Exclude every uncommitted/uncertain bundle before selecting the window.
        let before_batch_id = before_batch_id.unwrap_or_else(|| next_batch_ids(1)[0]);
        let cached: Vec<_> = self.prefetched.keys().copied().collect();
        self.pending_processed_fetch =
            Some(ReadyTask::spawn(&self.io, self.wake.clone(), async move {
                let _io = busy.io();
                let started = Instant::now();
                let result = store
                    .fetch_completed_window(
                        run_id,
                        task_id,
                        fetch_limit,
                        after_batch_id,
                        before_batch_id,
                        &cached,
                    )
                    .await;
                result.map(|batches| (batches, started.elapsed()))
            }));
    }

    fn ensure_insert_pump(&mut self) {
        // Queue all already-generated bundles. Permits bound active transactions;
        // releasing one starts the next write without a sampler tick.
        while !self.pending_insert.is_empty() {
            let (local_pending_at_start, db_pending_at_start) =
                self.snapshot_insert_bundle_start_state();

            let bundle_size = self.config.max_insert_bundle_size.max(1);
            let requires_training_values = self.pending_insert.front().unwrap().1;
            let batch_count = self
                .pending_insert
                .iter()
                .take(bundle_size)
                .take_while(|(_, feedback)| *feedback == requires_training_values)
                .count();
            let batches = self
                .pending_insert
                .drain(..batch_count)
                .map(|(batch, _)| batch)
                .collect::<Vec<_>>();
            let batch_ids = next_batch_ids(batch_count);
            self.checkpoint.last_produced_batch_id = batch_ids.last().copied();
            let task = self.spawn_insert_task(
                Arc::new(InsertBundle {
                    batch_ids,
                    batches,
                    requires_training_values,
                }),
                local_pending_at_start,
                db_pending_at_start,
                0,
            );
            self.pending_insert_tasks.push(task);
        }
    }

    fn spawn_insert_task(
        &self,
        bundle: Arc<InsertBundle>,
        local_pending_at_start: usize,
        db_pending_at_start: Option<i64>,
        retry_attempt: u32,
    ) -> PendingInsertTask {
        let busy = self.busy.clone();
        let store = self.store.clone();
        let run_id = self.run_id;
        let task_id = self.task_id;
        let input = bundle.clone();
        let delay = insert_retry_delay(retry_attempt);
        let slots = self.insert_slots.clone();
        let work_hint = self.work_hint.clone();
        PendingInsertTask {
            first_batch_id: bundle.batch_ids[0],
            batch_count: bundle.batches.len(),
            local_pending_at_start,
            db_pending_at_start,
            bundle,
            retry_attempt,
            handle: Some(ReadyTask::spawn(&self.io, self.wake.clone(), async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let permit = slots
                    .acquire_owned()
                    .await
                    .map_err(|_| StoreError::store("insertion queue closed"))?;
                let _io = busy.io();
                let result = store
                    .insert_batches(
                        run_id,
                        task_id,
                        input.requires_training_values,
                        &input.batch_ids,
                        &input.batches,
                    )
                    .await;
                drop(permit);
                result.map(|mut outcome| {
                    work_hint.record(input.batches.len(), &mut outcome.views);
                    outcome.metrics
                })
            })),
        }
    }

    async fn drain_finished_insert(&mut self) -> Result<(), StoreError> {
        if let Some(error) = &self.insert_error {
            return Err(error.clone());
        }
        let mut index = 0;
        while index < self.pending_insert_tasks.len() {
            if self.pending_insert_tasks[index].handle.is_none() {
                let task = &self.pending_insert_tasks[index];
                let retry = self.spawn_insert_task(
                    task.bundle.clone(),
                    task.local_pending_at_start,
                    task.db_pending_at_start,
                    task.retry_attempt,
                );
                self.pending_insert_tasks[index] = retry;
            }
            if !self.pending_insert_tasks[index]
                .handle
                .as_ref()
                .unwrap()
                .is_finished()
            {
                index += 1;
                continue;
            }

            let task = self.pending_insert_tasks.swap_remove(index);
            self.consume_insert_task(task).await?;
        }

        Ok(())
    }

    async fn consume_insert_task(&mut self, mut task: PendingInsertTask) -> Result<(), StoreError> {
        let outcome = task
            .handle
            .take()
            .expect("insertion was started before consuming it")
            .await
            .map_err(|err| StoreError::store(format!("sampler queue insert task failed: {err}")))
            .and_then(|result| result);
        let metrics = match outcome {
            Ok(metrics) => metrics,
            Err(error) if error.is_retryable_transaction() => {
                let attempt = task.retry_attempt.saturating_add(1);
                tracing::warn!(run_id = self.run_id, task_id = self.task_id,
                    first_batch_id = task.first_batch_id, attempt, error = %error,
                    "sampler insert transaction aborted; retrying the same batch IDs and payload");
                task.retry_attempt = attempt;
                self.pending_insert_tasks.push(task);
                // Keep the failed insertion as an ordering barrier. Let the
                // supervisor check leases and controls between attempts, without
                // poisoning the queue or discarding the live sampler state.
                return Err(error);
            }
            Err(error) => {
                // The transaction may have committed before the connection failed.
                // Neither continuing nor saving these live cursors is safe. Settle
                // all writes before restoring the last durable checkpoint.
                let error = if error.is_database_error() {
                    StoreError::retry_activation(format!("uncertain sampler insert: {error}"))
                } else {
                    error
                };
                self.insert_error = Some(error.clone());
                for pending in self.pending_insert_tasks.drain(..) {
                    if let Some(handle) = pending.handle {
                        let _ = handle.await;
                    }
                }
                let _ = self.finish_background_maintenance().await;
                return Err(error);
            }
        };
        self.observe_insert_bundle_start_state(
            task.local_pending_at_start,
            task.db_pending_at_start,
        );
        self.metrics.insert_bundle_ms.observe(metrics.end_to_end_ms);
        self.metrics
            .insert_bundle_batches
            .observe(task.batch_count as f64);
        if task.batch_count > 0 {
            self.metrics.insert_bundle_ms_per_batch.observe_weighted(
                metrics.end_to_end_ms / task.batch_count as f64,
                task.batch_count,
            );
            self.metrics
                .insert_bundle_payload_bytes_per_batch
                .observe_weighted(
                    metrics.payload_bytes as f64 / task.batch_count as f64,
                    task.batch_count,
                );
        }
        self.observe_insert_bundle_store_metrics(&metrics);
        self.invalidate_counts();
        Ok(())
    }

    fn observe_insert_bundle_store_metrics(&mut self, metrics: &InsertBatchesMetrics) {
        self.metrics
            .insert_bundle_serialize_ms
            .observe(metrics.serialize_ms);
        self.metrics
            .insert_bundle_payload_bytes
            .observe(metrics.payload_bytes as f64);
        self.metrics
            .insert_bundle_db_batches_ms
            .observe(metrics.insert_batches_exec_ms);
        self.metrics
            .insert_bundle_db_inputs_ms
            .observe(metrics.insert_inputs_exec_ms);
        self.metrics
            .insert_bundle_commit_ms
            .observe(metrics.commit_ms);
    }

    async fn drain_finished_processed_fetch(&mut self) -> Result<(), StoreError> {
        let Some(task) = self.pending_processed_fetch.as_ref() else {
            return Ok(());
        };
        if !task.is_finished() {
            return Ok(());
        }

        let task = self
            .pending_processed_fetch
            .take()
            .expect("checked pending processed fetch");
        self.consume_processed_fetch_task(task).await
    }

    async fn consume_processed_fetch_task(
        &mut self,
        task: PendingProcessedFetchTask,
    ) -> Result<(), StoreError> {
        let (completed, duration) = match task.await {
            Ok(Ok(completed)) => completed,
            Ok(Err(err)) => return Err(err),
            Err(err) => {
                return Err(StoreError::store(format!(
                    "sampler queue completed-batch fetch task failed: {err}"
                )));
            }
        };
        self.metrics.fetch_completed_ms.observe_duration(duration);
        self.metrics
            .fetch_completed_batches
            .observe(completed.completed.len() as f64);
        let fetch_limit = self.config.completed_batch_fetch_limit.max(1) as f64;
        self.metrics
            .fetch_completed_prefetch_fill_ratio
            .observe((completed.completed.len() as f64 / fetch_limit).clamp(0.0, 1.0));
        for batch in completed.completed {
            if Some(batch.batch_id) <= self.fetch_cursor
                || self.prefetched.contains_key(&batch.batch_id)
            {
                continue;
            }
            let slots = self.decode_slots.clone();
            let payload = batch.accumulator;
            let accumulator = ReadyTask::spawn(&self.io, self.wake.clone(), async move {
                let _permit = slots
                    .acquire_owned()
                    .await
                    .map_err(|_| StoreError::store("decoder queue closed"))?;
                tokio::task::spawn_blocking(move || {
                    let _trace = crate::utils::pipeline_trace::Span::new(
                        "result_decode",
                        batch.task_id,
                        batch.batch_id,
                        batch.batch_size,
                    );
                    payload.decode()
                })
                .await
                .map_err(|e| StoreError::store(format!("accumulator decoding worker: {e}")))
                .and_then(|result| result)
            });
            self.prefetched.insert(
                batch.batch_id,
                PreparedBatch {
                    batch_id: batch.batch_id,
                    task_id: batch.task_id,
                    requires_training_values: batch.requires_training_values,
                    batch_size: batch.batch_size,
                    feedback: batch.feedback,
                    completed_at: batch.completed_at,
                    total_eval_time_ms: batch.total_eval_time_ms,
                    worker_uuid: batch.worker_uuid,
                    accumulator,
                },
            );
        }
        for id in completed.batch_ids {
            if Some(id) <= self.fetch_cursor {
                continue;
            }
            let Some(batch) = self.prefetched.remove(&id) else {
                break;
            };
            self.ready_processed.push_back(batch);
        }
        if !self.ready_processed.is_empty() {
            self.last_fetch_at = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        }
        Ok(())
    }

    fn tune_batch_size(&mut self) {
        if let Some(size) = self.config.fixed_batch_size {
            self.checkpoint.batch_size_current =
                size.clamp(MIN_BATCH_SIZE, self.effective_max_batch_size());
            return;
        }
        let Some(eval_ms_per_sample) = self.eval_ms_per_sample.value() else {
            return;
        };
        if self.batch_size_tune_cooldown_remaining > 0 {
            self.batch_size_tune_cooldown_remaining -= 1;
            return;
        }
        if self.config.target_batch_eval_ms <= 0.0 || !self.config.target_batch_eval_ms.is_finite()
        {
            return;
        }
        let current_eval_batch_ms = eval_ms_per_sample * self.checkpoint.batch_size_current as f64;
        if current_eval_batch_ms <= 0.0 || !current_eval_batch_ms.is_finite() {
            return;
        }
        let ratio = self.config.target_batch_eval_ms / current_eval_batch_ms;
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        let deadband = DEFAULT_BATCH_SIZE_DEADBAND_RATIO;
        let lower = 1.0 - deadband;
        let upper = 1.0 + deadband;
        if ratio >= lower && ratio <= upper {
            return;
        }
        let next = ((self.checkpoint.batch_size_current as f64) * ratio).round() as usize;
        let next = next.clamp(MIN_BATCH_SIZE, self.effective_max_batch_size());
        if next == self.checkpoint.batch_size_current {
            return;
        }
        self.checkpoint.batch_size_current = next;
        self.batch_size_tune_cooldown_remaining = DEFAULT_BATCH_SIZE_COOLDOWN_TICKS;
    }

    /// While batches are out, ask the database to announce results for the
    /// next `RESULT_WAIT_WINDOW`, renewing near its end. Without notices the
    /// sampler fetches every 50 ms. A result committed before the request took
    /// effect was not announced, so fetch once more after it.
    pub(crate) fn waiting_for_results(&mut self) {
        let outstanding = self.checkpoint.last_produced_batch_id > self.fetch_cursor;
        let now = Instant::now();
        if !outstanding
            || self
                .result_wait_task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            || self
                .result_wait_until
                .is_some_and(|until| until > now + RESULT_WAIT_RENEW_BEFORE)
        {
            return;
        }
        self.result_wait_until = Some(now + RESULT_WAIT_WINDOW);
        let store = self.store.clone();
        let busy = self.busy.clone();
        let run_id = self.run_id;
        let revision = self.result_revision.clone();
        self.result_wait_task = Some(ReadyTask::spawn(&self.io, self.wake.clone(), async move {
            let _io = busy.io();
            match store.await_results(run_id, RESULT_WAIT_WINDOW).await {
                Ok(()) => {
                    revision.fetch_add(1, Ordering::Relaxed);
                }
                // Without notices, the 50 ms fetch still finds every result.
                Err(error) => {
                    tracing::debug!(run_id, %error, "result wait request failed")
                }
            }
        }));
    }

    fn take_ready_processed(&mut self) -> Vec<PreparedBatch> {
        let ready: Vec<_> = self.ready_processed.drain(..).collect();
        if let Some(last) = ready.last() {
            self.fetch_cursor = Some(last.batch_id);
        }
        ready
    }

    pub(crate) fn mark_merged(&mut self, batch_id: i64) {
        self.checkpoint.last_completed_batch_id = Some(batch_id);
        self.ensure_completed_cleanup_if_due();
    }

    fn effective_max_batch_size(&self) -> usize {
        self.config.max_batch_size.max(MIN_BATCH_SIZE)
    }
}

impl<S> Drop for SamplerQueue<S> {
    fn drop(&mut self) {
        self.work_notifier.abort();
        self.result_notifier.abort();
        if let Some(task) = &self.result_wait_task {
            task.abort();
        }
        self.insert_slots.close();
        self.decode_slots.close();
        if let Some(fetch) = &self.pending_processed_fetch {
            fetch.abort();
        }
    }
}

#[cfg(test)]
mod tests;
