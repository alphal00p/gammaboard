//! Exact additive integrals of recent reporting intervals. Equal millisecond
//! boundaries collapse into one event; no worker payloads reach the parent view.
use super::*;
use crate::performance::{Interval, baseline, same_stream, timestamp};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize)]
struct Event {
    // Five numerators, five weights, and reporting worker-seconds per ms.
    rates: [f64; 11],
    #[serde(default)]
    traffic: [crate::performance::traffic::Stats; 2],
    invalid: [i64; 5],
}
impl Combine for Event {
    fn combine(&mut self, b: &Self) {
        for (a, b) in self.traffic.iter_mut().zip(&b.traffic) {
            a.combine(b);
        }
        for (a, b) in self.rates.iter_mut().zip(b.rates) {
            *a += b;
        }
        for (a, b) in self.invalid.iter_mut().zip(b.invalid) {
            *a += b;
        }
    }
}
impl Event {
    fn negative(&self) -> Self {
        Self {
            rates: self.rates.map(|v| -v),
            traffic: self.traffic.each_ref().map(|v| v.scaled(-1.)),
            invalid: self.invalid.map(|v| -v),
        }
    }
    fn empty(&self) -> bool {
        self.traffic.iter().all(|v| v.empty())
            && self.rates.iter().all(|v| v.abs() < 1e-15)
            && self.invalid.iter().all(|v| *v == 0)
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Recent {
    events: BTreeMap<i64, Event>,
    workers: [BTreeMap<i64, usize>; 2],
    children: BTreeMap<i64, usize>,
}
impl Recent {
    pub fn add_traffic(&mut self, ledger: &crate::performance::traffic::Ledger, evaluator: bool) {
        for s in &ledger.recent {
            let mut event = Event::default();
            event.traffic[usize::from(!evaluator)] =
                s.stats.scaled(1. / (s.to - s.from).max(1) as f64);
            self.event(s.from, &event);
            self.event(s.to, &event.negative());
        }
    }

    fn event(&mut self, at: i64, value: &Event) {
        self.events.entry(at).or_default().combine(value);
    }
    pub fn trim(&mut self, start: i64) {
        let keep = self.events.split_off(&(start + 1));
        let mut carry = Event::default();
        for value in self.events.values() {
            carry.combine(value);
        }
        self.events = keep;
        if !carry.empty() {
            self.events.insert(start, carry);
        }
        for workers in &mut self.workers {
            *workers = workers.split_off(&(start + 1));
        }
        self.children = self.children.split_off(&(start + 1));
    }
    pub fn merge(&mut self, b: &Self, start: i64) {
        self.trim(start);
        let mut carry = Event::default();
        for (&at, value) in &b.events {
            if at <= start {
                carry.combine(value);
            } else {
                self.event(at, value);
            }
        }
        if !carry.empty() {
            self.event(start, &carry);
        }
        for (a, b) in self.workers.iter_mut().zip(&b.workers) {
            for (&at, &n) in b.range(start + 1..) {
                *a.entry(at).or_default() += n;
            }
        }
        for (&at, &n) in b.children.range(start + 1..) {
            *self.children.entry(at).or_default() += n;
        }
    }
    pub fn summary(&self, start: i64, end: i64) -> Value {
        let mut current = Event::default();
        for event in self.events.range(..=start).map(|(_, v)| v) {
            current.combine(event);
        }
        let mut sums = [0.; 11];
        let mut traffic: [crate::performance::traffic::Stats; 2] = Default::default();
        let mut invalid = [false; 5];
        let mut at = start;
        let mut integrate = |event: &Event, dt: i64| {
            if dt > 0 {
                for (a, b) in traffic.iter_mut().zip(&event.traffic) {
                    a.combine(&b.scaled(dt as f64));
                }
                for (a, b) in sums.iter_mut().zip(event.rates) {
                    *a += b * dt as f64;
                }
                for (a, b) in invalid.iter_mut().zip(event.invalid) {
                    *a |= b > 0;
                }
            }
        };
        for (&next, event) in self.events.range(start + 1..=end) {
            integrate(&current, next - at);
            current.combine(event);
            at = next;
        }
        integrate(&current, end - at);
        for value in &mut traffic {
            value.samples = value.samples.max(0.);
            for counter in value.categories.iter_mut().flatten() {
                *counter = counter.max(0.);
            }
        }
        let workers = self
            .workers
            .each_ref()
            .map(|w| w.range(start + 1..).map(|(_, n)| n).sum::<usize>());
        let values: Vec<Option<f64>> = (0..4)
            .map(|i| {
                (workers[i / 2] > 0 && !invalid[i] && sums[5 + i] > 0.)
                    .then(|| (sums[i] / sums[5 + i]).clamp(0., 100.))
            })
            .collect();
        let rate = (workers[1] > 0 && !invalid[4] && sums[9] > 0. && end > start)
            .then(|| sums[4].max(0.) / ((end - start) as f64 / 1000.));
        json!({"database_traffic_selected":traffic,"rate":rate,"busy":values,"selection":[start,end],"worker_seconds":sums[10].max(0.),
            "reporting_workers":workers.iter().sum::<usize>(),
            "reporting_children":self.children.range(start+1..).map(|(_,n)|n).sum::<usize>()})
    }
    fn interval(
        &mut self,
        first: &Value,
        last: &Value,
        evaluator: bool,
        cutoff: i64,
    ) -> Option<i64> {
        if !same_stream(first, last) {
            return None;
        }
        let (a, b) = (
            timestamp(first)?.timestamp_millis(),
            timestamp(last)?.timestamp_millis(),
        );
        if b <= a || b <= cutoff {
            return None;
        }
        let interval = Interval {
            first,
            last,
            evaluator,
            seconds: (b - a) as f64 / 1000.,
        };
        let count = interval.delta(if evaluator {
            "/samples_evaluated"
        } else {
            "/completed_samples_total"
        });
        let role = usize::from(!evaluator);
        let mut event = Event::default();
        for (index, lane) in ["compute", "io"].iter().enumerate() {
            let i = role * 2 + index;
            if let Some(value) = count.and_then(|_| interval.busy_percent(lane)) {
                event.rates[i + 5] =
                    interval.busy_seconds().unwrap_or(interval.seconds) / (b - a) as f64;
                event.rates[i] = value * event.rates[i + 5];
            } else {
                event.invalid[i] = 1;
            }
        }
        if !evaluator {
            if let Some(n) = count {
                event.rates[4] = n / (b - a) as f64;
                event.rates[9] = 0.001;
            } else {
                event.invalid[4] = 1;
            }
        }
        event.rates[10] = 0.001;
        self.event(a.max(cutoff), &event);
        self.event(b, &event.negative());
        Some(b)
    }
    pub async fn child(conn: &mut PgConnection, run: i32, end: i64) -> Result<Self, sqlx::Error> {
        let cutoff = end - crate::performance::WINDOW_MS;
        let rows:Vec<(i64,String,String,Value)>=sqlx::query_as("SELECT r.task_id,r.role,r.worker_id,r.report FROM task_performance_reports r JOIN task_performance_workers w USING(task_id,role,worker_id) WHERE w.run_id=$1 AND w.last_at>$2 ORDER BY r.task_id,r.role,r.worker_id,r.created_at,r.id")
            .bind(run).bind(chrono::DateTime::from_timestamp_millis(cutoff)).fetch_all(conn).await?;
        let mut previous = BTreeMap::new();
        let mut last = BTreeMap::<(String, String), i64>::new();
        let mut out = Self::default();
        for (task, role, worker, row) in rows {
            let key = (task, role.clone(), worker.clone());
            let evaluator = role == "evaluator";
            let old = previous
                .get(&key)
                .filter(|old| same_stream(old, &row))
                .cloned()
                .or_else(|| baseline(&row));
            if let Some(end) = old
                .as_ref()
                .and_then(|old| out.interval(old, &row, evaluator, cutoff))
            {
                last.entry((role, worker))
                    .and_modify(|t| *t = (*t).max(end))
                    .or_insert(end);
            }
            previous.insert(key, row);
        }
        for ((role, _), &at) in &last {
            *out.workers[usize::from(role != "evaluator")]
                .entry(at)
                .or_default() += 1;
        }
        if let Some(&at) = last.values().max() {
            out.children.insert(at, 1);
        }
        out.trim(cutoff);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn child(pairs: &[(bool, i64, i64, f64, f64, i64)]) -> Recent {
        let mut out = Recent::default();
        let mut end = 0;
        for (index, &(evaluator, a, b, compute, io, samples)) in pairs.iter().enumerate() {
            let row = |at, count, elapsed, c, i| {
                json!({"worker_id":format!("w{index}"),"created_at":chrono::DateTime::from_timestamp_millis(at),
                "metrics":{"epoch":"test","node_uuid":format!("n{index}"),"task_id":"1","samples_evaluated":count,"completed_samples_total":count,
                "busy":{"elapsed_seconds":elapsed,"compute_seconds":c,"io_seconds":i}}})
            };
            out.interval(
                &row(a, 0, 0., 0., 0.),
                &row(b, samples, (b - a) as f64 / 1000., compute, io),
                evaluator,
                -150000,
            )
            .unwrap();
            *out.workers[usize::from(!evaluator)].entry(b).or_default() += 1;
            end = end.max(b);
        }
        out.children.insert(end, 1);
        out
    }
    #[test]
    fn combined_recent_integrals_clip_independent_worker_intervals_exactly() {
        let a = child(&[
            (true, 90000, 150000, 30., 12., 600),
            (false, 95000, 125000, 3., 6., 150),
        ]);
        let b = child(&[
            (true, 110000, 140000, 27., 3., 300),
            (false, 120000, 150000, 6., 3., 60),
        ]);
        let mut parent = Recent::default();
        parent.merge(&a, -150000);
        parent.merge(&b, -150000);
        let value = parent.summary(120000, 150000);
        assert_eq!(value["reporting_workers"], 4);
        assert_eq!(value["reporting_children"], 2);
        assert!((value["worker_seconds"].as_f64().unwrap() - 85.).abs() < 1e-9);
        assert!((value["rate"].as_f64().unwrap() - 85. / 30.).abs() < 1e-12);
        for (i, expected) in [66., 16., 650. / 35., 400. / 35.].into_iter().enumerate() {
            assert!((value["busy"][i].as_f64().unwrap() - expected).abs() < 1e-10);
        }
        parent.trim(200000);
        let empty = parent.summary(270000, 300000);
        assert!(empty["rate"].is_null());
        assert_eq!(empty["reporting_workers"], 0);
        assert!(empty["busy"].as_array().unwrap().iter().all(Value::is_null));
    }
}
