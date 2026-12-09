use super::PgStore;
use crate::core::{SamplerAggregatorCheckpoint, StoreError};
use crate::database_traffic as traffic;

impl PgStore {
    /// Roll back live progress and speculative work to the same boundary as the sampler.
    /// Retained results within that boundary can be ingested again, exactly once.
    pub async fn restore_sampler_checkpoint(
        &self,
        run_id: i32,
        checkpoint: &SamplerAggregatorCheckpoint,
    ) -> Result<(), StoreError> {
        self.measured(Some(checkpoint.task_id),traffic::PUBLICATIONS,async {
        let produced = checkpoint.produced_samples();
        let last_produced = checkpoint.queue.last_produced_batch_id;
        if produced > 0 && last_produced.is_none() {
            return Err(StoreError::store(
                "checkpoint has no production boundary; cannot safely recover queued work",
            ));
        }
        let payload =
            serde_json::to_value(checkpoint).map_err(|e| StoreError::store(e.to_string()))?;
        let mut tx = self.pool().begin().await?;
        super::performance::lock(&mut tx, checkpoint.task_id, true).await?;
        super::publications::lock(&mut tx, run_id).await?;
        let saved: traffic::JsonPayload<serde_json::Value,{traffic::PUBLICATIONS}> = sqlx::query_scalar(
            "SELECT jsonb_set(sampler_checkpoint,'{observable_state}',read_publication(sampler_checkpoint->'observable_state')) FROM run_sampler_checkpoints WHERE run_id=$1 FOR UPDATE",
        )
        .bind(run_id)
        .fetch_one(traffic::read(&mut *tx))
        .await?;
        // JSONB expands exponential floats into decimal numbers; serde_json may
        // then read them as integers. Compare both sides through the same typed
        // representation. Keep the
        // row lock and exact comparison so genuine runtime changes still retry.
        let saved: SamplerAggregatorCheckpoint =
            serde_json::from_value(saved.0).map_err(|error| {
                StoreError::store(format!(
                    "failed to decode saved recovery checkpoint: {error}"
                ))
            })?;
        let saved =
            serde_json::to_value(saved).map_err(|error| StoreError::store(error.to_string()))?;
        if saved != payload {
            return Err(StoreError::retry_activation(
                "recovery checkpoint changed during runtime initialization",
            ));
        }
        let performance: Option<traffic::JsonPayload<serde_json::Value,{traffic::PUBLICATIONS}>> = sqlx::query_scalar(
            "SELECT performance_snapshot FROM run_sampler_checkpoints WHERE run_id=$1",
        )
        .bind(run_id)
        .fetch_one(traffic::read(&mut *tx))
        .await?;
        super::performance::restore(&mut tx, checkpoint.task_id, performance.map(|v|v.0)).await?;
        let retained: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(batch_size),0)::bigint FROM batches WHERE run_id=$1 AND task_id=$2 AND id>$3 AND id<=$4"
        ).bind(run_id).bind(checkpoint.task_id)
            .bind(checkpoint.queue.last_completed_batch_id.unwrap_or(0))
            .bind(last_produced.unwrap_or(0)).fetch_one(traffic::read(&mut *tx)).await?;
        let expected = produced - checkpoint.completed_samples;
        if retained != expected {
            return Err(StoreError::store(format!(
                "checkpoint needs {expected} samples of queued work but {retained} remain; refusing inconsistent recovery"
            )));
        }
        // Result submission checks ownership on the batch row in its transaction. Deleting
        // later batches also rejects results arriving from evaluators still computing them.
        sqlx::query("DELETE FROM batches WHERE run_id=$1 AND task_id=$2 AND id>$3")
            .bind(run_id)
            .bind(checkpoint.task_id)
            .bind(last_produced.unwrap_or(0))
            .execute(traffic::write(&mut *tx))
            .await?;
        let task = sqlx::query("UPDATE run_tasks SET nr_produced_samples=$2,nr_completed_samples=$3 WHERE id=$1 AND run_id=$4 AND state='active'")
            .bind(checkpoint.task_id).bind(produced).bind(checkpoint.completed_samples).bind(run_id)
            .execute(traffic::write(&mut *tx)).await?;
        if task.rows_affected() != 1 {
            return Err(StoreError::store("checkpoint task is no longer active"));
        }
        sqlx::query(
            "DELETE FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2 AND id>$3",
        )
        .bind(run_id)
        .bind(checkpoint.task_id)
        .bind(checkpoint.output_snapshot_id.unwrap_or(0))
        .execute(traffic::write(&mut *tx))
        .await?;
        let shared: bool = sqlx::query_scalar(
            "SELECT plot_snapshot_shared FROM run_sampler_checkpoints WHERE run_id=$1",
        )
        .bind(run_id)
        .fetch_one(traffic::read(&mut *tx))
        .await?;
        if !shared {
            sqlx::query("DELETE FROM task_plot_history WHERE task_id=$1")
                .bind(checkpoint.task_id)
                .execute(traffic::write(&mut *tx))
                .await?;
            sqlx::query("INSERT INTO task_plot_history SELECT * FROM task_plot_checkpoints WHERE task_id=$1")
                .bind(checkpoint.task_id).execute(traffic::write(&mut *tx)).await?;
            sqlx::query("DELETE FROM task_plot_checkpoints WHERE task_id=$1")
                .bind(checkpoint.task_id)
                .execute(traffic::write(&mut *tx))
                .await?;
            sqlx::query(
                "UPDATE run_sampler_checkpoints SET plot_snapshot_shared=true WHERE run_id=$1",
            )
            .bind(run_id)
            .execute(traffic::write(&mut *tx))
            .await?;
        }
        sqlx::query(
            "UPDATE run_tasks SET plot_history_revision=plot_history_revision+1 WHERE id=$1",
        )
        .bind(checkpoint.task_id)
        .execute(traffic::write(&mut *tx))
        .await?;
        let observable:traffic::JsonPayload<serde_json::Value,{traffic::PUBLICATIONS}>=sqlx::query_scalar("SELECT sampler_checkpoint->'observable_state' FROM run_sampler_checkpoints WHERE run_id=$1")
            .bind(run_id).fetch_one(traffic::read(&mut *tx)).await?;
        sqlx::query("UPDATE runs SET batches_completed=$3,nr_produced_samples=(SELECT COALESCE(sum(nr_produced_samples),0) FROM run_tasks WHERE run_id=$1),nr_completed_samples=(SELECT COALESCE(sum(nr_completed_samples),0) FROM run_tasks WHERE run_id=$1),current_observable=$2 WHERE id=$1")
            .bind(run_id).bind(observable).bind(checkpoint.batches_completed).execute(traffic::write(&mut *tx)).await?;
        super::publications::collect(&mut tx, run_id).await?;
        tx.commit().await?;
        Ok(())
        }).await
    }
}
