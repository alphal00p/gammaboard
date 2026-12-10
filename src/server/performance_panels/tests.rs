use super::history::WorkerRow;
use super::*;

fn fixture() -> PerformanceSnapshot {
    let now = DateTime::from_timestamp(100, 0).unwrap();
    let mut snapshot: PerformanceSnapshot = serde_json::from_value(json!({
        "schema_version":1,"observed_at":now,"run_id":1,"run_name":"test","task_id":"2",
        "completed_samples":480,"allocated_core_seconds":7200.0,"failed_tasks":0,
        "unfinished_tasks":1,"queue":{},"nodes":[],"evaluators":[],"samplers":[]
    }))
    .unwrap();
    for (name, role) in [("e", "evaluator"), ("s", "sampler_aggregator")] {
        snapshot.nodes.push(
            json!({"name":name,"uuid":name,"live":true,"active_run_id":1,"active_role":role}),
        );
        let row = json!({"worker_id":name,"created_at":DateTime::from_timestamp(98,0).unwrap(),"rss_bytes":1024,
            "metrics":{"epoch":"epoch","node_uuid":name,"task_id":"2"}});
        if role == "evaluator" {
            snapshot.evaluators.push(row);
        } else {
            snapshot.samplers.push(row);
        }
    }
    snapshot
}

/// A stored vector with the given slots set.
fn vector(slots: &[(usize, f64)]) -> Vec<f64> {
    let mut v = vec![0.; series::LEN];
    for &(i, x) in slots {
        v[i] = x;
    }
    v
}

/// 48 s of reports: evaluators 50% compute and 25% I/O; the sampler accepts
/// 480 samples with 50% compute and 75% I/O.
fn view() -> View {
    let evaluator = vector(&[
        (series::WORKER_MS, 48000.),
        (series::ELAPSED, 48.),
        (series::COMPUTE, 24.),
        (series::IO, 12.),
        (series::SAMPLES, 480.),
        (series::RATE_SECONDS, 48.),
        (series::COSTS, 24.),
    ]);
    let sampler = vector(&[
        (series::WORKER_MS, 48000.),
        (series::ELAPSED, 48.),
        (series::COMPUTE, 24.),
        (series::IO, 36.),
        (series::SAMPLES, 480.),
        (series::RATE_SECONDS, 48.),
    ]);
    let mut recent = evaluator.clone();
    recent[series::COMPUTE] = 48.;
    View {
        selected: [evaluator.clone(), sampler.clone()],
        lifetime: [evaluator.clone(), sampler],
        workers: vec![WorkerRow {
            evaluator: true,
            name: "e".into(),
            total: evaluator,
            recent,
        }],
        reporting: [1, 1],
        reporting_children: 0,
    }
}

fn response(snapshot: &PerformanceSnapshot, view: &View) -> PanelResponse {
    build_performance_response(snapshot, view, Some([50000, 98000]), None)
}

fn panel(response: &PanelResponse, id: &str) -> Value {
    let state = response
        .updates
        .iter()
        .find(|p| p.panel.panel_id() == id)
        .unwrap();
    serde_json::to_value(&state.panel).unwrap()
}

fn overview(snapshot: &PerformanceSnapshot, view: &View) -> Value {
    let response = response(snapshot, view);
    let order: Vec<_> = response
        .panels
        .iter()
        .map(|p| p.panel_id.as_str())
        .collect();
    assert_eq!(
        order[..6],
        [
            "activity",
            "busy_rates",
            "database_payload_traffic",
            "performance_overview",
            "task_totals",
            "measurement_window"
        ]
    );
    // Entry keys are unique across the overview's key-value panels.
    let mut result = serde_json::Map::new();
    for id in ["activity", "performance_overview", "task_totals"] {
        for v in panel(&response, id)["entries"].as_array().unwrap() {
            let key = v["key"].as_str().unwrap().to_owned();
            assert!(result.insert(key, v["value"].clone()).is_none());
        }
    }
    let busy = panel(&response, "busy_rates");
    result.insert("evaluator_busy".into(), busy["rows"][0][1].clone());
    result.insert("evaluator_io".into(), busy["rows"][0][2].clone());
    result.insert("sampler_busy".into(), busy["rows"][1][1].clone());
    result.insert("sampler_io".into(), busy["rows"][1][2].clone());
    result.into()
}

#[test]
fn overview_separates_current_resources_from_recorded_intervals() {
    let result = overview(&fixture(), &view());
    assert_eq!(result["accepted_rate"], 10.0);
    assert_eq!(result["measured_workers"], "1 / 1");
    assert_eq!(result["sampler_busy"], 50.0);
    assert_eq!(result["evaluator_busy"], 50.0);
    assert_eq!(result["evaluator_io"], 25.0);
    assert_eq!(result["sampler_io"], 75.0);
    assert_eq!(result["allocated_core_hours"], 2.0);
    assert_eq!(result["coverage"], "2 / 2");
}

