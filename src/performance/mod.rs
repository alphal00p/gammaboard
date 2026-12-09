//! Durable task performance statistics. Independent of dashboard presentation.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
pub(crate) mod measurements;
pub(crate) mod traffic;
pub(crate) use measurements::Measurements;
pub(crate) trait Combine {
    fn combine(&mut self, other: &Self);
}
pub(crate) fn timestamp(row: &Value) -> Option<DateTime<Utc>> {
    row["created_at"].as_str()?.parse().ok()
}

pub(crate) fn age(row: &Value, now: DateTime<Utc>) -> Option<f64> {
    let age = (now - timestamp(row)?).num_milliseconds() as f64 / 1000.0;
    (age >= 0.0).then_some(age)
}

pub(crate) fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

pub(crate) fn data(row: &Value) -> &Value {
    &row["metrics"]
}

pub(crate) fn epoch(row: &Value) -> Option<&str> {
    data(row)["epoch"].as_str()
}

pub(crate) struct Interval<'a> {
    pub first: &'a Value,
    pub last: &'a Value,
    pub seconds: f64,
    pub evaluator: bool,
}

impl Interval<'_> {
    pub(crate) fn delta(&self, pointer: &str) -> Option<f64> {
        let first = data(self.first).pointer(pointer)?;
        let last = data(self.last).pointer(pointer)?;
        if let (Some(a), Some(b)) = (first.as_i64(), last.as_i64()) {
            return b.checked_sub(a).filter(|v| *v >= 0).map(|v| v as f64);
        }
        let a = finite(first)?;
        let b = finite(last)?;
        (b >= a).then_some(b - a)
    }

    pub(crate) fn busy_seconds(&self) -> Option<f64> {
        self.delta("/busy/elapsed_seconds")
            .filter(|seconds| *seconds > 0.0)
    }

    pub(crate) fn busy_percent(&self, lane: &str) -> Option<f64> {
        let seconds = self.busy_seconds()?;
        let busy = self.delta(&format!("/busy/{lane}_seconds"))?;
        // Both counters use the same monotonic clock; tolerate only floating-point error.
        (busy <= seconds + 1e-9).then_some(100.0 * (busy / seconds).min(1.0))
    }
}

// JSON objects cannot have tuple keys. Preserve typed map keys as entry pairs.
pub(crate) mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        map.iter().collect::<Vec<_>>().serialize(serializer)
    }
    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    >(
        deserializer: D,
    ) -> Result<BTreeMap<K, V>, D::Error> {
        Ok(Vec::<(K, V)>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

pub(crate) const WINDOW_MS: i64 = 300_000;
pub(crate) const GRAPH_BINS: usize = 600;
pub(crate) const FORMAT: u32 = 1;

#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Lane {
    pub sum: f64,
    pub weight: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub missing: bool,
}
impl Lane {
    fn add(&mut self, value: Option<f64>, weight: f64) {
        if let Some(v) = value.filter(|v| v.is_finite()) {
            self.sum += v * weight;
            self.weight += weight;
            self.min = Some(self.min.map_or(v, |a| a.min(v)));
            self.max = Some(self.max.map_or(v, |a| a.max(v)));
        } else {
            self.missing = true;
        }
    }
    pub fn value(&self) -> Option<f64> {
        (!self.missing && self.weight > 0.).then(|| self.sum / self.weight)
    }
}
impl Combine for Lane {
    fn combine(&mut self, b: &Self) {
        self.sum += b.sum;
        self.weight += b.weight;
        self.missing |= b.missing;
        if let Some(v) = b.min {
            self.min = Some(self.min.map_or(v, |a| a.min(v)));
        }
        if let Some(v) = b.max {
            self.max = Some(self.max.map_or(v, |a| a.max(v)));
        }
    }
}

/// A fixed-size reduction. Older graph bins preserve weights and extrema, not
/// raw report identities or an unbounded list of gaps. Resolution is explicit.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Bucket {
    pub from: i64,
    pub to: i64,
    pub lanes: [Lane; 5],
    pub intervals: [u64; 2],
    pub covered_ms: f64,
}
impl Bucket {
    pub fn empty(from: i64, to: i64) -> Self {
        Self {
            from,
            to,
            lanes: Default::default(),
            intervals: [0; 2],
            covered_ms: 0.,
        }
    }
    pub fn clipped(&self, from: i64, to: i64) -> Option<Self> {
        let (a, b) = (self.from.max(from), self.to.min(to));
        if b <= a {
            return None;
        }
        let fraction = (b - a) as f64 / (self.to - self.from).max(1) as f64;
        let mut out = self.clone();
        out.covered_ms *= fraction;
        out.from = a;
        out.to = b;
        for lane in &mut out.lanes {
            lane.sum *= fraction;
            lane.weight *= fraction;
        }
        Some(out)
    }
}
impl Combine for Bucket {
    fn combine(&mut self, b: &Self) {
        self.covered_ms += b.covered_ms;
        self.from = self.from.min(b.from);
        self.to = self.to.max(b.to);
        for (a, b) in self.lanes.iter_mut().zip(&b.lanes) {
            a.combine(b);
        }
        for (a, b) in self.intervals.iter_mut().zip(b.intervals) {
            *a += b;
        }
    }
}

