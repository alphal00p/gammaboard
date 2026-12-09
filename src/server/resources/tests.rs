use super::*;
use crate::{
    PgStore,
    core::{
        AggregationStore, RunTaskInput, RunTaskSpec, RunTaskStore, SamplerAggregatorCheckpoint,
    },
    server::performance_panels::history::RangeQuery,
};
use serde_json::{Value, json};

#[test]
fn resource_capabilities_reject_meaningless_campaign_merges() {
    for kind in [
        Kind::Performance,
        Kind::Observables,
        Kind::Estimates,
        Kind::Diagnostics,
    ] {
        kind.require_merge().unwrap();
    }
    for kind in [Kind::Configuration, Kind::Scheduling] {
        assert!(kind.require_merge().is_err());
    }
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL database"]
async fn bounded_task_history_preserves_totals_windows_and_checkpoint_recovery() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let store = PgStore::new(pool);
    let name = format!("perf-{}", uuid::Uuid::new_v4());
    let run: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,point_spec,integration_params) VALUES($1,'{}','{}') RETURNING id",
    )
    .bind(&name)
    .fetch_one(store.pool())
    .await
    .unwrap();
    let spec:RunTaskSpec=serde_json::from_value(json!({"kind":"sample","stop_condition":{"max_samples":100},"evaluator":{"config":{"kind":"unit"}},"sampler":{"config":{"kind":"naive_monte_carlo"}}})).unwrap();
    let tasks = store
        .append_run_tasks(
            run,
            &[
                RunTaskInput {
                    name: Some("train".into()),
                    task: spec.clone(),
                },
                RunTaskInput {
                    name: Some("infer".into()),
                    task: spec,
                },
            ],
        )
        .await
        .unwrap();
    let (a, b) = (tasks[0].id, tasks[1].id);
    sqlx::query("UPDATE run_tasks SET state=CASE WHEN id=$1 THEN 'active' ELSE 'completed' END WHERE run_id=$2").bind(b).bind(run).execute(store.pool()).await.unwrap();
    for role in ["evaluator", "sampler_aggregator"] {
        let worker = format!("{name}-{role}");
        sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 day',$2,$3)").bind(&worker).bind(run).bind(role).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO run_telemetry_workers VALUES($1,$2)")
            .bind(run)
            .bind(&worker)
            .execute(store.pool())
            .await
            .unwrap();
        // Publish through the same bounded storage path as live workers.
        for (task, start, n) in [(a, 1000, 5), (b, 5000, 7)] {
            for i in 0..=1500 {
                let metrics = json!({"epoch":task.to_string(),"node_uuid":worker,
                    "task_id":task.to_string(),"report_sequence":i+1,"task_generation":0,
                    "epoch_started_at":chrono::DateTime::from_timestamp(start,0),"progress_baseline":0,
                    "samples_evaluated":i*4*n,"completed_samples_total":i*4*n,
                    "sampler_uptime_ms":i*2000,
                    "busy":{"elapsed_seconds":i*2,"compute_seconds":i,"io_seconds":i as f64*0.4},
                    "cumulative":{"evaluate_seconds":i as f64*0.8,"materialize_seconds":i as f64*0.04,
                        "fetch_wait_seconds":i as f64*0.04,"submit_seconds":i as f64*0.04,"submit_wait_seconds":i as f64*0.04},
                    "sampler":{"generate":{"count":1,"total":1}}});
                let report = crate::core::WorkerPerformanceSnapshot {
                    run_id: run,
                    node_name: worker.clone(),
                    metrics,
                    rss_bytes: None,
                };
                let at = chrono::DateTime::from_timestamp(start + i * 2, 0).unwrap();
                crate::stores::performance::record_at(store.pool(), role, &report, Some(at))
                    .await
                    .unwrap();
            }
        }
    }
    // The publication owns its time coordinate independently of report retention.
    sqlx::query("UPDATE runs SET sampler_runner_uptime_ms=2999000 WHERE id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable,created_at) VALUES($1,$2,'{}',to_timestamp(7999))").bind(run).bind(b).execute(store.pool()).await.unwrap();
    let counts:Vec<i64>=sqlx::query_scalar("SELECT count(*) FROM task_performance_reports WHERE task_id=ANY($1) GROUP BY task_id,role,worker_id").bind(vec![a,b]).fetch_all(store.pool()).await.unwrap();
    assert!(counts.iter().all(|n| *n <= 152));
    let counts:Vec<i64>=sqlx::query_scalar("SELECT count(*) FROM task_performance_bins WHERE task_id=ANY($1) GROUP BY task_id,role,worker_id").bind(vec![a,b]).fetch_all(store.pool()).await.unwrap();
    assert!(counts.iter().all(|n| *n <= 600));
    let uptime: Option<f64> = sqlx::query_scalar(
        "SELECT sampler_uptime_ms FROM persisted_observable_snapshots WHERE run_id=$1 LIMIT 1",
    )
    .bind(run)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(uptime, Some(2_999_000.));
    for (task, rate, last) in [(a, 10., 4_000_000), (b, 14., 8_000_000)] {
        for window in [None, Some(30.), Some(300.)] {
            let history = performance::load(
                &store,
                &[run],
                &RangeQuery {
                    task_id: Some(task),
                    window_seconds: window,
                    ..Default::default()
                },
                false,
                false,
            )
            .await
            .unwrap();
            let graphed = performance::load(
                &store,
                &[run],
                &RangeQuery {
                    task_id: Some(task),
                    window_seconds: window,
                    ..Default::default()
                },
                true,
                false,
            )
            .await
            .unwrap();
            assert_eq!(
                serde_json::to_value(&history.graphs.measurements).unwrap(),
                serde_json::to_value(&graphed.graphs.measurements).unwrap()
            );
            assert_eq!(history.bounds.unwrap()[1], last);
            assert!(
                (history.campaign_measurements()["rate"].as_f64().unwrap() - rate).abs() < 1e-9
            );
            assert!(
                (history.campaign_measurements()["busy"][0].as_f64().unwrap() - 50.).abs() < 1e-9
            );
        }
    }
    let (selected, lifetime) = performance::campaign_view(
        &store,
        &[run],
        &RangeQuery {
            window_seconds: Some(30.),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(selected.bounds, lifetime.as_ref().unwrap().bounds);
    assert_eq!(
        selected.selection.unwrap()[1],
        lifetime.unwrap().selection.unwrap()[1]
    );
    let pending = store
        .append_run_tasks(
            run,
            &[RunTaskInput {
                name: Some("no-reports".into()),
                task: tasks[0].task.clone(),
            }],
        )
        .await
        .unwrap()[0]
        .id;
    assert_eq!(
        performance::resolve_task(&store, run, None).await.unwrap(),
        Some(b)
    );
    let empty = performance::graph_view(
        &store,
        run,
        &RangeQuery {
            task_id: Some(pending),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(empty["bounds"].is_null());
    assert_eq!(empty["resource"]["scope"]["task_id"], pending.to_string());
    assert!(empty["resource"]["revision"].is_string());
    let range = RangeQuery {
        task_id: Some(b),
        window_seconds: Some(30.),
        context: true,
        ..Default::default()
    };
    let graphs = performance::graph_view(&store, run, &range).await.unwrap();
    assert!(graphs["full"]["resolution_ms"].as_i64().unwrap() > 2000);
    assert_eq!(graphs["detail"]["resolution_ms"], Value::Null);
    let stamp = graphs["resource"]["revision"].as_str().unwrap().to_owned();
    let same = performance::graph_view(
        &store,
        run,
        &RangeQuery {
            if_revision: Some(stamp.clone()),
            ..range
        },
    )
    .await
    .unwrap();
    assert_eq!(same["not_modified"], true);
    let checkpoint = SamplerAggregatorCheckpoint {
        performance_generation: 0,
        format_version: crate::compatibility::MODEL_VERSION,
        completed_samples: 0,
        task_id: b,
        output_snapshot_id: None,
        batches_completed: 0,
        sampler_snapshot: crate::SavedSampler {
            version: crate::compatibility::MODEL_VERSION,
            config: crate::SamplingConfig {
                stratification: None,
                sampler: crate::SamplerConfig::NaiveMonteCarlo {
                    params: Default::default(),
                },
                materializer: None,
                transforms: None,
            },
            state: json!({"seed":1}),
        },
        observable_state: crate::AccumulatorState::Empty(Default::default()),
        runtime_state: Default::default(),
        queue: Default::default(),
    };
    store
        .save_sampler_checkpoint(run, &checkpoint, None)
        .await
        .unwrap();
    let checkpoint = store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    let worker = format!("{name}-sampler_aggregator");
    let mut metrics:Value=sqlx::query_scalar("SELECT state->'previous'->'metrics' FROM task_performance_workers WHERE task_id=$1 AND role='sampler_aggregator'").bind(b).fetch_one(store.pool()).await.unwrap();
    metrics["report_sequence"] = json!(1_000_000);
    metrics["completed_samples_total"] = json!(42007);
    metrics["busy"] =
        json!({"elapsed_seconds":3000.5,"compute_seconds":1500.25,"io_seconds":600.1});
    let report = crate::core::WorkerPerformanceSnapshot {
        run_id: run,
        node_name: worker,
        metrics,
        rss_bytes: Some(1024),
    };
    let at = chrono::DateTime::from_timestamp(8000, 500_000_000).unwrap();
    crate::stores::performance::record_at(store.pool(), "sampler_aggregator", &report, Some(at))
        .await
        .unwrap();
    let revision:i64=sqlx::query_scalar("SELECT revision FROM task_performance_workers WHERE task_id=$1 AND role='sampler_aggregator'").bind(b).fetch_one(store.pool()).await.unwrap();
    crate::stores::performance::record_at(
        store.pool(),
        "sampler_aggregator",
        &report,
        Some(at + chrono::Duration::seconds(1)),
    )
    .await
    .unwrap();
    assert_eq!(revision,sqlx::query_scalar::<_,i64>("SELECT revision FROM task_performance_workers WHERE task_id=$1 AND role='sampler_aggregator'").bind(b).fetch_one(store.pool()).await.unwrap());
    let changed = performance::graph_view(
        &store,
        run,
        &RangeQuery {
            task_id: Some(b),
            if_revision: Some(stamp.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(changed["not_modified"], true);
    let before: Value = sqlx::query_scalar(
        "SELECT performance_snapshot FROM run_sampler_checkpoints WHERE run_id=$1",
    )
    .bind(run)
    .fetch_one(store.pool())
    .await
    .unwrap();
    let constraint = format!("reject_perf_checkpoint_{run}");
    sqlx::query(&format!("ALTER TABLE run_sampler_checkpoints ADD CONSTRAINT {constraint} CHECK(run_id<>{run} OR (sampler_checkpoint->>'completed_samples')::bigint=0)")).execute(store.pool()).await.unwrap();
    let mut failed = checkpoint.clone();
    failed.completed_samples = 1;
    assert!(
        store
            .save_sampler_checkpoint(run, &failed, None)
            .await
            .is_err()
    );
    let after: Value = sqlx::query_scalar(
        "SELECT performance_snapshot FROM run_sampler_checkpoints WHERE run_id=$1",
    )
    .bind(run)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        before, after,
        "failed saves must preserve the previous performance checkpoint"
    );
    sqlx::query(&format!(
        "ALTER TABLE run_sampler_checkpoints DROP CONSTRAINT {constraint}"
    ))
    .execute(store.pool())
    .await
    .unwrap();
    store
        .restore_sampler_checkpoint(run, &checkpoint)
        .await
        .unwrap();
    crate::stores::performance::record_at(
        store.pool(),
        "sampler_aggregator",
        &report,
        Some(at + chrono::Duration::seconds(2)),
    )
    .await
    .unwrap();
    assert!(
        store
            .save_sampler_checkpoint(run, &checkpoint, None)
            .await
            .unwrap_err()
            .is_retry_activation(),
        "a stale sampler cannot overwrite the restored generation"
    );
    let last:chrono::DateTime<chrono::Utc>=sqlx::query_scalar("SELECT last_at FROM task_performance_workers WHERE task_id=$1 AND role='sampler_aggregator'").bind(b).fetch_one(store.pool()).await.unwrap();
    assert_eq!(
        last.timestamp(),
        8000,
        "stale generation must not repopulate restored history"
    );
    let restored = performance::graph_view(
        &store,
        run,
        &RangeQuery {
            task_id: Some(b),
            if_revision: Some(stamp),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(
        restored["not_modified"], true,
        "recovery invalidates browser revisions even at the same saved totals"
    );
    sqlx::query("DELETE FROM nodes WHERE name LIKE $1")
        .bind(format!("{name}-%"))
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
}
