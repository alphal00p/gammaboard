//! Additive telemetry vectors. One layout serves task time bins, folded
//! campaign bins and per-worker accumulators, so every reduction is a sum and
//! every displayed quantity is a ratio of two sums. PostgreSQL fills the slots
//! that need its clock; see `record_task_performance` in the schema.
use super::{baseline, data, finite, same_stream, traffic::Stats};
use crate::database_traffic::{CATEGORIES, Report};
use serde_json::{Value, json};

/// Reporting worker-time, ms.
pub(crate) const WORKER_MS: usize = 0;
/// Reporting intervals (fractional where an interval spans bins).
pub(crate) const INTERVALS: usize = 1;
/// Busy-meter elapsed, compute and I/O seconds of intervals with valid counters.
pub(crate) const ELAPSED: usize = 2;
pub(crate) const COMPUTE: usize = 3;
pub(crate) const IO: usize = 4;
/// Worker-seconds whose activity counters were unavailable.
pub(crate) const UNAVAILABLE: usize = 5;
/// Evaluated (evaluator) or accepted (sampler) samples.
pub(crate) const SAMPLES: usize = 6;
/// Worker-seconds of intervals with a valid sample counter.
pub(crate) const RATE_SECONDS: usize = 7;
/// Database payload: categories x (sent, received, reads, writes).
pub(crate) const TRAFFIC: usize = 8;
pub(crate) const TRAFFIC_SAMPLES: usize = TRAFFIC + 4 * CATEGORIES.len();
/// Database-usage interval, ms.
pub(crate) const TRAFFIC_MS: usize = TRAFFIC_SAMPLES + 1;
/// Evaluator cumulative operation seconds.
pub(crate) const COSTS: usize = TRAFFIC_MS + 1;
pub(crate) const COST_KEYS: [&str; 5] = [
    "evaluate_seconds",
    "materialize_seconds",
    "fetch_wait_seconds",
    "submit_seconds",
    "submit_wait_seconds",
];
/// Sampler reset-on-publication observations: (count, total ms) pairs.
pub(crate) const TIMINGS: usize = COSTS + COST_KEYS.len();
pub(crate) const TIMING_KEYS: [&str; 16] = [
    "/sampler/eval_ms_per_batch",
    "/sampler/eval_ms_per_sample",
    "/sampler/produce_ms_per_sample",
    "/sampler/training_ingest_ms_per_sample",
    "/sampler/completed_training_ingest_ms",
    "/sampler/completed_merge_ingest_ms",
    "/sampler/persist_accumulator_ms",
    "/sampler/completed_delete_ms",
    "/sampler/reclaim_ms",
    "/queue/rolling/fetch_completed_ms",
    "/queue/rolling/insert_bundle_ms",
    "/queue/rolling/insert_bundle_ms_per_batch",
    "/queue/rolling/insert_bundle_serialize_ms",
    "/queue/rolling/insert_bundle_db_batches_ms",
    "/queue/rolling/insert_bundle_db_inputs_ms",
    "/queue/rolling/insert_bundle_commit_ms",
];
pub(crate) const LEN: usize = TIMINGS + 2 * TIMING_KEYS.len();
/// Slots read for graphs: activity and database usage, not costs or timings.
pub(crate) const GRAPH_LEN: usize = COSTS;

pub(crate) fn get(v: &[f64], index: usize) -> f64 {
    v.get(index).copied().unwrap_or(0.)
}
fn ratio(numerator: f64, denominator: f64) -> Option<f64> {
    (denominator > 0. && numerator.is_finite()).then(|| numerator / denominator)
}
/// Compute and I/O wall time (%), weighted by busy-meter time.
pub(crate) fn busy(v: &[f64]) -> [Option<f64>; 2] {
    [COMPUTE, IO].map(|i| ratio(100. * get(v, i), get(v, ELAPSED)).map(|p| p.min(100.)))
}
/// Samples per reporting worker-second.
pub(crate) fn rate(v: &[f64]) -> Option<f64> {
    ratio(get(v, SAMPLES), get(v, RATE_SECONDS))
}
pub(crate) fn worker_seconds(v: &[f64]) -> f64 {
    get(v, WORKER_MS) / 1000.
}
pub(crate) fn traffic(v: &[f64]) -> Stats {
    let mut stats = Stats::default();
    for (c, category) in stats.categories.iter_mut().enumerate() {
        for (j, value) in category.iter_mut().enumerate() {
            *value = get(v, TRAFFIC + 4 * c + j);
        }
    }
    stats.samples = get(v, TRAFFIC_SAMPLES);
    stats
}
/// Operation time per sample, µs.
pub(crate) fn cost_per_sample(v: &[f64], index: usize) -> Option<f64> {
    ratio(get(v, COSTS + index) * 1e6, get(v, SAMPLES))
}
/// (count, total ms) of one sampler observation.
pub(crate) fn timing(v: &[f64], index: usize) -> (f64, f64) {
    (get(v, TIMINGS + 2 * index), get(v, TIMINGS + 2 * index + 1))
}

