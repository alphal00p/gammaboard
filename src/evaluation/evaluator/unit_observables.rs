//! Controlled histogram work: stable layouts, deterministic fills, known totals.
use super::UnitObservablesParams;
use crate::Point;
use crate::evaluation::observables::{
    HistogramBinSnapshot, HistogramSnapshot, HistogramSnapshotKind, HistogramStatisticsSnapshot,
    ObservablePhase, ObservableSnapshotBundle, ObservableValueTransform,
};

pub(super) fn template(config: &UnitObservablesParams) -> ObservableSnapshotBundle {
    let empty = HistogramBinSnapshot {
        x_min: None,
        x_max: None,
        bin_id: None,
        label: None,
        entry_count: 0,
        sum_weights: 0.0,
        sum_weights_squared: 0.0,
        mitigated_fill_count: 0,
    };
    let histogram = HistogramSnapshot {
        kind: HistogramSnapshotKind::Continuous,
        title: "Synthetic observable".into(),
        type_description: "AL".into(),
        phase: ObservablePhase::Real,
        value_transform: ObservableValueTransform::Identity,
        supports_misbinning_mitigation: false,
        x_min: Some(0.0),
        x_max: Some(1.0),
        sample_count: 1,
        log_x_axis: false,
        log_y_axis: false,
        discrete_min_bin_id: None,
        discrete_ordering: None,
        bins: (0..config.bins)
            .map(|i| HistogramBinSnapshot {
                x_min: Some(i as f64 / config.bins as f64),
                x_max: Some((i + 1) as f64 / config.bins as f64),
                ..empty.clone()
            })
            .collect(),
        underflow_bin: empty.clone(),
        overflow_bin: empty,
        statistics: HistogramStatisticsSnapshot {
            in_range_entry_count: config.filled_bins_per_sample,
            nan_value_count: 0,
            mitigated_pair_count: 0,
        },
    };
    ObservableSnapshotBundle {
        histograms: (0..config.histograms)
            .map(|i| (format!("synthetic_{i:06}"), histogram.clone()))
            .collect(),
    }
}

fn mix(mut key: u64) -> u64 {
    key = (key ^ (key >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    key = (key ^ (key >> 27)).wrapping_mul(0x94d049bb133111eb);
    key ^ (key >> 31)
}

pub(super) fn sample(
    template: &ObservableSnapshotBundle,
    config: &UnitObservablesParams,
    point: &Point,
    value: f64,
) -> ObservableSnapshotBundle {
    let mut result = template.clone();
    let x = point.continuous.first().copied().unwrap_or(0.0);
    let start = ((x.rem_euclid(1.0) * config.bins as f64) as usize).min(config.bins - 1);
    let key = point
        .continuous
        .iter()
        .fold(config.seed, |key, x| mix(key ^ x.to_bits()));
    for (i, histogram) in result.histograms.values_mut().enumerate() {
        let weight = |j| {
            if config.vary_weights {
                0.5 + (mix(key ^ mix(i as u64) ^ j as u64) >> 11) as f64 / (1_u64 << 53) as f64
            } else {
                1.0
            }
        };
        let total = if config.vary_weights {
            (0..config.filled_bins_per_sample).map(weight).sum()
        } else {
            config.filled_bins_per_sample as f64
        };
        for j in 0..config.filled_bins_per_sample {
            let bin = &mut histogram.bins[(start + i + j) % config.bins];
            let contribution = value * (weight(j) / total);
            bin.entry_count = 1;
            bin.sum_weights = contribution;
            bin.sum_weights_squared = contribution * contribution;
        }
    }
    result
}
