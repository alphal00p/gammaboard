use crate::core::traits::{NODE_INTENT_RETENTION, NODE_LEASE};
use crate::core::{NodeCapabilities, NodeLeaseRenewal, WorkerRole};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, postgres::PgQueryResult};

const CLEAR_DESIRED_ASSIGNMENT_SET: &str = r#"
    pool_run_id = NULL,
    pool_role = NULL,
    desired_run_id = NULL,
    desired_role = NULL,
    updated_at = now()
"#;

const CLEAR_CURRENT_ASSIGNMENT_SET: &str = r#"
    active_run_id = NULL,
    active_role = NULL,
    updated_at = now()
"#;

pub(crate) struct AssignmentTargetRaw {
    pub node_name: String,
    pub role: String,
    pub run_id: i32,
}

#[derive(sqlx::FromRow)]
pub(crate) struct NodeRaw {
    pub name: String,
    pub uuid: String,
    pub capabilities: JsonValue,
    pub pool_role: Option<String>,
    pub pool_run_id: Option<i32>,
    pub desired_role: Option<String>,
    pub desired_run_id: Option<i32>,
    pub current_role: Option<String>,
    pub current_run_id: Option<i32>,
    pub last_seen: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) type NodeLaunchRequestRaw = (
    i64,
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Utc>,
    String,
    String,
    i32,
    i32,
    Option<String>,
    JsonValue,
    JsonValue,
    Option<String>,
);

fn stale_node_uuid_error(node_uuid: &str) -> sqlx::Error {
    sqlx::Error::Protocol(format!("node uuid '{node_uuid}' is no longer live"))
}

fn require_live_uuid(result: PgQueryResult, node_uuid: &str) -> Result<(), sqlx::Error> {
    if result.rows_affected() == 0 {
        Err(stale_node_uuid_error(node_uuid))
    } else {
        Ok(())
    }
}

/// Controller-owned pools schedule their own assignments across children.
pub(crate) const CONTROLLER_POOL: &str = "EXISTS (SELECT 1 FROM runs owned WHERE owned.id=n.pool_run_id AND (owned.parent_run_id IS NOT NULL OR owned.integration_params->>'run_kind' IN ('integration_campaign','parameter_scan','hyperparameter_tuning')))";

/// Explicit restoration, controller pools and queued launches do not time out.
fn explicit_retention() -> String {
    format!(
        "(n.resume_requested OR {CONTROLLER_POOL} OR worker_launch_pending(n.name,n.launch_request_id,n.last_seen))"
    )
}

/// Plain pool and desired intent of node row `n` survives a lapsed lease for
/// this long so the same worker process (same name and UUID) can resume after
/// a database stall. This interval covers the worker's renewal recovery window.
/// A new UUID never inherits plain intent, and active authority always expires.
fn recovery_window() -> String {
    format!(
        "(n.lease_expires_at > clock_timestamp() - interval '{} seconds')",
        NODE_INTENT_RETENTION.as_secs()
    )
}

/// A pause or resume also covers a standalone worker within the same-UUID
/// recovery window. This only enables intent, never brings a lease back.
pub(crate) fn can_resume() -> String {
    format!(
        "(n.shutdown_requested_at IS NULL AND (n.lease_expires_at > clock_timestamp() \
         OR ({} AND NOT {CONTROLLER_POOL})))",
        recovery_window()
    )
}

/// Whether expired node row `n` keeps its pool and desired intent. The expiry
/// sweep and a late renewal by the same UUID apply this one test, so whether an
/// unrelated sweep ran during the lapse cannot change the recovered state.
fn lapsed_intent_retained() -> String {
    format!("({} OR {})", explicit_retention(), recovery_window())
}

