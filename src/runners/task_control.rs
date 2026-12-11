use crate::core::{
    AggregationStore, ControlPlaneStore, RunReadStore, RunSpecStore, RunStageSnapshot,
    RunTaskStore, StoreError, WorkQueueStore,
};
use crate::runners::hyperparameter_tuning::HyperparameterTuningRunner;
use crate::runners::integration_campaign::IntegrationCampaignRunner;
use crate::runners::parameter_scan::ParameterScanRunner;
use std::time::Duration;
use tokio::{sync::watch, time::sleep};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct TaskControlLoopConfig {
    pub tick_interval: Duration,
    /// Every node runs this loop, but only the leader does work. The others only
    /// check whether they have become leader, and a leader is replaced only once
    /// its 10 s lease lapses, so they need not ask twice a second.
    pub follower_interval: Duration,
    pub error_retry_interval: Duration,
}

impl Default for TaskControlLoopConfig {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_millis(500),
            follower_interval: Duration::from_secs(2),
            error_retry_interval: Duration::from_secs(2),
        }
    }
}

pub struct TaskControlLoop<S> {
    store: S,
    config: TaskControlLoopConfig,
    node_name: String,
    node_uuid: String,
    /// The leader's next sweep for queues of failed tasks.
    next_sweep: std::sync::Mutex<tokio::time::Instant>,
}

/// Failing a task discards its queue right after committing; only a crash in
/// between leaves rows behind, so an occasional sweep is enough.
const FAILED_QUEUE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

impl<S> TaskControlLoop<S> {
    pub fn new(
        store: S,
        config: TaskControlLoopConfig,
        node_name: String,
        node_uuid: String,
    ) -> Self {
        Self {
            store,
            config,
            node_name,
            node_uuid,
            next_sweep: std::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }

    fn sweep_due(&self) -> bool {
        let mut next = self.next_sweep.lock().unwrap();
        let now = tokio::time::Instant::now();
        if now < *next {
            return false;
        }
        *next = now + FAILED_QUEUE_SWEEP_INTERVAL;
        true
    }
}

impl<S> TaskControlLoop<S>
where
    S: AggregationStore
        + ControlPlaneStore
        + RunReadStore
        + RunSpecStore
        + RunTaskStore
        + WorkQueueStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let sleep_for = match self.tick().await {
                Ok(true) => self.config.tick_interval,
                // Jitter keeps followers from polling in step.
                Ok(false) => self
                    .config
                    .follower_interval
                    .mul_f64(rand::random_range(0.75..=1.25)),
                Err(err) => {
                    warn!(error = %err, "task control loop tick failed");
                    self.config.error_retry_interval
                }
            };
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = sleep(sleep_for) => {}
            }
        }
        info!("task control loop stopped");
    }

    /// Whether this node leads. Followers poll less often.
    async fn tick(&self) -> Result<bool, StoreError> {
        if !self.is_current_leader().await? {
            return Ok(false);
        }
        let Some(_guard) = self.store.try_lock_task_control().await? else {
            return Ok(true);
        };
        // A newly registered lower-name node may take over, but must wait for
        // the previous tick to finish before reading children or task outputs.
        if !self.is_current_leader().await? {
            return Ok(false);
        }
        self.store.maintain_campaign_controls().await?;
        if self.sweep_due() {
            let discarded = self.store.discard_failed_task_queues().await?;
            if discarded > 0 {
                warn!(
                    discarded,
                    "discarded leftover queued batches of failed tasks"
                );
            }
        }
        let mut first_error = None;
        for run_id in self.store.get_control_plane_run_ids().await? {
            if let Err(err) = self.reconcile_run(run_id).await {
                warn!(
                    run_id,
                    error = %err,
                    "task control loop failed to reconcile run"
                );
                first_error.get_or_insert(err);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(true),
        }
    }

    async fn is_current_leader(&self) -> Result<bool, StoreError> {
        self.store
            .is_task_control_leader(&self.node_name, &self.node_uuid)
            .await
    }

    async fn reconcile_run(&self, run_id: i32) -> Result<(), StoreError> {
        if self.store.run_drain_requested(run_id).await? {
            return Ok(());
        }
        let mut completed_control_task = false;
        if let Some(task) = self.store.load_active_run_task(run_id).await? {
            if task.task.runs_in_control_plane() {
                self.reconcile_control_task(run_id, task).await?;
                if self.store.load_active_run_task(run_id).await?.is_some() {
                    return Ok(());
                }
                completed_control_task = true;
            } else {
                return Ok(());
            }
        }

        let queue_counts = self
            .store
            .get_batch_queue_counts(run_id, None, None)
            .await?;
        let unfinished_batches = queue_counts.pending.saturating_add(queue_counts.claimed);
        if unfinished_batches > 0 {
            return Ok(());
        }

        let Some(run) = self.store.get_run_progress(run_id).await? else {
            return Ok(());
        };
        if !completed_control_task
            && run.desired_assignment_count == 0
            && run.active_worker_count == 0
        {
            return Ok(());
        }

        loop {
            let Some(task) = self.store.activate_next_run_task(run_id).await? else {
                let cleared = self.store.finish_run_assignments(run_id).await?;
                if cleared > 0 {
                    debug!(
                        run_id,
                        assignments_cleared = cleared,
                        "run task queue exhausted"
                    );
                }
                return Ok(());
            };
            if task.task.runs_on_sampler_worker() {
                return Ok(());
            }
            self.reconcile_control_task(run_id, task).await?;
            if self.store.load_active_run_task(run_id).await?.is_some() {
                return Ok(());
            }
        }
    }

    async fn reconcile_control_task(
        &self,
        run_id: i32,
        task: crate::core::RunTask,
    ) -> Result<(), StoreError> {
        match &task.task {
            crate::core::RunTaskSpec::SetAccumulator { accumulator } => {
                let base_stage_snapshot = self
                    .store
                    .load_latest_stage_snapshot_before_sequence(run_id, task.sequence_nr)
                    .await?
                    .ok_or_else(|| {
                        StoreError::store(format!(
                            "run {} task {} cannot resolve base stage snapshot",
                            run_id, task.id
                        ))
                    })?;
                self.store
                    .save_run_stage_snapshot(&RunStageSnapshot {
                        id: None,
                        run_id,
                        task_id: Some(task.id),
                        name: task.name.clone(),
                        sequence_nr: Some(task.sequence_nr),
                        queue_empty: true,
                        sampler_snapshot: base_stage_snapshot.sampler_snapshot,
                        observable_state: Some(crate::evaluation::AccumulatorState::from_config(
                            accumulator,
                        )),
                        evaluator: base_stage_snapshot.evaluator,

                        batch_transforms: base_stage_snapshot.batch_transforms,
                    })
                    .await?;
                self.store.complete_run_task(task.id).await?;
                info!(
                    run_id,
                    task_id = task.id,
                    task_name = %task.name,
                    "applied control-plane set_accumulator task"
                );
            }
            crate::core::RunTaskSpec::ParameterScan { .. } => {
                let mut runner = ParameterScanRunner::new(self.store.clone(), run_id, task);
                runner.tick().await?;
            }
            crate::core::RunTaskSpec::HyperparameterTuning { .. } => {
                let mut runner = HyperparameterTuningRunner::new(self.store.clone(), run_id, task);
                runner.tick().await?;
            }
            crate::core::RunTaskSpec::IntegrationCampaign { .. } => {
                let mut runner = IntegrationCampaignRunner::new(self.store.clone(), run_id, task);
                runner.tick().await?;
            }
            _ => {}
        }
        Ok(())
    }
}
