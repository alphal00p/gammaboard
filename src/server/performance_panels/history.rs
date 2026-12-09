//! Task history with bounded response size and viewport-dependent detail.
use super::{
    graphs::{DISPLAY_BINS, Graphs},
    *,
};
use crate::PgStore;
use crate::api::ApiError;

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
}

pub(in crate::server) struct History {
    pub(in crate::server) bounds: Option<[i64; 2]>,
    pub(in crate::server) selection: Option<[i64; 2]>,
    pub(in crate::server) graphs: Graphs,
    pub(in crate::server) resource: Option<crate::server::resources::Metadata>,
    pub(in crate::server) not_modified: bool,
    pub(in crate::server) resolution_ms: Option<i64>,
}

impl History {
    pub(in crate::server) fn campaign_measurements(&self) -> Value {
        let m = &self.graphs.measurements;
        json!({"database_traffic":crate::performance::traffic::rows(&m.traffic,self.selection.map_or(0.,|[a,b]|(b-a) as f64/1000.)),"rate":m.rate.value(), "busy":m.busy.iter().map(|v| v.value()).collect::<Vec<_>>(),
            "selection":self.selection, "worker_seconds":m.workers.values().map(|w|w.seconds).sum::<f64>(),
            "reporting_workers":m.workers.len(),"reporting_children":m.workers.keys().filter_map(|(_,name)|name.split(':').next()?.parse::<i32>().ok()).collect::<std::collections::BTreeSet<_>>().len()})
    }

    pub(in crate::server) fn performance_response(
        &self,
        snapshot: &PerformanceSnapshot,
        selected_node: Option<&str>,
    ) -> PanelResponse {
        build_performance_response(
            snapshot,
            &self.graphs.measurements,
            self.selection,
            selected_node,
        )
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
        let cadence = serde_json::to_value(&self.graphs.cadence)
            .map_err(|error| ApiError::Internal(error.to_string()))?;
        let (panels, states) = self.graphs.panels();
        Ok(json!({"bounds": self.bounds, "selection": [start, end],
            "bin_seconds": (end - start) as f64 / DISPLAY_BINS as f64 / 1000.0,
            "cadence": cadence, "panels": panels, "states": states, "resource":self.resource, "poll_after_ms":poll_after_ms,"resolution_ms":self.resolution_ms, "recent_since_ms":self.bounds.map(|b| b[1]-crate::performance::WINDOW_MS)}))
    }
}

pub(in crate::server) async fn load(
    store: &PgStore,
    run_id: i32,
    range: &RangeQuery,
    diagnostics: bool,
) -> Result<History, ApiError> {
    load_many(store, &[run_id], range, diagnostics, false).await
}

pub(in crate::server) async fn load_many(
    store: &PgStore,
    run_ids: &[i32],
    range: &RangeQuery,
    diagnostics: bool,
    campaign: bool,
) -> Result<History, ApiError> {
    crate::server::resources::performance::load(
        store,
        run_ids,
        range,
        !diagnostics && !campaign,
        campaign,
    )
    .await
}
