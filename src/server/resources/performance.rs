//! Views of the bounded task series. Every read is an aggregation over at most
//! 600 stored bins per role (2-second bins for the last five minutes), plus the
//! task's worker accumulators. Campaigns add their folded inactive children to
//! the series of children that are still live.
use super::{Kind, Metadata, Scope, VERSION, revision};
use crate::performance::{
    WINDOW_MS,
    series::{self, Bin},
    width,
};
use crate::server::performance_panels::{
    graphs::Graphs,
    history::{History, RangeQuery, View, WorkerRow},
};
use crate::{PgStore, api::ApiError, core::StoreError};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};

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
    sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id=$1 ORDER BY (state='active') DESC,EXISTS(SELECT 1 FROM task_performance_series s WHERE s.task_id=run_tasks.id) DESC,sequence_nr DESC LIMIT 1")
        .bind(run).fetch_optional(store.pool()).await.map_err(db)
}

/// The stored bins one view reads: a task's, or a campaign's folded children
/// together with its live ones.
#[derive(Clone, Copy)]
pub(in crate::server) enum Owner {
    Task(i64),
    Campaign(i64),
}
impl Owner {
    fn id(self) -> i64 {
        match self {
            Self::Task(id) | Self::Campaign(id) => id,
        }
    }
    /// A `(role,start_ms,from_ms,to_ms,v)` row source for bins of `tier`
    /// (`recent` or `bins`); `$1` is the owner.
    fn source(self, tier: &str) -> String {
        match self {
            Self::Task(_) => format!(
                "(SELECT role,start_ms,from_ms,to_ms,v FROM task_performance_{tier} WHERE task_id=$1)"
            ),
            Self::Campaign(_) => format!(
                "(SELECT role,start_ms,from_ms,to_ms,v FROM campaign_performance_{tier} WHERE task_id=$1
                  UNION ALL SELECT b.role,b.start_ms,b.from_ms,b.to_ms,b.v FROM task_performance_{tier} b
                  JOIN task_performance_series s ON s.task_id=b.task_id WHERE s.campaign_task_id=$1 AND NOT s.folded)"
            ),
        }
    }
    /// `(level, first_ms, last_ms, revision)` of every series the view combines.
    fn series(self) -> &'static str {
        match self {
            Self::Task(_) => {
                "SELECT level,first_ms,last_ms,revision FROM task_performance_series WHERE task_id=$1"
            }
            Self::Campaign(_) => {
                "SELECT level,first_ms,last_ms,revision FROM campaign_performance_series WHERE task_id=$1
                 UNION ALL SELECT level,first_ms,last_ms,revision FROM task_performance_series WHERE campaign_task_id=$1 AND NOT folded"
            }
        }
    }
}

/// Bounds, finest common history width and a change stamp of an owner's series.
struct Extent {
    bounds: Option<[i64; 2]>,
    width: i64,
    revision: (i64, i64),
}

async fn extent(tx: &mut Transaction<'_, Postgres>, owner: Owner) -> Result<Extent, sqlx::Error> {
    let rows: Vec<(i32, i64, i64, i64)> = sqlx::query_as(owner.series())
        .bind(owner.id())
        .fetch_all(&mut **tx)
        .await?;
    let first = rows.iter().map(|r| r.1).min();
    let last = rows.iter().map(|r| r.2).max();
    Ok(Extent {
        bounds: first.zip(last).map(|(a, b)| [a, b.max(a + 1)]),
        width: width(rows.iter().map(|r| r.0.max(0) as u32).max().unwrap_or(0)),
        revision: (rows.len() as i64, rows.iter().map(|r| r.3).sum()),
    })
}

fn tier(selection: [i64; 2], bounds: [i64; 2]) -> &'static str {
    if selection[0] >= bounds[1] - WINDOW_MS {
        "recent"
    } else {
        "bins"
    }
}

fn role(name: &str) -> usize {
    usize::from(name != "evaluator")
}

