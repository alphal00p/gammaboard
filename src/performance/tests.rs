use super::series::*;
use super::*;
use crate::database_traffic::{Counts, Report};
use chrono::DateTime;
use serde_json::{Value, json};

fn metrics(i: i64, epoch: &str, baseline_count: i64) -> Value {
    json!({"epoch":epoch,"node_uuid":"node","task_id":"1","task_generation":0,"report_sequence":i,
        "epoch_started_at":DateTime::from_timestamp(1000,0),"progress_baseline":baseline_count,
        "completed_samples_total":baseline_count+i*10,"samples_evaluated":i*20,
        "busy":{"elapsed_seconds":i,"compute_seconds":i as f64*0.4,"io_seconds":i as f64*0.1},
        "cumulative":{"evaluate_seconds":i as f64*0.5},
        "sampler":{"eval_ms_per_batch":{"count":2,"total":5.}},"queue":{"rolling":{}}})
}
fn stored(i: i64, epoch: &str, baseline_count: i64) -> Value {
    json!({"created_at":DateTime::from_timestamp(1000+i,0),"metrics":metrics(i,epoch,baseline_count)})
}

#[test]
fn intervals_follow_the_stored_report_or_the_epoch_baseline() {
    let first = contribution(None, &metrics(4, "a", 100), false);
    let interval = first.interval.unwrap();
    assert_eq!(interval.from, Some(1_000_000), "epoch start");
    assert_eq!(get(&interval.v, SAMPLES), 40.);
    assert!((get(&interval.v, COMPUTE) - 1.6).abs() < 1e-12);
    assert_eq!(get(&interval.v, ELAPSED), 4.);
    assert!(first.count && first.busy);
    assert_eq!(
        timing(&first.point.unwrap(), 0),
        (2., 5.),
        "complete reports carry their observations"
    );

    let next = contribution(Some(&stored(4, "a", 100)), &metrics(6, "a", 100), true);
    let interval = next.interval.unwrap();
    assert_eq!(
        interval.from, None,
        "previous report time, known to the server"
    );
    assert_eq!(get(&interval.v, SAMPLES), 40.);
    assert_eq!(get(&interval.v, COSTS), 1.);
    assert!(
        next.point.is_none(),
        "evaluators have no sampler observations"
    );

    let mut regressed = metrics(6, "a", 100);
    regressed["completed_samples_total"] = json!(0);
    let broken = contribution(Some(&stored(4, "a", 100)), &regressed, false);
    assert!(!broken.count && !broken.busy);
    assert_eq!(get(&broken.interval.unwrap().v, SAMPLES), 0.);
}

#[test]
fn sequences_epochs_and_identities_never_double_count() {
    let previous = stored(10, "a", 500);
    assert!(!accepts(Some(&previous), &metrics(10, "a", 500)));
    assert!(!accepts(Some(&previous), &metrics(9, "a", 500)));
    let mut next = metrics(20, "b", 600);
    next["epoch_started_at"] = json!(DateTime::from_timestamp(1010, 0));
    assert!(accepts(Some(&previous), &next));
    let resumed = contribution(Some(&previous), &next, false)
        .interval
        .unwrap();
    assert_eq!(resumed.from, Some(1_010_000));
    assert_eq!(
        get(&resumed.v, SAMPLES),
        200.,
        "counted from the new baseline"
    );
    let mut stale = metrics(30, "a", 500);
    stale["epoch_started_at"] = json!(DateTime::from_timestamp(1000, 0));
    let newer = json!({"created_at":DateTime::from_timestamp(1020,0),"metrics":next});
    assert!(
        !accepts(Some(&newer), &stale),
        "a delayed old epoch must not reopen after its successor"
    );
    assert_eq!(
        identity(Some(&previous)),
        json!({"epoch":"a","generation":0,"sequence":10})
    );
    assert_eq!(identity(None), Value::Null);
}

#[test]
fn reports_require_identity_baselines_and_positive_sequences() {
    let valid = metrics(1, "epoch", 0);
    assert!(accepts(None, &valid));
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
        missing.as_object_mut().unwrap().remove(field);
        assert!(!accepts(None, &missing), "accepted absent {field}");
    }
    let mut invalid = valid;
    invalid["report_sequence"] = json!(0);
    assert!(!accepts(None, &invalid));
}

#[test]
fn ratios_weight_by_their_own_denominators() {
    // 10 s at 10% and 90 s at 90% compute: 82%, not the 50% mean of percentages.
    let mut v = vec![0.; LEN];
    for (seconds, share) in [(10., 0.1), (90., 0.9)] {
        v[ELAPSED] += seconds;
        v[COMPUTE] += seconds * share;
    }
    assert!((busy(&v)[0].unwrap() - 82.).abs() < 1e-9);
    assert_eq!(busy(&[])[0], None, "no busy time is unavailable, not zero");
    assert_eq!(rate(&v), None);
    let bin = Bin {
        evaluator: true,
        from: 0,
        to: 2000,
        v: v.clone(),
    };
    let half = bin.clipped([1000, 5000]).unwrap();
    assert_eq!((half.from, half.to), (1000, 2000));
    assert_eq!(get(&half.v, ELAPSED), 50.);
    assert_eq!(busy(&half.v), busy(&v));
    assert!(bin.clipped([2000, 3000]).is_none());
}

fn usage_metrics(epoch: &str, start: i64, n: u64, samples: i64) -> Value {
    let mut m = metrics(1, "task", 0);
    m["samples_evaluated"] = json!(samples);
    m["database_traffic"] = json!(Report {
        epoch: epoch.into(),
        started_at: DateTime::from_timestamp_millis(start).unwrap(),
        categories: [
            Counts {
                sent: n,
                received: n * 2,
                reads: n / 10,
                writes: n / 20
            },
            Counts::default(),
            Counts::default(),
            Counts::default(),
            Counts::default()
        ]
    });
    m
}

#[test]
fn database_usage_follows_meter_epochs() {
    let first = usage(None, &usage_metrics("a", 500, 100, 10), true).unwrap();
    assert_eq!(first.from, Some(500), "a new meter counts from its start");
    assert_eq!(traffic(&first.v).totals(), [100., 200., 10., 5.]);
    assert_eq!(get(&first.v, TRAFFIC_SAMPLES), 10.);
    let previous = json!({"metrics":usage_metrics("a",500,100,10)});
    let next = usage(Some(&previous), &usage_metrics("a", 500, 300, 30), true).unwrap();
    assert_eq!(next.from, None);
    assert_eq!(traffic(&next.v).totals()[0], 200.);
    assert_eq!(get(&next.v, TRAFFIC_SAMPLES), 20.);
    assert!(
        usage(Some(&previous), &usage_metrics("a", 500, 50, 40), true).is_none(),
        "regressed counters"
    );
    assert!(
        usage(Some(&previous), &usage_metrics("old", 400, 900, 40), true).is_none(),
        "a retired meter epoch"
    );
    let restarted = usage(Some(&previous), &usage_metrics("b", 900, 50, 5), true).unwrap();
    assert_eq!(restarted.from, Some(900));
    assert_eq!(traffic(&restarted.v).totals()[0], 50.);
    let named = named(&restarted.v);
    assert_eq!(
        named["database_traffic"]["categories"]["Inputs"]["sent"],
        50.
    );
}
