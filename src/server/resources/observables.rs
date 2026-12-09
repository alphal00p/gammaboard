//! Read-only selected-observable views; partial data never enters recovery APIs.
use super::ApiError;
use crate::server::panels::*;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

fn database(error: sqlx::Error) -> ApiError {
    ApiError::Internal(error.to_string())
}

pub(crate) async fn selected_bundle(
    conn: &mut PgConnection,
    publication: i64,
    name: &str,
) -> Result<Value, ApiError> {
    let mut value:Value=sqlx::query_scalar("SELECT selected_publication_fields(body,id,$2) FROM task_publications WHERE id=$1 AND version=1")
        .bind(publication).bind(name).fetch_one(conn).await.map_err(database)?;
    if let Some(bundle) = value.get("observables") {
        return Ok(bundle.clone());
    }
    display_statistics(&mut value)?;
    let state = crate::evaluation::AccumulatorState::from_json(&value)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    crate::services::results::observable_payload(&state)
        .ok_or_else(|| ApiError::NotFound("observable result unavailable".into()))
}

/// FeynKit's statistics-checkpoint protocol at the pinned revision. The crate keeps its
/// `PROTOCOL_VERSION` private and the selected view cannot be restored to check it, so
/// this must follow every dependency bump.
const STATISTICS_PROTOCOL_VERSION: u64 = 5;

fn selected_histograms(receiver: &Value) -> Result<&Value, ApiError> {
    let stats = &receiver["statistics"];
    if stats["version"] != STATISTICS_PROTOCOL_VERSION
        || stats["definition_id"].is_null()
        || stats["definition_id"] != receiver["definition_id"]
    {
        return Err(ApiError::Internal(
            "incompatible published observable statistics".into(),
        ));
    }
    Ok(&stats["histograms"])
}

