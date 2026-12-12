use super::ApiError;
use crate::services::results::{HWU_IDENTITY_PREFIX, histogram_display_title, hwu_metadata};
use serde_json::Value;
use std::fmt::Write;

#[derive(serde::Deserialize)]
pub(super) struct PublicationExportRequest {
    run_id: i32,
    task_id: String,
    publication_id: String,
    format: String,
    #[serde(default)]
    include_children: bool,
}

pub(super) async fn export_publication(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    axum::Json(request): axum::Json<PublicationExportRequest>,
) -> Result<axum::Json<Value>, ApiError> {
    let task = request
        .task_id
        .parse::<i64>()
        .map_err(|_| ApiError::BadRequest("invalid task id".into()))?;
    let publication = request
        .publication_id
        .parse::<i64>()
        .map_err(|_| ApiError::BadRequest("invalid publication id".into()))?;
    let mut tx = state
        .store
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let data:Option<Value>=sqlx::query_scalar("SELECT expand_publication_fields(body,id) FROM task_publications WHERE id=$1 AND run_id=$2 AND task_id=$3")
        .bind(publication).bind(request.run_id).bind(task).fetch_optional(&mut *tx).await.map_err(|e|ApiError::Internal(e.to_string()))?;
    let data = data
        .ok_or_else(|| ApiError::NotFound("observable source expired; refresh the view".into()))?;
    let mut bundle = if let Some(bundle) = data.get("observables") {
        bundle.clone()
    } else {
        let accumulator = crate::evaluation::AccumulatorState::from_json(&data)
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        crate::services::results::observable_payload(&accumulator)
            .ok_or_else(|| ApiError::NotFound("observable result unavailable".into()))?
    };
    if request.include_children {
        let sources = data["child_sources"].as_array().ok_or_else(|| {
            ApiError::BadRequest("publication has no campaign child sources".into())
        })?;
        let mut exported = Vec::new();
        for source in sources {
            let reference: crate::core::ResultSourceRef =
                serde_json::from_value(source["source"].clone())
                    .map_err(|e| ApiError::Internal(e.to_string()))?;
            let value = crate::stores::campaign_resources::source::load_exact(&mut tx, &reference)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?
                .ok_or_else(|| {
                    ApiError::NotFound(
                        "a captured child source was removed; refresh the campaign".into(),
                    )
                })?;
            if let Some(value) = crate::services::results::observable_payload(&value) {
                exported.push(serde_json::json!({"name":source["name"],"coefficient":source["coefficient"],"source":reference,"bundle":value}));
            }
        }
        bundle["children"] = serde_json::json!(exported);
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    super::export_histogram_bundle(axum::Json(super::HistogramBundleExportRequest {
        payload: bundle,
        format: request.format,
    }))
    .await
}

#[derive(serde::Deserialize)]
pub(super) struct CampaignExportRequest {
    run_id: i32,
    task_id: String,
    format: String,
    #[serde(default)]
    include_children: bool,
}

pub(super) async fn export_campaign(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    axum::Json(request): axum::Json<CampaignExportRequest>,
) -> Result<axum::Json<Value>, ApiError> {
    let task_id = request
        .task_id
        .parse::<i64>()
        .map_err(|_| ApiError::BadRequest("invalid task id".into()))?;
    let publication = crate::stores::campaign_resources::observables::latest(
        state.store.pool(),
        request.run_id,
        task_id,
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .ok_or_else(|| {
        ApiError::BadRequest("Children do not yet have usable observable bundles".into())
    })?;
    export_publication(
        axum::extract::State(state),
        axum::Json(PublicationExportRequest {
            run_id: request.run_id,
            task_id: request.task_id,
            publication_id: publication.to_string(),
            format: request.format,
            include_children: request.include_children,
        }),
    )
    .await
}

#[cfg(test)]
fn prepare_campaign_export(
    result: &Value,
    include_children: bool,
    _format: &str,
) -> Result<Value, ApiError> {
    let mut bundle = result
        .get("observables")
        .filter(|value| value.get("histograms").is_some())
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("This result has no campaign observables".into()))?;
    if include_children {
        let children = result["observable_children"]
            .as_array()
            .filter(|children| !children.is_empty())
            .ok_or_else(|| {
                ApiError::BadRequest("No child observable bundles are available".into())
            })?;
        bundle["children"] = Value::Array(children.clone());
    }
    Ok(bundle)
}

/// Campaign results already contain estimates. Export these directly, without
/// inventing accumulator moments or normalizing them by sample_count again.
pub(super) fn write_hwu(bundle: &Value) -> Result<String, ApiError> {
    let histograms = bundle["histograms"]
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("expected a histograms object".into()))?;
    let mut contents = String::new();
    if let Some(coverage) = bundle.get("coverage") {
        writeln!(contents, "# Campaign coverage: {coverage}").unwrap();
    }
    for (name, histogram) in histograms {
        if let Some(coverage) = histogram.get("coverage") {
            writeln!(
                contents,
                "# Observable {} coverage: {}",
                hwu_metadata(name),
                coverage
            )
            .unwrap();
        }
        let bins = histogram["bins"]
            .as_array()
            .ok_or_else(|| ApiError::BadRequest(format!("histogram '{name}' has no bins array")))?;
        if !bins.iter().any(|bin| bin.get("value").is_some()) {
            contents.push_str(&write_accumulator_hwu(name, histogram)?);
            continue;
        }
        // Preserve the raw identity separately from the human-readable heading.
        if !name.trim().is_empty() {
            writeln!(
                contents,
                "{HWU_IDENTITY_PREFIX}{}",
                serde_json::json!({"name":name,"title":histogram["title"].as_str().unwrap_or(name)})
            )
            .unwrap();
        }
        let title = histogram_display_title(name, histogram);
        let description = hwu_metadata(histogram["type_description"].as_str().unwrap_or(""));
        let axis = |key: &str| {
            if histogram[key].as_bool() == Some(true) {
                "LOG"
            } else {
                "LIN"
            }
        };
        writeln!(contents, "##& xmin & xmax & central value & dy &\n").unwrap();
        writeln!(
            contents,
            "<histogram> {} \"{title} |X_AXIS@{} |Y_AXIS@{} |TYPE@{description}\"",
            bins.len(),
            axis("log_x_axis"),
            axis("log_y_axis")
        )
        .unwrap();
        for (index, bin) in bins.iter().enumerate() {
            // A discrete bin without edges spans [id, id + 1], as in FeynKit's HwU.
            let number = |key: &str| {
                bin.get(key)
                    .and_then(Value::as_f64)
                    .or_else(|| match key {
                        "start" => bin["x_min"]
                            .as_f64()
                            .or_else(|| bin["bin_id"].as_i64().map(|v| v as f64)),
                        "stop" => bin["x_max"]
                            .as_f64()
                            .or_else(|| bin["bin_id"].as_i64().map(|v| v as f64 + 1.0)),
                        _ => None,
                    })
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| {
                        ApiError::BadRequest(format!(
                            "histogram '{name}' bin {index} needs a finite {key} for HwU export"
                        ))
                    })
            };
            let (start, stop, value, error) = (
                number("start")?,
                number("stop")?,
                number("value")?,
                number("error")?,
            );
            if start >= stop || error < 0.0 {
                return Err(ApiError::BadRequest(format!(
                    "histogram '{name}' bin {index} needs increasing edges and a nonnegative error"
                )));
            }
            writeln!(
                contents,
                "  {start:.16e}   {stop:.16e}   {value:.16e}   {error:.16e}"
            )
            .unwrap();
        }
        writeln!(contents, "<\\histogram>").unwrap();
    }
    if let Some(children) = bundle["children"].as_array() {
        for (index, child) in children.iter().enumerate() {
            let label = hwu_metadata(child["name"].as_str().unwrap_or("child"));
            writeln!(
                contents,
                "# Child {}: {label}; coefficient {}; original unscaled observables",
                index + 1,
                child["coefficient"]
            )
            .unwrap();
            let histograms = child["bundle"]["histograms"]
                .as_object()
                .ok_or_else(|| ApiError::BadRequest("invalid child histogram bundle".into()))?;
            let scoped: serde_json::Map<String, Value> = histograms
                .iter()
                .map(|(name, histogram)| {
                    (
                        format!("Child {} ({label}) / {name}", index + 1),
                        histogram.clone(),
                    )
                })
                .collect();
            // Only the child's histogram map is exported; nested exports are not followed.
            contents.push_str(&write_hwu(&serde_json::json!({"histograms": scoped}))?);
        }
    }
    Ok(contents)
}

