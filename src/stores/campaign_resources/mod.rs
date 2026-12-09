//! Rebuildable, incremental campaign reductions. Producers write independent
//! dirty records; only readers/reducers serialize on a campaign resource lock.
use crate::performance::Combine;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) mod diagnostics;
pub(crate) mod observables;
pub(crate) mod performance;
pub(crate) mod recent;
pub(crate) mod results;
pub(crate) mod source;

pub(crate) use super::performance::{decode, encode};
const VERSION: i32 = 9;
const ROOT: i16 = 8; // Sixteen-way tree over nonnegative 32-bit run IDs.

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct Settings {
    pub task_id: i64,
    pub run_id: i32,
    pub measurement: Value,
    pub defined_children: i32,
    pub state: String,
}
pub(crate) async fn settings(
    pool: &PgPool,
    run: i32,
    task: i64,
) -> Result<Option<Settings>, sqlx::Error> {
    sqlx::query_as("SELECT s.*,t.state FROM campaign_resource_settings s JOIN run_tasks t ON t.id=s.task_id WHERE s.task_id=$1 AND s.run_id=$2")
        .bind(task).bind(run).fetch_optional(pool).await
}

pub(crate) trait Resource:
    Default + Clone + Serialize + DeserializeOwned + Combine + Send
{
    const KIND: &'static str;
    fn leaf(
        connection: &mut PgConnection,
        settings: &Settings,
        child: i32,
    ) -> impl std::future::Future<Output = Result<Option<Self>, sqlx::Error>> + Send;
}

pub(crate) struct Reduced<T> {
    pub value: T,
    pub settings: Settings,
    pub revision: String,
    pub refreshed: usize,
    notices: Vec<(String, i64)>,
}

pub(crate) async fn load<T: Resource>(
    pool: &PgPool,
    settings: &Settings,
) -> Result<Reduced<T>, sqlx::Error> {
    for attempt in 0..4 {
        match load_once::<T>(pool, settings).await {
            Err(ref e)
                if attempt < 3
                    && matches!(
                        e.as_database_error().and_then(|e| e.code()).as_deref(),
                        Some("40001" | "40P01")
                    ) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(10 * (attempt + 1))).await;
            }
            result => return result,
        }
    }
    unreachable!()
}

async fn load_once<T: Resource>(
    pool: &PgPool,
    given: &Settings,
) -> Result<Reduced<T>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let reduced = load_in::<T>(&mut tx, given).await?;
    tx.commit().await?;
    acknowledge(pool, given.task_id, T::KIND, &reduced).await;
    Ok(reduced)
}

