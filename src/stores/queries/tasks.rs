use crate::core::{
    ControllerTaskOutput, RunTask, RunTaskInput, RunTaskSpec, RunTaskState, SamplerQueueTuning,
    TaskMeasurementOutput, canonical_task_toml, generated_task_name,
};
use crate::database_traffic as traffic;
use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::{PgConnection, PgPool};

#[derive(sqlx::FromRow)]
struct RunTaskRow {
    performance_generation: i64,
    id: i64,
    run_id: i32,
    name: String,
    sequence_nr: i32,
    #[sqlx(try_from = "traffic::JsonPayload<JsonValue>")]
    task: JsonValue,
    #[sqlx(try_from = "traffic::ConfigText")]
    task_toml: String,
    spawned_from_snapshot_id: Option<i64>,
    state: String,
    nr_produced_samples: i64,
    nr_completed_samples: i64,
    cpu_seconds: f64,
    failure_reason: Option<String>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    failed_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    measurement_output: Option<traffic::JsonPayload<JsonValue>>,
    controller_output: Option<traffic::JsonPayload<JsonValue>>,
}

const RUN_TASK_COLUMNS: &str = r#"
    performance_generation,
    id,
    run_id,
    name,
    sequence_nr,
    task,
    task_toml,
    spawned_from_snapshot_id,
    state,
    nr_produced_samples,
    nr_completed_samples,
    task_cpu_seconds(id, cpu_seconds) AS cpu_seconds,
    failure_reason,
    started_at,
    completed_at,
    failed_at,
    created_at,
    measurement_output,
    controller_output
"#;

fn encode_task(task: &RunTaskSpec) -> Result<JsonValue, sqlx::Error> {
    serde_json::to_value(task)
        .map_err(|err| sqlx::Error::Protocol(format!("failed to serialize run task: {err}")))
}

fn decode_task_row(row: RunTaskRow) -> Result<RunTask, sqlx::Error> {
    let task: RunTaskSpec =
        serde_json::from_value(row.task).map_err(|err| sqlx::Error::Decode(Box::new(err)))?;
    let state = match row.state.as_str() {
        "pending" => RunTaskState::Pending,
        "active" => RunTaskState::Active,
        "completed" => RunTaskState::Completed,
        "failed" => RunTaskState::Failed,
        other => {
            return Err(sqlx::Error::Protocol(format!(
                "unknown run task state from database: {other}"
            )));
        }
    };
    Ok(RunTask {
        performance_generation: row.performance_generation,
        id: row.id,
        run_id: row.run_id,
        name: row.name,
        sequence_nr: row.sequence_nr,
        task,
        spawned_from_snapshot_id: row.spawned_from_snapshot_id,
        state,
        nr_produced_samples: row.nr_produced_samples,
        nr_completed_samples: row.nr_completed_samples,
        nr_produced_samples_including_children: row.nr_produced_samples,
        nr_completed_samples_including_children: row.nr_completed_samples,
        cpu_seconds: row.cpu_seconds,
        cpu_seconds_including_children: row.cpu_seconds,
        failure_reason: row.failure_reason,
        started_at: row.started_at,
        completed_at: row.completed_at,
        failed_at: row.failed_at,
        created_at: row.created_at,
        task_toml: row.task_toml,
        measurement_output: row
            .measurement_output
            .map(|value| serde_json::from_value(value.0))
            .transpose()
            .map_err(|err| sqlx::Error::Decode(Box::new(err)))?,
        controller_output: row
            .controller_output
            .map(|value| serde_json::from_value(value.0))
            .transpose()
            .map_err(|err| sqlx::Error::Decode(Box::new(err)))?,
    })
}

pub(crate) async fn append_run_tasks(
    pool: &PgPool,
    run_id: i32,
    tasks: &[RunTaskInput],
) -> Result<Vec<RunTask>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM runs WHERE id=$1 FOR NO KEY UPDATE")
        .bind(run_id)
        .fetch_one(traffic::read(&mut *tx))
        .await?;
    let inserted = append_tasks_in_transaction(&mut tx, run_id, tasks).await?;
    tx.commit().await?;
    Ok(inserted)
}