/// One part of a report's contribution. `from` is the start (ms) of its
/// interval; `None` means the previous report's time, which only the server has.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct Part {
    pub from: Option<i64>,
    pub v: Vec<f64>,
}
#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct Contribution {
    /// Activity over the reporting interval.
    pub interval: Option<Part>,
    /// Whether the interval's sample counter and busy meter were valid.
    pub count: bool,
    pub busy: bool,
    /// Database usage over the meter interval.
    pub traffic: Option<Part>,
    /// Observations of the whole report, placed at its time.
    pub point: Option<Vec<f64>>,
}

fn delta(first: &Value, last: &Value, pointer: &str) -> Option<f64> {
    let first = first.pointer(pointer)?;
    let last = last.pointer(pointer)?;
    if let (Some(a), Some(b)) = (first.as_i64(), last.as_i64()) {
        return b.checked_sub(a).filter(|v| *v >= 0).map(|v| v as f64);
    }
    let a = finite(first)?;
    let b = finite(last)?;
    (b >= a).then_some(b - a)
}

/// The vectors one report adds, given the stored `previous` report (with its
/// `created_at` and `metrics`). Counter regressions yield unavailable activity,
/// never negative contributions.
pub(crate) fn contribution(
    previous: Option<&Value>,
    metrics: &Value,
    evaluator: bool,
) -> Contribution {
    let mut out = Contribution::default();
    let stream = previous.filter(|p| same_stream(data(p), metrics));
    let start = match stream {
        Some(_) => Some((None, data(stream.unwrap()).clone())),
        None => metrics["epoch_started_at"]
            .as_str()
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
            .map(|t| (Some(t.timestamp_millis()), baseline(metrics))),
    };
    if let Some((from, first)) = start {
        let mut v = vec![0.; LEN];
        let count = delta(
            &first,
            metrics,
            if evaluator {
                "/samples_evaluated"
            } else {
                "/completed_samples_total"
            },
        );
        let elapsed = delta(&first, metrics, "/busy/elapsed_seconds").filter(|s| *s > 0.);
        let lanes = [
            delta(&first, metrics, "/busy/compute_seconds"),
            delta(&first, metrics, "/busy/io_seconds"),
        ];
        // Both busy counters use the meter's monotonic clock; allow rounding only.
        out.busy = count.is_some()
            && elapsed.is_some_and(|e| lanes.iter().all(|l| l.is_some_and(|l| l <= e + 1e-9)));
        if out.busy {
            let e = elapsed.unwrap();
            v[ELAPSED] = e;
            v[COMPUTE] = lanes[0].unwrap().min(e);
            v[IO] = lanes[1].unwrap().min(e);
        }
        if let Some(n) = count {
            out.count = true;
            v[SAMPLES] = n;
        }
        if evaluator {
            for (i, key) in COST_KEYS.iter().enumerate() {
                v[COSTS + i] = delta(&first, metrics, &format!("/cumulative/{key}")).unwrap_or(0.);
            }
        } else if count.is_some() {
            let mut point = vec![0.; LEN];
            for (i, key) in TIMING_KEYS.iter().enumerate() {
                let metric = metrics.pointer(key).unwrap_or(&Value::Null);
                if let (Some(n), Some(total)) = (metric["count"].as_u64(), finite(&metric["total"]))
                {
                    point[TIMINGS + 2 * i] = n as f64;
                    point[TIMINGS + 2 * i + 1] = total;
                }
            }
            out.point = point.iter().any(|v| *v != 0.).then_some(point);
        }
        out.interval = Some(Part { from, v });
    }
    out.traffic = usage(previous, metrics, evaluator);
    out
}

