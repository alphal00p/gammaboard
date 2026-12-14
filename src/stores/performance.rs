//! Task telemetry publication: one statement per accepted report. The publisher
//! computes its report's additive contribution from its own copy of the previous
//! report; PostgreSQL apportions it to time bins and worker accumulators.
use crate::database_traffic as traffic;
use crate::performance::{accepts, series};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

pub(crate) fn encode(value: &impl serde::Serialize) -> Result<Value, sqlx::Error> {
    serde_json::to_value(value).map_err(|e| sqlx::Error::Protocol(e.to_string()))
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, sqlx::Error> {
    serde_json::from_value(value).map_err(|e| sqlx::Error::Protocol(e.to_string()))
}
/// Publications hold the shared lock; recovery takes it exclusively.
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

type Key = (i64, String, String);
/// Each publisher's last accepted report, as stored. A mismatch with the stored
/// identity is answered with the stored copy, so a lost entry costs one retry.
static PREVIOUS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<Key, Value>>> =
    std::sync::LazyLock::new(Default::default);

async fn record_once(
    pool: &PgPool,
    role: &str,
    run: i32,
    worker: &str,
    metrics: &Value,
    rss: Option<i64>,
    at: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    let task = match &metrics["task_id"] {
        Value::Null => None,
        Value::String(value) => Some(
            value
                .parse::<i64>()
                .map_err(|_| sqlx::Error::Protocol("invalid performance task_id".into()))?,
        ),
        _ => return Err(sqlx::Error::Protocol("invalid performance task_id".into())),
    };
    let Some(task) = task else {
        return untracked(pool, role, run, worker, metrics, rss).await;
    };
    if !crate::performance::valid_context(metrics) {
        return Err(sqlx::Error::Protocol(
            "task performance requires epoch, identity, positive sequence and explicit baselines"
                .into(),
        ));
    }
    let evaluator = role == "evaluator";
    let key = (task, role.to_owned(), worker.to_owned());
    let mut previous = PREVIOUS.lock().unwrap().get(&key).cloned();
    // A stale previous report and a relevel can each cost one attempt.
    for _ in 0..4 {
        if !accepts(previous.as_ref(), metrics) {
            return Ok(());
        }
        let c = series::contribution(previous.as_ref(), metrics, evaluator);
        let input = json!({"task":task,"metrics":metrics,"rss":rss,"expect":series::identity(previous.as_ref()),
            "interval":c.interval.as_ref().map(|p| json!({"from":p.from,"v":p.v,"count":c.count,"busy":c.busy})),
            "traffic":c.traffic,"point":c.point});
        let answer: traffic::JsonPayload<Value, { traffic::TELEMETRY }> =
            sqlx::query_scalar("SELECT record_task_performance($1,$2,$3,$4,$5)")
                .bind(run)
                .bind(role)
                .bind(worker)
                .bind(traffic::telemetry(&input))
                .bind(at)
                .fetch_one(traffic::write(pool))
                .await?;
        match answer["status"].as_str() {
            Some("ok") => {
                let report = json!({"run_id":run,"worker_id":worker,"created_at":answer["created_at"],"metrics":metrics,"rss_bytes":rss});
                let mut known = PREVIOUS.lock().unwrap();
                if known.len() >= 4096 {
                    known.clear();
                }
                known.insert(key, report);
                return Ok(());
            }
            Some("stale") => previous = Some(answer.0["previous"].clone()).filter(|p| !p.is_null()),
            // The series must change shape first (coarser bins or a campaign
            // fold), which waits for this task's other publishers. Then resend.
            Some("relevel") => {
                sqlx::query("SELECT relevel_task_performance($1,$2,$3)")
                    .bind(task)
                    .bind(answer["first"].as_i64())
                    .bind(answer["last"].as_i64())
                    .execute(traffic::write(pool))
                    .await?;
            }
            // Superseded generation, expired lease or out-of-order time.
            _ => return Ok(()),
        }
    }
    Err(sqlx::Error::Protocol(
        "task performance publication kept racing another publisher".into(),
    ))
}

/// Telemetry outside a task stream only updates the worker's latest report.
async fn untracked(
    pool: &PgPool,
    role: &str,
    run: i32,
    worker: &str,
    metrics: &Value,
    rss: Option<i64>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO run_telemetry_workers(run_id,worker_id) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(run)
    .bind(worker)
    .execute(&mut *tx)
    .await?;
    sqlx::query(&format!("INSERT INTO {role}_performance_latest(run_id,worker_id,id,metrics,rss_bytes,created_at) VALUES($1,$2,0,$3,$4,now()) ON CONFLICT(run_id,worker_id) DO UPDATE SET id=EXCLUDED.id,metrics=EXCLUDED.metrics,rss_bytes=EXCLUDED.rss_bytes,created_at=EXCLUDED.created_at"))
        .bind(run).bind(worker).bind(traffic::telemetry(metrics)).bind(rss).execute(traffic::write(&mut *tx)).await?;
    tx.commit().await
}

/// Checkpoint recovery starts a new report generation. Telemetry describes what
/// the workers did and is not rolled back: intervals never bridge generations,
/// and latest worker data of the abandoned generation is no longer current.
pub(crate) async fn restore(conn: &mut PgConnection, task: i64) -> Result<(), sqlx::Error> {
    lock(conn, task, true).await?;
    sqlx::query("UPDATE run_tasks SET performance_generation=performance_generation+1 WHERE id=$1")
        .bind(task)
        .execute(traffic::write(&mut *conn))
        .await?;
    for role in ["evaluator", "sampler_aggregator"] {
        sqlx::query(&format!(
            "DELETE FROM {role}_performance_latest WHERE metrics->>'task_id'=$1"
        ))
        .bind(task.to_string())
        .execute(traffic::write(&mut *conn))
        .await?;
    }
    Ok(())
}
