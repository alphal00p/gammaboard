//! New-only statistical costs: identical prepared correlated draws in each mode.
use anyhow::{Result, ensure};
use feynkit_observables::{
    BinContribution, CovarianceMode, EventProcessingSettings, HistogramSample,
    HistogramStatisticsSnapshot, ObservableBundleDefinition, ObservableSample,
};
use serde_json::json;
use std::time::Instant;

fn main() -> Result<()> {
    let mut rows = Vec::new();
    for bins in [128, 1024] {
        for mode in [
            CovarianceMode::None,
            CovarianceMode::Banded {
                max_bin_distance: 1,
            },
            CovarianceMode::Dyadic,
            CovarianceMode::Full,
        ] {
            let settings: EventProcessingSettings = serde_json::from_value(json!({
                "quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},
                "observables":{"x":{"quantity":"x","x_min":0.,"x_max":bins as f64,"n_bins":bins,"covariance":mode}}
            }))?;
            let definition = ObservableBundleDefinition::new(&settings)?;
            let mut worker = definition.worker();
            let mut samples = Vec::new();
            for i in 0..bins {
                let left = 2 * (i / 2);
                let sample = ObservableSample::new(
                    &definition,
                    vec![HistogramSample {
                        observable_index: 0,
                        bins: vec![
                            BinContribution {
                                index: left,
                                weight: 1.,
                                entry_count: 1,
                                mitigated_fill_count: 0,
                            },
                            BinContribution {
                                index: left + 1,
                                weight: if i % 2 == 0 { 0.5 } else { -0.25 },
                                entry_count: 1,
                                mitigated_fill_count: 0,
                            },
                        ],
                        statistics: HistogramStatisticsSnapshot {
                            in_range_entry_count: 2,
                            ..Default::default()
                        },
                    }],
                )?;
                samples.push(sample);
            }
            let n = 65536;
            let start = Instant::now();
            for i in 0..n {
                worker.accumulate_contribution(&samples[i % bins])?;
            }
            let accumulate_seconds = start.elapsed().as_secs_f64();
            let delta = worker.take_delta();
            ensure!(delta.sample_count() == n, "sample count");
            let start = Instant::now();
            let bytes = delta.to_bytes()?;
            let encode_seconds = start.elapsed().as_secs_f64();
            let mut receiver = definition.accumulator();
            let start = Instant::now();
            receiver.merge_delta(&delta)?;
            let merge_seconds = start.elapsed().as_secs_f64();
            let start = Instant::now();
            let snapshot = receiver.snapshot_bundle();
            let snapshot_seconds = start.elapsed().as_secs_f64();
            let h = &snapshot.histograms["x"];
            let start = Instant::now();
            let rebinned = h.rebin(2);
            let rebin_seconds = start.elapsed().as_secs_f64();
            if matches!(mode, CovarianceMode::None) {
                ensure!(rebinned.is_err(), "missing covariance must be explicit");
            } else {
                let coarse = rebinned?;
                for bin in coarse.bins {
                    ensure!(
                        (bin.sum_weights - (2 * n / bins) as f64 * 1.125).abs() < 1e-9,
                        "coarse sum"
                    );
                    ensure!(
                        (bin.sum_weights_squared - (2 * n / bins) as f64 * 1.40625).abs() < 1e-9,
                        "same-draw cross moment"
                    );
                }
            }
            rows.push(json!({"bins":bins,"mode":mode,"samples":n,"accumulate_seconds":accumulate_seconds,"encode_seconds":encode_seconds,"delta_bytes":bytes.len(),"merge_seconds":merge_seconds,"snapshot_seconds":snapshot_seconds,"rebin_seconds":rebin_seconds,"snapshot_bytes":serde_json::to_vec(&snapshot)?.len(),"valid":true}));
        }
    }
    println!("{}", serde_json::to_string_pretty(&rows)?);
    Ok(())
}