async fn append_tasks_in_transaction(
    connection: &mut PgConnection,
    run_id: i32,
    tasks: &[RunTaskInput],
) -> Result<Vec<RunTask>, sqlx::Error> {
    let next_sequence = sqlx::query_scalar::<_, i32>(
        r#"
        SELECT COALESCE(MAX(sequence_nr), 0) + 1
        FROM run_tasks
        WHERE run_id = $1
        "#,
    )
    .bind(run_id)
    .fetch_one(traffic::read(&mut *connection))
    .await?;

    let mut inserted = Vec::with_capacity(tasks.len());
    for (offset, task) in tasks.iter().enumerate() {
        let row = sqlx::query_as::<_, RunTaskRow>(&format!(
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
            RETURNING {RUN_TASK_COLUMNS}
            "#
        ))
        .bind(run_id)
        .bind(
            task.name
                .clone()
                .unwrap_or_else(|| generated_task_name(&task.task, next_sequence + offset as i32)),
        )
        .bind(next_sequence + offset as i32)
        .bind(encode_task(&task.task)?)
        .bind(canonical_task_toml(task).map_err(|err| {
            sqlx::Error::Protocol(format!("failed to serialize task TOML: {err}"))
        })?)
        .fetch_one(traffic::read(&mut *connection))
        .await?;
        inserted.push(decode_task_row(row)?);
    }
    Ok(inserted)
}

/// Direct task rows for a campaign resource's repeatable-read snapshot.
pub(crate) async fn list_leaf_tasks(
    connection: &mut PgConnection,
    run_id: i32,
) -> Result<Vec<RunTask>, sqlx::Error> {
    let rows = sqlx::query_as::<_, RunTaskRow>(&format!(
        "SELECT {RUN_TASK_COLUMNS} FROM run_tasks WHERE run_id=$1 ORDER BY sequence_nr,id"
    ))
    .bind(run_id)
    .fetch_all(traffic::read(connection))
    .await?;
    rows.into_iter().map(decode_task_row).collect()
}

pub(crate) async fn list_run_tasks(
    pool: &PgPool,
    run_id: i32,
) -> Result<Vec<RunTask>, sqlx::Error> {
    let rows = sqlx::query_as::<_, RunTaskRow>(&format!(
        r#"
        SELECT {RUN_TASK_COLUMNS}
        FROM run_tasks
        WHERE run_id = $1
        ORDER BY sequence_nr ASC, id ASC
        "#
    ))
    .bind(run_id)
    .fetch_all(traffic::read(pool))
    .await?;

    let mut tasks = rows
        .into_iter()
        .map(decode_task_row)
        .collect::<Result<Vec<_>, _>>()?;
    apply_child_task_totals(pool, run_id, &mut tasks).await?;
    Ok(tasks)
}

async fn apply_child_task_totals(
    pool: &PgPool,
    run_id: i32,
    tasks: &mut [RunTask],
) -> Result<(), sqlx::Error> {
    if tasks.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query_as::<_, (i64, i64, i64, f64)>(
        r#"
        WITH RECURSIVE descendants(parent_task_id, run_id) AS (
            SELECT parent_task_id, id
            FROM runs
            WHERE parent_run_id = $1
              AND parent_task_id IS NOT NULL
            UNION ALL
            SELECT descendants.parent_task_id, runs.id
            FROM runs
            JOIN descendants ON runs.parent_run_id = descendants.run_id
        )
        SELECT
            descendants.parent_task_id,
            COALESCE(SUM(run_tasks.nr_produced_samples), 0)::BIGINT AS nr_produced_samples,
            COALESCE(SUM(run_tasks.nr_completed_samples), 0)::BIGINT AS nr_completed_samples,
            COALESCE(SUM(task_cpu_seconds(run_tasks.id, run_tasks.cpu_seconds)), 0.0)::DOUBLE PRECISION AS cpu_seconds
        FROM descendants
        JOIN run_tasks ON run_tasks.run_id = descendants.run_id
        GROUP BY descendants.parent_task_id
        "#,
    )
    .bind(run_id)
    .fetch_all(traffic::read(pool))
    .await?;

    let child_totals = rows
        .into_iter()
        .map(|(task_id, produced, completed, cpu_seconds)| {
            (task_id, (produced, completed, cpu_seconds))
        })
        .collect::<std::collections::HashMap<_, _>>();
    for task in tasks {
        if let Some((produced, completed, cpu_seconds)) = child_totals.get(&task.id) {
            task.nr_produced_samples_including_children =
                task.nr_produced_samples.saturating_add(*produced);
            task.nr_completed_samples_including_children =
                task.nr_completed_samples.saturating_add(*completed);
            task.cpu_seconds_including_children += *cpu_seconds;
        }
    }
    Ok(())
}