/// Per-role sums over `range`, a bin crossing an edge taking its uniform share.
async fn sums(
    tx: &mut Transaction<'_, Postgres>,
    owner: Owner,
    tier: &str,
    range: Option<[i64; 2]>,
) -> Result<[Vec<f64>; 2], sqlx::Error> {
    let [a, b] = range.unwrap_or([i64::MIN, i64::MAX]);
    let rows: Vec<(String, Vec<f64>)> = sqlx::query_as(&format!(
        "SELECT role,perf_sum(perf_scale(v,(LEAST(to_ms,$3)-GREATEST(from_ms,$2))::double precision/GREATEST(to_ms-from_ms,1)))
         FROM {} x WHERE to_ms>$2 AND from_ms<$3 GROUP BY role",
        owner.source(tier)
    ))
    .bind(owner.id())
    .bind(a)
    .bind(b)
    .fetch_all(&mut **tx)
    .await?;
    let mut out: [Vec<f64>; 2] = Default::default();
    for (name, v) in rows {
        out[role(&name)] = v;
    }
    Ok(out)
}

/// Stored bins overlapping `range`, graph slots only, in time order.
async fn bins(
    tx: &mut Transaction<'_, Postgres>,
    owner: Owner,
    tier: &str,
    range: [i64; 2],
) -> Result<Vec<Bin>, sqlx::Error> {
    let rows: Vec<(String, i64, i64, Vec<f64>)> = sqlx::query_as(&format!(
        "SELECT role,from_ms,to_ms,v[1:{}] FROM {} x WHERE to_ms>$2 AND from_ms<$3 ORDER BY start_ms,role",
        series::GRAPH_LEN,
        owner.source(tier)
    ))
    .bind(owner.id())
    .bind(range[0])
    .bind(range[1])
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, from, to, v)| Bin {
            evaluator: role(&name) == 0,
            from,
            to,
            v,
        })
        .collect())
}

/// Selected and lifetime sums of an owner's series, with reporting counts.
async fn view(
    tx: &mut Transaction<'_, Postgres>,
    owner: Owner,
    selection: [i64; 2],
    bounds: [i64; 2],
) -> Result<View, sqlx::Error> {
    let lifetime = match owner {
        // Bins apportion each report across bin edges in floating point, so
        // re-summing them need not return integer counters (samples, payload
        // bytes) exactly. Worker accumulators add every accepted report whole.
        Owner::Task(task) => {
            let rows: Vec<(String, Vec<f64>)> = sqlx::query_as(
                "SELECT role,perf_sum(total) FROM task_performance_workers WHERE task_id=$1 GROUP BY role",
            )
            .bind(task)
            .fetch_all(&mut **tx)
            .await?;
            let mut out: [Vec<f64>; 2] = Default::default();
            for (name, v) in rows {
                out[role(&name)] = v;
            }
            out
        }
        Owner::Campaign(_) => sums(tx, owner, "bins", None).await?,
    };
    let selected = if selection == bounds {
        lifetime.clone()
    } else {
        sums(tx, owner, tier(selection, bounds), Some(selection)).await?
    };
    let (start, end) = (
        DateTime::<Utc>::from_timestamp_millis(selection[0]),
        DateTime::<Utc>::from_timestamp_millis(selection[1]),
    );
    let mut view = View {
        selected,
        lifetime,
        ..Default::default()
    };
    match owner {
        Owner::Task(task) => {
            #[derive(sqlx::FromRow)]
            struct Worker {
                role: String,
                name: String,
                reporting: bool,
                total: Vec<f64>,
                recent: Vec<f64>,
            }
            let rows: Vec<Worker> = sqlx::query_as(
                "SELECT role,worker_id AS name,COALESCE(last_at>=$2 AND first_at<=$3,false) AS reporting,total,recent
                 FROM task_performance_workers WHERE task_id=$1 ORDER BY role,worker_id",
            )
            .bind(task)
            .bind(start)
            .bind(end)
            .fetch_all(&mut **tx)
            .await?;
            for w in rows {
                view.reporting[role(&w.role)] += usize::from(w.reporting);
                view.workers.push(WorkerRow {
                    evaluator: role(&w.role) == 0,
                    name: w.name,
                    total: w.total,
                    recent: w.recent,
                });
            }
        }
        Owner::Campaign(task) => {
            let counts: Vec<(String, i64)> = sqlx::query_as(
                "SELECT role,count(*) FROM task_performance_workers WHERE campaign_task_id=$1 AND last_at>=$2 AND first_at<=$3 GROUP BY role",
            )
            .bind(task)
            .bind(start)
            .bind(end)
            .fetch_all(&mut **tx)
            .await?;
            for (name, n) in counts {
                view.reporting[role(&name)] = n as usize;
            }
            let children: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT run_id) FROM task_performance_series WHERE campaign_task_id=$1 AND last_ms>=$2 AND first_ms<=$3",
            )
            .bind(task)
            .bind(selection[0])
            .bind(selection[1])
            .fetch_one(&mut **tx)
            .await?;
            view.reporting_children = children as usize;
        }
    }
    Ok(view)
}

