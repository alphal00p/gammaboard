//! Values of `plot_line` and `image` tasks on their parameter grid, for plotting.
//!
//! Stored rasters keep rows in evaluation order, which visits the grid in a
//! permuted order. This module returns them in grid order beside the exact
//! parameters and evaluated coordinates.
use crate::{
    PgStore,
    api::ApiError,
    core::{Linspace, RunReadStore, RunTask, RunTaskSpec, RunTaskState, RunTaskStore},
    evaluation::{AccumulatorState, FullVectorAccumulatorState},
    sampling::sampler_aggregator::canonical_raster_values,
};
use serde::Serialize;
use std::collections::BTreeMap;

/// Identifies the JSON layout of [`RasterExport`].
pub const RASTER_FORMAT: &str = "gammaboard-raster-v1";

/// One raster axis: the parameter values multiplying `direction`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RasterAxis {
    /// `t` for lines and the `u_vector` of planes, `s` for their `v_vector`.
    pub name: &'static str,
    pub direction: Vec<f64>,
    pub values: Vec<f64>,
}

impl RasterAxis {
    fn new(name: &'static str, direction: &[f64], linspace: &Linspace) -> Self {
        Self {
            name,
            direction: direction.to_vec(),
            values: linspace.values().collect(),
        }
    }
}

/// A raster in row-major order: entry `i` of [`Self::coordinates`] and of each
/// array in [`Self::values`] belongs to the same grid point.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RasterExport {
    pub format: &'static str,
    pub run_id: i32,
    /// A string, like every task ID in JSON, to survive binary64 readers.
    pub task_id: String,
    pub task_name: String,
    pub kind: &'static str,
    pub state: RunTaskState,
    pub failure_reason: Option<String>,
    /// Points with a value; the others are `null` in [`Self::values`].
    pub evaluated: usize,
    pub total: usize,
    pub complete: bool,
    /// The slice `offset + Σ axis.values[k] * axis.direction`, before any batch transform.
    pub offset: Vec<f64>,
    /// Discrete integrand indices shared by every point.
    pub discrete: Vec<i64>,
    /// Lengths of [`Self::axes`]: `[t]` for lines, `[s, t]` for planes.
    pub shape: Vec<usize>,
    /// In the order of [`Self::shape`]; the last axis varies fastest.
    pub axes: Vec<RasterAxis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinates: Option<Vec<Vec<f64>>>,
    /// Requested component order.
    pub components: Vec<String>,
    pub values: BTreeMap<String, Vec<Option<f64>>>,
}

/// Upper bound on total exported numeric entries (`points * (components + optional coords)`)
/// to prevent unbounded memory allocation on malformed or oversized raster exports.
const MAX_RASTER_EXPORT_ENTRIES: usize = 25_000_000;