/// Revokes the active authority of every expired node and clears the pool and
/// desired intent that [`lapsed_intent_retained`] no longer protects.
///
/// The sweep is idempotent and opportunistic, so callers run it as its own
/// short statement rather than inside their transactions. It selects only rows
/// it changes (retained intent without an active role is left untouched), locks
/// them in primary-key order and skips rows another transaction holds:
/// concurrent sweeps never wait on each other in conflicting orders, and a
/// renewing heartbeat is never queued behind a sweep. A skipped row is left to
/// a later sweep, or to its own late renewal, which fences its active role.
async fn clear_expired_assignments<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        r#"
        WITH expired AS (
            SELECT n.name, {retained} AS retained
            FROM nodes n
            WHERE n.lease_expires_at <= now()
              AND (
                n.active_run_id IS NOT NULL
                OR ((n.pool_run_id IS NOT NULL OR n.desired_run_id IS NOT NULL) AND NOT {retained})
              )
            ORDER BY n.name
            FOR NO KEY UPDATE OF n SKIP LOCKED
        )
        UPDATE nodes
        SET
            pool_run_id = CASE WHEN expired.retained THEN nodes.pool_run_id END,
            pool_role = CASE WHEN expired.retained THEN nodes.pool_role END,
            desired_run_id = CASE WHEN expired.retained THEN nodes.desired_run_id END,
            desired_role = CASE WHEN expired.retained THEN nodes.desired_role END,
            active_run_id = NULL,
            active_role = NULL,
            updated_at = now()
        FROM expired
        WHERE nodes.name = expired.name
        "#,
        retained = lapsed_intent_retained()
    ))
    .execute(executor)
    .await?;
    Ok(())
}

fn desired_assignment_raw((node_name, role, run_id): (String, String, i32)) -> AssignmentTargetRaw {
    AssignmentTargetRaw {
        node_name,
        role,
        run_id,
    }
}

pub(crate) async fn update_desired_assignments(
    pool: &PgPool,
    updates: &[crate::core::NodeAssignmentUpdate],
) -> Result<bool, sqlx::Error> {
    if updates.is_empty() {
        return Ok(true);
    }
    // Dead owners still occupy the unique sampler slot until their assignments
    // are cleared, including when a replacement registers under a new name.
    clear_expired_assignments(pool).await?;
    let mut tx = pool.begin().await?;
    let admits_sampler = updates.iter().any(|update| {
        update
            .desired
            .as_ref()
            .is_some_and(|desired| desired.role == WorkerRole::SamplerAggregator)
    });
    if admits_sampler {
        super::super::connection_budget::lock(&mut tx).await?;
    }
    // Consistent lock ordering avoids deadlocks between concurrent controllers.
    let mut ordered = updates.iter().collect::<Vec<_>>();
    ordered.sort_by(|a, b| a.node_uuid.cmp(&b.node_uuid));
    for update in &ordered {
        let matched = sqlx::query_scalar::<_, String>(
            "SELECT uuid FROM nodes WHERE uuid = $1 AND lease_expires_at > now()
             AND desired_run_id IS NOT DISTINCT FROM $2
             AND desired_role IS NOT DISTINCT FROM $3 FOR UPDATE",
        )
        .bind(&update.node_uuid)
        .bind(update.expected.as_ref().map(|a| a.run_id))
        .bind(update.expected.as_ref().map(|a| a.role.as_str()))
        .fetch_optional(&mut *tx)
        .await?;
        if matched.is_none() {
            tx.rollback().await?;
            return Ok(false);
        }
    }
    for update in ordered {
        sqlx::query("UPDATE nodes SET desired_run_id = $2, desired_role = $3, updated_at = now() WHERE uuid = $1")
            .bind(&update.node_uuid)
            .bind(update.desired.as_ref().map(|a| a.run_id))
            .bind(update.desired.as_ref().map(|a| a.role.as_str()))
            .execute(&mut *tx)
            .await?;
    }
    if admits_sampler {
        super::super::connection_budget::check_worker_connection_budget(&mut tx, 0).await?;
    }
    tx.commit().await?;
    Ok(true)
}

pub(crate) enum PoolAssignmentOutcome {
    Assigned,
    NodeNotLive,
    SamplerOccupied,
}

