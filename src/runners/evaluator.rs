//! Evaluator worker runner orchestration.
#![allow(clippy::too_many_arguments)]
use crate::evaluation::EvaluatorBatch;

use crate::core::{
    BatchClaim, BatchFailOutcome, BatchTransformConfig, EngineError, EvaluatorConfig,
    EvaluatorPerformanceMetrics, EvaluatorPerformanceSnapshot, EvaluatorWorkerStore, StoreError,
};
use crate::evaluation::{BatchResult, EvalBatchOptions, Evaluator, Materializer};
use crate::runners::busy_time::BusyTime;
use crate::runners::process_memory::current_rss_bytes;
use crate::runners::rolling_metric::RollingMetric;
use crate::runners::stage_context::resolve_stage_context;
use crate::utils::domain::Domain;
use serde::{Deserialize, Serialize};
use std::{
    any::Any,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::task::JoinHandle;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvaluatorRunnerParams {
    pub performance_snapshot_interval_ms: u64,
}

#[derive(Debug, Error)]
pub enum EvaluatorRunnerError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub struct EvaluatorRunner<S> {
    run_id: i32,
    node_name: String,
    evaluator: Box<dyn Evaluator>,
    evaluator_config: EvaluatorConfig,
    domain: Domain,
    current_task_id: Option<i64>,
    materializer: Option<Box<dyn Materializer>>,
    prefetch_buffer: LatentPrefetchBuffer<S>,
    submit_buffer: ResultSubmitBuffer<S>,
    active_batch: Option<ActiveBatch>,
    last_claim_reconciliation: Instant,
    draining: bool,
    performance_snapshot_interval: Duration,
    last_snapshot_at: Instant,
    /// At most one report publishes in the background; see `publish_performance`.
    pending_report: Option<PendingReport>,
    epoch: String,
    report_task_id: Option<i64>,
    report_generation: i64,
    report_sequence: u64,
    epoch_started_at: chrono::DateTime<chrono::Utc>,
    cumulative: crate::core::models::EvaluatorCumulativeMetrics,
    batches_completed_total: i64,
    samples_evaluated_total: i64,
    rolling: EvaluatorRollingAverages,
    busy: BusyTime,
    counters: EvaluatorPipelineCounters,
    store: S,
    current_batch_transforms: Vec<Box<dyn crate::evaluation::BatchTransform>>,
    max_batch_retries: i32,
    max_batch_reclaims: i32,
}

struct TaskRuntimeContext {
    evaluator_config: EvaluatorConfig,
    materializer: Box<dyn Materializer>,
    batch_transforms: Vec<Box<dyn crate::evaluation::BatchTransform>>,
}

#[derive(Debug, Clone, Default)]
struct EvaluatorRollingAverages {
    total_ms_per_sample: RollingMetric,
    fetch_ms_per_sample: RollingMetric,
    fetch_stall_ms_per_sample: RollingMetric,
    evaluate_ms_per_sample: RollingMetric,
    materialization_ms_per_sample: RollingMetric,
    submit_ms_per_sample: RollingMetric,
    submit_stall_ms_per_sample: RollingMetric,
}

#[derive(Debug, Clone, Default)]
struct EvaluatorPipelineCounters {
    fetch_attempts: i64,
    fetch_hits: i64,
    fetch_stalls: i64,
    queue_starved_attempts: i64,
    submit_attempts: i64,
    submit_slot_hits: i64,
    submit_stalls: i64,
}

struct PopOutcome {
    claimed: Option<BatchClaim>,
    hit: bool,
    stalled: bool,
    wait_time_ms: f64,
}

/// Idle evaluators back off between empty claims, from `CLAIM_BACKOFF_MIN` up
/// to about one claim per second; a work notification still claims at once.
const CLAIM_BACKOFF_MIN_MS: u64 = 50;
const CLAIM_BACKOFF_MAX_MS: u64 = 1000;
/// Longest a tick waits for a claim before control polls and telemetry run;
/// the claim request keeps waiting for work in the background.
const CLAIM_TICK_WAIT: Duration = Duration::from_millis(100);

/// Jittered so evaluators that went idle together do not poll in step.
fn claim_backoff(empty_claims: u32) -> Duration {
    let base = (CLAIM_BACKOFF_MIN_MS << empty_claims.min(5)).min(CLAIM_BACKOFF_MAX_MS);
    Duration::from_millis(rand::random_range(base / 2..=base))
}

struct LatentPrefetchBuffer<S> {
    busy: BusyTime,
    run_id: i32,
    node_uuid: String,
    ready_batch: Option<BatchClaim>,
    /// Consecutive claim requests that found no work.
    empty_claims: u32,
    // Retained across a failed/ambiguous claim request; retries recover the same row.
    claim_token: Option<String>,
    pending_prefetch: Option<JoinHandle<Result<Option<BatchClaim>, StoreError>>>,
    _marker: std::marker::PhantomData<S>,
}

impl<S> Drop for LatentPrefetchBuffer<S> {
    fn drop(&mut self) {
        if let Some(handle) = &self.pending_prefetch {
            handle.abort();
        }
    }
}

impl<S> LatentPrefetchBuffer<S>
where
    S: EvaluatorWorkerStore + Clone + Send + Sync + 'static,
{
    fn new(run_id: i32, node_uuid: String, busy: BusyTime) -> Self {
        Self {
            run_id,
            node_uuid,
            busy,
            ready_batch: None,
            empty_claims: 0,
            claim_token: None,
            pending_prefetch: None,
            _marker: std::marker::PhantomData,
        }
    }

    fn has_pending_work(&self) -> bool {
        self.ready_batch.is_some() || self.claim_token.is_some()
    }

    async fn pop(&mut self, store: &S, draining: bool) -> Result<PopOutcome, EvaluatorRunnerError> {
        if self
            .pending_prefetch
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            self.finish_prefetch(None).await?;
        }
        let hit = self.ready_batch.is_some();
        let started = Instant::now();
        if self.ready_batch.is_none() {
            self.maybe_start_prefetch(store, draining);
            self.finish_prefetch(Some(CLAIM_TICK_WAIT)).await?;
        }
        let claimed = self.ready_batch.take();
        if claimed.as_ref().is_some_and(|batch| batch.allow_prefetch) {
            self.maybe_start_prefetch(store, draining);
        }
        Ok(PopOutcome {
            claimed,
            hit,
            stalled: !hit,
            wait_time_ms: if hit {
                0.0
            } else {
                started.elapsed().as_secs_f64() * 1000.0
            },
        })
    }

    fn maybe_start_prefetch(&mut self, store: &S, draining: bool) {
        if self.ready_batch.is_some()
            || self.pending_prefetch.is_some()
            || (draining && self.claim_token.is_none())
        {
            return;
        }
        let token = self
            .claim_token
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        let store = store.clone();
        let run_id = self.run_id;
        let node_uuid = self.node_uuid.clone();
        let busy = self.busy.clone();
        // A draining evaluator only settles a claim it may already hold.
        let deadline = (!draining).then(|| claim_backoff(self.empty_claims));
        self.pending_prefetch = Some(tokio::spawn(async move {
            let claimed = {
                let _io = busy.io();
                store.claim_batch(run_id, &node_uuid, &token).await?
            };
            if claimed.is_none()
                && let Some(deadline) = deadline
            {
                // Waiting for new work is idle time, not database I/O activity.
                // The backed-off safety retry covers missed and skipped hints.
                let deadline = tokio::time::Instant::now() + deadline;
                while let Ok(hint) =
                    tokio::time::timeout_at(deadline, store.wait_for_work(run_id)).await
                {
                    if !hint?.should_claim(&node_uuid) {
                        continue;
                    }
                    // A hint should refill the background slot directly, even
                    // while the node is busy publishing telemetry or finishing
                    // its previous result. Keep the same idempotent claim token.
                    let _io = busy.io();
                    return store.claim_batch(run_id, &node_uuid, &token).await;
                }
            }
            Ok(claimed)
        }));
    }

    /// Wait for the claim request, at most `limit`. A request still waiting for
    /// work stays pending and keeps its token.
    async fn finish_prefetch(
        &mut self,
        limit: Option<Duration>,
    ) -> Result<(), EvaluatorRunnerError> {
        let Some(handle) = self.pending_prefetch.as_mut() else {
            return Ok(());
        };
        // Await by reference: a timeout or cancellation must not detach the
        // only request handle.
        let outcome = match limit {
            Some(limit) => match tokio::time::timeout(limit, &mut *handle).await {
                Ok(outcome) => outcome,
                Err(_) => return Ok(()),
            },
            None => handle.await,
        };
        self.pending_prefetch = None;
        match outcome {
            Ok(Ok(claimed)) => {
                self.empty_claims = if claimed.is_some() {
                    0
                } else {
                    self.empty_claims.saturating_add(1)
                };
                self.ready_batch = claimed;
                self.claim_token = None;
                Ok(())
            }
            Ok(Err(err)) => {
                warn!(run_id=self.run_id, node_uuid=%self.node_uuid,
                    claim_token=?self.claim_token, operation="claim_batch", error=%err,
                    "claim request failed; retaining token for retry");
                Err(err.into())
            }
            Err(err) => {
                Err(StoreError::store(format!("evaluator prefetch task failed: {err}")).into())
            }
        }
    }
}

