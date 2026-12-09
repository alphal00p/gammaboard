//! Bounded task telemetry, durable numeric reductions and checkpoint copies.
use crate::performance::{Bucket, FORMAT, WINDOW_MS, WorkerState, level_for, timestamp, width};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::collections::BTreeMap;

pub(crate) fn encode(value: &impl serde::Serialize) -> Result<Value, sqlx::Error> {
    serde_json::to_value(value).map_err(|e| sqlx::Error::Protocol(e.to_string()))
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, sqlx::Error> {
    serde_json::from_value(value).map_err(|e| sqlx::Error::Protocol(e.to_string()))
}
/// Publication locks are shared; only checkpoint capture/recovery needs exclusion.
pub(crate) async fn lock(
    conn: &mut PgConnection,
    task: i64,
    exclusive: bool,
) -> Result<(), sqlx::Error> {
    let name = if exclusive {
        "pg_advisory_xact_lock"
    } else {
        "pg_advisory_xact_lock_shared"
    };
    sqlx::query(&format!("SELECT {name}($1)"))
        .bind(task ^ 0x4742504500000000i64)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn record<M: serde::Serialize>(
    pool: &PgPool,
    role: &str,
    snapshot: &crate::core::WorkerPerformanceSnapshot<M>,
) -> Result<(), sqlx::Error> {
    record_at(pool, role, snapshot, None).await
}

pub(crate) async fn record_at<M: serde::Serialize>(
    pool: &PgPool,
    role: &str,
    snapshot: &crate::core::WorkerPerformanceSnapshot<M>,
    at: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    let metrics = encode(&snapshot.metrics)?;
    for attempt in 0..4 {
        let result = record_once(
            pool,
            role,
            snapshot.run_id,
            &snapshot.node_name,
            &metrics,
            snapshot.rss_bytes,
            at,
        )
        .await;
        match result {
            Err(ref e)
                if attempt < 3
                    && (matches!(e, sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut)
                        || matches!(
                            e.as_database_error().and_then(|e| e.code()).as_deref(),
                            Some("40001" | "40P01" | "55P03")
                        )) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(20 * (attempt + 1))).await;
            }
            other => return other,
        }
    }
    unreachable!()
}