impl RasterExport {
    /// Orders `rows` of a raster `task`, or an empty grid before its first result.
    /// Point coordinates repeat what the axes define, so large planes may omit them.
    ///
    /// # Errors
    /// Rejects tasks without raw raster output, oversized exports, and rows that do not fit the task.
    pub fn new(
        task: &RunTask,
        rows: Option<&FullVectorAccumulatorState>,
        with_coordinates: bool,
    ) -> Result<Self, ApiError> {
        let (accumulator, offset, discrete, shape): (_, _, _, Vec<usize>) = match &task.task {
            RunTaskSpec::PlotLine {
                geometry,
                accumulator,
                ..
            } => (
                accumulator,
                &geometry.offset,
                &geometry.discrete,
                vec![geometry.linspace.count],
            ),
            RunTaskSpec::Image {
                geometry,
                accumulator,
                ..
            } => (
                accumulator,
                &geometry.offset,
                &geometry.discrete,
                vec![geometry.v_linspace.count, geometry.u_linspace.count],
            ),
            other => {
                return Err(ApiError::BadRequest(format!(
                    "task '{}' is a {} task; raster export needs plot_line or image",
                    task.name,
                    other.kind_str()
                )));
            }
        };
        let components = accumulator.components();
        let width = components.len();
        let total = shape
            .iter()
            .try_fold(1usize, |acc, &dim| acc.checked_mul(dim))
            .ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "raster dimensions {:?} for task '{}' overflow point count",
                    shape, task.name
                ))
            })?;
        let per_point_entries =
            width.saturating_add(if with_coordinates { offset.len() } else { 0 });
        let total_entries = total.checked_mul(per_point_entries);
        if total_entries.is_none_or(|entries| entries > MAX_RASTER_EXPORT_ENTRIES) {
            return Err(ApiError::BadRequest(format!(
                "raster export for task '{}' ({total} points, {width} components{}) exceeds the {MAX_RASTER_EXPORT_ENTRIES}-entry limit{}",
                task.name,
                if with_coordinates {
                    format!(", {} coordinates/point", offset.len())
                } else {
                    String::new()
                },
                if with_coordinates {
                    "; retry with --omit-coordinates"
                } else {
                    ""
                }
            )));
        }
        let (axes, coordinates) = match &task.task {
            RunTaskSpec::PlotLine { geometry, .. } => (
                vec![RasterAxis::new(
                    "t",
                    &geometry.direction,
                    &geometry.linspace,
                )],
                with_coordinates.then(|| (0..total).map(|i| geometry.point_at(i)).collect()),
            ),
            RunTaskSpec::Image { geometry, .. } => (
                vec![
                    RasterAxis::new("s", &geometry.v_vector, &geometry.v_linspace),
                    RasterAxis::new("t", &geometry.u_vector, &geometry.u_linspace),
                ],
                with_coordinates.then(|| (0..total).map(|i| geometry.point_at(i)).collect()),
            ),
            _ => unreachable!("checked above"),
        };
        let flat = rows.map_or(&[][..], |rows| &rows.values_row_major);
        let evaluated = flat.len() / width;
        if rows.is_some_and(|rows| rows.components != components)
            || !flat.len().is_multiple_of(width)
            || evaluated > total
        {
            return Err(ApiError::Internal(format!(
                "stored values of task '{}' do not match its raster",
                task.name
            )));
        }
        let values = components
            .iter()
            .enumerate()
            .map(|(column, name)| {
                let column = flat.iter().skip(column).step_by(width).copied();
                (name.clone(), canonical_raster_values(column, total))
            })
            .collect();
        Ok(Self {
            format: RASTER_FORMAT,
            run_id: task.run_id,
            task_id: task.id.to_string(),
            task_name: task.name.clone(),
            kind: task.task.kind_str(),
            state: task.state,
            failure_reason: task.failure_reason.clone(),
            evaluated,
            total,
            complete: evaluated == total,
            offset: offset.clone(),
            discrete: discrete.clone(),
            shape,
            axes,
            coordinates,
            components,
            values,
        })
    }
}

/// Reads the most complete stored raster of a task: its published output, its
/// last checkpoint or, while it runs, the current accumulator.
///
/// # Errors
/// Fails for unknown tasks, tasks without raw raster output and store errors.
pub async fn raster_export(
    store: &PgStore,
    run_id: i32,
    task_id: i64,
    with_coordinates: bool,
) -> Result<RasterExport, ApiError> {
    let task = store
        .list_run_tasks(run_id)
        .await?
        .into_iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| ApiError::NotFound("task does not belong to run".into()))?;
    let decode = |value: &serde_json::Value| {
        AccumulatorState::from_json(value).map_err(|e| ApiError::Internal(e.to_string()))
    };
    let mut candidates = Vec::new();
    if matches!(
        task.task,
        RunTaskSpec::PlotLine { .. } | RunTaskSpec::Image { .. }
    ) {
        for snapshot in store
            .get_task_output_snapshots(run_id, task_id, None, 1)
            .await?
        {
            // Interim publications can carry progress counters without values.
            if snapshot.persisted_output["kind"] == "full_vector" {
                candidates.push(decode(&snapshot.persisted_output)?);
            }
        }
        if let Some(stage) = store
            .get_latest_task_stage_snapshot(run_id, task_id)
            .await?
        {
            candidates.push(stage.observable_state);
        }
        if task.state == RunTaskState::Active
            && let Some(current) = store
                .load_current_accumulator_for_task(run_id, task_id)
                .await?
        {
            candidates.push(decode(&current)?);
        }
    }
    let rows = candidates
        .into_iter()
        .filter_map(|state| match state {
            AccumulatorState::FullVector(rows) => Some(rows),
            _ => None,
        })
        .max_by_key(|rows| rows.values_row_major.len());
    RasterExport::new(&task, rows.as_ref(), with_coordinates)
}

#[cfg(all(test, feature = "symbolica"))]
pub(crate) mod tests {
    use super::*;
    use crate::core::{EngineError, EvaluatorConfig};
    use crate::evaluation::{EvalBatchOptions, EvaluatorBatch};
    use crate::sampling::Generation;
    use crate::{Batch, Evaluator};
    use serde_json::{Value, json};