struct PendingReport {
    sequence: u64,
    handle: JoinHandle<Result<(), StoreError>>,
}

struct ActiveBatch {
    claim: BatchClaim,
    fetch_time_ms: f64,
    fetch_stall_time_ms: f64,
    evaluation: Option<Result<EvaluatedBatch, FailedEvaluation>>,
}

struct EvaluatedBatch {
    result: BatchResult,
    total_time_ms: f64,
    materialization_time_ms: f64,
    eval_time_ms: f64,
    processed_samples: usize,
}

struct FailedEvaluation {
    message: String,
    compute_time_ms: f64,
    outcome: Option<BatchFailOutcome>,
}

struct Submission {
    batch_id: i64,
    task_id: i64,
    claim_token: String,
    result: Arc<BatchResult>,
    outcome: SubmitOutcome,
}

#[derive(Clone)]
struct SubmitOutcome {
    processed_samples: usize,
    total_time_ms: f64,
    fetch_time_ms: f64,
    fetch_stall_time_ms: f64,
    materialization_time_ms: f64,
    eval_time_ms: f64,
    submit_time_ms: f64,
    submit_stall_time_ms: f64,
}

/// Fail a claimed batch, and its task once the batch has used up its retries.
/// `None`: the claim was revoked meanwhile, so the failure is no longer ours.
async fn record_batch_failure<S: EvaluatorWorkerStore>(
    store: &S,
    run_id: i32,
    node_uuid: &str,
    batch_id: i64,
    claim_token: &str,
    message: &str,
    max_batch_retries: i32,
) -> Result<Option<BatchFailOutcome>, StoreError> {
    let outcome = match store
        .fail_batch(batch_id, node_uuid, claim_token, message, max_batch_retries)
        .await
    {
        Ok(outcome) => outcome,
        Err(err) if err.is_batch_ownership_lost() => return Ok(None),
        Err(err) => return Err(err),
    };
    fail_exhausted_task(store, run_id, batch_id, outcome, message, max_batch_retries).await?;
    Ok(Some(outcome))
}