async fn record_once(
    pool: &PgPool,
    role: &str,
    run: i32,
    worker: &str,
    metrics: &Value,
    rss: Option<i64>,
    at: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let task = match &metrics["task_id"] {
        Value::Null => None,
        Value::String(value) => Some(
            value
                .parse::<i64>()
                .map_err(|_| sqlx::Error::Protocol("invalid performance task_id".into()))?,
        ),
        _ => return Err(sqlx::Error::Protocol("invalid performance task_id".into())),
    };
    if let Some(task) = task {
        if !crate::performance::valid_context(metrics) {
            return Err(sqlx::Error::Protocol("task performance requires epoch, identity, positive sequence and explicit baselines".into()));
        }
        lock(&mut tx, task, false).await?;
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT performance_generation FROM run_tasks WHERE id=$1 AND run_id=$2 FOR KEY SHARE",
        )
        .bind(task)
        .bind(run)
        .fetch_optional(&mut *tx)
        .await?;
        if generation != metrics["task_generation"].as_i64() {
            return Ok(());
        }
        {
            let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE name=$1 AND uuid=$2 AND lease_expires_at>now() AND active_run_id=$3 AND active_role=$4)")
                .bind(worker).bind(metrics["node_uuid"].as_str().unwrap_or("")).bind(run).bind(role).fetch_one(&mut *tx).await?;
            if !valid {
                return Ok(());
            }
        }
        let now: DateTime<Utc> = match at {
            Some(time) => time,
            None => {
                sqlx::query_scalar("SELECT clock_timestamp()")
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        let report = json!({"run_id":run,"worker_id":worker,"created_at":now,"metrics":metrics,"rss_bytes":rss});
        let initial = WorkerState::new(&report);
        sqlx::query("INSERT INTO task_performance_workers(task_id,run_id,role,worker_id,first_at,last_at,state) VALUES($1,$2,$3,$4,$5,$5,$6) ON CONFLICT DO NOTHING")
            .bind(task).bind(run).bind(role).bind(worker).bind(now).bind(encode(&initial)?).execute(&mut *tx).await?;
        let saved:Value=sqlx::query_scalar("SELECT state FROM task_performance_workers WHERE task_id=$1 AND role=$2 AND worker_id=$3 FOR UPDATE")
            .bind(task).bind(role).bind(worker).fetch_one(&mut *tx).await?;
        let mut state: WorkerState = decode(saved)?;
        if state.format != FORMAT {
            return Err(sqlx::Error::Protocol(
                "unsupported durable task performance format".into(),
            ));
        }
        if !state.accepts(&report) {
            return Ok(());
        }
        let old_level = state.level;
        let next_level = level_for(state.first, now.timestamp_millis());
        let first = if crate::performance::same_stream(&state.previous, &report) {
            Some(state.previous.clone())
        } else {
            crate::performance::baseline(&report)
        };
        let earliest = first
            .as_ref()
            .and_then(timestamp)
            .map_or(now.timestamp_millis(), |v| v.timestamp_millis());
        let next_level =
            next_level.max(level_for(state.first.min(earliest), now.timestamp_millis()));
        let mut bins = BTreeMap::new();
        // Only the affected bins are read/written normally. Coarsening touches
        // at most 600 numeric bins and occurs logarithmically in task duration.
        let rows:Vec<(i64,Value)>=sqlx::query_as("SELECT bucket,payload FROM task_performance_bins WHERE task_id=$1 AND role=$2 AND worker_id=$3 AND ($4 OR bucket BETWEEN $5 AND $6)")
            .bind(task).bind(role).bind(worker).bind(next_level!=old_level)
            .bind(earliest.div_euclid(width(old_level))).bind(now.timestamp_millis().div_euclid(width(old_level)))
            .fetch_all(&mut *tx).await?;
        for (key, value) in rows {
            bins.insert(key, decode::<Bucket>(value)?);
        }
        state.observe(report.clone(), role == "evaluator", &mut bins);
        if state.level != old_level {
            sqlx::query(
                "DELETE FROM task_performance_bins WHERE task_id=$1 AND role=$2 AND worker_id=$3",
            )
            .bind(task)
            .bind(role)
            .bind(worker)
            .execute(&mut *tx)
            .await?;
        }
        save_bins(&mut tx, task, role, worker, &bins).await?;
        sqlx::query("UPDATE task_performance_workers SET state=$4,first_at=$5,last_at=$6,revision=revision+1 WHERE task_id=$1 AND role=$2 AND worker_id=$3")
            .bind(task).bind(role).bind(worker).bind(encode(&state)?)
            .bind(DateTime::from_timestamp_millis(state.traffic.first.map_or(state.first,|first|first.min(state.first)))).bind(now).execute(&mut *tx).await?;
        let report_id:i64=sqlx::query_scalar("INSERT INTO task_performance_reports(task_id,role,worker_id,created_at,report) VALUES($1,$2,$3,$4,$5) RETURNING id")
            .bind(task).bind(role).bind(worker).bind(now).bind(&report).fetch_one(&mut *tx).await?;
        sqlx::query("DELETE FROM task_performance_reports WHERE task_id=$1 AND role=$2 AND worker_id=$3 AND created_at<$4 AND id<>COALESCE((SELECT id FROM task_performance_reports WHERE task_id=$1 AND role=$2 AND worker_id=$3 AND created_at<$4 ORDER BY created_at DESC,id DESC LIMIT 1),0)")
            .bind(task).bind(role).bind(worker).bind(DateTime::from_timestamp_millis(state.last-WINDOW_MS)).execute(&mut *tx).await?;
        latest(&mut tx, role, run, worker, metrics, rss, (report_id, now)).await?;
    } else {
        latest(&mut tx, role, run, worker, metrics, rss, (0, Utc::now())).await?;
    }
    tx.commit().await
}

