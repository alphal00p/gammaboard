//! Normalized independent estimates shared by stratified and campaign results.
//! Raw sample counts never serve as a campaign normalization denominator.
use super::AccumulatorState;
use super::observables::*;
use crate::EngineError;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) fn sum_snapshots(
    snapshots: &[ObservableSnapshotBundle],
) -> Result<IndependentEstimateAccumulator, EngineError> {
    let layout = IndependentEstimateLayout::from_snapshots(snapshots).map_err(observable_error)?;
    let mut result = layout.into_accumulator().map_err(observable_error)?;
    for snapshot in snapshots {
        let contribution = result
            .layout()
            .contribution(snapshot, 1.0)
            .map_err(observable_error)?;
        result
            .add_contribution(&contribution)
            .map_err(observable_error)?;
    }
    Ok(result)
}

/// Convert one primary estimator to the target's canonical normalized layout.
/// The target layout must first have been checked against the source schema.
pub(crate) fn contribution(
    target: &IndependentEstimateLayout,
    source: &IndependentEstimateAccumulator,
    coefficient: f64,
    uncertainty_ready: bool,
) -> Result<IndependentEstimateContribution, EngineError> {
    let mut histograms = BTreeMap::new();
    for (name, layout) in target.histograms() {
        let Some(histogram) = source.histograms().get(name) else {
            continue;
        };
        if !same_bins(histogram.layout().bins(), layout.bins())
            || histogram.layout().estimator() != layout.estimator()
        {
            return Err(observable_error(format!(
                "incompatible normalized histogram '{name}'"
            )));
        }
        let means = (0..layout.bins().len() + 2)
            .map(|i| histogram.mean(i).map(|v| v.value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(observable_error)?;
        let statistics = layout
            .statistics()
            .iter()
            .map(|statistic| {
                if !uncertainty_ready {
                    return Ok(None);
                }
                let result = match statistic {
                    EstimateStatistic::Covariance { left, right } => {
                        histogram.covariance(*left, *right).map(|v| v.value)
                    }
                    EstimateStatistic::RangeVariance { start, end } => histogram
                        .integral(*start..*end)
                        .map(|v| v.error.map(|e| e * e)),
                    EstimateStatistic::IncludingFlowsVariance => histogram
                        .integral_including_flows()
                        .map(|v| v.error.map(|e| e * e)),
                };
                match result {
                    Err(
                        ObservableError::MissingCovariance { .. }
                        | ObservableError::UnsupportedRebinning { .. }
                        | ObservableError::InsufficientSamples { .. },
                    ) => Ok(None),
                    other => other.map_err(observable_error),
                }
            })
            .collect::<Result<_, _>>()?;
        histograms.insert(
            name.clone(),
            NormalizedHistogram {
                present: histogram.present_contributors() > 0,
                means,
                statistics,
            },
        );
    }
    target
        .contribution_from_estimates(histograms, coefficient)
        .map_err(observable_error)
}

/// Bins match by edges and ids. Labels are presentation; the semantic checks
/// belong to FeynKit's layout compatibility, which the callers run first.
fn same_bins(left: &[EstimateBin], right: &[EstimateBin]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(l, r)| (l.x_min, l.x_max, l.bin_id) == (r.x_min, r.x_max, r.bin_id))
}

pub(crate) fn primary(
    accumulator: &AccumulatorState,
) -> Result<Option<IndependentEstimateAccumulator>, EngineError> {
    let Some(pooled) = accumulator.gammaloop() else {
        return Ok(None);
    };
    let raw = pooled.snapshot_bundle()?;
    if raw.histograms.is_empty() {
        return Ok(None);
    }
    if let AccumulatorState::Stratified(state) = accumulator {
        let conditional = state.conditional_histograms()?;
        let summed = sum_snapshots(&conditional)?;
        let mut result = summed
            .layout()
            .clone()
            .into_accumulator()
            .map_err(observable_error)?;
        let value = contribution(result.layout(), &summed, 1.0, state.uncertainty_ready())?;
        result.add_contribution(&value).map_err(observable_error)?;
        Ok(Some(result))
    } else {
        Ok(Some(sum_snapshots(&[raw])?))
    }
}

/// Discriminator for normalized independent statistics, distinct from raw snapshots
/// (`kind` continuous/discrete). Version 2 carries the layout's upper-edge flag.
pub(crate) const INDEPENDENT_PAYLOAD_VERSION: u64 = 2;

pub(crate) fn statistics_payload(histogram: &IndependentHistogram) -> Value {
    json!({"kind":"independent","version":INDEPENDENT_PAYLOAD_VERSION,"value":histogram})
}

pub(crate) fn presentation(histogram: &HistogramSnapshot) -> Value {
    json!({"title":histogram.title,"type_description":histogram.type_description,"log_x_axis":histogram.log_x_axis,
        "log_y_axis":histogram.log_y_axis,"x_min":histogram.x_min,"x_max":histogram.x_max,
        "discrete_ordering":histogram.discrete_ordering,"discrete_min_bin_id":histogram.discrete_min_bin_id})
}

/// Display/export data carries its actual independent statistics for rebinning.
/// There are no invented raw moments or pooled sample counts in this format.
pub(crate) fn histogram_payload(histogram: &IndependentHistogram) -> Result<Value, EngineError> {
    let layout = histogram.layout();
    let metadata = serde_json::to_value(layout).map_err(observable_error)?;
    let bins = layout.bins().iter().enumerate().map(|(i, bin)| {
        let estimate = histogram.bin(i).map_err(observable_error)?;
        Ok(json!({"start":bin.x_min,"stop":bin.x_max,"x_min":bin.x_min,"x_max":bin.x_max,
            "bin_id":bin.bin_id,"label":bin.label,"value":estimate.mean,"error":estimate.error,
            "arithmetic_roundoff_bound":histogram.mean(i).map_err(observable_error)?.absolute_roundoff,
            "variance_roundoff_bound":histogram.covariance(i,i).map_err(observable_error)?.absolute_roundoff}))
    }).collect::<Result<Vec<Value>, EngineError>>()?;
    let complete = bins.iter().all(|b| !b["error"].is_null());
    let flow = |i| -> Result<Value, EngineError> {
        let estimate = histogram.bin(i).map_err(observable_error)?;
        Ok(json!({"value":estimate.mean,"error":estimate.error}))
    };
    Ok(
        json!({"kind":metadata["kind"],"title":layout.title(),"phase":metadata["phase"],
        "value_transform":metadata["value_transform"],"bins":bins,
        "underflow_bin":flow(layout.bins().len())?,"overflow_bin":flow(layout.bins().len()+1)?,
        "statistics_kind":"independent_estimates","statistics_payload":statistics_payload(histogram),
        "rebinning_descriptor":histogram.rebinning_descriptor(),"estimator_provenance":layout.estimator(),
        "present_contributors":histogram.present_contributors(),
        "statistical_status":{"estimator":layout.estimator(),"marginal_uncertainties":if complete {"available"} else {"unavailable"}}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discrete(id: isize, label: &str) -> EstimateBin {
        EstimateBin {
            x_min: None,
            x_max: None,
            bin_id: Some(id),
            label: Some(label.into()),
        }
    }

    fn continuous(x_min: f64, x_max: f64) -> EstimateBin {
        EstimateBin {
            x_min: Some(x_min),
            x_max: Some(x_max),
            bin_id: None,
            label: None,
        }
    }

    #[test]
    fn bins_match_by_edges_and_ids_not_labels() {
        let named = [discrete(1, "u"), discrete(2, "d")];
        assert!(same_bins(&named, &[discrete(1, "up"), discrete(2, "down")]));
        assert!(!same_bins(&named, &[discrete(1, "u"), discrete(3, "d")]));
        assert!(!same_bins(&named, &named[..1]));
        assert!(same_bins(&[continuous(0.0, 1.0)], &[continuous(0.0, 1.0)]));
        assert!(!same_bins(&[continuous(0.0, 1.0)], &[continuous(0.0, 0.5)]));
    }
}
