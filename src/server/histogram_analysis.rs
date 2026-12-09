//! Read-only analysis of published snapshots. Derived views never replace recovery state.
use super::{ApiError, Json};
use serde_json::{Value, json};

#[derive(serde::Deserialize)]
pub(super) struct RebinRequest {
    histogram: Value,
    factor: usize,
}

pub(super) async fn rebin(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    Json(mut request): Json<RebinRequest>,
) -> Result<Json<Value>, ApiError> {
    if request.histogram["kind"] == "source" {
        let source = &request.histogram;
        if source["version"] != 1 {
            return Err(ApiError::BadRequest(
                "unsupported observable source version".into(),
            ));
        }
        let run = source["run_id"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| ApiError::BadRequest("invalid run id".into()))?;
        let task = source["task_id"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or_else(|| ApiError::BadRequest("invalid task id".into()))?;
        let publication = source["publication_id"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or_else(|| ApiError::BadRequest("invalid publication id".into()))?;
        let name = source["name"]
            .as_str()
            .ok_or_else(|| ApiError::BadRequest("missing observable name".into()))?;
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
        let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_publications WHERE id=$1 AND run_id=$2 AND task_id=$3)")
            .bind(publication).bind(run).bind(task).fetch_one(&mut *tx).await.map_err(|e|ApiError::Internal(e.to_string()))?;
        if !exists {
            return Err(ApiError::NotFound(
                "observable source expired; refresh the view".into(),
            ));
        }
        let bundle =
            super::resources::observables::selected_bundle(&mut tx, publication, name).await?;
        let histogram = bundle["histograms"]
            .get(name)
            .ok_or_else(|| ApiError::NotFound("observable not found".into()))?;
        request.histogram = if source["estimator"] == "pooled" {
            histogram.clone()
        } else {
            histogram
                .get("statistics_payload")
                .unwrap_or(histogram)
                .clone()
        };
    }
    tokio::task::spawn_blocking(move || rebin_snapshot(request.histogram, request.factor))
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .map(Json)
}

#[cfg(feature = "symbolica")]
fn rebin_failure(error: feynkit_observables::ObservableError) -> Result<Value, ApiError> {
    match error {
        feynkit_observables::ObservableError::MissingCovariance { .. }
        | feynkit_observables::ObservableError::UnsupportedRebinning { .. } => {
            Ok(json!({"exact":false,"reason":error.to_string()}))
        }
        other => Err(ApiError::BadRequest(other.to_string())),
    }
}

fn rebin_snapshot(histogram: Value, factor: usize) -> Result<Value, ApiError> {
    if factor == 0 {
        return Err(ApiError::BadRequest("merge factor must be positive".into()));
    }
    #[cfg(feature = "symbolica")]
    {
        if histogram["kind"] == "independent" {
            if histogram["version"]
                != crate::evaluation::observable_estimates::INDEPENDENT_PAYLOAD_VERSION
            {
                return Err(ApiError::BadRequest(
                    "unsupported independent histogram version".into(),
                ));
            }
            let source: crate::evaluation::observables::IndependentHistogram =
                serde_json::from_value(histogram["value"].clone()).map_err(|e| {
                    ApiError::BadRequest(format!("invalid independent histogram: {e}"))
                })?;
            let size = source.layout().bins().len();
            if factor > size {
                return Err(ApiError::BadRequest(
                    "merge factor exceeds histogram size".into(),
                ));
            }
            let mut boundaries = (0..size).step_by(factor).collect::<Vec<_>>();
            boundaries.push(size);
            let rebinned = match source.rebin_at(&boundaries) {
                Ok(value) => value,
                Err(reason) => return rebin_failure(reason),
            };
            let mut result = crate::evaluation::observable_estimates::histogram_payload(&rebinned)
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            result["exact"] = json!(true);
            return Ok(result);
        }
        let histogram: crate::evaluation::observables::HistogramSnapshot =
            serde_json::from_value(histogram)
                .map_err(|e| ApiError::BadRequest(format!("invalid observable snapshot: {e}")))?;
        histogram
            .validate()
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        if factor > histogram.bins.len() {
            return Err(ApiError::BadRequest(
                "merge factor exceeds histogram size".into(),
            ));
        }
        let mut boundaries = (0..histogram.bins.len())
            .step_by(factor)
            .collect::<Vec<_>>();
        boundaries.push(histogram.bins.len());
        let rebinned = match histogram.rebin_at(&boundaries) {
            Ok(histogram) => histogram,
            Err(reason) => return rebin_failure(reason),
        };
        let bins = rebinned.bins.iter().enumerate().map(|(index, bin)| {
            let value = (rebinned.sample_count>0).then(||bin.average(rebinned.sample_count));
            let error = crate::services::results::available_error(rebinned.variance(index))
                .ok_or_else(|| ApiError::BadRequest("invalid rebinned bin moments".into()))?;
            Ok(json!({"start":bin.x_min,"stop":bin.x_max,"value":value,"error":error,
                "entry_count":bin.entry_count,"sum_weights":bin.sum_weights,"sum_weights_squared":bin.sum_weights_squared,
                "mitigated_fill_count":bin.mitigated_fill_count,"bin_id":bin.bin_id,"label":bin.label}))
        }).collect::<Result<Vec<_>, ApiError>>()?;
        Ok(json!({"exact":true,"bins":bins,"statistical_status":rebinned.statistical_status()}))
    }
    #[cfg(not(feature = "symbolica"))]
    {
        let _ = histogram;
        Ok(json!({"exact":false,"reason":"observable analysis requires the symbolica feature"}))
    }
}

#[cfg(all(test, feature = "symbolica"))]
mod tests {
    use super::*;
    use crate::evaluation::observables::*;
    #[test]
    fn rebin_uses_recorded_covariance_and_never_implies_independence() {
        let mut h =
            HistogramAccumulatorState::continuous(feynkit_observables::ContinuousHistogramConfig {
                title: "x".into(),
                type_description: "AL".into(),
                phase: ObservablePhase::Real,
                value_transform: ObservableValueTransform::Identity,
                x_min: 0.,
                x_max: 4.,
                log_x_axis: false,
                log_y_axis: false,
                include_upper_edge: false,
                n_bins: 4,
            })
            .unwrap();
        h.configure_statistics(CovarianceMode::Full).unwrap();
        h.fill_continuous_sample(&[(0.5, 1.), (1.5, -1.)]).unwrap();
        h.fill_continuous_sample(&[(0.5, 3.), (1.5, -3.)]).unwrap();
        let original = serde_json::to_value(h.snapshot()).unwrap();
        let mut corrupt = original.clone();
        corrupt["bins"][0]["centered"]["co_moment"] = json!(-1.);
        assert!(rebin_snapshot(corrupt, 2).is_err());
        let result = rebin_snapshot(original.clone(), 2).unwrap();
        assert_eq!(result["exact"], true);
        assert_eq!(result["bins"][0]["value"], 0.);
        assert_eq!(result["bins"][0]["error"], 0.);
        assert_eq!(serde_json::to_value(h.snapshot()).unwrap(), original);
        let mut h =
            HistogramAccumulatorState::continuous(feynkit_observables::ContinuousHistogramConfig {
                title: "x".into(),
                type_description: "AL".into(),
                phase: ObservablePhase::Real,
                value_transform: ObservableValueTransform::Identity,
                x_min: 0.,
                x_max: 4.,
                log_x_axis: false,
                log_y_axis: false,
                include_upper_edge: false,
                n_bins: 4,
            })
            .unwrap();
        h.fill_continuous_sample(&[(0.5, 1.), (1.5, -1.)]).unwrap();
        h.fill_continuous_sample(&[]).unwrap();
        assert_eq!(
            rebin_snapshot(serde_json::to_value(h.snapshot()).unwrap(), 2).unwrap()["exact"],
            false
        );
        assert_eq!(
            rebin_snapshot(serde_json::to_value(h.snapshot()).unwrap(), 4).unwrap()["exact"],
            true
        );
    }
}
