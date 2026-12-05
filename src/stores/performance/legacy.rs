//! One-time conversion, before the API accepts traffic or starts local workers.
//! Original rows are removed only in the transaction publishing their reductions.
use super::*;
use std::collections::{BTreeSet, VecDeque};

struct Accumulated {
    state: WorkerState,
    bins: BTreeMap<i64, Bucket>,
    recent: VecDeque<Value>,
}
impl Accumulated {
    fn new(row: &Value) -> Self {
        Self {
            state: WorkerState::new(row),
            bins: Default::default(),
            recent: Default::default(),
        }
    }
    fn push(&mut self, row: Value, evaluator: bool) {
        self.state.observe(row.clone(), evaluator, &mut self.bins);
        self.recent.push_back(row);
        while self.recent.len() > 1
            && timestamp(&self.recent[1]).unwrap().timestamp_millis() < self.state.last - WINDOW_MS
        {
            self.recent.pop_front();
        }
    }
}

pub(crate) async fn migrate(pool: &PgPool) -> Result<(), sqlx::Error> {
    // A session lock protects independently started API/CLI processes. The
    // connection is discarded after unlock, including on a failed conversion.
    let mut guard = pool.acquire().await?;
    guard.close_on_drop();
    sqlx::query("SELECT pg_advisory_lock(513164403410::bigint)")
        .execute(&mut *guard)
        .await?;
    let result = convert(pool).await;
    let unlocked = sqlx::query("SELECT pg_advisory_unlock(513164403410::bigint)")
        .execute(&mut *guard)
        .await;
    if unlocked.is_err() {
        guard.close().await?;
    }
    result
}

