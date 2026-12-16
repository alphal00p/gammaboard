//! Scripted store for node supervisor tests. Control-plane calls the
//! supervisor makes are recorded with their (paused) time and follow the
//! scripted database state; every other store method fails loudly.
use crate::Domain;
use crate::core::traits::RunParentMetadata;
use crate::core::{
    AggregationStore, AssignmentTarget, BatchClaim, BatchFailOutcome, BatchQueueCounts,
    CompletedBatch, ControlPlaneStore, ControllerTaskOutput, EvaluationBatch,
    EvaluatorPerformanceSnapshot, InsertBatchesOutcome, NodeAssignmentUpdate, NodeCapabilities,
    NodeLaunchRequest, QueueBlocker, RegisteredNode, RunReadStore, RunSampleProgress, RunSpec,
    RunSpecStore, RunStageSnapshot, RunTask, RunTaskInput, RunTaskStore,
    SamplerAggregatorCheckpoint, SamplerAggregatorPerformanceSnapshot, SamplerQueueTuning,
    StoreError, TaskMeasurementOutput, WorkQueueStore, WorkerRole,
};
use crate::evaluation::BatchResult;
use crate::stores::{
    EvaluatorPerformanceHistoryEntry, RegisteredWorkerEntry, RunProgress, RuntimeLogPage,
    SamplerPerformanceHistoryEntry, TaskOutputSnapshot, TaskStageSnapshot,
};
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{self, Instant};

/// State of the scripted database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Database {
    Up,
    /// Every call fails with a database error.
    Down,
    /// Every call waits forever, like a stalled connection.
    Stalled,
    /// Every call succeeds after this delay.
    Slow(Duration),
    /// Renewals fail with a database error, as when another node uuid has
    /// taken over the name; other calls succeed.
    TakenOver,
    /// Renewals fail with a non-database error; other calls succeed.
    RejectsRenewal,
}

/// A recorded store call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Call {
    Announce,
    RecordActivity,
    ControlState,
    SetCurrent,
    ClearCurrent,
    LoadRunSpec(i32),
    ExpireLease,
}

pub(super) struct NodeScript {
    database: Mutex<Database>,
    desired: Mutex<Option<AssignmentTarget>>,
    shutdown_requested: AtomicBool,
    /// Activity writes never finish, as behind a row lock held elsewhere.
    activity_blocks: AtomicBool,
    calls: Mutex<Vec<(Instant, Call)>>,
}

