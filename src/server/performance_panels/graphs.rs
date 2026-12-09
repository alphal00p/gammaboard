//! Four activity traces, averaged over reporting worker-time in bounded display bins.
use super::*;
use crate::server::panels::{PlotPoint, PlotSeries, PlotXAxis};
use crate::server::resources::Combine;
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::server) fn identity(row: &Value) -> Option<(&str, &str, &str, &str)> {
    let metrics = data(row);
    Some((
        row["worker_id"].as_str()?,
        metrics["node_uuid"].as_str()?,
        epoch(row)?,
        metrics["task_id"].as_str()?,
    ))
}

fn series(id: &str, label: &str, color: &str) -> PlotSeries {
    PlotSeries {
        id: id.into(),
        label: label.into(),
        color: Some(color.into()),
        smooth: Some(false),
        points: Vec::new(),
    }
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Bin {
    weighted: f64,
    seconds: f64,
    invalid: bool,
    identities: BTreeSet<String>,
    ranges: Vec<[f64; 2]>,
    from: Option<f64>,
    to: f64,
}

// Intersect each measured interval with the bin; never fill unobserved time with zeros.
fn add_interval(
    bins: &mut [Bin],
    bounds: [f64; 2],
    from: f64,
    to: f64,
    percent: Option<f64>,
    measured_seconds: f64,
    group: &str,
) {
    let width = (bounds[1] - bounds[0]) / bins.len() as f64;
    let first = (((from - bounds[0]) / width).floor().max(0.0) as usize).min(bins.len());
    let last = (((to - bounds[0]) / width).ceil().max(0.0) as usize).min(bins.len());
    for (index, bin) in bins.iter_mut().enumerate().take(last).skip(first) {
        let start = from.max(bounds[0] + index as f64 * width);
        let end = to.min(bounds[0] + (index + 1) as f64 * width);
        if end <= start {
            continue;
        }
        bin.identities.insert(group.to_owned());
        // Maintain the union, not one allocation per worker snapshot. Out-of-order
        // interval starts are possible when workers publish at different cadences.
        let mut range = [start, end];
        bin.ranges.retain(|existing| {
            if existing[1] + 1.0 < range[0] || existing[0] > range[1] + 1.0 {
                return true;
            }
            range[0] = range[0].min(existing[0]);
            range[1] = range[1].max(existing[1]);
            false
        });
        bin.ranges.push(range);
        bin.ranges.sort_by(|a, b| a[0].total_cmp(&b[0]));
        bin.from = Some(bin.from.map_or(start, |v| v.min(start)));
        bin.to = bin.to.max(end);
        if let Some(value) = percent {
            let weight = measured_seconds * (end - start) / (to - from);
            bin.weighted += value * weight;
            bin.seconds += weight;
        } else {
            bin.invalid = true;
        }
    }
}

fn finish(series: &mut PlotSeries, bins: Vec<Bin>) {
    let mut previous = BTreeSet::new();
    for bin in bins {
        if bin.invalid || bin.ranges.len() != 1 || bin.seconds <= 0.0 {
            previous.clear();
            continue;
        }
        let Some(from) = bin.from else {
            continue;
        };
        let gap = previous != bin.identities
            || series.points.last().is_none_or(|last| from - last.x > 1.0);
        let value = bin.weighted / bin.seconds;
        series.points.push(PlotPoint {
            x: from,
            y: value,
            break_before: gap.then_some(true),
            ..Default::default()
        });
        series.points.push(PlotPoint {
            x: bin.to,
            y: value,
            ..Default::default()
        });
        previous = bin.identities;
    }
}

pub(in crate::server) const DISPLAY_BINS: usize = 600;

pub(in crate::server) struct Graphs {
    bounds: [f64; 2],
    bins: [Vec<Bin>; 5],
    traffic_bins: [Vec<Bin>; 4],
    previous: BTreeMap<(bool, String), Value>,
    pub(in crate::server) cadence: [Cadence; 2],
    pub(in crate::server) measurements: measurements::Measurements,
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::server) struct Cadence {
    intervals: usize,
    total_seconds: f64,
}

impl Graphs {
    pub(in crate::server) fn new(bounds: [f64; 2]) -> Self {
        Self::with_bins(bounds, DISPLAY_BINS)
    }

    pub(in crate::server) fn measurements_only(bounds: [f64; 2]) -> Self {
        Self::with_bins(bounds, 0)
    }

    fn with_bins(bounds: [f64; 2], count: usize) -> Self {
        Self {
            bounds,
            bins: std::array::from_fn(|_| (0..count).map(|_| Bin::default()).collect()),
            traffic_bins: std::array::from_fn(|_| (0..count).map(|_| Bin::default()).collect()),
            previous: BTreeMap::new(),
            cadence: Default::default(),
            measurements: Default::default(),
        }
    }

    // Feed each role in timestamp order, including one snapshot on either side
    // of the viewport. Memory is bounded by display bins and worker count.
    pub(in crate::server) fn observe(&mut self, row: Value, evaluator: bool) {
        let Some(worker) = row["worker_id"].as_str() else {
            return;
        };
        let key = (evaluator, worker.to_owned());
        let Some(previous) = self.previous.insert(key.clone(), row.clone()) else {
            return;
        };
        if identity(&previous).is_none() || identity(&previous) != identity(&row) {
            return;
        }
        let (Some(from), Some(to)) = (timestamp(&previous), timestamp(&row)) else {
            return;
        };
        let start = from.timestamp_millis() as f64;
        let end = to.timestamp_millis() as f64;
        let seconds = (end - start) / 1000.0;
        if seconds <= 0.0 || end <= self.bounds[0] || start >= self.bounds[1] {
            return;
        }
        let interval = Interval {
            first: &previous,
            last: &row,
            seconds,
            evaluator,
        };
        let overlap = end.min(self.bounds[1]) - start.max(self.bounds[0]);
        self.measurements.observe(
            &interval,
            overlap / (end - start),
            start >= self.bounds[0] && end <= self.bounds[1],
        );
        if self.bins[0].is_empty() {
            return;
        }
        let group = row["_group"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                serde_json::to_string(&(row.get("run_id"), identity(&row))).unwrap()
            });
        let count = interval.delta(if evaluator {
            "/samples_evaluated"
        } else {
            "/completed_samples_total"
        });
        let cadence = &mut self.cadence[usize::from(!evaluator)];
        cadence.intervals += 1;
        cadence.total_seconds += seconds;
        for (lane_index, lane) in ["compute", "io"].into_iter().enumerate() {
            add_interval(
                &mut self.bins[usize::from(!evaluator) * 2 + lane_index],
                self.bounds,
                start,
                end,
                count.and_then(|_| interval.busy_percent(lane)),
                interval.busy_seconds().unwrap_or(seconds),
                &group,
            );
        }
        if !evaluator {
            add_interval(
                &mut self.bins[4],
                self.bounds,
                start,
                end,
                count.map(|v| v / seconds),
                seconds,
                &group,
            );
        }
    }

    pub(in crate::server) fn observe_traffic(
        &mut self,
        s: &crate::performance::traffic::Segment,
        evaluator: bool,
    ) {
        let totals = s.stats.totals();
        let seconds = (s.to - s.from) as f64 / 1000.;
        if seconds <= 0. {
            return;
        }
        for (direction, bytes) in totals[..2].iter().enumerate() {
            add_interval(
                &mut self.traffic_bins[usize::from(!evaluator) * 2 + direction],
                self.bounds,
                s.from as f64,
                s.to as f64,
                Some(bytes / seconds),
                seconds,
                "traffic",
            );
        }
    }
    pub(in crate::server) fn merge_graphs(&mut self, other: Self) {
        for (a, b) in self.traffic_bins.iter_mut().zip(other.traffic_bins) {
            for (a, b) in a.iter_mut().zip(b) {
                a.combine(&b);
            }
        }
        for (a, b) in self.bins.iter_mut().zip(other.bins) {
            for (a, b) in a.iter_mut().zip(b) {
                a.combine(&b);
            }
        }
        for (a, b) in self.cadence.iter_mut().zip(other.cadence) {
            a.intervals += b.intervals;
            a.total_seconds += b.total_seconds;
        }
    }
    pub(in crate::server) fn observe_compact(
        &mut self,
        bucket: &crate::performance::Bucket,
        group: &str,
    ) {
        // A compact bin cannot reconstruct a gap within its span. Keep it a
        // gap rather than drawing a continuous interval through unknown time.
        if bucket.covered_ms + 1. < (bucket.to - bucket.from) as f64 {
            return;
        }
        for (bins, lane) in self.bins.iter_mut().zip(&bucket.lanes) {
            if lane.weight > 0. || lane.missing {
                add_interval(
                    bins,
                    self.bounds,
                    bucket.from as f64,
                    bucket.to as f64,
                    lane.value(),
                    lane.weight,
                    group,
                );
            }
        }
    }

    pub(in crate::server) fn panels(self) -> (Vec<PanelSpec>, Vec<PanelState>) {
        let mut panels = Vec::new();
        let mut states = Vec::new();
        let bounds = self.bounds;
        let [ec, ei, sc, si, rates] = self.bins;
        let mut busy = Vec::new();
        for (id, label, color, bins) in [
            (
                "evaluator-compute",
                "Evaluator compute wall time",
                "#005f73",
                ec,
            ),
            ("evaluator-io", "Evaluator I/O wall time", "#ee9b00", ei),
            (
                "sampler-compute",
                "Sampler compute wall time",
                "#7c3aed",
                sc,
            ),
            ("sampler-io", "Sampler I/O wall time", "#e76f51", si),
        ] {
            let mut line = series(id, label, color);
            finish(&mut line, bins);
            busy.push(line);
        }
        let mut traffic = Vec::new();
        for (i, mut bins) in self.traffic_bins.into_iter().enumerate() {
            // Sum endpoint rates over wall time, rather than averaging workers.
            for bin in &mut bins {
                bin.seconds = bin.ranges.iter().map(|r| (r[1] - r[0]) / 1000.).sum();
            }
            let mut line = series(
                &format!("database-traffic-{i}"),
                [
                    "Evaluators sent B/s",
                    "Evaluators received B/s",
                    "Sampler / aggregator sent B/s",
                    "Sampler / aggregator received B/s",
                ][i],
                ["#005f73", "#0a9396", "#7c3aed", "#e76f51"][i],
            );
            finish(&mut line, bins);
            traffic.push(line);
        }
        let mut rate = series("accepted-rate", "Accepted samples / s", "#0a9396");
        finish(&mut rate, rates);
        for (id, label, series, percent) in [
            ("busy_history", "Compute and I/O wall time (%)", busy, true),
            (
                "accepted_rate_history",
                "Accepted samples / s",
                vec![rate],
                false,
            ),
            (
                "database_traffic_history",
                "Database payload traffic (B/s)",
                traffic,
                false,
            ),
        ] {
            if id == "database_traffic_history" && series.iter().all(|s| s.points.is_empty()) {
                continue;
            }
            add_panel(
                &mut panels,
                &mut states,
                id,
                label,
                PanelKind::MultiTimeseries,
                PanelState::MultiTimeseries {
                    panel_id: id.into(),
                    x_axis: PlotXAxis::WallTime,
                    series,
                    x_range: Some(bounds),
                    y_range: percent.then_some([0.0, 100.0]),
                },
            );
        }
        (panels, states)
    }
}

