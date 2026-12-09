//! Interval summaries use the same clipped counter differences as the graphs.
use super::*;

use std::collections::BTreeMap;

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Mean {
    total: f64,
    weight: f64,
    invalid: bool,
}

impl Mean {
    fn add(&mut self, value: Option<f64>, weight: f64) {
        if let Some(value) = value {
            self.total += value * weight;
            self.weight += weight;
        } else {
            self.invalid = true;
        }
    }

    pub(crate) fn value(&self) -> Option<f64> {
        (!self.invalid && self.weight > 0.0).then(|| self.total / self.weight)
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Worker {
    pub busy: [Mean; 2],
    pub seconds: f64,
    samples: f64,
    costs: [Option<f64>; 5],
    invalid: bool,
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            busy: Default::default(),
            seconds: 0.0,
            samples: 0.0,
            costs: [Some(0.0); 5],
            invalid: false,
        }
    }
}

impl Worker {
    pub(crate) fn row(&self, name: &str) -> Vec<Value> {
        let mut row = vec![
            json!(name),
            json!(self.busy[0].value()),
            json!(self.busy[1].value()),
            json!((!self.invalid).then_some(self.samples)),
        ];
        row.extend(self.costs.iter().map(|cost| {
            json!(
                cost.filter(|_| !self.invalid && self.samples > 0.0)
                    .map(|total| total * 1e6 / self.samples)
            )
        }));
        row
    }
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Moments {
    pub count: u64,
    pub mean: f64,
    pub m2: Option<f64>,
    pub max: Option<f64>,
}
impl Combine for Moments {
    fn combine(&mut self, b: &Self) {
        if b.count == 0 {
            return;
        }
        let total = self.count.saturating_add(b.count);
        let delta = b.mean - self.mean;
        self.m2 = if self.count == 0 {
            b.m2
        } else {
            self.m2.zip(b.m2).map(|(left, right)| {
                left + right + delta * delta * self.count as f64 * b.count as f64 / total as f64
            })
        };
        self.mean += delta * b.count as f64 / total as f64;
        self.count = total;
        if let Some(v) = b.max {
            self.max = Some(self.max.map_or(v, |a| a.max(v)));
        }
    }
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Measurements {
    #[serde(default, with = "crate::performance::pairs")]
    pub traffic: BTreeMap<(bool, String), super::traffic::View>,
    pub busy: [Mean; 4],
    pub rate: Mean,
    accepted_samples: f64,
    #[serde(with = "crate::performance::pairs")]
    pub workers: BTreeMap<(bool, String), Worker>,
    pub timings: BTreeMap<String, (u64, f64)>,
    #[serde(default)]
    pub timing_moments: BTreeMap<String, Moments>,
}

impl Measurements {
    pub(crate) fn observe_coarse(&mut self, bucket: &Bucket, name: &str, evaluator: bool) {
        let role = usize::from(!evaluator);
        let worker = self.workers.entry((evaluator, name.into())).or_default();
        worker.seconds += (bucket.to - bucket.from) as f64 / 1000.;
        worker.invalid = true;
        for index in 0..2 {
            let lane = &bucket.lanes[role * 2 + index];
            self.busy[role * 2 + index].add(lane.value(), lane.weight);
            worker.busy[index].add(lane.value(), lane.weight);
        }
        if !evaluator {
            let lane = &bucket.lanes[4];
            self.rate.add(lane.value(), lane.weight);
            self.accepted_samples += lane.sum;
        }
    }
    pub(crate) fn campaign_rate(&mut self, seconds: f64) {
        if self.rate.weight > 0.0 {
            self.rate.total = self.accepted_samples;
            self.rate.weight = seconds;
        }
    }