pub(crate) async fn remove_pending_run_task(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        r#"
        DELETE FROM run_tasks
        WHERE id = $1
          AND run_id = $2
          AND state = 'pending'
        "#,
    )
    .bind(task_id)
    .bind(run_id)
    .execute(traffic::write(pool))
    .await?;
    Ok(result.rows_affected() > 0)
}

pub(crate) async fn update_run_task_queue_tuning(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
    queue_tuning: Option<SamplerQueueTuning>,
) -> Result<RunTask, sqlx::Error> {
    // Read under the same row lock used for replacement, so live tuning cannot
    // overwrite other fields saved by a concurrent definition edit.
    let mut tx = pool.begin().await?;
    let current = sqlx::query_as::<_, RunTaskRow>(&format!(
        "SELECT {RUN_TASK_COLUMNS} FROM run_tasks WHERE id=$1 FOR NO KEY UPDATE"
    ))
    .bind(task_id)
    .fetch_optional(traffic::read(&mut *tx))
    .await?
    .map(decode_task_row)
    .transpose()?
    .ok_or_else(|| sqlx::Error::Protocol(format!("run task {task_id} not found for update")))?;
    if current.run_id != run_id {
        return Err(sqlx::Error::Protocol(format!(
            "run task {task_id} belongs to run {}, not run {run_id}",
            current.run_id
        )));
    }
    if !matches!(current.state, RunTaskState::Pending | RunTaskState::Active) {
        return Err(sqlx::Error::Protocol(format!(
            "run task {task_id} cannot be updated in state {}",
            current.state.as_str()
        )));
    }

    let mut next_task_spec = current.task.clone();
    next_task_spec
        .set_sample_queue_tuning(queue_tuning)
        .map_err(sqlx::Error::Protocol)?;
    next_task_spec.validate().map_err(sqlx::Error::Protocol)?;

    let next_task_input = RunTaskInput {
        name: Some(current.name.clone()),
        task: next_task_spec.clone(),
    };
    let next_task_toml = canonical_task_toml(&next_task_input)
        .map_err(|err| sqlx::Error::Protocol(format!("failed to serialize task TOML: {err}")))?;

    let row = sqlx::query_as::<_, RunTaskRow>(&format!(
        r#"
        UPDATE run_tasks
        SET
            task = $3,
            task_toml = $4
        WHERE id = $1
          AND run_id = $2
          AND state IN ('pending', 'active')
        RETURNING {RUN_TASK_COLUMNS}
        "#
    ))
    .bind(task_id)
    .bind(run_id)
    .bind(encode_task(&next_task_spec)?)
    .bind(next_task_toml)
    .fetch_optional(traffic::read(&mut *tx))
    .await?
    .ok_or_else(|| {
        sqlx::Error::Protocol(format!(
            "run task {task_id} update raced with a state transition"
        ))
    })?;

    let task = decode_task_row(row)?;
    tx.commit().await?;
    Ok(task)
}