async fn fail_exhausted_task<S: EvaluatorWorkerStore>(
    store: &S,
    run_id: i32,
    batch_id: i64,
    outcome: BatchFailOutcome,
    message: &str,
    max_batch_retries: i32,
) -> Result<(), StoreError> {
    if let BatchFailOutcome::PermanentlyFailed {
        task_id,
        retry_count,
    } = outcome
    {
        let reason = format!(
            "batch {batch_id} failed after {retry_count}/{max_batch_retries} retries: {message}"
        );
        store.fail_run_task(task_id, &reason).await?;
        store.clear_desired_assignments_for_run(run_id).await?;
    }
    Ok(())
}

/// How an acknowledged submission ended.
enum Submitted {
    Accepted(SubmitOutcome),
    /// The store refused the result itself. The batch was failed instead and
    /// counts toward `max_batch_retries`, like an evaluation failure.
    Rejected,
}

struct ResultSubmitBuffer<S> {
    busy: BusyTime,
    run_id: i32,
    node_uuid: String,
    max_batch_retries: i32,
    store: S,
    submission: Option<Arc<Submission>>,
    /// Attempts started for the current submission.
    attempts: u32,
    pending_submit: Option<JoinHandle<Result<Submitted, StoreError>>>,
}

impl<S> Drop for ResultSubmitBuffer<S> {
    fn drop(&mut self) {
        if let Some(handle) = &self.pending_submit {
            handle.abort();
        }
    }
}

impl<S> ResultSubmitBuffer<S>
where
    S: EvaluatorWorkerStore + Clone + Send + Sync + 'static,
{
    fn new(
        store: S,
        run_id: i32,
        node_uuid: String,
        max_batch_retries: i32,
        busy: BusyTime,
    ) -> Self {
        Self {
            run_id,
            node_uuid,
            max_batch_retries,
            store,
            busy,
            submission: None,
            attempts: 0,
            pending_submit: None,
        }
    }

    fn is_idle(&self) -> bool {
        self.submission.is_none()
    }

    fn start_submit(&mut self, submission: Submission) {
        assert!(self.is_idle());
        self.submission = Some(Arc::new(submission));
        self.attempts = 0;
        self.ensure_submit();
    }

    fn ensure_submit(&mut self) {
        if self.pending_submit.is_some() {
            return;
        }
        let Some(submission) = self.submission.clone() else {
            return;
        };
        let store = self.store.clone();
        let node_uuid = self.node_uuid.clone();
        let busy = self.busy.clone();
        let (run_id, max_batch_retries) = (self.run_id, self.max_batch_retries);
        // A failed attempt may still have committed; the store checks first.
        let attempt = crate::core::SubmitAttempt {
            task_id: Some(submission.task_id),
            retry: self.attempts > 0,
        };
        self.attempts += 1;
        self.pending_submit = Some(tokio::spawn(async move {
            let _io = busy.io();
            let started = Instant::now();
            match store
                .submit_shared_batch_results(
                    submission.batch_id,
                    &node_uuid,
                    &submission.claim_token,
                    submission.result.clone(),
                    submission.outcome.total_time_ms,
                    attempt,
                )
                .await
            {
                Ok(()) => {}
                Err(err) if err.is_invalid_result() => {
                    // Retrying the same payload fails the same way. A database
                    // error below retains the submission, and repeating the
                    // failure notification for the same claim is idempotent.
                    let message = err.to_string();
                    let outcome = record_batch_failure(
                        &store,
                        run_id,
                        &node_uuid,
                        submission.batch_id,
                        &submission.claim_token,
                        &message,
                        max_batch_retries,
                    )
                    .await?;
                    warn!(run_id, node_uuid=%node_uuid, batch_id=submission.batch_id,
                        task_id=submission.task_id, error=%message, ?outcome,
                        "evaluator result rejected by the store; batch failed");
                    return Ok(Submitted::Rejected);
                }
                Err(err) => return Err(err),
            }
            let mut outcome = submission.outcome.clone();
            outcome.submit_time_ms = started.elapsed().as_secs_f64() * 1000.0;
            Ok(Submitted::Accepted(outcome))
        }));
    }

    async fn drain_finished(
        &mut self,
        run_id: i32,
        node_name: &str,
    ) -> Result<Option<SubmitOutcome>, EvaluatorRunnerError> {
        self.ensure_submit();
        if !self
            .pending_submit
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            return Ok(None);
        }
        self.wait_for_slot(run_id, node_name).await
    }

    async fn wait_for_slot(
        &mut self,
        run_id: i32,
        node_name: &str,
    ) -> Result<Option<SubmitOutcome>, EvaluatorRunnerError> {
        self.ensure_submit();
        let Some(handle) = self.pending_submit.as_mut() else {
            return Ok(None);
        };
        let result = handle.await;
        self.pending_submit = None;
        match result {
            Ok(Ok(Submitted::Accepted(outcome))) => {
                self.submission = None;
                Ok(Some(outcome))
            }
            Ok(Ok(Submitted::Rejected)) => {
                self.submission = None;
                Ok(None)
            }
            Ok(Err(err)) if err.is_batch_ownership_lost() => {
                info!(run_id, node_name, node_uuid=%self.node_uuid, error=%err,
                    "dropping stale evaluator result after batch ownership was lost");
                self.submission = None;
                Ok(None)
            }
            Ok(Err(err)) => {
                let submission = self.submission.as_ref().expect("pending submission");
                warn!(run_id, node_name, node_uuid=%self.node_uuid,
                    batch_id=submission.batch_id, task_id=submission.task_id,
                    claim_token=%submission.claim_token, operation="submit_batch_results", error=%err,
                    "result submission failed; retaining result for retry");
                Err(err.into())
            }
            Err(err) => {
                Err(StoreError::store(format!("evaluator submit task failed: {err}")).into())
            }
        }
    }
}

