//! Counter differences in one requested wall-time window. Worker publications
//! are asynchronous; observed spans and coverage are explicit.
use crate::api::performance::PerformanceSnapshot;
use crate::server::panels::{
    PanelHistoryMode, PanelKind, PanelResponse, PanelSpec, PanelState, PanelWidth,
    format_bytes_human, key_value, key_value_panel, replace_panel, sized_panel_spec,
    table_panel_with_payload,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub(super) mod graphs;
pub(super) mod history;
use crate::performance::series;
use history::View;

const MAX_AGE_SECONDS: f64 = 10.0;

pub(crate) use crate::performance::{age, data, epoch};

fn matches_worker(row: &Value, node: &Value, snapshot: &PerformanceSnapshot) -> bool {
    let metrics = data(row);
    row["worker_id"] == node["name"]
        && epoch(row).is_some()
        && metrics["node_uuid"].is_string()
        && metrics["node_uuid"] == node["uuid"]
        && snapshot.task_id.is_some()
        && metrics["task_id"].as_str() == snapshot.task_id.as_deref()
}

fn add_panel(
    panels: &mut Vec<PanelSpec>,
    states: &mut Vec<PanelState>,
    id: &str,
    label: &str,
    kind: PanelKind,
    state: PanelState,
) {
    panels.push(sized_panel_spec(
        id,
        label,
        kind,
        PanelHistoryMode::Replace,
        PanelWidth::Full,
    ));
    states.push(state);
}

fn build_performance_response(
    snapshot: &PerformanceSnapshot,
    view: &View,
    range: Option<[i64; 2]>,
    selected_node: Option<&str>,
) -> PanelResponse {
    let nodes = snapshot
        .nodes
        .iter()
        .filter(|n| {
            n["live"] == true
                && n["active_run_id"] == snapshot.run_id
                && matches!(
                    n["active_role"].as_str(),
                    Some("evaluator" | "sampler_aggregator")
                )
        })
        .collect::<Vec<_>>();
    let mut fresh_count = 0;
    let mut memory_count = 0;
    let mut rss = 0i64;
    let mut ages = Vec::new();
    let mut sampler_latest = None;
    let mut worker_rows = Vec::new();
    for node in &nodes {
        let evaluator = node["active_role"] == "evaluator";
        let latest = if evaluator {
            &snapshot.evaluators
        } else {
            &snapshot.samplers
        }
        .iter()
        .find(|r| r["worker_id"] == node["name"]);
        let matched = latest.filter(|r| matches_worker(r, node, snapshot));
        let age_seconds = matched.and_then(|r| age(r, snapshot.observed_at));
        ages.extend(age_seconds);
        let fresh = matched.filter(|_| age_seconds.is_some_and(|v| v <= MAX_AGE_SECONDS));
        fresh_count += usize::from(fresh.is_some());
        let memory = fresh
            .and_then(|r| r["rss_bytes"].as_i64())
            .filter(|v| *v >= 0);
        if let Some(bytes) = memory {
            rss = rss.saturating_add(bytes);
            memory_count += 1;
        }
        let status = if matched.is_none() {
            "Missing/current identity not reported"
        } else if fresh.is_none() {
            "Stale"
        } else {
            "Current"
        };
        worker_rows.push(vec![
            node["name"].clone(),
            node["active_role"].clone(),
            json!(status),
            json!(age_seconds),
            json!(memory.map(format_bytes_human)),
        ]);
        if !evaluator {
            sampler_latest = fresh;
        }
    }
    let evaluator_count = nodes
        .iter()
        .filter(|n| n["active_role"] == "evaluator")
        .count();
    let sampler_count = nodes.len() - evaluator_count;
    if sampler_count != 1 {
        sampler_latest = None;
    }
    let mut panels = Vec::new();
    let mut states = Vec::new();

    add_panel(
        &mut panels,
        &mut states,
        "activity",
        "Activity — selected interval",
        PanelKind::KeyValue,
        key_value_panel(
            "activity",
            vec![
                key_value(
                    "accepted_rate",
                    "Accepted samples / s",
                    series::rate(&view.selected[1]),
                ),
                key_value(
                    "measured_workers",
                    "Reporting workers (evaluators / samplers)",
                    format!("{} / {}", view.reporting[0], view.reporting[1]),
                ),
            ],
        ),
    );
    add_panel(
        &mut panels,
        &mut states,
        "busy_rates",
        "Activity breakdown — selected interval",
        PanelKind::Table,
        table_panel_with_payload(
            "busy_rates",
            ["Role", "Compute wall time (%)", "I/O wall time (%)"]
                .map(String::from)
                .to_vec(),
            vec![
                vec![
                    json!("Evaluators"),
                    json!(series::busy(&view.selected[0])[0]),
                    json!(series::busy(&view.selected[0])[1]),
                ],
                vec![
                    json!("Sampler"),
                    json!(series::busy(&view.selected[1])[0]),
                    json!(series::busy(&view.selected[1])[1]),
                ],
            ],
            None,
        ),
    );
    let traffic = view.traffic(range.map_or(0., |[a, b]| (b - a) as f64 / 1000.), true);
    add_panel(
        &mut panels,
        &mut states,
        "database_payload_traffic",
        "Database payload traffic",
        PanelKind::Table,
        database_traffic_panel(&traffic),
    );
    add_panel(
        &mut panels,
        &mut states,
        "performance_overview",
        "Current resources",
        PanelKind::KeyValue,
        key_value_panel(
            "performance_overview",
            vec![
                key_value(
                    "live_workers",
                    "Reporting workers at last update (evaluators / samplers)",
                    format!("{evaluator_count} / {sampler_count}"),
                ),
                key_value(
                    "coverage",
                    "Recent reports / recorded workers",
                    format!("{fresh_count} / {}", nodes.len()),
                ),
                key_value(
                    "process_rss",
                    "Last recorded GammaBoard RSS (excludes Python/GPU)",
                    (memory_count > 0).then(|| format_bytes_human(rss)),
                ),
                key_value(
                    "memory_coverage",
                    "Memory reports / recorded workers",
                    format!("{memory_count} / {}", nodes.len()),
                ),
                key_value(
                    "age",
                    "Report age at last task update (s)",
                    ages.into_iter().reduce(f64::max),
                ),
            ],
        ),
    );
    add_panel(
        &mut panels,
        &mut states,
        "task_totals",
        "Task totals",
        PanelKind::KeyValue,
        key_value_panel(
            "task_totals",
            vec![
                key_value(
                    "accepted_samples",
                    "Accepted samples",
                    snapshot.completed_samples,
                ),
                key_value(
                    "allocated_core_hours",
                    "Allocated core-hours",
                    snapshot.allocated_core_seconds / 3600.0,
                ),
            ],
        ),
    );
    add_panel(
        &mut panels,
        &mut states,
        "measurement_window",
        "Measurement window",
        PanelKind::KeyValue,
        key_value_panel(
            "measurement_window",
            vec![
                key_value(
                    "since",
                    "From",
                    range.and_then(|r| DateTime::from_timestamp_millis(r[0])),
                ),
                key_value(
                    "until",
                    "To",
                    range.and_then(|r| DateTime::from_timestamp_millis(r[1])),
                ),
                key_value(
                    "window_seconds",
                    "Recorded Window (s)",
                    range.map(|r| (r[1] - r[0]) as f64 / 1000.0),
                ),
                key_value(
                    "observed_seconds",
                    "Observed Reporting Worker-time (s)",
                    view.selected
                        .iter()
                        .map(|v| series::worker_seconds(v))
                        .sum::<f64>(),
                ),
                key_value(
                    "scope",
                    "Scope",
                    "Activity and rates cover recorded reporting intervals; missing time is not zero. Stored bins are 2 s for the last five minutes and coarser (at most 600 per role) for older history; a selection edge inside a bin takes a uniform share of it. Compute and I/O can overlap; I/O stops at completion. These are operation wall times. Per-worker tables show lifetime totals and recent-weighted averages, not the selected interval. Worker resources and queue state are recorded at the latest task report; accepted progress and allocated core-hours are task totals. RSS excludes subprocesses, GPUs and services.",
                ),
            ],
        ),
    );
    add_panel(
        &mut panels,
        &mut states,
        "worker_coverage",
        "Task worker reporting coverage",
        PanelKind::Table,
        table_panel_with_payload(
            "worker_coverage",
            ["Worker", "Role", "Telemetry", "Age (s)", "Process RSS"]
                .map(String::from)
                .to_vec(),
            worker_rows,
            None,
        ),
    );
    for (id, label, recent) in [
        (
            "evaluator_diagnostics",
            "Evaluator operations — recent (τ = 60 s)",
            true,
        ),
        (
            "evaluator_lifetime",
            "Evaluator operations — lifetime",
            false,
        ),
    ] {
        add_panel(
            &mut panels,
            &mut states,
            id,
            label,
            PanelKind::Table,
            evaluator_table(id, view, recent, selected_node),
        );
    }

    if let Some(latest) = sampler_latest {
        sampler_queue_panels(&mut panels, &mut states, latest, snapshot.observed_at);
    }
    add_sampler_timings(&mut panels, &mut states, &view.selected[1]);
    PanelResponse::new(
        format!(
            "task:{}:performance",
            snapshot.task_id.as_deref().unwrap_or("none")
        ),
        None,
        panels,
        states.into_iter().map(replace_panel).collect(),
        Some(super::resources::polling::PERFORMANCE_MS),
    )
}

fn sampler_queue_panels(
    panels: &mut Vec<PanelSpec>,
    states: &mut Vec<PanelState>,
    latest: &Value,
    now: DateTime<Utc>,
) {
    let runtime = data(latest);
    let q = &runtime["queue"];
    let claim_age = q["blocker"]["claimed_at"]
        .as_str()
        .and_then(|v| v.parse::<DateTime<Utc>>().ok())
        .map(|v| (now - v).num_milliseconds().max(0) as f64 / 1000.0);
    add_panel(
        panels,
        states,
        "queue_diagnostics",
        "Last recorded queue and batch state",
        PanelKind::KeyValue,
        key_value_panel(
            "queue_diagnostics",
            vec![
                key_value(
                    "batch_size",
                    "Current Batch Size",
                    &runtime["batch_size_current"],
                ),
                key_value("pending", "Pending Batches", &q["db_pending_batches"]),
                key_value("claimed", "Claimed Batches", &q["db_claimed_batches"]),
                key_value(
                    "completed",
                    "Completed Batches Awaiting Ingestion",
                    &q["db_completed_batches"],
                ),
                key_value(
                    "local_pending",
                    "Local Pending Batches",
                    &q["local_pending_batches"],
                ),
                key_value(
                    "insert_tasks",
                    "Occupied Insert Slots",
                    &q["local_inflight_insert_tasks"],
                ),
                key_value(
                    "insert_batches",
                    "Batches in Insert Slots",
                    &q["local_inflight_insert_batches"],
                ),
                key_value(
                    "ready",
                    "Buffered Completed Batches",
                    &q["local_ready_processed_batches"],
                ),
                key_value(
                    "blocker",
                    "First Unfinished Batch",
                    &q["blocker"]["batch_id"],
                ),
                key_value("worker", "Claimed By", &q["blocker"]["node_name"]),
                key_value("claim_age", "Claim Age (s)", claim_age),
            ],
        ),
    );
}

/// How per-worker recent values are formed. Shown wherever they appear.
pub(in crate::server) const RECENT_HELP: &str = "Recent-weighted averages: every reporting interval adds its counters to running sums that decay by e^(−Δt / 60 s). The last minute carries about 63% of the weight and the last three minutes about 95%. Each value is a ratio of two decayed sums (for example compute seconds / busy-meter seconds, or bytes / reporting seconds), so it is an average over recent reporting time without a hard window edge, and it does not depend on the selected interval. Values change only when the worker reports: a stopped worker keeps its last values, so check its report age.";

fn evaluator_table(id: &str, view: &View, recent: bool, selected_node: Option<&str>) -> PanelState {
    let mut columns = vec![
        "Worker",
        "Compute wall time (%)",
        "I/O wall time (%)",
        "Evaluated samples / s",
    ];
    if !recent {
        columns.push("Evaluated samples");
    }
    columns.extend([
        "Evaluate (µs/sample)",
        "Materialize (µs/sample)",
        "Exposed fetch wait (µs/sample)",
        "Async submit latency (µs/sample)",
        "Exposed submit wait (µs/sample)",
    ]);
    let rows = view
        .workers
        .iter()
        .filter(|w| w.evaluator && selected_node.is_none_or(|name| name == w.name))
        .map(|w| {
            let v = if recent { &w.recent } else { &w.total };
            let busy = series::busy(v);
            let mut row = vec![
                json!(w.name),
                json!(busy[0]),
                json!(busy[1]),
                json!(series::rate(v)),
            ];
            if !recent {
                row.push(json!(series::get(v, series::SAMPLES)));
            }
            row.extend((0..series::COST_KEYS.len()).map(|i| json!(series::cost_per_sample(v, i))));
            row
        })
        .collect();
    let description = if recent {
        RECENT_HELP
    } else {
        "Lifetime totals of each worker's reports for this task: activity is weighted by busy-meter time, rates by reporting time, and per-sample costs divide operation time by evaluated samples. Independent of the selected interval."
    };
    table_panel_with_payload(
        id,
        columns.into_iter().map(String::from).collect(),
        rows,
        Some(json!({"description":description})),
    )
}

/// Labels and units of [`series::TIMING_KEYS`], in order.
const SAMPLER_TIMINGS: [(&str, &str); 16] = [
    ("Evaluate + materialize", "batch"),
    ("Evaluate + materialize", "sample"),
    ("Sample generation", "sample"),
    ("Training ingestion", "sample"),
    ("Training ingestion", "pass"),
    ("Accumulator merge", "pass"),
    ("Accumulator persistence", "operation"),
    ("Completed batch cleanup", "operation"),
    ("Abandoned batch reclaim", "operation"),
    ("Result fetch", "operation"),
    ("Insert bundle", "operation"),
    ("Insert bundle", "batch"),
    ("Insert serialization", "operation"),
    ("Batch SQL", "operation"),
    ("Input SQL", "operation"),
    ("Insert commit", "operation"),
];

fn add_sampler_timings(panels: &mut Vec<PanelSpec>, states: &mut Vec<PanelState>, sampler: &[f64]) {
    let mut timing_rows = Vec::new();
    for (index, &(label, unit)) in SAMPLER_TIMINGS.iter().enumerate() {
        let (count, total) = series::timing(sampler, index);
        if count > 0. {
            timing_rows.push(vec![
                json!(label),
                json!(unit),
                json!(count),
                json!(total),
                json!(total / count),
            ]);
        }
    }
    add_panel(
        panels,
        states,
        "sampler_operation_timings",
        "Sampler observations — complete reporting intervals only",
        PanelKind::Table,
        table_panel_with_payload(
            "sampler_operation_timings",
            [
                "Operation",
                "Unit",
                "Count",
                "Total duration (ms)",
                "Mean (ms/unit)",
            ]
            .map(String::from)
            .to_vec(),
            timing_rows,
            None,
        ),
    );
}

#[cfg(test)]
mod tests;

pub(in crate::server) fn database_traffic_panel(data: &Value) -> PanelState {
    let mut rows = Vec::new();
    for item in data["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(data["workers"].as_array().into_iter().flatten())
    {
        let total: crate::performance::traffic::Stats =
            serde_json::from_value(item["total"].clone()).unwrap_or_default();
        let selected: crate::performance::traffic::Stats =
            serde_json::from_value(item["selected"].clone()).unwrap_or_default();
        let seconds = item["seconds"].as_f64().unwrap_or(0.);
        let a = total.totals();
        let b = selected.totals();
        let role = if item["role"] == "evaluator" {
            "Evaluators"
        } else {
            "Sampler / aggregator"
        };
        rows.push(vec![
            json!(role),
            item["worker"].as_str().map_or(json!("All"), |s| json!(s)),
            json!(format_bytes_human(a[0] as i64)),
            json!(format_bytes_human(a[1] as i64)),
            json!(
                (seconds > 0.)
                    .then(|| format!("{}/s", format_bytes_human((b[0] / seconds) as i64)))
            ),
            json!(
                (seconds > 0.)
                    .then(|| format!("{}/s", format_bytes_human((b[1] / seconds) as i64)))
            ),
            json!((selected.samples > 0.).then(|| b[0] / selected.samples)),
            json!((selected.samples > 0.).then(|| b[1] / selected.samples)),
            json!(a[2] + a[3]),
            json!((seconds > 0.).then(|| (b[2] + b[3]) / seconds)),
        ]);
    }
    table_panel_with_payload(
        "database_payload_traffic",
        [
            "Role",
            "Worker",
            "Sent total",
            "Received total",
            "Sent rate",
            "Received rate",
            "Sent B/sample",
            "Received B/sample",
            "DB operations total",
            "DB operations/s",
        ]
        .map(String::from)
        .to_vec(),
        rows,
        Some(
            json!({"description":"Encoded database payload estimates, not SSH/TCP byte counts. Role totals cover the task's whole history, including usage before a recovery; role rates and bytes/sample use the selected interval and that role's processed samples. Worker rows show lifetime totals and recent-weighted rates (τ = 60 s), independent of the selected interval. For hybrid traffic select the remote workers' counters. Roles stay separate: include only database legs crossing the network boundary of interest; if both roles are remote, both legs count. Names do not determine placement. Telemetry counts the worker's own performance reports, their additive contributions and the server's reply. Excludes SQL/protocol framing, transaction-control statements, leases and other control polling, SSH/TLS overhead, TCP retransmissions, local subprocess pipes, dashboard HTTP and artifact/state-file transfers. Failed outgoing operations may overestimate delivered bytes. Small batches can have substantial additional overhead.","traffic":data,"categories":crate::database_traffic::CATEGORIES}),
        ),
    )
}
