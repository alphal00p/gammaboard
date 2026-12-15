use crate::database_traffic as traffic;
use serde_json::Value as JsonValue;
use sqlx::{Executor, PgPool, Postgres};

use crate::core::SamplerAggregatorCheckpoint;
use crate::core::{BatchTransformConfig, EvaluatorConfig, RunStageSnapshot};
use crate::evaluation::AccumulatorState;
use crate::sampling::SavedSampler;

#[derive(sqlx::FromRow)]
struct RunStageSnapshotRow {
    id: i64,
    run_id: i32,
    task_id: Option<i64>,
    name: String,
    sequence_nr: Option<i32>,
    queue_empty: bool,
    sampler_snapshot: Option<traffic::JsonPayload<JsonValue, { traffic::PUBLICATIONS }>>,
    observable_state: Option<traffic::JsonPayload<JsonValue, { traffic::PUBLICATIONS }>>,
    evaluator: Option<traffic::JsonPayload<JsonValue>>,
    #[sqlx(try_from = "traffic::JsonPayload<JsonValue>")]
    batch_transforms: JsonValue,
}

#[derive(sqlx::FromRow)]
struct SamplerCheckpointRow {
    task_id: i64,
    #[sqlx(try_from = "traffic::JsonPayload<JsonValue, {traffic::PUBLICATIONS}>")]
    sampler_checkpoint: JsonValue,
}

impl TryFrom<RunStageSnapshotRow> for RunStageSnapshot {
    type Error = sqlx::Error;

    fn try_from(value: RunStageSnapshotRow) -> Result<Self, Self::Error> {
        let decode = |field: &str, err: serde_json::Error| {
            sqlx::Error::Protocol(format!(
                "failed to decode {field} from run_stage_snapshots: {err}"
            ))
        };
        Ok(Self {
            id: Some(value.id),
            run_id: value.run_id,
            task_id: value.task_id,
            name: value.name,
            sequence_nr: value.sequence_nr,
            queue_empty: value.queue_empty,
            sampler_snapshot: value
                .sampler_snapshot
                .map(|payload| {
                    serde_json::from_value::<SavedSampler>(payload.0)
                        .map_err(|err| decode("sampler_snapshot", err))
                })
                .transpose()?,
            observable_state: value
                .observable_state
                .map(|payload| {
                    AccumulatorState::from_json(&payload).map_err(|err| {
                        sqlx::Error::Protocol(format!(
                            "failed to decode observable_state from run_stage_snapshots: {err}"
                        ))
                    })
                })
                .transpose()?,
            evaluator: value
                .evaluator
                .map(|payload| {
                    serde_json::from_value::<EvaluatorConfig>(payload.0)
                        .map_err(|err| decode("evaluator", err))
                })
                .transpose()?,
            batch_transforms: serde_json::from_value::<Vec<BatchTransformConfig>>(
                value.batch_transforms,
            )
            .map_err(|err| decode("batch_transforms", err))?,
        })
    }
}

pub(crate) async fn get_run_current_accumulator(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<JsonValue>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<traffic::JsonPayload<JsonValue, { traffic::PUBLICATIONS }>>>(
        r#"
        SELECT read_publication(current_observable)
        FROM runs
        WHERE id = $1
        "#,
    )
    .bind(run_id)
    .fetch_optional(traffic::read(pool))
    .await
    .map(|row| row.flatten().map(|v| v.0))
}

pub(crate) async fn get_run_current_accumulator_for_task(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
) -> Result<Option<JsonValue>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<traffic::JsonPayload<JsonValue, { traffic::PUBLICATIONS }>>>(
        r#"
        SELECT read_publication(r.current_observable)
        FROM runs r
        JOIN run_tasks t
            ON t.run_id = r.id
           AND t.id = $2
           AND t.state = 'active'
        WHERE r.id = $1
        "#,
    )
    .bind(run_id)
    .bind(task_id)
    .fetch_optional(traffic::read(pool))
    .await
    .map(|row| row.flatten().map(|v| v.0))
}