impl NodeScript {
    pub(super) fn new(desired: Option<AssignmentTarget>) -> Arc<Self> {
        Arc::new(Self {
            database: Mutex::new(Database::Up),
            desired: Mutex::new(desired),
            shutdown_requested: AtomicBool::new(false),
            activity_blocks: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn database(&self) -> Database {
        *self.database.lock().unwrap()
    }

    pub(super) fn set_database(&self, database: Database) {
        *self.database.lock().unwrap() = database;
    }

    pub(super) fn set_desired(&self, desired: Option<AssignmentTarget>) {
        *self.desired.lock().unwrap() = desired;
    }

    pub(super) fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
    }

    pub(super) fn block_activity_writes(&self) {
        self.activity_blocks.store(true, Ordering::SeqCst);
    }

    pub(super) fn calls(&self) -> Vec<(Instant, Call)> {
        self.calls.lock().unwrap().clone()
    }

    /// A database write of the role itself; not recorded.
    pub(super) async fn role_write(&self) -> Result<(), StoreError> {
        self.respond(false).await
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push((Instant::now(), call));
    }

    async fn call(&self, call: Call) -> Result<(), StoreError> {
        self.record(call);
        self.respond(call == Call::Announce).await
    }

    async fn respond(&self, renewal: bool) -> Result<(), StoreError> {
        match self.database() {
            Database::Up => Ok(()),
            Database::TakenOver | Database::RejectsRenewal if !renewal => Ok(()),
            Database::TakenOver => Err(StoreError::Database(
                "node name is already owned by another live node uuid".into(),
            )),
            Database::RejectsRenewal => Err(StoreError::invalid_input("node renewal rejected")),
            Database::Down => Err(StoreError::Database("connection refused".into())),
            Database::Stalled => future::pending().await,
            Database::Slow(latency) => {
                time::sleep(latency).await;
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct ScriptedStore {
    pub(super) script: Arc<NodeScript>,
}

#[async_trait]
impl RunSpecStore for ScriptedStore {
    async fn load_run_spec(&self, run_id: i32) -> Result<Option<RunSpec>, StoreError> {
        // A restart attempt: without a RunSpec no role is built.
        self.script.call(Call::LoadRunSpec(run_id)).await?;
        Ok(None)
    }
}

#[async_trait]
impl ControlPlaneStore for ScriptedStore {
    async fn try_lock_task_control(&self) -> Result<Option<Box<dyn Send>>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn update_desired_assignments(
        &self,
        _updates: &[NodeAssignmentUpdate],
    ) -> Result<bool, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn assign_worker_pool(
        &self,
        _node_name: &str,
        _role: WorkerRole,
        _run_id: i32,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn announce_node(
        &self,
        _node_name: &str,
        _node_uuid: &str,
        _capabilities: &NodeCapabilities,
    ) -> Result<(), StoreError> {
        self.script.call(Call::Announce).await
    }

    async fn record_worker_activity(
        &self,
        _node_uuid: &str,
        _activity: &JsonValue,
    ) -> Result<(), StoreError> {
        if self.script.activity_blocks.load(Ordering::SeqCst) {
            self.script.record(Call::RecordActivity);
            return future::pending().await;
        }
        self.script.call(Call::RecordActivity).await
    }

    async fn set_current_assignment(
        &self,
        _node_uuid: &str,
        _role: WorkerRole,
        _run_id: i32,
    ) -> Result<(), StoreError> {
        self.script.call(Call::SetCurrent).await
    }

    async fn clear_current_assignment(&self, _node_uuid: &str) -> Result<(), StoreError> {
        self.script.call(Call::ClearCurrent).await
    }

    async fn clear_desired_assignment(&self, _node_name: &str) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn clear_desired_assignments_for_run(&self, _run_id: i32) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn clear_desired_assignments_for_run_except_node(
        &self,
        _run_id: i32,
        _keep_node_name: &str,
    ) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn clear_all_desired_assignments(&self) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_desired_assignment(
        &self,
        _node_name: &str,
    ) -> Result<Option<AssignmentTarget>, StoreError> {
        self.script.call(Call::ControlState).await?;
        Ok(*self.script.desired.lock().unwrap())
    }

    async fn list_desired_assignments(
        &self,
        _node_name: Option<&str>,
    ) -> Result<BTreeMap<String, AssignmentTarget>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn list_nodes(
        &self,
        _node_name: Option<&str>,
    ) -> Result<Vec<RegisteredNode>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn create_node_launch_request(
        &self,
        _backend: &str,
        _requested_count: i32,
        _name_prefix: Option<&str>,
        _args: &JsonValue,
    ) -> Result<NodeLaunchRequest, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn list_node_launch_requests(&self) -> Result<Vec<NodeLaunchRequest>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn update_node_launch_request_state(
        &self,
        _id: i64,
        _state: &str,
        _started_count: i32,
        _result: &JsonValue,
        _error: Option<&str>,
    ) -> Result<NodeLaunchRequest, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn count_active_evaluator_nodes(&self, _run_id: i32) -> Result<i64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn request_node_shutdown(&self, _node_name: &str) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn request_all_nodes_shutdown(&self) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn request_idle_nodes_shutdown(&self) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn node_control_state(
        &self,
        _node_name: &str,
        _node_uuid: &str,
    ) -> Result<(bool, Option<AssignmentTarget>), StoreError> {
        self.script.call(Call::ControlState).await?;
        Ok((
            self.script.shutdown_requested.load(Ordering::SeqCst),
            *self.script.desired.lock().unwrap(),
        ))
    }

    async fn expire_node_lease(&self, _node_uuid: &str) -> Result<(), StoreError> {
        self.script.call(Call::ExpireLease).await
    }

    async fn create_run(
        &self,
        _name: &str,
        _run_toml: &str,
        _provenance: &JsonValue,
        _integration_params: &JsonValue,
        _target: Option<&JsonValue>,
        _target_error: Option<&JsonValue>,
        _domain: &Domain,
        _initial_stage_snapshot: &RunStageSnapshot,
        _initial_tasks: &[RunTaskInput],
        _parent: Option<&RunParentMetadata>,
    ) -> Result<i32, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn remove_run(&self, _run_id: i32) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }
}

#[async_trait]
impl WorkQueueStore for ScriptedStore {
    async fn insert_batches(
        &self,
        _run_id: i32,
        _task_id: i64,
        _requires_training_values: bool,
        _batch_ids: &[i64],
        _batches: &[EvaluationBatch],
    ) -> Result<InsertBatchesOutcome, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_batch_queue_counts(
        &self,
        _run_id: i32,
        _task_id: Option<i64>,
        _completed_after_batch_id: Option<i64>,
    ) -> Result<BatchQueueCounts, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_queue_blocker(
        &self,
        _run_id: i32,
        _task_id: i64,
        _after_batch_id: Option<i64>,
    ) -> Result<Option<QueueBlocker>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn claim_batch(
        &self,
        _run_id: i32,
        _node_uuid: &str,
        _claim_token: &str,
    ) -> Result<Option<BatchClaim>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn release_claimed_batches_for_worker(
        &self,
        _run_id: i32,
        _node_uuid: &str,
    ) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn release_untracked_claims(
        &self,
        _run_id: i32,
        _node_uuid: &str,
        _tracked_tokens: &[String],
        _max_batch_reclaims: i32,
    ) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn submit_batch_results(
        &self,
        _batch_id: i64,
        _node_uuid: &str,
        _claim_token: &str,
        _result: &BatchResult,
        _eval_time_ms: f64,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn record_evaluator_performance_snapshot(
        &self,
        _snapshot: &EvaluatorPerformanceSnapshot,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn record_sampler_performance_snapshot(
        &self,
        _snapshot: &SamplerAggregatorPerformanceSnapshot,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn fail_batch(
        &self,
        _batch_id: i64,
        _node_uuid: &str,
        _claim_token: &str,
        _last_error: &str,
        _max_batch_retries: i32,
    ) -> Result<BatchFailOutcome, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn fetch_completed_batches(
        &self,
        _run_id: i32,
        _task_id: i64,
        _limit: usize,
        _strict_ordering: bool,
        _after_batch_id: Option<i64>,
    ) -> Result<Vec<CompletedBatch>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn cleanup_consumed_completed_batches(
        &self,
        _run_id: i32,
        _up_to_batch_id: i64,
        _limit: usize,
    ) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn reclaim_abandoned_batches(
        &self,
        _run_id: i32,
        _max_batch_reclaims: i32,
    ) -> Result<u64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }
}

#[async_trait]
impl AggregationStore for ScriptedStore {
    async fn load_current_accumulator(
        &self,
        _run_id: i32,
    ) -> Result<Option<JsonValue>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn persist_task_result_snapshot(
        &self,
        _run_id: i32,
        _task_id: i64,
        _result: &JsonValue,
    ) -> Result<i64, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_sampler_checkpoint(
        &self,
        _run_id: i32,
    ) -> Result<Option<SamplerAggregatorCheckpoint>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_stage_snapshot(
        &self,
        _snapshot_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_latest_stage_snapshot_before_sequence(
        &self,
        _run_id: i32,
        _sequence_nr: i32,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_task_activation_snapshot(
        &self,
        _run_id: i32,
        _task_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_run_sample_progress(
        &self,
        _run_id: i32,
    ) -> Result<Option<RunSampleProgress>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn save_aggregation(
        &self,
        _run_id: i32,
        _task_id: i64,
        _current_accumulator: &JsonValue,
        _persisted_observable: Option<&JsonValue>,
        _delta_batches_completed: i32,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn save_sampler_checkpoint(
        &self,
        _run_id: i32,
        _checkpoint: &SamplerAggregatorCheckpoint,
        _stage: Option<&RunStageSnapshot>,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn save_run_sample_progress(
        &self,
        _run_id: i32,
        _nr_produced_samples: i64,
        _nr_completed_samples: i64,
        _sampler_runner_uptime_ms: f64,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn save_run_stage_snapshot(
        &self,
        _snapshot: &RunStageSnapshot,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }
}

#[async_trait]
impl RunTaskStore for ScriptedStore {
    async fn allocate_campaign_samples(
        &self,
        _task_id: i64,
        _requests: &[(i32, i64)],
    ) -> Result<BTreeMap<i32, i64>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn campaign_sample_allowance(
        &self,
        _run_id: i32,
        _task_id: i64,
    ) -> Result<Option<i64>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn append_run_tasks(
        &self,
        _run_id: i32,
        _tasks: &[RunTaskInput],
    ) -> Result<Vec<RunTask>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn list_run_tasks(&self, _run_id: i32) -> Result<Vec<RunTask>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_run_task(&self, _task_id: i64) -> Result<Option<RunTask>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn remove_pending_run_task(
        &self,
        _run_id: i32,
        _task_id: i64,
    ) -> Result<bool, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn update_run_task_queue_tuning(
        &self,
        _run_id: i32,
        _task_id: i64,
        _queue_tuning: Option<SamplerQueueTuning>,
    ) -> Result<RunTask, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn load_active_run_task(&self, _run_id: i32) -> Result<Option<RunTask>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn activate_next_run_task(&self, _run_id: i32) -> Result<Option<RunTask>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn update_run_task_progress(
        &self,
        _task_id: i64,
        _nr_produced_samples: i64,
        _nr_completed_samples: i64,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn set_run_task_spawn_origin(
        &self,
        _task_id: i64,
        _spawned_from_snapshot_id: Option<i64>,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn complete_run_task(&self, _task_id: i64) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn persist_task_measurement_output(
        &self,
        _task_id: i64,
        _output: &TaskMeasurementOutput,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn persist_task_controller_output(
        &self,
        _task_id: i64,
        _output: &ControllerTaskOutput,
    ) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn fail_run_task(&self, _task_id: i64, _reason: &str) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }
}

#[async_trait]
impl RunReadStore for ScriptedStore {
    async fn health_check(&self) -> Result<(), StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_all_runs(&self) -> Result<Vec<RunProgress>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_run_progress(&self, _run_id: i32) -> Result<Option<RunProgress>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_child_run_ids_for_task(
        &self,
        _parent_run_id: i32,
        _parent_task_id: i64,
        _spawn_kind: &str,
    ) -> Result<Vec<(String, i32)>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_task_output_snapshots(
        &self,
        _run_id: i32,
        _task_id: i64,
        _after_snapshot_id: Option<i64>,
        _limit: i64,
    ) -> Result<Vec<TaskOutputSnapshot>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_latest_task_stage_snapshot(
        &self,
        _run_id: i32,
        _task_id: i64,
    ) -> Result<Option<TaskStageSnapshot>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_latest_task_stage_snapshot_id(
        &self,
        _run_id: i32,
        _task_id: i64,
    ) -> Result<Option<String>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_runtime_logs(
        &self,
        _limit: i64,
        _source: Option<&str>,
        _run_id: Option<i32>,
        _include_child_runs: bool,
        _node_name: Option<&str>,
        _node_uuid: Option<&str>,
        _level: Option<&str>,
        _query: Option<&str>,
        _before_id: Option<i64>,
    ) -> Result<RuntimeLogPage, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_registered_workers(
        &self,
        _run_id: Option<i32>,
    ) -> Result<Vec<RegisteredWorkerEntry>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_evaluator_performance_history(
        &self,
        _run_id: i32,
        _limit: i64,
        _worker_id: Option<&str>,
    ) -> Result<Vec<EvaluatorPerformanceHistoryEntry>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }

    async fn get_sampler_performance_history(
        &self,
        _run_id: i32,
        _limit: i64,
        _worker_id: Option<&str>,
    ) -> Result<Vec<SamplerPerformanceHistoryEntry>, StoreError> {
        unreachable!("not used by node supervisor tests")
    }
}
