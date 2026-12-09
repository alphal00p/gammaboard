use super::*;
fn row(i: i64, epoch: &str, baseline_count: i64) -> Value {
    json!({"worker_id":"sampler","created_at":DateTime::from_timestamp(1000+i,0),"metrics":{
        "epoch":epoch,"node_uuid":"node","task_id":"1","task_generation":0,"report_sequence":i,
        "epoch_started_at":DateTime::from_timestamp(1000,0),"progress_baseline":baseline_count,
        "completed_samples_total":baseline_count+i*10,"busy":{"elapsed_seconds":i,"compute_seconds":i as f64*0.4,"io_seconds":i as f64*0.1},
        "sampler":{"generate":{"count":1,"total":5.}},"queue":{"rolling":{}}}})
}
#[test]
fn lifetime_statistics_do_not_change_when_graphs_are_coarsened() {
    let mut state = WorkerState::new(&row(1, "a", 0));
    let mut bins = BTreeMap::new();
    for i in 1..=20_000 {
        state.observe(row(i, "a", 0), false, &mut bins);
        assert!(bins.len() <= GRAPH_BINS);
    }
    let data = serde_json::to_value(&state.all).unwrap();
    assert_eq!(data["accepted_samples"], 200_000.);
    assert_eq!(state.all.rate.value(), Some(10.));
    assert!((state.all.busy[2].value().unwrap() - 40.).abs() < 1e-9);
    assert!(state.level > 0);
    assert_eq!(state.all.timings["/sampler/generate"], (20_000, 100_000.));
    let sum: f64 = bins.values().map(|b| b.lanes[4].sum).sum();
    assert!((sum - 200_000.).abs() < 1e-6);
}
#[test]
fn sequences_epochs_and_recovery_baselines_do_not_double_count() {
    let report = row(10, "a", 500);
    let mut state = WorkerState::new(&report);
    let mut bins = BTreeMap::new();
    state.observe(report.clone(), false, &mut bins);
    assert!(!state.accepts(&report));
    assert!(!state.accepts(&row(9, "a", 500)));
    let mut next = row(20, "b", 600);
    next["metrics"]["epoch_started_at"] = json!(DateTime::from_timestamp(1010, 0));
    next["metrics"]["completed_samples_total"] = json!(650);
    next["metrics"]["busy"] = json!({"elapsed_seconds":10.,"compute_seconds":2.,"io_seconds":1.});
    assert!(state.accepts(&next));
    state.observe(next, false, &mut bins);
    assert_eq!(
        serde_json::to_value(&state.all).unwrap()["accepted_samples"],
        150.
    );
    let mut stale = row(30, "a", 500);
    stale["metrics"]["report_sequence"] = json!(100);
    assert!(
        !state.accepts(&stale),
        "a delayed old epoch must not reopen after its successor"
    );
}
#[test]
fn unequal_worker_durations_use_weights_not_percent_average() {
    let mut totals = Measurements::default();
    for (n, compute) in [(10, 1.), (90, 81.)] {
        let mut last = row(n, "a", 0);
        last["metrics"]["busy"]["compute_seconds"] = json!(compute);
        let mut state = WorkerState::new(&last);
        state.observe(last, false, &mut BTreeMap::new());
        totals.combine(&state.all);
    }
    assert!((totals.busy[2].value().unwrap() - 82.).abs() < 1e-9);
}

#[test]
fn reports_require_identity_baselines_and_positive_sequences() {
    let valid = row(1, "epoch", 0);
    let state = WorkerState::new(&valid);
    assert!(state.accepts(&valid));
    for field in [
        "epoch",
        "node_uuid",
        "task_id",
        "task_generation",
        "report_sequence",
        "epoch_started_at",
        "progress_baseline",
    ] {
        let mut missing = valid.clone();
        missing["metrics"].as_object_mut().unwrap().remove(field);
        assert!(!state.accepts(&missing), "accepted absent {field}");
    }
    let mut invalid = valid;
    invalid["metrics"]["report_sequence"] = json!(0);
    assert!(!state.accepts(&invalid));
}
