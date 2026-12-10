//! Activity traces drawn from stored task bins: one step per bin, clipped to the
//! viewport. Bins without valid measurements are gaps, never zeros.
use super::*;
use crate::performance::series::{self, Bin};
use crate::server::panels::{PlotPoint, PlotSeries, PlotXAxis};

fn series(id: &str, label: &str, color: &str) -> PlotSeries {
    PlotSeries {
        id: id.into(),
        label: label.into(),
        color: Some(color.into()),
        smooth: Some(false),
        points: Vec::new(),
    }
}

/// Mean report spacing per role, from the bins' reporting intervals.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::server) struct Cadence {
    intervals: f64,
    total_seconds: f64,
}

pub(in crate::server) struct Graphs {
    bounds: [i64; 2],
    bins: Vec<Bin>,
}

/// Append one step, starting a new segment after unobserved time.
fn step(line: &mut PlotSeries, bin: &Bin, value: Option<f64>, last: &mut Option<i64>) {
    let Some(y) = value.filter(|v| v.is_finite()) else {
        *last = None;
        return;
    };
    let gap = last.is_none_or(|end| bin.from > end + 1);
    line.points.push(PlotPoint {
        x: bin.from as f64,
        y,
        break_before: gap.then_some(true),
        ..Default::default()
    });
    line.points.push(PlotPoint {
        x: bin.to as f64,
        y,
        ..Default::default()
    });
    *last = Some(bin.to);
}

impl Graphs {
    pub(in crate::server) fn new(bounds: [i64; 2], bins: Vec<Bin>) -> Self {
        let bins = bins.iter().filter_map(|b| b.clipped(bounds)).collect();
        Self { bounds, bins }
    }

    pub(in crate::server) fn cadence(&self) -> [Cadence; 2] {
        let mut out: [Cadence; 2] = Default::default();
        for bin in &self.bins {
            let c = &mut out[usize::from(!bin.evaluator)];
            c.intervals += series::get(&bin.v, series::INTERVALS);
            c.total_seconds += series::worker_seconds(&bin.v);
        }
        out
    }

    pub(in crate::server) fn panels(self) -> (Vec<PanelSpec>, Vec<PanelState>) {
        let mut busy = [
            (
                "evaluator-compute",
                "Evaluator compute wall time",
                "#005f73",
            ),
            ("evaluator-io", "Evaluator I/O wall time", "#ee9b00"),
            ("sampler-compute", "Sampler compute wall time", "#7c3aed"),
            ("sampler-io", "Sampler I/O wall time", "#e76f51"),
        ]
        .map(|(id, label, color)| series(id, label, color));
        let mut traffic = [
            "Evaluators sent B/s",
            "Evaluators received B/s",
            "Sampler / aggregator sent B/s",
            "Sampler / aggregator received B/s",
        ]
        .iter()
        .zip(["#005f73", "#0a9396", "#7c3aed", "#e76f51"])
        .enumerate()
        .map(|(i, (label, color))| series(&format!("database-traffic-{i}"), label, color))
        .collect::<Vec<_>>();
        let mut rate = series("accepted-rate", "Accepted samples / s", "#0a9396");
        let mut last = [None; 9];
        for bin in &self.bins {
            let role = usize::from(!bin.evaluator);
            let values = series::busy(&bin.v);
            for lane in 0..2 {
                step(
                    &mut busy[role * 2 + lane],
                    bin,
                    values[lane],
                    &mut last[role * 2 + lane],
                );
            }
            if !bin.evaluator {
                step(&mut rate, bin, series::rate(&bin.v), &mut last[4]);
            }
            let bytes = series::traffic(&bin.v).totals();
            let seconds = (bin.to - bin.from) as f64 / 1000.;
            let used = series::get(&bin.v, series::TRAFFIC_MS) > 0. && seconds > 0.;
            for direction in 0..2 {
                step(
                    &mut traffic[role * 2 + direction],
                    bin,
                    used.then(|| bytes[direction] / seconds),
                    &mut last[5 + role * 2 + direction],
                );
            }
        }
        let mut panels = Vec::new();
        let mut states = Vec::new();
        let bounds = [self.bounds[0] as f64, self.bounds[1] as f64];
        for (id, label, series, percent) in [
            (
                "busy_history",
                "Compute and I/O wall time (%)",
                busy.to_vec(),
                true,
            ),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn bin(evaluator: bool, from: i64, to: i64, compute: f64) -> Bin {
        let mut v = vec![0.; series::LEN];
        v[series::WORKER_MS] = (to - from) as f64;
        v[series::ELAPSED] = (to - from) as f64 / 1000.;
        v[series::COMPUTE] = compute * (to - from) as f64 / 1000.;
        Bin {
            evaluator,
            from,
            to,
            v,
        }
    }

    #[test]
    fn steps_are_clipped_and_gaps_break_lines() {
        let graphs = Graphs::new(
            [1000, 9000],
            vec![
                bin(true, 0, 2000, 0.5),
                bin(true, 2000, 4000, 0.25),
                bin(true, 6000, 8000, 1.),
            ],
        );
        let (_, states) = graphs.panels();
        let PanelState::MultiTimeseries { series, .. } = &states[0] else {
            panic!()
        };
        let points = &series[0].points;
        assert_eq!(points.len(), 6);
        assert_eq!((points[0].x, points[0].y), (1000., 50.));
        assert_eq!(points[0].break_before, Some(true));
        assert_eq!(points[2].break_before, None);
        assert_eq!(points[4].break_before, Some(true), "unobserved time");
        assert!(series[2].points.is_empty(), "no sampler reports");
    }

    #[test]
    fn unavailable_activity_is_a_gap() {
        let mut missing = bin(true, 2000, 4000, 0.);
        missing.v[series::ELAPSED] = 0.;
        let graphs = Graphs::new(
            [0, 6000],
            vec![bin(true, 0, 2000, 1.), missing, bin(true, 4000, 6000, 1.)],
        );
        let (_, states) = graphs.panels();
        let PanelState::MultiTimeseries { series, .. } = &states[0] else {
            panic!()
        };
        assert_eq!(series[0].points.len(), 4);
        assert_eq!(series[0].points[2].break_before, Some(true));
    }
}