async fn latest(
    tx: &mut Transaction<'_, Postgres>,
    role: &str,
    run: i32,
    worker: &str,
    metrics: &Value,
    rss: Option<i64>,
    (id, at): (i64, DateTime<Utc>),
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO run_telemetry_workers(run_id,worker_id) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(run)
    .bind(worker)
    .execute(&mut **tx)
    .await?;
    sqlx::query(&format!("INSERT INTO {role}_performance_latest(run_id,worker_id,id,metrics,rss_bytes,created_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(run_id,worker_id) DO UPDATE SET id=EXCLUDED.id,metrics=EXCLUDED.metrics,rss_bytes=EXCLUDED.rss_bytes,created_at=EXCLUDED.created_at"))
        .bind(run).bind(worker).bind(id).bind(metrics).bind(rss).bind(at).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn save_bins(
    tx: &mut Transaction<'_, Postgres>,
    task: i64,
    role: &str,
    worker: &str,
    bins: &BTreeMap<i64, Bucket>,
) -> Result<(), sqlx::Error> {
    if bins.is_empty() {
        return Ok(());
    }
    let rows: Vec<Value> = bins
        .iter()
        .map(|(key, value)| json!({"bucket":key,"payload":value}))
        .collect();
    sqlx::query("INSERT INTO task_performance_bins(task_id,role,worker_id,bucket,payload) SELECT $1,$2,$3,bucket,payload FROM jsonb_to_recordset($4) AS r(bucket bigint,payload jsonb) ON CONFLICT(task_id,role,worker_id,bucket) DO UPDATE SET payload=EXCLUDED.payload")
        .bind(task).bind(role).bind(worker).bind(json!(rows)).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn checkpoint(conn: &mut PgConnection, task: i64) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar::<_,crate::database_traffic::JsonPayload<Value,{crate::database_traffic::PUBLICATIONS}>>("SELECT jsonb_build_object('format',1,'task_id',$1::bigint,'workers',COALESCE((SELECT jsonb_agg(jsonb_set(to_jsonb(w),'{state}',w.state-'traffic')) FROM task_performance_workers w WHERE task_id=$1),'[]'),'reports',COALESCE((SELECT jsonb_agg(to_jsonb(r)) FROM task_performance_reports r WHERE task_id=$1),'[]'),'bins',COALESCE((SELECT jsonb_agg(to_jsonb(b)) FROM task_performance_bins b WHERE task_id=$1),'[]'))")
        .bind(task).fetch_one(crate::database_traffic::read(conn)).await.map(|v|v.0)
}

pub(crate) async fn restore(
    conn: &mut PgConnection,
    task: i64,
    snapshot: Option<Value>,
) -> Result<(), sqlx::Error> {
    if let Some(ref value) = snapshot
        && (value["format"] != 1 || value["task_id"].as_i64() != Some(task))
    {
        return Err(sqlx::Error::Protocol(
            "invalid task performance checkpoint".into(),
        ));
    }
    let usage: Vec<(
        i32,
        String,
        String,
        crate::database_traffic::JsonPayload<Value, { crate::database_traffic::PUBLICATIONS }>,
    )> = sqlx::query_as(
        "SELECT run_id,role,worker_id,state FROM task_performance_workers WHERE task_id=$1",
    )
    .bind(task)
    .fetch_all(crate::database_traffic::read(&mut *conn))
    .await?;
    sqlx::query("UPDATE run_tasks SET performance_generation=performance_generation+1 WHERE id=$1")
        .bind(task)
        .execute(crate::database_traffic::write(&mut *conn))
        .await?;
    sqlx::query("DELETE FROM task_performance_workers WHERE task_id=$1")
        .bind(task)
        .execute(crate::database_traffic::write(&mut *conn))
        .await?;
    if let Some(value) = snapshot {
        for (key, table) in [
            ("workers", "task_performance_workers"),
            ("reports", "task_performance_reports"),
            ("bins", "task_performance_bins"),
        ] {
            sqlx::query(&format!(
                "INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table},$1)"
            ))
            .bind(crate::database_traffic::publication(&value[key]))
            .execute(crate::database_traffic::write(&mut *conn))
            .await?;
        }
    }
    for (run, role, worker, live) in usage {
        let live: WorkerState = decode(live.0)?;
        if live.traffic.last.is_none() {
            continue;
        }
        let saved:Option<crate::database_traffic::JsonPayload<Value,{crate::database_traffic::PUBLICATIONS}>>=sqlx::query_scalar("SELECT state FROM task_performance_workers WHERE task_id=$1 AND role=$2 AND worker_id=$3").bind(task).bind(&role).bind(&worker).fetch_optional(crate::database_traffic::read(&mut *conn)).await?;
        let mut state = if let Some(saved) = saved {
            decode::<WorkerState>(saved.0)?
        } else {
            WorkerState::new(&live.previous)
        };
        state.traffic = live.traffic;
        let first = state.first.min(state.traffic.first.unwrap());
        let last = state.last.max(state.traffic.last.unwrap());
        sqlx::query("INSERT INTO task_performance_workers(task_id,run_id,role,worker_id,first_at,last_at,state) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(task_id,role,worker_id) DO UPDATE SET state=excluded.state,first_at=excluded.first_at,last_at=excluded.last_at,revision=task_performance_workers.revision+1")
            .bind(task).bind(run).bind(role).bind(worker).bind(DateTime::from_timestamp_millis(first)).bind(DateTime::from_timestamp_millis(last)).bind(crate::database_traffic::publication(encode(&state)?)).execute(crate::database_traffic::write(&mut *conn)).await?;
    }
    // Latest node data from the abandoned generation must not appear as current.
    for role in ["evaluator", "sampler_aggregator"] {
        sqlx::query(&format!(
            "DELETE FROM {role}_performance_latest WHERE metrics->>'task_id'=$1"
        ))
        .bind(task.to_string())
        .execute(crate::database_traffic::write(&mut *conn))
        .await?;
    }
    Ok(())
}
