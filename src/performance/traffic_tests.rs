use super::{Combine, traffic::*};
use crate::database_traffic::{Counts, Report};
use chrono::DateTime;
use serde_json::{Value, json};
fn report(epoch: &str, start: i64, n: u64, samples: i64) -> Value {
    json!({"epoch":epoch,"samples_evaluated":samples,"completed_samples_total":samples,"progress_baseline":0,
        "database_traffic":Report {epoch:epoch.into(),started_at:DateTime::from_timestamp_millis(start).unwrap(),categories:[Counts{sent:n,received:n*2,reads:n/10,writes:n/20},Counts::default(),Counts::default(),Counts::default()]}})
}
#[test]
fn traffic_epochs_duplicates_windows_and_compaction() {
    let mut ledger = Ledger::default();
    ledger.observe(&report("a", 0, 100, 10), true, 1000);
    ledger.observe(&report("a", 0, 100, 10), true, 1000);
    ledger.observe(&report("a", 0, 100, 10), true, 1100);
    ledger.observe(&report("a", 0, 200, 20), true, 2000);
    assert_eq!(ledger.all.totals(), [200., 400., 20., 10.]);
    assert_eq!(ledger.all.samples, 20.);
    ledger.observe(&report("b", 2000, 50, 5), true, 3000);
    ledger.observe(&report("a", 0, 900, 90), true, 4000); // retired epoch
    assert_eq!(ledger.all.totals(), [250., 500., 25., 12.]);
    assert_eq!(ledger.view([2500, 3000]).selected.totals()[0], 25.);
    for i in 4..=4000 {
        ledger.observe(
            &report("b", 2000, 50 + (i - 3) * 20, (i - 3) as i64 * 2 + 5),
            true,
            i as i64 * 2000,
        );
    }
    assert!(ledger.bins.len() <= super::GRAPH_BINS + 1);
    assert!(ledger.recent.len() <= super::GRAPH_BINS);
    let full = ledger.view([i64::MIN, i64::MAX]);
    assert_eq!(full.total.totals(), full.selected.totals());
    let saved = serde_json::to_value(&ledger).unwrap();
    let restored: Ledger = serde_json::from_value(saved).unwrap();
    assert_eq!(restored.all.totals(), ledger.all.totals());
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Stored {
        #[serde(with = "super::traffic::storage")]
        ledger: Ledger,
    }
    let raw = serde_json::to_vec(&ledger).unwrap();
    let compact = serde_json::to_vec(&Stored {
        ledger: ledger.clone(),
    })
    .unwrap();
    assert!(
        compact.len() < raw.len() / 2,
        "bounded ledger should not inflate performance SQL payloads"
    );
    let decoded: Stored = serde_json::from_slice(&compact).unwrap();
    assert_eq!(decoded.ledger.all.totals(), ledger.all.totals());
}
#[test]
fn campaign_recent_traffic_matches_child_integrals() {
    let mut left = Ledger::default();
    let mut right = Ledger::default();
    left.observe(&report("a", 0, 300, 30), true, 30_000);
    right.observe(&report("b", 10_000, 200, 20), false, 30_000);
    let mut merged = crate::stores::campaign_resources::recent::Recent::default();
    merged.add_traffic(&left, true);
    merged.add_traffic(&right, false);
    let selected = merged.summary(20_000, 30_000);
    let values: &Value = &selected["database_traffic_selected"];
    assert_eq!(values[0]["categories"][0][0], 100.);
    assert_eq!(values[1]["categories"][0][0], 100.);
    let mut total = left.view([20_000, 30_000]);
    total.combine(&right.view([20_000, 30_000]));
    assert_eq!(total.total.totals()[0], 500.);
    assert_eq!(total.selected.totals()[0], 200.);
}
