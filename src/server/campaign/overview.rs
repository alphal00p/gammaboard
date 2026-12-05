use super::*;
use crate::server::panels::{
    format_bytes_human, key_value, key_value_panel, table_panel_with_payload,
};

pub(super) async fn load(
    store: &PgStore,
    run: i32,
    task: i64,
    range: &performance_panels::history::RangeQuery,
) -> Result<Value, ApiError> {
    let raw: Value=sqlx::query_scalar(r#"
        WITH children AS (SELECT id FROM runs WHERE parent_run_id=$1 AND parent_task_id=$2 AND spawn_kind='integration_campaign'),
        fleet AS (
            SELECT n.name,n.uuid,n.active_role,r.metrics,r.rss_bytes,r.created_at,
                r.metrics->>'node_uuid'=n.uuid AND r.metrics->>'task_id'=t.id::text
                    AND r.metrics->>'epoch' IS NOT NULL AS matched
            FROM nodes n LEFT JOIN run_tasks t ON t.run_id=n.active_run_id AND t.state='active'
            LEFT JOIN LATERAL (
                SELECT metrics,rss_bytes,created_at FROM evaluator_performance_latest
                WHERE worker_id=n.name AND run_id=n.active_run_id AND n.active_role='evaluator'
                UNION ALL SELECT metrics,rss_bytes,created_at FROM sampler_aggregator_performance_latest
                WHERE worker_id=n.name AND run_id=n.active_run_id AND n.active_role='sampler_aggregator'
            ) r ON true
            WHERE n.lease_expires_at>now() AND n.active_run_id IN (SELECT id FROM children)
        )
        SELECT jsonb_build_object('ids',COALESCE((SELECT jsonb_agg(id) FROM children),'[]'),
            'children_total',(SELECT count(*) FROM children),
            'children_defined',(SELECT jsonb_array_length(task->'children') FROM run_tasks WHERE id=$2),
            'children_failed',(SELECT count(*) FROM children c WHERE EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=c.id AND t.state='failed')),
            'children_active',(SELECT count(*) FROM children c WHERE NOT EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=c.id AND t.state='failed') AND EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=c.id AND t.state='active') AND EXISTS(SELECT 1 FROM nodes n WHERE n.active_run_id=c.id AND n.lease_expires_at>now())),
            'children_completed',(SELECT count(*) FROM children c WHERE EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=c.id) AND NOT EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=c.id AND t.state<>'completed')),
            'publishing_samples',(SELECT COALESCE(sum(nr_completed_samples),0) FROM run_tasks WHERE run_id IN(SELECT id FROM children) AND task->>'kind'='sample' AND COALESCE((task->>'publish_result')::bool,true)),
            'nonpublishing_samples',(SELECT COALESCE(sum(nr_completed_samples),0) FROM run_tasks WHERE run_id IN(SELECT id FROM children) AND task->>'kind'='sample' AND NOT COALESCE((task->>'publish_result')::bool,true)),
            'publishing_core_hours',(SELECT COALESCE(sum(task_cpu_seconds(id,cpu_seconds)),0)/3600.0 FROM run_tasks WHERE run_id IN(SELECT id FROM children) AND task->>'kind'='sample' AND COALESCE((task->>'publish_result')::bool,true)),
            'samples',(SELECT COALESCE(sum(nr_completed_samples),0) FROM runs WHERE id IN (SELECT id FROM children)),
            'core_hours',(SELECT COALESCE(sum(task_cpu_seconds(id,cpu_seconds)),0)/3600.0 FROM run_tasks WHERE run_id IN (SELECT id FROM children)),
            'evaluators',(SELECT count(*) FROM fleet WHERE active_role='evaluator'),
            'samplers',(SELECT count(*) FROM fleet WHERE active_role='sampler_aggregator'),
            'fresh',(SELECT count(*) FROM fleet WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now()),
            'rss',(SELECT sum(rss_bytes) FROM fleet WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now() AND rss_bytes>=0),
            'memory_reports',(SELECT count(*) FROM fleet WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now() AND rss_bytes>=0))
    "#).bind(run).bind(task).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let ids: Vec<i32> = serde_json::from_value(raw["ids"].clone())
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (history, lifetime) =
        super::super::resources::performance::campaign_view(store, &ids, range).await?;
    let m = history.campaign_measurements();
    let live = raw["evaluators"].as_i64().unwrap_or(0) + raw["samplers"].as_i64().unwrap_or(0);
    let totals = lifetime
        .as_ref()
        .unwrap_or(&history)
        .campaign_measurements();
    let total = raw["children_total"]
        .as_i64()
        .unwrap_or(0)
        .max(raw["children_defined"].as_i64().unwrap_or(0));
    let active = raw["children_active"].as_i64().unwrap_or(0);
    let failed = raw["children_failed"].as_i64().unwrap_or(0);
    let completed = raw["children_completed"].as_i64().unwrap_or(0);
    let end = history
        .resource
        .as_ref()
        .and_then(|r| r.recorded_until_ms)
        .or_else(|| history.bounds.map(|r| r[1]));
    let mut result = response(
        format!("campaign:{run}:{task}:overview"),
        vec![
            (
                "Current resources",
                key_value_panel(
                    "performance_overview",
                    vec![
                        key_value(
                            "live_workers",
                            "Live evaluators / samplers",
                            format!("{} / {}", raw["evaluators"], raw["samplers"]),
                        ),
                        key_value(
                            "coverage",
                            "Fresh reports / live workers",
                            format!("{} / {live}", raw["fresh"]),
                        ),
                        key_value(
                            "rss",
                            "Current GammaBoard RSS (excludes Python/GPU)",
                            raw["rss"].as_i64().map(format_bytes_human),
                        ),
                        key_value(
                            "memory_coverage",
                            "Memory reports / live workers",
                            format!("{} / {live}", raw["memory_reports"]),
                        ),
                    ],
                ),
            ),
            (
                "Activity — selected interval",
                key_value_panel(
                    "campaign_activity",
                    vec![
                        key_value("accepted_rate", "Accepted samples / s", &m["rate"]),
                        key_value(
                            "observed_seconds",
                            "Reporting worker-time (s)",
                            &m["worker_seconds"],
                        ),
                        key_value(
                            "window_seconds",
                            "Recorded window (s)",
                            m["selection"].as_array().and_then(|r| {
                                Some((r[1].as_i64()? - r[0].as_i64()?) as f64 / 1000.)
                            }),
                        ),
                    ],
                ),
            ),
            (
                "Activity breakdown — selected interval",
                table_panel_with_payload(
                    "busy_rates",
                    vec![
                        "Role".into(),
                        "Compute wall time (%)".into(),
                        "I/O wall time (%)".into(),
                    ],
                    vec![
                        vec![
                            json!("Evaluators"),
                            m["busy"][0].clone(),
                            m["busy"][1].clone(),
                        ],
                        vec![
                            json!("Samplers"),
                            m["busy"][2].clone(),
                            m["busy"][3].clone(),
                        ],
                    ],
                    Some(
                        json!({"description":"Includes all child reports overlapping this common interval, including recently stopped children. Activity is weighted by reporting worker-time; missing measurements are unavailable, not zero."}),
                    ),
                ),
            ),
            (
                "Campaign totals — all recorded history",
                key_value_panel(
                    "campaign_totals",
                    vec![
                        key_value(
                            "children",
                            "Children: active / waiting / completed / failed",
                            format!(
                                "{active} / {} / {completed} / {failed}",
                                (total - active - completed - failed).max(0)
                            ),
                        ),
                        key_value(
                            "samples",
                            "Accepted samples (all child stages)",
                            &raw["samples"],
                        ),
                        key_value(
                            "publishing_samples",
                            "Publishing samples",
                            &raw["publishing_samples"],
                        ),
                        key_value(
                            "nonpublishing_samples",
                            "Training / non-publishing samples",
                            &raw["nonpublishing_samples"],
                        ),
                        key_value(
                            "core_hours",
                            "Allocated core-hours (all stages)",
                            &raw["core_hours"],
                        ),
                        key_value(
                            "publishing_core_hours",
                            "Allocated core-hours (publishing tasks)",
                            &raw["publishing_core_hours"],
                        ),
                        key_value(
                            "evaluator_compute",
                            "Evaluator compute wall time (%)",
                            &totals["busy"][0],
                        ),
                        key_value(
                            "evaluator_io",
                            "Evaluator I/O wall time (%)",
                            &totals["busy"][1],
                        ),
                        key_value(
                            "sampler_compute",
                            "Sampler compute wall time (%)",
                            &totals["busy"][2],
                        ),
                        key_value(
                            "sampler_io",
                            "Sampler I/O wall time (%)",
                            &totals["busy"][3],
                        ),
                        key_value(
                            "reporting_seconds",
                            "Recorded reporting worker-time (s)",
                            &totals["worker_seconds"],
                        ),
                    ],
                ),
            ),
            (
                "Measurement window",
                key_value_panel(
                    "measurement_window",
                    vec![
                        key_value("children", "Child runs", ids.len()),
                        key_value(
                            "reporting_children",
                            "Children reporting in selected interval",
                            format!("{} / {}", m["reporting_children"], ids.len()),
                        ),
                        key_value(
                            "recorded_until",
                            "Window reference (UTC)",
                            end.and_then(chrono::DateTime::from_timestamp_millis)
                                .map(|t| t.to_rfc3339()),
                        ),
                        key_value(
                            "recorded_age",
                            "Latest campaign report age (s)",
                            end.map(|t| {
                                ((chrono::Utc::now().timestamp_millis() - t).max(0) as f64) / 1000.
                            }),
                        ),
                        key_value(
                            "scope",
                            "Scope",
                            "One common interval ending at the latest campaign report. The window freezes when reporting stops; current resources use wall-clock freshness.",
                        ),
                    ],
                ),
            ),
        ],
    );
    result["resource"] = super::super::resources::encode(&history.resource)?;
    Ok(result)
}