async fn read_only(store: &PgStore) -> Result<Transaction<'static, Postgres>, ApiError> {
    let mut tx = store.pool().begin().await.map_err(db)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    Ok(tx)
}

/// Overview and diagnostics data of one task: sums only, no graph bins.
pub(in crate::server) async fn load(
    store: &PgStore,
    run: i32,
    range: &RangeQuery,
) -> Result<History, ApiError> {
    Ok(task_views(store, run, range, false, false).await?.0)
}

async fn task_views(
    store: &PgStore,
    run: i32,
    range: &RangeQuery,
    graphs: bool,
    context: bool,
) -> Result<(History, Option<History>), ApiError> {
    range.validate()?;
    let task = resolve_task(store, run, range.task_id).await?;
    let mut tx = read_only(store).await?;
    let extent = match task {
        Some(task) => extent(&mut tx, Owner::Task(task)).await.map_err(db)?,
        None => Extent {
            bounds: None,
            width: width(0),
            revision: (0, 0),
        },
    };
    let summary: Option<Value> = if let Some(task) = task {
        sqlx::query_scalar("SELECT jsonb_build_array(t.name,r.name,t.state,t.nr_completed_samples,t.nr_produced_samples,task_cpu_seconds(t.id,t.cpu_seconds),t.performance_generation) FROM run_tasks t JOIN runs r ON r.id=t.run_id WHERE t.id=$1")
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
        context,
        &range.node_name,
        &range.view,
        &summary,
        task,
        run,
        range.window_seconds,
        range.start_ms,
        range.end_ms,
        extent.revision,
    ));
    let metadata = Metadata {
        kind: Kind::Performance,
        version: VERSION,
        revision: stamp,
        scope: match task {
            Some(task) => Scope::Task {
                run_id: run,
                task_id: task.to_string(),
            },
            None => Scope::Children { run_ids: vec![run] },
        },
        recorded_until_ms: extent.bounds.map(|b| b[1]),
        poll_after_ms: live.then_some(super::polling::PERFORMANCE_MS),
        sources: usize::from(task.is_some()),
        published_sources: usize::from(extent.bounds.is_some()),
    };
    let unchanged = range.if_revision.as_deref() == Some(&metadata.revision);
    let (Some(task), Some(bounds)) = (task, extent.bounds) else {
        return Ok((
            History {
                bounds: None,
                selection: None,
                graphs: Graphs::new([0, 1], Vec::new()),
                view: View::default(),
                resource: Some(metadata),
                not_modified: unchanged,
                resolution_ms: None,
            },
            None,
        ));
    };
    let selection = range.selection(bounds)?;
    let owner = Owner::Task(task);
    let tier = tier(selection, bounds);
    let resolution = if tier == "recent" {
        width(0)
    } else {
        extent.width
    };
    if unchanged {
        return Ok((
            History {
                bounds: Some(bounds),
                selection: Some(selection),
                graphs: Graphs::new(selection, Vec::new()),
                view: View::default(),
                resource: Some(metadata),
                not_modified: true,
                resolution_ms: Some(resolution),
            },
            None,
        ));
    }
    let (view, graph) = if graphs {
        (
            View::default(),
            bins(&mut tx, owner, tier, selection).await.map_err(db)?,
        )
    } else {
        (
            self::view(&mut tx, owner, selection, bounds)
                .await
                .map_err(db)?,
            Vec::new(),
        )
    };
    let full = if context && selection != bounds {
        Some(History {
            bounds: Some(bounds),
            selection: Some(bounds),
            graphs: Graphs::new(
                bounds,
                self::bins(&mut tx, owner, "bins", bounds)
                    .await
                    .map_err(db)?,
            ),
            view: View::default(),
            resource: None,
            not_modified: false,
            resolution_ms: Some(extent.width),
        })
    } else {
        None
    };
    tx.commit().await.map_err(db)?;
    Ok((
        History {
            bounds: Some(bounds),
            selection: Some(selection),
            graphs: Graphs::new(selection, graph),
            view,
            resource: Some(metadata),
            not_modified: false,
            resolution_ms: Some(resolution),
        },
        full,
    ))
}