pub(crate) fn same_stream(a: &Value, b: &Value) -> bool {
    ["epoch", "node_uuid", "task_id", "task_generation"]
        .iter()
        .all(|k| data(a)[k] == data(b)[k])
        && data(a)["node_uuid"].is_string()
        && data(a)["epoch"].is_string()
        && data(a)["task_id"].is_string()
}

pub(crate) fn valid_context(metrics: &Value) -> bool {
    ["epoch", "node_uuid", "task_id"]
        .iter()
        .all(|key| metrics[key].as_str().is_some_and(|s| !s.is_empty()))
        && metrics["report_sequence"].as_u64().is_some_and(|n| n > 0)
        && metrics["task_generation"].as_i64().is_some_and(|n| n >= 0)
        && metrics["progress_baseline"]
            .as_i64()
            .is_some_and(|n| n >= 0)
        && metrics["epoch_started_at"]
            .as_str()
            .is_some_and(|s| s.parse::<DateTime<Utc>>().is_ok())
}

/// Current task reports carry an explicit epoch boundary and counter baseline.
pub(crate) fn baseline(report: &Value) -> Option<Value> {
    let m = data(report);
    let start = m["epoch_started_at"]
        .as_str()?
        .parse::<DateTime<Utc>>()
        .ok()?;
    if start >= timestamp(report)? {
        return None;
    }
    let mut row = report.clone();
    row["created_at"] = json!(start);
    row["metrics"]["busy"] = json!({"elapsed_seconds":0.,"compute_seconds":0.,"io_seconds":0.});
    row["metrics"]["samples_evaluated"] = json!(0);
    row["metrics"]["completed_samples_total"] = m["progress_baseline"].clone();
    if let Some(c) = row["metrics"]["cumulative"].as_object_mut() {
        for v in c.values_mut() {
            *v = json!(0.);
        }
    }
    row["metrics"]["sampler"] = json!({});
    row["metrics"]["queue"]["rolling"] = json!({});
    Some(row)
}

pub(crate) fn width(level: u32) -> i64 {
    2000i64.saturating_mul(1i64.checked_shl(level).unwrap_or(i64::MAX))
}
pub(crate) fn level_for(first: i64, last: i64) -> u32 {
    let mut level = 0;
    while last.div_euclid(width(level)) - first.div_euclid(width(level)) >= GRAPH_BINS as i64 {
        level += 1;
    }
    level
}

