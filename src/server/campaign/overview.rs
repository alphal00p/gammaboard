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
    let settings = crate::stores::campaign_resources::settings(store.pool(), run, task)
        .await
        .map_err(crate::core::StoreError::from)?
        .ok_or_else(|| ApiError::NotFound("campaign task not found".into()))?;
    let mirror =
        super::super::resources::performance::campaign_mirror(store, &settings, range).await?;
    let settings = &mirror.settings;
    let recorded = &mirror.totals;
    // Current fleet work is bounded by assigned workers, not inactive children.
    let mut raw:Value=sqlx::query_scalar(r#"
        WITH fleet AS (
            SELECT n.name,n.active_run_id,n.active_role,p.metrics,p.rss_bytes,p.created_at,
                p.metrics->>'node_uuid'=n.uuid AND p.metrics->>'task_id'=t.id::text AND p.metrics->>'epoch' IS NOT NULL AS matched
            FROM nodes n JOIN runs r ON r.id=n.active_run_id AND r.parent_task_id=$1 AND r.spawn_kind='integration_campaign'
            LEFT JOIN run_tasks t ON t.run_id=r.id AND t.state='active'
            LEFT JOIN LATERAL (
                SELECT metrics,rss_bytes,created_at FROM evaluator_performance_latest WHERE worker_id=n.name AND run_id=r.id AND n.active_role='evaluator'
                UNION ALL SELECT metrics,rss_bytes,created_at FROM sampler_aggregator_performance_latest WHERE worker_id=n.name AND run_id=r.id AND n.active_role='sampler_aggregator'
            ) p ON true WHERE n.lease_expires_at>now()
        ) SELECT jsonb_build_object(
            'children_active',(SELECT count(DISTINCT active_run_id) FROM fleet WHERE EXISTS(SELECT 1 FROM run_tasks WHERE run_id=active_run_id AND state='active') AND NOT EXISTS(SELECT 1 FROM run_tasks WHERE run_id=active_run_id AND state='failed')),
            'evaluators',count(*) FILTER(WHERE active_role='evaluator'),'samplers',count(*) FILTER(WHERE active_role='sampler_aggregator'),
            'fresh',count(*) FILTER(WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now()),
            'rss',sum(rss_bytes) FILTER(WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now() AND rss_bytes>=0),
            'memory_reports',count(*) FILTER(WHERE matched AND created_at BETWEEN now()-interval '10 seconds' AND now() AND rss_bytes>=0)) FROM fleet
    "#).bind(task).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    raw["children_total"] = json!(recorded.children);
    raw["children_defined"] = json!(settings.defined_children);
    raw["children_failed"] = json!(recorded.failed);
    raw["children_completed"] = json!(recorded.completed);
    raw["samples"] = json!(recorded.samples);
    raw["publishing_samples"] = json!(recorded.publishing_samples);
    raw["nonpublishing_samples"] = json!(recorded.nonpublishing_samples);
    raw["core_hours"] = json!(recorded.cpu_seconds / 3600.);
    raw["publishing_core_hours"] = json!(recorded.publishing_cpu_seconds / 3600.);
    let m = &mirror.selected;
    let live = raw["evaluators"].as_i64().unwrap_or(0) + raw["samplers"].as_i64().unwrap_or(0);
    let totals = recorded.measurement(
        recorded
            .first
            .zip(recorded.last)
            .map(|(a, b)| [a, b.max(a + 1)]),
    );
    let total = raw["children_total"]
        .as_i64()
        .unwrap_or(0)
        .max(raw["children_defined"].as_i64().unwrap_or(0));
    let active = raw["children_active"].as_i64().unwrap_or(0);
    let failed = raw["children_failed"].as_i64().unwrap_or(0);
    let completed = raw["children_completed"].as_i64().unwrap_or(0);
    let end = recorded.last;
    let resource = json!({"kind":"performance","version":super::super::resources::VERSION,
        "scope":{"kind":"task","run_id":run,"task_id":task.to_string()},
        "revision":super::super::resources::revision(&(&mirror.revision,range.window_seconds,range.start_ms,range.end_ms,&range.node_name,settings.defined_children,&settings.state,&raw)),
        "recorded_until_ms":end,"sources":recorded.children,"published_sources":recorded.reporting_children,
        "refreshed_children":mirror.refreshed,"resolution_ms":mirror.resolution,"selection":mirror.selection});
    let poll_after_ms = (["active", "pending"].contains(&settings.state.as_str()) || live > 0)
        .then_some(super::super::resources::polling::PERFORMANCE_MS);
    if range.if_revision.as_deref() == resource["revision"].as_str() {
        return Ok(json!({"not_modified":true,"resource":resource,"poll_after_ms":poll_after_ms}));
    }
    let mut result = response(
        format!("campaign:{run}:{task}:overview"),
        vec![
            (
                "Database payload traffic",
                performance_panels::database_traffic_panel(&m["database_traffic"]),
            ),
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
                        key_value("children", "Child runs", recorded.children),
                        key_value(
                            "reporting_children",
                            "Children reporting in selected interval",
                            m["reporting_children"]
                                .as_u64()
                                .map(|n| format!("{n} / {}", recorded.children)),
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
    result["resource"] = resource;
    result["poll_after_ms"] = json!(poll_after_ms);
    result["state"] = json!(settings.state);
    result["run_id"] = json!(run);
    result["task_id"] = json!(task.to_string());
    Ok(result)
}
