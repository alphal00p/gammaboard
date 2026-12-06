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
    let decoded = if value.get("kind").is_some() {
        AccumulatorState::from_json(&value)
    } else if value.get("estimate").is_some() {
        AccumulatorState::from_gammaloop_persistent_json(&value)
    } else {
        AccumulatorState::from_vector_persistent_json(&value)
    };
    decoded
        .ok()
        .filter(|a| a.sample_count() > 0)
        .map(|a| (a, known))
}
pub(crate) async fn load(
    conn: &mut PgConnection,
    settings: &Settings,
    run: i32,
    diagnostics_only: bool,
) -> Result<Option<ChildSource>, sqlx::Error> {
    let row:Option<(String,f64,Value,Value,Option<Value>)>=sqlx::query_as("SELECT r.spawn_label,d.coefficient,r.point_spec,COALESCE(r.integration_params->'evaluator','null'),CASE WHEN $3 THEN gammaboard_diagnostic_value(r.current_observable) ELSE r.current_observable END FROM runs r JOIN campaign_resource_definitions d ON d.task_id=r.parent_task_id AND d.label=r.spawn_label WHERE r.id=$1 AND r.parent_task_id=$2 AND r.spawn_kind='integration_campaign'")
        .bind(run).bind(settings.task_id).bind(diagnostics_only).fetch_optional(&mut *conn).await?;
    let Some((label, coefficient, domain, mut evaluator, current)) = row else {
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
        let stage:Option<(i64,Value,Option<Value>)>=sqlx::query_as("SELECT id,CASE WHEN $3 THEN gammaboard_diagnostic_value(observable_state) ELSE observable_state END,evaluator FROM run_stage_snapshots WHERE run_id=$1 AND task_id=$2 AND observable_state IS NOT NULL ORDER BY id DESC LIMIT 1")
            .bind(run).bind(task.id).bind(diagnostics_only).fetch_optional(&mut *conn).await?;
        let value = if task.state == RunTaskState::Active && task.nr_completed_samples > 0 {
            current
                .clone()
                .and_then(accumulator)
                .map(|(a, known)| (a, None, known))
        } else {
            let saved:Option<(i64,Value)>=sqlx::query_as("SELECT id,CASE WHEN $3 THEN gammaboard_diagnostic_value(persisted_observable) ELSE persisted_observable END FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2 ORDER BY id DESC LIMIT 1")
                .bind(run).bind(task.id).bind(diagnostics_only).fetch_optional(&mut *conn).await?;
            let saved = saved.and_then(|(id, v)| {
                accumulator(v).map(|(a, known)| (a, Some(format!("output:{id}")), known))
            });
            let stage_value = stage.as_ref().and_then(|(id, v, _)| {
                accumulator(v.clone()).map(|(a, known)| (a, Some(id.to_string()), known))
            });
            match (saved, stage_value) {
                (Some(a), Some(b)) => Some(if a.0.sample_count() > b.0.sample_count() {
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
