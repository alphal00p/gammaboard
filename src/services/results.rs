use crate::evaluation::AccumulatorState;
#[cfg(feature = "symbolica")]
use serde_json::Map;
use serde_json::{Value as JsonValue, json};
#[cfg(feature = "symbolica")]
use std::collections::BTreeSet;

/// Combine normalized observables from independent accumulator results.
/// Values add with signed coefficients and variances add in quadrature.
#[cfg(feature = "symbolica")]
pub(crate) fn combine_independent_observables(
    inputs: &[(&str, f64, Option<&AccumulatorState>)],
) -> Option<JsonValue> {
    use crate::evaluation::{observable_estimates as estimates, observables::*};
    let sources = inputs
        .iter()
        .map(|(_, _, a)| {
            let a = (*a)?;
            Some((
                a.gammaloop()?.snapshot_bundle().ok()?,
                estimates::primary(a).ok()??,
            ))
        })
        .collect::<Vec<_>>();
    let names = sources
        .iter()
        .flatten()
        .flat_map(|(s, _)| s.histograms.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut histograms = Map::new();
    let mut omitted = Vec::new();
    let mut contributing = BTreeSet::new();
    let coverage = |included: &BTreeSet<usize>| {
        json!({
            "contributing":included.iter().map(|i| inputs[*i].0).collect::<Vec<_>>(),
            "missing":inputs.iter().enumerate().filter(|(i,_)| !included.contains(i)).map(|(_,v)|v.0).collect::<Vec<_>>(),
            "contributing_count":included.len(),"total_children":inputs.len(),"partial":included.len()<inputs.len(),
        })
    };
    for name in names {
        let available = sources
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let (raw, primary) = s.as_ref()?;
                let h = primary.histograms().get(&name)?;
                (h.present_contributors() > 0
                    && (0..h.layout().bins().len())
                        .all(|b| h.mean(b).ok().and_then(|v| v.value).is_some()))
                .then_some((i, raw, primary))
            })
            .collect::<Vec<_>>();
        if available.is_empty() {
            continue;
        }
        let schemas = available
            .iter()
            .map(|(_, raw, _)| ObservableSnapshotBundle {
                definition: raw.definition.clone(),
                histograms: [(name.clone(), raw.histograms[&name].clone())].into(),
            })
            .collect::<Vec<_>>();
        let combined = (|| {
            let layout = IndependentEstimateLayout::from_snapshots(&schemas).ok()?;
            let mut aggregate = layout.into_accumulator().ok()?;
            for (i, _, primary) in &available {
                let contribution =
                    estimates::contribution(aggregate.layout(), primary, inputs[*i].1, true)
                        .ok()?;
                aggregate.add_contribution(&contribution).ok()?;
            }
            estimates::histogram_payload(&aggregate.histograms()[&name]).ok()
        })();
        if let Some(mut histogram) = combined {
            histogram.as_object_mut()?.extend(
                estimates::presentation(&available[0].1.histograms[&name])
                    .as_object()?
                    .clone(),
            );
            let included = available
                .iter()
                .map(|(i, _, _)| *i)
                .collect::<BTreeSet<_>>();
            histogram["coverage"] = coverage(&included);
            // Diagnostic count only: the estimates above use each child's own N.
            histogram["sample_count"] = json!(
                available
                    .iter()
                    .map(|(_, r, _)| r.histograms[&name].sample_count)
                    .sum::<usize>()
            );
            contributing.extend(included);
            histograms.insert(name, histogram);
        } else {
            omitted.push(name);
        }
    }
    if histograms.is_empty() && omitted.is_empty() {
        return None;
    }
    let primary = histograms.keys().next().cloned();
    Some(
        json!({"estimator":"independent_sum","statistics_kind":"independent_estimates",
        "estimator_note":"Available child estimates are independently normalized and summed with campaign coefficients. Partial errors cover included contributions only; missing children are not measured zeros.",
        "histograms":histograms,"primary_histogram_name":primary,"coverage":coverage(&contributing),"omitted_incompatible_histograms":omitted}),
    )
}

