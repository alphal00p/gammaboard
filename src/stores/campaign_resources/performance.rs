//! A campaign mirror of child totals and recent interval integrals.
//! Custom past selections can also read the indexed authoritative worker tails.
use super::*;
use crate::performance::{Measurements, WorkerState};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Performance {
    pub measurements: Measurements,
    pub worker_seconds: f64,
    pub workers: usize,
    pub reporting_children: usize,
    pub first: Option<i64>,
    pub last: Option<i64>,
    #[serde(default)]
    pub traffic_bounds: Option<[i64; 2]>,
    #[serde(default)]
    pub recent: super::recent::Recent,
    pub children: usize,
    pub failed: usize,
    pub completed: usize,
    pub samples: i64,
    pub publishing_samples: i64,
    pub nonpublishing_samples: i64,
    pub cpu_seconds: f64,
    pub publishing_cpu_seconds: f64,
}
impl Performance {
    pub fn measurement(&self, selection: Option<[i64; 2]>) -> Value {
        let mut totals = self.measurements.clone();
        if let Some([a, b]) = selection {
            totals.campaign_rate((b - a) as f64 / 1000.);
        }
        json!({"database_traffic":crate::performance::traffic::rows(&totals.traffic,selection.map_or(0.,|[a,b]|(b-a) as f64/1000.)),"rate":totals.rate.value(),"busy":totals.busy.iter().map(|m|m.value()).collect::<Vec<_>>(),
            "selection":selection,"worker_seconds":self.worker_seconds,"reporting_workers":self.workers,"reporting_children":self.reporting_children})
    }
}
impl Combine for Performance {
    fn combine(&mut self, b: &Self) {
        if let Some([a, b]) = b.traffic_bounds {
            self.traffic_bounds = Some(
                self.traffic_bounds
                    .map_or([a, b], |[x, y]| [x.min(a), y.max(b)]),
            );
        }
        let previous_end = self.last;
        self.measurements.combine(&b.measurements);
        self.worker_seconds += b.worker_seconds;
        self.workers += b.workers;
        self.reporting_children += b.reporting_children;
        self.first = self.first.into_iter().chain(b.first).min();
        self.last = self.last.into_iter().chain(b.last).max();
        if let Some(end) = self.last {
            let cutoff = end - crate::performance::WINDOW_MS;
            if previous_end.is_none_or(|old| old <= cutoff) {
                self.recent = Default::default();
            }
            if b.last.is_some_and(|last| last > cutoff) {
                self.recent.merge(&b.recent, cutoff);
            } else {
                self.recent.trim(cutoff);
            }
        }
        self.children += b.children;
        self.failed += b.failed;
        self.completed += b.completed;
        self.samples += b.samples;
        self.publishing_samples += b.publishing_samples;
        self.nonpublishing_samples += b.nonpublishing_samples;
        self.cpu_seconds += b.cpu_seconds;
        self.publishing_cpu_seconds += b.publishing_cpu_seconds;
    }
}
impl Resource for Performance {
    const KIND: &'static str = "performance";
    async fn leaf(
        conn: &mut PgConnection,
        settings: &Settings,
        child: i32,
    ) -> Result<Option<Self>, sqlx::Error> {
        let raw:Option<Value>=sqlx::query_scalar(r#"
            SELECT jsonb_build_object('samples',r.nr_completed_samples,
                'failed',EXISTS(SELECT 1 FROM run_tasks WHERE run_id=r.id AND state='failed'),
                'completed',EXISTS(SELECT 1 FROM run_tasks WHERE run_id=r.id) AND NOT EXISTS(SELECT 1 FROM run_tasks WHERE run_id=r.id AND state<>'completed'),
                'publishing_samples',COALESCE((SELECT sum(nr_completed_samples) FROM run_tasks WHERE run_id=r.id AND task->>'kind'='sample' AND COALESCE((task->>'publish_result')::bool,true)),0),
                'nonpublishing_samples',COALESCE((SELECT sum(nr_completed_samples) FROM run_tasks WHERE run_id=r.id AND task->>'kind'='sample' AND NOT COALESCE((task->>'publish_result')::bool,true)),0),
                'cpu',COALESCE((SELECT sum(task_cpu_seconds(id,cpu_seconds)) FROM run_tasks WHERE run_id=r.id),0),
                'publishing_cpu',COALESCE((SELECT sum(task_cpu_seconds(id,cpu_seconds)) FROM run_tasks WHERE run_id=r.id AND task->>'kind'='sample' AND COALESCE((task->>'publish_result')::bool,true)),0))
            FROM runs r WHERE id=$1 AND parent_task_id=$2 AND spawn_kind='integration_campaign'
        "#).bind(child).bind(settings.task_id).fetch_optional(&mut *conn).await?;
        let Some(raw) = raw else { return Ok(None) };
        let mut out = Self {
            children: 1,
            failed: usize::from(raw["failed"] == true),
            completed: usize::from(raw["completed"] == true),
            samples: raw["samples"].as_i64().unwrap_or(0),
            publishing_samples: raw["publishing_samples"].as_i64().unwrap_or(0),
            nonpublishing_samples: raw["nonpublishing_samples"].as_i64().unwrap_or(0),
            cpu_seconds: raw["cpu"].as_f64().unwrap_or(0.),
            publishing_cpu_seconds: raw["publishing_cpu"].as_f64().unwrap_or(0.),
            ..Default::default()
        };
        let rows:Vec<(i64,String,String,Value)>=sqlx::query_as("SELECT task_id,role,worker_id,state FROM task_performance_workers WHERE run_id=$1 ORDER BY task_id,role,worker_id")
            .bind(child).fetch_all(&mut *conn).await?;
        for (_, role, _, value) in rows {
            let state: WorkerState = decode(value)?;
            if state.format != crate::performance::FORMAT {
                return Err(sqlx::Error::Protocol(
                    "unknown task performance format".into(),
                ));
            }
            out.first = out.first.into_iter().chain(Some(state.first)).min();
            out.last = out.last.into_iter().chain(Some(state.last)).max();
            out.measurements.combine(&state.all);
            if let Some((a, b)) = state.traffic.first.zip(state.traffic.last) {
                out.traffic_bounds = Some(
                    out.traffic_bounds
                        .map_or([a, b], |[x, y]| [x.min(a), y.max(b)]),
                );
                out.measurements
                    .traffic
                    .entry((role == "evaluator", "*".into()))
                    .or_default()
                    .combine(&state.traffic.view([i64::MIN, i64::MAX]));
                out.recent.add_traffic(&state.traffic, role == "evaluator");
            }
        }
        out.workers = out.measurements.workers.len();
        out.worker_seconds = out.measurements.workers.values().map(|w| w.seconds).sum();
        out.reporting_children = usize::from(out.workers > 0);
        out.measurements.workers.clear(); // Parent totals never carry an O(children) worker map.
        if let Some(end) = out.last {
            let regular = super::recent::Recent::child(conn, child, end).await?;
            out.recent
                .merge(&regular, end - crate::performance::WINDOW_MS);
        }
        Ok(Some(out))
    }
}