fn write_accumulator_hwu(name: &str, histogram: &Value) -> Result<String, ApiError> {
    crate::services::results::histogram_hwu(&serde_json::json!({"histograms": {name: histogram}}))
        .map_err(ApiError::BadRequest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hwu_labels_include_names_and_reimport_preserves_duplicate_titles() {
        let histogram =
            json!({"title":"H E", "bins":[{"start":0.0,"stop":1.0,"value":2.0,"error":0.1}]});
        let bundle =
            json!({"histograms": {"higgs_energy_002":histogram,"higgs_energy_010":histogram}});
        let exported = write_hwu(&bundle).unwrap();
        assert!(exported.contains("H E (higgs_energy_002) |X_AXIS"));
        assert!(exported.contains("H E (higgs_energy_010) |X_AXIS"));
        let imported = super::super::histogram_import::parse_hwu(&exported).unwrap();
        for name in ["higgs_energy_002", "higgs_energy_010"] {
            assert_eq!(imported["histograms"][name]["title"], "H E");
            assert_eq!(imported["histograms"][name]["bins"][0]["value"], 2.0);
        }
        assert_eq!(
            histogram_display_title("energy", &json!({"title":"energy"})),
            "energy"
        );
        assert_eq!(histogram_display_title("energy", &json!({})), "energy");
        assert_eq!(
            histogram_display_title("", &json!({"title":"Energy"})),
            "Energy"
        );
    }

    #[tokio::test]
    async fn campaign_bundle_exports_all_estimates_without_renormalizing() {
        let bundle = json!({"histograms": {
            "a": {"title": "Energy", "sample_count": 1000, "log_x_axis": true,
                "bins": [{"start": 1.0, "stop": 2.5, "value": -2.5, "error": 0.3},
                         {"start": 2.5, "stop": 7.0, "value": 4.0, "error": 0.5}],
                "underflow_bin": {"value": 99.0, "error": 1.0}},
            "b": {"title": "Channel", "bins": [{"start": -1.0, "stop": 0.0, "bin_id": -1, "value": 7.0, "error": 0.0}]}
        }, "omitted_incompatible_histograms": ["other"]});
        let mut payload = bundle.clone();
        payload["actions"] = json!({"export": true, "upload_bundle": true});
        payload["expands_to"] = json!({"kind": "histogram", "source": "selected_row"});
        payload["expanded_label"] = json!("Combined Observable");
        for format in ["json", "hwu"] {
            let response = super::super::export_histogram_bundle(axum::Json(
                super::super::HistogramBundleExportRequest {
                    payload: payload.clone(),
                    format: format.into(),
                },
            ))
            .await
            .unwrap()
            .0;
            let contents = response["contents"].as_str().unwrap();
            if format == "json" {
                let exported: Value = serde_json::from_str(contents).unwrap();
                assert_eq!(exported, bundle);
            } else {
                let exported = super::super::histogram_import::import_hwu(contents.into())
                    .await
                    .unwrap()
                    .0;
                assert_eq!(exported["histograms"].as_object().unwrap().len(), 2);
                assert_eq!(
                    exported["histograms"]["a"]["bins"],
                    bundle["histograms"]["a"]["bins"]
                );
                assert_eq!(exported["histograms"]["b"]["bins"][0]["value"], 7.0);
                assert_eq!(exported["histograms"]["a"]["log_x_axis"], true);
            }
        }
    }

    #[test]
    fn refuses_missing_uncertainties_instead_of_exporting_zero() {
        assert!(write_hwu(&json!({"histograms": {"x": {"bins": [{"start": 0, "stop": 1, "value": 2, "error": null}]}}})).is_err());
    }

    #[tokio::test]
    async fn exports_stratified_estimates_and_preserves_unavailable_errors() {
        let histogram = json!({"title": "Energy", "sample_count": 10,
            "bins": [{"x_min": 0.0, "x_max": 1.0, "sum_weights": 100.0,
                "sum_weights_squared": 2000.0, "estimate": {"mean": 3.0, "error": 0.5}}]});
        let mut bundle = json!({"histograms": {"energy": histogram}});
        let imported = super::super::histogram_import::import_hwu(write_hwu(&bundle).unwrap())
            .await
            .unwrap()
            .0;
        assert_eq!(imported["histograms"]["energy"]["bins"][0]["value"], 3.0);
        assert_eq!(imported["histograms"]["energy"]["bins"][0]["error"], 0.5);
        bundle["histograms"]["energy"]["bins"][0]["estimate"]["error"] = Value::Null;
        assert!(write_hwu(&bundle).is_err());
        bundle["histograms"]["energy"]["bins"][0]
            .as_object_mut()
            .unwrap()
            .remove("estimate");
        bundle["histograms"]["energy"]["sample_count"] = json!(1);
        assert!(write_hwu(&bundle).is_err());
    }

    #[cfg(feature = "symbolica")]
    fn example_campaign() -> Value {
        use crate::evaluation::observables::{
            HistogramAccumulatorState, ObservablePhase, ObservableValueTransform,
        };
        use crate::evaluation::{AccumulatorState, accumulator::GammaLoopAccumulatorState};
        let make = |samples: &[f64]| {
            let mut histogram = HistogramAccumulatorState::continuous(
                feynkit_observables::ContinuousHistogramConfig {
                    title: "Energy".into(),
                    type_description: "LO".into(),
                    phase: ObservablePhase::Real,
                    value_transform: ObservableValueTransform::Identity,
                    x_min: 0.0,
                    x_max: 2.0,
                    log_x_axis: false,
                    log_y_axis: false,
                    include_upper_edge: false,
                    n_bins: 2,
                },
            )
            .unwrap();
            for weight in samples {
                histogram
                    .fill_continuous_sample(&[
                        (0.5, *weight),
                        (1.5, -*weight),
                        (-1.0, *weight * 2.0),
                        (3.0, *weight * 3.0),
                    ])
                    .unwrap();
            }
            histogram.update_results();
            let mut state = GammaLoopAccumulatorState::default();
            state
                .bundle
                .histograms
                .insert("energy".into(), histogram.snapshot());
            AccumulatorState::Gammaloop(Box::new(state))
        };
        let mut left = make(&[1.0, 3.0]);
        let mut right = make(&[2.0, 4.0, 6.0]);
        // An absent observable contributes a labelled partial result. Conflicting
        // geometry still prevents combining that observable.
        if let AccumulatorState::Gammaloop(state) = &mut left {
            let original = state.bundle.histograms["energy"].clone();
            state
                .bundle
                .histograms
                .insert("only_left".into(), original.clone());
            state
                .bundle
                .histograms
                .insert("different_bins".into(), original);
        }
        if let AccumulatorState::Gammaloop(state) = &mut right {
            let mut different = HistogramAccumulatorState::continuous(
                feynkit_observables::ContinuousHistogramConfig {
                    title: "Energy".into(),
                    type_description: "LO".into(),
                    phase: ObservablePhase::Real,
                    value_transform: ObservableValueTransform::Identity,
                    x_min: 0.,
                    x_max: 3.,
                    log_x_axis: false,
                    log_y_axis: false,
                    include_upper_edge: false,
                    n_bins: 3,
                },
            )
            .unwrap();
            for weight in [2., 4., 6.] {
                different.fill_continuous_sample(&[(0.5, weight)]).unwrap();
            }
            let incompatible = different.snapshot();
            state
                .bundle
                .histograms
                .insert("different_bins".into(), incompatible);
        }
        let observables = crate::services::results::combine_independent_observables(&[
            ("left", 2.0, Some(&left)),
            ("right", -0.5, Some(&right)),
        ])
        .unwrap();
        json!({"observables": observables, "observable_children": [
            {"name": "left", "coefficient": 2.0, "source": {"run_id": 1, "sample_count": 2}, "bundle": crate::services::results::observable_payload(&left).unwrap()},
            {"name": "right", "coefficient": -0.5, "source": {"run_id": 2, "sample_count": 3}, "bundle": crate::services::results::observable_payload(&right).unwrap()}
        ]})
    }

    #[tokio::test]
    #[cfg(feature = "symbolica")]
    async fn campaign_json_preserves_estimates_and_children_are_optional() {
        use crate::evaluation::observables::ObservableSnapshotBundle;
        let result = example_campaign();
        let aggregate = prepare_campaign_export(&result, false, "json").unwrap();
        assert!(aggregate.get("children").is_none());
        assert_eq!(aggregate["statistics_kind"], "independent_estimates");
        assert_eq!(
            aggregate["omitted_incompatible_histograms"],
            json!(["different_bins"])
        );
        assert!(serde_json::from_value::<ObservableSnapshotBundle>(aggregate.clone()).is_err());
        let histogram = &aggregate["histograms"]["energy"];
        assert_eq!(histogram["bins"][0]["value"], 2.0);
        assert!(
            (histogram["bins"][0]["error"].as_f64().unwrap().powi(2) - (4.0 + 1.0 / 3.0)).abs()
                < 1e-12
        );
        assert_eq!(histogram["underflow_bin"]["value"], 4.0);
        assert_eq!(histogram["overflow_bin"]["value"], 6.0);
        let full = prepare_campaign_export(&result, true, "json").unwrap();
        assert_eq!(full["histograms"], aggregate["histograms"]);
        assert_eq!(full["children"], result["observable_children"]);
        for include in [false, true] {
            let hwu =
                write_hwu(&prepare_campaign_export(&result, include, "hwu").unwrap()).unwrap();
            let imported = super::super::histogram_import::import_hwu(hwu)
                .await
                .unwrap()
                .0;
            assert_eq!(imported["histograms"]["energy"]["bins"][0]["value"], 2.0);
            assert_eq!(
                imported["histograms"].as_object().unwrap().len(),
                if include { 7 } else { 2 }
            );
            if include {
                assert_eq!(
                    imported["histograms"]["Child 1 (left) / energy"]["bins"][0]["value"],
                    2.0
                );
                assert_eq!(
                    imported["histograms"]["Child 2 (right) / energy"]["bins"][0]["value"],
                    4.0
                );
            }
        }
    }

    #[test]
    #[cfg(feature = "symbolica")]
    fn estimate_export_preserves_tiny_errors_without_synthesizing_moments() {
        for (value, error) in [(1.0, 1e-100), (1e308, 1.0)] {
            let mut result = example_campaign();
            let bin = &mut result["observables"]["histograms"]["energy"]["bins"][0];
            bin["value"] = json!(value);
            bin["error"] = json!(error);
            assert_eq!(
                prepare_campaign_export(&result, false, "json").unwrap()["histograms"]["energy"]["bins"]
                    [0],
                result["observables"]["histograms"]["energy"]["bins"][0]
            );
            assert!(write_hwu(&prepare_campaign_export(&result, false, "hwu").unwrap()).is_ok());
        }
        let mut result = example_campaign();
        result["observables"]["histograms"]["energy"]["bins"][0]["value"] = json!(0.0);
        assert!(prepare_campaign_export(&result, false, "json").is_ok());
    }

    #[test]
    #[cfg(feature = "symbolica")]
    fn discrete_estimate_export_keeps_labels_and_unknown_errors() {
        let mut result = example_campaign();
        let histogram = &mut result["observables"]["histograms"]["energy"];
        histogram["kind"] = json!("discrete");
        histogram["bins"][0]["bin_id"] = json!(-2);
        histogram["bins"][0]["label"] = json!("channel 0");
        histogram["bins"][0]["error"] = Value::Null;
        let output = prepare_campaign_export(&result, false, "json").unwrap();
        assert_eq!(output["histograms"], result["observables"]["histograms"]);
    }
}

#[cfg(test)]
mod partial_export_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn discrete_bins_export_as_unit_ranges_starting_at_their_id() {
        // Discrete estimate payloads carry ids and no edges.
        let bin = |id: i64, value: f64| {
            json!({"start": null, "stop": null, "x_min": null, "x_max": null,
                "bin_id": id, "value": value, "error": 0.5})
        };
        let bundle = json!({"histograms": {"channel": {"title": "Channel", "kind": "discrete",
            "bins": [bin(10, 2.0), bin(11, 3.0)]}}});
        let exported = write_hwu(&bundle).unwrap();
        assert!(
            exported
                .contains("  1.0000000000000000e1   1.1000000000000000e1   2.0000000000000000e0"),
            "{exported}"
        );
        // Re-imported, bin 10 starts at 10, so the dashboard keys it as id 10.
        let imported = super::super::histogram_import::import_hwu(exported)
            .await
            .unwrap()
            .0;
        let bins = &imported["histograms"]["channel"]["bins"];
        assert_eq!(bins[0]["start"], 10.0);
        assert_eq!(bins[0]["stop"], 11.0);
        assert_eq!(bins[1]["start"], 11.0);
    }
    #[test]
    fn campaign_partial_json_retains_unknown_errors_and_coverage() {
        let result = json!({"observables":{"statistics_kind":"independent_child_estimates",
            "coverage":{"partial":true,"contributing":["A"],"missing":["B"],"total_children":2},
            "histograms":{"h":{"sample_count":1,"coverage":{"partial":true,"contributing_count":1,"total_children":2},
                "bins":[{"start":0.,"stop":1.,"value":3.,"error":null}]}}}});
        let payload = prepare_campaign_export(&result, false, "json").unwrap();
        assert_eq!(payload, result["observables"]);
        assert!(
            write_hwu(&payload).is_err(),
            "HwU must not invent an error for the first sample"
        );
    }
}
