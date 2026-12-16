//! Ownership fence of a sampler_aggregator role's durable writes.

use crate::database_traffic as traffic;
use crate::stores::performance;
use sqlx::PgConnection;

/// Error message of a failed sampler fence; stores report it as `RetryActivation`.
pub(crate) const SAMPLER_FENCE_ERROR: &str =
    "sampler fence: this role no longer owns the run's sampler state";

/// Writer identity on which a sampler role store fences its durable writes.
///
/// A write commits only while, in its own transaction, the node `node_name`
/// with `node_uuid` holds a live lease and is the run's current
/// sampler_aggregator, the task still has `generation`, and no other task of
/// the run is active. Checkpoint recovery advances the generation, and the
/// next task's activation retires the previous one, so an older role instance
/// of the same node UUID is fenced as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplerFence {
    pub node_name: String,
    pub node_uuid: String,
    pub run_id: i32,
    pub task_id: i64,
    /// `run_tasks.performance_generation` this role restored or started from.
    pub generation: i64,
}

impl SamplerFence {
    /// Verify ownership as the first statements of the caller's transaction.
    ///
    /// Takes the task's shared advisory lock, which checkpoint recovery holds
    /// exclusively while it advances the generation, and only then reads the
    /// task and node rows in a new statement snapshot. The write therefore
    /// commits before a concurrent recovery reads the queue, or observes its
    /// generation and fails. No row is locked: lease renewals, expiry sweeps,
    /// reassignments and task activation never wait on sampler writes.
    pub(crate) async fn check(&self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        performance::lock(conn, self.task_id, false).await?;
        let owned: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (
                SELECT 1 FROM run_tasks
                WHERE id = $4 AND run_id = $3 AND performance_generation = $5
            ) AND NOT EXISTS (
                SELECT 1 FROM run_tasks
                WHERE run_id = $3 AND state = 'active' AND id <> $4
            ) AND EXISTS (
                SELECT 1 FROM nodes
                WHERE name = $1 AND uuid = $2
                  AND active_run_id = $3 AND active_role = 'sampler_aggregator'
                  AND lease_expires_at > clock_timestamp()
            )
            "#,
        )
        .bind(&self.node_name)
        .bind(&self.node_uuid)
        .bind(self.run_id)
        .bind(self.task_id)
        .bind(self.generation)
        .fetch_one(traffic::read(&mut *conn))
        .await?;
        if owned {
            Ok(())
        } else {
            Err(sqlx::Error::Protocol(SAMPLER_FENCE_ERROR.into()))
        }
    }
}
