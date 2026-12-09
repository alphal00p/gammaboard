//! Immutable scientific publications. Histogram arrays and definitions are stored
//! separately; current/output/checkpoint heads can reference the same publication.
use crate::database_traffic as traffic;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, QueryBuilder};
use std::collections::BTreeMap;

fn split(
    value: &mut Value,
    path: &mut Vec<String>,
    definitions: &mut BTreeMap<String, Value>,
    histograms: &mut Vec<(String, String, Value)>,
) {
    match value {
        Value::Object(fields) => {
            let identity = fields
                .get("definition_id")
                .map(|id| serde_json::to_vec(id).expect("definition id"));
            if let Some(definition) = fields.get_mut("definition").filter(|v| v.is_object()) {
                let id = if let Some(identity) = identity {
                    format!("definition:{:x}", Sha256::digest(identity))
                } else {
                    format!(
                        "source:{:x}",
                        Sha256::digest(serde_json::to_vec(&*definition).expect("JSON value"))
                    )
                };
                definitions
                    .entry(id.clone())
                    .or_insert_with(|| definition.take());
                *definition = json!({"$definition":id});
            }
            for (key, child) in fields.iter_mut() {
                path.push(key.clone());
                if key == "histograms"
                    && let Some(entries) = child.as_object_mut()
                {
                    for (name, histogram) in entries {
                        path.push(name.clone());
                        let id = serde_json::to_string(path).expect("path");
                        histograms.push((id.clone(), name.clone(), histogram.take()));
                        *histogram = json!({"$histogram":id});
                        path.pop();
                    }
                } else {
                    split(child, path, definitions, histograms);
                }
                path.pop();
            }
        }
        Value::Array(values) => {
            for (i, child) in values.iter_mut().enumerate() {
                path.push(i.to_string());
                split(child, path, definitions, histograms);
                path.pop();
            }
        }
        _ => {}
    }
}

fn projection(value: &Value, diagnostics: bool) -> Value {
    if value["kind"] == "full_vector" {
        return Value::Null;
    }
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter_map(|(key, value)| {
                    if ["observables", "observable_receiver", "histogram_receivers"]
                        .contains(&key.as_str())
                        || !diagnostics && key == "diagnostics"
                    {
                        return None;
                    }
                    let value = match key.as_str() {
                        "bundle" => json!({"histograms":{}}),
                        "histograms" => {
                            if value.is_array() {
                                json!([])
                            } else {
                                json!({})
                            }
                        }
                        "discrete_bins" => json!({}),
                        "max_weighted_positive_sample" | "max_weighted_negative_sample"
                            if !diagnostics =>
                        {
                            Value::Null
                        }
                        "extrema" if !diagnostics => json!(
                            value
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|_| json!({"positive":null,"negative":null}))
                                .collect::<Vec<_>>()
                        ),
                        _ => projection(value, diagnostics),
                    };
                    Some((key.clone(), value))
                })
                .collect(),
        ),
        Value::Array(values) => {
            Value::Array(values.iter().map(|v| projection(v, diagnostics)).collect())
        }
        value => value.clone(),
    }
}

fn json_size_bound(value: &Value) -> usize {
    match value {
        Value::Object(fields) => {
            2 + fields
                .iter()
                .map(|(k, v)| 6 * k.len() + 4 + json_size_bound(v))
                .sum::<usize>()
        }
        Value::Array(values) => 2 + values.iter().map(|v| 1 + json_size_bound(v)).sum::<usize>(),
        Value::String(s) => 2 + 6 * s.len(),
        _ => 32,
    }
}

/// Serialize reference changes and collection for one run. Readers use repeatable-read
/// transactions, so a concurrent collector cannot erase an in-flight source view.
pub(crate) async fn lock(conn: &mut PgConnection, run: i32) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('publication-retention',$1))")
        .bind(i64::from(run))
        .execute(traffic::write(conn))
        .await?;
    Ok(())
}

