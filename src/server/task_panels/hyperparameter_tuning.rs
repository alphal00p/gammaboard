use super::controller::{child_table_payload, progress_projector};
use super::controller_output::measurement_sample_count;
use super::{TaskPanelContext, TaskPanelProjector, panel_projector};
use crate::core::HyperparameterTrialOutput;
use crate::server::panels::{
    PanelHistoryMode, PanelKind, PanelWidth, PlotPoint, PlotSeries, key_value, key_value_panel,
    multi_timeseries_panel, panel_spec, sized_panel_spec, table_panel_with_payload_and_options,
};
use serde_json::Value as JsonValue;
use std::collections::BTreeSet;
const TUNING_PROGRESS_PANEL_ID: &str = "tuning_progress";
const TUNING_BEST_PANEL_ID: &str = "tuning_best";
const TUNING_OBJECTIVE_PANEL_ID: &str = "tuning_objective";
const TUNING_TRIALS_PANEL_ID: &str = "tuning_trials";

pub(super) fn projectors() -> Vec<TaskPanelProjector> {
    vec![
        tuning_progress_projector(),
        tuning_best_projector(),
        tuning_objective_projector(),
        tuning_trials_projector(),
    ]
}

fn tuning_progress_projector() -> TaskPanelProjector {
    progress_projector(
        TUNING_PROGRESS_PANEL_ID,
        "Tuning Progress",
        |output| {
            output
                .hyperparameter_tuning()
                .map(|output| output.completed_trials as f64)
        },
        |output| {
            output
                .hyperparameter_tuning()
                .map(|output| output.total_trials as f64)
        },
        "trials",
        |ctx| tuning_total_trials(ctx).map(|value| value as f64),
    )
}

fn tuning_best_projector() -> TaskPanelProjector {
    panel_projector(
        panel_spec(
            TUNING_BEST_PANEL_ID,
            "Best Result",
            PanelKind::KeyValue,
            PanelHistoryMode::None,
        ),
        |ctx| {
            let trials = tuning_trials(ctx);
            let Some(best) = best_trial(trials, tuning_mode(ctx)) else {
                return Ok(Some(key_value_panel(
                    TUNING_BEST_PANEL_ID,
                    vec![key_value("status", "Status", "No completed trials yet")],
                )));
            };
            let mut entries = vec![
                key_value("trial", "Trial", best.index),
                key_value("objective", "Objective", best.objective_value),
                key_value("uncertainty", "Uncertainty", best.objective_uncertainty),
                key_value(
                    "estimator",
                    "Estimator",
                    serde_json::json!(best.objective_estimator),
                ),
                key_value("samples", "Samples", objective_sample_count(best)),
            ];
            if let Some(pooled) = &best.objective_pooled {
                entries.push(key_value("pooled_mean", "Pooled mean", pooled.mean));
                entries.push(key_value("pooled_error", "Pooled error", pooled.error));
            }
            for name in tuning_parameter_names(ctx, trials) {
                let value = best
                    .parameters
                    .get(&name)
                    .cloned()
                    .unwrap_or(JsonValue::Null);
                entries.push(key_value(&format!("parameter_{name}"), &name, value));
            }
            Ok(Some(key_value_panel(TUNING_BEST_PANEL_ID, entries)))
        },
        |_ctx| Ok(None),
    )
}