#[cfg(not(feature = "symbolica"))]
pub(crate) fn combine_independent_observables(
    _inputs: &[(&str, f64, Option<&AccumulatorState>)],
) -> Option<JsonValue> {
    None
}

fn bin_estimate(bin: &JsonValue, count: f64) -> Option<(f64, Option<f64>)> {
    if let Some(value) = bin.get("value") {
        return Some((
            value.as_f64()?,
            bin.get("error").and_then(JsonValue::as_f64),
        ));
    }
    if let Some(estimate) = bin.get("estimate") {
        return Some((
            estimate.get("mean")?.as_f64()?,
            estimate.get("error").and_then(JsonValue::as_f64),
        ));
    }
    if count <= 0. {
        return None;
    }
    let sum = bin.get("sum_weights")?.as_f64()?;
    #[cfg(feature = "symbolica")]
    let error = bin
        .get("centered")
        .and_then(|v| serde_json::from_value::<feynkit_observables::CenteredMoment>(v.clone()).ok())
        .and_then(|moment| moment.variance(count as usize).ok())
        .map(f64::sqrt);
    #[cfg(not(feature = "symbolica"))]
    let error = None;
    Some((sum / count, error))
}

/// Presentation estimates are separate from raw, mergeable checkpoint statistics.
#[cfg(feature = "symbolica")]
pub(crate) fn observable_payload(accumulator: &AccumulatorState) -> Option<JsonValue> {
    let pooled = accumulator.gammaloop()?;
    let bundle = pooled.snapshot_bundle().ok()?;
    bundle.validate().ok()?;
    let mut payload = serde_json::to_value(&bundle).ok()?;
    for (name, histogram) in &bundle.histograms {
        // Display indices; B and B+1 are the flows. Fewer than two draws leave the
        // error unavailable, never a measured zero.
        let estimate =
            |index: usize, bin: &crate::evaluation::observables::HistogramBinSnapshot| {
                Some((
                    (histogram.sample_count > 0).then(|| bin.average(histogram.sample_count)),
                    available_error(histogram.variance(index))?,
                ))
            };
        let size = histogram.bins.len();
        for (index, (stored, bin)) in payload["histograms"][name]["bins"]
            .as_array_mut()?
            .iter_mut()
            .zip(&histogram.bins)
            .enumerate()
        {
            let (mean, error) = estimate(index, bin)?;
            stored["value"] = json!(mean);
            stored["error"] = json!(error);
        }
        for (key, index, bin) in [
            ("underflow_bin", size, &histogram.underflow_bin),
            ("overflow_bin", size + 1, &histogram.overflow_bin),
        ] {
            let (mean, error) = estimate(index, bin)?;
            payload["histograms"][name][key]["value"] = json!(mean);
            payload["histograms"][name][key]["error"] = json!(error);
        }
        let status = histogram.statistical_status();
        payload["histograms"][name]["statistical_status"] = json!(status);
        payload["histograms"][name]["statistics_definition"] =
            json!({"estimator":status.estimator,"original_bin_count":status.original_bin_count});
        payload["histograms"][name]["rebinning_descriptor"] =
            json!(histogram.rebinning_descriptor());
    }
    payload["estimator"] = json!("pooled");
    payload["estimator_note"] = json!(
        "Pooled means and sample-variance errors; every input draw counts, including empty fills."
    );
    if let AccumulatorState::Stratified(state) = accumulator {
        payload["estimator"] = json!("stratified");
        if bundle.histograms.is_empty() {
            return Some(payload);
        }
        let conditional = state.conditional_histograms().ok()?;
        let estimates = crate::evaluation::observable_estimates::primary(accumulator).ok()??;
        payload["estimator"] = json!("stratified");
        payload["estimator_note"] = json!(
            "Stratified bin means and errors; raw sums and pooled estimates retain the pooled reference. Exact rebinning uses the recorded covariance where available."
        );
        payload["stratum_prefixes"] = json!(state.plan.partition.prefixes().collect::<Vec<_>>());
        let probabilities = state.plan.probabilities.as_ref()?;
        payload["strata"] = json!(
            state
                .plan
                .partition
                .prefixes()
                .zip(&state.strata)
                .zip(probabilities)
                .map(|((prefix, moments), probability)| json!({
                    "prefix": prefix,
                    "probability": probability,
                    "sample_count": moments.attempts,
                    "matches": moments.matches,
                }))
                .collect::<Vec<_>>()
        );
        for (name, estimate) in estimates.histograms() {
            let reference = bundle.histograms.get(name)?;
            let indices = reference
                .bins
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    b.bin_id.map_or(Some(i), |id| {
                        estimate
                            .layout()
                            .bins()
                            .iter()
                            .position(|b| b.bin_id == Some(id))
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            let histogram = &mut payload["histograms"][name];
            histogram["stratum_sample_counts"] =
                json!(state.strata.iter().map(|s| s.attempts).collect::<Vec<_>>());
            let count = histogram["sample_count"].as_f64()?;
            let attach =
                |bin: &mut JsonValue,
                 mut estimate: crate::evaluation::observables::IndependentEstimate| {
                    if !state.uncertainty_ready() {
                        estimate.error = None;
                    }
                    bin["pooled"] = bin_estimate(bin, count)
                        .map(|(mean, error)| json!({"mean":mean,"error":error}))
                        .unwrap_or(JsonValue::Null);
                    bin["value"] = json!(estimate.mean);
                    bin["error"] = json!(estimate.error);
                    bin["estimate"] = json!(estimate);
                };
            for (bin, index) in histogram["bins"].as_array_mut()?.iter_mut().zip(indices) {
                attach(bin, estimate.bin(index).ok()?);
            }
            attach(
                &mut histogram["underflow_bin"],
                estimate.bin(estimate.layout().bins().len()).ok()?,
            );
            attach(
                &mut histogram["overflow_bin"],
                estimate.bin(estimate.layout().bins().len() + 1).ok()?,
            );
            histogram["statistics_payload"] =
                crate::evaluation::observable_estimates::statistics_payload(estimate);
            histogram["rebinning_descriptor"] = json!(estimate.rebinning_descriptor());
            // Only estimates vary by stratum; coordinates and labels are shared.
            // The pooled contribution uses the total count, including zeros from
            // draws assigned to other strata, and removes the conditional p_k.
            histogram["strata"] = json!(
                conditional
                    .iter()
                    .zip(&state.strata)
                    .zip(probabilities)
                    .map(|((bundle, moments), &probability)| {
                        stratum_histogram_payload(
                            reference,
                            bundle.histograms.get(name)?,
                            probability,
                            moments.uncertainty_ready(),
                        )
                    })
                    .collect::<Option<Vec<_>>>()?
            );
        }
    }
    Some(payload)
}

/// Align conditional estimates to the shared bin layout. A missing bin is an
/// incompatible payload, never an unrelated positional substitute.
#[cfg(feature = "symbolica")]
fn stratum_histogram_payload(
    reference: &crate::evaluation::observables::HistogramSnapshot,
    histogram: &crate::evaluation::observables::HistogramSnapshot,
    probability: f64,
    uncertainty_ready: bool,
) -> Option<JsonValue> {
    // `index` is the conditional histogram's display index; B and B+1 are its flows.
    let paired = |index: usize, bin: &crate::evaluation::observables::HistogramBinSnapshot| {
        let error = if uncertainty_ready {
            available_error(histogram.variance(index))?
        } else {
            None
        };
        // The pooled diagnostic models this stratum's draws padded with implicit
        // zero draws to the pooled count, then removes the conditional factor p.
        let pooled = available_error(
            histogram
                .bin_moment(index)
                .and_then(|moment| moment.variance(reference.sample_count)),
        )?
        .map(|error| error / probability);
        Some(json!({
            "estimate": {
                "mean": (histogram.sample_count > 0).then(|| bin.average(histogram.sample_count)),
                "error": error,
            },
            "pooled": {
                "mean": (reference.sample_count > 0).then(|| bin.average(reference.sample_count) / probability),
                "error": pooled,
            },
        }))
    };
    let size = histogram.bins.len();
    let bins = histogram_bin_indices(reference, histogram)?
        .into_iter()
        .map(|index| paired(index, &histogram.bins[index]))
        .collect::<Option<Vec<_>>>()?;
    Some(json!({
        "bins": bins,
        "underflow_bin": paired(size, &histogram.underflow_bin)?,
        "overflow_bin": paired(size + 1, &histogram.overflow_bin)?,
    }))
}

/// Checked histogram-owned uncertainty: too few draws is an unavailable error;
/// invalid moments reject the payload rather than becoming a measured zero.
#[cfg(feature = "symbolica")]
pub(crate) fn available_error(
    variance: Result<f64, crate::evaluation::observables::ObservableError>,
) -> Option<Option<f64>> {
    match variance {
        Ok(variance) => Some(Some(variance.sqrt())),
        Err(crate::evaluation::observables::ObservableError::InsufficientSamples { .. }) => {
            Some(None)
        }
        Err(_) => None,
    }
}

#[cfg(feature = "symbolica")]
fn histogram_bin_indices(
    reference: &crate::evaluation::observables::HistogramSnapshot,
    source: &crate::evaluation::observables::HistogramSnapshot,
) -> Option<Vec<usize>> {
    let by_id = source
        .bins
        .iter()
        .enumerate()
        .filter_map(|(index, bin)| bin.bin_id.map(|id| (id, index)))
        .collect::<std::collections::BTreeMap<_, _>>();
    reference
        .bins
        .iter()
        .enumerate()
        .map(|(index, bin)| match bin.bin_id {
            Some(id) => by_id.get(&id).copied(),
            None => source.bins.get(index).map(|_| index),
        })
        .collect()
}

#[cfg(not(feature = "symbolica"))]
pub(crate) fn observable_payload(_accumulator: &AccumulatorState) -> Option<JsonValue> {
    None
}

/// Preserve machine identities independently of human-readable HwU headings.
pub(crate) const HWU_IDENTITY_PREFIX: &str = "# GammaBoard observable: ";

pub(crate) fn hwu_metadata(value: &str) -> String {
    value.replace(['\n', '\r', '|', '"'], " ")
}

pub(crate) fn histogram_display_title(name: &str, histogram: &JsonValue) -> String {
    let name = name.trim();
    let title = histogram["title"].as_str().unwrap_or("").trim();
    hwu_metadata(&if name.is_empty() {
        title.to_owned()
    } else if title.is_empty() || title == name {
        name.to_owned()
    } else {
        format!("{title} ({name})")
    })
}

/// HwU contains final values and errors, never fictitious raw moments. Unknown
/// errors cannot be represented in this format; JSON retains partial estimates.
pub(crate) fn histogram_hwu(payload: &JsonValue) -> Result<String, String> {
    use std::fmt::Write;
    let mut output = String::new();
    if let Some(coverage) = payload.get("coverage") {
        writeln!(&mut output, "# Campaign coverage: {}", coverage).map_err(|e| e.to_string())?;
    }
    for (name, histogram) in payload
        .get("histograms")
        .and_then(JsonValue::as_object)
        .ok_or("missing histograms")?
    {
        if !name.trim().is_empty() {
            writeln!(
                output,
                "{HWU_IDENTITY_PREFIX}{}",
                json!({"name":name,"title":histogram["title"].as_str().unwrap_or(name)})
            )
            .unwrap();
        }
        let bins = histogram
            .get("bins")
            .and_then(JsonValue::as_array)
            .ok_or("missing bins")?;
        let count = histogram
            .get("sample_count")
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.);
        let axis = |key| {
            if histogram
                .get(key)
                .and_then(JsonValue::as_bool)
                .unwrap_or(false)
            {
                "LOG"
            } else {
                "LIN"
            }
        };
        writeln!(output, "##& xmin & xmax & central value & dy &\n").unwrap();
        writeln!(
            output,
            "<histogram> {} \"{} |X_AXIS@{} |Y_AXIS@{} |TYPE@{}\"",
            bins.len(),
            histogram_display_title(name, histogram),
            axis("log_x_axis"),
            axis("log_y_axis"),
            hwu_metadata(histogram["type_description"].as_str().unwrap_or(""))
        )
        .unwrap();
        for (i, bin) in bins.iter().enumerate() {
            let (mean, error) = if bin.get("value").is_some() {
                (
                    bin["value"].as_f64().ok_or("unavailable bin mean")?,
                    bin["error"].as_f64(),
                )
            } else {
                bin_estimate(bin, count).ok_or("unavailable bin mean")?
            };
            let error = error.ok_or(
                "HwU export requires available bin errors; use JSON for partial estimates",
            )?;
            let (start, stop) = histogram_bin_range(histogram, bin, i);
            writeln!(
                output,
                "  {start:.8e}   {stop:.8e}   {mean:.8e}   {error:.8e}"
            )
            .unwrap();
        }
        writeln!(output, "<\\histogram>").unwrap();
    }
    Ok(output)
}

fn histogram_bin_range(histogram: &JsonValue, bin: &JsonValue, index: usize) -> (f64, f64) {
    if let (Some(start), Some(stop)) = (
        bin.get("x_min")
            .or_else(|| bin.get("start"))
            .and_then(JsonValue::as_f64),
        bin.get("x_max")
            .or_else(|| bin.get("stop"))
            .and_then(JsonValue::as_f64),
    ) {
        return (start, stop);
    }
    let id = bin
        .get("bin_id")
        .and_then(JsonValue::as_f64)
        .or_else(|| {
            histogram
                .get("discrete_min_bin_id")
                .and_then(JsonValue::as_f64)
                .map(|minimum| minimum + index as f64)
        })
        .unwrap_or(index as f64);
    (id, id + 1.0)
}

#[cfg(all(test, feature = "symbolica"))]
mod tests {
    use super::*;

    #[cfg(feature = "symbolica")]
    #[cfg(feature = "symbolica")]
    #[test]
    fn centered_error_survives_restore_display_export_and_zero_draws() {
        use feynkit_observables::{ContinuousHistogramConfig, HistogramAccumulatorState};
        let mut h =
            HistogramAccumulatorState::continuous(ContinuousHistogramConfig::default()).unwrap();
        let mut state = crate::GammaLoopAccumulatorState::default();
        for (i, draw) in [None, Some(1e8), Some(1e8 + 1.)].into_iter().enumerate() {
            if let Some(value) = draw {
                h.fill_continuous_sample(&[(0.5, value)]).unwrap();
            }
            state
                .bundle
                .histograms
                .insert("energy".into(), h.snapshot());
            let saved = AccumulatorState::Gammaloop(Box::new(state.clone()))
                .to_json()
                .unwrap();
            let restored = AccumulatorState::from_json(&saved).unwrap();
            let payload = observable_payload(&restored).unwrap();
            let bin = &payload["histograms"]["energy"]["bins"][0];
            match i {
                0 => assert!(bin["value"].is_null() && bin["error"].is_null()),
                1 => {
                    assert_eq!(bin["value"], 1e8);
                    assert!(bin["error"].is_null());
                }
                _ => {
                    assert_eq!(bin["error"], 0.5);
                    assert!(histogram_hwu(&payload).unwrap().contains("5.00000000e-1"));
                }
            }
        }
    }
    #[test]
    fn stratified_histogram_views_follow_bin_ids_and_reject_missing_bins() {
        use crate::core::{AccumulatorConfig, StratificationConfig, StratificationPlan};
        use crate::evaluation::accumulator::StratifiedAccumulatorState;
        use crate::evaluation::observables::{
            DiscreteBinOrdering, HistogramAccumulatorState, ObservablePhase,
            ObservableSnapshotBundle,
        };
        use crate::{Domain, Point};
        let plan = StratificationPlan {
            proposal_id: "bin-order".into(),
            partition: StratificationConfig::Voronoi {
                domain: Domain::strata(vec![2]),
                centers: [(vec![0], vec![-1., 0.]), (vec![1], vec![1., 0.])].into(),
                scales: None,
            },
            probabilities: Some(vec![0.5, 0.5]),
            components: vec!["real".into(), "imag".into()],
        };
        let mut state =
            StratifiedAccumulatorState::new(plan, AccumulatorConfig::Gammaloop).unwrap();
        for (label, bins) in [[2., 10.], [7., 3.]].into_iter().enumerate() {
            let mut histogram = HistogramAccumulatorState::discrete(
                "bins".into(),
                "HwU".into(),
                ObservablePhase::Real,
                10,
                11,
                DiscreteBinOrdering::AscendingBinId,
                false,
                vec![],
            )
            .unwrap();
            for _ in 0..32 {
                histogram
                    .fill_discrete_sample(&[(10, bins[0]), (11, bins[1])])
                    .unwrap();
                let values = [if label == 0 { -1. } else { 1. }, 0.];
                state.push(label, &values, 2., true).unwrap();
                state
                    .pooled
                    .as_mut()
                    .unwrap()
                    .estimate
                    .ingest_vector(&values, &Point::new(vec![0.5], vec![], 2.))
                    .unwrap();
            }
            let mut bundle = ObservableSnapshotBundle {
                definition: None,
                histograms: [("h".into(), histogram.snapshot())].into(),
            };
            let pooled = &mut state.pooled.as_mut().unwrap().bundle;
            if label == 0 {
                *pooled = bundle.clone();
            } else {
                pooled.merge_in_place(&bundle).unwrap();
            }
            if label == 0 {
                bundle.histograms.get_mut("h").unwrap().bins.reverse();
            }
            state.histograms.push(bundle);
        }
        state
            .pooled
            .as_mut()
            .unwrap()
            .bundle
            .histograms
            .get_mut("h")
            .unwrap()
            .rescale(2.)
            .unwrap();
        state.validate().unwrap();
        let reference = &state.pooled.as_ref().unwrap().bundle.histograms["h"];
        let mut missing = state.histograms[0].histograms["h"].clone();
        missing.bins.pop();
        assert!(stratum_histogram_payload(reference, &missing, 0.5, true).is_none());
        let payload = observable_payload(&AccumulatorState::Stratified(Box::new(state))).unwrap();
        let histogram = &payload["histograms"]["h"];
        for (index, mean) in [9., 13.].into_iter().enumerate() {
            assert_eq!(histogram["bins"][index]["bin_id"], json!(10 + index));
            assert_eq!(histogram["bins"][index]["estimate"]["mean"], json!(mean));
            assert_eq!(histogram["bins"][index]["pooled"]["mean"], json!(mean));
        }
        assert_eq!(
            histogram["strata"][0]["bins"][0]["estimate"]["mean"],
            json!(2.)
        );
        assert_eq!(
            histogram["strata"][1]["bins"][1]["estimate"]["mean"],
            json!(3.)
        );
    }
}

#[cfg(all(test, feature = "symbolica"))]
mod independent_tests {
    use super::*;
    use crate::evaluation::observables::*;
    fn source(names: &[(&str, f64)], values: &[f64]) -> AccumulatorState {
        let histograms = names
            .iter()
            .map(|(name, width)| {
                let mut h = HistogramAccumulatorState::continuous(
                    feynkit_observables::ContinuousHistogramConfig {
                        title: "shared title".into(),
                        type_description: "test".into(),
                        phase: ObservablePhase::Real,
                        value_transform: ObservableValueTransform::Identity,
                        x_min: 0.,
                        x_max: *width,
                        log_x_axis: false,
                        log_y_axis: false,
                        include_upper_edge: false,
                        n_bins: 1,
                    },
                )
                .unwrap();
                h.configure_statistics(CovarianceMode::Full).unwrap();
                for value in values {
                    h.fill_continuous_sample(&[(width / 2., *value)]).unwrap();
                }
                (name.to_string(), h.snapshot())
            })
            .collect();
        AccumulatorState::Gammaloop(Box::new(crate::GammaLoopAccumulatorState {
            bundle: ObservableSnapshotBundle {
                definition: None,
                histograms,
            },
            ..Default::default()
        }))
    }
    #[test]
    fn partial_independent_estimates_preserve_covariance_and_unequal_counts() {
        let a = source(&[("h", 1.)], &[1., 3.]);
        let b = source(&[("h", 1.)], &[2., 4., 3.]);
        let empty = source(&[("h", 1.)], &[]);
        let partial = combine_independent_observables(&[
            ("A", 2., Some(&a)),
            ("B", -1., None),
            ("C", 3., Some(&empty)),
        ])
        .unwrap();
        assert_eq!(partial["histograms"]["h"]["bins"][0]["value"], 4.);
        assert_eq!(partial["histograms"]["h"]["bins"][0]["error"], 2.);
        assert_eq!(partial["coverage"]["contributing"], json!(["A"]));
        let partial = combine_independent_observables(&[
            ("A", 2., Some(&a)),
            ("B", -1., Some(&b)),
            ("C", 3., Some(&empty)),
        ])
        .unwrap();
        let h = &partial["histograms"]["h"];
        assert_eq!(h["bins"][0]["value"], 1.);
        assert!(
            (h["bins"][0]["error"].as_f64().unwrap() - (4.0_f64 + 1. / 3.).sqrt()).abs() < 1e-12
        );
        assert_eq!(h["sample_count"], 5);
        assert_eq!(h["statistics_payload"]["kind"], "independent");
        let stored: IndependentHistogram =
            serde_json::from_value(h["statistics_payload"]["value"].clone()).unwrap();
        assert_eq!(
            stored.rebin_at(&[0, 1]).unwrap().bin(0).unwrap().mean,
            Some(1.)
        );
        let zero = source(&[("h", 1.)], &[0., 0.]);
        let complete = combine_independent_observables(&[
            ("A", 2., Some(&a)),
            ("B", -1., Some(&b)),
            ("C", 3., Some(&zero)),
        ])
        .unwrap();
        assert_eq!(complete["coverage"]["partial"], false);
    }
    #[test]
    fn names_identify_observables_and_incompatible_names_do_not_hide_other_results() {
        let a = source(&[("jet_002", 1.), ("jet_050", 2.)], &[1., 3.]);
        let b = source(&[("jet_002", 1.)], &[2., 4.]);
        let value =
            combine_independent_observables(&[("A", 1., Some(&a)), ("B", 1., Some(&b))]).unwrap();
        assert_eq!(value["histograms"].as_object().unwrap().len(), 2);
        assert_eq!(value["histograms"]["jet_002"]["bins"][0]["value"], 5.);
        assert_eq!(
            value["histograms"]["jet_050"]["coverage"]["contributing"],
            json!(["A"])
        );
        let bad = source(&[("jet_002", 3.)], &[2., 4.]);
        let value =
            combine_independent_observables(&[("A", 1., Some(&a)), ("B", 1., Some(&bad))]).unwrap();
        assert_eq!(value["omitted_incompatible_histograms"], json!(["jet_002"]));
        assert!(value["histograms"].get("jet_050").is_some());
    }
    #[test]
    fn a_known_mean_with_unknown_error_remains_unknown() {
        let a = source(&[("h", 1.)], &[3.]);
        let b = source(&[("h", 1.)], &[]);
        let value =
            combine_independent_observables(&[("A", 2., Some(&a)), ("B", 1., Some(&b))]).unwrap();
        assert_eq!(value["histograms"]["h"]["bins"][0]["value"], 6.);
        assert!(value["histograms"]["h"]["bins"][0]["error"].is_null());
        assert_eq!(value["coverage"]["contributing"], json!(["A"]));
    }
}