pub(crate) async fn assign_worker_pool(
    pool: &PgPool,
    node_name: &str,
    role: WorkerRole,
    run_id: i32,
) -> Result<PoolAssignmentOutcome, sqlx::Error> {
    clear_expired_assignments(pool).await?;
    let mut tx = pool.begin().await?;
    if role == WorkerRole::SamplerAggregator {
        super::super::connection_budget::lock(&mut tx).await?;
    }
    // Serialize admission to standalone sampler slots; controller pools have
    // unlimited membership and schedule one sampler per executable child.
    let (root, kind): (i32, Option<String>) = sqlx::query_as(
        "SELECT id, integration_params->>'run_kind' FROM runs WHERE id=worker_pool_root($1) FOR NO KEY UPDATE"
    ).bind(run_id).fetch_one(&mut *tx).await?;
    if role == WorkerRole::SamplerAggregator
        && kind.as_deref().unwrap_or("integration") == "integration"
    {
        // Explicit replacement supersedes expired suspended reservations. Keep
        // launches already queued, and serialize with resume using the same locks.
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE name=$1 AND lease_expires_at>now())",
        )
        .bind(node_name)
        .fetch_one(&mut *tx)
        .await?;
        if !live {
            return Ok(PoolAssignmentOutcome::NodeNotLive);
        }
        sqlx::query(r#"UPDATE nodes SET pool_run_id=NULL,pool_role=NULL,desired_run_id=NULL,desired_role=NULL,resume_requested=false,updated_at=now()
            WHERE pool_run_id=$1 AND pool_role='sampler_aggregator' AND name<>$2 AND lease_expires_at<=now()
            AND NOT worker_launch_pending(nodes.name,nodes.launch_request_id,nodes.last_seen)"#)
            .bind(root).bind(node_name).execute(&mut *tx).await?;
        let occupied: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE pool_run_id=$1 AND pool_role='sampler_aggregator' AND name<>$2)"
        ).bind(root).bind(node_name).fetch_one(&mut *tx).await?;
        if occupied {
            return Ok(PoolAssignmentOutcome::SamplerOccupied);
        }
    }
    let result = sqlx::query(
        r#"
        UPDATE nodes SET
            desired_run_id = CASE WHEN pool_run_id=$2 AND pool_role=$3
                THEN COALESCE(desired_run_id, $2) ELSE $2 END,
            desired_role = $3,
            pool_run_id = $2,
            pool_role = $3,
            updated_at = now()
        WHERE name=$1 AND lease_expires_at > now()
        "#,
    )
    .bind(node_name)
    .bind(root)
    .bind(role.as_str())
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(PoolAssignmentOutcome::NodeNotLive);
    }
    if role == WorkerRole::SamplerAggregator {
        super::super::connection_budget::check_worker_connection_budget(&mut tx, 0).await?;
    }
    tx.commit().await?;
    Ok(if result.rows_affected() > 0 {
        PoolAssignmentOutcome::Assigned
    } else {
        PoolAssignmentOutcome::NodeNotLive
    })
}

/// Renew this registration only. A missing UUID or an explicitly queued
/// replacement ends its authority, including when the successor is offline.
pub(crate) async fn renew_node_lease(
    pool: &PgPool,
    node_name: &str,
    node_uuid: &str,
    capabilities: &JsonValue,
) -> Result<Option<NodeLeaseRenewal>, sqlx::Error> {
    // Renewal of a live lease changes no identity/assignment keys. Avoid the
    // registration upsert's stronger row lock and foreign-key checks, and the
    // assignment/CPU accounting triggers, on every heartbeat.
    let renewed = sqlx::query_scalar::<_, i32>(
        "UPDATE nodes SET lease_expires_at=clock_timestamp()+make_interval(secs => $4),
         last_seen=clock_timestamp(), updated_at=clock_timestamp()
         WHERE name=$1 AND uuid=$2 AND capabilities=$3 AND lease_expires_at>clock_timestamp() RETURNING 1",
    )
    .bind(node_name)
    .bind(node_uuid)
    .bind(capabilities)
    .bind(NODE_LEASE.as_secs_f64())
    .fetch_optional(pool)
    .await?;
    if renewed.is_some() {
        return Ok(Some(NodeLeaseRenewal::Continuous));
    }
    // Changed capabilities while the lease is still live.
    let updated_caps = sqlx::query_scalar::<_, i32>(
        "UPDATE nodes SET capabilities=$3, lease_expires_at=clock_timestamp()+make_interval(secs => $4),
         last_seen=clock_timestamp(), updated_at=clock_timestamp()
         WHERE name=$1 AND uuid=$2 AND lease_expires_at>clock_timestamp() RETURNING 1",
    )
    .bind(node_name)
    .bind(node_uuid)
    .bind(capabilities)
    .bind(NODE_LEASE.as_secs_f64())
    .fetch_optional(pool)
    .await?;
    if updated_caps.is_some() {
        return Ok(Some(NodeLeaseRenewal::Continuous));
    }
    // The same process renewing a lapsed lease, e.g. after a database stall.
    // Its intent follows the expiry sweep's retention test, but its active role
    // is fenced: others may have reclaimed its work meanwhile, so it must claim
    // the role again through `set_current_assignment` from durable state.
    //
    // The relaunch transaction changes launch_request_id and inserts the
    // request together. Lock the node first, then read worker_launch_pending
    // in a new statement snapshot. A single UPDATE could wait for that row
    // and see its new ID but still not see the request it points to.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM nodes WHERE name=$1 AND uuid=$2 FOR NO KEY UPDATE")
        .bind(node_name)
        .bind(node_uuid)
        .execute(&mut *tx)
        .await?;
    let recovered = sqlx::query_scalar::<_, i32>(&format!(
        r#"
        UPDATE nodes AS n
        SET
            capabilities = $3,
            lease_expires_at = clock_timestamp() + make_interval(secs => $4),
            last_seen = clock_timestamp(),
            updated_at = clock_timestamp(),
            pool_run_id = CASE WHEN {retained} THEN n.pool_run_id END,
            pool_role = CASE WHEN {retained} THEN n.pool_role END,
            desired_run_id = CASE WHEN {retained} THEN n.desired_run_id END,
            desired_role = CASE WHEN {retained} THEN n.desired_role END,
            active_run_id = NULL,
            active_role = NULL
        WHERE n.name = $1 AND n.uuid = $2 AND n.lease_expires_at <= clock_timestamp()
          AND NOT worker_launch_pending(n.name,n.launch_request_id,n.last_seen)
        RETURNING 1
        "#,
        retained = lapsed_intent_retained()
    ))
    .bind(node_name)
    .bind(node_uuid)
    .bind(capabilities)
    .bind(NODE_LEASE.as_secs_f64())
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(recovered.map(|_| NodeLeaseRenewal::Recovered))
}

