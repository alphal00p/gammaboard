//! Atomic admission of a complete worker group and retry-safe creation identities.
use super::*;
use crate::core::{RunReadStore, RunSpecStore};
use crate::stores::queries::{CONTROLLER_POOL, can_resume};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

const RECORD_START: &str = "INSERT INTO gammaboard_run_starts(run_id) VALUES($1) ON CONFLICT(run_id) DO UPDATE SET started_at=now()";
/// Node row `n` as a [`RegisteredNode`].
const NODE: &str = r#"jsonb_build_object(
    'name',n.name,'uuid',n.uuid,'capabilities',n.capabilities,'last_seen',n.last_seen,
    'pool_assignment',CASE WHEN n.pool_run_id IS NULL THEN NULL ELSE jsonb_build_object('run_id',n.pool_run_id,'role',n.pool_role) END,
    'desired_assignment',CASE WHEN n.desired_run_id IS NULL THEN NULL ELSE jsonb_build_object('run_id',n.desired_run_id,'role',n.desired_role) END,
    'current_assignment',CASE WHEN n.active_run_id IS NULL THEN NULL ELSE jsonb_build_object('run_id',n.active_run_id,'role',n.active_role) END)"#;

/// How admission treats a row of the run's pool. Admission decides from, and
/// locks, only that pool and idle workers. A lease is checked when its row is
/// read, not at transaction start, since admission may have waited for locks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    /// Live capacity, re-enabled when paused.
    Live,
    /// Expired, but its queued launch keeps its slot until the worker registers.
    Launching,
    /// Expired standalone worker, possibly saved for restoration. A new sampler
    /// supersedes the old one. Evaluator reservations survive up to the cap.
    Lapsed,
    /// Stopping, or expired with controller intent: neither
    /// capacity nor replaced.
    Held,
}

/// A row of the run's pool as admission reads it.
#[derive(Deserialize)]
struct PoolRow {
    node: RegisteredNode,
    presence: Presence,
    resumable: bool,
}

impl PoolRow {
    /// Selects node rows `n` with their [`Presence`].
    fn select() -> String {
        format!(
            "SELECT jsonb_build_object('node',{NODE},'resumable',{},'presence',CASE
                WHEN n.lease_expires_at>clock_timestamp()
                    THEN CASE WHEN n.shutdown_requested_at IS NULL THEN 'live' ELSE 'held' END
                WHEN worker_launch_pending(n.name,n.launch_request_id,n.last_seen) THEN 'launching'
                WHEN {CONTROLLER_POOL} THEN 'held'
                ELSE 'lapsed' END) FROM nodes n",
            can_resume()
        )
    }

    /// Reads the pool of `run` from a snapshot, without locking it.
    async fn read(connection: &mut PgConnection, run: i32) -> anyhow::Result<Vec<Self>> {
        let rows = sqlx::query_scalar(&format!(
            "{} WHERE n.pool_run_id=$1 ORDER BY n.uuid",
            Self::select()
        ))
        .bind(run)
        .fetch_all(connection)
        .await?;
        Self::decode(rows)
    }

    /// Locks every row of the pool of `run`, live or not, in uuid order, then
    /// reads exactly those rows at their latest state. Until admission commits,
    /// none of them can renew, be swept or leave the pool.
    async fn lock(connection: &mut PgConnection, run: i32) -> anyhow::Result<Vec<Self>> {
        let locked: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM nodes WHERE pool_run_id=$1 ORDER BY uuid FOR NO KEY UPDATE",
        )
        .bind(run)
        .fetch_all(&mut *connection)
        .await?;
        let rows = sqlx::query_scalar(&format!(
            "{} WHERE n.name=ANY($1) ORDER BY n.uuid",
            Self::select()
        ))
        .bind(&locked)
        .fetch_all(connection)
        .await?;
        Self::decode(rows)
    }

    fn decode(rows: Vec<Value>) -> anyhow::Result<Vec<Self>> {
        Ok(rows
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()?)
    }

    /// Release only conflicting reservations. The pool is in UUID order, so
    /// a partially filled cap keeps the same workers on a repeated start.
    fn replaced(pool: &[Self], sampler_claimed: bool, spare_evaluators: usize) -> Vec<&str> {
        let mut keep = spare_evaluators;
        pool.iter()
            .filter(|row| row.presence == Presence::Lapsed)
            .filter_map(|row| {
                match row.node.pool_assignment?.role {
                    WorkerRole::SamplerAggregator if !sampler_claimed => return None,
                    WorkerRole::Evaluator if keep > 0 => {
                        keep -= 1;
                        return None;
                    }
                    _ => {}
                }
                Some(row.node.name.as_str())
            })
            .collect()
    }
}