pub(crate) async fn load_active_run_task(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<RunTask>, sqlx::Error> {
    let row = sqlx::query_as::<_, RunTaskRow>(&format!(
        r#"
        SELECT {RUN_TASK_COLUMNS}
        FROM run_tasks
        WHERE run_id = $1
          AND state = 'active'
        LIMIT 1
        "#
    ))
    .bind(run_id)
    .fetch_optional(traffic::read(pool))
    .await?;

    row.map(decode_task_row).transpose()
}

pub(crate) async fn load_run_task(
    pool: &PgPool,
    task_id: i64,
) -> Result<Option<RunTask>, sqlx::Error> {
    let row = sqlx::query_as::<_, RunTaskRow>(&format!(
        r#"
        SELECT {RUN_TASK_COLUMNS}
        FROM run_tasks
        WHERE id = $1
        LIMIT 1
        "#
    ))
    .bind(task_id)
    .fetch_optional(traffic::read(pool))
    .await?;

    row.map(decode_task_row).transpose()
}

pub(crate) async fn activate_next_run_task(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<RunTask>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Use the same run-before-task lock order as definition edits.
    sqlx::query("SELECT id FROM runs WHERE id=$1 FOR NO KEY UPDATE")
        .bind(run_id)
        .execute(traffic::write(&mut *tx))
        .await?;
    // Wait for definition edits: skipping locked tasks could reorder the queue
    // or make the controller mistake a locked queue for an exhausted one.
    let row = sqlx::query_as::<_, RunTaskRow>(&format!(
        r#"
        WITH next_task AS (
            SELECT id
            FROM run_tasks
            WHERE run_id = $1
              AND state = 'pending'
            ORDER BY sequence_nr ASC, id ASC
            LIMIT 1
            FOR NO KEY UPDATE
        )
        UPDATE run_tasks
        SET
            state = 'active',
            started_at = COALESCE(started_at, now())
        WHERE id IN (SELECT id FROM next_task)
        RETURNING {RUN_TASK_COLUMNS}
        "#
    ))
    .bind(run_id)
    .fetch_optional(traffic::read(&mut *tx))
    .await?;

    let task = row.map(decode_task_row).transpose()?;
    if task
        .as_ref()
        .is_some_and(|task| task.task.runs_on_sampler_worker())
    {
        // A live accumulator belongs to the stage that published it. During
        // initialization of the next stage, expose no live result rather than
        // relabelling the previous stage's result (including to controllers).
        // Initialization/restoration uses durable stage/checkpoint snapshots.
        sqlx::query("UPDATE runs SET current_observable=NULL WHERE id=$1")
            .bind(run_id)
            .execute(traffic::write(&mut *tx))
            .await?;
    }
    tx.commit().await?;
    Ok(task)
}

pub(crate) async fn update_run_task_progress(
    pool: &PgPool,
    task_id: i64,
    nr_produced_samples: i64,
    nr_completed_samples: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE run_tasks
        SET
            nr_produced_samples = $2,
            nr_completed_samples = $3
        WHERE id = $1
          AND state = 'active'
        "#,
    )
    .bind(task_id)
    .bind(nr_produced_samples)
    .bind(nr_completed_samples)
    .execute(traffic::write(pool))
    .await?;
    Ok(())
}

pub(crate) async fn set_run_task_spawn_origin(
    pool: &PgPool,
    task_id: i64,
    spawned_from_snapshot_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE run_tasks
        SET
            spawned_from_snapshot_id = $2
        WHERE id = $1
        "#,
    )
    .bind(task_id)
    .bind(spawned_from_snapshot_id)
    .execute(traffic::write(pool))
    .await?;
    Ok(())
}

async fn flush_task_cpu_time(
    connection: &mut PgConnection,
    task_id: i64,
) -> Result<(), sqlx::Error> {
    // The node trigger accounts the interval since each worker's last heartbeat.
    // Touching assigned nodes before the state transition closes the task's final
    // accounting interval instead of losing it when no active task remains.
    sqlx::query(
        r#"
        UPDATE nodes
        SET cpu_time_accounted_at = cpu_time_accounted_at
        WHERE active_run_id = (
            SELECT run_id
            FROM run_tasks
            WHERE id = $1
              AND state = 'active'
        )
        "#,
    )
    .bind(task_id)
    .execute(traffic::write(connection))
    .await?;
    Ok(())
}