    pub(crate) fn task(spec: &str, state: RunTaskState) -> RunTask {
        RunTask {
            performance_generation: 0,
            id: 9_007_199_254_740_993,
            run_id: 3,
            name: "slice".into(),
            sequence_nr: 1,
            task: toml::from_str(spec).unwrap(),
            spawned_from_snapshot_id: None,
            state,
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
            created_at: chrono::Utc::now(),
            task_toml: String::new(),
            measurement_output: None,
            controller_output: None,
        }
    }

    /// `bare`, `ct` and their sum cancel to `net`, far outside the unit cube.
    fn evaluator() -> Box<dyn Evaluator> {
        toml::from_str::<EvaluatorConfig>(
            r#"
            kind = "symbolica"
            args = ["x", "y", "z"]
            [source]
            kind = "expressions"
            components = ["bare", "ct", "net"]
            exprs = ["x*1000000 + y", "-x*1000000", "y + z/1000000000000"]
            "#,
        )
        .unwrap()
        .build()
        .unwrap()
    }

    /// Runs the task's own sampler and accumulator over the evaluator in small
    /// batches, like a worker, stopping before point `limit`.
    pub(crate) fn evaluate(
        task: &RunTask,
        evaluator: &mut dyn Evaluator,
        limit: usize,
    ) -> Result<FullVectorAccumulatorState, EngineError> {
        let sampling = task.task.sampler_config().unwrap();
        let accumulator = task.task.new_accumulator_config()?.unwrap();
        let mut sampler = sampling.create(evaluator.domain(), None, Value::Null)?;
        let mut rows = FullVectorAccumulatorState {
            components: Vec::new(),
            values_row_major: Vec::new(),
        };
        let mut done = 0;
        while done < limit
            && let Generation::Batch { batch, .. } = sampler.generate(4)?
        {
            let mut points = batch.payload.into_batch().unwrap().into_points();
            points.truncate(limit - done);
            done += points.len();
            let result = evaluator.eval_batch(
                &Batch::new(points),
                &accumulator,
                EvalBatchOptions::default(),
            )?;
            let AccumulatorState::FullVector(batch) = result.accumulator else {
                panic!("full-vector accumulator")
            };
            rows.components = batch.components;
            rows.values_row_major.extend(batch.values_row_major);
        }
        Ok(rows)
    }

    const LINE: &str = r#"
        kind = "plot_line"
        accumulator = { components = ["net", "bare", "ct"] }
        [geometry]
        offset = [100.0, 0.5, 0.0]
        direction = [0.0, 0.25, -3.0]
        linspace = { start = -250.0, stop = 750.0, count = 11 }
    "#;

    #[test]
    fn unbounded_lines_export_the_grid_in_order_with_every_component() {
        let task = task(LINE, RunTaskState::Completed);
        let rows = evaluate(&task, evaluator().as_mut(), 11).unwrap();
        let export = RasterExport::new(&task, Some(&rows), true).unwrap();
        assert!(export.complete);
        assert_eq!((export.evaluated, export.total), (11, 11));
        assert_eq!(export.shape, [11]);
        assert_eq!(export.components, ["net", "bare", "ct"]);
        let coordinates = export.coordinates.as_ref().unwrap();
        for (i, t) in (0..11).map(|i| -250.0 + 100.0 * i as f64).enumerate() {
            assert_eq!(export.axes[0].values[i], t);
            let [x, y, z] = coordinates[i][..] else {
                panic!("three coordinates")
            };
            assert_eq!([x, y, z], [100.0, 0.5 + 0.25 * t, -3.0 * t]);
            assert_eq!(export.values["bare"][i], Some(1e8 + y));
            assert_eq!(export.values["ct"][i], Some(-1e8));
            let net = export.values["net"][i].unwrap();
            assert!((net - (y + z * 1e-12)).abs() <= 1e-15 * y.abs());
        }
        let json = serde_json::to_value(&export).unwrap();
        assert_eq!(json["format"], RASTER_FORMAT);
        assert_eq!(json["task_id"], "9007199254740993");
        assert_eq!(json["state"], "completed");
        assert_eq!(json["axes"][0]["name"], "t");
        assert_eq!(json["values"]["ct"], json!(vec![-1e8; 11]));
    }

