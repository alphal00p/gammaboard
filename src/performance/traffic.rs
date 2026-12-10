//! Database payload estimates per role and worker. Usage is part of the additive
//! task series (see [`super::series`]); no per-transfer rows are created.
use super::Combine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub categories: [[f64; 4]; crate::database_traffic::CATEGORIES.len()],
    pub samples: f64,
}
impl Stats {
    pub fn totals(&self) -> [f64; 4] {
        let mut out = [0.; 4];
        for c in self.categories {
            for (a, b) in out.iter_mut().zip(c) {
                *a += b;
            }
        }
        out
    }
}
impl Combine for Stats {
    fn combine(&mut self, b: &Self) {
        for (a, b) in self
            .categories
            .iter_mut()
            .flatten()
            .zip(b.categories.iter().flatten())
        {
            *a += b;
        }
        self.samples += b.samples;
    }
}
/// One row of the payload table: a role over the selected interval, or one
/// worker with lifetime totals and recent-weighted rates (`recent`).
pub(crate) struct Row {
    pub evaluator: bool,
    pub worker: Option<String>,
    pub total: Stats,
    pub selected: Stats,
    pub seconds: f64,
}

pub(crate) fn rows(rows: &[Row]) -> Value {
    let role = |evaluator: bool| {
        if evaluator {
            "evaluator"
        } else {
            "sampler_aggregator"
        }
    };
    let entry = |r: &Row| {
        let mut v = json!({"role":role(r.evaluator),"total":r.total,"selected":r.selected,"seconds":r.seconds});
        if let Some(worker) = &r.worker {
            v["worker"] = json!(worker);
            v["window"] = json!("recent");
        }
        v
    };
    json!({"roles":rows.iter().filter(|r|r.worker.is_none()).map(entry).collect::<Vec<_>>(),
        "workers":rows.iter().filter(|r|r.worker.is_some()).map(entry).collect::<Vec<_>>()})
}