fn tuning_objective_projector() -> TaskPanelProjector {
    panel_projector(
        sized_panel_spec(
            TUNING_OBJECTIVE_PANEL_ID,
            "Objective History",
            PanelKind::MultiTimeseries,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        |ctx| {
            let objective_points = tuning_trials(ctx)
                .iter()
                .filter_map(trial_to_plot_point)
                .collect::<Vec<_>>();
            let best_points = best_so_far_points(&objective_points, tuning_mode(ctx));
            Ok(Some(multi_timeseries_panel(
                TUNING_OBJECTIVE_PANEL_ID,
                vec![
                    PlotSeries {
                        id: "objective".to_string(),
                        label: "Objective".to_string(),
                        color: None,
                        smooth: None,
                        points: objective_points,
                    },
                    PlotSeries {
                        id: "best_so_far".to_string(),
                        label: "Best so far".to_string(),
                        color: Some("#0f766e".to_string()),
                        smooth: None,
                        points: best_points,
                    },
                ],
            )))
        },
        |_ctx| Ok(None),
    )
}

fn tuning_trials_projector() -> TaskPanelProjector {
    panel_projector(
        sized_panel_spec(
            TUNING_TRIALS_PANEL_ID,
            "Tuning Trials",
            PanelKind::Table,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        |ctx| {
            let trials = tuning_trials(ctx);
            let parameter_names = tuning_parameter_names(ctx, trials);
            let show_failure = trials
                .iter()
                .any(|trial| trial.child.failure_reason.is_some());
            let mut columns = vec![
                "index".to_string(),
                "status".to_string(),
                "run".to_string(),
                "objective".to_string(),
                "uncertainty".to_string(),
                "samples".to_string(),
            ];
            columns.extend(parameter_names.iter().cloned());
            columns.extend([
                "estimator".into(),
                "pooled_mean".into(),
                "pooled_error".into(),
            ]);
            if show_failure {
                columns.push("failure".to_string());
            }
            let rows = trials
                .iter()
                .map(|trial| trial_to_table_row(trial, &parameter_names, show_failure))
                .collect::<Vec<_>>();
            let payload =
                child_table_payload(&rows, tuning_table_objective_column(), Default::default());

            let visible_column_indices = (0..columns.len()).filter(|index| *index != 2).collect();
            Ok(Some(table_panel_with_payload_and_options(
                TUNING_TRIALS_PANEL_ID,
                columns,
                rows,
                Some(payload),
                crate::server::panels::TableStateOptions {
                    visible_column_indices,
                    row_keys: None,
                },
            )))
        },
        |_ctx| Ok(None),
    )
}

fn tuning_table_objective_column() -> usize {
    3
}

fn tuning_total_trials(ctx: &TaskPanelContext<'_>) -> Option<u64> {
    ctx.task
        .controller_output
        .as_ref()
        .and_then(crate::core::ControllerTaskOutput::hyperparameter_tuning)
        .map(|output| output.total_trials as u64)
        .or_else(|| {
            ctx.task
                .task
                .nr_expected_samples()
                .and_then(|count| u64::try_from(count).ok())
        })
}

fn tuning_mode(ctx: &TaskPanelContext<'_>) -> crate::core::MeasurementMode {
    match &ctx.task.task {
        crate::core::RunTaskSpec::HyperparameterTuning { objective, .. } => {
            objective.measurement.mode
        }
        _ => crate::core::MeasurementMode::Minimize,
    }
}

fn tuning_trials<'a>(ctx: &'a TaskPanelContext<'_>) -> &'a [HyperparameterTrialOutput] {
    ctx.task
        .controller_output
        .as_ref()
        .and_then(crate::core::ControllerTaskOutput::hyperparameter_tuning)
        .map(|output| output.trials.as_slice())
        .unwrap_or_default()
}

fn tuning_parameter_names(
    ctx: &TaskPanelContext<'_>,
    trials: &[HyperparameterTrialOutput],
) -> Vec<String> {
    let mut names = match &ctx.task.task {
        crate::core::RunTaskSpec::HyperparameterTuning { parameters, .. } => {
            parameters.keys().cloned().collect::<BTreeSet<_>>()
        }
        _ => BTreeSet::new(),
    };
    for trial in trials {
        if let Some(parameters) = trial.parameters.as_object() {
            names.extend(parameters.keys().cloned());
        }
    }
    names.into_iter().collect()
}

fn best_trial(
    trials: &[HyperparameterTrialOutput],
    mode: crate::core::MeasurementMode,
) -> Option<&HyperparameterTrialOutput> {
    trials
        .iter()
        .filter_map(|trial| trial.objective_value.map(|value| (trial, value)))
        .min_by(|(_, left), (_, right)| {
            let ordering = left.total_cmp(right);
            match mode {
                crate::core::MeasurementMode::Minimize => ordering,
                crate::core::MeasurementMode::Maximize => ordering.reverse(),
            }
        })
        .map(|(trial, _)| trial)
}

fn trial_to_plot_point(trial: &HyperparameterTrialOutput) -> Option<PlotPoint> {
    let x = trial.index as f64;
    let y = trial.objective_value?;
    let uncertainty = trial.objective_uncertainty;
    Some(PlotPoint {
        x,
        y,
        estimator: trial.objective_estimator,
        pooled: trial.objective_pooled.clone(),
        error: uncertainty,
        y_min: uncertainty.map(|error| y - error),
        y_max: uncertainty.map(|error| y + error),
        ..Default::default()
    })
}

fn best_so_far_points(points: &[PlotPoint], mode: crate::core::MeasurementMode) -> Vec<PlotPoint> {
    let mut best: Option<&PlotPoint> = None;
    let mut best_points = Vec::with_capacity(points.len());
    for point in points {
        let is_better = best
            .map(|current| match mode {
                crate::core::MeasurementMode::Minimize => point.y < current.y,
                crate::core::MeasurementMode::Maximize => point.y > current.y,
            })
            .unwrap_or(true);
        if is_better {
            best = Some(point);
        }
        let Some(best) = best else {
            continue;
        };
        best_points.push(PlotPoint {
            x: point.x,
            y: best.y,
            estimator: best.estimator,
            pooled: best.pooled.clone(),
            ..Default::default()
        });
    }
    best_points
}

fn trial_to_table_row(
    trial: &HyperparameterTrialOutput,
    parameter_names: &[String],
    include_failure: bool,
) -> Vec<JsonValue> {
    let mut row = vec![
        serde_json::json!(trial.index),
        serde_json::json!(trial.child.status),
        serde_json::json!(trial.child.child_run_id),
        serde_json::json!(trial.objective_value),
        serde_json::json!(trial.objective_uncertainty),
        objective_sample_count(trial),
    ];
    let parameters = trial.parameters.as_object();
    row.extend(parameter_names.iter().map(|name| {
        parameters
            .and_then(|values| values.get(name))
            .cloned()
            .unwrap_or(JsonValue::Null)
    }));
    row.extend([
        serde_json::json!(trial.objective_estimator),
        serde_json::json!(trial.objective_pooled.as_ref().map(|b| b.mean)),
        serde_json::json!(trial.objective_pooled.as_ref().and_then(|b| b.error)),
    ]);
    if include_failure {
        row.push(serde_json::json!(trial.child.failure_reason));
    }
    row
}

fn objective_sample_count(trial: &HyperparameterTrialOutput) -> JsonValue {
    measurement_sample_count(&trial.child).map_or(JsonValue::Null, |value| serde_json::json!(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        HyperparameterTuningCategoricalDomain, HyperparameterTuningFloatDomain,
        HyperparameterTuningOptimizerSpec, HyperparameterTuningParameterDomain, MeasurementMode,
        MeasurementSpec, RunTask, RunTaskInput, RunTaskSpec, RunTaskState, canonical_task_toml,
    };
    use crate::server::panels::PanelState;
    use chrono::Utc;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn tuning_task(controller_output: Option<JsonValue>) -> RunTask {
        let task = RunTaskSpec::HyperparameterTuning {
            optimizer: HyperparameterTuningOptimizerSpec::RandomSearch(
                serde_json::from_value(json!({ "max_trials": 3, "seed": 1 })).unwrap(),
            ),
            objective: MeasurementSpec {
                measurement: crate::TaskMeasurementSpec {
                    mode: MeasurementMode::Minimize,
                    ..Default::default()
                },
                ..MeasurementSpec::default()
            },
            parameters: BTreeMap::from([
                (
                    "center".to_string(),
                    HyperparameterTuningParameterDomain::Float(HyperparameterTuningFloatDomain {
                        min: 0.0,
                        max: 1.0,
                    }),
                ),
                (
                    "scale".to_string(),
                    HyperparameterTuningParameterDomain::Categorical(
                        HyperparameterTuningCategoricalDomain {
                            source: crate::core::ParameterValueSourceSpec::Values(vec![
                                toml::Value::Float(1.0),
                            ]),
                        },
                    ),
                ),
            ]),
            child: crate::core::tasks::ChildRunTemplate {
                run: crate::core::tasks::ChildRunSource::Inline("name = \"trial\"".into()),
                replacements: Default::default(),
            },
            max_concurrent_trials: 1,
        };
        RunTask {
            performance_generation: 0,
            id: 1,
            run_id: 1,
            name: "tune".to_string(),
            sequence_nr: 1,
            task: task.clone(),
            spawned_from_snapshot_id: None,
            state: RunTaskState::Active,
            nr_produced_samples: 0,
            nr_completed_samples: 0,
            nr_produced_samples_including_children: 0,
            nr_completed_samples_including_children: 0,
            cpu_seconds: 0.0,
            cpu_seconds_including_children: 0.0,
            failure_reason: None,
            started_at: None,
            completed_at: None,
            failed_at: None,
            created_at: Utc::now(),
            task_toml: canonical_task_toml(&RunTaskInput {
                name: Some("tune".to_string()),
                task,
            })
            .expect("task toml"),
            measurement_output: None,
            controller_output: controller_output.map(|output| {
                serde_json::from_value(output).expect("typed tuning controller output")
            }),
        }
    }

    fn panel_ctx<'a>(task: &'a RunTask) -> TaskPanelContext<'a> {
        TaskPanelContext {
            task,
            source: super::super::TaskPanelCurrentSource::Empty,
            panel_state: &JsonValue::Null,
            run_target: None,
            run_target_error: None,
            completed_samples_per_second: None,
            eta_seconds: None,
            sampler_engine_diagnostics: None,
        }
    }

    #[test]
    fn tuning_objective_panel_includes_best_so_far_series() {
        let task = tuning_task(Some(json!({
            "completed_trials": 3,
            "running_trials": 0,
            "failed_trials": 0,
            "total_trials": 3,
            "trials": [
                {"index": 0, "status": "completed", "objective_value": 3.0, "parameters": {"center": 0.1, "scale": 1.0}},
                {"index": 1, "status": "completed", "objective_value": 2.0, "parameters": {"center": 0.5, "scale": 1.0}},
                {"index": 2, "status": "completed", "objective_value": 2.5, "parameters": {"center": 0.8, "scale": 1.0}}
            ]
        })));
        let panel = tuning_objective_projector()
            .current(&panel_ctx(&task))
            .expect("projector")
            .expect("panel");
        let PanelState::MultiTimeseries { series, .. } = panel else {
            panic!("expected multi timeseries");
        };
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].id, "objective");
        assert_eq!(series[1].id, "best_so_far");
        assert_eq!(
            series[1]
                .points
                .iter()
                .map(|point| point.y)
                .collect::<Vec<_>>(),
            vec![3.0, 2.0, 2.0]
        );
    }

    #[test]
    fn tuning_table_expands_parameter_columns() {
        let task = tuning_task(Some(json!({
            "completed_trials": 1,
            "running_trials": 0,
            "failed_trials": 0,
            "total_trials": 1,
            "trials": [
                {
                    "index": 0,
                    "status": "completed",
                    "child_run_id": 11,
                    "objective_value": 1.25,
                    "objective_uncertainty": 0.1,
                    "parameters": {"center": 0.5, "scale": 1.0},
                    "measurement": {
                        "status": "completed",
                        "results": [{"name": "mean","estimator":"pooled","pooled":null, "value": 1.25, "uncertainty": 0.1, "sample_count": 4096}]
                    }
                }
            ]
        })));
        let panel = tuning_trials_projector()
            .current(&panel_ctx(&task))
            .expect("projector")
            .expect("panel");
        let PanelState::Table {
            columns,
            rows,
            payload,
            ..
        } = panel
        else {
            panic!("expected table");
        };
        assert!(columns.contains(&"center".to_string()));
        assert!(columns.contains(&"scale".to_string()));
        assert!(columns.contains(&"samples".to_string()));
        assert!(!columns.contains(&"failure".to_string()));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][5], json!(4096));
        let row_tones = payload
            .as_ref()
            .and_then(|payload| payload.get("row_tones"))
            .and_then(JsonValue::as_array)
            .expect("row tones");
        assert_eq!(row_tones, &vec![json!("min_max")]);
    }

    #[test]
    fn tuning_table_shows_failure_column_only_when_needed() {
        let task = tuning_task(Some(json!({
            "completed_trials": 0,
            "running_trials": 0,
            "failed_trials": 1,
            "total_trials": 1,
            "trials": [
                {
                    "index": 0,
                    "status": "failed",
                    "child_run_id": 11,
                    "parameters": {"center": 0.5, "scale": 1.0},
                    "failure_reason": "measurement failed"
                }
            ]
        })));
        let panel = tuning_trials_projector()
            .current(&panel_ctx(&task))
            .expect("projector")
            .expect("panel");
        let PanelState::Table { columns, rows, .. } = panel else {
            panic!("expected table");
        };
        assert_eq!(columns.last().map(String::as_str), Some("failure"));
        assert_eq!(
            rows[0].last().cloned().unwrap_or(JsonValue::Null),
            json!("measurement failed")
        );
    }

    #[test]
    fn tuning_best_panel_summarizes_best_trial() {
        let task = tuning_task(Some(json!({
            "completed_trials": 2,
            "running_trials": 0,
            "failed_trials": 0,
            "total_trials": 2,
            "trials": [
                {"index": 0, "status": "completed", "child_run_id": 11, "objective_value": 3.0, "parameters": {"center": 0.1, "scale": 1.0}},
                {
                    "index": 1,
                    "status": "completed",
                    "child_run_id": 12,
                    "objective_value": 2.0,
                    "objective_uncertainty": 0.2,
                    "parameters": {"center": 0.5, "scale": 1.0},
                    "measurement": {
                        "status": "completed",
                        "results": [{"name": "mean","estimator":"pooled","pooled":null, "value": 2.0, "uncertainty": 0.2, "sample_count": 200}]
                    }
                }
            ]
        })));
        let panel = tuning_best_projector()
            .current(&panel_ctx(&task))
            .expect("projector")
            .expect("panel");
        let PanelState::KeyValue { entries, .. } = panel else {
            panic!("expected key-value panel");
        };
        let entries_by_key = entries
            .iter()
            .map(|entry| (entry.key.as_str(), entry.value.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(entries_by_key.get("trial"), Some(&json!(1)));
        assert_eq!(entries_by_key.get("objective"), Some(&json!(2.0)));
        assert_eq!(entries_by_key.get("samples"), Some(&json!(200)));
        assert_eq!(entries_by_key.get("parameter_center"), Some(&json!(0.5)));
    }
}
