//! Views of already-published, bounded task performance. No history rebuilding
//! or raw full-run scans are allowed on the HTTP path.
use super::{Kind, Metadata, Scope, VERSION, revision};
use crate::performance::{
    Bucket, Combine, Measurements, WINDOW_MS, baseline, namespace, same_stream,
};
use crate::server::performance_panels::{
    graphs::Graphs,
    history::{History, RangeQuery},
};
use crate::{PgStore, api::ApiError, core::StoreError};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet};

#[derive(sqlx::FromRow)]
struct Source {
    task_id: i64,
    run_id: i32,
    role: String,
    worker_id: String,
    revision: i64,
    first_at: DateTime<Utc>,
    last_at: DateTime<Utc>,
    generation: i64,
}
type StateKey = (i64, String, String);
#[derive(serde::Deserialize)]
struct ViewState {
    format: u32,
    level: u32,
    first: i64,
    last: i64,
    all: Measurements,
    #[serde(default, with = "crate::performance::traffic::storage")]
    traffic: crate::performance::traffic::Ledger,
}

fn db(e: sqlx::Error) -> ApiError {
    StoreError::from(e).into()
}

pub(in crate::server) async fn resolve_task(
    store: &PgStore,
    run: i32,
    requested: Option<i64>,
) -> Result<Option<i64>, ApiError> {
    if let Some(task) = requested {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_tasks WHERE run_id=$1 AND id=$2)")
                .bind(run)
                .bind(task)
                .fetch_one(store.pool())
                .await
                .map_err(db)?;
        if !exists {
            return Err(ApiError::NotFound(format!("task {task} in run {run}")));
        }
        return Ok(Some(task));
    }
    sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id=$1 ORDER BY (state='active') DESC,EXISTS(SELECT 1 FROM task_performance_workers w WHERE w.task_id=run_tasks.id) DESC,sequence_nr DESC LIMIT 1")
        .bind(run).fetch_optional(store.pool()).await.map_err(db)
}

pub(in crate::server) async fn load(
    store: &PgStore,
    ids: &[i32],
    range: &RangeQuery,
    graphs: bool,
    campaign: bool,
) -> Result<History, ApiError> {
    Ok(views(
        store,
        ids,
        range,
        ViewOptions {
            graphs,
            campaign,
            full: false,
        },
    )
    .await?
    .0)
}

#[derive(Clone, Copy)]
struct ViewOptions {
    graphs: bool,
    campaign: bool,
    full: bool,
}

/// Selected and lifetime campaign measurements share one source snapshot.
#[cfg(test)]
pub(in crate::server) async fn campaign_view(
    store: &PgStore,
    ids: &[i32],
    range: &RangeQuery,
) -> Result<(History, Option<History>), ApiError> {
    views(
        store,
        ids,
        range,
        ViewOptions {
            graphs: false,
            campaign: true,
            full: true,
        },
    )
    .await
}