    pub(crate) fn observe(&mut self, interval: &Interval<'_>, fraction: f64, whole: bool) {
        let evaluator = interval.evaluator;
        let worker = self
            .workers
            .entry((
                evaluator,
                interval.last["worker_id"].as_str().unwrap().into(),
            ))
            .or_default();
        let count = interval.delta(if evaluator {
            "/samples_evaluated"
        } else {
            "/completed_samples_total"
        });
        let seconds = interval.seconds * fraction;
        worker.seconds += seconds;
        worker.samples += count.unwrap_or(0.0) * fraction;
        worker.invalid |= count.is_none();
        for (index, lane) in ["compute", "io"].into_iter().enumerate() {
            let value = count.and_then(|_| interval.busy_percent(lane));
            let weight = interval.busy_seconds().unwrap_or(interval.seconds) * fraction;
            self.busy[usize::from(!evaluator) * 2 + index].add(value, weight);
            worker.busy[index].add(value, weight);
        }
        if evaluator {
            for (index, key) in [
                "evaluate_seconds",
                "materialize_seconds",
                "fetch_wait_seconds",
                "submit_seconds",
                "submit_wait_seconds",
            ]
            .iter()
            .enumerate()
            {
                worker.costs[index] = worker.costs[index]
                    .zip(interval.delta(&format!("/cumulative/{key}")))
                    .map(|(total, delta)| total + delta * fraction);
            }
        } else {
            self.accepted_samples += count.unwrap_or(0.0) * fraction;
            self.rate.add(count.map(|n| n / interval.seconds), seconds);
            // These are reset-on-publication observations, not cumulative counters.
            // Only include complete reporting intervals; never invent fractional operations.
            if whole && count.is_some() {
                for (prefix, metrics) in [
                    ("/sampler", &data(interval.last)["sampler"]),
                    ("/queue/rolling", &data(interval.last)["queue"]["rolling"]),
                ] {
                    for (key, metric) in metrics.as_object().into_iter().flatten() {
                        if let (Some(n), Some(total)) =
                            (metric["count"].as_u64(), finite(&metric["total"]))
                        {
                            let entry = self.timings.entry(format!("{prefix}/{key}")).or_default();
                            entry.0 = entry.0.saturating_add(n);
                            entry.1 += total;
                            if n > 0 {
                                self.timing_moments
                                    .entry(format!("{prefix}/{key}"))
                                    .or_default()
                                    .combine(&Moments {
                                        count: n,
                                        mean: total / n as f64,
                                        m2: if n == 1 {
                                            Some(0.)
                                        } else {
                                            metric["std_dev"].as_f64().map(|v| v.powi(2) * n as f64)
                                        },
                                        max: finite(&metric["max"]),
                                    });
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Combine for Mean {
    fn combine(&mut self, other: &Self) {
        self.total += other.total;
        self.weight += other.weight;
        self.invalid |= other.invalid;
    }
}
impl Combine for Worker {
    fn combine(&mut self, other: &Self) {
        for (a, b) in self.busy.iter_mut().zip(&other.busy) {
            a.combine(b);
        }
        self.seconds += other.seconds;
        self.samples += other.samples;
        self.invalid |= other.invalid;
        for (a, b) in self.costs.iter_mut().zip(&other.costs) {
            *a = a.zip(*b).map(|(a, b)| a + b);
        }
    }
}
impl Combine for Measurements {
    fn combine(&mut self, other: &Self) {
        for (key, value) in &other.traffic {
            self.traffic.entry(key.clone()).or_default().combine(value);
        }
        for (a, b) in self.busy.iter_mut().zip(&other.busy) {
            a.combine(b);
        }
        self.rate.combine(&other.rate);
        self.accepted_samples += other.accepted_samples;
        for (key, value) in &other.workers {
            self.workers.entry(key.clone()).or_default().combine(value);
        }
        for (key, moments) in &other.timing_moments {
            self.timing_moments
                .entry(key.clone())
                .or_default()
                .combine(moments);
        }
        for (key, (count, total)) in &other.timings {
            let v = self.timings.entry(key.clone()).or_default();
            v.0 = v.0.saturating_add(*count);
            v.1 += total;
        }
    }
}
