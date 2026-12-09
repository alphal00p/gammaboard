use crate::server::panels::{PanelState, TableStateOptions, table_panel_with_payload_and_options};
use serde_json::{Value as JsonValue, json};

pub(crate) fn histogram_bundle_panel(
    panel_id: &str,
    expanded_label: &str,
    mut payload: JsonValue,
) -> Option<PanelState> {
    let object = payload.as_object_mut()?;
    object.insert(
        "expands_to".to_string(),
        json!({ "kind": "histogram", "source": "selected_row" }),
    );
    object.insert("expanded_label".to_string(), json!(expanded_label));
    object.entry("actions").or_insert_with(|| json!({}))["upload_bundle"] = json!(true);
    object.entry("actions").or_insert_with(|| json!({}))["export"] = json!(true);
    let histograms = object
        .get("histogram_catalog")
        .or_else(|| object.get("histograms"))?
        .as_object()?;
    let rows = histograms
        .iter()
        .map(|(name, histogram)| {
            vec![
                json!(name),
                histogram.get("title").cloned().unwrap_or(JsonValue::Null),
                histogram.get("phase").cloned().unwrap_or(JsonValue::Null),
                histogram
                    .get("sample_count")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
                histogram.get("bin_count").cloned().unwrap_or_else(|| {
                    json!(
                        histogram
                            .get("bins")
                            .and_then(JsonValue::as_array)
                            .map_or(0, Vec::len)
                    )
                }),
            ]
        })
        .collect();
    let row_keys = histograms.keys().cloned().collect();

    Some(table_panel_with_payload_and_options(
        panel_id,
        vec![
            "Name".to_string(),
            "Title".to_string(),
            "Phase".to_string(),
            "Samples".to_string(),
            "Bins".to_string(),
        ],
        rows,
        Some(payload),
        TableStateOptions {
            visible_column_indices: vec![0, 1, 2, 3, 4],
            row_keys: Some(row_keys),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_titles_also_show_names() {
        let panel = histogram_bundle_panel(
            "observables",
            "Observable",
            json!({"histograms": {
                "higgs_energy_002": {"title":"H E","bins":[]}
            }}),
        )
        .unwrap();
        let value = serde_json::to_value(panel).unwrap();
        assert_eq!(value["visible_column_indices"], json!([0, 1, 2, 3, 4]));
        assert_eq!(value["rows"][0][0], "higgs_energy_002");
        assert_eq!(value["rows"][0][1], "H E");
    }

    #[test]
    fn repeated_titles_show_the_distinct_observable_names() {
        let panel = histogram_bundle_panel(
            "campaign_histograms",
            "Observables",
            json!({
                "histograms": {
                    "jet_pt_002": {"title":"jet_pt","bins":[]},
                    "jet_pt_050": {"title":"jet_pt","bins":[]}
                }
            }),
        )
        .unwrap();
        let value = serde_json::to_value(panel).unwrap();
        assert_eq!(value["row_keys"], json!(["jet_pt_002", "jet_pt_050"]));
        assert_eq!(value["visible_column_indices"], json!([0, 1, 2, 3, 4]));
    }
}