/// Database usage since the previous report of the same meter epoch, or since
/// the meter started. Retired meter epochs and regressions add nothing.
pub(crate) fn usage(previous: Option<&Value>, metrics: &Value, evaluator: bool) -> Option<Part> {
    let current = serde_json::from_value::<Report>(metrics["database_traffic"].clone()).ok()?;
    if current.epoch.is_empty() {
        return None;
    }
    let old = previous
        .and_then(|p| serde_json::from_value::<Report>(data(p)["database_traffic"].clone()).ok());
    let same = old.as_ref().is_some_and(|o| o.epoch == current.epoch);
    if old
        .as_ref()
        .is_some_and(|o| !same && o.started_at >= current.started_at)
    {
        return None;
    }
    let mut v = vec![0.; LEN];
    for (i, c) in current.categories.iter().enumerate() {
        let o = if same {
            old.as_ref().unwrap().categories[i]
        } else {
            Default::default()
        };
        for (j, (next, prev)) in [c.sent, c.received, c.reads, c.writes]
            .into_iter()
            .zip([o.sent, o.received, o.reads, o.writes])
            .enumerate()
        {
            v[TRAFFIC + 4 * i + j] = next.checked_sub(prev)? as f64;
        }
    }
    let key = if evaluator {
        "samples_evaluated"
    } else {
        "completed_samples_total"
    };
    let samples = metrics[key].as_i64().unwrap_or(0);
    let base = match previous
        .map(data)
        .filter(|p| p["epoch"] == metrics["epoch"])
    {
        Some(p) => p[key].as_i64().unwrap_or(0),
        None if evaluator => 0,
        None => metrics["progress_baseline"].as_i64().unwrap_or(0),
    };
    v[TRAFFIC_SAMPLES] = samples.saturating_sub(base).max(0) as f64;
    Some(Part {
        from: (!same).then(|| current.started_at.timestamp_millis()),
        v,
    })
}

/// The identity the server compares with its stored high-water mark.
pub(crate) fn identity(previous: Option<&Value>) -> Value {
    previous.map_or(Value::Null, |p| {
        let m = data(p);
        json!({"epoch":m["epoch"],"generation":m["task_generation"],"sequence":m["report_sequence"]})
    })
}

/// One stored bin of one role, as read for display.
#[derive(Debug, Clone)]
pub(crate) struct Bin {
    pub evaluator: bool,
    pub from: i64,
    pub to: i64,
    pub v: Vec<f64>,
}
impl Bin {
    /// The part within `[from, to]`, apportioned uniformly over the bin's
    /// covered span. Ratios are unchanged; sums scale.
    pub fn clipped(&self, range: [i64; 2]) -> Option<Self> {
        let (a, b) = (self.from.max(range[0]), self.to.min(range[1]));
        if b <= a {
            return None;
        }
        let f = (b - a) as f64 / (self.to - self.from).max(1) as f64;
        Some(Self {
            evaluator: self.evaluator,
            from: a,
            to: b,
            v: self.v.iter().map(|x| x * f).collect(),
        })
    }
}

/// A vector with named slots, for exports.
pub(crate) fn named(v: &[f64]) -> Value {
    let traffic = traffic(v);
    json!({"worker_ms":get(v,WORKER_MS),"intervals":get(v,INTERVALS),"busy_elapsed_seconds":get(v,ELAPSED),
        "compute_seconds":get(v,COMPUTE),"io_seconds":get(v,IO),"unavailable_seconds":get(v,UNAVAILABLE),
        "samples":get(v,SAMPLES),"rate_seconds":get(v,RATE_SECONDS),
        "database_traffic":{"categories":CATEGORIES.iter().zip(traffic.categories).map(|(name,c)|(name.to_string(),json!({"sent":c[0],"received":c[1],"reads":c[2],"writes":c[3]}))).collect::<serde_json::Map<_,_>>(),
            "samples":traffic.samples,"ms":get(v,TRAFFIC_MS)},
        "costs_seconds":COST_KEYS.iter().enumerate().map(|(i,k)|(k.to_string(),json!(get(v,COSTS+i)))).collect::<serde_json::Map<_,_>>(),
        "timings":TIMING_KEYS.iter().enumerate().filter(|(i,_)|timing(v,*i).0>0.).map(|(i,k)|(k.to_string(),json!({"count":timing(v,i).0,"total_ms":timing(v,i).1}))).collect::<serde_json::Map<_,_>>()})
}