impl PgStore {
    pub fn with_creation_request(&self, key: String, payload: Value) -> Self {
        let mut scoped = self.clone();
        scoped.creation_request = Some((key, payload));
        scoped
    }
    pub async fn creation_receipt(
        &self,
        key: &str,
        payload: &Value,
    ) -> anyhow::Result<Option<Value>> {
        let row: Option<(Value, Option<i32>)> =
            sqlx::query_as("SELECT payload,run_id FROM run_creation_requests WHERE request_id=$1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        let Some((expected, id)) = row else {
            return Ok(None);
        };
        anyhow::ensure!(
            &expected == payload,
            "request_id was already used for different creation input"
        );
        let id = id.ok_or_else(|| {
            anyhow::anyhow!(
                "the run for this request_id was deleted; use a new request_id for a new run"
            )
        })?;
        let run = self
            .get_run_progress(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("created run no longer exists"))?;
        Ok(Some(
            json!({"run_id":id,"run_name":run.run_name,"tasks_created":self.list_run_tasks(id).await?.len()}),
        ))
    }

    pub async fn try_start_run(&self, id: i32, cap: Option<usize>) -> anyhow::Result<Value> {
        anyhow::ensure!(cap != Some(0), "max-evaluators must be positive");
        let run = crate::api::nodes::worker_pool_run(self, id).await?;
        anyhow::ensure!(!run.archived, "archived result runs are read-only");
        let id = run.run_id;
        let spec = self
            .load_run_spec(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("run spec missing"))?;
        let tasks = self.list_run_tasks(id).await?;
        let mut tx = self.pool.begin().await?;
        // Lock order: admission lock, run row, the run's whole pool, then idle workers.
        super::super::connection_budget::lock(&mut tx).await?;
        // NO KEY UPDATE serializes admissions of this run but still admits the
        // foreign-key checks of its workers, which may hold their own node rows.
        let archived: bool =
            sqlx::query_scalar("SELECT archived FROM runs WHERE id=$1 FOR NO KEY UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        anyhow::ensure!(!archived, "archived result runs are read-only");
        if !tasks.is_empty()
            && tasks
                .iter()
                .all(|t| t.state == crate::RunTaskState::Completed)
        {
            return Ok(json!({"run_id":id,"start":{"state":"started","already_completed":true}}));
        }
        let (max_samplers, min_evaluators) = tasks
            .iter()
            .find(|t| t.state != crate::RunTaskState::Completed)
            .and_then(|t| match &t.task {
                crate::RunTaskSpec::IntegrationCampaign {
                    allocation,
                    children,
                    ..
                } => Some((
                    allocation.max_active_runs.min(children.len()),
                    allocation.min_evaluators_per_run.max(1),
                )),
                _ => None,
            })
            .unwrap_or((1, 1));
        let complete = |(samplers, evaluators): (usize, usize)| {
            samplers > 0 && evaluators >= samplers * min_evaluators
        };
        // Recognize a started pool from a snapshot: locking it would wait for its own
        // queue traffic. The second pass locks the whole pool and decides again, so
        // no lapsed owner can renew between its replacement and its release.
        let (mut pool, mut existing) = (Vec::new(), (0, 0));
        for lock in [false, true] {
            pool = if lock {
                PoolRow::lock(&mut tx, id).await?
            } else {
                PoolRow::read(&mut tx, id).await?
            };
            // Queued launches keep their slots; expired workers are not capacity.
            existing = pool
                .iter()
                .filter(|row| matches!(row.presence, Presence::Live | Presence::Launching))
                .filter_map(|row| row.node.pool_assignment)
                .fold((0, 0), |(s, e), a| match a.role {
                    WorkerRole::SamplerAggregator => (s + 1, e),
                    WorkerRole::Evaluator => (s, e + 1),
                });
            anyhow::ensure!(
                cap.is_none_or(|limit| existing.1 <= limit),
                "run already has more evaluators than the requested cap"
            );
            // Every live member needs a placement: a sampler that missed a resume
            // would otherwise leave a reportedly started run stalled.
            if complete(existing)
                && cap.is_none_or(|limit| {
                    PoolRow::replaced(&pool, false, limit - existing.1).is_empty()
                })
                && pool
                    .iter()
                    .filter(|row| row.resumable)
                    .all(|row| row.node.desired_assignment.is_some())
            {
                sqlx::query(RECORD_START).bind(id).execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(
                    json!({"run_id":id,"start":{"state":"started","already_started":true,"assignments":[]}}),
                );
            }
        }
        // A complete pool claims no idle worker and only re-enables its members.
        // Otherwise idle workers are locked too, but never workers busy elsewhere.
        let free = if complete(existing) {
            Vec::new()
        } else {
            let rows: Vec<Value> = sqlx::query_scalar(&format!(
                "SELECT {NODE} FROM nodes n WHERE n.lease_expires_at>clock_timestamp() \
                 AND n.shutdown_requested_at IS NULL AND n.pool_run_id IS NULL \
                 AND n.desired_run_id IS NULL AND n.active_run_id IS NULL \
                 ORDER BY n.uuid FOR NO KEY UPDATE"
            ))
            .fetch_all(&mut *tx)
            .await?;
            rows.into_iter()
                .map(serde_json::from_value::<RegisteredNode>)
                .collect::<Result<Vec<_>, _>>()?
        };
        let (samplers, evaluators) = crate::api::nodes::plan_auto_roles(
            &free,
            &spec.integration_params.sampler_requirements,
            &spec.integration_params.evaluator_requirements,
            existing,
            (max_samplers, min_evaluators),
            cap.unwrap_or(usize::MAX),
        );
        if existing.0 + samplers.len() == 0
            || existing.1 + evaluators.len() < (existing.0 + samplers.len()).max(1) * min_evaluators
        {
            let (live, draining): (i64, i64) = sqlx::query_as(
                "SELECT count(*),count(*) FILTER (WHERE pool_run_id IS NULL AND active_run_id IS NOT NULL)
                 FROM nodes WHERE lease_expires_at>clock_timestamp() AND shutdown_requested_at IS NULL",
            )
            .fetch_one(&mut *tx)
            .await?;
            return Ok(
                json!({"run_id":id,"start":{"state":"blocked","error":{"code":"workers_unavailable","retryable":true,
                "message":"Waiting for a complete compatible worker group to become idle; no workers were claimed."},
                "availability":{"live":live,"idle":free.len(),"draining":draining,
                "compatible_idle_samplers":free.iter().filter(|n|crate::api::nodes::capabilities_satisfy(&n.capabilities,&spec.integration_params.sampler_requirements)).count(),
                "compatible_idle_evaluators":free.iter().filter(|n|crate::api::nodes::capabilities_satisfy(&n.capabilities,&spec.integration_params.evaluator_requirements)).count(),"assigned_samplers":existing.0,"assigned_evaluators":existing.1,
                "sampler_requirements":spec.integration_params.sampler_requirements,"evaluator_requirements":spec.integration_params.evaluator_requirements}}}),
            );
        }
        let mut assignments = Vec::new();
        for (selected, role) in [
            (&samplers, WorkerRole::SamplerAggregator),
            (&evaluators, WorkerRole::Evaluator),
        ] {
            for node in selected {
                sqlx::query("UPDATE nodes SET pool_run_id=$2,pool_role=$3,desired_run_id=$2,desired_role=$3,updated_at=now() WHERE uuid=$1")
                    .bind(&node.uuid).bind(id).bind(role.as_str()).execute(&mut *tx).await?;
                assignments.push(json!({"worker":node.name,"role":role}));
            }
        }
        // The pool is still locked. A late heartbeat can only reclaim a slot
        // that the new assignment leaves free, including after restoration.
        let spare = cap.unwrap_or(usize::MAX) - existing.1 - evaluators.len();
        let replaced = PoolRow::replaced(&pool, !samplers.is_empty(), spare);
        sqlx::query(
            "UPDATE nodes SET pool_run_id=NULL,pool_role=NULL,desired_run_id=NULL,desired_role=NULL,
             active_run_id=NULL,active_role=NULL,resume_requested=false,updated_at=now() WHERE name=ANY($1)",
        )
        .bind(&replaced)
        .execute(&mut *tx)
        .await?;
        // Cover brief lapses too, excluding the reservations just released.
        let disabled = pool
            .iter()
            .filter(|row| row.resumable && row.node.desired_assignment.is_none())
            .map(|row| row.node.name.as_str())
            .collect::<Vec<_>>();
        sqlx::query("UPDATE nodes SET desired_run_id=pool_run_id,desired_role=pool_role,updated_at=now() WHERE name=ANY($1) AND pool_run_id IS NOT NULL")
            .bind(&disabled).execute(&mut *tx).await?;
        super::super::connection_budget::check_worker_connection_budget(&mut tx, 0).await?;
        sqlx::query(RECORD_START).bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(json!({"run_id":id,"start":{"state":"started","assignments":assignments}}))
    }
}