/// Add an interval to aligned graph bins and (optionally) exact numeric totals.
/// Individual reporting intervals are already uniformly apportioned at window
/// boundaries; only older graph bins introduce additional temporal coarsening.
pub(crate) fn interval(
    first: &Value,
    last: &Value,
    evaluator: bool,
    bounds: [i64; 2],
    step: i64,
    bins: &mut BTreeMap<i64, Bucket>,
    totals: Option<&mut Measurements>,
) {
    if !same_stream(first, last) {
        return;
    }
    let (Some(a), Some(b)) = (timestamp(first), timestamp(last)) else {
        return;
    };
    let (a, b) = (a.timestamp_millis(), b.timestamp_millis());
    let (from, to) = (a.max(bounds[0]), b.min(bounds[1]));
    if b <= a || to <= from {
        return;
    }
    let i = Interval {
        first,
        last,
        seconds: (b - a) as f64 / 1000.,
        evaluator,
    };
    let fraction = (to - from) as f64 / (b - a) as f64;
    if let Some(totals) = totals {
        totals.observe(&i, fraction, from == a && to == b);
    }
    let count = i.delta(if evaluator {
        "/samples_evaluated"
    } else {
        "/completed_samples_total"
    });
    let role = usize::from(!evaluator);
    for key in from.div_euclid(step)..=(to - 1).div_euclid(step) {
        let (x, y) = (
            from.max(key.saturating_mul(step)),
            to.min((key + 1).saturating_mul(step)),
        );
        let f = (y - x) as f64 / (b - a) as f64;
        let bucket = bins.entry(key).or_insert_with(|| Bucket::empty(x, y));
        bucket.from = bucket.from.min(x);
        bucket.to = bucket.to.max(y);
        bucket.intervals[role] += 1;
        bucket.covered_ms += (y - x) as f64;
        for (index, lane) in ["compute", "io"].iter().enumerate() {
            bucket.lanes[role * 2 + index].add(
                count.and_then(|_| i.busy_percent(lane)),
                i.busy_seconds().unwrap_or(i.seconds) * f,
            );
        }
        if !evaluator {
            bucket.lanes[4].add(count.map(|n| n / i.seconds), i.seconds * f);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WorkerState {
    pub format: u32,
    pub first: i64,
    pub last: i64,
    pub level: u32,
    pub previous: Value,
    pub all: Measurements,
    #[serde(default, with = "traffic::storage")]
    pub traffic: traffic::Ledger,
}
impl WorkerState {
    pub fn new(report: &Value) -> Self {
        let time = timestamp(report).unwrap().timestamp_millis();
        Self {
            format: FORMAT,
            first: time,
            last: time,
            level: 0,
            previous: Value::Null,
            all: Default::default(),
            traffic: Default::default(),
        }
    }
    pub fn accepts(&self, report: &Value) -> bool {
        if !valid_context(data(report)) {
            return false;
        }
        if self.previous.is_null() {
            return true;
        }
        if !same_stream(&self.previous, report) {
            let old = data(&self.previous)["epoch_started_at"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok());
            let new = data(report)["epoch_started_at"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok());
            if old.zip(new).is_some_and(|(a, b)| b <= a) {
                return false;
            }
        }
        if same_stream(&self.previous, report) {
            let old = data(&self.previous)["report_sequence"].as_u64();
            let next = data(report)["report_sequence"].as_u64();
            if old.zip(next).is_some_and(|(a, b)| b <= a) {
                return false;
            }
        }
        timestamp(report)
            .zip(timestamp(&self.previous))
            .is_some_and(|(a, b)| a > b)
    }
    pub fn observe(&mut self, report: Value, evaluator: bool, bins: &mut BTreeMap<i64, Bucket>) {
        let previous = if same_stream(&self.previous, &report) {
            Some(self.previous.clone())
        } else {
            baseline(&report)
        };
        if let Some(first) = previous.as_ref().and_then(timestamp) {
            self.first = self.first.min(first.timestamp_millis());
        }
        self.last = self
            .last
            .max(timestamp(&report).unwrap().timestamp_millis());
        let next = level_for(self.first, self.last);
        if next > self.level {
            let factor = 1i64 << (next - self.level);
            let mut merged = BTreeMap::<i64, Bucket>::new();
            for (key, value) in std::mem::take(bins) {
                merged
                    .entry(key.div_euclid(factor))
                    .and_modify(|v| v.combine(&value))
                    .or_insert(value);
            }
            *bins = merged;
            self.level = next;
        }
        if let Some(first) = previous {
            interval(
                &first,
                &report,
                evaluator,
                [self.first, self.last],
                width(self.level),
                bins,
                Some(&mut self.all),
            );
        }
        self.traffic.observe(
            data(&report),
            evaluator,
            timestamp(&report).unwrap().timestamp_millis(),
        );
        self.previous = report;
    }
}

pub(crate) fn namespace(measurement: &mut Measurements, run: i32) {
    measurement.traffic = std::mem::take(&mut measurement.traffic)
        .into_iter()
        .map(|((r, n), v)| ((r, format!("{run}:{n}")), v))
        .collect();
    measurement.workers = std::mem::take(&mut measurement.workers)
        .into_iter()
        .map(|((role, name), v)| ((role, format!("{run}:{name}")), v))
        .collect();
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod traffic_tests;