async fn views(
    store: &PgStore,
    ids: &[i32],
    range: &RangeQuery,
    options: ViewOptions,
) -> Result<(History, Option<History>), ApiError> {
    let ViewOptions {
        graphs,
        campaign,
        full: include_full,
    } = options;
    range.validate()?;
    let task = if campaign {
        None
    } else if let Some(run) = ids.first() {
        resolve_task(store, *run, range.task_id).await?
    } else {
        None
    };
    let mut tx = store.pool().begin().await.map_err(db)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let sources:Vec<Source>=sqlx::query_as("SELECT w.task_id,w.run_id,w.role,w.worker_id,w.revision,w.first_at,w.last_at,t.performance_generation AS generation FROM task_performance_workers w JOIN run_tasks t ON t.id=w.task_id WHERE w.run_id=ANY($1) AND ($2::bigint IS NULL OR w.task_id=$2) ORDER BY w.task_id,w.role,w.worker_id")
        .bind(ids).bind(task).fetch_all(&mut *tx).await.map_err(db)?;
    let first = sources.iter().map(|s| s.first_at.timestamp_millis()).min();
    let last = sources.iter().map(|s| s.last_at.timestamp_millis()).max();
    let bounds = first.zip(last).map(|(a, b)| [a, b.max(a + 1)]);
    let summary: Option<Value> = if let Some(task) = task {
        sqlx::query_scalar("SELECT jsonb_build_array(t.name,r.name,t.state,t.nr_completed_samples,t.nr_produced_samples,task_cpu_seconds(t.id,t.cpu_seconds)) FROM run_tasks t JOIN runs r ON r.id=t.run_id WHERE t.id=$1")
            .bind(task).fetch_optional(&mut *tx).await.map_err(db)?
    } else {
        None
    };
    let live = summary
        .as_ref()
        .is_some_and(|v| v[2] == "active" || v[2] == "pending");
    let stamp = revision(&(
        VERSION,
        graphs,
        &range.node_name,
        &range.view,
        &summary,
        task,
        ids,
        range.window_seconds,
        range.start_ms,
        range.end_ms,
        sources
            .iter()
            .map(|s| (s.task_id, &s.role, &s.worker_id, s.generation, s.revision))
            .collect::<Vec<_>>(),
    ));
    let metadata = Metadata {
        kind: Kind::Performance,
        version: VERSION,
        revision: stamp,
        scope: if let (false, Some(task), Some(run)) = (campaign, task, ids.first()) {
            Scope::Task {
                run_id: *run,
                task_id: task.to_string(),
            }
        } else {
            Scope::Children {
                run_ids: ids.to_vec(),
            }
        },
        recorded_until_ms: last,
        poll_after_ms: live.then_some(super::polling::PERFORMANCE_MS),
        sources: if campaign {
            ids.len()
        } else {
            usize::from(task.is_some())
        },
        published_sources: sources
            .iter()
            .map(|s| s.run_id)
            .collect::<BTreeSet<_>>()
            .len(),
    };
    let unchanged = range.if_revision.as_deref() == Some(&metadata.revision);
    let Some(bounds) = bounds else {
        return Ok((
            History {
                bounds: None,
                selection: None,
                graphs: Graphs::new([0., 1.]),
                resource: Some(metadata),
                not_modified: unchanged,
                resolution_ms: None,
            },
            None,
        ));
    };
    let end = range.end_ms.unwrap_or(bounds[1]).min(bounds[1]);
    let start = range
        .start_ms
        .unwrap_or_else(|| {
            range
                .window_seconds
                .map_or(bounds[0], |s| end - (s * 1000.).round().max(1.) as i64)
        })
        .max(bounds[0]);
    if start >= end {
        return Err(ApiError::BadRequest(
            "selected range does not overlap recorded task history".into(),
        ));
    }
    if unchanged {
        return Ok((
            History {
                bounds: Some(bounds),
                selection: Some([start, end]),
                graphs: Graphs::new([start as f64, end as f64]),
                resource: Some(metadata),
                not_modified: true,
                resolution_ms: None,
            },
            None,
        ));
    }
    let task_ids: Vec<i64> = sources
        .iter()
        .map(|s| s.task_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows:Vec<(i64,String,String,Value)>=sqlx::query_as("SELECT task_id,role,worker_id,state-'previous' FROM task_performance_workers WHERE task_id=ANY($1)")
        .bind(task_ids).fetch_all(&mut *tx).await.map_err(db)?;
    let states: BTreeMap<StateKey, ViewState> = rows
        .into_iter()
        .map(|(task, role, worker, value)| Ok(((task, role, worker), super::decode(value)?)))
        .collect::<Result<_, ApiError>>()?;
    if states
        .values()
        .any(|s| s.format != crate::performance::FORMAT)
    {
        return Err(ApiError::Internal(
            "unsupported durable performance format".into(),
        ));
    }
    let (value, resolution) = read(
        &mut tx,
        &sources,
        &states,
        [start, end],
        graphs,
        campaign,
        range.start_ms.is_none() && range.window_seconds.is_none(),
    )
    .await?;
    let full = if include_full && [start, end] != bounds {
        let (value, resolution) =
            read(&mut tx, &sources, &states, bounds, graphs, campaign, true).await?;
        Some(History {
            bounds: Some(bounds),
            selection: Some(bounds),
            graphs: value,
            resource: None,
            not_modified: false,
            resolution_ms: resolution,
        })
    } else {
        None
    };
    tx.commit().await.map_err(db)?;
    Ok((
        History {
            bounds: Some(bounds),
            selection: Some([start, end]),
            graphs: value,
            resource: Some(metadata),
            not_modified: false,
            resolution_ms: resolution,
        },
        full,
    ))
}

type Inputs = BTreeMap<StateKey, Vec<Value>>;

/// Two indexed batched reads replace one round trip per publisher. Boundary
/// reports remain included for exact clipping of retained windows.
async fn inputs(
    tx: &mut Transaction<'_, Postgres>,
    sources: &[Source],
    states: &BTreeMap<StateKey, ViewState>,
    range: [i64; 2],
    graphs: bool,
) -> Result<(Inputs, Inputs), ApiError> {
    let mut recent = Vec::new();
    let mut compact = Vec::new();
    for s in sources {
        if s.last_at.timestamp_millis() < range[0] || s.first_at.timestamp_millis() > range[1] {
            continue;
        }
        let state = &states[&(s.task_id, s.role.clone(), s.worker_id.clone())];
        let full = range[0] <= state.first && range[1] >= state.last;
        if full && !graphs {
            continue;
        }
        let step = crate::performance::width(state.level);
        let entry = json!({"task_id":s.task_id,"role":s.role,"worker_id":s.worker_id,
            "first_bucket":range[0].div_euclid(step),"last_bucket":range[1].div_euclid(step)});
        if !full && range[0] >= state.last - WINDOW_MS {
            recent.push(entry);
        } else {
            compact.push(entry);
        }
    }
    let mut reports = Inputs::new();
    let mut bins = Inputs::new();
    type Row = (i64, String, String, Value);
    if !recent.is_empty() {
        let rows: Vec<Row> = sqlx::query_as(r#"
            SELECT w.task_id,w.role,w.worker_id,r.report
            FROM jsonb_to_recordset($1) AS w(task_id bigint,role text,worker_id text)
            CROSS JOIN LATERAL (
                (SELECT report,created_at,id FROM task_performance_reports
                 WHERE task_id=w.task_id AND role=w.role AND worker_id=w.worker_id AND created_at BETWEEN $2 AND $3)
                UNION ALL
                (SELECT report,created_at,id FROM task_performance_reports
                 WHERE task_id=w.task_id AND role=w.role AND worker_id=w.worker_id AND created_at<$2 ORDER BY created_at DESC,id DESC LIMIT 1)
                UNION ALL
                (SELECT report,created_at,id FROM task_performance_reports
                 WHERE task_id=w.task_id AND role=w.role AND worker_id=w.worker_id AND created_at>$3 ORDER BY created_at,id LIMIT 1)
            ) r ORDER BY w.task_id,w.role,w.worker_id,r.created_at,r.id
        "#).bind(json!(recent)).bind(DateTime::from_timestamp_millis(range[0]))
            .bind(DateTime::from_timestamp_millis(range[1])).fetch_all(&mut **tx).await.map_err(db)?;
        for (task, role, worker, row) in rows {
            reports.entry((task, role, worker)).or_default().push(row);
        }
    }
    if !compact.is_empty() {
        let rows: Vec<Row> = sqlx::query_as(r#"
            SELECT w.task_id,w.role,w.worker_id,b.payload
            FROM jsonb_to_recordset($1) AS w(task_id bigint,role text,worker_id text,first_bucket bigint,last_bucket bigint)
            JOIN task_performance_bins b ON b.task_id=w.task_id AND b.role=w.role AND b.worker_id=w.worker_id
                AND b.bucket BETWEEN w.first_bucket AND w.last_bucket
            ORDER BY w.task_id,w.role,w.worker_id,b.bucket
        "#).bind(json!(compact)).fetch_all(&mut **tx).await.map_err(db)?;
        for (task, role, worker, row) in rows {
            bins.entry((task, role, worker)).or_default().push(row);
        }
    }
    Ok((reports, bins))
}

async fn read(
    tx: &mut Transaction<'_, Postgres>,
    sources: &[Source],
    states: &BTreeMap<StateKey, ViewState>,
    range: [i64; 2],
    graphs: bool,
    campaign: bool,
    all_traffic: bool,
) -> Result<(Graphs, Option<i64>), ApiError> {
    let reduction = || {
        if graphs {
            Graphs::new([range[0] as f64, range[1] as f64])
        } else {
            Graphs::measurements_only([range[0] as f64, range[1] as f64])
        }
    };
    let mut result = reduction();
    let (mut recent, mut compact) = inputs(tx, sources, states, range, graphs).await?;
    let mut resolution = None;
    let mut exact = Measurements::default();
    for source in sources {
        let state = &states[&(
            source.task_id,
            source.role.clone(),
            source.worker_id.clone(),
        )];
        if state.traffic.last.is_some() {
            let name = if campaign {
                format!("{}:{}", source.run_id, source.worker_id)
            } else {
                source.worker_id.clone()
            };
            let key = (source.role == "evaluator", name);
            exact
                .traffic
                .entry(key)
                .or_default()
                .combine(&state.traffic.view(if all_traffic {
                    [i64::MIN, i64::MAX]
                } else {
                    range
                }));
            if graphs {
                for segment in state.traffic.segments(range) {
                    result.observe_traffic(&segment, source.role == "evaluator");
                }
            }
        }
        if source.last_at.timestamp_millis() < range[0]
            || source.first_at.timestamp_millis() > range[1]
        {
            continue;
        }
        let full = range[0] <= state.first && range[1] >= state.last;
        if full {
            let mut all = state.all.clone();
            if campaign {
                namespace(&mut all, source.run_id);
            }
            exact.combine(&all);
            if !graphs {
                continue;
            }
        }
        let evaluator = source.role == "evaluator";
        if !full && range[0] >= state.last - WINDOW_MS {
            let rows = recent
                .remove(&(
                    source.task_id,
                    source.role.clone(),
                    source.worker_id.clone(),
                ))
                .unwrap_or_default();
            let mut local = reduction();
            let mut previous = None;
            for mut row in rows {
                if campaign {
                    row["worker_id"] = json!(format!("{}:{}", source.run_id, source.worker_id));
                }
                if previous.as_ref().is_none_or(|old| !same_stream(old, &row))
                    && let Some(base) = baseline(&row)
                {
                    local.observe(base, evaluator);
                }
                local.observe(row.clone(), evaluator);
                previous = Some(row);
            }
            exact.combine(&local.measurements);
            result.merge_graphs(local);
        } else {
            let rows = compact
                .remove(&(
                    source.task_id,
                    source.role.clone(),
                    source.worker_id.clone(),
                ))
                .unwrap_or_default();
            let step = crate::performance::width(state.level);
            resolution = Some(resolution.map_or(step, |v: i64| v.max(step)));
            let name = if campaign {
                format!("{}:{}", source.run_id, source.worker_id)
            } else {
                source.worker_id.clone()
            };
            for raw in rows {
                let bucket: Bucket = super::decode(raw)?;
                let Some(bucket) = bucket.clipped(range[0], range[1]) else {
                    continue;
                };
                if !full {
                    exact.observe_coarse(&bucket, &name, evaluator);
                }
                if graphs {
                    result.observe_compact(
                        &bucket,
                        &format!("{}:{}:{}", source.task_id, source.role, source.worker_id),
                    );
                }
            }
        }
    }
    if campaign {
        exact.campaign_rate((range[1] - range[0]) as f64 / 1000.);
    }
    result.measurements = exact;
    Ok((result, resolution))
}

pub(in crate::server) async fn graph_view(
    store: &PgStore,
    run: i32,
    range: &RangeQuery,
) -> Result<Value, ApiError> {
    let (detail, full) = views(
        store,
        &[run],
        range,
        ViewOptions {
            graphs: true,
            campaign: false,
            full: range.context,
        },
    )
    .await?;
    if detail.not_modified {
        return detail.response();
    }
    let poll_after_ms = detail.resource.as_ref().and_then(|r| r.poll_after_ms);
    let resource = super::encode(&detail.resource)?;
    if range.context {
        if let Some(full) = full {
            Ok(
                json!({"full":full.response()?,"detail":detail.response()?,"resource":resource,"poll_after_ms":poll_after_ms}),
            )
        } else {
            Ok(
                json!({"full":detail.response()?,"detail":null,"resource":resource,"poll_after_ms":poll_after_ms}),
            )
        }
    } else {
        detail.response()
    }
}

pub(in crate::server) struct CampaignMirror {
    pub settings: crate::stores::campaign_resources::Settings,
    pub totals: crate::stores::campaign_resources::performance::Performance,
    pub selected: Value,
    pub selection: Option<[i64; 2]>,
    pub revision: String,
    pub resolution: Option<i64>,
    pub refreshed: usize,
}

pub(in crate::server) async fn campaign_mirror(
    store: &PgStore,
    settings: &crate::stores::campaign_resources::Settings,
    range: &RangeQuery,
) -> Result<CampaignMirror, ApiError> {
    range.validate()?;
    for attempt in 0..4 {
        match campaign_mirror_once(store, settings, range).await {
            Err(ref e)
                if attempt < 3
                    && matches!(
                        e.as_database_error().and_then(|e| e.code()).as_deref(),
                        Some("40001" | "40P01")
                    ) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(10 * (attempt + 1))).await;
            }
            result => return result.map_err(db),
        }
    }
    unreachable!()
}
async fn campaign_mirror_once(
    store: &PgStore,
    settings: &crate::stores::campaign_resources::Settings,
    range: &RangeQuery,
) -> Result<CampaignMirror, sqlx::Error> {
    use crate::stores::campaign_resources::{self, performance::Performance};
    let mut tx = store.pool().begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let reduced = campaign_resources::load_in::<Performance>(&mut tx, settings).await?;
    let totals = &reduced.value;
    let bounds = totals
        .first
        .zip(totals.last)
        .map(|(a, b)| [a, b.max(a + 1)]);
    let mut selection = None;
    let mut resolution = None;
    let mut selected = totals.measurement(bounds);
    if let Some([first, last]) = bounds {
        let end = range.end_ms.unwrap_or(last).min(last);
        let start = range
            .start_ms
            .unwrap_or_else(|| {
                range
                    .window_seconds
                    .map_or(first, |s| end - (s * 1000.).round().max(1.) as i64)
            })
            .max(first);
        if start < end {
            selection = Some([start, end]);
            if [start, end] != [first, last] || range.start_ms.is_some() {
                if range.start_ms.is_none() && end == last && start >= last - WINDOW_MS {
                    selected = totals.recent.summary(start, end);
                    let mut traffic =
                        totals.measurement(Some([start, end]))["database_traffic"].clone();
                    if let Some(roles) = traffic["roles"].as_array_mut() {
                        for role in roles {
                            let i = usize::from(role["role"] != "evaluator");
                            role["selected"] = selected["database_traffic_selected"][i].clone();
                            role["seconds"] = json!((end - start) as f64 / 1000.);
                        }
                    }
                    selected["database_traffic"] = traffic;
                } else {
                    let sources:Vec<Source>=sqlx::query_as("SELECT w.task_id,w.run_id,w.role,w.worker_id,w.revision,w.first_at,w.last_at,t.performance_generation AS generation FROM task_performance_workers w JOIN run_tasks t ON t.id=w.task_id WHERE w.campaign_task_id=$1 AND w.last_at>=$2 AND w.first_at<=$3 ORDER BY w.task_id,w.role,w.worker_id")
                        .bind(settings.task_id).bind(DateTime::from_timestamp_millis(start)).bind(DateTime::from_timestamp_millis(end)).fetch_all(&mut *tx).await?;
                    let ids: Vec<i64> = sources
                        .iter()
                        .map(|s| s.task_id)
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    let rows:Vec<(i64,String,String,Value)>=sqlx::query_as("SELECT task_id,role,worker_id,state-'previous' FROM task_performance_workers WHERE task_id=ANY($1)").bind(ids).fetch_all(&mut *tx).await?;
                    let states: BTreeMap<StateKey, ViewState> = rows
                        .into_iter()
                        .map(|(task, role, worker, value)| {
                            Ok(((task, role, worker), campaign_resources::decode(value)?))
                        })
                        .collect::<Result<_, sqlx::Error>>()?;
                    let (graphs, step) =
                        read(&mut tx, &sources, &states, [start, end], false, true, false)
                            .await
                            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
                    let history = History {
                        bounds: Some([first, last]),
                        selection,
                        graphs,
                        resource: None,
                        not_modified: false,
                        resolution_ms: None,
                    };
                    selected = history.campaign_measurements();
                    resolution = step;
                }
            }
        } else {
            selected = Performance::default().measurement(None);
        }
    }
    // Resource usage has its own end point after recovery and can include
    // initialization before scientific timing begins. Keep scientific rates intact.
    if let (Some(seconds), Some([first, last])) = (range.window_seconds, totals.traffic_bounds) {
        let start = (last - (seconds * 1000.).round().max(1.) as i64).max(first);
        let recent = totals.recent.summary(start, last);
        let mut traffic = totals.measurement(bounds)["database_traffic"].clone();
        if let Some(roles) = traffic["roles"].as_array_mut() {
            for role in roles {
                let i = usize::from(role["role"] != "evaluator");
                role["selected"] = recent["database_traffic_selected"][i].clone();
                role["seconds"] = json!((last - start) as f64 / 1000.);
            }
        }
        selected["database_traffic"] = traffic;
    }
    // Historical source reads can omit inactive workers. Lifetime role totals
    // still come from the complete cached campaign reduction.
    let viewed = selected["database_traffic"].clone();
    let mut traffic = totals.measurement(bounds)["database_traffic"].clone();
    if let Some(roles) = traffic["roles"].as_array_mut() {
        for role in roles {
            let found = viewed["roles"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["role"] == role["role"]));
            role["selected"] = found.map_or_else(
                || json!(crate::performance::traffic::Stats::default()),
                |row| row["selected"].clone(),
            );
            role["seconds"] = found.map_or_else(
                || json!(selection.map_or(0., |[a, b]| (b - a) as f64 / 1000.)),
                |row| row["seconds"].clone(),
            );
        }
    }
    traffic["workers"] = viewed["workers"]
        .as_array()
        .map_or(json!([]), |rows| json!(rows));
    selected["database_traffic"] = traffic;
    selected
        .as_object_mut()
        .unwrap()
        .remove("database_traffic_selected");
    tx.commit().await?;
    campaign_resources::acknowledge(store.pool(), settings.task_id, "performance", &reduced).await;
    Ok(CampaignMirror {
        settings: reduced.settings,
        totals: reduced.value,
        selected,
        selection,
        revision: reduced.revision,
        resolution,
        refreshed: reduced.refreshed,
    })
}