pub(crate) async fn complete_run_task(pool: &PgPool, task_id: i64) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    flush_task_cpu_time(&mut tx, task_id).await?;
    sqlx::query(
        r#"
        UPDATE run_tasks
        SET
            state = 'completed',
            completed_at = now(),
            failure_reason = NULL,
            failed_at = NULL
        WHERE id = $1
          AND state = 'active'
        "#,
    )
    .bind(task_id)
    .execute(traffic::write(&mut *tx))
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn persist_task_measurement_output(
    pool: &PgPool,
    task_id: i64,
    output: &TaskMeasurementOutput,
) -> Result<(), sqlx::Error> {
    let output = serde_json::to_value(output).map_err(|err| {
        sqlx::Error::Protocol(format!(
            "failed to serialize task measurement output: {err}"
        ))
    })?;
    sqlx::query(
        r#"
        UPDATE run_tasks
        SET measurement_output = $2
        WHERE id = $1
        "#,
    )
    .bind(task_id)
    .bind(output)
    .execute(traffic::write(pool))
    .await?;
    Ok(())
}

pub(crate) async fn persist_task_controller_output(
    pool: &PgPool,
    task_id: i64,
    output: &ControllerTaskOutput,
) -> Result<(), sqlx::Error> {
    let output = serde_json::to_value(output).map_err(|err| {
        sqlx::Error::Protocol(format!("failed to serialize controller output: {err}"))
    })?;
    sqlx::query(
        r#"
        UPDATE run_tasks
        SET controller_output = $2
        WHERE id = $1
        "#,
    )
    .bind(task_id)
    .bind(output)
    .execute(traffic::write(pool))
    .await?;
    Ok(())
}

pub(crate) async fn fail_run_task(
    pool: &PgPool,
    task_id: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let failed = fail_run_task_in_transaction(&mut tx, task_id, reason).await?;
    tx.commit().await?;
    if failed {
        discard_failed_task_batches(pool, task_id).await?;
    }
    Ok(())
}

/// A failed task is never resumed, so nothing reads its queue again. Keep only
/// its failed batches, whose `last_error` explains the failure: evaluators stop
/// claiming its remaining work and no rows are stranded. Runs after the task
/// update has committed, so lease renewals never wait behind the deletion.
pub(crate) async fn discard_failed_task_batches(
    pool: &PgPool,
    task_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM batches WHERE task_id=$1 AND status<>'failed'")
        .bind(task_id)
        .execute(traffic::write(pool))
        .await?;
    Ok(())
}

/// Leftovers of `discard_failed_task_batches` interrupted by a crash.
pub(crate) async fn discard_failed_task_queues(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM batches b USING run_tasks t
         WHERE b.task_id=t.id AND t.state='failed' AND b.status<>'failed'",
    )
    .execute(traffic::write(pool))
    .await?;
    Ok(result.rows_affected())
}

/// `true` when this call failed the task. The caller discards its queue after
/// committing (see `discard_failed_task_batches`).
pub(crate) async fn fail_run_task_in_transaction(
    tx: &mut PgConnection,
    task_id: i64,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    flush_task_cpu_time(&mut *tx, task_id).await?;
    let failed = sqlx::query(
        r#"
        UPDATE run_tasks
        SET
            state = 'failed',
            failure_reason = $2,
            failed_at = now()
        WHERE id = $1
          AND state IN ('pending', 'active')
        "#,
    )
    .bind(task_id)
    .bind(reason)
    .execute(traffic::write(&mut *tx))
    .await?;
    Ok(failed.rows_affected() > 0)
}

