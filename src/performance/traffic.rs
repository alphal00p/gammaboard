//! Resource usage is independent of recoverable integration progress. One bounded
//! ledger per task/worker survives rollback; no per-transfer rows are created.
use super::{Combine, GRAPH_BINS, WINDOW_MS, level_for, width};
use crate::database_traffic::Report;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub categories: [[f64; 4]; 4],
    pub samples: f64,
}
impl Stats {
    pub fn scaled(&self, f: f64) -> Self {
        Self {
            categories: self.categories.map(|c| c.map(|v| v * f)),
            samples: self.samples * f,
        }
    }
    pub fn totals(&self) -> [f64; 4] {
        let mut out = [0.; 4];
        for c in self.categories {
            for (a, b) in out.iter_mut().zip(c) {
                *a += b;
            }
        }
        out
    }
    pub fn empty(&self) -> bool {
        self.samples == 0. && self.categories.iter().flatten().all(|v| v.abs() < 1e-12)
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Segment {
    pub from: i64,
    pub to: i64,
    pub stats: Stats,
}
impl Segment {
    pub fn clip(&self, range: [i64; 2]) -> Option<Self> {
        let from = self.from.max(range[0]);
        let to = self.to.min(range[1]);
        (to > from).then(|| Self {
            from,
            to,
            stats: self
                .stats
                .scaled((to - from) as f64 / (self.to - self.from).max(1) as f64),
        })
    }
    fn combine(&mut self, b: &Self) {
        self.from = self.from.min(b.from);
        self.to = self.to.max(b.to);
        self.stats.combine(&b.stats);
    }
}
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Ledger {
    previous: Option<Report>,
    sample_epoch: String,
    previous_samples: i64,
    pub first: Option<i64>,
    pub last: Option<i64>,
    pub all: Stats,
    level: u32,
    pub bins: BTreeMap<i64, Segment>,
    pub recent: VecDeque<Segment>,
}
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct View {
    pub total: Stats,
    pub selected: Stats,
    pub span: Option<[i64; 2]>,
}
impl Combine for View {
    fn combine(&mut self, b: &Self) {
        self.total.combine(&b.total);
        self.selected.combine(&b.selected);
        if let Some([a, b]) = b.span {
            self.span = Some(self.span.map_or([a, b], |[x, y]| [a.min(x), b.max(y)]));
        }
    }
}
impl Ledger {
    pub fn observe(&mut self, report: &Value, evaluator: bool, at: i64) {
        let Ok(current) = serde_json::from_value::<Report>(report["database_traffic"].clone())
        else {
            return;
        };
        let started = current.started_at.timestamp_millis().min(at);
        if current.epoch.is_empty() {
            return;
        }
        let same = self
            .previous
            .as_ref()
            .is_some_and(|p| p.epoch == current.epoch);
        if self
            .previous
            .as_ref()
            .is_some_and(|p| !same && p.started_at >= current.started_at)
        {
            return;
        }
        if same && self.last.is_some_and(|last| at <= last) {
            return;
        }
        let mut delta = Stats::default();
        for (i, c) in current.categories.iter().enumerate() {
            let old = if same {
                self.previous.as_ref().unwrap().categories[i]
            } else {
                Default::default()
            };
            for (j, (next, prev)) in [c.sent, c.received, c.reads, c.writes]
                .into_iter()
                .zip([old.sent, old.received, old.reads, old.writes])
                .enumerate()
            {
                let Some(d) = next.checked_sub(prev) else {
                    return;
                };
                delta.categories[i][j] = d as f64;
            }
        }
        let epoch = report["epoch"].as_str().unwrap_or_default();
        let samples = report[if evaluator {
            "samples_evaluated"
        } else {
            "completed_samples_total"
        }]
        .as_i64()
        .unwrap_or(0);
        let baseline = if self.sample_epoch == epoch {
            self.previous_samples
        } else if evaluator {
            0
        } else {
            report["progress_baseline"].as_i64().unwrap_or(0)
        };
        delta.samples = samples.saturating_sub(baseline).max(0) as f64;
        let from = if same {
            self.last.unwrap_or(started)
        } else {
            started
        };
        // Preserve even a first report issued in the same millisecond as startup.
        let from = from.min(at - 1);
        self.first = Some(self.first.map_or(from, |v| v.min(from)));
        self.last = Some(at);
        self.all.combine(&delta);
        self.previous = Some(current);
        self.sample_epoch = epoch.into();
        self.previous_samples = samples;
        let segment = Segment {
            from,
            to: at,
            stats: delta,
        };
        self.recent.push_back(segment.clone());
        while self.recent.front().is_some_and(|s| s.to <= at - WINDOW_MS) {
            self.recent.pop_front();
        }
        // Forced reports may exceed the ordinary 2-second cadence. Coalesce the
        // oldest recent intervals rather than permit a burst to grow storage.
        while self.recent.len() > GRAPH_BINS {
            let mut first = self.recent.pop_front().unwrap();
            first.combine(&self.recent.pop_front().unwrap());
            self.recent.push_front(first);
        }
        let next = level_for(self.first.unwrap(), at);
        if next > self.level {
            let factor = 1i64 << (next - self.level);
            let mut bins = BTreeMap::<i64, Segment>::new();
            for (key, value) in std::mem::take(&mut self.bins) {
                bins.entry(key.div_euclid(factor))
                    .and_modify(|s| s.combine(&value))
                    .or_insert(value);
            }
            self.bins = bins;
            self.level = next;
        }
        let step = width(self.level);
        for k in from.div_euclid(step)..=(at - 1).div_euclid(step) {
            let s = segment.clip([k * step, (k + 1) * step]).unwrap();
            self.bins
                .entry(k)
                .and_modify(|a| a.combine(&s))
                .or_insert(s);
        }
    }
    pub fn view(&self, range: [i64; 2]) -> View {
        let selected = if self
            .first
            .zip(self.last)
            .is_some_and(|(a, b)| range[0] <= a && range[1] >= b)
        {
            self.all.clone()
        } else {
            let mut total = Stats::default();
            for s in self.segments(range) {
                total.combine(&s.stats);
            }
            total
        };
        View {
            total: self.all.clone(),
            selected,
            span: if range == [i64::MIN, i64::MAX] {
                self.first.zip(self.last).map(|(a, b)| [a, b])
            } else {
                Some(range)
            },
        }
    }
    pub fn segments(&self, range: [i64; 2]) -> Vec<Segment> {
        if self.last.is_some_and(|last| range[0] >= last - WINDOW_MS) {
            self.recent.iter().filter_map(|s| s.clip(range)).collect()
        } else {
            self.bins.values().filter_map(|s| s.clip(range)).collect()
        }
    }
}

pub(crate) fn rows(views: &BTreeMap<(bool, String), View>, seconds: f64) -> Value {
    let span = views
        .values()
        .filter_map(|v| v.span)
        .reduce(|[a, b], [c, d]| [a.min(c), b.max(d)]);
    let seconds = span.map_or(seconds, |[a, b]| (b - a).max(0) as f64 / 1000.);
    let mut roles = [View::default(), View::default()];
    let mut present = [false; 2];
    let mut workers = Vec::new();
    for ((evaluator, name), view) in views {
        let i = usize::from(!evaluator);
        present[i] = true;
        roles[i].combine(view);
        if name != "*" {
            workers.push(json!({"worker":name,"role":if *evaluator {"evaluator"}else{"sampler_aggregator"},"total":view.total,"selected":view.selected,"seconds":seconds}));
        }
    }
    json!({"roles":roles.into_iter().enumerate().filter(|(i,_)|present[*i]).map(|(i,v)|json!({"role":if i==0 {"evaluator"}else{"sampler_aggregator"},"total":v.total,"selected":v.selected,"seconds":seconds})).collect::<Vec<_>>(),"workers":workers})
}

/// Store the bounded numeric ledger compactly inside the existing worker row.
/// Without this, every report would fetch/rewrite hundreds of JSON graph bins.
pub(crate) mod storage {
    use super::Ledger;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::io::{Read, Write};
    pub fn serialize<S: Serializer>(value: &Ledger, s: S) -> Result<S::Ok, S::Error> {
        let bytes = rmp_serde::to_vec_named(value).map_err(serde::ser::Error::custom)?;
        let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zip.write_all(&bytes).map_err(serde::ser::Error::custom)?;
        let bytes = zip.finish().map_err(serde::ser::Error::custom)?;
        let mut text = String::with_capacity(bytes.len() * 2 + 3);
        text.push_str("v1:");
        const HEX: &[u8] = b"0123456789abcdef";
        for byte in bytes {
            text.push(HEX[(byte >> 4) as usize] as char);
            text.push(HEX[(byte & 15) as usize] as char);
        }
        text.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Ledger, D::Error> {
        let text = String::deserialize(d)?;
        let text = text
            .strip_prefix("v1:")
            .ok_or_else(|| serde::de::Error::custom("unsupported traffic ledger"))?;
        if !text.len().is_multiple_of(2) || text.len() > 4 * 1024 * 1024 {
            return Err(serde::de::Error::custom("invalid traffic ledger size"));
        }
        let bytes = text
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                std::str::from_utf8(c)
                    .ok()
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
                    .ok_or_else(|| serde::de::Error::custom("invalid traffic ledger encoding"))
            })
            .collect::<Result<Vec<u8>, D::Error>>()?;
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(bytes.as_slice())
            .take(2 * 1024 * 1024 + 1)
            .read_to_end(&mut out)
            .map_err(serde::de::Error::custom)?;
        if out.len() > 2 * 1024 * 1024 {
            return Err(serde::de::Error::custom(
                "traffic ledger exceeds size limit",
            ));
        }
        rmp_serde::from_slice(&out).map_err(serde::de::Error::custom)
    }
}