pub(crate) async fn load_in<T: Resource>(
    conn: &mut PgConnection,
    given: &Settings,
) -> Result<Reduced<T>, sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,$2))")
        .bind(T::KIND)
        .bind(given.task_id)
        .execute(&mut *conn)
        .await?;
    // Reload the small settings row in this snapshot, including coefficient edits.
    let settings:Settings=sqlx::query_as("SELECT s.*,t.state FROM campaign_resource_settings s JOIN run_tasks t ON t.id=s.task_id WHERE s.task_id=$1")
        .bind(given.task_id).fetch_one(&mut *conn).await?;
    let head: Option<(i32, String)> = sqlx::query_as(
        "SELECT version,revision::text FROM campaign_resource_heads WHERE task_id=$1 AND kind=$2",
    )
    .bind(settings.task_id)
    .bind(T::KIND)
    .fetch_optional(&mut *conn)
    .await?;
    let rebuilding = head.as_ref().is_none_or(|h| h.0 != VERSION);
    if rebuilding {
        sqlx::query("DELETE FROM campaign_resource_nodes WHERE task_id=$1 AND kind=$2")
            .bind(settings.task_id)
            .bind(T::KIND)
            .execute(&mut *conn)
            .await?;
    }
    let notices:Vec<(String,i32,i64)>=sqlx::query_as("SELECT source,child_run_id,revision FROM campaign_resource_dirty WHERE task_id=$1 AND kind=$2 ORDER BY child_run_id,source")
        .bind(settings.task_id).bind(T::KIND).fetch_all(&mut *conn).await?;
    let mut changed: BTreeSet<i32> = notices.iter().map(|n| n.1).collect();
    if rebuilding {
        let children: Vec<i32> = sqlx::query_scalar(
            "SELECT id FROM runs WHERE parent_task_id=$1 AND spawn_kind='integration_campaign'",
        )
        .bind(settings.task_id)
        .fetch_all(&mut *conn)
        .await?;
        changed.extend(children);
    }
    let refreshed = changed.len();
    if rebuilding || !changed.is_empty() {
        let mut leaves = Vec::new();
        for child in &changed {
            if let Some(value) = T::leaf(&mut *conn, &settings, *child).await? {
                leaves.push(json!({"bucket":child,"payload":value}));
            } else {
                sqlx::query("DELETE FROM campaign_resource_nodes WHERE task_id=$1 AND kind=$2 AND level=0 AND bucket=$3")
                    .bind(settings.task_id).bind(T::KIND).bind(i64::from(*child)).execute(&mut *conn).await?;
            }
        }
        save(&mut *conn, settings.task_id, T::KIND, 0, leaves).await?;
        let mut affected: BTreeSet<i64> = changed.iter().map(|r| i64::from(*r)).collect();
        for level in 1..=ROOT {
            affected = affected.into_iter().map(|r| r / 16).collect();
            if affected.is_empty() {
                affected.insert(0);
            }
            let keys: Vec<i64> = affected.iter().copied().collect();
            let rows:Vec<(i64,Value)>=sqlx::query_as("SELECT n.bucket,n.payload FROM unnest($4::bigint[]) p(bucket) JOIN campaign_resource_nodes n ON n.task_id=$1 AND n.kind=$2 AND n.level=$3 AND n.bucket BETWEEN p.bucket*16 AND p.bucket*16+15 ORDER BY n.bucket")
                .bind(settings.task_id).bind(T::KIND).bind(level-1).bind(&keys).fetch_all(&mut *conn).await?;
            let mut parents: BTreeMap<i64, T> =
                keys.into_iter().map(|k| (k, T::default())).collect();
            for (key, value) in rows {
                parents
                    .get_mut(&(key / 16))
                    .unwrap()
                    .combine(&decode::<T>(value)?);
            }
            save(
                &mut *conn,
                settings.task_id,
                T::KIND,
                level,
                parents
                    .into_iter()
                    .map(|(bucket, payload)| json!({"bucket":bucket,"payload":payload}))
                    .collect(),
            )
            .await?;
        }
        sqlx::query("INSERT INTO campaign_resource_heads(task_id,kind,version) VALUES($1,$2,$3) ON CONFLICT(task_id,kind) DO UPDATE SET version=EXCLUDED.version,revision=gen_random_uuid()")
            .bind(settings.task_id).bind(T::KIND).bind(VERSION).execute(&mut *conn).await?;
    }
    let revision: String = sqlx::query_scalar(
        "SELECT revision::text FROM campaign_resource_heads WHERE task_id=$1 AND kind=$2",
    )
    .bind(settings.task_id)
    .bind(T::KIND)
    .fetch_one(&mut *conn)
    .await?;
    let value:Option<Value>=sqlx::query_scalar("SELECT payload FROM campaign_resource_nodes WHERE task_id=$1 AND kind=$2 AND level=$3 AND bucket=0")
        .bind(settings.task_id).bind(T::KIND).bind(ROOT).fetch_optional(&mut *conn).await?;
    let value = value.map(decode).transpose()?.unwrap_or_default();
    Ok(Reduced {
        value,
        settings,
        revision,
        refreshed,
        notices: notices
            .into_iter()
            .map(|(source, _, revision)| (source, revision))
            .collect(),
    })
}

/// Acknowledge after the cache commit in READ COMMITTED. Worker publications
/// never wait on a long cold reduction, and newer notices survive. A crash in
/// this gap only repeats an idempotent contribution replacement.
pub(crate) async fn acknowledge<T>(pool: &PgPool, task: i64, kind: &str, reduced: &Reduced<T>) {
    if reduced.notices.is_empty() {
        return;
    }
    let expected: Vec<Value> = reduced
        .notices
        .iter()
        .map(|(source, revision)| json!({"source":source,"revision":revision}))
        .collect();
    let result=sqlx::query("DELETE FROM campaign_resource_dirty d USING jsonb_to_recordset($3) e(source text,revision bigint) WHERE d.task_id=$1 AND d.kind=$2 AND d.source=e.source AND d.revision=e.revision")
        .bind(task).bind(kind).bind(json!(expected)).execute(pool).await;
    if let Err(error) = result {
        tracing::warn!(%error,task,kind,"campaign resource notices will be replayed");
    }
}

async fn save(
    conn: &mut PgConnection,
    task: i64,
    kind: &str,
    level: i16,
    rows: Vec<Value>,
) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut start = 0;
    while start < rows.len() {
        let mut end = start;
        let mut bytes = 0;
        while end < rows.len() && end - start < 64 {
            let size = serde_json::to_vec(&rows[end])
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
                .len();
            if end > start && bytes + size > 8 * 1024 * 1024 {
                break;
            }
            bytes += size;
            end += 1;
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "INSERT INTO campaign_resource_nodes(task_id,kind,level,bucket,payload) ",
        );
        query.push_values(&rows[start..end], |mut row, value| {
            row.push_bind(task)
                .push_bind(kind)
                .push_bind(level)
                .push_bind(value["bucket"].as_i64().expect("internal bucket"))
                .push_bind(&value["payload"]);
        });
        query
            .push(" ON CONFLICT(task_id,kind,level,bucket) DO UPDATE SET payload=EXCLUDED.payload");
        query.build().execute(&mut *conn).await?;
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
