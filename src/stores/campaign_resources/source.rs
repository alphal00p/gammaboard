//! Resolve one changed child's last usable publication in the reducer snapshot.
use super::*;
use crate::core::{ResultSourceRef, RunTask, RunTaskSpec, RunTaskState};
use crate::evaluation::AccumulatorState;

pub(crate) struct ChildSource {
    pub run: i32,
    pub label: String,
    pub coefficient: f64,
    pub task: Option<RunTask>,
    pub state: RunTaskState,
    pub failure: Option<String>,
    pub final_ready: bool,
    pub work_samples: i64,
    pub accumulator: Option<AccumulatorState>,
    pub source: Option<ResultSourceRef>,
    pub rate: Option<f64>,
    pub domain: Value,
    pub evaluator: Value,
    pub has_diagnostics: bool,
}
pub(crate) fn accumulator(value: Value) -> Option<(AccumulatorState, bool)> {
    let known =
        value.get("diagnostics").is_some() || value.pointer("/pooled/diagnostics").is_some();
    let decoded = AccumulatorState::from_json(&value);
    decoded
        .ok()
        .filter(|a| a.sample_count() > 0)
        .map(|a| (a, known))
}
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Estimates = 0,
    Diagnostics = 1,
}

pub(crate) async fn load_exact(
    conn: &mut PgConnection,
    source: &ResultSourceRef,
) -> Result<Option<AccumulatorState>, sqlx::Error> {
    let Some(id) = source.snapshot_id.as_deref() else {
        return Ok(None);
    };
    let value: Option<Value> = if let Some(id) = id.strip_prefix("output:") {
        sqlx::query_scalar("SELECT read_publication(persisted_observable) FROM persisted_observable_snapshots WHERE id=$1 AND run_id=$2 AND task_id=$3")
            .bind(id.parse::<i64>().map_err(|e| sqlx::Error::Protocol(e.to_string()))?).bind(source.run_id).bind(source.task_id)
            .fetch_optional(&mut *conn).await?
    } else {
        sqlx::query_scalar("SELECT read_publication(observable_state) FROM run_stage_snapshots WHERE id=$1 AND run_id=$2 AND task_id=$3")
            .bind(id.parse::<i64>().map_err(|e| sqlx::Error::Protocol(e.to_string()))?).bind(source.run_id).bind(source.task_id)
            .fetch_optional(&mut *conn).await?.flatten()
    };
    value
        .map(|payload| {
            let state = AccumulatorState::from_json(&payload)
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            state
                .validate_values()
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            Ok(state)
        })
        .transpose()
}