impl<S> EvaluatorRunner<S>
where
    S: EvaluatorWorkerStore + Clone + Send + Sync + 'static,
{
    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        "unknown panic payload".to_string()
    }

    fn call_with_panic_guard<T, E>(
        label: &str,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, EvaluatorRunnerError>
    where
        E: Into<EvaluatorRunnerError>,
    {
        match std::panic::catch_unwind(AssertUnwindSafe(action)) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(err.into()),
            Err(payload) => Err(EvaluatorRunnerError::Engine(EngineError::engine(format!(
                "{label} panicked: {}",
                Self::panic_message(payload)
            )))),
        }
    }

    pub fn new(
        store: S,
        run_id: i32,
        node_name: impl Into<String>,
        node_uuid: impl Into<String>,
        evaluator_config: EvaluatorConfig,
        evaluator: Box<dyn Evaluator>,
        domain: Domain,
        params: EvaluatorRunnerParams,
        max_batch_retries: i32,
    ) -> Self {
        let node_name = node_name.into();
        let node_uuid = node_uuid.into();
        let busy = BusyTime::default();
        let performance_snapshot_interval =
            Duration::from_millis(params.performance_snapshot_interval_ms);
        Self {
            run_id,
            node_name,
            evaluator,
            evaluator_config,
            domain,
            current_task_id: None,
            materializer: None,
            prefetch_buffer: LatentPrefetchBuffer::new(run_id, node_uuid.clone(), busy.clone()),
            submit_buffer: ResultSubmitBuffer::new(
                store.clone(),
                run_id,
                node_uuid,
                max_batch_retries,
                busy.clone(),
            ),
            active_batch: None,
            last_claim_reconciliation: Instant::now() - Duration::from_secs(1),
            draining: false,
            performance_snapshot_interval,
            last_snapshot_at: Instant::now(),
            pending_report: None,
            epoch: uuid::Uuid::new_v4().to_string(),
            report_task_id: None,
            report_generation: 0,
            report_sequence: 0,
            epoch_started_at: chrono::Utc::now(),
            cumulative: Default::default(),
            batches_completed_total: 0,
            samples_evaluated_total: 0,
            rolling: EvaluatorRollingAverages::default(),
            busy,
            counters: EvaluatorPipelineCounters::default(),
            store,
            current_batch_transforms: Vec::new(),
            max_batch_retries,
            max_batch_reclaims: 10,
        }
    }

    /// Lost claims at which a batch fails (`max_batch_reclaims`).
    pub fn with_max_batch_reclaims(mut self, max_batch_reclaims: i32) -> Self {
        self.max_batch_reclaims = max_batch_reclaims;
        self
    }

    fn build_batch_transforms(
        configs: &[BatchTransformConfig],
        domain: &Domain,
    ) -> Result<Vec<Box<dyn crate::evaluation::BatchTransform>>, EvaluatorRunnerError> {
        configs
            .iter()
            .map(|config| {
                let transform = config.build(domain).map_err(|err| {
                    EvaluatorRunnerError::Store(StoreError::store(format!(
                        "failed to build batch transform: {err}"
                    )))
                })?;
                Ok(transform)
            })
            .collect()
    }

    async fn ensure_task_context(&mut self, task_id: i64) -> Result<(), EvaluatorRunnerError> {
        if self.current_task_id == Some(task_id) {
            return Ok(());
        }

        // A task transition is rare. Finish the preceding submission before
        // closing its reporting epoch so it cannot be charged to the next task.
        let outcome = self
            .submit_buffer
            .wait_for_slot(self.run_id, &self.node_name)
            .await?;
        self.consume_submitted_result(outcome).await?;
        self.flush_performance_snapshot_if_due(true).await?;
        self.store.select_database_task(task_id);
        let task = self
            .store
            .load_run_task(task_id)
            .await?
            .ok_or_else(|| StoreError::store("task disappeared"))?;
        if self.report_task_id != Some(task_id)
            || self.report_generation != task.performance_generation
        {
            self.reset_reporting(Some(task_id), task.performance_generation);
        }
        let TaskRuntimeContext {
            evaluator_config,
            materializer,
            batch_transforms,
        } = self.load_task_context(task_id).await?;

        if evaluator_config != self.evaluator_config {
            if let Some(reason) = evaluator_config.process_restart_reason()? {
                return Err(StoreError::restart_process(reason).into());
            }
            let evaluator = evaluator_config.build().map_err(|err| {
                EvaluatorRunnerError::Store(StoreError::store(format!(
                    "failed to build evaluator for task {}: {err}",
                    task_id
                )))
            })?;
            self.evaluator = evaluator;
            self.evaluator_config = evaluator_config;
        }

        self.current_task_id = Some(task_id);
        self.materializer = Some(materializer);
        self.current_batch_transforms = batch_transforms;
        Ok(())
    }

    async fn load_task_context(
        &self,
        task_id: i64,
    ) -> Result<TaskRuntimeContext, EvaluatorRunnerError> {
        let io = self.busy.io();
        let task = self
            .store
            .load_run_task(task_id)
            .await
            .map_err(EvaluatorRunnerError::Store)?
            .ok_or_else(|| {
                EvaluatorRunnerError::Store(StoreError::store(format!(
                    "claimed batch references missing task {}",
                    task_id
                )))
            })?;
        let resolved =
            resolve_stage_context(&self.store, self.run_id, &task, task.sequence_nr, None)
                .await
                .map_err(EvaluatorRunnerError::Store)?;
        drop(io);
        let batch_transforms =
            Self::build_batch_transforms(&resolved.batch_transforms, &self.domain)?;
        let evaluator_domain = resolved.evaluator_config.resolve_domain().map_err(|err| {
            EvaluatorRunnerError::Store(StoreError::store(format!(
                "failed to resolve evaluator domain for task {}: {err}",
                task_id
            )))
        })?;
        if evaluator_domain != self.domain {
            return Err(EvaluatorRunnerError::Store(StoreError::store(format!(
                "task {} evaluator domain {:?} does not match run domain {:?}",
                task_id, evaluator_domain, self.domain
            ))));
        }
        let materializer = resolved
            .sampler
            .build_materializer(&self.domain)
            .map_err(|err| {
                EvaluatorRunnerError::Store(StoreError::store(format!(
                    "failed to build materializer for task {}: {err}",
                    task_id
                )))
            })?;
        let sampling_domain = resolved.sampler.config().sampling_domain(&self.domain)?;
        materializer
            .validate_domain(&sampling_domain)
            .map_err(|err| {
                EvaluatorRunnerError::Store(StoreError::store(format!(
                    "failed to validate materializer domain for task {}: {err}",
                    task_id
                )))
            })?;
        Ok(TaskRuntimeContext {
            evaluator_config: resolved.evaluator_config,
            materializer,
            batch_transforms,
        })
    }

    async fn reconcile_claims(&mut self) -> Result<(), EvaluatorRunnerError> {
        if self.last_claim_reconciliation.elapsed() < Duration::from_secs(1) {
            return Ok(());
        }
        let mut tokens = Vec::new();
        if let Some(token) = &self.prefetch_buffer.claim_token {
            tokens.push(token.clone());
        }
        if let Some(batch) = &self.prefetch_buffer.ready_batch {
            tokens.push(batch.claim_token.clone());
        }
        if let Some(batch) = &self.active_batch {
            tokens.push(batch.claim.claim_token.clone());
        }
        if let Some(submission) = &self.submit_buffer.submission {
            tokens.push(submission.claim_token.clone());
        }
        let _io = self.busy.io();
        let reclaimed = self
            .store
            .release_untracked_claims(
                self.run_id,
                &self.prefetch_buffer.node_uuid,
                &tokens,
                self.max_batch_reclaims,
            )
            .await?;
        self.last_claim_reconciliation = Instant::now();
        if reclaimed > 0 {
            warn!(run_id=self.run_id, node_name=%self.node_name,
                node_uuid=%self.prefetch_buffer.node_uuid, reclaimed,
                "released claims no longer tracked by this evaluator");
        }
        Ok(())
    }

    async fn persist_batch_failure(&mut self) -> Result<(), EvaluatorRunnerError> {
        let io = self.busy.io();
        let batch = self.active_batch.as_ref().expect("active failed batch");
        let Some(Err(failure)) = &batch.evaluation else {
            unreachable!()
        };
        let batch_id = batch.claim.batch_id;
        let task_id = batch.claim.task_id;
        let token = batch.claim.claim_token.clone();
        let message = failure.message.clone();
        let compute_time_ms = failure.compute_time_ms;
        let outcome = if let Some(outcome) = failure.outcome {
            outcome
        } else {
            let outcome = match self
                .store
                .fail_batch(
                    batch_id,
                    &self.prefetch_buffer.node_uuid,
                    &token,
                    &message,
                    self.max_batch_retries,
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(err) if err.is_batch_ownership_lost() => {
                    info!(run_id=self.run_id, node_name=%self.node_name, batch_id, task_id,
                        "discarding failure for a revoked batch claim");
                    self.active_batch = None;
                    return Ok(());
                }
                Err(err) => {
                    warn!(run_id=self.run_id, node_name=%self.node_name, batch_id, task_id,
                        claim_token=%token, operation="fail_batch", error=%err,
                        "batch failure notification failed; retaining it for retry");
                    return Err(err.into());
                }
            };
            if let Some(Err(failure)) = &mut self.active_batch.as_mut().unwrap().evaluation {
                failure.outcome = Some(outcome);
            }
            outcome
        };
        fail_exhausted_task(
            &self.store,
            self.run_id,
            batch_id,
            outcome,
            &message,
            self.max_batch_retries,
        )
        .await?;
        warn!(run_id=self.run_id, node_name=%self.node_name, batch_id, task_id,
            compute_time_ms, error=%message, ?outcome, "evaluator batch failed");
        self.active_batch = None;
        drop(io);
        self.flush_performance_snapshot_if_due(false).await
    }

    pub async fn tick(&mut self) -> Result<(), EvaluatorRunnerError> {
        crate::runners::activity::set("waiting");
        self.reconcile_claims().await?;
        self.consume_finished_submit().await?;

        if self.active_batch.is_none() {
            self.counters.fetch_attempts += 1;
            let started = Instant::now();
            let pop = self.prefetch_buffer.pop(&self.store, self.draining).await?;
            let Some(claim) = pop.claimed else {
                self.counters.queue_starved_attempts += 1;
                self.flush_performance_snapshot_if_due(false).await?;
                return Ok(());
            };
            if pop.hit {
                self.counters.fetch_hits += 1;
            }
            if pop.stalled {
                self.counters.fetch_stalls += 1;
            }
            self.active_batch = Some(ActiveBatch {
                claim,
                fetch_time_ms: started.elapsed().as_secs_f64() * 1000.0,
                fetch_stall_time_ms: pop.wait_time_ms,
                evaluation: None,
            });
        }
        let active = self.active_batch.as_ref().unwrap();
        if active.evaluation.is_none() {
            let task_id = active.claim.task_id;
            let batch_id = active.claim.batch_id;
            crate::runners::activity::context(self.run_id, task_id);
            crate::runners::activity::set("initializing runtime");
            if let Err(err) = self.ensure_task_context(task_id).await {
                warn!(run_id=self.run_id, node_name=%self.node_name, batch_id, task_id,
                    operation="ensure_task_context", error=%err,
                    "task context loading failed; retaining claimed batch");
                return Err(err);
            }
            // Synchronous computation has no cancellation point. Put the outcome
            // back into runner state before any fallible persistence awaits.
            let mut active = self.active_batch.take().unwrap();
            let outcome = self.evaluate_claim(&active.claim);
            active.evaluation = Some(outcome);
            self.active_batch = Some(active);
        }
        if self
            .active_batch
            .as_ref()
            .unwrap()
            .evaluation
            .as_ref()
            .unwrap()
            .is_err()
        {
            return self.persist_batch_failure().await;
        }

        // A failure submitting the previous batch must not discard the result
        // just evaluated. Both payloads stay owned until their acknowledgement.
        let mut submit_stall_time_ms = 0.0;
        if !self.submit_buffer.is_idle() {
            self.counters.submit_stalls += 1;
            let started = Instant::now();
            let outcome = self
                .submit_buffer
                .wait_for_slot(self.run_id, &self.node_name)
                .await?;
            submit_stall_time_ms = started.elapsed().as_secs_f64() * 1000.0;
            self.consume_submitted_result(outcome).await?;
        } else {
            self.counters.submit_slot_hits += 1;
        }
        let active = self.active_batch.take().unwrap();
        let Some(Ok(evaluated)) = active.evaluation else {
            unreachable!()
        };
        self.counters.submit_attempts += 1;
        self.submit_buffer.start_submit(Submission {
            batch_id: active.claim.batch_id,
            task_id: active.claim.task_id,
            claim_token: active.claim.claim_token,
            result: Arc::new(evaluated.result),
            outcome: SubmitOutcome {
                processed_samples: evaluated.processed_samples,
                total_time_ms: evaluated.total_time_ms,
                fetch_time_ms: active.fetch_time_ms,
                fetch_stall_time_ms: active.fetch_stall_time_ms,
                materialization_time_ms: evaluated.materialization_time_ms,
                eval_time_ms: evaluated.eval_time_ms,
                submit_time_ms: 0.0,
                submit_stall_time_ms,
            },
        });
        Ok(())
    }

    fn evaluate_claim(&mut self, claimed: &BatchClaim) -> Result<EvaluatedBatch, FailedEvaluation> {
        let _trace = crate::utils::pipeline_trace::Span::new(
            "evaluate_claim",
            claimed.task_id,
            claimed.batch_id,
            claimed.latent_batch.nr_samples,
        );
        let _compute = self.busy.compute();
        let compute_started = Instant::now();
        let result = (|| -> Result<EvaluatedBatch, EvaluatorRunnerError> {
            crate::runners::activity::set("materializing");
            let materialize_trace = crate::utils::pipeline_trace::Span::new(
                "materialize",
                claimed.task_id,
                claimed.batch_id,
                claimed.latent_batch.nr_samples,
            );
            let materializer = self.materializer.as_mut().ok_or_else(|| {
                StoreError::store(format!(
                    "evaluator task {} has no materializer",
                    claimed.task_id
                ))
            })?;
            let mut batch = Self::call_with_panic_guard("materializer.materialize_batch", || {
                materializer
                    .materialize_batch(&claimed.latent_batch)
                    .map_err(EvaluatorRunnerError::Engine)
            })?;
            let labels = if let Some(plan) = &claimed.stratification {
                let (physical, strata) =
                    crate::evaluation::stratification::integrand_batch(batch, plan)?;
                batch = physical;
                Some(strata)
            } else {
                None
            };
            for transform in &mut self.current_batch_transforms {
                batch = Self::call_with_panic_guard("batch_transform.apply", || {
                    transform.apply(batch).map_err(EvaluatorRunnerError::Engine)
                })?;
            }
            if batch.len() != claimed.latent_batch.nr_samples {
                return Err(EngineError::eval(
                    "materializers and transforms must preserve sample count",
                )
                .into());
            }
            self.domain.validate_batch(&batch).map_err(|err| {
                EngineError::engine(format!(
                    "materialized batch does not match run domain: {err}"
                ))
            })?;
            let materialization_time_ms = compute_started.elapsed().as_secs_f64() * 1000.0;
            drop(materialize_trace);
            let evaluate_trace = crate::utils::pipeline_trace::Span::new(
                "evaluate",
                claimed.task_id,
                claimed.batch_id,
                batch.len(),
            );
            crate::runners::activity::set("evaluating");
            let started = Instant::now();
            let result = Self::call_with_panic_guard("evaluator.eval_batch", || {
                self.evaluator
                    .eval_batch(
                        &batch,
                        &claimed.accumulator,
                        EvalBatchOptions {
                            require_training_values: claimed.requires_training_values,
                            stratification: claimed.stratification.as_ref().zip(labels.as_deref()),
                        },
                    )
                    .map_err(EvaluatorRunnerError::Engine)
            })?;
            let eval_time_ms = started.elapsed().as_secs_f64() * 1000.0;
            drop(evaluate_trace);
            result.validate_for_batch(batch.len(), claimed.requires_training_values)?;
            Ok(EvaluatedBatch {
                result,
                processed_samples: batch.len(),
                eval_time_ms,
                materialization_time_ms,
                total_time_ms: materialization_time_ms + eval_time_ms,
            })
        })();
        result.map_err(|err| FailedEvaluation {
            message: err.to_string(),
            compute_time_ms: compute_started.elapsed().as_secs_f64() * 1000.0,
            outcome: None,
        })
    }

    async fn consume_finished_submit(&mut self) -> Result<(), EvaluatorRunnerError> {
        let outcome = self
            .submit_buffer
            .drain_finished(self.run_id, &self.node_name)
            .await?;
        self.consume_submitted_result(outcome).await
    }

    async fn consume_submitted_result(
        &mut self,
        outcome: Option<SubmitOutcome>,
    ) -> Result<(), EvaluatorRunnerError> {
        let Some(outcome) = outcome else {
            return Ok(());
        };

        self.observe_eval_batch(
            outcome.processed_samples,
            outcome.total_time_ms,
            outcome.fetch_time_ms,
            outcome.fetch_stall_time_ms,
            outcome.materialization_time_ms,
            outcome.eval_time_ms,
            outcome.submit_time_ms,
            outcome.submit_stall_time_ms,
        );
        self.flush_performance_snapshot_if_due(false).await?;
        Ok(())
    }

    fn observe_eval_batch(
        &mut self,
        samples: usize,
        total_time_ms: f64,
        fetch_time_ms: f64,
        fetch_stall_time_ms: f64,
        materialization_time_ms: f64,
        eval_time_ms: f64,
        submit_time_ms: f64,
        submit_stall_time_ms: f64,
    ) {
        self.cumulative.evaluate_seconds += eval_time_ms / 1000.0;
        self.cumulative.materialize_seconds += materialization_time_ms / 1000.0;
        self.cumulative.fetch_wait_seconds += fetch_stall_time_ms / 1000.0;
        self.cumulative.submit_seconds += submit_time_ms / 1000.0;
        self.cumulative.submit_wait_seconds += submit_stall_time_ms / 1000.0;
        self.batches_completed_total += 1;
        crate::runners::activity::completed_batch();
        crate::runners::activity::set("waiting");
        self.samples_evaluated_total += samples as i64;
        self.rolling
            .total_ms_per_sample
            .observe_batch(total_time_ms, samples);
        self.rolling
            .fetch_ms_per_sample
            .observe_batch(fetch_time_ms, samples);
        self.rolling
            .fetch_stall_ms_per_sample
            .observe_batch(fetch_stall_time_ms, samples);
        self.rolling
            .materialization_ms_per_sample
            .observe_batch(materialization_time_ms, samples);
        self.rolling
            .evaluate_ms_per_sample
            .observe_batch(eval_time_ms, samples);
        self.rolling
            .submit_ms_per_sample
            .observe_batch(submit_time_ms, samples);
        self.rolling
            .submit_stall_ms_per_sample
            .observe_batch(submit_stall_time_ms, samples);
    }

    async fn flush_performance_snapshot_if_due(
        &mut self,
        force: bool,
    ) -> Result<(), EvaluatorRunnerError> {
        let due = if self.performance_snapshot_interval.is_zero() {
            true
        } else {
            self.last_snapshot_at.elapsed() >= self.performance_snapshot_interval
        };
        self.collect_report(false).await?;
        // A report still publishing defers the next one rather than queueing it.
        if !force && (!due || self.pending_report.is_some()) {
            return Ok(());
        }
        // A forced report is final: it waits for its predecessor and its own commit.
        self.collect_report(true).await?;

        let progress = self
            .store
            .load_run_sample_progress(self.run_id)
            .await
            .map_err(EvaluatorRunnerError::Store)?;
        let completed_samples_total = progress
            .as_ref()
            .map(|progress| progress.nr_completed_samples)
            .unwrap_or(self.samples_evaluated_total);
        // Idle workers are observable before winning a batch, including after
        // a task transition. An in-flight batch retains its own task identity.
        if self.active_batch.is_none()
            && self.submit_buffer.is_idle()
            && progress.as_ref().is_some_and(|p| {
                p.active_task_id != self.report_task_id
                    || p.active_task_generation != self.report_generation
            })
        {
            // The old stream's last report lands before the new stream starts.
            self.publish_performance(completed_samples_total, true)
                .await?;
            let p = progress.as_ref().unwrap();
            self.reset_reporting(p.active_task_id, p.active_task_generation);
            // Runtime configuration can stay, but must observe a recovery generation.
            self.current_task_id = None;
        }
        self.publish_performance(completed_samples_total, force)
            .await
    }

    /// Take the background report's outcome once it finished, or wait for it.
    /// Only a waited-for failure is returned: a dropped report costs nothing,
    /// since every report carries cumulative counters and its own interval.
    async fn collect_report(&mut self, wait: bool) -> Result<(), EvaluatorRunnerError> {
        let Some(pending) = &self.pending_report else {
            return Ok(());
        };
        if !wait && !pending.handle.is_finished() {
            return Ok(());
        }
        let pending = self.pending_report.take().unwrap();
        let error = match pending.handle.await {
            Ok(Ok(())) => {
                self.report_sequence = pending.sequence;
                return Ok(());
            }
            Ok(Err(err)) => err,
            Err(err) => StoreError::store(format!("performance report task failed: {err}")),
        };
        if wait {
            return Err(error.into());
        }
        warn!(run_id=self.run_id, node_name=%self.node_name, %error,
            "evaluator performance report failed; the next report covers its interval");
        Ok(())
    }

    fn reset_reporting(&mut self, task: Option<i64>, generation: i64) {
        if let Some(task) = task {
            self.store.select_database_task(task);
        }
        self.report_task_id = task;
        self.report_generation = generation;
        self.report_sequence = 0;
        self.epoch = uuid::Uuid::new_v4().to_string();
        self.epoch_started_at = chrono::Utc::now();
        self.cumulative = Default::default();
        self.batches_completed_total = 0;
        self.samples_evaluated_total = 0;
        self.rolling = Default::default();
        self.counters = Default::default();
        self.busy = BusyTime::default();
        self.prefetch_buffer.busy = self.busy.clone();
        self.submit_buffer.busy = self.busy.clone();
    }

    /// Telemetry never holds up evaluation: unless `wait`, the report publishes
    /// in the background while the next batch evaluates.
    async fn publish_performance(
        &mut self,
        completed_samples_total: i64,
        wait: bool,
    ) -> Result<(), EvaluatorRunnerError> {
        debug_assert!(self.pending_report.is_none());
        let task_id = self.report_task_id;
        let snapshot = EvaluatorPerformanceSnapshot {
            run_id: self.run_id,
            node_name: self.node_name.clone(),
            metrics: EvaluatorPerformanceMetrics {
                worker: crate::core::WorkerReportContext {
                    database_traffic: task_id.and_then(|id| self.store.database_traffic(id)),
                    report_sequence: self.report_sequence + 1,
                    task_generation: self.report_generation,
                    epoch_started_at: Some(self.epoch_started_at),
                    progress_baseline: 0,
                    epoch: self.epoch.clone(),
                    node_uuid: self.prefetch_buffer.node_uuid.clone(),
                    task_id: task_id.map(|id| id.to_string()),
                    busy: self.busy.snapshot(),
                },
                cumulative: self.cumulative.clone(),
                engine_diagnostics: self.evaluator.diagnostics(),
                batches_completed: self.batches_completed_total,
                samples_evaluated: self.samples_evaluated_total,
                avg_time_per_sample_ms: self.rolling.total_ms_per_sample.value().unwrap_or(0.0),
                std_time_per_sample_ms: self.rolling.total_ms_per_sample.std_dev(),
                avg_fetch_time_per_sample_ms: self
                    .rolling
                    .fetch_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_fetch_time_per_sample_ms: self.rolling.fetch_ms_per_sample.std_dev(),
                avg_fetch_stall_time_per_sample_ms: self
                    .rolling
                    .fetch_stall_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_fetch_stall_time_per_sample_ms: self
                    .rolling
                    .fetch_stall_ms_per_sample
                    .std_dev(),
                prefetch_hit_ratio: ratio(self.counters.fetch_hits, self.counters.fetch_attempts),
                fetch_stall_ratio: ratio(self.counters.fetch_stalls, self.counters.fetch_attempts),
                queue_starvation_ratio: ratio(
                    self.counters.queue_starved_attempts,
                    self.counters.fetch_attempts,
                ),
                avg_evaluate_time_per_sample_ms: self
                    .rolling
                    .evaluate_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_evaluate_time_per_sample_ms: self.rolling.evaluate_ms_per_sample.std_dev(),
                avg_materialization_time_per_sample_ms: self
                    .rolling
                    .materialization_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_materialization_time_per_sample_ms: self
                    .rolling
                    .materialization_ms_per_sample
                    .std_dev(),
                avg_submit_time_per_sample_ms: self
                    .rolling
                    .submit_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_submit_time_per_sample_ms: self.rolling.submit_ms_per_sample.std_dev(),
                avg_submit_stall_time_per_sample_ms: self
                    .rolling
                    .submit_stall_ms_per_sample
                    .value()
                    .unwrap_or(0.0),
                std_submit_stall_time_per_sample_ms: self
                    .rolling
                    .submit_stall_ms_per_sample
                    .std_dev(),
                submit_slot_hit_ratio: ratio(
                    self.counters.submit_slot_hits,
                    self.counters.submit_attempts,
                ),
                submit_stall_ratio: ratio(
                    self.counters.submit_stalls,
                    self.counters.submit_attempts,
                ),
                completed_samples_total,
            },
            rss_bytes: current_rss_bytes(),
        };

        let sequence = self.report_sequence + 1;
        self.last_snapshot_at = Instant::now();
        if wait {
            self.store
                .record_evaluator_performance_snapshot(&snapshot)
                .await
                .map_err(EvaluatorRunnerError::Store)?;
            self.report_sequence = sequence;
            return Ok(());
        }
        let store = self.store.clone();
        self.pending_report = Some(PendingReport {
            sequence,
            handle: tokio::spawn(async move {
                store.record_evaluator_performance_snapshot(&snapshot).await
            }),
        });
        Ok(())
    }

    pub async fn stop(&mut self) -> Result<(), EvaluatorRunnerError> {
        self.draining = true;
        while self.active_batch.is_some() || self.prefetch_buffer.has_pending_work() {
            self.tick().await?;
        }
        let outcome = self
            .submit_buffer
            .wait_for_slot(self.run_id, &self.node_name)
            .await?;
        self.consume_submitted_result(outcome).await?;
        self.flush_performance_snapshot_if_due(true).await?;
        Ok(())
    }
}

fn ratio(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}
