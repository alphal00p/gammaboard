//! Postgres-backed implementations of store contracts.

pub(crate) mod campaign;
pub(crate) mod campaign_edits;
mod external_launch;
mod read;
mod run_admission;
mod run_spec;
mod runtime_log;

use super::SamplerFence;
use super::queries;
use crate::Domain;
use crate::core::SamplerAggregatorCheckpoint;
use crate::core::{
    AggregationStore, AssignmentTarget, BatchClaim, BatchQueueCounts, CompletedBatch,
    ControlPlaneStore, EvaluatorPerformanceSnapshot, NodeLeaseRenewal, RegisteredNode,
    RunSampleProgress, RunStageSnapshot, RunTask, RunTaskInput, RunTaskStore,
    SamplerAggregatorPerformanceSnapshot, StoreError, WorkQueueStore, WorkerRole,
    generated_task_name,
};
use crate::core::{EvaluationBatch, SubmitAttempt, WorkHint};
use crate::core::{IntegrationParams, RunSpec, SamplerQueueTuning, canonical_task_toml};
use crate::database_traffic as traffic;
use crate::evaluation::BatchResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;

type SchemaCache = std::sync::Arc<
    tokio::sync::Mutex<
        std::collections::HashMap<
            (i64, String),
            std::sync::Arc<crate::evaluation::accumulator_payload::AccumulatorSchema>,
        >,
    >,
>;
/// Accumulator schemas this process has registered, by task (when the submitter
/// knows it) and id. A task that lacks one asks for it, so a stale entry costs a
/// round trip, not correctness.
type RegisteredSchemas =
    std::sync::Arc<std::sync::Mutex<crate::stores::queries::RegisteredSchemas>>;

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
    traffic: Option<crate::database_traffic::Meter>,
    creation_request: Option<(String, JsonValue)>,
    batch_listener: Option<std::sync::Arc<tokio::sync::Mutex<BatchListener>>>,
    result_listener: Option<std::sync::Arc<tokio::sync::Mutex<BatchListener>>>,
    schemas: SchemaCache,
    registered_schemas: RegisteredSchemas,
    queue_encoder:
        std::sync::Arc<std::sync::Mutex<crate::evaluation::accumulator_payload::QueueEncoder>>,
    /// Set on a sampler_aggregator role store: its durable sampler writes are
    /// fenced on the role still owning the run (see [`SamplerFence`]).
    sampler_fence: Option<std::sync::Arc<SamplerFence>>,
}

/// Claims and wakeups share one connection. PgListener only repairs connections
/// lost while receiving; errors through its Executor must invalidate it here.
struct BatchListener {
    channel: String,
    connection: Option<sqlx::postgres::PgListener>,
}

impl BatchListener {
    async fn connection(
        &mut self,
        pool: &PgPool,
    ) -> Result<&mut sqlx::postgres::PgListener, sqlx::Error> {
        if self.connection.is_none() {
            let mut connection = sqlx::postgres::PgListener::connect_with(pool).await?;
            connection.listen(&self.channel).await?;
            self.connection = Some(connection);
        }
        Ok(self.connection.as_mut().expect("connected listener"))
    }