#[test]
fn stale_replaced_and_stopped_workers_do_not_supply_current_usage() {
    let mut snapshot = fixture();
    let view = view();
    snapshot.nodes[0]["uuid"] = json!("replacement");
    let replaced = overview(&snapshot, &view);
    assert_eq!(replaced["evaluator_busy"], 50.0, "history is not current");
    assert_eq!(replaced["coverage"], "1 / 2");
    assert_eq!(replaced["memory_coverage"], "1 / 2");
    snapshot.observed_at += chrono::Duration::seconds(20);
    let stale = overview(&snapshot, &view);
    assert_eq!(stale["accepted_rate"], 10.0);
    assert!(stale["process_rss"].is_null());
    snapshot
        .nodes
        .iter_mut()
        .for_each(|n| n["live"] = json!(false));
    assert_eq!(overview(&snapshot, &view)["live_workers"], "0 / 0");
}

#[test]
fn unmeasured_activity_is_unknown_rather_than_zero() {
    let mut view = view();
    view.selected[1][series::ELAPSED] = 0.;
    view.selected[1][series::RATE_SECONDS] = 0.;
    view.selected[0] = Vec::new();
    let result = overview(&fixture(), &view);
    assert!(result["sampler_busy"].is_null());
    assert!(result["evaluator_io"].is_null());
    assert!(result["accepted_rate"].is_null());
}

#[test]
fn operation_means_use_totals_and_counts_instead_of_summing_conditional_means() {
    let mut panels = Vec::new();
    let mut states = Vec::new();
    let index = series::TIMING_KEYS
        .iter()
        .position(|k| k.ends_with("eval_ms_per_sample"))
        .unwrap();
    let sampler = vector(&[
        (series::TIMINGS + 2 * index, 1001.),
        (series::TIMINGS + 2 * index + 1, 110.),
    ]);
    add_sampler_timings(&mut panels, &mut states, &sampler);
    let value = serde_json::to_value(&states[0]).unwrap();
    assert_eq!(value["rows"].as_array().unwrap().len(), 1);
    let mean = value["rows"][0][4].as_f64().unwrap();
    assert!((mean - 110.0 / 1001.0).abs() < 1e-12);
    assert!(
        panels
            .iter()
            .all(|p| !matches!(p.kind, PanelKind::TickBreakdown))
    );
}

#[test]
fn evaluator_tables_explain_recent_weighting_and_lifetime_totals() {
    let response = response(&fixture(), &view());
    let recent = panel(&response, "evaluator_diagnostics");
    let lifetime = panel(&response, "evaluator_lifetime");
    assert_eq!(recent["payload"]["description"], RECENT_HELP);
    assert!(
        lifetime["payload"]["description"]
            .as_str()
            .unwrap()
            .starts_with("Lifetime totals")
    );
    // Recent: compute share, rate and evaluate cost from decayed sums.
    assert_eq!(recent["rows"][0][1], 100.0);
    assert_eq!(recent["rows"][0][3], 10.0);
    assert_eq!(recent["rows"][0][4], 50000.0);
    // Lifetime adds the evaluated-sample total before the costs.
    assert_eq!(lifetime["rows"][0][1], 50.0);
    assert_eq!(lifetime["rows"][0][4], 480.0);
    assert_eq!(lifetime["rows"][0][5], 50000.0);
    assert_eq!(
        lifetime["columns"].as_array().unwrap().len(),
        recent["columns"].as_array().unwrap().len() + 1
    );
    let other = build_performance_response(&fixture(), &view(), None, Some("s"));
    assert!(
        panel(&other, "evaluator_diagnostics")["rows"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn range_modes_reject_ambiguous_or_invalid_requests() {
    for query in [
        json!({"window_seconds":0}),
        json!({"window_seconds":-1}),
        json!({"start_ms":100}),
        json!({"start_ms":100,"end_ms":100}),
        json!({"window_seconds":30,"start_ms":100,"end_ms":200}),
    ] {
        assert!(
            serde_json::from_value::<history::RangeQuery>(query)
                .unwrap()
                .validate()
                .is_err()
        );
    }
    for query in [
        json!({}),
        json!({"window_seconds":0.04}),
        json!({"start_ms":100,"end_ms":200}),
    ] {
        assert!(
            serde_json::from_value::<history::RangeQuery>(query)
                .unwrap()
                .validate()
                .is_ok()
        );
    }
}

#[test]
fn selections_clamp_to_the_stored_bounds() {
    let bounds = [10_000, 100_000];
    let window = history::RangeQuery {
        window_seconds: Some(30.),
        ..Default::default()
    };
    assert_eq!(window.selection(bounds).unwrap(), [70_000, 100_000]);
    let all = history::RangeQuery::default();
    assert_eq!(all.selection(bounds).unwrap(), bounds);
}