async fn convert(pool: &PgPool) -> Result<(), sqlx::Error> {
    let publishers:Vec<(i32,String,String,i64)>=sqlx::query_as("SELECT run_id,role,worker_id,head_id FROM task_performance_legacy ORDER BY run_id,role,worker_id").fetch_all(pool).await?;
    let mut timed = BTreeSet::new();
    for (index, (run, role, worker, head)) in publishers.iter().enumerate() {
        if timed.insert(*run) {
            tracing::info!(
                run_id = run,
                publisher = index,
                total = publishers.len(),
                "converting retained task performance"
            );
            // Decouple scientific progression timestamps before pruning raw data.
            sqlx::query("UPDATE persisted_observable_snapshots s SET sampler_uptime_ms=(SELECT (p.metrics->>'sampler_uptime_ms')::float8 FROM sampler_aggregator_performance_history p WHERE p.run_id=s.run_id AND p.metrics->>'task_id'=s.task_id::text AND p.created_at<=s.created_at ORDER BY p.created_at DESC,p.id DESC LIMIT 1) WHERE s.run_id=$1 AND s.sampler_uptime_ms IS NULL")
                .bind(run).execute(pool).await?;
        }
        let checkpoint: Option<(i64, DateTime<Utc>)> = sqlx::query_as(
            "SELECT task_id,updated_at FROM run_sampler_checkpoints WHERE run_id=$1",
        )
        .bind(run)
        .fetch_optional(pool)
        .await?;
        let valid: Vec<i64> = sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id=$1")
            .bind(run)
            .fetch_all(pool)
            .await?;
        let valid: BTreeSet<_> = valid.into_iter().collect();
        let mut states: BTreeMap<i64, Accumulated> = BTreeMap::new();
        let mut recovery: Option<Accumulated> = None;
        let mut cursor: Option<(DateTime<Utc>, i64)> = None;
        let table = format!("{role}_performance_history");
        loop {
            let rows:Vec<(DateTime<Utc>,i64,Value)>=sqlx::query_as(&format!("SELECT created_at,id,to_jsonb(p) FROM {table} p WHERE run_id=$1 AND worker_id=$2 AND id<=$3 AND ($4::timestamptz IS NULL OR (created_at,id)>($4,$5)) ORDER BY created_at,id LIMIT 2048"))
                .bind(run).bind(worker).bind(head).bind(cursor.map(|v|v.0)).bind(cursor.map(|v|v.1).unwrap_or(0)).fetch_all(pool).await?;
            if rows.is_empty() {
                break;
            }
            cursor = rows.last().map(|(t, id, _)| (*t, *id));
            let evaluator = role == "evaluator";
            let allowed = valid.clone();
            let (next, saved) = tokio::task::spawn_blocking(move || {
                for (at, id, mut row) in rows {
                    let Some(task) = data(&row)["task_id"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                        .filter(|id| allowed.contains(id))
                    else {
                        continue;
                    };
                    row["metrics"]["report_sequence"] = json!(id);
                    row["metrics"]["task_generation"] = json!(0);
                    let state = states.entry(task).or_insert_with(|| Accumulated::new(&row));
                    if checkpoint.is_some_and(|(t, end)| t == task && at <= end) {
                        recovery
                            .get_or_insert_with(|| Accumulated::new(&row))
                            .push(row.clone(), evaluator);
                    }
                    state.push(row, evaluator);
                }
                (states, recovery)
            })
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            states = next;
            recovery = saved;
        }
        let mut tx = pool.begin().await?;
        for (task, built) in &states {
            lock(&mut tx, *task, true).await?;
            let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_performance_workers WHERE task_id=$1 AND role=$2 AND worker_id=$3)")
                .bind(task).bind(role).bind(worker).fetch_one(&mut *tx).await?;
            if exists {
                return Err(sqlx::Error::Protocol(format!(
                    "cannot import legacy telemetry over live task {task}; convert before starting workers"
                )));
            }
            sqlx::query("INSERT INTO task_performance_workers(task_id,run_id,role,worker_id,revision,first_at,last_at,state) VALUES($1,$2,$3,$4,1,$5,$6,$7)")
                .bind(task).bind(run).bind(role).bind(worker).bind(DateTime::from_timestamp_millis(built.state.first)).bind(DateTime::from_timestamp_millis(built.state.last)).bind(encode(&built.state)?).execute(&mut *tx).await?;
            save_bins(&mut tx, *task, role, worker, &built.bins).await?;
            let reports: Vec<Value> = built
                .recent
                .iter()
                .map(|r| json!({"created_at":r["created_at"],"report":r}))
                .collect();
            sqlx::query("INSERT INTO task_performance_reports(task_id,role,worker_id,created_at,report) SELECT $1,$2,$3,created_at,report FROM jsonb_to_recordset($4) AS r(created_at timestamptz,report jsonb)")
                .bind(task).bind(role).bind(worker).bind(json!(reports)).execute(&mut *tx).await?;
        }
        if let (Some((task, _)), Some(saved)) = (checkpoint, recovery) {
            let worker_row = json!({"task_id":task,"run_id":run,"role":role,"worker_id":worker,"revision":1,
                "first_at":DateTime::from_timestamp_millis(saved.state.first),"last_at":DateTime::from_timestamp_millis(saved.state.last),"state":saved.state});
            let bins:Vec<Value>=saved.bins.iter().map(|(bucket,payload)|json!({"task_id":task,"role":role,"worker_id":worker,"bucket":bucket,"payload":payload})).collect();
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT nextval('task_performance_reports_id_seq') FROM generate_series(1,$1)",
            )
            .bind(saved.recent.len() as i32)
            .fetch_all(&mut *tx)
            .await?;
            let reports:Vec<Value>=saved.recent.iter().zip(ids).map(|(r,id)|json!({"id":id,"task_id":task,"role":role,"worker_id":worker,"created_at":r["created_at"],"report":r})).collect();
            sqlx::query("UPDATE run_sampler_checkpoints SET performance_snapshot=jsonb_build_object('format',1,'task_id',task_id,'workers',COALESCE(performance_snapshot->'workers','[]')||$2::jsonb,'bins',COALESCE(performance_snapshot->'bins','[]')||$3::jsonb,'reports',COALESCE(performance_snapshot->'reports','[]')||$4::jsonb) WHERE run_id=$1")
                .bind(run).bind(json!([worker_row])).bind(json!(bins)).bind(json!(reports)).execute(&mut *tx).await?;
        }
        let ids: Vec<String> = valid.iter().map(ToString::to_string).collect();
        sqlx::query(&format!("DELETE FROM {table} WHERE run_id=$1 AND worker_id=$2 AND id<=$3 AND (metrics->>'task_id'=ANY($4) OR metrics->>'task_id' IS NULL)"))
            .bind(run).bind(worker).bind(head).bind(ids).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM task_performance_legacy WHERE run_id=$1 AND role=$2 AND worker_id=$3 AND head_id=$4")
            .bind(run).bind(role).bind(worker).bind(head).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    if !publishers.is_empty() {
        for role in ["evaluator", "sampler_aggregator"] {
            let table = format!("{role}_performance_history");
            let remains: bool =
                sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table})"))
                    .fetch_one(pool)
                    .await?;
            if !remains {
                sqlx::query(&format!("TRUNCATE {table}"))
                    .execute(pool)
                    .await?;
            }
        }
    }
    Ok(())
}