    #[test]
    fn planes_export_row_major_with_the_first_vector_varying_fastest() {
        let task = task(
            r#"
            kind = "image"
            accumulator = { components = ["bare", "net"] }
            [geometry]
            offset = [-40.0, 7.0, 0.0]
            u_vector = [1.0, 0.0, 0.0]
            v_vector = [0.0, 1.0, 0.0]
            u_linspace = { start = -300.0, stop = 300.0, count = 4 }
            v_linspace = { start = 90.0, stop = -90.0, count = 3 }
            "#,
            RunTaskState::Completed,
        );
        let rows = evaluate(&task, evaluator().as_mut(), 12).unwrap();
        let export = RasterExport::new(&task, Some(&rows), true).unwrap();
        assert_eq!(export.shape, [3, 4]);
        let [s, t] = &export.axes[..] else {
            panic!("two axes")
        };
        assert_eq!((s.name, t.name), ("s", "t"));
        assert_eq!(s.values, [90.0, 0.0, -90.0]);
        assert_eq!(t.values, [-300.0, -100.0, 100.0, 300.0]);
        for (i, (s, t)) in s
            .values
            .iter()
            .flat_map(|s| t.values.iter().map(move |t| (s, t)))
            .enumerate()
        {
            let (x, y) = (-40.0 + t, 7.0 + s);
            assert_eq!(export.coordinates.as_ref().unwrap()[i], [x, y, 0.0]);
            assert_eq!(export.values["bare"][i], Some(x * 1e6 + y));
            assert_eq!(export.values["net"][i], Some(y));
        }
        let compact = RasterExport::new(&task, Some(&rows), false).unwrap();
        assert!(
            serde_json::to_value(&compact)
                .unwrap()
                .get("coordinates")
                .is_none()
        );
        assert_eq!(compact.values, export.values);
    }

    #[test]
    fn partial_rasters_leave_unevaluated_points_null() {
        let task = task(LINE, RunTaskState::Failed);
        let empty = RasterExport::new(&task, None, true).unwrap();
        assert_eq!((empty.evaluated, empty.complete), (0, false));
        assert_eq!(empty.values["net"], vec![None; 11]);
        let mut evaluator = evaluator();
        let full = RasterExport::new(
            &task,
            Some(&evaluate(&task, evaluator.as_mut(), 11).unwrap()),
            true,
        )
        .unwrap();
        let rows = evaluate(&task, evaluator.as_mut(), 6).unwrap();
        let partial = RasterExport::new(&task, Some(&rows), true).unwrap();
        assert_eq!((partial.evaluated, partial.complete), (6, false));
        for name in &partial.components {
            let known = partial.values[name].iter().filter(|v| v.is_some()).count();
            assert_eq!(known, 6);
            for (partial, full) in partial.values[name].iter().zip(&full.values[name]) {
                assert!(partial.is_none() || partial == full);
            }
        }
    }

    #[test]
    fn unrelated_tasks_and_mismatched_rows_are_rejected() {
        let sample = task(
            "kind = 'sample'\nstop_condition = { max_samples = 1 }",
            RunTaskState::Completed,
        );
        let error = RasterExport::new(&sample, None, true).unwrap_err();
        assert!(matches!(error, ApiError::BadRequest(_)), "{error}");
        let line = task(LINE, RunTaskState::Completed);
        for rows in [
            FullVectorAccumulatorState {
                components: vec!["net".into()],
                values_row_major: vec![1.0],
            },
            FullVectorAccumulatorState {
                components: vec!["net".into(), "bare".into(), "ct".into()],
                values_row_major: vec![1.0; 36],
            },
        ] {
            assert!(RasterExport::new(&line, Some(&rows), true).is_err());
        }
    }

    #[test]
    fn oversized_raster_export_is_rejected_before_allocation() {
        let huge = task(
            r#"
kind = "image"
accumulator = { components = ["real", "imag"] }
[geometry]
offset = [0.0, 0.0]
u_vector = [1.0, 0.0]
v_vector = [0.0, 1.0]
u_linspace = { start = 0.0, stop = 1.0, count = 100000 }
v_linspace = { start = 0.0, stop = 1.0, count = 100000 }
"#,
            RunTaskState::Pending,
        );
        for with_coordinates in [true, false] {
            let err = RasterExport::new(&huge, None, with_coordinates).unwrap_err();
            assert!(matches!(err, ApiError::BadRequest(_)), "{err}");
        }
    }
}