// Selected statistics are display-only: do not try to restore a complete receiver
// from a subset or compile the worker definition merely to render one histogram.
fn display_statistics(value: &mut Value) -> Result<(), ApiError> {
    if let Some(receiver) = value
        .as_object_mut()
        .and_then(|v| v.remove("observable_receiver"))
    {
        value["bundle"] = json!({"definition":null,"histograms":selected_histograms(&receiver)?});
    }
    if let Some(pooled) = value.get_mut("pooled") {
        display_statistics(pooled)?;
    }
    if let Some(receivers) = value
        .as_object_mut()
        .and_then(|v| v.remove("histogram_receivers"))
    {
        #[cfg(feature = "symbolica")]
        {
            let probabilities = value
                .pointer("/plan/probabilities")
                .and_then(Value::as_array)
                .ok_or_else(|| ApiError::Internal("missing stratum probabilities".into()))?;
            let receivers = receivers
                .as_array()
                .ok_or_else(|| ApiError::Internal("invalid stratum receivers".into()))?;
            if probabilities.len() != receivers.len() {
                return Err(ApiError::Internal("incomplete stratum publication".into()));
            }
            let histograms = receivers
                .iter()
                .zip(probabilities)
                .map(|(receiver, p)| {
                    let p = p
                        .as_f64()
                        .ok_or_else(|| ApiError::Internal("invalid stratum probability".into()))?;
                    let mut histograms: std::collections::BTreeMap<
                        String,
                        crate::evaluation::observables::HistogramSnapshot,
                    > = serde_json::from_value(selected_histograms(receiver)?.clone())
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    for h in histograms.values_mut() {
                        h.rescale(p)
                            .map_err(|error| ApiError::Internal(error.to_string()))?;
                    }
                    Ok(json!({"definition":null,"histograms":histograms}))
                })
                .collect::<Result<Vec<Value>, ApiError>>()?;
            value["histograms"] = json!(histograms);
        }
        #[cfg(not(feature = "symbolica"))]
        {
            let _ = receivers;
            return Err(ApiError::Internal(
                "observable statistics require symbolica".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn task_panels(
    pool: &PgPool,
    run: i32,
    task: i64,
    panel_state: &Value,
    _source_revision: &str,
) -> Result<Option<Value>, ApiError> {
    let campaign: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_tasks t JOIN runs r ON r.id=t.run_id WHERE t.id=$1 AND r.id=$2 AND t.kind='integration_campaign' AND NOT r.archived)")
        .bind(task).bind(run).fetch_one(pool).await.map_err(database)?;
    if campaign {
        crate::stores::campaign_resources::observables::latest(pool, run, task)
            .await
            .map_err(database)?;
    }
    let mut tx = pool.begin().await.map_err(database)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(database)?;
    type SourceHead = (String, String, bool, Option<Value>, Option<Value>);
    let row:Option<SourceHead>=sqlx::query_as("SELECT t.kind,t.state,r.archived,CASE WHEN t.state='active' AND t.kind='sample' THEN r.current_observable ELSE NULL END,(SELECT persisted_observable FROM persisted_observable_snapshots WHERE task_id=t.id ORDER BY id DESC LIMIT 1) FROM run_tasks t JOIN runs r ON r.id=t.run_id WHERE t.id=$1 AND r.id=$2")
        .bind(task).bind(run).fetch_optional(&mut *tx).await.map_err(database)?;
    let Some((kind, state, archived, current, saved)) = row else {
        return Err(ApiError::NotFound("task not found".into()));
    };
    let reference = if kind == "integration_campaign" && !archived {
        sqlx::query_scalar::<_, i64>(
            "SELECT publication_id FROM campaign_observable_outputs WHERE task_id=$1",
        )
        .bind(task)
        .fetch_optional(&mut *tx)
        .await
        .map_err(database)?
        .map(|id| json!({"kind":"publication","version":1,"id":id.to_string()}))
    } else {
        current.or(saved)
    };
    let Some(reference) = reference.filter(|r| r["kind"] == "publication") else {
        return Ok(None);
    };
    let id = reference["id"]
        .as_str()
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or_else(|| ApiError::Internal("invalid publication reference".into()))?;
    let rows:Vec<(String,Value)>=sqlx::query_as("SELECT DISTINCT ON(name) name,catalog FROM publication_histograms WHERE publication_id=$1 ORDER BY name,primary_view DESC,path")
        .bind(id).fetch_all(&mut *tx).await.map_err(database)?;
    if rows.is_empty() {
        let incompatible:bool=sqlx::query_scalar("SELECT COALESCE(jsonb_array_length(body#>'{observables,omitted_incompatible_histograms}')>0,false) FROM task_publications WHERE id=$1")
            .bind(id).fetch_one(&mut *tx).await.map_err(database)?;
        if !incompatible {
            return Ok(None);
        }
    }
    let catalog = rows.into_iter().collect::<serde_json::Map<_, _>>();
    let panel_id = if kind == "integration_campaign" {
        "campaign_histograms"
    } else {
        "gammaloop_histogram_bundle"
    };
    let selected = panel_state
        .get(panel_id)
        .and_then(|v| v.get("selected_histogram"))
        .and_then(Value::as_str)
        .filter(|name| catalog.contains_key(*name))
        .or_else(|| catalog.keys().next().map(String::as_str))
        .unwrap_or_default()
        .to_owned();
    let mut bundle = selected_bundle(&mut tx, id, &selected).await?;
    bundle["histogram_catalog"] = json!(catalog);
    bundle["view_subset"] = json!(true);
    bundle["primary_histogram_name"] = json!(selected);
    bundle["export_source"] = json!({"kind":if kind=="integration_campaign" && !archived {"campaign"} else {"task"},"run_id":run,"task_id":task.to_string(),"publication_id":id.to_string()});
    for (name, histogram) in bundle["histograms"].as_object_mut().into_iter().flatten() {
        let source = json!({"kind":"source","version":1,"run_id":run,"task_id":task.to_string(),"publication_id":id.to_string(),"name":name});
        if histogram.get("correlations").is_some() {
            let mut pooled = source.clone();
            pooled["estimator"] = json!("pooled");
            histogram["pooled_statistics_payload"] = pooled;
        }
        histogram["statistics_payload"] = source;
        histogram.as_object_mut().unwrap().remove("correlations");
        for key in ["bins", "underflow_bin", "overflow_bin"] {
            let keep = |bin: &mut Value| {
                if let Some(fields) = bin.as_object_mut() {
                    fields.retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "x_min"
                                | "x_max"
                                | "start"
                                | "stop"
                                | "bin_id"
                                | "label"
                                | "entry_count"
                                | "sum_weights"
                                | "sum_weights_squared"
                                | "mitigated_fill_count"
                                | "value"
                                | "error"
                                | "estimate"
                                | "pooled"
                                | "arithmetic_roundoff_bound"
                                | "variance_roundoff_bound"
                        )
                    });
                }
            };
            if key == "bins" {
                if let Some(bins) = histogram[key].as_array_mut() {
                    bins.iter_mut().for_each(keep);
                }
            } else if let Some(bin) = histogram.get_mut(key) {
                keep(bin);
            }
        }
    }
    tx.commit().await.map_err(database)?;
    let panel = crate::server::task_panels::observable::histogram_bundle_panel(
        panel_id,
        "Observable",
        bundle,
    )
    .ok_or_else(|| ApiError::Internal("invalid observable catalog".into()))?;
    let spec = sized_panel_spec(
        panel_id,
        "Observables",
        PanelKind::Table,
        PanelHistoryMode::None,
        PanelWidth::Full,
    );
    let response = PanelResponse::new(
        format!("run:{run}:task:{task}:observables"),
        None,
        vec![spec],
        vec![replace_panel(panel)],
        ["active", "pending"].contains(&state.as_str()).then_some(
            if kind == "integration_campaign" {
                10000
            } else {
                3000
            },
        ),
    );
    let mut response =
        serde_json::to_value(response).map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut sections = if kind == "integration_campaign" {
        vec!["result", "observables", "summary"]
    } else {
        vec!["result", "observables", "diagnostics", "summary"]
    };
    if reference.pointer("/plot/kind").and_then(Value::as_str) == Some("stratified") {
        sections.push("strata");
    }
    response["available_sections"] = json!(sections);
    Ok(Some(response))
}