pub(crate) async fn get_run_sampler_checkpoint(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<SamplerAggregatorCheckpoint>, sqlx::Error> {
    let row = sqlx::query_as::<_, SamplerCheckpointRow>(
        r#"
        SELECT
            run_id,
            task_id,
            jsonb_set(sampler_checkpoint,'{observable_state}',read_publication(sampler_checkpoint->'observable_state')) AS sampler_checkpoint
        FROM run_sampler_checkpoints
        WHERE run_id = $1
        LIMIT 1
        "#,
    )
    .bind(run_id)
    .fetch_optional(traffic::read(pool))
    .await?;
    row.map(|row| {
        let SamplerCheckpointRow {
            task_id,
            sampler_checkpoint,
        } = row;
        serde_json::from_value::<SamplerAggregatorCheckpoint>(sampler_checkpoint)
            .map_err(|err| {
                sqlx::Error::Protocol(format!("failed to decode sampler_checkpoint: {err}"))
            })
            .and_then(|checkpoint| {
                if checkpoint.task_id != task_id {
                    return Err(sqlx::Error::Protocol(
                        "checkpoint task does not match its database row".into(),
                    ));
                }
                Ok(checkpoint)
            })
    })
    .transpose()
}

pub(crate) async fn get_latest_stage_snapshot_before_sequence(
    pool: &PgPool,
    run_id: i32,
    sequence_nr: i32,
) -> Result<Option<RunStageSnapshot>, sqlx::Error> {
    let row = sqlx::query_as::<_, RunStageSnapshotRow>(
        r#"
        SELECT
            id,
            run_id,
            task_id,
            name,
            sequence_nr,
            queue_empty,
            sampler_snapshot,
            read_publication(observable_state) AS observable_state,
            evaluator,
            batch_transforms
        FROM run_stage_snapshots
        WHERE run_id = $1
          AND queue_empty = TRUE
          AND (sequence_nr IS NULL OR sequence_nr < $2)
        ORDER BY sequence_nr DESC NULLS LAST, id DESC
        LIMIT 1
        "#,
    )
    .bind(run_id)
    .bind(sequence_nr)
    .fetch_optional(traffic::read(pool))
    .await?;
    row.map(TryInto::try_into).transpose()
}

pub(crate) async fn get_stage_snapshot(
    pool: &PgPool,
    snapshot_id: i64,
) -> Result<Option<RunStageSnapshot>, sqlx::Error> {
    let row = sqlx::query_as::<_, RunStageSnapshotRow>(
        r#"
        SELECT
            id,
            run_id,
            task_id,
            name,
            sequence_nr,
            queue_empty,
            sampler_snapshot,
            read_publication(observable_state) AS observable_state,
            evaluator,
            batch_transforms
        FROM run_stage_snapshots
        WHERE id = $1
        LIMIT 1
        "#,
    )
    .bind(snapshot_id)
    .fetch_optional(traffic::read(pool))
    .await?;
    row.map(TryInto::try_into).transpose()
}

pub(crate) async fn get_task_activation_stage_snapshot(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
) -> Result<Option<RunStageSnapshot>, sqlx::Error> {
    let row = sqlx::query_as::<_, RunStageSnapshotRow>(
        r#"
        SELECT
            id,
            run_id,
            task_id,
            name,
            sequence_nr,
            queue_empty,
            sampler_snapshot,
            read_publication(observable_state) AS observable_state,
            evaluator,
            batch_transforms
        FROM run_stage_snapshots
        WHERE run_id = $1
          AND task_id = $2
          AND queue_empty = TRUE
        ORDER BY created_at ASC, id ASC
        LIMIT 1
        "#,
    )
    .bind(run_id)
    .bind(task_id)
    .fetch_optional(traffic::read(pool))
    .await?;
    row.map(TryInto::try_into).transpose()
}

pub(crate) async fn get_run_sample_progress(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<(i64, i64, f64, Option<i64>, i64)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, i64, f64, Option<i64>, i64)>(
        r#"
        SELECT
            nr_produced_samples,
            nr_completed_samples,
            sampler_runner_uptime_ms,
            (SELECT id FROM run_tasks WHERE run_id=runs.id AND state='active'),
            COALESCE((SELECT performance_generation FROM run_tasks WHERE run_id=runs.id AND state='active'),0)
        FROM runs
        WHERE id = $1
        "#,
    )
    .bind(run_id)
    .fetch_optional(traffic::read(pool))
    .await
}