pub(crate) async fn announce_node(
    pool: &PgPool,
    node_name: &str,
    node_uuid: &str,
    capabilities: &NodeCapabilities,
) -> Result<bool, sqlx::Error> {
    let capabilities_json =
        serde_json::to_value(capabilities).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    if renew_node_lease(pool, node_name, node_uuid, &capabilities_json)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    // Registration of a new name, or a new UUID taking over a lapsed name. A
    // live row is necessarily this UUID's (the fast path lost a race), so it
    // keeps everything. A lapsed row keeps only explicit intent, plus plain
    // intent within the recovery window when the UUID is unchanged; its active
    // role is never revived.
    let row = sqlx::query_scalar::<_, i32>(&format!(
        r#"
        INSERT INTO nodes AS n (
            name,
            uuid,
            capabilities,
            deployment_id,
            build_id,
            lease_expires_at,
            last_seen,
            updated_at
        ) VALUES (
            $1,
            $2,
            $3,
            $4,
            $5,
            clock_timestamp() + make_interval(secs => $6),
            now(),
            now()
        )
        ON CONFLICT (name) DO UPDATE
        SET
            uuid = EXCLUDED.uuid,
            deployment_id = EXCLUDED.deployment_id,
            build_id = EXCLUDED.build_id,
            capabilities = EXCLUDED.capabilities,
            lease_expires_at = EXCLUDED.lease_expires_at,
            last_seen = EXCLUDED.last_seen,
            updated_at = EXCLUDED.updated_at,
            pool_run_id = CASE WHEN {retained} THEN n.pool_run_id END,
            pool_role = CASE WHEN {retained} THEN n.pool_role END,
            desired_run_id = CASE WHEN {retained} THEN n.desired_run_id END,
            desired_role = CASE WHEN {retained} THEN n.desired_role END,
            active_run_id = CASE WHEN n.lease_expires_at > now() THEN n.active_run_id END,
            active_role = CASE WHEN n.lease_expires_at > now() THEN n.active_role END,
            shutdown_requested_at = CASE
                WHEN n.uuid = EXCLUDED.uuid THEN n.shutdown_requested_at
                ELSE NULL
            END,
            resume_requested = CASE
                WHEN n.uuid = EXCLUDED.uuid THEN n.resume_requested
                ELSE false
            END
        WHERE (n.uuid = EXCLUDED.uuid AND NOT worker_launch_pending(n.name,n.launch_request_id,n.last_seen))
           OR (n.uuid <> EXCLUDED.uuid AND n.lease_expires_at <= now())
        RETURNING 1
        "#,
        retained = format_args!(
            "(n.lease_expires_at > now() OR {} \
             OR (n.uuid = EXCLUDED.uuid AND {}))", explicit_retention(), recovery_window()
        )
    ))
    .bind(node_name)
    .bind(node_uuid)
    .bind(&capabilities_json)
    .bind(std::env::var("GAMMABOARD_DEPLOYMENT_ID").ok())
    .bind(crate::provenance::build_identity())
    .bind(NODE_LEASE.as_secs_f64())
    .fetch_optional(pool)
    .await?;

    if row.is_some() {
        // Record launch success even when no dashboard is polling the request list.
        reconcile_fulfilled_node_launch_requests(pool).await?;
    }
    Ok(row.is_some())
}