    fn finish<T>(&mut self, result: Result<T, sqlx::Error>) -> Result<T, sqlx::Error> {
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

impl PgStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            traffic: None,
            creation_request: None,
            batch_listener: None,
            result_listener: None,
            schemas: Default::default(),
            registered_schemas: Default::default(),
            queue_encoder: Default::default(),
            sampler_fence: None,
        }
    }

    pub(crate) async fn load_current_accumulator_for_task(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<JsonValue>, StoreError> {
        self.measured(
            Some(task_id),
            crate::database_traffic::PUBLICATIONS,
            async {
                queries::get_run_current_accumulator_for_task(&self.pool, run_id, task_id)
                    .await
                    .map_err(map_sqlx)
            },
        )
        .await
    }

    /// Fence this store's durable sampler writes: queue inserts and cleanup,
    /// aggregation publications, checkpoints, checkpoint recovery, drain
    /// acknowledgements and the task's progress and completion. A write whose
    /// role no longer owns the run fails with `RetryActivation` and changes
    /// nothing. Stores without a fence, such as benchmarks and the control
    /// plane, write unconditionally.
    pub fn with_sampler_fence(mut self, fence: SamplerFence) -> Self {
        self.sampler_fence = Some(std::sync::Arc::new(fence));
        self
    }

    /// Verify the sampler fence, if any, at the start of `conn`'s transaction.
    pub(super) async fn check_sampler_fence(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<(), StoreError> {
        match self.sampler_fence.as_deref() {
            Some(fence) => fence.check(conn).await.map_err(map_fenced),
            None => Ok(()),
        }
    }

    /// Begin a transaction for a sampler write, fenced on a sampler role store.
    async fn begin_sampler_write(
        &self,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        self.check_sampler_fence(&mut tx).await?;
        Ok(tx)
    }

    pub fn with_traffic(mut self, meter: crate::database_traffic::Meter) -> Self {
        self.traffic = Some(meter);
        self
    }
    pub(super) async fn measured<F: std::future::Future>(
        &self,
        task: Option<i64>,
        category: usize,
        future: F,
    ) -> F::Output {
        if let Some(meter) = &self.traffic {
            meter.scope(task, category, future).await
        } else {
            future.await
        }
    }
    /// Subscribe before this evaluator's first claim. The listener also executes
    /// claims, leaving the other role connection available for submissions and
    /// telemetry. The pool must have room for at least two connections.
    pub async fn listen_for_batches(mut self, run_id: i32) -> Result<Self, StoreError> {
        if self.pool.options().get_max_connections() < 2 {
            return Err(StoreError::invalid_input(
                "evaluator requires two database connections",
            ));
        }
        let mut listener = BatchListener {
            channel: format!("gammaboard_batches_{run_id}"),
            connection: None,
        };
        listener.connection(&self.pool).await.map_err(map_sqlx)?;
        self.batch_listener = Some(std::sync::Arc::new(tokio::sync::Mutex::new(listener)));
        Ok(self)
    }

    pub async fn listen_for_results(mut self, run_id: i32) -> Result<Self, StoreError> {
        if self.pool.options().get_max_connections() < 2 {
            return Ok(self);
        }
        let mut listener = BatchListener {
            channel: format!("gammaboard_results_{run_id}"),
            connection: None,
        };
        listener.connection(&self.pool).await.map_err(map_sqlx)?;
        self.result_listener = Some(std::sync::Arc::new(tokio::sync::Mutex::new(listener)));
        Ok(self)
    }

    async fn load_accumulator_schemas(
        &self,
        task: i64,
        ids: Vec<String>,
    ) -> Result<
        std::collections::HashMap<
            String,
            std::sync::Arc<crate::evaluation::accumulator_payload::AccumulatorSchema>,
        >,
        StoreError,
    > {
        self.measured(Some(task), crate::database_traffic::DEFINITIONS, async {
        let mut ready = std::collections::HashMap::new();
        let mut missing = std::collections::BTreeSet::new();
        {
            let cache = self.schemas.lock().await;
            for id in ids {
                if let Some(schema) = cache.get(&(task, id.clone())) {
                    ready.insert(id, schema.clone());
                } else {
                    missing.insert(id);
                }
            }
        }
        if !missing.is_empty() {
            let ids: Vec<_> = missing.into_iter().collect();
            let rows:Vec<(String,Vec<u8>)>=sqlx::query_as("SELECT schema_id,payload FROM batch_accumulator_schemas WHERE task_id=$1 AND schema_id=ANY($2)")
                .bind(task).bind(&ids).fetch_all(traffic::read(&self.pool)).await?;
            for (_, bytes) in &rows { crate::database_traffic::bytes(false, crate::database_traffic::DEFINITIONS, bytes.len()); }
            if rows.len() != ids.len() {
                return Err(store_err("batch accumulator schema is missing"));
            }
            let decoded = tokio::task::spawn_blocking(move || {
                rows.into_iter()
                    .map(|(id, bytes)| {
                        crate::evaluation::accumulator_payload::load_schema(&id, &bytes)
                            .map(|schema| (id, std::sync::Arc::new(schema)))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .map_err(|e| store_err(format!("schema decoder: {e}")))??;
            let mut cache = self.schemas.lock().await;
            for (id, schema) in decoded {
                if cache.len() >= 64 {
                    cache.clear();
                }
                cache.insert((task, id.clone()), schema.clone());
                ready.insert(id, schema);
            }
        }
        Ok(ready)
        }).await
    }

    pub async fn checkpoint_status(&self, run_id: i32) -> Result<JsonValue, StoreError> {
        let status: Option<JsonValue> =
            sqlx::query_scalar("SELECT checkpoint_status FROM runs WHERE id=$1")
                .bind(run_id)
                .fetch_optional(traffic::read(&self.pool))
                .await
                .map_err(map_sqlx)?;
        Ok(status.unwrap_or_else(|| serde_json::json!({})))
    }

    pub async fn worker_activity(&self, node_name: &str) -> Result<JsonValue, StoreError> {
        let value: Option<JsonValue> =
            sqlx::query_scalar("SELECT activity FROM nodes WHERE name=$1")
                .bind(node_name)
                .fetch_optional(traffic::read(&self.pool))
                .await
                .map_err(map_sqlx)?;
        Ok(value.unwrap_or_default())
    }
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn try_task_control_transaction(
        &self,
    ) -> Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // Transaction-scoped: pool reuse cannot leak a session advisory lock.
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(1196245588, 1)")
            .fetch_one(traffic::read(&mut *tx))
            .await
            .map_err(map_sqlx)?;
        Ok(locked.then_some(tx))
    }

    pub async fn get_registered_worker_summaries(
        &self,
        run_id: Option<i32>,
    ) -> Result<Vec<crate::stores::RegisteredWorkerSummary>, StoreError> {
        Ok(queries::get_registered_worker_summaries(&self.pool, run_id).await?)
    }

    pub async fn get_registered_worker(
        &self,
        node_name: &str,
    ) -> Result<Option<crate::stores::RegisteredWorkerEntry>, StoreError> {
        Ok(queries::get_registered_worker(&self.pool, node_name).await?)
    }
}

fn store_err(message: impl Into<String>) -> StoreError {
    StoreError::store(message)
}

/// A lost sampler fence restores the role from its durable checkpoint once it
/// owns the run again; the write itself is never retried in place.
fn map_fenced(error: sqlx::Error) -> StoreError {
    match error {
        sqlx::Error::Protocol(message) if message == queries::SAMPLER_FENCE_ERROR => {
            StoreError::retry_activation(message)
        }
        error => map_sqlx(error),
    }
}

fn map_insert_error(error: sqlx::Error) -> StoreError {
    // Only explicit server rejection is safe to replay. In particular, an I/O
    // error during COMMIT (or SQLSTATE 40003) remains an uncertain outcome.
    if let Some(code) = error.as_database_error().and_then(|error| error.code())
        && matches!(code.as_ref(), "55P03" | "40P01" | "40001")
    {
        return StoreError::RetryableTransaction {
            sqlstate: code.into_owned(),
            message: error.to_string(),
        };
    }
    map_fenced(error)
}

/// Identity rejections cannot be repaired by retrying a heartbeat.
fn map_node_announcement(err: sqlx::Error) -> StoreError {
    match &err {
        sqlx::Error::Database(error)
            if error.code().as_deref() == Some("P0001")
                && error.message()
                    == "worker deployment/build identity does not match the active deployment" =>
        {
            StoreError::invalid_input(error.message())
        }
        _ => map_sqlx(err),
    }
}

pub(crate) fn map_sqlx(err: sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(db_err) = &err {
        if db_err.code().as_deref() == Some("23505") {
            // The holder may be about to stop; whoever wants the slot waits.
            if db_err.constraint() == Some("idx_nodes_current_sampler_run") {
                return StoreError::retry_activation(
                    "run already has a current sampler_aggregator node",
                );
            }
            if db_err.constraint() == Some("run_tasks_name_unique") {
                return StoreError::invalid_input("task name must be unique within a run");
            }
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some("nodes_pool_assignment_pair_check")
                    | Some("nodes_desired_assignment_pair_check")
                    | Some("nodes_current_assignment_pair_check")
            )
        {
            return StoreError::invalid_input(
                "node pool/desired/current role and run fields must be both set or both null",
            );
        }
    }
    StoreError::from(err)
}

fn node_launch_request_from_raw(
    (
        id,
        created_at,
        updated_at,
        state,
        backend,
        requested_count,
        started_count,
        name_prefix,
        args,
        result,
        error,
    ): queries::NodeLaunchRequestRaw,
) -> crate::core::NodeLaunchRequest {
    crate::core::NodeLaunchRequest {
        id,
        created_at,
        updated_at,
        state,
        backend,
        requested_count,
        started_count,
        name_prefix,
        args,
        result,
        error,
    }
}

fn serialize_task(task: &RunTaskInput) -> Result<JsonValue, StoreError> {
    serde_json::to_value(&task.task)
        .map_err(|err| store_err(format!("failed to serialize run task: {err}")))
}

fn serialize_task_toml(task: &RunTaskInput) -> Result<String, StoreError> {
    canonical_task_toml(task)
        .map_err(|err| store_err(format!("failed to serialize run task TOML: {err}")))
}

fn run_spec_from_integration_params(
    run_id: i32,
    domain: Domain,
    params: IntegrationParams,
) -> Result<RunSpec, StoreError> {
    Ok(RunSpec {
        run_id,
        domain,
        integration_params: params,
    })
}

pub(super) fn decode_run_spec(
    run_id: i32,
    integration_params: JsonValue,
    domain: JsonValue,
) -> Result<RunSpec, StoreError> {
    if !integration_params.is_object() {
        return Err(store_err(format!(
            "invalid integration_params payload for run_id={run_id}: expected object"
        )));
    }

    let obj = integration_params.as_object().unwrap();
    if !obj.contains_key("evaluator_runner_params") {
        return Err(store_err(format!(
            "invalid integration_params payload for run_id={run_id}: missing evaluator_runner_params"
        )));
    }
    if !obj.contains_key("sampler_aggregator_runner_params") {
        return Err(store_err(format!(
            "invalid integration_params payload for run_id={run_id}: missing sampler_aggregator_runner_params"
        )));
    }

    let params: IntegrationParams = serde_json::from_value(integration_params).map_err(|err| {
        store_err(format!(
            "invalid integration_params payload for run_id={run_id}: {err}"
        ))
    })?;
    let domain: Domain = serde_json::from_value(domain)
        .map_err(|err| store_err(format!("invalid domain payload for run_id={run_id}: {err}")))?;

    run_spec_from_integration_params(run_id, domain, params)
}

fn parse_run_create_payload(integration_params: &JsonValue) -> Result<JsonValue, StoreError> {
    let root = integration_params.as_object().cloned().ok_or_else(|| {
        store_err("run create payload must be an object (integration_params json)")
    })?;

    Ok(JsonValue::Object(root))
}

fn decode_node_assignment(
    role: Option<String>,
    run_id: Option<i32>,
    invalid_row_message: &str,
) -> Result<Option<AssignmentTarget>, StoreError> {
    match (role, run_id) {
        (Some(role), Some(run_id)) => Ok(Some(AssignmentTarget {
            role: role.parse().map_err(store_err)?,
            run_id,
        })),
        (None, None) => Ok(None),
        _ => Err(store_err(invalid_row_message)),
    }
}

#[async_trait::async_trait]
impl ControlPlaneStore for PgStore {
    async fn is_task_control_leader(&self, name: &str, uuid: &str) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT name=$1 AND uuid=$2 FROM nodes WHERE lease_expires_at>now() ORDER BY name LIMIT 1"
        ).bind(name).bind(uuid).fetch_optional(traffic::read(&self.pool)).await.map_err(map_sqlx)?.unwrap_or(false))
    }

    async fn try_lock_task_control(&self) -> Result<Option<Box<dyn Send>>, StoreError> {
        Ok(self
            .try_task_control_transaction()
            .await?
            .map(|tx| Box::new(tx) as Box<dyn Send>))
    }

    async fn record_worker_activity(
        &self,
        node_uuid: &str,
        activity: &JsonValue,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE nodes SET activity=$2 WHERE uuid=$1 AND lease_expires_at>now() AND activity IS DISTINCT FROM $2")
            .bind(node_uuid).bind(activity).execute(traffic::write(&self.pool)).await.map_err(map_sqlx)?;
        Ok(())
    }

    async fn account_node_cpu_time(
        &self,
        node_name: &str,
        node_uuid: &str,
    ) -> Result<(), StoreError> {
        queries::account_node_cpu_time(&self.pool, node_name, node_uuid)
            .await
            .map_err(map_sqlx)
    }

    async fn worker_pool_branches(&self, run_id: i32) -> Result<Vec<(i32, i32, bool)>, StoreError> {
        sqlx::query_as(
            r#"
            WITH RECURSIVE branches AS (
                SELECT id, id AS branch, COALESCE(integration_params->>'run_kind', 'integration') <> 'integration' AS controller FROM runs WHERE parent_run_id=$1
                UNION ALL SELECT r.id, b.branch, b.controller FROM runs r JOIN branches b ON r.parent_run_id=b.id
            ) SELECT id, branch, controller FROM branches
        "#,
        )
        .bind(run_id)
        .fetch_all(traffic::read(&self.pool))
        .await
        .map_err(map_sqlx)
    }

    async fn update_desired_assignments(
        &self,
        updates: &[crate::core::NodeAssignmentUpdate],
    ) -> Result<bool, StoreError> {
        queries::update_desired_assignments(&self.pool, updates)
            .await
            .map_err(map_sqlx)
    }

    async fn assign_worker_pool(
        &self,
        node_name: &str,
        role: WorkerRole,
        run_id: i32,
    ) -> Result<(), StoreError> {
        match queries::assign_worker_pool(&self.pool, node_name, role, run_id)
            .await
            .map_err(map_sqlx)?
        {
            queries::PoolAssignmentOutcome::Assigned => Ok(()),
            queries::PoolAssignmentOutcome::NodeNotLive => Err(StoreError::not_found(format!(
                "node '{node_name}' is not live"
            ))),
            queries::PoolAssignmentOutcome::SamplerOccupied => Err(StoreError::invalid_input(
                "run already has a sampler_aggregator assignment; remove its existing sampler from the pool before assigning another node",
            )),
        }
    }

    async fn announce_node(
        &self,
        node_name: &str,
        node_uuid: &str,
        capabilities: &crate::core::NodeCapabilities,
    ) -> Result<(), StoreError> {
        let registered = queries::announce_node(&self.pool, node_name, node_uuid, capabilities)
            .await
            .map_err(map_node_announcement)?;
        if !registered {
            return Err(StoreError::invalid_input(format!(
                "node name '{node_name}' is already owned by another live node uuid or reserved for replacement"
            )));
        }
        Ok(())
    }

    async fn renew_node_lease(
        &self,
        node_name: &str,
        node_uuid: &str,
        capabilities: &crate::core::NodeCapabilities,
    ) -> Result<NodeLeaseRenewal, StoreError> {
        let capabilities = serde_json::to_value(capabilities)?;
        queries::renew_node_lease(&self.pool, node_name, node_uuid, &capabilities)
            .await
            .map_err(map_node_announcement)?
            .ok_or_else(|| StoreError::invalid_input(format!(
                "node '{node_name}' no longer owns this registration or has a replacement pending"
            )))
    }

    async fn activate_desired_assignment(
        &self,
        node_uuid: &str,
        target: AssignmentTarget,
    ) -> Result<(), StoreError> {
        let result =
            queries::activate_assignment(&self.pool, node_uuid, target.role, target.run_id, true)
                .await;
        match result {
            Ok(rows) if rows.rows_affected() == 1 => Ok(()),
            Ok(_) => Err(StoreError::retry_activation(
                "lease or desired assignment changed",
            )),
            Err(sqlx::Error::Database(db))
                if db.code().as_deref() == Some("23505")
                    && db.constraint() == Some("idx_nodes_current_sampler_run") =>
            {
                // The expiry sweep skips locked rows. A previous owner can
                // therefore still hold the unique slot until the next poll.
                Err(StoreError::retry_activation(
                    "previous sampler is still active",
                ))
            }
            Err(error) => Err(map_sqlx(error)),
        }
    }

    async fn set_current_assignment(
        &self,
        node_uuid: &str,
        role: WorkerRole,
        run_id: i32,
    ) -> Result<(), StoreError> {
        queries::set_current_assignment(&self.pool, node_uuid, role, run_id)
            .await
            .map_err(map_sqlx)
    }

    async fn clear_current_assignment(&self, node_uuid: &str) -> Result<(), StoreError> {
        queries::clear_current_assignment(&self.pool, node_uuid)
            .await
            .map_err(map_sqlx)
    }

    async fn clear_desired_assignment(&self, node_name: &str) -> Result<(), StoreError> {
        queries::clear_desired_assignment(&self.pool, node_name)
            .await
            .map_err(map_sqlx)
    }

    async fn pause_worker_pool(&self, run_id: i32) -> Result<u64, StoreError> {
        let result = sqlx::query("UPDATE nodes SET desired_run_id=NULL, desired_role=NULL, updated_at=now() WHERE pool_run_id=worker_pool_root($1) AND desired_run_id IS NOT NULL")
            .bind(run_id).execute(traffic::write(&self.pool)).await.map_err(map_sqlx)?;
        Ok(result.rows_affected())
    }

    async fn finish_run_assignments(&self, run_id: i32) -> Result<u64, StoreError> {
        let result = sqlx::query(r#"
            WITH destination AS (
                SELECT r.parent_run_id AS id FROM runs r
                JOIN run_tasks t ON t.id=r.parent_task_id AND t.run_id=r.parent_run_id
                WHERE r.id=$1 AND t.state='active'
            ) UPDATE nodes SET
                desired_run_id=(SELECT id FROM destination),
                desired_role=CASE WHEN EXISTS(SELECT 1 FROM destination) THEN desired_role ELSE NULL END,
                pool_run_id=CASE WHEN EXISTS(SELECT 1 FROM destination) THEN pool_run_id ELSE NULL END,
                pool_role=CASE WHEN EXISTS(SELECT 1 FROM destination) THEN pool_role ELSE NULL END,
                updated_at=now()
            WHERE desired_run_id=$1 OR pool_run_id=$1
        "#).bind(run_id).execute(traffic::write(&self.pool)).await.map_err(map_sqlx)?;
        Ok(result.rows_affected())
    }

    async fn clear_desired_assignments_for_run(&self, run_id: i32) -> Result<u64, StoreError> {
        queries::clear_desired_assignments_for_run(&self.pool, run_id)
            .await
            .map_err(map_sqlx)
    }

    async fn clear_desired_assignments_for_run_except_node(
        &self,
        run_id: i32,
        keep_node_name: &str,
    ) -> Result<u64, StoreError> {
        queries::clear_desired_assignments_for_run_except_node(&self.pool, run_id, keep_node_name)
            .await
            .map_err(map_sqlx)
    }

    async fn clear_all_desired_assignments(&self) -> Result<u64, StoreError> {
        queries::clear_all_desired_assignments(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    async fn get_desired_assignment(
        &self,
        node_name: &str,
    ) -> Result<Option<AssignmentTarget>, StoreError> {
        let assignment = queries::get_desired_assignment(&self.pool, node_name)
            .await
            .map_err(map_sqlx)?;
        assignment
            .map(|row| {
                Ok(AssignmentTarget {
                    role: row.role.parse().map_err(store_err)?,
                    run_id: row.run_id,
                })
            })
            .transpose()
    }

    async fn list_desired_assignments(
        &self,
        node_name: Option<&str>,
    ) -> Result<std::collections::BTreeMap<String, AssignmentTarget>, StoreError> {
        queries::list_desired_assignments(&self.pool, node_name)
            .await
            .map_err(map_sqlx)?
            .into_iter()
            .map(|row| {
                Ok((
                    row.node_name,
                    AssignmentTarget {
                        role: row.role.parse().map_err(store_err)?,
                        run_id: row.run_id,
                    },
                ))
            })
            .collect()
    }

    async fn list_nodes(&self, node_name: Option<&str>) -> Result<Vec<RegisteredNode>, StoreError> {
        let rows = queries::list_nodes(&self.pool, node_name)
            .await
            .map_err(map_sqlx)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let desired_assignment = decode_node_assignment(
                row.desired_role,
                row.desired_run_id,
                "invalid node assignment row",
            )?;
            let current_assignment = decode_node_assignment(
                row.current_role,
                row.current_run_id,
                "invalid current node assignment row",
            )?;
            out.push(RegisteredNode {
                name: row.name.clone(),
                uuid: row.uuid,
                capabilities: serde_json::from_value(row.capabilities).unwrap_or_default(),
                pool_assignment: decode_node_assignment(
                    row.pool_role,
                    row.pool_run_id,
                    "invalid node pool row",
                )?,
                desired_assignment,
                current_assignment,
                last_seen: row.last_seen,
            });
        }
        Ok(out)
    }

    async fn create_node_launch_request(
        &self,
        backend: &str,
        requested_count: i32,
        name_prefix: Option<&str>,
        args: &JsonValue,
    ) -> Result<crate::core::NodeLaunchRequest, StoreError> {
        let row = queries::create_node_launch_request(
            &self.pool,
            backend,
            requested_count,
            name_prefix,
            args,
        )
        .await
        .map_err(map_sqlx)?;
        Ok(node_launch_request_from_raw(row))
    }

    async fn list_node_launch_requests(
        &self,
    ) -> Result<Vec<crate::core::NodeLaunchRequest>, StoreError> {
        queries::reconcile_fulfilled_node_launch_requests(&self.pool)
            .await
            .map_err(map_sqlx)?;
        let rows = queries::list_node_launch_requests(&self.pool)
            .await
            .map_err(map_sqlx)?;
        Ok(rows.into_iter().map(node_launch_request_from_raw).collect())
    }

    async fn update_node_launch_request_state(
        &self,
        id: i64,
        state: &str,
        started_count: i32,
        result: &JsonValue,
        error: Option<&str>,
    ) -> Result<crate::core::NodeLaunchRequest, StoreError> {
        let row = queries::update_node_launch_request_state(
            &self.pool,
            id,
            state,
            started_count,
            result,
            error,
        )
        .await
        .map_err(map_sqlx)?;
        // Local workers can announce before the launcher finishes reporting submission.
        queries::reconcile_fulfilled_node_launch_requests(&self.pool)
            .await
            .map_err(map_sqlx)?;
        Ok(node_launch_request_from_raw(row))
    }

    async fn count_active_evaluator_nodes(&self, run_id: i32) -> Result<i64, StoreError> {
        queries::count_active_evaluator_nodes(&self.pool, run_id)
            .await
            .map_err(map_sqlx)
    }

    async fn request_node_shutdown(&self, node_name: &str) -> Result<u64, StoreError> {
        queries::request_node_shutdown(&self.pool, node_name)
            .await
            .map_err(map_sqlx)
    }

    async fn request_all_nodes_shutdown(&self) -> Result<u64, StoreError> {
        queries::request_all_nodes_shutdown(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    async fn request_idle_nodes_shutdown(&self) -> Result<u64, StoreError> {
        queries::request_idle_nodes_shutdown(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    async fn node_control_state(
        &self,
        node_name: &str,
        node_uuid: &str,
    ) -> Result<(bool, Option<AssignmentTarget>), StoreError> {
        let Some((shutdown, role, run_id)) =
            queries::node_control_state(&self.pool, node_name, node_uuid)
                .await
                .map_err(map_sqlx)?
        else {
            return Ok((false, None));
        };
        let desired = decode_node_assignment(role, run_id, "invalid node assignment row")?;
        Ok((shutdown, desired))
    }

    async fn expire_node_lease(&self, node_uuid: &str) -> Result<(), StoreError> {
        queries::expire_node_lease(&self.pool, node_uuid)
            .await
            .map_err(map_sqlx)
    }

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
        parent: Option<&crate::core::traits::RunParentMetadata>,
    ) -> Result<i32, StoreError> {
        let sanitized_params = parse_run_create_payload(integration_params)?;
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some((key, payload)) = &self.creation_request {
            let fresh=sqlx::query("INSERT INTO run_creation_requests(request_id,payload) VALUES($1,$2) ON CONFLICT DO NOTHING")
                .bind(key).bind(payload).execute(traffic::write(&mut *tx)).await?.rows_affected()==1;
            let (expected, id): (JsonValue, Option<i32>) = sqlx::query_as(
                "SELECT payload,run_id FROM run_creation_requests WHERE request_id=$1 FOR UPDATE",
            )
            .bind(key)
            .fetch_one(traffic::read(&mut *tx))
            .await?;
            if &expected != payload {
                return Err(StoreError::invalid_input(
                    "request_id was already used for different creation input",
                ));
            }
            if let Some(id) = id {
                return Ok(id);
            }
            // A committed NULL is a tombstone left by deletion.
            if !fresh {
                return Err(StoreError::invalid_input(
                    "request_id refers to a deleted run",
                ));
            }
        }

        if let Some(parent) = parent {
            // Serialize child creation against retries and deletion. A crash
            // cannot leave a visible child without its parent identity.
            sqlx::query("SELECT id FROM runs WHERE id=$1 FOR NO KEY UPDATE")
                .bind(parent.run_id)
                .fetch_one(traffic::read(&mut *tx))
                .await
                .map_err(map_sqlx)?;
            if let (Some(task_id), Some(label)) = (parent.task_id, parent.spawn_label.as_ref()) {
                let existing: Option<i32> = sqlx::query_scalar(
                    "SELECT id FROM runs WHERE parent_run_id=$1 AND parent_task_id=$2 AND spawn_kind=$3 AND spawn_label=$4 ORDER BY id LIMIT 1"
                ).bind(parent.run_id).bind(task_id).bind(&parent.spawn_kind).bind(label)
                    .fetch_optional(traffic::read(&mut *tx)).await.map_err(map_sqlx)?;
                if let Some(id) = existing {
                    return Ok(id);
                }
            }
        }
        let run_id = sqlx::query_scalar(
            r#"
            INSERT INTO runs (
                name,
                run_toml,
                provenance,
                integration_params,
                target, target_error,
                point_spec, parent_run_id, parent_task_id, spawn_kind, spawn_label
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(run_toml)
        .bind(provenance)
        .bind(&sanitized_params)
        .bind(target)
        .bind(target_error)
        .bind(sqlx::types::Json(domain))
        .bind(parent.map(|p| p.run_id))
        .bind(parent.and_then(|p| p.task_id))
        .bind(parent.map(|p| p.spawn_kind.as_str()))
        .bind(parent.and_then(|p| p.spawn_label.as_deref()))
        .fetch_one(traffic::read(&mut *tx))
        .await
        .map_err(map_sqlx)?;
        queries::insert_run_stage_snapshot(
            &mut tx,
            &RunStageSnapshot {
                id: None,
                run_id,
                task_id: None,
                name: initial_stage_snapshot.name.clone(),
                sequence_nr: Some(0),
                queue_empty: initial_stage_snapshot.queue_empty,
                sampler_snapshot: initial_stage_snapshot.sampler_snapshot.clone(),
                observable_state: initial_stage_snapshot.observable_state.clone(),
                evaluator: initial_stage_snapshot.evaluator.clone(),

                batch_transforms: initial_stage_snapshot.batch_transforms.clone(),
            },
        )
        .await
        .map_err(map_sqlx)?;

        for (offset, task) in initial_tasks.iter().enumerate() {
            let sequence_nr = offset as i32 + 1;
            let task_name = task
                .name
                .clone()
                .unwrap_or_else(|| generated_task_name(&task.task, sequence_nr));
            sqlx::query(
                r#"
                INSERT INTO run_tasks (
                    run_id,
                    name,
                    sequence_nr,
                    task,
                    task_toml,
                    state
                )
                VALUES ($1, $2, $3, $4, $5, 'pending')
                "#,
            )
            .bind(run_id)
            .bind(task_name)
            .bind(sequence_nr)
            .bind(serialize_task(task)?)
            .bind(serialize_task_toml(task)?)
            .execute(traffic::write(&mut *tx))
            .await
            .map_err(map_sqlx)?;
        }

        if let Some((key, _)) = &self.creation_request {
            sqlx::query("UPDATE run_creation_requests SET run_id=$2 WHERE request_id=$1")
                .bind(key)
                .bind(run_id)
                .execute(traffic::write(&mut *tx))
                .await?;
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(run_id)
    }

    async fn record_evaluator_metadata(
        &self,
        run_id: i32,
        metadata: &JsonValue,
    ) -> Result<(), StoreError> {
        self.measured(None,crate::database_traffic::DEFINITIONS,async {
        sqlx::query(
            "UPDATE runs SET provenance = jsonb_set(provenance, '{evaluator_metadata}', $2, true) WHERE id = $1",
        )
        .bind(run_id)
        .bind(traffic::config(metadata))
        .execute(traffic::write(&self.pool))
        .await
        .map_err(map_sqlx)?;
        Ok(())
        }).await
    }

    async fn remove_run(&self, run_id: i32) -> Result<(), StoreError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut tx = loop {
            if let Some(tx) = self.try_task_control_transaction().await? {
                break tx;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(store_err("controller is busy; run retained, retry removal"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        // Workers must see the cleared assignments before the deletion commits.
        self.clear_desired_assignments_for_run(run_id).await?;
        loop {
            let active: bool = sqlx::query_scalar(
                r#"
                WITH RECURSIVE tree AS (
                    SELECT id FROM runs WHERE id=$1
                    UNION ALL SELECT r.id FROM runs r JOIN tree t ON r.parent_run_id=t.id
                ) SELECT EXISTS(SELECT 1 FROM nodes WHERE active_run_id IN (SELECT id FROM tree)
                    AND lease_expires_at > clock_timestamp())
            "#,
            )
            .bind(run_id)
            // Poll on the lock-owning transaction so it cannot expire while idle.
            .fetch_one(traffic::read(&mut *tx))
            .await
            .map_err(map_sqlx)?;
            if !active {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(store_err(
                    "workers are still draining; run retained, retry removal",
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let rows = queries::remove_run(&mut tx, run_id)
            .await
            .map_err(map_sqlx)?;
        if rows == 0 {
            return Err(store_err(format!("run {run_id} not found")));
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl WorkQueueStore for PgStore {
    fn select_database_task(&self, task: i64) {
        if let Some(meter) = &self.traffic {
            meter.snapshot(task);
        }
    }

    fn database_traffic(&self, task: i64) -> Option<crate::database_traffic::Report> {
        self.traffic.as_ref().map(|m| m.snapshot(task))
    }

    async fn notify_work_available(&self, run_id: i32, hint: WorkHint) -> Result<(), StoreError> {
        self.measured(None, crate::database_traffic::INPUTS, async {
            // A long view list is split over several notifications in one
            // transaction; they arrive together.
            sqlx::query("SELECT pg_notify($1, payload) FROM unnest($2::text[]) AS payload")
                .bind(format!("gammaboard_batches_{run_id}"))
                .bind(hint.payloads())
                .execute(traffic::write(&self.pool))
                .await
                .map_err(map_sqlx)?;
            Ok(())
        })
        .await
    }

    async fn wait_for_work(&self, _run_id: i32) -> Result<WorkHint, StoreError> {
        if let Some(listener) = &self.batch_listener {
            // A reconnect also wakes the caller to recheck the durable queue.
            let mut listener = listener.lock().await;
            let result = listener
                .connection(&self.pool)
                .await
                .map_err(map_sqlx)?
                .try_recv()
                .await;
            let notification = listener.finish(result).map_err(map_sqlx)?;
            Ok(notification.map_or(WorkHint::ALL, |notification| {
                WorkHint::from_payload(notification.payload())
            }))
        } else {
            std::future::pending().await
        }
    }

    async fn wait_for_completed(&self, _run_id: i32) -> Result<(), StoreError> {
        if let Some(listener) = &self.result_listener {
            let mut listener = listener.lock().await;
            let result = listener
                .connection(&self.pool)
                .await
                .map_err(map_sqlx)?
                .try_recv()
                .await;
            listener.finish(result).map_err(map_sqlx)?;
            Ok(())
        } else {
            std::future::pending().await
        }
    }

    async fn insert_batches(
        &self,
        run_id: i32,
        task_id: i64,
        requires_training_values: bool,
        batch_ids: &[i64],
        batches: &[EvaluationBatch],
    ) -> Result<crate::core::InsertBatchesOutcome, StoreError> {
        self.measured(Some(task_id), crate::database_traffic::INPUTS, async {
            queries::insert_batches(
                &self.pool,
                self.sampler_fence.as_deref(),
                run_id,
                task_id,
                requires_training_values,
                batch_ids,
                batches,
            )
            .await
            .map_err(map_insert_error)
        })
        .await
    }

    async fn get_batch_queue_counts(
        &self,
        run_id: i32,
        task_id: Option<i64>,
        completed_after_batch_id: Option<i64>,
    ) -> Result<BatchQueueCounts, StoreError> {
        self.measured(task_id, crate::database_traffic::INPUTS, async {
            queries::get_batch_queue_counts(&self.pool, run_id, task_id, completed_after_batch_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn get_queue_blocker(
        &self,
        run_id: i32,
        task_id: i64,
        after_batch_id: Option<i64>,
    ) -> Result<Option<crate::core::QueueBlocker>, StoreError> {
        self.measured(Some(task_id), crate::database_traffic::INPUTS, async {
            let row: Option<(
                i64,
                String,
                Option<String>,
                Option<chrono::DateTime<chrono::Utc>>,
            )> = sqlx::query_as(
                "SELECT id, status,
                    CASE WHEN status='claimed' THEN claimed_by_node_name END,
                    CASE WHEN status='claimed' THEN claimed_at END
             FROM batches
             WHERE run_id=$1 AND task_id=$2 AND id>$3 AND status<>'completed'
             ORDER BY id LIMIT 1",
            )
            .bind(run_id)
            .bind(task_id)
            .bind(after_batch_id.unwrap_or(0))
            .fetch_optional(traffic::read(&self.pool))
            .await?;
            Ok(row.map(
                |(batch_id, status, node_name, claimed_at)| crate::core::QueueBlocker {
                    batch_id,
                    status,
                    node_name,
                    claimed_at,
                },
            ))
        })
        .await
    }

    async fn claim_batch(
        &self,
        run_id: i32,
        node_uuid: &str,
        claim_token: &str,
    ) -> Result<Option<BatchClaim>, StoreError> {
        self.measured(None, crate::database_traffic::INPUTS, async {
            let _trace = crate::utils::pipeline_trace::Span::new("claim", 0, 0, 0);
            let claimed = if let Some(listener) = &self.batch_listener {
                let mut listener = listener.lock().await;
                let connection = listener.connection(&self.pool).await.map_err(map_sqlx)?;
                // Coalesce old hints before a fresh database snapshot. A commit
                // during or after this claim stays available to wait_for_work.
                while connection.next_buffered().is_some() {}
                let result = queries::claim_batch(connection, run_id, node_uuid, claim_token).await;
                listener.finish(result)
            } else {
                queries::claim_batch(&self.pool, run_id, node_uuid, claim_token).await
            }
            .map_err(map_sqlx)?;

            if let Some((id, task, _, batch)) = &claimed {
                crate::utils::pipeline_trace::event(
                    "claimed",
                    *task,
                    *id,
                    batch.samples.nr_samples,
                );
            }
            Ok(claimed.map(
                |(batch_id, task_id, requires_training_values, latent_batch)| BatchClaim {
                    batch_id,
                    claim_token: claim_token.to_owned(),
                    task_id,
                    requires_training_values,
                    allow_prefetch: latent_batch.allow_prefetch,
                    stratification: latent_batch.stratification,
                    accumulator: latent_batch.accumulator,
                    latent_batch: latent_batch.samples,
                },
            ))
        })
        .await
    }

    async fn release_claimed_batches_for_worker(
        &self,
        run_id: i32,
        node_uuid: &str,
    ) -> Result<u64, StoreError> {
        self.measured(None, crate::database_traffic::INPUTS, async {
            queries::release_claimed_batches_for_worker(&self.pool, run_id, node_uuid)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn release_untracked_claims(
        &self,
        run_id: i32,
        node_uuid: &str,
        tracked_tokens: &[String],
        max_batch_reclaims: i32,
    ) -> Result<u64, StoreError> {
        let outcome = self
            .measured(None, crate::database_traffic::INPUTS, async {
                queries::release_untracked_claims(
                    &self.pool,
                    run_id,
                    node_uuid,
                    tracked_tokens,
                    max_batch_reclaims,
                )
                .await
                .map_err(map_sqlx)
            })
            .await?;
        self.fail_exhausted_reclaims(run_id, outcome).await
    }

    async fn submit_batch_results(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        result: &BatchResult,
        eval_time_ms: f64,
    ) -> Result<(), StoreError> {
        // Callers outside the evaluator runner have not validated their result.
        result
            .validate_values()
            .map_err(|e| StoreError::invalid_result(e.to_string()))?;
        self.submit_shared_batch_results(
            batch_id,
            node_uuid,
            claim_token,
            std::sync::Arc::new(result.clone()),
            eval_time_ms,
            SubmitAttempt::default(),
        )
        .await
    }

    async fn submit_shared_batch_results(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        result: std::sync::Arc<BatchResult>,
        eval_time_ms: f64,
        attempt: SubmitAttempt,
    ) -> Result<(), StoreError> {
        self.measured(attempt.task_id, crate::database_traffic::RESULTS, async {
            // The earlier attempt may have committed before its acknowledgement
            // was lost: check before encoding and sending the payload again.
            if attempt.retry
                && queries::submitted_before(&self.pool, batch_id, node_uuid, claim_token).await?
            {
                return Ok(());
            }
            let encoder = self.queue_encoder.clone();
            let encoded = tokio::task::spawn_blocking(move || {
                let _trace =
                    crate::utils::pipeline_trace::Span::new("result_encode", 0, batch_id, 0);
                // The evaluator validates each result once, right after evaluating
                // it. Encoding is deterministic, so a failure here belongs to the
                // result, not the database: it must not be retried as a hiccup.
                let values = result
                    .feedback_to_bytes()
                    .map_err(|e| StoreError::invalid_result(e.to_string()))?;
                let accumulator = encoder
                    .lock()
                    .unwrap()
                    .encode(&result.accumulator)
                    .map_err(|e| StoreError::invalid_result(e.to_string()))?;
                Ok::<_, StoreError>(queries::EncodedBatchResult {
                    values,
                    accumulator,
                })
            })
            .await
            .map_err(|e| store_err(format!("batch encoding worker: {e}")))??;
            queries::submit_batch_results(
                &self.pool,
                batch_id,
                node_uuid,
                claim_token,
                encoded,
                &self.registered_schemas,
                eval_time_ms,
                attempt.task_id,
            )
            .await
        })
        .await
    }

    async fn record_evaluator_performance_snapshot(
        &self,
        snapshot: &EvaluatorPerformanceSnapshot,
    ) -> Result<(), StoreError> {
        self.measured(
            telemetry_task(&snapshot.metrics.worker),
            crate::database_traffic::TELEMETRY,
            queries::insert_evaluator_performance_snapshot(&self.pool, snapshot),
        )
        .await
        .map_err(map_sqlx)
    }

    async fn record_sampler_performance_snapshot(
        &self,
        snapshot: &SamplerAggregatorPerformanceSnapshot,
    ) -> Result<(), StoreError> {
        self.measured(
            telemetry_task(&snapshot.metrics.worker),
            crate::database_traffic::TELEMETRY,
            queries::insert_sampler_aggregator_performance_snapshot(&self.pool, snapshot),
        )
        .await
        .map_err(map_sqlx)
    }

    async fn fail_batch(
        &self,
        batch_id: i64,
        node_uuid: &str,
        claim_token: &str,
        last_error: &str,
        max_batch_retries: i32,
    ) -> Result<crate::core::BatchFailOutcome, StoreError> {
        self.measured(None, crate::database_traffic::RESULTS, async {
            queries::fail_batch(
                &self.pool,
                batch_id,
                node_uuid,
                claim_token,
                last_error,
                max_batch_retries,
            )
            .await
        })
        .await
    }

    async fn fetch_completed_batches(
        &self,
        run_id: i32,
        task_id: i64,
        limit: usize,
        strict_ordering: bool,
        after_batch_id: Option<i64>,
    ) -> Result<Vec<CompletedBatch>, StoreError> {
        self.measured(Some(task_id), crate::database_traffic::RESULTS, async {
            let rows = queries::fetch_completed_batches(
                &self.pool,
                run_id,
                task_id,
                limit,
                strict_ordering,
                after_batch_id,
            )
            .await
            .map_err(map_sqlx)?;
            let schemas = self
                .load_accumulator_schemas(
                    task_id,
                    rows.iter()
                        .filter_map(|r| r.accumulator.schema_id().map(str::to_owned))
                        .collect(),
                )
                .await?;
            let rows = rows
                .into_iter()
                .map(|mut row| {
                    if let Some(id) = row.accumulator.schema_id() {
                        let schema = schemas[id].clone();
                        row.accumulator.attach_schema(schema);
                    }
                    row
                })
                .collect::<Vec<_>>();
            tokio::task::spawn_blocking(move || {
                rows.into_iter()
                    .map(|row| {
                        let feedback = BatchResult::decode_feedback(row.values.as_deref())
                            .map_err(|e| store_err(e.to_string()))?;
                        let result = BatchResult::new(feedback, row.accumulator.decode()?);
                        result
                            .validate_values()
                            .map_err(|e| store_err(e.to_string()))?;
                        Ok(CompletedBatch {
                            batch_id: row.batch_id,
                            task_id: row.task_id,
                            requires_training_values: row.requires_training_values,
                            batch_size: row.batch_size as usize,
                            result,
                            completed_at: row.completed_at,
                            total_eval_time_ms: row.total_eval_time_ms,
                            worker_uuid: row.worker_uuid,
                        })
                    })
                    .collect()
            })
            .await
            .map_err(|e| store_err(format!("batch decoding worker: {e}")))?
        })
        .await
    }

    async fn fetch_completed_window(
        &self,
        run_id: i32,
        task_id: i64,
        limit: usize,
        after_batch_id: Option<i64>,
        before_batch_id: i64,
        cached_ids: &[i64],
    ) -> Result<crate::core::CompletedWindow, StoreError> {
        self.measured(Some(task_id), crate::database_traffic::RESULTS, async {
            let mut window = queries::fetch_completed_window(
                &self.pool,
                run_id,
                task_id,
                limit,
                after_batch_id,
                before_batch_id,
                cached_ids,
            )
            .await?;
            let schemas = self
                .load_accumulator_schemas(
                    task_id,
                    window
                        .completed
                        .iter()
                        .filter_map(|r| r.accumulator.schema_id().map(str::to_owned))
                        .collect(),
                )
                .await?;
            for row in &mut window.completed {
                if let Some(id) = row.accumulator.schema_id() {
                    let schema = schemas[id].clone();
                    row.accumulator.attach_schema(schema);
                }
            }
            for row in &window.completed {
                crate::utils::pipeline_trace::event(
                    "fetched",
                    row.task_id,
                    row.batch_id,
                    row.batch_size,
                );
            }
            Ok(window)
        })
        .await
    }

    async fn cleanup_consumed_completed_batches(
        &self,
        run_id: i32,
        up_to_batch_id: i64,
        limit: usize,
    ) -> Result<u64, StoreError> {
        self.measured(None, crate::database_traffic::RESULTS, async {
            if self.sampler_fence.is_none() {
                return queries::cleanup_consumed_completed_batches(
                    &self.pool,
                    run_id,
                    up_to_batch_id,
                    limit,
                )
                .await
                .map_err(map_sqlx);
            }
            let mut tx = self.begin_sampler_write().await?;
            let deleted = queries::cleanup_consumed_completed_batches(
                &mut *tx,
                run_id,
                up_to_batch_id,
                limit,
            )
            .await
            .map_err(map_sqlx)?;
            tx.commit().await.map_err(map_sqlx)?;
            Ok(deleted)
        })
        .await
    }

    async fn reclaim_abandoned_batches(
        &self,
        run_id: i32,
        max_batch_reclaims: i32,
    ) -> Result<u64, StoreError> {
        let outcome = self
            .measured(None, crate::database_traffic::INPUTS, async {
                queries::reclaim_abandoned_batches(&self.pool, run_id, max_batch_reclaims)
                    .await
                    .map_err(map_sqlx)
            })
            .await?;
        self.fail_exhausted_reclaims(run_id, outcome).await
    }

    async fn release_stale_views(
        &self,
        run_id: i32,
        max_age: std::time::Duration,
    ) -> Result<u64, StoreError> {
        self.measured(None, crate::database_traffic::INPUTS, async {
            queries::release_stale_views(&self.pool, run_id, max_age)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn await_results(
        &self,
        run_id: i32,
        window: std::time::Duration,
    ) -> Result<(), StoreError> {
        self.measured(None, crate::database_traffic::RESULTS, async {
            queries::await_results(&self.pool, run_id, window)
                .await
                .map_err(map_sqlx)
        })
        .await
    }
}

impl PgStore {
    /// A batch that keeps losing its claim failed its task in the same
    /// transaction, as an evaluation failure after `max_batch_retries` does.
    async fn fail_exhausted_reclaims(
        &self,
        run_id: i32,
        outcome: queries::ReclaimOutcome,
    ) -> Result<u64, StoreError> {
        for exhausted in &outcome.exhausted {
            tracing::warn!(run_id, batch_id = exhausted.batch_id, task_id = exhausted.task_id,
                reason = %exhausted.reason, "batch and task failed after repeatedly lost claims");
        }
        if !outcome.exhausted.is_empty() {
            queries::clear_desired_assignments_for_run(&self.pool, run_id)
                .await
                .map_err(map_sqlx)?;
        }
        Ok(outcome.reclaimed)
    }
}

#[async_trait::async_trait]
impl AggregationStore for PgStore {
    async fn load_current_accumulator(&self, run_id: i32) -> Result<Option<JsonValue>, StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            queries::get_run_current_accumulator(&self.pool, run_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn persist_task_result_snapshot(
        &self,
        run_id: i32,
        task_id: i64,
        result: &JsonValue,
    ) -> Result<i64, StoreError> {
        self.measured(
            Some(task_id),
            crate::database_traffic::PUBLICATIONS,
            async {
                let mut tx = self.pool.begin().await?;
                let reference =
                    crate::stores::publications::write(&mut tx, run_id, task_id, result.clone())
                        .await?;
                let id =
                    queries::insert_task_output_snapshot(&mut *tx, run_id, task_id, &reference)
                        .await?;
                crate::stores::publications::collect(&mut tx, run_id).await?;
                tx.commit().await?;
                Ok(id)
            },
        )
        .await
    }

    async fn record_checkpoint_status(
        &self,
        run_id: i32,
        status: &JsonValue,
    ) -> Result<(), StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            let mut tx = self.begin_sampler_write().await?;
            sqlx::query("UPDATE runs SET checkpoint_status=checkpoint_status || $2 WHERE id=$1")
                .bind(run_id)
                .bind(traffic::publication(status))
                .execute(traffic::write(&mut *tx))
                .await
                .map_err(map_sqlx)?;
            tx.commit().await.map_err(map_sqlx)
        })
        .await
    }

    async fn load_sampler_checkpoint(
        &self,
        run_id: i32,
    ) -> Result<Option<SamplerAggregatorCheckpoint>, StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            queries::get_run_sampler_checkpoint(&self.pool, run_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn load_stage_snapshot(
        &self,
        snapshot_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            queries::get_stage_snapshot(&self.pool, snapshot_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn load_latest_stage_snapshot_before_sequence(
        &self,
        run_id: i32,
        sequence_nr: i32,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            queries::get_latest_stage_snapshot_before_sequence(&self.pool, run_id, sequence_nr)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn load_task_activation_snapshot(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<RunStageSnapshot>, StoreError> {
        self.measured(None, crate::database_traffic::PUBLICATIONS, async {
            queries::get_task_activation_stage_snapshot(&self.pool, run_id, task_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn load_run_sample_progress(
        &self,
        run_id: i32,
    ) -> Result<Option<RunSampleProgress>, StoreError> {
        self.measured(None, crate::database_traffic::DEFINITIONS, async {
            let row = queries::get_run_sample_progress(&self.pool, run_id)
                .await
                .map_err(map_sqlx)?;
            Ok(row.map(
                |(
                    nr_produced_samples,
                    nr_completed_samples,
                    sampler_runner_uptime_ms,
                    active_task_id,
                    active_task_generation,
                )| {
                    RunSampleProgress {
                        active_task_generation,
                        active_task_id,
                        nr_produced_samples,
                        nr_completed_samples,
                        sampler_runner_uptime_ms,
                    }
                },
            ))
        })
        .await
    }

    async fn save_aggregation(
        &self,
        run_id: i32,
        task_id: i64,
        current_accumulator: &JsonValue,
        persisted_observable: Option<&JsonValue>,
        delta_batches_completed: i32,
    ) -> Result<(), StoreError> {
        let uptime: f64 =
            sqlx::query_scalar("SELECT sampler_runner_uptime_ms FROM runs WHERE id=$1")
                .bind(run_id)
                .fetch_one(traffic::read(&self.pool))
                .await?;
        self.publish_aggregation(
            run_id,
            task_id,
            crate::core::AggregationPublication {
                current: current_accumulator.clone(),
                output: persisted_observable.cloned(),
                publish_current: false,
            },
            delta_batches_completed,
            uptime,
        )
        .await
    }

    async fn publish_aggregation(
        &self,
        run_id: i32,
        task_id: i64,
        publication: crate::core::AggregationPublication,
        delta_batches_completed: i32,
        sampler_uptime_ms: f64,
    ) -> Result<(), StoreError> {
        self.measured(
            Some(task_id),
            crate::database_traffic::PUBLICATIONS,
            async {
                if delta_batches_completed < 0 {
                    return Ok(());
                }
                let mut tx = self.begin_sampler_write().await?;
                let current = crate::stores::publications::write(
                    &mut tx,
                    run_id,
                    task_id,
                    publication.current,
                )
                .await?;
                let output = if let Some(output) = publication.output {
                    Some(
                        crate::stores::publications::write(&mut tx, run_id, task_id, output)
                            .await?,
                    )
                } else {
                    publication.publish_current.then(|| current.clone())
                };
                if let Some(output) = output {
                    let id =
                        queries::insert_task_output_snapshot(&mut *tx, run_id, task_id, &output)
                            .await?;
                    sqlx::query(
                "UPDATE persisted_observable_snapshots SET sampler_uptime_ms=$2 WHERE id=$1",
            )
            .bind(id)
            .bind(sampler_uptime_ms)
            .execute(traffic::write(&mut *tx))
            .await?;
                }
                queries::update_run_current_accumulator(
                    &mut *tx,
                    run_id,
                    &current,
                    delta_batches_completed,
                )
                .await?;
                crate::stores::publications::collect(&mut tx, run_id).await?;
                tx.commit().await?;
                Ok(())
            },
        )
        .await
    }

    async fn save_sampler_checkpoint(
        &self,
        run_id: i32,
        checkpoint: &SamplerAggregatorCheckpoint,
        stage: Option<&RunStageSnapshot>,
    ) -> Result<(), StoreError> {
        self.measured(
            Some(checkpoint.task_id),
            crate::database_traffic::PUBLICATIONS,
            async {
                match queries::upsert_run_sampler_checkpoint(
                    &self.pool,
                    self.sampler_fence.as_deref(),
                    run_id,
                    checkpoint,
                    stage,
                )
                .await
                {
                    Err(sqlx::Error::Protocol(message))
                        if message == "checkpoint belongs to an abandoned task generation" =>
                    {
                        Err(StoreError::retry_activation(message))
                    }
                    other => other.map_err(map_fenced),
                }
            },
        )
        .await
    }

    async fn save_run_sample_progress(
        &self,
        run_id: i32,
        nr_produced_samples: i64,
        nr_completed_samples: i64,
        sampler_runner_uptime_ms: f64,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        queries::update_run_sample_progress(
            &mut *tx,
            run_id,
            nr_produced_samples,
            nr_completed_samples,
            sampler_runner_uptime_ms,
        )
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)
    }

    async fn save_run_stage_snapshot(&self, snapshot: &RunStageSnapshot) -> Result<(), StoreError> {
        self.measured(
            snapshot.task_id,
            crate::database_traffic::PUBLICATIONS,
            async {
                let mut tx = self.pool.begin().await?;
                queries::insert_run_stage_snapshot(&mut tx, snapshot).await?;
                crate::stores::publications::collect(&mut tx, snapshot.run_id).await?;
                tx.commit().await?;
                Ok(())
            },
        )
        .await
    }
}

#[async_trait::async_trait]
impl RunTaskStore for PgStore {
    async fn campaign_result_view(
        &self,
        run: i32,
        task: i64,
    ) -> Result<Option<crate::core::CampaignResultView>, StoreError> {
        Ok(Some(
            super::campaign_resources::results::view(&self.pool, run, task).await?,
        ))
    }

    async fn maintain_campaign_controls(&self) -> Result<(), StoreError> {
        self.reconcile_campaign_controls().await
    }
    async fn discard_failed_task_queues(&self) -> Result<u64, StoreError> {
        queries::discard_failed_task_queues(&self.pool)
            .await
            .map_err(map_sqlx)
    }
    async fn run_drain_requested(&self, run: i32) -> Result<bool, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_drain_requests WHERE run_id=$1)")
                .bind(run)
                .fetch_one(traffic::read(&self.pool))
                .await?,
        )
    }
    async fn run_drain_revision(&self, run: i32) -> Result<Option<i64>, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT id FROM run_drain_requests WHERE run_id=$1")
                .bind(run)
                .fetch_optional(traffic::read(&self.pool))
                .await?,
        )
    }
    async fn acknowledge_run_drain(&self, run: i32, revision: i64) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        sqlx::query("UPDATE run_drain_requests SET acknowledged=true WHERE run_id=$1 AND id=$2")
            .bind(run)
            .bind(revision)
            .execute(traffic::write(&mut *tx))
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn campaign_drain_targets(&self, task: i64) -> Result<Vec<i32>, StoreError> {
        Ok(sqlx::query_scalar("SELECT r.id FROM runs r JOIN run_drain_requests d ON d.run_id=r.id WHERE r.parent_task_id=$1 AND NOT d.acknowledged ORDER BY r.id").bind(task).fetch_all(traffic::read(&self.pool)).await?)
    }
    async fn campaign_is_draining(&self, task: i64) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_drain_requests d JOIN runs r ON r.id=d.run_id WHERE r.parent_task_id=$1) OR EXISTS(SELECT 1 FROM campaign_child_edits WHERE campaign_task_id=$1 AND state='pending')").bind(task).fetch_one(traffic::read(&self.pool)).await?)
    }
    async fn apply_campaign_queue_tuning(&self, task_id: i64) -> Result<(), StoreError> {
        self.apply_campaign_tuning_rules(task_id).await
    }
    async fn allocate_campaign_samples(
        &self,
        task_id: i64,
        requests: &[(i32, i64)],
    ) -> Result<std::collections::BTreeMap<i32, i64>, StoreError> {
        queries::allocate_campaign_samples(&self.pool, task_id, requests)
            .await
            .map_err(map_sqlx)
    }

    async fn campaign_sample_allowance(
        &self,
        run_id: i32,
        task_id: i64,
    ) -> Result<Option<i64>, StoreError> {
        queries::campaign_sample_allowance(&self.pool, run_id, task_id)
            .await
            .map_err(map_sqlx)
    }

    async fn append_run_tasks(
        &self,
        run_id: i32,
        tasks: &[RunTaskInput],
    ) -> Result<Vec<RunTask>, StoreError> {
        queries::append_run_tasks(&self.pool, run_id, tasks)
            .await
            .map_err(map_sqlx)
    }

    async fn list_run_tasks(&self, run_id: i32) -> Result<Vec<RunTask>, StoreError> {
        self.measured(None, crate::database_traffic::DEFINITIONS, async {
            queries::list_run_tasks(&self.pool, run_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn load_run_task(&self, task_id: i64) -> Result<Option<RunTask>, StoreError> {
        self.measured(None, crate::database_traffic::DEFINITIONS, async {
            queries::load_run_task(&self.pool, task_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn remove_pending_run_task(&self, run_id: i32, task_id: i64) -> Result<bool, StoreError> {
        queries::remove_pending_run_task(&self.pool, run_id, task_id)
            .await
            .map_err(map_sqlx)
    }

    async fn apply_task_queue_change(
        &self,
        run_id: i32,
        expected: &[RunTask],
        change: crate::core::traits::TaskQueueChange,
    ) -> Result<Vec<RunTask>, StoreError> {
        queries::apply_task_queue_change(&self.pool, run_id, expected, change).await
    }

    async fn update_run_task_queue_tuning(
        &self,
        run_id: i32,
        task_id: i64,
        queue_tuning: Option<SamplerQueueTuning>,
    ) -> Result<RunTask, StoreError> {
        queries::update_run_task_queue_tuning(&self.pool, run_id, task_id, queue_tuning)
            .await
            .map_err(map_sqlx)
    }

    async fn load_active_run_task(&self, run_id: i32) -> Result<Option<RunTask>, StoreError> {
        self.measured(None, crate::database_traffic::DEFINITIONS, async {
            queries::load_active_run_task(&self.pool, run_id)
                .await
                .map_err(map_sqlx)
        })
        .await
    }

    async fn activate_next_run_task(&self, run_id: i32) -> Result<Option<RunTask>, StoreError> {
        queries::activate_next_run_task(&self.pool, run_id)
            .await
            .map_err(map_sqlx)
    }

    async fn update_run_task_progress(
        &self,
        task_id: i64,
        nr_produced_samples: i64,
        nr_completed_samples: i64,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        queries::update_run_task_progress(
            &mut tx,
            task_id,
            nr_produced_samples,
            nr_completed_samples,
        )
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)
    }

    async fn set_run_task_spawn_origin(
        &self,
        task_id: i64,
        spawned_from_snapshot_id: Option<i64>,
    ) -> Result<(), StoreError> {
        queries::set_run_task_spawn_origin(&self.pool, task_id, spawned_from_snapshot_id)
            .await
            .map_err(map_sqlx)
    }

    async fn complete_run_task(&self, task_id: i64) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        queries::complete_run_task(&mut tx, task_id)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)
    }

    async fn persist_task_measurement_output(
        &self,
        task_id: i64,
        output: &crate::core::TaskMeasurementOutput,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        queries::persist_task_measurement_output(&mut tx, task_id, output)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)
    }

    async fn persist_task_controller_output(
        &self,
        task_id: i64,
        output: &crate::core::ControllerTaskOutput,
    ) -> Result<(), StoreError> {
        queries::persist_task_controller_output(&self.pool, task_id, output)
            .await
            .map_err(map_sqlx)
    }

    async fn fail_run_task(&self, task_id: i64, reason: &str) -> Result<(), StoreError> {
        let mut tx = self.begin_sampler_write().await?;
        let failed = queries::fail_run_task_in_transaction(&mut tx, task_id, reason)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        if failed {
            queries::discard_failed_task_batches(&self.pool, task_id)
                .await
                .map_err(map_sqlx)?;
        }
        Ok(())
    }
}

/// A report's own publication is charged to the task it describes.
fn telemetry_task(context: &crate::core::WorkerReportContext) -> Option<i64> {
    context.task_id.as_deref().and_then(|id| id.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runners::{EvaluatorRunnerParams, SamplerAggregatorRunnerParams};
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn decode_run_spec_supports_current_schema() {
        let integration_params = json!({
            "evaluator": {
                "kind": "unit",
                "continuous_dims": 1,
                "discrete_dims": 0
            },
            "evaluator_runner_params": {
                "performance_snapshot_interval_ms": 5000,
                "min_tick_time_ms": 50,
                "db_pool_size": 2
            },
            "sampler_aggregator_runner_params": {
                "performance_snapshot_interval_ms": 5000,
                "min_tick_time_ms": 10,
                "frontend_sync_interval_ms": 1000,
                "db_pool_size": 4,
                "queue": {

                    "target_batch_eval_ms": 200.0,

                    "max_batch_size": 64,

                    "max_batches_per_tick": 1,
                    "max_insert_bundle_size": 4,
                    "max_concurrent_insert_tasks": 1,
                    "completed_batch_fetch_limit": 512
                }
            }
        });
        let spec = decode_run_spec(
            7,
            integration_params.clone(),
            json!({
                "rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}
            }),
        )
        .expect("decode");
        assert_eq!(spec.run_id, 7);
        assert_eq!(spec.domain, Domain::continuous(1));
        let evaluator = spec
            .integration_params
            .evaluator
            .as_ref()
            .expect("evaluator");
        assert_eq!(evaluator.kind_str(), "unit");
        assert!(matches!(
            evaluator,
            crate::core::EvaluatorConfig::Unit { params }
                if params.continuous_dims == 1
                && params.discrete_dims == 0
        ));
        assert_eq!(
            spec.integration_params.evaluator_runner_params,
            EvaluatorRunnerParams::deserialize(json!({
                "performance_snapshot_interval_ms": 5000,
                "min_tick_time_ms": 50,
                "db_pool_size": 2
            }))
            .unwrap()
        );
        assert_eq!(
            spec.integration_params.sampler_aggregator_runner_params,
            SamplerAggregatorRunnerParams::deserialize(json!({
                "performance_snapshot_interval_ms": 5000,
                "min_tick_time_ms": 10,
                "frontend_sync_interval_ms": 1000,
                "db_pool_size": 4,
                "queue": {

                    "target_batch_eval_ms": 200.0,

                    "max_batch_size": 64,

                    "max_batches_per_tick": 1,
                    "max_insert_bundle_size": 4,
                    "max_concurrent_insert_tasks": 1,
                    "completed_batch_fetch_limit": 512
                }
            }))
            .unwrap()
        );
    }

    #[test]
    fn decode_run_spec_requires_non_implementation_fields() {
        let err = decode_run_spec(
            8,
            json!({
                "evaluator": { "kind": "unit" }
            }),
            json!({
                "rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}
            }),
        )
        .expect_err("missing params should fail");
        assert!(err.to_string().contains("evaluator_runner_params"));
    }

    #[test]
    fn decode_run_spec_allows_missing_root_evaluator() {
        let spec = decode_run_spec(
            9,
            json!({
                "evaluator_runner_params": {
                    "performance_snapshot_interval_ms": 5000,
                    "min_tick_time_ms": 50,
                    "db_pool_size": 2
                },
                "sampler_aggregator_runner_params": {
                    "performance_snapshot_interval_ms": 5000,
                    "min_tick_time_ms": 10,
                    "frontend_sync_interval_ms": 1000,
                    "db_pool_size": 4,
                    "queue": {

                        "target_batch_eval_ms": 200.0,

                        "max_batch_size": 64,

                        "max_batches_per_tick": 1,
                        "max_insert_bundle_size": 4,
                        "max_concurrent_insert_tasks": 1,
                        "completed_batch_fetch_limit": 512
                    }
                }
            }),
            json!({
                "rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}
            }),
        )
        .expect("missing root evaluator should be valid");
        assert!(spec.integration_params.evaluator.is_none());
    }

    #[test]
    fn decode_run_spec_requires_implementation_fields() {
        let err = decode_run_spec(
            9,
            json!({
                "evaluator": {
                    "kind": "unit",
                    "continuous_dims": 1,
                    "discrete_dims": 0
                },
                "sampler_aggregator_runner_params": {
                    "performance_snapshot_interval_ms": 5000,
                    "min_tick_time_ms": 10,
                    "frontend_sync_interval_ms": 1000,
                    "db_pool_size": 4,
                    "queue": {

                        "target_batch_eval_ms": 200.0,

                        "max_batch_size": 64,

                        "max_batches_per_tick": 1,
                        "max_insert_bundle_size": 4,
                        "max_concurrent_insert_tasks": 1,
                        "completed_batch_fetch_limit": 512
                    }
                }
            }),
            json!({
                "continuous_dims": 1,
                "discrete_dims": 0
            }),
        )
        .expect_err("missing evaluator_runner_params should fail");
        assert!(err.to_string().contains("evaluator_runner_params"));
    }

    #[test]
    fn decode_run_spec_rejects_non_object_payload() {
        let err = decode_run_spec(
            10,
            json!("invalid-shape"),
            json!({
                "continuous_dims": 1,
                "discrete_dims": 0
            }),
        )
        .expect_err("non-object payload should fail");
        assert!(err.to_string().contains("expected object"));
    }

    #[test]
    fn parse_run_create_payload_accepts_kind_model() {
        let sanitized = parse_run_create_payload(&json!({
            "evaluator": { "kind": "unit" },
            "sampler": { "kind": "naive_monte_carlo" },
            "parametrization": { "kind": "identity", "a": 1 }
        }))
        .expect("parse");

        assert_eq!(
            sanitized,
            json!({
                "evaluator": { "kind": "unit" },
                "sampler": { "kind": "naive_monte_carlo" },
                "parametrization": { "kind": "identity", "a": 1 }
            })
        );
    }
}
