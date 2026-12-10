//! Task history with bounded response size and viewport-dependent detail.
use super::{graphs::Graphs, *};
use crate::PgStore;
use crate::api::ApiError;
use crate::performance::{series, traffic};

#[derive(Default, serde::Deserialize, serde::Serialize)]
pub(in crate::server) struct RangeQuery {
    pub window_seconds: Option<f64>,
    pub task_id: Option<i64>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub node_name: Option<String>,
    pub if_revision: Option<String>,
    #[serde(default)]
    pub context: bool,
    pub view: Option<String>,
}

impl RangeQuery {
    pub(in crate::server) fn validate(&self) -> Result<(), ApiError> {
        if self
            .view
            .as_deref()
            .is_some_and(|view| !["overview", "diagnostics"].contains(&view))
        {
            return Err(ApiError::BadRequest("Unknown performance view".into()));
        }
        if self.start_ms.is_some() != self.end_ms.is_some()
            || self.start_ms.zip(self.end_ms).is_some_and(|(a, b)| a >= b)
            || self.window_seconds.is_some_and(|seconds| {
                !seconds.is_finite()
                    || seconds <= 0.0
                    || seconds > i32::MAX as f64
                    || self.start_ms.is_some()
            })
        {
            return Err(ApiError::BadRequest(
                "supply either a positive window_seconds or start_ms < end_ms together".into(),
            ));
        }
        Ok(())
    }

    /// The selected interval within recorded `bounds`.
    pub(in crate::server) fn selection(&self, bounds: [i64; 2]) -> Result<[i64; 2], ApiError> {
        let end = self.end_ms.unwrap_or(bounds[1]).min(bounds[1]);
        let start = self
            .start_ms
            .unwrap_or_else(|| {
                self.window_seconds
                    .map_or(bounds[0], |s| end - (s * 1000.).round().max(1.) as i64)
            })
            .max(bounds[0]);
        if start >= end {
            return Err(ApiError::BadRequest(
                "selected range does not overlap recorded task history".into(),
            ));
        }
        Ok([start, end])
    }
}

/// One worker's accumulators for the viewed task.
pub(in crate::server) struct WorkerRow {
    pub evaluator: bool,
    pub name: String,
    pub total: Vec<f64>,
    pub recent: Vec<f64>,
}

/// Additive sums per role (evaluators, samplers) for one selection.
#[derive(Default)]
pub(in crate::server) struct View {
    pub selected: [Vec<f64>; 2],
    pub lifetime: [Vec<f64>; 2],
    pub workers: Vec<WorkerRow>,
    /// Workers and child runs reporting within the selection.
    pub reporting: [usize; 2],
    pub reporting_children: usize,
}

impl View {
    /// Payload-table data: role rows over the selection (`seconds` long) and,
    /// if requested, worker rows with lifetime totals and recent-weighted rates.
    pub(in crate::server) fn traffic(&self, seconds: f64, workers: bool) -> Value {
        let mut rows = Vec::new();
        for (role, evaluator) in [(0, true), (1, false)] {
            if self.lifetime[role].is_empty() && self.selected[role].is_empty() {
                continue;
            }
            rows.push(traffic::Row {
                evaluator,
                worker: None,
                total: series::traffic(&self.lifetime[role]),
                selected: series::traffic(&self.selected[role]),
                seconds,
            });
        }
        if workers {
            for w in &self.workers {
                rows.push(traffic::Row {
                    evaluator: w.evaluator,
                    worker: Some(w.name.clone()),
                    total: series::traffic(&w.total),
                    selected: series::traffic(&w.recent),
                    seconds: series::get(&w.recent, series::TRAFFIC_MS) / 1000.,
                });
            }
        }
        traffic::rows(&rows)
    }
}

pub(in crate::server) struct History {
    pub(in crate::server) bounds: Option<[i64; 2]>,
    pub(in crate::server) selection: Option<[i64; 2]>,
    pub(in crate::server) graphs: Graphs,
    pub(in crate::server) view: View,
    pub(in crate::server) resource: Option<crate::server::resources::Metadata>,
    pub(in crate::server) not_modified: bool,
    pub(in crate::server) resolution_ms: Option<i64>,
}

impl History {
    pub(in crate::server) fn performance_response(
        &self,
        snapshot: &PerformanceSnapshot,
        selected_node: Option<&str>,
    ) -> PanelResponse {
        build_performance_response(snapshot, &self.view, self.selection, selected_node)
    }

    pub(in crate::server) fn response(self) -> Result<Value, ApiError> {
        let poll_after_ms = self.resource.as_ref().and_then(|r| r.poll_after_ms);
        if self.not_modified {
            return Ok(
                json!({"not_modified":true,"resource":self.resource,"poll_after_ms":poll_after_ms}),
            );
        }
        let Some([start, end]) = self.selection else {
            return Ok(
                json!({"bounds": self.bounds, "selection": null, "panels": [], "states": [], "resource":self.resource, "poll_after_ms":poll_after_ms,"resolution_ms":self.resolution_ms}),
            );
        };
        let cadence = self.graphs.cadence();
        let (panels, states) = self.graphs.panels();
        Ok(json!({"bounds": self.bounds, "selection": [start, end],
            "bin_seconds": self.resolution_ms.map(|ms| ms as f64 / 1000.),
            "cadence": cadence, "panels": panels, "states": states, "resource":self.resource, "poll_after_ms":poll_after_ms,"resolution_ms":self.resolution_ms, "recent_since_ms":self.bounds.map(|b| b[1]-crate::performance::WINDOW_MS)}))
    }
}

pub(in crate::server) async fn load(
    store: &PgStore,
    run_id: i32,
    range: &RangeQuery,
) -> Result<History, ApiError> {
    crate::server::resources::performance::load(store, run_id, range).await
}