pub(crate) async fn clear_desired_assignment(
    pool: &PgPool,
    node_name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        r#"
        UPDATE nodes
        SET
            {set_clause}
        WHERE name = $1
        "#,
        set_clause = CLEAR_DESIRED_ASSIGNMENT_SET
    ))
    .bind(node_name)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn clear_desired_assignments_for_run(
    pool: &PgPool,
    run_id: i32,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE nodes
        SET
            {set_clause}
        WHERE (desired_run_id IN (
            WITH RECURSIVE tree AS (
                SELECT id FROM runs WHERE id = $1
                UNION ALL SELECT r.id FROM runs r JOIN tree t ON r.parent_run_id = t.id
            ) SELECT id FROM tree
        ) OR pool_run_id = $1)
        "#,
        set_clause = CLEAR_DESIRED_ASSIGNMENT_SET
    ))
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub(crate) async fn clear_desired_assignments_for_run_except_node(
    pool: &PgPool,
    run_id: i32,
    keep_node_name: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE nodes
        SET
            {set_clause}
        WHERE desired_run_id = $1
          AND name <> $2
        "#,
        set_clause = CLEAR_DESIRED_ASSIGNMENT_SET
    ))
    .bind(run_id)
    .bind(keep_node_name)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub(crate) async fn clear_all_desired_assignments(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let live_changed: i64 = sqlx::query_scalar(&format!(
        r#"
        WITH cleared AS (
            UPDATE nodes SET {set_clause}
            WHERE pool_run_id IS NOT NULL OR desired_run_id IS NOT NULL
            RETURNING lease_expires_at > now() AS live
        )
        SELECT count(*) FROM cleared WHERE live
        "#,
        set_clause = CLEAR_DESIRED_ASSIGNMENT_SET
    ))
    .fetch_one(pool)
    .await?;
    // Clear stored assignments too, but report actual changes to live nodes,
    // rather than every historical row (including already-unassigned nodes).
    Ok(live_changed as u64)
}

pub(crate) async fn get_desired_assignment(
    pool: &PgPool,
    node_name: &str,
) -> Result<Option<AssignmentTargetRaw>, sqlx::Error> {
    let row = sqlx::query_as::<_, (String, String, i32)>(
        r#"
        SELECT name, desired_role AS role, desired_run_id AS run_id
        FROM nodes
        WHERE name = $1
          AND desired_run_id IS NOT NULL
        LIMIT 1
        "#,
    )
    .bind(node_name)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(desired_assignment_raw))
}

pub(crate) async fn list_desired_assignments(
    pool: &PgPool,
    node_name: Option<&str>,
) -> Result<Vec<AssignmentTargetRaw>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, i32)>(
        r#"
        SELECT name, desired_role AS role, desired_run_id AS run_id
        FROM nodes
        WHERE desired_run_id IS NOT NULL
          AND ($1::text IS NULL OR name = $1)
        ORDER BY name ASC
        "#,
    )
    .bind(node_name)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(desired_assignment_raw).collect())
}

