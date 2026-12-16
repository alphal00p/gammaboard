//! Store contracts for DB-backed control-plane, queue, and lifecycle APIs.
#![allow(clippy::too_many_arguments)]

use super::errors::StoreError;
use super::models::{
    AssignmentTarget, BatchClaim, BatchFailOutcome, BatchQueueCounts, CompletedBatch,
    EvaluatorPerformanceSnapshot, InsertBatchesOutcome, NodeCapabilities, NodeLaunchRequest,
    RegisteredNode, RunSampleProgress, RunStageSnapshot, RuntimeLogEvent,
    SamplerAggregatorPerformanceSnapshot,
};
use crate::Domain;
use crate::core::SamplerAggregatorCheckpoint;
use crate::core::{EvaluationBatch, SubmitAttempt, WorkHint};
use crate::core::{RunSpec, RunTask, RunTaskInput, SamplerQueueTuning};
use crate::evaluation::BatchResult;
use crate::stores::read_models::{
    EvaluatorPerformanceHistoryEntry, RegisteredWorkerEntry, RunProgress, RuntimeLogPage,
    SamplerPerformanceHistoryEntry, TaskOutputSnapshot, TaskStageSnapshot,
};
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use std::time::Duration;

/// The store and worker use one lease grant and one upper bound for recovery.
pub(crate) const NODE_LEASE: Duration = Duration::from_secs(10);
pub(crate) const NODE_INTENT_RETENTION: Duration = Duration::from_secs(15 * 60);

/// Loads immutable run configuration.
#[async_trait]
pub trait RunSpecStore: Send + Sync {
    async fn load_run_spec(&self, run_id: i32) -> Result<Option<RunSpec>, StoreError>;
}

/// Identity of a child creation request, committed with the child's initial data.
#[derive(Debug, Clone)]
pub struct RunParentMetadata {
    pub run_id: i32,
    pub task_id: Option<i64>,
    pub spawn_kind: String,
    pub spawn_label: Option<String>,
}

/// Whether a worker can continue from its in-memory role after a heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeLeaseRenewal {
    /// The previous lease was live.
    Continuous,
    /// The worker must reacquire its role from durable state.
    Recovered,
}

/// Desired-state control-plane operations for node assignments and run steering.
#[async_trait]
pub trait ControlPlaneStore: Send + Sync {
    /// Exclude overlapping controller ticks, including during leader handover.
    /// Dropping the guard releases the lock, also on cancellation or failure.
    async fn try_lock_task_control(&self) -> Result<Option<Box<dyn Send>>, StoreError>;

    async fn is_task_control_leader(&self, name: &str, uuid: &str) -> Result<bool, StoreError> {
        Ok(self
            .list_nodes(None)
            .await?
            .into_iter()
            .min_by(|a, b| a.name.cmp(&b.name))
            .is_some_and(|node| node.name == name && node.uuid == uuid))
    }