pub(in crate::server) async fn graph_view(
    store: &PgStore,
    run: i32,
    range: &RangeQuery,
) -> Result<Value, ApiError> {
    let (detail, full) = task_views(store, run, range, true, range.context).await?;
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

/// Campaign performance: lifetime and selected sums, and child counters.
pub(in crate::server) struct CampaignView {
    pub bounds: Option<[i64; 2]>,
    pub selection: Option<[i64; 2]>,
    pub selected: Value,
    pub totals: Value,
    pub counters: Value,
    pub revision: String,
    pub resolution: Option<i64>,
}

/// The JSON summary of one campaign selection.
pub(in crate::server) fn summary(
    view: &View,
    selection: Option<[i64; 2]>,
    lifetime: bool,
) -> Value {
    let sums = if lifetime {
        &view.lifetime
    } else {
        &view.selected
    };
    let seconds = selection.map_or(0., |[a, b]| (b - a) as f64 / 1000.);
    let accepted = series::get(&sums[1], series::SAMPLES);
    let busy = [series::busy(&sums[0]), series::busy(&sums[1])].concat();
    json!({"database_traffic":view.traffic(seconds,false),
        "rate":(seconds>0. && series::get(&sums[1],series::RATE_SECONDS)>0.).then(|| accepted/seconds),
        "busy":busy,
        "selection":selection,"worker_seconds":sums.iter().map(|v|series::worker_seconds(v)).sum::<f64>(),
        "reporting_workers":view.reporting.iter().sum::<usize>(),"reporting_children":view.reporting_children})
}

pub(in crate::server) async fn campaign_view(
    store: &PgStore,
    task: i64,
    range: &RangeQuery,
) -> Result<CampaignView, ApiError> {
    range.validate()?;
    let mut tx = read_only(store).await?;
    let owner = Owner::Campaign(task);
    let extent = extent(&mut tx, owner).await.map_err(db)?;
    let counters: Value = sqlx::query_scalar(r#"
        SELECT jsonb_build_object('children',count(*),'failed',count(*) FILTER(WHERE failed),'completed',count(*) FILTER(WHERE completed),
            'samples',COALESCE(sum(samples),0),'publishing_samples',COALESCE(sum(publishing_samples),0),'nonpublishing_samples',COALESCE(sum(nonpublishing_samples),0),
            'cpu',COALESCE(sum(cpu),0),'publishing_cpu',COALESCE(sum(publishing_cpu),0),
            'reporting',(SELECT count(DISTINCT run_id) FROM task_performance_series WHERE campaign_task_id=$1))
        FROM (SELECT r.nr_completed_samples AS samples,
                COALESCE(bool_or(t.state='failed'),false) AS failed,
                count(t.id)>0 AND COALESCE(bool_and(t.state='completed'),false) AS completed,
                sum(t.nr_completed_samples) FILTER(WHERE t.kind='sample' AND COALESCE((t.task->>'publish_result')::bool,true)) AS publishing_samples,
                sum(t.nr_completed_samples) FILTER(WHERE t.kind='sample' AND NOT COALESCE((t.task->>'publish_result')::bool,true)) AS nonpublishing_samples,
                sum(task_cpu_seconds(t.id,t.cpu_seconds)) AS cpu,
                sum(task_cpu_seconds(t.id,t.cpu_seconds)) FILTER(WHERE t.kind='sample' AND COALESCE((t.task->>'publish_result')::bool,true)) AS publishing_cpu
            FROM runs r LEFT JOIN run_tasks t ON t.run_id=r.id
            WHERE r.parent_task_id=$1 AND r.spawn_kind='integration_campaign' GROUP BY r.id) c
    "#).bind(task).fetch_one(&mut *tx).await.map_err(db)?;
    let stamp = revision(&(VERSION, extent.revision, &counters));
    let Some(bounds) = extent.bounds else {
        tx.commit().await.map_err(db)?;
        let view = View::default();
        return Ok(CampaignView {
            bounds: None,
            selection: None,
            selected: summary(&view, None, false),
            totals: summary(&view, None, true),
            counters,
            revision: stamp,
            resolution: None,
        });
    };
    let selection = range.selection(bounds)?;
    let view = view(&mut tx, owner, selection, bounds).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(CampaignView {
        bounds: Some(bounds),
        selection: Some(selection),
        selected: summary(&view, Some(selection), false),
        totals: summary(&view, Some(bounds), true),
        counters,
        revision: stamp,
        resolution: Some(if tier(selection, bounds) == "recent" {
            width(0)
        } else {
            extent.width
        }),
    })
}