pub(crate) async fn load(
    conn: &mut PgConnection,
    settings: &Settings,
    run: i32,
    kind: Kind,
) -> Result<Option<ChildSource>, sqlx::Error> {
    let row: Option<(String,f64,Value,Value)> = sqlx::query_as("SELECT r.spawn_label,d.coefficient,r.point_spec,COALESCE(r.integration_params->'evaluator','null') FROM runs r JOIN campaign_resource_definitions d ON d.task_id=r.parent_task_id AND d.label=r.spawn_label WHERE r.id=$1 AND r.parent_task_id=$2 AND r.spawn_kind='integration_campaign'")
        .bind(run).bind(settings.task_id).fetch_optional(&mut *conn).await?;
    let Some((label, coefficient, domain, mut evaluator)) = row else {
        return Ok(None);
    };
    let tasks = crate::stores::queries::list_leaf_tasks(&mut *conn, run).await?;
    let publishing: Vec<_> = tasks
        .iter()
        .filter(|t| {
            matches!(
                t.task,
                RunTaskSpec::Sample {
                    publish_result: true,
                    ..
                }
            )
        })
        .collect();
    let last = publishing.last().copied();
    let failed = tasks.iter().find(|t| t.state == RunTaskState::Failed);
    let state = if failed.is_some() {
        RunTaskState::Failed
    } else if !tasks.is_empty() && tasks.iter().all(|t| t.state == RunTaskState::Completed) {
        RunTaskState::Completed
    } else {
        RunTaskState::Active
    };
    let failure = failed.map(|t| {
        format!(
            "child task '{}' failed{}",
            t.name,
            t.failure_reason
                .as_ref()
                .map(|s| format!(": {s}"))
                .unwrap_or_default()
        )
    });
    let mut selected = None;
    for task in publishing
        .iter()
        .rev()
        .filter(|t| t.state != RunTaskState::Pending)
    {
        let stage:Option<(i64,Value,Option<Value>)>=sqlx::query_as("SELECT id,CASE $3 WHEN 0 THEN COALESCE(gammaboard_plot_observable(observable_state),read_publication(observable_state)) WHEN 1 THEN COALESCE(gammaboard_diagnostic_value(observable_state),read_publication(observable_state)) ELSE read_publication(observable_state) END,evaluator FROM run_stage_snapshots WHERE run_id=$1 AND task_id=$2 AND observable_state IS NOT NULL ORDER BY id DESC LIMIT 1")
            .bind(run).bind(task.id).bind(kind as i32).fetch_optional(&mut *conn).await?;
        let value = {
            let saved:Option<(i64,Value)>=sqlx::query_as("SELECT id,CASE $3 WHEN 0 THEN COALESCE(plot_observable,read_publication(persisted_observable)) WHEN 1 THEN COALESCE(gammaboard_diagnostic_value(persisted_observable),read_publication(persisted_observable)) ELSE read_publication(persisted_observable) END FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2 ORDER BY id DESC LIMIT 1")
                .bind(run).bind(task.id).bind(kind as i32).fetch_optional(&mut *conn).await?;
            let saved = saved.and_then(|(id, v)| {
                accumulator(v).map(|(a, known)| (a, Some(format!("output:{id}")), known))
            });
            let stage_value = stage.as_ref().and_then(|(id, v, _)| {
                accumulator(v.clone()).map(|(a, known)| (a, Some(id.to_string()), known))
            });
            match (saved, stage_value) {
                (Some(a), Some(b)) => Some(if a.0.sample_count() >= b.0.sample_count() {
                    a
                } else {
                    b
                }),
                (a, b) => a.or(b),
            }
        };
        if let Some((a, snapshot_id, known)) = value {
            if let Some((_, _, Some(config))) = stage {
                evaluator = config;
            } else if let Some(config) = encode(&task.task)?.pointer("/evaluator/config") {
                evaluator = config.clone();
            }
            let source = ResultSourceRef {
                run_id: run,
                task_id: task.id,
                snapshot_id,
                sample_count: a.sample_count(),
            };
            selected = Some(((*task).clone(), a, source, known));
            break;
        }
    }
    let ready = selected.as_ref().is_some_and(|(t, a, _, _)| {
        last.is_some_and(|l| {
            l.id == t.id
                && l.nr_completed_samples > 1
                && matches!(l.state, RunTaskState::Active | RunTaskState::Completed)
        }) && a.sample_count() > 1
    });
    let (task, accumulator, source, has_diagnostics) = match selected {
        Some((t, a, s, known)) => (Some(t), Some(a), Some(s), known),
        None => (
            last.cloned(),
            None,
            last.map(|t| ResultSourceRef {
                run_id: run,
                task_id: t.id,
                snapshot_id: None,
                sample_count: t.nr_completed_samples,
            }),
            false,
        ),
    };
    let rate:Option<f64>=sqlx::query_scalar("SELECT (state#>>'{previous,metrics,completed_samples_per_second}')::double precision FROM task_performance_workers WHERE run_id=$1 AND role='sampler_aggregator' ORDER BY last_at DESC LIMIT 1")
        .bind(run).fetch_optional(&mut *conn).await?.flatten();
    Ok(Some(ChildSource {
        run,
        label,
        coefficient,
        task,
        state,
        failure,
        final_ready: ready,
        work_samples: tasks.iter().map(|t| t.nr_completed_samples).sum(),
        accumulator,
        source,
        rate: rate.filter(|r| r.is_finite() && *r > 0.),
        domain,
        evaluator,
        has_diagnostics,
    }))
}