pub(crate) async fn insert_task_output_snapshot<'a, E>(
    executor: E,
    run_id: i32,
    task_id: i64,
    persisted_observable: &JsonValue,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'a, Database = Postgres>,
{
    sqlx::query_scalar(
        r#"
        INSERT INTO persisted_observable_snapshots (run_id, task_id, persisted_observable)
        VALUES ($1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(run_id)
    .bind(task_id)
    .bind(traffic::publication(persisted_observable))
    .fetch_one(traffic::read(executor))
    .await
}

pub(crate) async fn update_run_current_accumulator<'a, E>(
    executor: E,
    run_id: i32,
    current_accumulator: &JsonValue,
    delta_batches_completed: i32,
) -> Result<(), sqlx::Error>
where
    E: Executor<'a, Database = Postgres>,
{
    sqlx::query(
        r#"
        UPDATE runs
        SET current_observable = $1,
            batches_completed = COALESCE(batches_completed, 0) + $2
        WHERE id = $3
        "#,
    )
    .bind(traffic::publication(current_accumulator))
    .bind(delta_batches_completed)
    .bind(run_id)
    .execute(traffic::write(executor))
    .await?;
    Ok(())
}

pub(crate) async fn upsert_run_sampler_checkpoint(
    pool: &PgPool,
    fence: Option<&super::SamplerFence>,
    run_id: i32,
    checkpoint: &SamplerAggregatorCheckpoint,
    stage: Option<&RunStageSnapshot>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    if let Some(fence) = fence {
        fence.check(&mut tx).await?;
    }
    // Recovery bumps the generation; the row lock orders it with this save.
    let generation: i64 = sqlx::query_scalar(
        "SELECT performance_generation FROM run_tasks WHERE id=$1 AND run_id=$2 FOR SHARE",
    )
    .bind(checkpoint.task_id)
    .bind(run_id)
    .fetch_one(traffic::read(&mut *tx))
    .await?;
    if generation != checkpoint.performance_generation {
        return Err(sqlx::Error::Protocol(
            "checkpoint belongs to an abandoned task generation".into(),
        ));
    }
    // Cleanup may follow immediately, so checkpoint acknowledgement must wait for WAL.
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(traffic::write(&mut *tx))
        .await?;
    crate::stores::publications::lock(&mut tx, run_id).await?;
    let mut checkpoint = checkpoint.clone();
    let (output_id, batches_completed): (Option<i64>, i32) = sqlx::query_as(
        "SELECT (SELECT max(id) FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2),COALESCE(batches_completed,0) FROM runs WHERE id=$1"
    ).bind(run_id).bind(checkpoint.task_id).fetch_one(traffic::read(&mut *tx)).await?;
    checkpoint.output_snapshot_id = output_id;
    checkpoint.batches_completed = batches_completed;
    if let Some(stage) = stage {
        if stage.run_id != run_id || stage.task_id != Some(checkpoint.task_id) {
            return Err(sqlx::Error::Protocol(
                "checkpoint and stage must identify the same run and task".into(),
            ));
        }
        insert_run_stage_snapshot(&mut tx, stage).await?;
    }
    if stage.is_none() {
        // A paused task may already have a handoff record. Keep it at the same
        // committed boundary as recovery; never retain an extra old accumulator.
        // Pending work makes this boundary ineligible for queue-empty handoff.
        let previous: Option<RunStageSnapshotRow> = sqlx::query_as(
            "SELECT id,run_id,task_id,name,sequence_nr,queue_empty,sampler_snapshot,NULL::jsonb AS observable_state,evaluator,batch_transforms FROM run_stage_snapshots WHERE run_id=$1 AND task_id=$2 ORDER BY id DESC LIMIT 1"
        ).bind(run_id).bind(checkpoint.task_id).fetch_optional(traffic::read(&mut *tx)).await?;
        if let Some(previous) = previous {
            let mut next = RunStageSnapshot::try_from(previous)?;
            next.id = None;
            next.sampler_snapshot = Some(checkpoint.sampler_snapshot.clone());
            next.observable_state = Some(checkpoint.observable_state.clone());
            next.queue_empty = checkpoint.produced_samples() == checkpoint.completed_samples
                && !checkpoint.runtime_state.generation.has_outstanding();
            insert_run_stage_snapshot(&mut tx, &next).await?;
        }
    }
    let mut payload = serde_json::to_value(&checkpoint).map_err(|err| {
        sqlx::Error::Protocol(format!("failed to encode sampler_checkpoint: {err}"))
    })?;
    let observable = payload["observable_state"].take();
    payload["observable_state"] =
        crate::stores::publications::write(&mut tx, run_id, checkpoint.task_id, observable).await?;
    sqlx::query(
        r#"
        INSERT INTO run_sampler_checkpoints (run_id, task_id, sampler_checkpoint)
        VALUES ($1, $2, $3)
        ON CONFLICT (run_id)
        DO UPDATE SET
            task_id = EXCLUDED.task_id,
            sampler_checkpoint = EXCLUDED.sampler_checkpoint,
            updated_at = now(),
            plot_snapshot_shared = true
        "#,
    )
    .bind(run_id)
    .bind(checkpoint.task_id)
    .bind(traffic::publication(payload))
    .execute(traffic::write(&mut *tx))
    .await?;
    sqlx::query("UPDATE runs SET checkpoint_status=checkpoint_status || $2 WHERE id=$1")
        .bind(run_id).bind(traffic::publication(serde_json::json!({"state":"saved","saved_task_id":checkpoint.task_id,
            "saved_at":chrono::Utc::now(),"saved_samples":checkpoint.completed_samples,"error":null})))
        .execute(traffic::write(&mut *tx)).await?;
    sqlx::query("DELETE FROM task_plot_checkpoints WHERE run_id=$1")
        .bind(run_id)
        .execute(traffic::write(&mut *tx))
        .await?;
    crate::stores::publications::collect(&mut tx, run_id).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn update_run_sample_progress<'a, E>(
    executor: E,
    run_id: i32,
    nr_produced_samples: i64,
    nr_completed_samples: i64,
    sampler_runner_uptime_ms: f64,
) -> Result<(), sqlx::Error>
where
    E: Executor<'a, Database = Postgres>,
{
    sqlx::query(
        r#"
        UPDATE runs
        SET
            nr_produced_samples = $1,
            nr_completed_samples = $2,
            sampler_runner_uptime_ms = $3
        WHERE id = $4
        "#,
    )
    .bind(nr_produced_samples)
    .bind(nr_completed_samples)
    .bind(sampler_runner_uptime_ms)
    .bind(run_id)
    .execute(traffic::write(executor))
    .await?;
    Ok(())
}

pub(crate) async fn insert_run_stage_snapshot(
    executor: &mut sqlx::PgConnection,
    snapshot: &RunStageSnapshot,
) -> Result<(), sqlx::Error> {
    let observable = if let Some(state) = &snapshot.observable_state {
        Some(
            crate::stores::publications::write(
                executor,
                snapshot.run_id,
                snapshot.task_id,
                state
                    .to_json()
                    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?,
            )
            .await?,
        )
    } else {
        None
    };
    sqlx::query(
        r#"
        INSERT INTO run_stage_snapshots (
            run_id,
            task_id,
            name,
            sequence_nr,
            queue_empty,
            sampler_snapshot,
            observable_state,
            evaluator,
            batch_transforms
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        "#,
    )
    .bind(snapshot.run_id)
    .bind(snapshot.task_id)
    .bind(snapshot.name.as_str())
    .bind(snapshot.sequence_nr)
    .bind(snapshot.queue_empty)
    .bind(
        snapshot
            .sampler_snapshot
            .as_ref()
            .map(|sampler_snapshot| {
                serde_json::to_value(sampler_snapshot).map_err(|err| {
                    sqlx::Error::Protocol(format!(
                        "failed to encode sampler_snapshot for run_stage_snapshots: {err}"
                    ))
                })
            })
            .transpose()?
            .map(traffic::publication),
    )
    .bind(observable.map(traffic::publication))
    .bind(
        snapshot
            .evaluator
            .as_ref()
            .map(|evaluator| {
                serde_json::to_value(evaluator).map_err(|err| {
                    sqlx::Error::Protocol(format!(
                        "failed to encode evaluator for run_stage_snapshots: {err}"
                    ))
                })
            })
            .transpose()?
            .map(traffic::publication),
    )
    .bind(traffic::config(
        serde_json::to_value(&snapshot.batch_transforms).map_err(|err| {
            sqlx::Error::Protocol(format!(
                "failed to encode batch_transforms for run_stage_snapshots: {err}"
            ))
        })?,
    ))
    .execute(traffic::write(executor))
    .await?;
    Ok(())
}