/// Keep latest task outputs, committed recovery/stage states and the exact source
/// represented in a campaign baseline. History and presentation caches are not roots.
pub(crate) async fn collect(conn: &mut PgConnection, run: i32) -> Result<(), sqlx::Error> {
    lock(conn, run).await?;
    sqlx::query(r#"
        DELETE FROM run_stage_snapshots s WHERE s.run_id=$1
        AND s.id NOT IN (SELECT max(id) FROM run_stage_snapshots WHERE run_id=$1 GROUP BY task_id)
        AND NOT EXISTS (SELECT 1 FROM campaign_observable_sources c WHERE c.child_run_id=$1 AND c.source_id=s.id::text)
    "#).bind(run).execute(traffic::write(&mut *conn)).await?;
    sqlx::query(r#"
        DELETE FROM persisted_observable_snapshots s WHERE s.run_id=$1
        AND s.id NOT IN (SELECT max(id) FROM persisted_observable_snapshots WHERE run_id=$1 GROUP BY task_id)
        AND NOT EXISTS (SELECT 1 FROM run_sampler_checkpoints c WHERE c.run_id=$1
            AND (c.sampler_checkpoint->>'output_snapshot_id')::bigint=s.id)
        AND NOT EXISTS (SELECT 1 FROM campaign_observable_sources c WHERE c.child_run_id=$1 AND c.source_id='output:'||s.id::text)
    "#).bind(run).execute(traffic::write(&mut *conn)).await?;
    sqlx::query(r#"
        DELETE FROM task_publications p WHERE p.run_id=$1 AND p.id NOT IN (
            SELECT (current_observable->>'id')::bigint FROM runs WHERE id=$1 AND current_observable->>'kind'='publication'
            UNION SELECT (persisted_observable->>'id')::bigint FROM persisted_observable_snapshots WHERE run_id=$1 AND persisted_observable->>'kind'='publication'
            UNION SELECT (sampler_checkpoint#>>'{observable_state,id}')::bigint FROM run_sampler_checkpoints WHERE run_id=$1 AND sampler_checkpoint#>>'{observable_state,kind}'='publication'
            UNION SELECT (observable_state->>'id')::bigint FROM run_stage_snapshots WHERE run_id=$1 AND observable_state->>'kind'='publication'
            UNION SELECT publication_id FROM campaign_observable_outputs o JOIN run_tasks t ON t.id=o.task_id WHERE t.run_id=$1
        )
    "#).bind(run).execute(traffic::write(conn)).await?;
    Ok(())
}

pub(crate) async fn write(
    conn: &mut PgConnection,
    run: i32,
    task: impl Into<Option<i64>> + Send,
    mut value: Value,
) -> Result<Value, sqlx::Error> {
    let task = task.into();
    lock(conn, run).await?;
    let hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&value).map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        )
    );
    // Exact equality only: never infer identical scientific state from sample counts.
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM task_publications WHERE run_id=$1 AND task_id IS NOT DISTINCT FROM $2 AND content_hash=$3 ORDER BY id DESC LIMIT 1")
        .bind(run).bind(task).bind(&hash).fetch_optional(traffic::read(&mut *conn)).await?;
    if let Some(id) = existing {
        return Ok(reference(id, &value));
    }
    let original = reference(0, &value);
    let mut definitions = BTreeMap::new();
    let mut histograms = Vec::new();
    split(
        &mut value,
        &mut Vec::new(),
        &mut definitions,
        &mut histograms,
    );
    for (key, definition) in definitions {
        sqlx::query("INSERT INTO observable_definitions(id,payload) VALUES($1,$2) ON CONFLICT(id) DO NOTHING")
            .bind(key).bind(traffic::config(definition)).execute(traffic::write_definitions(&mut *conn)).await?;
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO task_publications(run_id,task_id,body,content_hash) VALUES($1,$2,$3,$4) RETURNING id",
    )
    .bind(run)
    .bind(task)
    .bind(traffic::publication(&value))
    .bind(hash)
    .fetch_one(traffic::read(&mut *conn))
    .await?;
    // Separate bound values avoid PostgreSQL's aggregate JSONB array limit.
    // Bound batches in rows and estimated bytes, without another JSON serialization.
    let mut rows = histograms.into_iter().peekable();
    while rows.peek().is_some() {
        let mut bytes = 0;
        let mut batch = Vec::new();
        while let Some((_, _, payload)) = rows.peek() {
            let size = json_size_bound(payload);
            if !batch.is_empty() && (batch.len() == 64 || bytes + size > 8 * 1024 * 1024) {
                break;
            }
            bytes += size;
            let (path, name, payload) = rows.next().unwrap();
            let parts: Vec<String> = serde_json::from_str(&path).expect("encoded path");
            let primary = parts
                .first()
                .is_none_or(|p| !["histograms", "histogram_receivers"].contains(&p.as_str()));
            let catalog = json!({"title":payload["title"],"phase":payload["phase"],"sample_count":payload["sample_count"],"bin_count":payload["bins"].as_array().map_or(0,Vec::len),"coverage":payload["coverage"]});
            batch.push((path, name, payload, catalog, primary));
        }
        let mut query = QueryBuilder::new(
            "INSERT INTO publication_histograms(publication_id,path,name,payload,catalog,primary_view) ",
        );
        query.push_values(batch, |mut row, (path, name, payload, catalog, primary)| {
            row.push_bind(id)
                .push_bind(path)
                .push_bind(name)
                .push_bind(traffic::publication(payload))
                .push_bind(traffic::publication(catalog))
                .push_bind(primary);
        });
        query.build().execute(traffic::write(&mut *conn)).await?;
    }
    let mut reference = original;
    reference["id"] = json!(id.to_string());
    Ok(reference)
}

fn reference(id: i64, value: &Value) -> Value {
    // Only cumulative statistical estimates have sampling progression history.
    // Custom outputs, controller tables and raster arrays retain their current
    // publication, never a history of complete output payloads.
    let plot = if matches!(
        value["kind"].as_str(),
        Some("vector" | "gammaloop" | "stratified")
    ) {
        projection(value, false)
    } else if value.get("sampling_statistics").is_some() {
        json!({"sampling_statistics":value["sampling_statistics"],"coverage":value["coverage"]})
    } else {
        Value::Null
    };
    let count = if let Some(n) = value
        .pointer("/sampling_statistics/samples")
        .and_then(Value::as_i64)
    {
        n
    } else if value["kind"] == "full_vector" {
        value["values_row_major"].as_array().map_or(0, Vec::len) as i64
            / value["components"].as_array().map_or(1, |v| v.len().max(1)) as i64
    } else if value["kind"] == "stratified" {
        value["strata"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["attempts"].as_i64())
            .sum()
    } else {
        [
            "/estimate/projection/state/count",
            "/projection/state/count",
            "/estimate/components/0/state/count",
            "/components/0/state/count",
        ]
        .iter()
        .find_map(|path| value.pointer(path).and_then(Value::as_i64))
        .unwrap_or(0)
    };
    let mut reference =
        json!({"kind":"publication","version":1,"id":id.to_string(),"sample_count":count});
    if !plot.is_null() {
        reference["plot"] = plot;
        reference["diagnostics"] = projection(value, true);
    }
    reference
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splitting_preserves_names_and_separates_statistical_payloads() {
        let mut value = json!({"kind":"gammaloop","estimate":{"count":2},"bundle":{"definition":{"a":1},"histograms":{
            "same/name":{"title":"same","bins":[1,2]},"same~name":{"title":"same","bins":[3,4]}}}});
        let mut definitions = BTreeMap::new();
        let mut histograms = Vec::new();
        split(
            &mut value,
            &mut Vec::new(),
            &mut definitions,
            &mut histograms,
        );
        assert_eq!(definitions.len(), 1);
        assert_eq!(histograms.len(), 2);
        assert_ne!(histograms[0].0, histograms[1].0);
        assert_eq!(
            projection(&value, false)["bundle"],
            json!({"histograms":{}})
        );
        assert_eq!(projection(&value, false)["estimate"]["count"], 2);
    }
}