    async fn record_worker_activity(
        &self,
        _node_uuid: &str,
        _activity: &JsonValue,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Charge this node's CPU time since its last accounting to its active task.
    /// Lease renewal does not do this, so renewal never waits on task rows.
    async fn account_node_cpu_time(
        &self,
        _node_name: &str,
        _node_uuid: &str,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Descendant run ID -> direct child branch, for hierarchical scheduling.
    async fn worker_pool_branches(
        &self,
        _run_id: i32,
    ) -> Result<Vec<(i32, i32, bool)>, StoreError> {
        Ok(Vec::new())
    }

    /// Publish all changes together, without exposing an unassigned interval.
    /// Returns false (with no changes) if a node expired, restarted, or was
    /// reassigned since planning; the controller can retry on its next tick.
    async fn update_desired_assignments(
        &self,
        updates: &[super::models::NodeAssignmentUpdate],
    ) -> Result<bool, StoreError>;

    /// Operator admission: resolve descendants to the root pool; preserve existing placement within the same pool/role.
    async fn assign_worker_pool(
        &self,
        node_name: &str,
        role: super::models::WorkerRole,
        run_id: i32,
    ) -> Result<(), StoreError>;
    async fn announce_node(
        &self,
        node_name: &str,
        node_uuid: &str,
        capabilities: &NodeCapabilities,
    ) -> Result<(), StoreError>;
    /// Heartbeat after initial registration. A store with replaceable identities
    /// must reject a superseded UUID, even after its successor has gone offline.
    async fn renew_node_lease(
        &self,
        node_name: &str,
        node_uuid: &str,
        capabilities: &NodeCapabilities,
    ) -> Result<NodeLeaseRenewal, StoreError> {
        self.announce_node(node_name, node_uuid, capabilities)
            .await?;
        Ok(NodeLeaseRenewal::Continuous)
    }
    /// Claim the role only if this live worker is still assigned to it.
    async fn activate_desired_assignment(
        &self,
        node_uuid: &str,
        target: AssignmentTarget,
    ) -> Result<(), StoreError> {
        self.set_current_assignment(node_uuid, target.role, target.run_id)
            .await
    }
    async fn set_current_assignment(
        &self,
        node_uuid: &str,
        role: super::models::WorkerRole,
        run_id: i32,
    ) -> Result<(), StoreError>;
    async fn clear_current_assignment(&self, node_uuid: &str) -> Result<(), StoreError>;
    async fn clear_desired_assignment(&self, node_name: &str) -> Result<(), StoreError>;
    /// Suspend scheduling while retaining pool membership for resume.
    async fn pause_worker_pool(&self, run_id: i32) -> Result<u64, StoreError> {
        self.clear_desired_assignments_for_run(run_id).await
    }
    async fn clear_desired_assignments_for_run(&self, run_id: i32) -> Result<u64, StoreError>;
    /// Return a finished child's assigned workers to its still-active parent pool.
    async fn finish_run_assignments(&self, run_id: i32) -> Result<u64, StoreError> {
        self.clear_desired_assignments_for_run(run_id).await
    }

    async fn clear_desired_assignments_for_run_except_node(
        &self,
        run_id: i32,
        keep_node_name: &str,
    ) -> Result<u64, StoreError>;
    async fn clear_all_desired_assignments(&self) -> Result<u64, StoreError>;
    async fn get_desired_assignment(
        &self,
        node_name: &str,
    ) -> Result<Option<AssignmentTarget>, StoreError>;
    async fn list_desired_assignments(
        &self,
        node_name: Option<&str>,
    ) -> Result<std::collections::BTreeMap<String, AssignmentTarget>, StoreError>;
    async fn list_nodes(&self, node_name: Option<&str>) -> Result<Vec<RegisteredNode>, StoreError>;
    async fn create_node_launch_request(
        &self,
        backend: &str,
        requested_count: i32,
        name_prefix: Option<&str>,
        args: &JsonValue,
    ) -> Result<NodeLaunchRequest, StoreError>;
    async fn list_node_launch_requests(&self) -> Result<Vec<NodeLaunchRequest>, StoreError>;
    async fn update_node_launch_request_state(
        &self,
        id: i64,
        state: &str,
        started_count: i32,
        result: &JsonValue,
        error: Option<&str>,
    ) -> Result<NodeLaunchRequest, StoreError>;
    async fn count_active_evaluator_nodes(&self, run_id: i32) -> Result<i64, StoreError>;
    async fn request_node_shutdown(&self, node_name: &str) -> Result<u64, StoreError>;
    async fn request_all_nodes_shutdown(&self) -> Result<u64, StoreError>;
    async fn request_idle_nodes_shutdown(&self) -> Result<u64, StoreError>;
    /// The node's control poll: whether this registration was asked to shut down,
    /// and the node's desired assignment, in one read.
    async fn node_control_state(
        &self,
        node_name: &str,
        node_uuid: &str,
    ) -> Result<(bool, Option<AssignmentTarget>), StoreError>;
    async fn expire_node_lease(&self, node_uuid: &str) -> Result<(), StoreError>;

    async fn create_run(
        &self,
        name: &str,
        run_toml: &str,
        provenance: &serde_json::Value,
        integration_params: &JsonValue,
        target: Option<&JsonValue>,
        target_error: Option<&JsonValue>,
        domain: &Domain,
        initial_stage_snapshot: &RunStageSnapshot,
        initial_tasks: &[RunTaskInput],
        _parent: Option<&crate::core::traits::RunParentMetadata>,
    ) -> Result<i32, StoreError>;

    async fn record_evaluator_metadata(
        &self,
        _run_id: i32,
        _metadata: &JsonValue,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    async fn remove_run(&self, run_id: i32) -> Result<(), StoreError>;
}

/// Accesses the batch work queue.
#[async_trait]
pub trait WorkQueueStore: Send + Sync {
    /// Charge source configuration/checkpoint reads to their consuming task.
    fn select_database_task(&self, _task: i64) {}

    fn database_traffic(&self, _task: i64) -> Option<crate::database_traffic::Report> {
        None
    }

    /// Signal that a refill is available. This is a hint; claims stay authoritative.
    async fn notify_work_available(&self, _run_id: i32, _hint: WorkHint) -> Result<(), StoreError> {
        Ok(())
    }

    /// Wait for a hint, not a claim. Callers must bound the wait and recheck the
    /// durable queue; stores without notifications use that bounded retry.
    async fn wait_for_work(&self, _run_id: i32) -> Result<WorkHint, StoreError> {
        std::future::pending().await
    }

    /// Optional completion hints; bounded polling remains the recovery fallback.
    async fn wait_for_completed(&self, _run_id: i32) -> Result<(), StoreError> {
        std::future::pending().await
    }

    async fn insert_batches(
        &self,
        run_id: i32,
        task_id: i64,
        requires_training_values: bool,
        batch_ids: &[i64],
        batches: &[EvaluationBatch],
    ) -> Result<InsertBatchesOutcome, StoreError>;
    async fn get_batch_queue_counts(
        &self,
        run_id: i32,
        task_id: Option<i64>,
        completed_after_batch_id: Option<i64>,
    ) -> Result<BatchQueueCounts, StoreError>;
    async fn get_queue_blocker(
        &self,
        run_id: i32,
        task_id: i64,
        after_batch_id: Option<i64>,
    ) -> Result<Option<crate::core::QueueBlocker>, StoreError>;
    async fn claim_batch(
        &self,
        run_id: i32,
        node_uuid: &str,
        claim_token: &str,
    ) -> Result<Option<BatchClaim>, StoreError>;
    async fn release_claimed_batches_for_worker(
        &self,
        run_id: i32,
        node_uuid: &str,
    ) -> Result<u64, StoreError>;
    async fn release_untracked_claims(
        &self,
        run_id: i32,
        node_uuid: &str,
        tracked_tokens: &[String],
        max_batch_reclaims: i32,
    ) -> Result<u64, StoreError>;
    async fn submit_batch_results(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        result: &BatchResult,
        eval_time_ms: f64,
    ) -> Result<(), StoreError>;
    /// Keep the evaluator's retry payload shared while preparing it off-thread.
    async fn submit_shared_batch_results(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        result: std::sync::Arc<BatchResult>,
        eval_time_ms: f64,
        _attempt: SubmitAttempt,
    ) -> Result<(), StoreError> {
        self.submit_batch_results(batch_id, node_uuid, claim_token, &result, eval_time_ms)
            .await
    }
    async fn record_evaluator_performance_snapshot(
        &self,
        snapshot: &EvaluatorPerformanceSnapshot,
    ) -> Result<(), StoreError>;
    async fn record_sampler_performance_snapshot(
        &self,
        snapshot: &SamplerAggregatorPerformanceSnapshot,
    ) -> Result<(), StoreError>;
    async fn fail_batch(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        last_error: &str,
        max_batch_retries: i32,
    ) -> Result<BatchFailOutcome, StoreError>;
    async fn fetch_completed_batches(
        &self,
        run_id: i32,
        task_id: i64,
        limit: usize,
        strict_ordering: bool,
        after_batch_id: Option<i64>,
    ) -> Result<Vec<CompletedBatch>, StoreError>;
    /// Prefetch completed payloads beyond unfinished rows, retaining the ordered
    /// IDs needed to advance a contiguous recovery cursor. Cached IDs must not
    /// be transferred again. Stores without this optimization use the ordered path.
    async fn fetch_completed_window(
        &self,
        run_id: i32,
        task_id: i64,
        limit: usize,
        after_batch_id: Option<i64>,
        before_batch_id: i64,
        cached_ids: &[i64],
    ) -> Result<super::CompletedWindow, StoreError> {
        let batches = self
            .fetch_completed_batches(run_id, task_id, limit, true, after_batch_id)
            .await?;
        let batches: Vec<_> = batches
            .into_iter()
            .take_while(|b| b.batch_id < before_batch_id)
            .collect();
        Ok(super::CompletedWindow {
            batch_ids: batches.iter().map(|b| b.batch_id).collect(),
            completed: batches
                .into_iter()
                .filter(|b| !cached_ids.contains(&b.batch_id))
                .map(Into::into)
                .collect(),
        })
    }
    async fn cleanup_consumed_completed_batches(
        &self,
        run_id: i32,
        up_to_batch_id: i64,
        limit: usize,
    ) -> Result<u64, StoreError>;
    /// Requeue claims of evaluators that stopped renewing their lease. A batch
    /// whose claim was lost `max_batch_reclaims` times fails, and so does its task.
    async fn reclaim_abandoned_batches(
        &self,
        run_id: i32,
        max_batch_reclaims: i32,
    ) -> Result<u64, StoreError>;
    /// Return view batches to the shared section when their evaluator left or
    /// has not claimed them within `max_age`. Returns how many moved.
    async fn release_stale_views(
        &self,
        _run_id: i32,
        _max_age: std::time::Duration,
    ) -> Result<u64, StoreError> {
        Ok(0)
    }
    /// The run's sampler waits for results: announce them for `window`.
    /// Stores that always announce results need not record anything.
    async fn await_results(
        &self,
        _run_id: i32,
        _window: std::time::Duration,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

/// Persists active-stage accumulator state and task-local persisted snapshots.
#[async_trait]
pub trait AggregationStore: Send + Sync {
    /// Lightweight lifecycle metadata; checkpoint payloads remain in their existing store.
    async fn record_checkpoint_status(
        &self,
        _run_id: i32,
        _status: &JsonValue,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn load_current_accumulator(&self, run_id: i32) -> Result<Option<JsonValue>, StoreError>;
    async fn persist_task_result_snapshot(
        &self,
        run_id: i32,
        task_id: i64,
        result: &JsonValue,
    ) -> Result<i64, StoreError>;
    async fn load_sampler_checkpoint(
        &self,
        run_id: i32,
    ) -> Result<Option<SamplerAggregatorCheckpoint>, StoreError>;
    async fn load_stage_snapshot(
        &self,
        snapshot_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError>;
    async fn load_latest_stage_snapshot_before_sequence(
        &self,
        run_id: i32,
        sequence_nr: i32,
    ) -> Result<Option<RunStageSnapshot>, StoreError>;
    async fn load_task_activation_snapshot(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError>;
    async fn load_run_sample_progress(
        &self,
        run_id: i32,
    ) -> Result<Option<RunSampleProgress>, StoreError>;
    async fn save_aggregation(
        &self,
        run_id: i32,
        task_id: i64,
        current_accumulator: &JsonValue,
        persisted_observable: Option<&JsonValue>,
        delta_batches_completed: i32,
    ) -> Result<(), StoreError>;
    async fn publish_aggregation(
        &self,
        run_id: i32,
        task_id: i64,
        publication: super::AggregationPublication,
        delta_batches_completed: i32,
        _sampler_uptime_ms: f64,
    ) -> Result<(), StoreError> {
        self.save_aggregation(
            run_id,
            task_id,
            &publication.current,
            publication.output(),
            delta_batches_completed,
        )
        .await
    }
    async fn save_sampler_checkpoint(
        &self,
        run_id: i32,
        checkpoint: &SamplerAggregatorCheckpoint,
        stage: Option<&RunStageSnapshot>,
    ) -> Result<(), StoreError>;
    async fn save_run_sample_progress(
        &self,
        run_id: i32,
        nr_produced_samples: i64,
        nr_completed_samples: i64,
        sampler_runner_uptime_ms: f64,
    ) -> Result<(), StoreError>;
    async fn save_run_stage_snapshot(&self, snapshot: &RunStageSnapshot) -> Result<(), StoreError>;
}

/// An atomic edit to the user-visible task definitions.
#[derive(Debug, Clone)]
pub enum TaskQueueChange {
    Append(Vec<RunTaskInput>),
    Replace {
        task_id: i64,
        task: Box<RunTaskInput>,
    },
    Remove {
        task_id: i64,
    },
}

#[async_trait]
pub trait RunTaskStore: Send + Sync {
    /// Optional durable, incremental campaign publication reduction. The default
    /// keeps non-database store implementations on the direct reference path.
    async fn campaign_result_view(
        &self,
        _run: i32,
        _task: i64,
    ) -> Result<Option<crate::core::CampaignResultView>, StoreError> {
        Ok(None)
    }

    async fn maintain_campaign_controls(&self) -> Result<(), StoreError> {
        Ok(())
    }
    /// Delete queued batches of failed tasks. Failing a task discards its queue
    /// right after committing; this sweep covers a crash in between.
    async fn discard_failed_task_queues(&self) -> Result<u64, StoreError> {
        Ok(0)
    }
    async fn run_drain_requested(&self, _run: i32) -> Result<bool, StoreError> {
        Ok(false)
    }
    async fn run_drain_revision(&self, _run: i32) -> Result<Option<i64>, StoreError> {
        Ok(None)
    }
    async fn acknowledge_run_drain(&self, _run: i32, _revision: i64) -> Result<(), StoreError> {
        Ok(())
    }
    async fn campaign_drain_targets(&self, _task: i64) -> Result<Vec<i32>, StoreError> {
        Ok(Vec::new())
    }
    async fn campaign_is_draining(&self, _task: i64) -> Result<bool, StoreError> {
        Ok(false)
    }
    /// Apply durable campaign overrides before any child receives new work.
    async fn apply_campaign_queue_tuning(&self, _task_id: i64) -> Result<(), StoreError> {
        Ok(())
    }
    /// Durable per-child reservations. Requested totals include all child stages.
    async fn allocate_campaign_samples(
        &self,
        task_id: i64,
        requests: &[(i32, i64)],
    ) -> Result<std::collections::BTreeMap<i32, i64>, StoreError>;

    /// This task's share of its child's reservation, excluding other stages.
    /// None means that the run is not a campaign child. Uncapped campaigns also
    /// use reservations to bound each child's scheduling quantum.
    async fn campaign_sample_allowance(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<i64>, StoreError>;

    /// Apply only if the queue definitions still match those used for validation.
    async fn apply_task_queue_change(
        &self,
        _run_id: i32,
        _expected: &[RunTask],
        _change: TaskQueueChange,
    ) -> Result<Vec<RunTask>, StoreError> {
        Err(StoreError::store(
            "task definition editing is not supported by this store",
        ))
    }

    async fn append_run_tasks(
        &self,
        run_id: i32,
        tasks: &[RunTaskInput],
    ) -> Result<Vec<RunTask>, StoreError>;
    async fn list_run_tasks(&self, run_id: i32) -> Result<Vec<RunTask>, StoreError>;
    async fn load_run_task(&self, task_id: i64) -> Result<Option<RunTask>, StoreError>;
    async fn remove_pending_run_task(&self, run_id: i32, task_id: i64) -> Result<bool, StoreError>;
    async fn update_run_task_queue_tuning(
        &self,
        run_id: i32,
        task_id: i64,
        queue_tuning: Option<SamplerQueueTuning>,
    ) -> Result<RunTask, StoreError>;
    async fn load_active_run_task(&self, run_id: i32) -> Result<Option<RunTask>, StoreError>;
    /// Activate the next task atomically. A new sampling/plotting stage clears
    /// the previous live accumulator; durable stage history remains available.
    async fn activate_next_run_task(&self, run_id: i32) -> Result<Option<RunTask>, StoreError>;
    async fn update_run_task_progress(
        &self,
        task_id: i64,
        nr_produced_samples: i64,
        nr_completed_samples: i64,
    ) -> Result<(), StoreError>;
    async fn set_run_task_spawn_origin(
        &self,
        task_id: i64,
        spawned_from_snapshot_id: Option<i64>,
    ) -> Result<(), StoreError>;
    async fn complete_run_task(&self, task_id: i64) -> Result<(), StoreError>;
    async fn persist_task_measurement_output(
        &self,
        task_id: i64,
        output: &crate::core::TaskMeasurementOutput,
    ) -> Result<(), StoreError>;
    async fn persist_task_controller_output(
        &self,
        task_id: i64,
        output: &crate::core::ControllerTaskOutput,
    ) -> Result<(), StoreError>;
    async fn fail_run_task(&self, task_id: i64, reason: &str) -> Result<(), StoreError>;
}

#[async_trait]
pub trait EvaluatorWorkerStore:
    WorkQueueStore + AggregationStore + RunTaskStore + ControlPlaneStore + Send + Sync
{
}

impl<T> EvaluatorWorkerStore for T where
    T: WorkQueueStore + AggregationStore + RunTaskStore + ControlPlaneStore + Send + Sync
{
}

#[async_trait]
pub trait SamplerWorkerStore:
    WorkQueueStore + AggregationStore + RunTaskStore + ControlPlaneStore + RunReadStore + Send + Sync
{
}

impl<T> SamplerWorkerStore for T where
    T: WorkQueueStore
        + AggregationStore
        + RunTaskStore
        + ControlPlaneStore
        + RunReadStore
        + Send
        + Sync
{
}

/// Persists runtime tracing events.
#[async_trait]
pub trait RuntimeLogStore: Send + Sync {
    async fn insert_runtime_log(&self, event: &RuntimeLogEvent) -> Result<(), StoreError>;
}

/// Read-only run, controller and dashboard access.
#[async_trait]
pub trait RunReadStore: Send + Sync {
    async fn health_check(&self) -> Result<(), StoreError>;
    async fn get_all_runs(&self) -> Result<Vec<RunProgress>, StoreError>;
    async fn get_run_progress(&self, run_id: i32) -> Result<Option<RunProgress>, StoreError>;
    async fn get_runs_by_name(&self, run_name: &str) -> Result<Vec<RunProgress>, StoreError> {
        Ok(self
            .get_all_runs()
            .await?
            .into_iter()
            .filter(|run| run.run_name == run_name)
            .collect())
    }
    async fn get_runs_page(
        &self,
        limit: usize,
        offset: usize,
        include_children: bool,
    ) -> Result<Vec<RunProgress>, StoreError> {
        Ok(self
            .get_all_runs()
            .await?
            .into_iter()
            .filter(|run| include_children || run.parent_run_id.is_none())
            .skip(offset)
            .take(limit)
            .collect())
    }
    async fn get_control_plane_run_ids(&self) -> Result<Vec<i32>, StoreError> {
        Ok(self
            .get_all_runs()
            .await?
            .into_iter()
            .map(|run| run.run_id)
            .collect())
    }
    async fn get_child_runs_for_task(
        &self,
        parent_run_id: i32,
        parent_task_id: i64,
        spawn_kind: &str,
    ) -> Result<Vec<RunProgress>, StoreError> {
        Ok(self
            .get_all_runs()
            .await?
            .into_iter()
            .filter(|run| {
                run.parent_run_id == Some(parent_run_id)
                    && run.parent_task_id.as_deref() == Some(&parent_task_id.to_string())
                    && run.spawn_kind.as_deref() == Some(spawn_kind)
            })
            .collect())
    }
    /// Controller discovery needs identities, not dashboard summaries or queue counts.
    async fn get_child_run_ids_for_task(
        &self,
        parent_run_id: i32,
        parent_task_id: i64,
        spawn_kind: &str,
    ) -> Result<Vec<(String, i32)>, StoreError>;
    async fn get_task_output_snapshots(
        &self,
        run_id: i32,
        task_id: i64,
        after_snapshot_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<TaskOutputSnapshot>, StoreError>;
    async fn get_latest_task_stage_snapshot(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<TaskStageSnapshot>, StoreError>;
    async fn get_latest_task_stage_snapshot_id(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<String>, StoreError>;
    async fn get_runtime_logs(
        &self,
        limit: i64,
        source: Option<&str>,
        run_id: Option<i32>,
        include_child_runs: bool,
        node_name: Option<&str>,
        node_uuid: Option<&str>,
        level: Option<&str>,
        query: Option<&str>,
        before_id: Option<i64>,
    ) -> Result<RuntimeLogPage, StoreError>;
    async fn get_registered_workers(
        &self,
        run_id: Option<i32>,
    ) -> Result<Vec<RegisteredWorkerEntry>, StoreError>;
    /// Live evaluators of a run: (count, summed positive RSS bytes, evaluators
    /// reporting RSS). Stores may compute it without transferring worker rows.
    async fn evaluator_fleet(&self, run_id: i32) -> Result<(usize, i64, usize), StoreError> {
        let mut fleet = (0, 0_i64, 0);
        for worker in self.get_registered_workers(Some(run_id)).await? {
            if worker.current_run_id != Some(run_id)
                || worker.current_role != Some(super::models::WorkerRole::Evaluator)
            {
                continue;
            }
            fleet.0 += 1;
            if let Some(rss) = worker.evaluator_rss_bytes
                && rss > 0
            {
                fleet.1 = fleet.1.saturating_add(rss);
                fleet.2 += 1;
            }
        }
        Ok(fleet)
    }
    async fn get_evaluator_performance_history(
        &self,
        run_id: i32,
        limit: i64,
        worker_id: Option<&str>,
    ) -> Result<Vec<EvaluatorPerformanceHistoryEntry>, StoreError>;
    async fn get_sampler_performance_history(
        &self,
        run_id: i32,
        limit: i64,
        worker_id: Option<&str>,
    ) -> Result<Vec<SamplerPerformanceHistoryEntry>, StoreError>;
}
