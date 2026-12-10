//! Durable task performance statistics. Independent of dashboard presentation.
//!
//! A worker publishes cumulative counters. Each accepted report closes one
//! interval since its previous report (or since its epoch's explicit baseline);
//! [`series`] turns that interval into additive vectors that PostgreSQL sums
//! into per-task time bins and per-worker accumulators.
use chrono::{DateTime, Utc};
use serde_json::Value;
pub(crate) mod series;
pub(crate) mod traffic;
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

/// The recent task window kept at the finest (2-second) resolution.
pub(crate) const WINDOW_MS: i64 = 300_000;
/// Width of the finest bins.
pub(crate) const BASE_MS: i64 = 2000;

/// Reports of one stream share an epoch, a node, a task and a task generation.
pub(crate) fn same_stream(a: &Value, b: &Value) -> bool {
    ["epoch", "node_uuid", "task_id", "task_generation"]
        .iter()
        .all(|k| a[k] == b[k])
        && a["node_uuid"].is_string()
        && a["epoch"].is_string()
        && a["task_id"].is_string()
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

fn started(metrics: &Value) -> Option<DateTime<Utc>> {
    metrics["epoch_started_at"].as_str()?.parse().ok()
}

/// Whether `metrics` may follow the stored `previous` report. A delayed report of
/// an older epoch never reopens after its successor; sequences are strictly
/// increasing within a stream. The server additionally requires a later time.
pub(crate) fn accepts(previous: Option<&Value>, metrics: &Value) -> bool {
    if !valid_context(metrics) {
        return false;
    }
    let Some(previous) = previous.map(data) else {
        return true;
    };
    if same_stream(previous, metrics) {
        let old = previous["report_sequence"].as_u64();
        let next = metrics["report_sequence"].as_u64();
        !old.zip(next).is_some_and(|(a, b)| b <= a)
    } else {
        !started(previous)
            .zip(started(metrics))
            .is_some_and(|(a, b)| b <= a)
    }
}

/// The counters at an epoch's explicit start: zero activity and the stated
/// progress baseline. Current reports always carry both.
pub(crate) fn baseline(metrics: &Value) -> Value {
    let mut base = metrics.clone();
    base["busy"] = serde_json::json!({"elapsed_seconds":0.,"compute_seconds":0.,"io_seconds":0.});
    base["samples_evaluated"] = serde_json::json!(0);
    base["completed_samples_total"] = metrics["progress_baseline"].clone();
    if let Some(c) = base["cumulative"].as_object_mut() {
        for v in c.values_mut() {
            *v = serde_json::json!(0.);
        }
    }
    base
}

/// Width of history bins at `level`; the schema's `perf_level` keeps at most
/// 600 bins per role.
pub(crate) fn width(level: u32) -> i64 {
    BASE_MS.saturating_mul(1i64.checked_shl(level).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests;