impl Combine for Bin {
    fn combine(&mut self, other: &Self) {
        self.weighted += other.weighted;
        self.seconds += other.seconds;
        self.invalid |= other.invalid;
        self.identities.extend(other.identities.iter().cloned());
        self.ranges.extend(other.ranges.iter().copied());
        self.ranges.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let mut merged: Vec<[f64; 2]> = Vec::new();
        for range in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut().filter(|last| last[1] + 1.0 >= range[0]) {
                last[1] = last[1].max(range[1]);
            } else {
                merged.push(range);
            }
        }
        self.ranges = merged;
        if let Some(from) = other.from {
            self.from = Some(self.from.map_or(from, |v| v.min(from)));
        }
        self.to = self.to.max(other.to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_binning_preserves_a_gap_inside_one_display_bin() {
        let mut bins = vec![Bin::default(), Bin::default()];
        add_interval(&mut bins, [0.0, 2000.0], 0.0, 300.0, Some(50.0), 0.3, "0");
        add_interval(&mut bins, [0.0, 2000.0], 700.0, 2000.0, Some(0.0), 1.3, "1");
        let mut line = series("test", "test", "#000000");
        finish(&mut line, bins);
        assert_eq!(line.points.len(), 2);
        assert_eq!(line.points[0].x, 1000.0);
        assert_eq!(line.points[0].y, 0.0);
        assert_eq!(line.points[0].break_before, Some(true));
    }
    #[test]
    fn overlapping_worker_intervals_fill_gaps_without_inventing_zeros() {
        let mut bins = vec![Bin::default()];
        add_interval(&mut bins, [0., 1000.], 0., 300., Some(50.), 0.3, "0");
        add_interval(&mut bins, [0., 1000.], 700., 1000., Some(50.), 0.3, "0");
        add_interval(&mut bins, [0., 1000.], 0., 1000., Some(100.), 1., "1");
        let mut line = series("test", "test", "#000");
        finish(&mut line, bins);
        assert_eq!(line.points.len(), 2);
        assert!((line.points[0].y - 81.25).abs() < 1e-9);
    }
    fn row(time: i64, elapsed: f64, compute: f64, epoch: &str) -> Value {
        json!({"worker_id":"worker", "created_at":DateTime::from_timestamp_millis(time).unwrap(),
            "metrics":{"epoch":epoch,"node_uuid":"node","task_id":"task", "samples_evaluated":elapsed,
                "busy":{"elapsed_seconds":elapsed,"compute_seconds":compute,"io_seconds":0.0}}})
    }

    #[test]
    fn zoom_uses_boundary_intervals_and_epochs_never_bridge() {
        let mut zoomed = Graphs::new([200., 300.]);
        zoomed.observe(row(0, 0., 0., "one"), true);
        zoomed.observe(row(1000, 1., 0.8, "one"), true);
        let (_, panels) = zoomed.panels();
        let PanelState::MultiTimeseries { series, .. } = &panels[0] else {
            panic!()
        };
        assert_eq!(series[0].points.len(), 2 * DISPLAY_BINS);
        assert!((series[0].points[0].y - 80.).abs() < 1e-9);
        assert!(
            series[0]
                .points
                .iter()
                .all(|p| p.x >= 200. && p.x <= 300. && p.y_min.is_none() && p.y_max.is_none())
        );

        let mut restarted = Graphs::new([0., 2000.]);
        restarted.observe(row(0, 0., 0., "one"), true);
        restarted.observe(row(1000, 1., 0.8, "two"), true);
        let (_, panels) = restarted.panels();
        let PanelState::MultiTimeseries { series, .. } = &panels[0] else {
            panic!()
        };
        assert!(series[0].points.is_empty());
    }
}
