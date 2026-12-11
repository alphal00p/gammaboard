//! Controlled histogram work: stable layouts, deterministic fills, known totals.
use super::UnitObservablesParams;
use crate::EngineError;
use crate::Point;
use crate::evaluation::observables::{
    BinContribution, HistogramSample, HistogramStatisticsSnapshot, ObservableBundleDefinition,
    ObservableSample, SampleContribution, observable_error,
};
use serde_json::json;

pub(super) fn template(
    config: &UnitObservablesParams,
) -> Result<SyntheticObservables, EngineError> {
    let mut quantities = serde_json::Map::new();
    let mut observables = serde_json::Map::new();
    for i in 0..config.histograms {
        let name = format!("synthetic_{i:06}");
        quantities.insert(
            name.clone(),
            json!({"type":"particle","pdgs":[i+1],"quantity":"Px"}),
        );
        observables.insert(name.clone(), json!({"quantity":name,"title":"Synthetic observable","x_min":0.0,"x_max":1.0,"n_bins":config.bins,"log_y_axis":false}));
    }
    let settings =
        serde_json::from_value(json!({"quantities":quantities,"observables":observables}))
            .map_err(observable_error)?;
    let definition = ObservableBundleDefinition::new(&settings).map_err(observable_error)?;
    Ok(SyntheticObservables { definition })
}

pub(super) struct SyntheticObservables {
    definition: ObservableBundleDefinition,
}

fn mix(mut key: u64) -> u64 {
    key = (key ^ (key >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    key = (key ^ (key >> 27)).wrapping_mul(0x94d049bb133111eb);
    key ^ (key >> 31)
}

pub(super) fn sample(
    runtime: &mut SyntheticObservables,
    config: &UnitObservablesParams,
    point: &Point,
    value: f64,
) -> Result<SampleContribution, EngineError> {
    if point.total_weight() == 0.0 {
        return Ok(SampleContribution {
            definition: runtime.definition.clone(),
            sample: ObservableSample::new(&runtime.definition, Vec::new())
                .map_err(observable_error)?,
        });
    }
    let mut histograms = Vec::with_capacity(config.histograms);
    let x = point.continuous.first().copied().unwrap_or(0.0);
    let start = ((x.rem_euclid(1.0) * config.bins as f64) as usize).min(config.bins - 1);
    let key = point
        .continuous
        .iter()
        .fold(config.seed, |key, x| mix(key ^ x.to_bits()));
    for i in 0..config.histograms {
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
        let mut bins = (0..config.filled_bins_per_sample)
            .map(|j| BinContribution {
                index: (start + i + j) % config.bins,
                weight: value * (weight(j) / total) * point.total_weight() * config.weight_scale,
                entry_count: 1,
                mitigated_fill_count: 0,
            })
            .collect::<Vec<_>>();
        if bins.iter().any(|bin| !bin.weight.is_finite()) {
            return Err(observable_error("synthetic contribution overflow"));
        }
        bins.sort_unstable_by_key(|bin| bin.index);
        histograms.push(HistogramSample {
            observable_index: i,
            bins,
            statistics: HistogramStatisticsSnapshot {
                in_range_entry_count: config.filled_bins_per_sample,
                nan_value_count: 0,
                mitigated_cluster_count: 0,
            },
        });
    }
    let sample =
        ObservableSample::new(&runtime.definition, histograms).map_err(observable_error)?;
    Ok(SampleContribution {
        definition: runtime.definition.clone(),
        sample,
    })
}