pub(crate) async fn list_nodes(
    pool: &PgPool,
    node_name: Option<&str>,
) -> Result<Vec<NodeRaw>, sqlx::Error> {
    let rows = sqlx::query_as::<_, NodeRaw>(
        r#"
        SELECT
            n.name,
            n.uuid,
            n.capabilities,
            n.pool_role, n.pool_run_id,
            n.desired_role,
            n.desired_run_id,
            n.active_role AS current_role,
            n.active_run_id AS current_run_id,
            n.last_seen
        FROM nodes n
        WHERE n.lease_expires_at > now()
          AND ($1::text IS NULL OR n.name = $1)
        ORDER BY n.name ASC
        "#,
    )
    .bind(node_name)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

pub(crate) async fn create_node_launch_request(
    pool: &PgPool,
    backend: &str,
    requested_count: i32,
    name_prefix: Option<&str>,
    args: &JsonValue,
) -> Result<NodeLaunchRequestRaw, sqlx::Error> {
    sqlx::query_as::<_, NodeLaunchRequestRaw>(
        r#"
        INSERT INTO node_launch_requests (
            state,
            backend,
            requested_count,
            name_prefix,
            args
        ) VALUES (
            'pending',
            $1,
            $2,
            $3,
            $4
        )
        RETURNING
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
            error
        "#,
    )
    .bind(backend)
    .bind(requested_count)
    .bind(name_prefix)
    .bind(args)
    .fetch_one(pool)
    .await
}

pub(crate) async fn list_node_launch_requests(
    pool: &PgPool,
) -> Result<Vec<NodeLaunchRequestRaw>, sqlx::Error> {
    sqlx::query_as::<_, NodeLaunchRequestRaw>(
        r#"
        SELECT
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
            error
        FROM node_launch_requests
        WHERE state NOT IN ('fulfilled', 'canceled') OR id IN (
            SELECT id FROM node_launch_requests
            WHERE state IN ('fulfilled', 'canceled')
            ORDER BY created_at DESC, id DESC LIMIT 100
        )
        ORDER BY created_at DESC, id DESC
        "#,
    )
    .fetch_all(pool)
    .await
}

pub(crate) async fn reconcile_fulfilled_node_launch_requests(
    pool: &PgPool,
) -> Result<PgQueryResult, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL synchronous_commit=on")
        .execute(&mut *tx)
        .await?;
    // Match the launcher's parent-before-worker lock order. This also makes
    // registration, progress counts and terminal request state one publication.
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM node_launch_requests WHERE state='starting' ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("UPDATE external_worker_launches w SET state='connected',error=NULL,updated_at=now()
        WHERE w.request_id=ANY($1) AND w.state IN ('pending','submitting','submitted') AND EXISTS (
            SELECT 1 FROM nodes n JOIN node_launch_requests r ON r.id=w.request_id
            WHERE n.name=w.node_name AND n.launch_request_id=w.request_id AND n.last_seen>=r.created_at)")
        .bind(&ids).execute(&mut *tx).await?;
    sqlx::query("UPDATE node_launch_requests r SET
        started_count=(SELECT count(*) FROM external_worker_launches WHERE request_id=r.id AND (job_id IS NOT NULL OR state='connected')),
        result=jsonb_build_object('workers',(SELECT jsonb_agg(to_jsonb(w) ORDER BY node_name) FROM external_worker_launches w WHERE request_id=r.id))
      WHERE r.id=ANY($1) AND EXISTS(SELECT 1 FROM external_worker_launches WHERE request_id=r.id)")
        .bind(&ids).execute(&mut *tx).await?;
    sqlx::query("UPDATE node_launch_requests r SET
        state=CASE WHEN EXISTS(SELECT 1 FROM external_worker_launches WHERE request_id=r.id AND state IN ('failed','canceled')) THEN 'failed' ELSE 'fulfilled' END,
        error=(SELECT string_agg(error,'; ') FROM external_worker_launches WHERE request_id=r.id AND error IS NOT NULL),updated_at=now()
      WHERE r.id=ANY($1) AND r.backend='external'
        AND (SELECT count(*) FROM external_worker_launches WHERE request_id=r.id)=r.requested_count
        AND NOT EXISTS(SELECT 1 FROM external_worker_launches WHERE request_id=r.id AND state IN ('pending','submitting','submitted'))")
        .bind(&ids).execute(&mut *tx).await?;
    // Fulfillment records that every requested worker connected at least once.
    // Requiring all leases to remain live simultaneously leaves a completed
    // launch stuck in 'starting' after an early worker exits. last_seen is
    // durable across expiration; its timestamp and launch_request_id keep a
    // previous incarnation from fulfilling a resumed worker's new request.
    let result = sqlx::query(
        r#"
        UPDATE node_launch_requests request
        SET
            state = 'fulfilled',
            updated_at = now()
        WHERE request.id=ANY($1) AND request.state = 'starting' AND request.backend='local'
          AND request.started_count >= request.requested_count
          AND (
              SELECT COUNT(*)
              FROM nodes node
              WHERE node.launch_request_id = request.id
                AND node.last_seen >= request.created_at
          ) >= request.requested_count
        "#,
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn update_node_launch_request_state(
    pool: &PgPool,
    id: i64,
    state: &str,
    started_count: i32,
    result: &JsonValue,
    error: Option<&str>,
) -> Result<NodeLaunchRequestRaw, sqlx::Error> {
    sqlx::query_as::<_, NodeLaunchRequestRaw>(
        r#"
        UPDATE node_launch_requests
        SET
            state = $2,
            started_count = $3,
            result = $4,
            error = $5,
            updated_at = now()
        WHERE id = $1
        RETURNING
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
            error
        "#,
    )
    .bind(id)
    .bind(state)
    .bind(started_count)
    .bind(result)
    .bind(error)
    .fetch_one(pool)
    .await
}

pub(crate) async fn count_active_evaluator_nodes(
    pool: &PgPool,
    run_id: i32,
) -> Result<i64, sqlx::Error> {
    let count = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)
        FROM nodes
        WHERE lease_expires_at > now()
          AND active_run_id = $1
          AND active_role = 'evaluator'
        "#,
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub(crate) async fn set_current_assignment(
    pool: &PgPool,
    node_uuid: &str,
    role: WorkerRole,
    run_id: i32,
) -> Result<(), sqlx::Error> {
    let result = activate_assignment(pool, node_uuid, role, run_id, false).await?;
    require_live_uuid(result, node_uuid)
}

pub(crate) async fn activate_assignment(
    pool: &PgPool,
    node_uuid: &str,
    role: WorkerRole,
    run_id: i32,
    require_desired: bool,
) -> Result<PgQueryResult, sqlx::Error> {
    clear_expired_assignments(pool).await?;
    sqlx::query(
        r#"
        UPDATE nodes
        SET
            active_run_id = $2,
            active_role = $3,
            updated_at = now()
        WHERE uuid = $1
          AND lease_expires_at > clock_timestamp()
          AND (NOT $4 OR (desired_run_id = $2 AND desired_role = $3 AND shutdown_requested_at IS NULL))
        "#,
    )
    .bind(node_uuid)
    .bind(run_id)
    .bind(role.as_str())
    .bind(require_desired)
    .execute(pool)
    .await
}

pub(crate) async fn clear_current_assignment(
    pool: &PgPool,
    node_uuid: &str,
) -> Result<(), sqlx::Error> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE nodes
        SET
            {set_clause}
        WHERE uuid = $1
          AND lease_expires_at > now()
        "#,
        set_clause = CLEAR_CURRENT_ASSIGNMENT_SET
    ))
    .bind(node_uuid)
    .execute(pool)
    .await?;
    require_live_uuid(result, node_uuid)
}

pub(crate) async fn request_node_shutdown(
    pool: &PgPool,
    node_name: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"
        INSERT INTO nodes (
            name,
            uuid,
            lease_expires_at,
            desired_run_id,
            desired_role,
            shutdown_requested_at,
            updated_at
        )
        VALUES
            ($1, '', to_timestamp(0), NULL, NULL, now(), now())
        ON CONFLICT (name) DO UPDATE
        SET
            resume_requested = false,
            pool_run_id = NULL,
            pool_role = NULL,
            desired_run_id = NULL,
            desired_role = NULL,
            shutdown_requested_at = now(),
            updated_at = now()
        "#,
    )
    .bind(node_name)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

pub(crate) async fn request_all_nodes_shutdown(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"
        UPDATE nodes
        SET
            resume_requested = false,
            pool_run_id = NULL,
            pool_role = NULL,
            desired_run_id = NULL,
            desired_role = NULL,
            shutdown_requested_at = now(),
            updated_at = now()
        WHERE lease_expires_at > now() OR resume_requested
        "#,
    )
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

pub(crate) async fn request_idle_nodes_shutdown(pool: &PgPool) -> Result<u64, sqlx::Error> {
    // Check and request in one UPDATE. PostgreSQL rechecks the predicate after
    // a concurrent assignment releases the row; a stale UI list cannot stop it.
    let result = sqlx::query(
        r#"
        UPDATE nodes SET shutdown_requested_at = now(), updated_at = now()
        WHERE lease_expires_at > now()
          AND active_run_id IS NULL AND active_role IS NULL
          AND desired_run_id IS NULL AND desired_role IS NULL
          AND pool_run_id IS NULL AND pool_role IS NULL
          AND NOT resume_requested AND shutdown_requested_at IS NULL
        "#,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// A shutdown request belongs to the registration (uuid) that was asked; the
/// desired assignment belongs to the name.
pub(crate) async fn node_control_state(
    pool: &PgPool,
    node_name: &str,
    node_uuid: &str,
) -> Result<Option<(bool, Option<String>, Option<i32>)>, sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT uuid = $2 AND shutdown_requested_at IS NOT NULL, desired_role, desired_run_id
        FROM nodes
        WHERE name = $1
        "#,
    )
    .bind(node_name)
    .bind(node_uuid)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn expire_node_lease(pool: &PgPool, node_uuid: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE nodes
        SET
            lease_expires_at = now(),
            pool_run_id = CASE WHEN resume_requested THEN pool_run_id ELSE NULL END,
            pool_role = CASE WHEN resume_requested THEN pool_role ELSE NULL END,
            desired_run_id = CASE WHEN resume_requested THEN desired_run_id ELSE NULL END,
            desired_role = CASE WHEN resume_requested THEN desired_role ELSE NULL END,
            active_run_id = NULL,
            active_role = NULL,
            shutdown_requested_at = NULL,
            updated_at = now()
        WHERE uuid = $1
        "#,
    )
    .bind(node_uuid)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn remove_run(
    connection: &mut sqlx::PgConnection,
    run_id: i32,
) -> Result<u64, sqlx::Error> {
    // The dashboard submits and polls this background operation. Large cascades
    // may exceed the ordinary query deadline; keep lock waits bounded and restore
    // the normal statement timeout automatically when this transaction ends.
    sqlx::query("SET LOCAL statement_timeout = 0")
        .execute(&mut *connection)
        .await?;
    let run_ids: Vec<i32> = sqlx::query_scalar(
        r#"
        WITH RECURSIVE deleted_runs AS (
            SELECT id
            FROM runs
            WHERE id = $1
            UNION ALL
            SELECT child.id
            FROM runs child
            JOIN deleted_runs parent ON child.parent_run_id = parent.id
        )
        SELECT id FROM deleted_runs
        "#,
    )
    .bind(run_id)
    .fetch_all(&mut *connection)
    .await?;
    if run_ids.is_empty() {
        return Ok(0);
    }
    sqlx::query(
        r#"
        UPDATE nodes
        SET
            pool_run_id = CASE WHEN pool_run_id = ANY($1) THEN NULL ELSE pool_run_id END,
            pool_role = CASE WHEN pool_run_id = ANY($1) THEN NULL ELSE pool_role END,
            desired_run_id = CASE
                WHEN desired_run_id = ANY($1) THEN NULL
                ELSE desired_run_id
            END,
            desired_role = CASE
                WHEN desired_run_id = ANY($1) THEN NULL
                ELSE desired_role
            END,
            active_run_id = CASE
                WHEN active_run_id = ANY($1) THEN NULL
                ELSE active_run_id
            END,
            active_role = CASE
                WHEN active_run_id = ANY($1) THEN NULL
                ELSE active_role
            END,
            updated_at = clock_timestamp()
        WHERE pool_run_id = ANY($1)
           OR desired_run_id = ANY($1)
           OR active_run_id = ANY($1)
        "#,
    )
    .bind(&run_ids)
    .execute(&mut *connection)
    .await?;
    // Remove large payloads in bulk instead of issuing a foreign-key cascade
    // DELETE for every retained batch. The enclosing transaction also owns the
    // controller lock, so failures roll back the whole run tree and its data.
    for table in ["batch_results", "batch_inputs"] {
        sqlx::query(&format!(
            "DELETE FROM {table} payload USING batches b WHERE payload.batch_id=b.id AND b.run_id=ANY($1)"
        ))
        .bind(&run_ids)
        .execute(&mut *connection)
        .await?;
    }
    let result = sqlx::query("DELETE FROM runs WHERE id=ANY($1)")
        .bind(&run_ids)
        .execute(&mut *connection)
        .await?;
    Ok(result.rows_affected())
}

/// The accounting trigger charges the interval since the node's last
/// accounting to its run's active tasks, as an assignment change does.
pub(crate) async fn account_node_cpu_time(
    pool: &PgPool,
    node_name: &str,
    node_uuid: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE nodes SET cpu_time_accounted_at=cpu_time_accounted_at
         WHERE name=$1 AND uuid=$2 AND active_run_id IS NOT NULL",
    )
    .bind(node_name)
    .bind(node_uuid)
    .execute(pool)
    .await?;
    Ok(())
}