/// Lock definitions while checking the optimistic edit, then update only pending work.
pub(crate) async fn apply_task_queue_change(
    pool: &PgPool,
    run_id: i32,
    expected: &[RunTask],
    change: crate::core::traits::TaskQueueChange,
) -> Result<Vec<RunTask>, crate::core::StoreError> {
    let mut tx = pool.begin().await?;
    crate::stores::pg_store::campaign::lock_controller(&mut tx).await?;
    let result = apply_task_queue_change_in_transaction(&mut tx, run_id, expected, change).await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn apply_task_queue_change_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: i32,
    expected: &[RunTask],
    change: crate::core::traits::TaskQueueChange,
) -> Result<Vec<RunTask>, crate::core::StoreError> {
    use crate::core::{StoreError, traits::TaskQueueChange};
    use crate::stores::pg_store::map_sqlx;
    let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_drain_requests WHERE run_id=$1) OR EXISTS(SELECT 1 FROM runs r JOIN run_tasks t ON t.id=r.parent_task_id WHERE r.id=$1 AND t.state NOT IN ('pending','active'))")
        .bind(run_id).fetch_one(traffic::read(&mut **tx)).await?;
    if blocked {
        return Err(StoreError::invalid_input(
            "run is draining or its campaign is no longer editable",
        ));
    }
    sqlx::query("SELECT id FROM runs WHERE id=$1 FOR NO KEY UPDATE")
        .bind(run_id)
        .fetch_one(traffic::read(&mut **tx))
        .await
        .map_err(map_sqlx)?;
    let current = sqlx::query_as::<_, RunTaskRow>(&format!(
        "SELECT {RUN_TASK_COLUMNS} FROM run_tasks WHERE run_id=$1 ORDER BY sequence_nr, id FOR NO KEY UPDATE"
    )).bind(run_id).fetch_all(traffic::read(&mut **tx)).await.map_err(map_sqlx)?;
    let matches = current.len() == expected.len()
        && current.iter().zip(expected).all(|(row, expected)| {
            row.id == expected.id
                && row.state == expected.state.as_str()
                && row.name == expected.name
                && row.sequence_nr == expected.sequence_nr
                && serde_json::to_value(&expected.task).ok().as_ref() == Some(&row.task)
        });
    if !matches {
        return Err(StoreError::InvalidInput(
            "task queue changed; reload it before retrying".into(),
        ));
    }
    let changed = match change {
        TaskQueueChange::Append(tasks) => append_tasks_in_transaction(tx, run_id, &tasks)
            .await
            .map_err(map_sqlx)?,
        change => {
            let task_id = match &change {
                TaskQueueChange::Replace { task_id, .. } | TaskQueueChange::Remove { task_id } => {
                    *task_id
                }
                TaskQueueChange::Append(_) => unreachable!(),
            };
            if !current
                .iter()
                .any(|task| task.id == task_id && task.state == "pending")
            {
                return Err(StoreError::InvalidInput(
                    "only pending tasks can be changed; reload the task queue".into(),
                ));
            }
            match change {
                TaskQueueChange::Replace { task_id, task } => {
                    let row = sqlx::query_as::<_, RunTaskRow>(&format!(
                        "UPDATE run_tasks SET name=$3, task=$4, task_toml=$5 WHERE run_id=$1 AND id=$2 RETURNING {RUN_TASK_COLUMNS}"
                    )).bind(run_id).bind(task_id).bind(&task.name)
                        .bind(encode_task(&task.task).map_err(map_sqlx)?)
                        .bind(canonical_task_toml(&task).map_err(|err| StoreError::store(err.to_string()))?)
                        .fetch_one(traffic::read(&mut **tx)).await.map_err(map_sqlx)?;
                    vec![decode_task_row(row).map_err(map_sqlx)?]
                }
                TaskQueueChange::Remove { task_id } => {
                    sqlx::query("DELETE FROM run_tasks WHERE run_id=$1 AND id=$2")
                        .bind(run_id)
                        .bind(task_id)
                        .execute(traffic::write(&mut **tx))
                        .await
                        .map_err(map_sqlx)?;
                    Vec::new()
                }
                TaskQueueChange::Append(_) => unreachable!(),
            }
        }
    };
    Ok(changed)
}
