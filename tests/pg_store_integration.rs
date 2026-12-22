use gammaboard::core::{
    AccumulatorMetricName, BatchFailOutcome, ControlPlaneStore, RunReadStore, RunTaskInput,
    RunTaskSpec, RunTaskStore, SampleStopCondition, StoreError, TaskMeasurementOutput, WorkHint,
    WorkQueueStore, WorkerRole, next_batch_ids,
};
use gammaboard::{Batch, LatentBatch, MeasurementResult, PgStore, Point};
use sqlx::postgres::PgPoolOptions;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::{Duration, sleep};

static TEST_LOCK: Mutex<()> = Mutex::const_new(());

#[path = "pg_store_integration/pipeline.rs"]
mod pipeline;
#[path = "pg_store_integration/run_admission.rs"]
mod run_admission;

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn offline_workers_start_saved_recipes_and_reject_live_or_pending_actions() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, _, _) = reliability_fixture(&store, 0).await;
    let original = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({"name_prefix":"saved","count":2,"config":{"marker":"kept"}})],
            serde_json::json!({"custom":"retained"}),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE node_launch_requests SET state='starting' WHERE id=$1")
        .bind(original)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET uuid='saved-id',last_seen=now(),resume_requested=true,pool_run_id=$1,pool_role='sampler_aggregator' WHERE name='saved-1'").bind(run).execute(store.pool()).await.unwrap();
    let node = store
        .worker_views(Some(false), None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n["node_name"] == "saved-1")
        .unwrap();
    assert_eq!(node["status"], "offline");
    assert_eq!(node["restore_requested"], true);
    assert_eq!(node["can_start"], true);
    assert_eq!(node["launch_pending"], false);
    let waiting = store
        .worker_views(Some(false), None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n["node_name"] == "saved-2")
        .unwrap();
    assert_eq!(waiting["launch_pending"], true);
    assert!(
        !store
            .cancel_worker_restoration("saved-2", "")
            .await
            .unwrap()
    );
    assert!(
        store
            .unassign_offline_node("saved-1", "saved-id")
            .await
            .unwrap()
    );
    let saved: bool = sqlx::query_scalar("SELECT resume_requested FROM nodes WHERE name='saved-1'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(saved, "unassigning does not cancel restoration");
    assert!(
        store
            .cancel_worker_restoration("saved-1", "saved-id")
            .await
            .unwrap()
    );
    assert!(
        store
            .start_offline_node("saved-1", "saved-id", true, true)
            .await
            .is_err(),
        "a stale Restore action cannot start a worker after cancellation"
    );
    let resumed = store
        .start_offline_node("saved-1", "saved-id", false, false)
        .await
        .unwrap();
    let backend: String =
        sqlx::query_scalar("SELECT backend FROM node_launch_requests WHERE id=$1")
            .bind(resumed)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(
        backend, "external",
        "restoration follows the current instance policy"
    );
    assert!(
        store
            .start_offline_node("saved-1", "saved-id", true, false)
            .await
            .is_err()
    );
    assert!(
        !store
            .cancel_worker_restoration("saved-1", "saved-id")
            .await
            .unwrap()
    );
    let args: serde_json::Value =
        sqlx::query_scalar("SELECT args FROM node_launch_requests WHERE id=$1")
            .bind(resumed)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(args["custom"], "retained");
    assert_eq!(
        args["groups"][0]["node_names"],
        serde_json::json!(["saved-1"])
    );
    assert_eq!(args["groups"][0]["config"]["marker"], "kept");
    sqlx::query("UPDATE node_launch_requests SET state='fulfilled' WHERE id=$1")
        .bind(resumed)
        .execute(store.pool())
        .await
        .unwrap();
    assert!(
        store
            .unassign_offline_node("saved-1", "saved-id")
            .await
            .unwrap()
    );
    let node = store
        .worker_views(Some(false), None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n["node_name"] == "saved-1")
        .unwrap();
    assert!(node["pool_run_id"].is_null());
    assert_eq!(node["can_start"], true);
    assert!(
        store
            .cancel_worker_restoration("saved-1", "saved-id")
            .await
            .unwrap()
    );
    let node = store
        .worker_views(Some(false), None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n["node_name"] == "saved-1")
        .unwrap();
    assert_eq!(node["status"], "offline");
    assert_eq!(node["restore_requested"], false);
    sqlx::query("UPDATE nodes SET resume_requested=true WHERE name='saved-1'")
        .execute(store.pool())
        .await
        .unwrap();
    store
        .announce_node("saved-1", "new-id", &Default::default())
        .await
        .unwrap();
    let saved: bool = sqlx::query_scalar("SELECT resume_requested FROM nodes WHERE name='saved-1'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(!saved, "a new process consumes any old restoration marker");
    assert!(
        !store
            .cancel_worker_restoration("saved-1", "saved-id")
            .await
            .unwrap()
    );
    assert!(
        store
            .start_offline_node("saved-1", "new-id", true, false)
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM nodes")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn saved_worker_restoration_never_starts_separately_stopped_workers() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, fixture_node, _) = reliability_fixture(&store, 0).await;
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(fixture_node)
        .execute(store.pool())
        .await
        .unwrap();
    let prefix = unique_id("restore-policy");
    let original = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({
                "name_prefix": prefix, "count": 3,
            })],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let names = (1..=3)
        .map(|index| format!("{prefix}-{index}"))
        .collect::<Vec<_>>();
    let ids = (1..=3)
        .map(|index| format!("{prefix}-process-{index}"))
        .collect::<Vec<_>>();
    for (name, id) in names.iter().zip(&ids) {
        store
            .announce_node(name, id, &Default::default())
            .await
            .unwrap();
        store
            .assign_worker_pool(name, gammaboard::core::WorkerRole::Evaluator, run)
            .await
            .unwrap();
    }
    // C is explicitly stopped before the deployment shuts down.
    store.request_node_shutdown(&names[2]).await.unwrap();
    assert!(
        store
            .node_control_state(&names[2], &ids[2])
            .await
            .unwrap()
            .0
    );
    // C has acknowledged Stop but is still draining with a live lease.
    assert_eq!(store.save_workers_for_restart().await.unwrap(), 2);
    assert_eq!(store.save_workers_for_restart().await.unwrap(), 0);
    store.expire_node_lease(&ids[2]).await.unwrap();
    // A heartbeat while draining must not clear the saved intent.
    store
        .announce_node(&names[0], &ids[0], &Default::default())
        .await
        .unwrap();
    for id in &ids[..2] {
        store.expire_node_lease(id).await.unwrap();
    }

    // A plain deployment startup only reads this roster; it does not restore it.
    for _ in 0..2 {
        let rows = store.worker_views(Some(false), None, None).await.unwrap();
        for (index, name) in names.iter().enumerate() {
            let row = rows.iter().find(|row| row["node_name"] == *name).unwrap();
            assert_eq!(row["status"], "offline");
            assert_eq!(row["restore_requested"], index < 2);
            assert_eq!(row["can_start"], true);
            assert_eq!(
                row["pool_run_id"].as_i64(),
                (index < 2).then_some(i64::from(run))
            );
        }
    }
    assert!(
        store
            .start_offline_node(&names[2], &ids[2], true, true)
            .await
            .is_err()
    );
    assert_eq!(store.restore_saved_workers(true).await.unwrap().len(), 2);
    assert_eq!(store.restore_saved_workers(true).await.unwrap().len(), 0);
    for (index, name) in names.iter().enumerate() {
        let (request, saved): (i64, bool) =
            sqlx::query_as("SELECT launch_request_id,resume_requested FROM nodes WHERE name=$1")
                .bind(name)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(request == original, index == 2);
        assert!(!saved);
    }
    // C remains available for an explicit individual Start, with no deletion.
    store
        .start_offline_node(&names[2], &ids[2], true, false)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE name=ANY($1)")
        .bind(&names)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn offline_sampler_replacement_cancels_stale_intent_but_preserves_queued_launches() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, _, _) = reliability_fixture(&store, 0).await;
    store
        .announce_node("old-sampler", "old", &Default::default())
        .await
        .unwrap();
    store
        .announce_node("fresh-sampler", "fresh", &Default::default())
        .await
        .unwrap();
    store
        .assign_worker_pool("old-sampler", WorkerRole::SamplerAggregator, run)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 hour',resume_requested=true,desired_run_id=NULL,desired_role=NULL WHERE name='old-sampler'").execute(store.pool()).await.unwrap();
    store
        .assign_worker_pool("fresh-sampler", WorkerRole::SamplerAggregator, run)
        .await
        .unwrap();
    let (pool, resume): (Option<i32>, bool) =
        sqlx::query_as("SELECT pool_run_id,resume_requested FROM nodes WHERE name='old-sampler'")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(pool, None);
    assert!(!resume);
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 hour',resume_requested=true WHERE name='fresh-sampler'").execute(store.pool()).await.unwrap();
    assert!(
        store
            .assign_worker_pool("missing", WorkerRole::SamplerAggregator, run)
            .await
            .is_err()
    );
    let reserved: Option<i32> =
        sqlx::query_scalar("SELECT pool_run_id FROM nodes WHERE name='fresh-sampler'")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(reserved, Some(run));
    let launch:i64=sqlx::query_scalar("INSERT INTO node_launch_requests (state,backend,requested_count) VALUES ('pending','local',1) RETURNING id").fetch_one(store.pool()).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET launch_request_id=$1,resume_requested=false WHERE name='fresh-sampler'",
    )
    .bind(launch)
    .execute(store.pool())
    .await
    .unwrap();
    store
        .announce_node("replacement", "replacement", &Default::default())
        .await
        .unwrap();
    assert!(
        store
            .assign_worker_pool("replacement", WorkerRole::SamplerAggregator, run)
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM nodes")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn node_management_stops_only_live_unassigned_nodes_and_counts_live_unassignments() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, _, _) = reliability_fixture(&store, 0).await;
    sqlx::query("INSERT INTO nodes (name,uuid,lease_expires_at) SELECT name,name,now()+interval '1 hour' FROM unnest($1::text[]) AS name")
        .bind(vec!["idle", "starting", "pooled", "expired", "resuming", "already-stopping", "free"])
        .execute(store.pool()).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET desired_run_id=$1,desired_role='evaluator' WHERE name='starting'",
    )
    .bind(run)
    .execute(store.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE nodes SET pool_run_id=$1,pool_role='evaluator' WHERE name IN ('pooled','expired')",
    )
    .bind(run)
    .execute(store.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 hour' WHERE name='expired'")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET resume_requested=true WHERE name='resuming'")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET shutdown_requested_at=now() WHERE name='already-stopping'")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        gammaboard::api::nodes::stop_idle_nodes(&store)
            .await
            .unwrap()
            .rows_updated,
        2
    );
    assert_eq!(
        gammaboard::api::nodes::stop_idle_nodes(&store)
            .await
            .unwrap()
            .rows_updated,
        0
    );
    let requested: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM nodes WHERE shutdown_requested_at IS NOT NULL ORDER BY name",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(requested, vec!["already-stopping", "free", "idle"]);
    // The existing active evaluator has no desired/pool assignment; only these
    // two live assignments change. Expired stored assignments are still cleared.
    assert_eq!(
        gammaboard::api::nodes::unassign_all_nodes(&store)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        gammaboard::api::nodes::unassign_all_nodes(&store)
            .await
            .unwrap(),
        0
    );
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE desired_run_id IS NOT NULL OR pool_run_id IS NOT NULL",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn node_management_idle_stop_rechecks_a_concurrent_assignment() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, _, _) = reliability_fixture(&store, 0).await;
    sqlx::query("INSERT INTO nodes (name,uuid,lease_expires_at) VALUES ('assignment-race','assignment-race',now()+interval '1 hour')").execute(store.pool()).await.unwrap();
    let mut assign = store.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE nodes SET desired_run_id=$1,desired_role='evaluator' WHERE name='assignment-race'",
    )
    .bind(run)
    .execute(&mut *assign)
    .await
    .unwrap();
    let stopper = store.clone();
    let mut stop = tokio::spawn(async move { stopper.request_idle_nodes_shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut stop)
            .await
            .is_err(),
        "stop waits for the assignment row lock"
    );
    assign.commit().await.unwrap();
    assert_eq!(stop.await.unwrap().unwrap(), 0);
    let stopped: bool = sqlx::query_scalar(
        "SELECT shutdown_requested_at IS NOT NULL FROM nodes WHERE name='assignment-race'",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(!stopped);
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn sampler_insert_lock_timeouts_retry_insert_copy_and_commit_without_duplicate_work() {
    use gammaboard::runners::{SamplerQueue, SamplerQueueConfig};
    let (_guard, store) = locked_test_store().await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET lock_timeout = '80ms'")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    // Keep explicit COMMIT rejection coverage without a production counter
    // trigger. This test-only deferred trigger waits on an advisory lock.
    sqlx::raw_sql(
        "CREATE FUNCTION test_queue_commit_lock() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock(817234, NEW.run_id); RETURN NULL; END $$;
        CREATE CONSTRAINT TRIGGER test_queue_commit_lock AFTER INSERT ON batches
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION test_queue_commit_lock();",
    )
    .execute(store.pool())
    .await
    .unwrap();
    for table in ["batches", "batch_inputs", "commit"] {
        let (run, task, _, _) = reliability_fixture(&store, 0).await;
        let config: SamplerQueueConfig = serde_json::from_value(serde_json::json!({
            "target_batch_eval_ms": 2000.0, "max_batch_size": 128,
            "max_batches_per_tick": 8, "max_insert_bundle_size": 2,
            "max_concurrent_insert_tasks": 2, "completed_batch_fetch_limit": 8,
        }))
        .unwrap();
        let mut queue = SamplerQueue::new(
            PgStore::new(pool.clone()),
            run,
            task,
            config,
            Default::default(),
            tokio::runtime::Handle::current(),
        );
        let batches = [1.25, 2.5]
            .into_iter()
            .map(|weight| {
                LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], weight)]))
                    .for_evaluation(gammaboard::core::AccumulatorConfig::scalar())
            })
            .collect::<Vec<_>>();
        let expected = batches
            .iter()
            .map(|batch| batch.to_bytes().unwrap())
            .collect::<Vec<_>>();
        let mut blocker = store.pool().begin().await.unwrap();
        if table == "commit" {
            sqlx::query("SELECT pg_advisory_xact_lock(817234,$1)")
                .bind(run)
                .execute(&mut *blocker)
                .await
                .unwrap();
        } else {
            sqlx::query(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
                .execute(&mut *blocker)
                .await
                .unwrap();
        }
        queue.ingest(batches, true);
        let last_produced = queue.checkpoint().last_produced_batch_id;
        // Repeated failures must keep the retryable classification, not turn
        // into permanent queue poisoning or checkpoint recovery after a budget.
        for _ in 0..2 {
            let error = tokio::time::timeout(Duration::from_secs(5), queue.flush())
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(&error, StoreError::RetryableTransaction { sqlstate, .. } if sqlstate == "55P03"),
                "{table}: {error}"
            );
            assert!(!error.is_retry_activation());
            assert_eq!(queue.checkpoint().last_produced_batch_id, last_produced);
            assert_eq!(queue.checkpoint().last_completed_batch_id, None);
        }
        blocker.rollback().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM batches WHERE run_id=$1")
            .bind(run)
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "rejected transaction must leave no partial batches: {table}"
        );
        tokio::time::timeout(Duration::from_secs(5), queue.flush())
            .await
            .unwrap()
            .unwrap();
        let rows: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as("SELECT b.id,b.requires_training_values,i.latent_batch FROM batches b JOIN batch_inputs i ON i.batch_id=b.id WHERE b.run_id=$1 ORDER BY b.id")
            .bind(run).fetch_all(store.pool()).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.last().map(|row| row.0), last_produced);
        assert_eq!(queue.checkpoint().last_produced_batch_id, last_produced);
        for (row, bytes) in rows.iter().zip(expected) {
            assert!(row.1);
            assert_eq!(row.2, bytes);
        }
        let progress = store.get_run_progress(run).await.unwrap().unwrap();
        assert_eq!(
            (
                progress.total_batches,
                progress.total_samples,
                progress.pending_batches
            ),
            (2, 2, 2)
        );
        let progress: i64 =
            sqlx::query_scalar("SELECT nr_completed_samples FROM run_tasks WHERE id=$1")
                .bind(task)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(progress, 0);
        drop(queue);
        store.remove_run(run).await.unwrap();
    }
    sqlx::raw_sql(
        "DROP TRIGGER test_queue_commit_lock ON batches; DROP FUNCTION test_queue_commit_lock();",
    )
    .execute(store.pool())
    .await
    .unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn sampler_insert_classifies_sqlstates_without_retrying_unknown_or_permanent_failures() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, _, _) = reliability_fixture(&store, 0).await;
    sqlx::raw_sql("CREATE FUNCTION reject_test_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected insert rejection' USING ERRCODE = TG_ARGV[0]; END $$;")
        .execute(store.pool()).await.unwrap();
    let batches =
        [
            LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], 1.0)]))
                .for_evaluation(gammaboard::core::AccumulatorConfig::scalar()),
        ];
    for code in ["55P03", "40P01", "40001", "23505", "40003", "57014"] {
        sqlx::raw_sql(&format!("CREATE TRIGGER reject_test_insert BEFORE INSERT ON batches FOR EACH ROW EXECUTE FUNCTION reject_test_insert('{code}');"))
            .execute(store.pool()).await.unwrap();
        let error = store
            .insert_batches(run, task, false, &next_batch_ids(1), &batches)
            .await
            .unwrap_err();
        assert_eq!(
            error.is_retryable_transaction(),
            matches!(code, "55P03" | "40P01" | "40001"),
            "{code}: {error}"
        );
        sqlx::query("DROP TRIGGER reject_test_insert ON batches")
            .execute(store.pool())
            .await
            .unwrap();
    }
    sqlx::query("DROP FUNCTION reject_test_insert()")
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn run_removal_waits_for_lease_expiry_and_restores_connection_timeouts() {
    let (_guard, store) = locked_test_store().await;
    let run: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('slow-removal','{}','{\"rectangular\":{\"continuous_dims\":1,\"discrete_cardinalities\":[]}}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    sqlx::raw_sql(&format!(
        r#"
        CREATE FUNCTION slow_run_removal() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF OLD.id = {run} THEN PERFORM pg_sleep(0.25); END IF;
            RETURN OLD;
        END;
        $$;
        CREATE TRIGGER slow_run_removal BEFORE DELETE ON runs
        FOR EACH ROW EXECUTE FUNCTION slow_run_removal();
    "#
    ))
    .execute(store.pool())
    .await
    .unwrap();
    let pool = PgPoolOptions::new().max_connections(2)
        .after_connect(|connection, _| Box::pin(async move {
            sqlx::query("SELECT set_config('statement_timeout','100ms',false), set_config('lock_timeout','100ms',false), set_config('idle_in_transaction_session_timeout','200ms',false)")
                .execute(connection).await?;
            Ok(())
        }))
        .connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap()).await.unwrap();
    let removal_store = PgStore::new(pool.clone());
    // A crashed worker must drain by real lease expiry even though removal holds
    // one transaction open longer than the ordinary idle-transaction deadline.
    sqlx::query("INSERT INTO nodes (name,uuid,active_run_id,active_role,lease_expires_at) VALUES ('removal-worker','removal-worker',$1,'evaluator',now()+interval '1 second')")
        .bind(run).execute(store.pool()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), removal_store.remove_run(run))
        .await
        .expect("removal must observe lease expiry during its transaction")
        .expect("background removal may exceed the normal statement timeout");
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(timeout, "100ms");
    let error = sqlx::query("SELECT pg_sleep(0.25)")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
    assert!(
        store.try_lock_task_control().await.unwrap().is_some(),
        "removal must release the controller lock"
    );
    sqlx::raw_sql("DROP TRIGGER slow_run_removal ON runs; DROP FUNCTION slow_run_removal(); DELETE FROM nodes WHERE name='removal-worker';")
        .execute(store.pool()).await.unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn campaign_grants_are_atomic_durable_and_include_prior_stages() {
    let (_guard, store) = locked_test_store().await;
    let (parent, parent_task, _, _) = reliability_fixture(&store, 0).await;
    let (left, left_task, _, _) = reliability_fixture(&store, 0).await;
    let (right, right_task, _, _) = reliability_fixture(&store, 0).await;
    sqlx::query("UPDATE run_tasks SET task=$2 WHERE id=$1").bind(parent_task)
        .bind(serde_json::json!({"kind":"integration_campaign","stop_condition":{"max_total_samples":512}}))
        .execute(store.pool()).await.unwrap();
    sqlx::query("UPDATE runs SET parent_run_id=$1,parent_task_id=$2 WHERE id=ANY($3)")
        .bind(parent)
        .bind(parent_task)
        .bind(vec![left, right])
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .campaign_sample_allowance(left, left_task)
            .await
            .unwrap(),
        Some(0)
    );
    let left_request = [(left, 4096)];
    let right_request = [(right, 4096)];
    let (a, b) = tokio::join!(
        store.allocate_campaign_samples(parent_task, &left_request),
        store.allocate_campaign_samples(parent_task, &right_request)
    );
    a.unwrap();
    b.unwrap();
    let reopened = PgStore::new(store.pool().clone());
    let grants = reopened
        .allocate_campaign_samples(parent_task, &[])
        .await
        .unwrap();
    assert_eq!(grants.values().sum::<i64>(), 512);
    assert_eq!(
        store
            .campaign_sample_allowance(left, left_task)
            .await
            .unwrap(),
        Some(grants[&left])
    );
    // Replay after recovery uses the existing allowance, never another charge.
    let replay = reopened
        .allocate_campaign_samples(parent_task, &[(left, 4096), (right, 4096)])
        .await
        .unwrap();
    assert_eq!(replay, grants);
    let (winner, winner_task, loser, loser_task) = if grants[&left] > 0 {
        (left, left_task, right, right_task)
    } else {
        (right, right_task, left, left_task)
    };
    store
        .update_run_task_progress(winner_task, 32, 32)
        .await
        .unwrap();
    store.complete_run_task(winner_task).await.unwrap();
    let finished = store.get_run_progress(winner).await.unwrap().unwrap();
    assert_eq!(
        finished.lifecycle_state,
        gammaboard::stores::RunLifecycleState::Completed
    );
    assert!(finished.completed_at.is_some());
    let reused = store
        .allocate_campaign_samples(parent_task, &[(loser, 4096)])
        .await
        .unwrap();
    assert_eq!(reused[&winner], 32);
    assert_eq!(reused[&loser], 480);
    store
        .update_run_task_progress(loser_task, 16, 16)
        .await
        .unwrap();
    store.complete_run_task(loser_task).await.unwrap();
    let task = store.list_run_tasks(loser).await.unwrap().remove(0).task;
    let next = store
        .append_run_tasks(
            loser,
            &[RunTaskInput {
                name: Some("inference".into()),
                task,
            }],
        )
        .await
        .unwrap()[0]
        .id;
    assert_eq!(
        store.campaign_sample_allowance(loser, next).await.unwrap(),
        Some(464)
    );
    let pending = store.get_run_progress(loser).await.unwrap().unwrap();
    assert_ne!(
        pending.lifecycle_state,
        gammaboard::stores::RunLifecycleState::Completed
    );
    assert!(pending.completed_at.is_none());
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn activating_a_new_stage_never_exposes_the_previous_live_accumulator() {
    use gammaboard::core::AggregationStore;
    let (_guard, store) = locked_test_store().await;
    let (run, first, node, _) = reliability_fixture(&store, 0).await;
    let mut previous =
        gammaboard::AccumulatorState::from_config(&gammaboard::AccumulatorConfig::scalar());
    if let gammaboard::AccumulatorState::Vector(vector) = &mut previous {
        for _ in 0..2 {
            vector
                .ingest_vector(&[42.0], &Point::new(vec![], vec![], 1.0))
                .unwrap();
        }
    }
    let previous = previous.to_json().unwrap();
    sqlx::query("UPDATE runs SET current_observable=$2 WHERE id=$1")
        .bind(run)
        .bind(&previous)
        .execute(store.pool())
        .await
        .unwrap();
    store
        .persist_task_result_snapshot(run, first, &previous)
        .await
        .unwrap();
    store.update_run_task_progress(first, 2, 2).await.unwrap();
    store.complete_run_task(first).await.unwrap();
    let task = store.list_run_tasks(run).await.unwrap().remove(0).task;
    store
        .append_run_tasks(
            run,
            &[RunTaskInput {
                name: Some("fresh-stage".into()),
                task,
            }],
        )
        .await
        .unwrap();
    let active = store.activate_next_run_task(run).await.unwrap().unwrap();
    let initial = store.load_current_accumulator(run).await.unwrap();
    // Polling an already active/exhausted queue must not clear a valid publication.
    sqlx::query("UPDATE runs SET current_observable=$2 WHERE id=$1")
        .bind(run)
        .bind(&previous)
        .execute(store.pool())
        .await
        .unwrap();
    assert!(store.activate_next_run_task(run).await.unwrap().is_none());
    let unchanged = store.load_current_accumulator(run).await.unwrap();
    let history: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2",
    )
    .bind(run)
    .bind(first)
    .fetch_one(store.pool())
    .await
    .unwrap();
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
    assert_eq!(active.nr_completed_samples, 0);
    assert!(
        initial.is_none(),
        "a new active stage exposed the previous stage's result"
    );
    assert_eq!(unchanged, Some(previous));
    assert_eq!(history, 1, "completed-stage history must remain available");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn startup_rejects_unversioned_and_future_database_models() {
    let (_guard, store) = locked_test_store().await;
    let schema = format!("compatibility_test_{}", rand::random::<u64>());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(store.pool())
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap()).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let error = gammaboard::init_pg_store(url.as_str(), 1)
        .await
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("incompatible GammaBoard database")
    );
    sqlx::query(&format!("CREATE TABLE {schema}.gammaboard_compatibility (singleton boolean PRIMARY KEY, model_version integer NOT NULL)")).execute(store.pool()).await.unwrap();
    sqlx::query(&format!(
        "INSERT INTO {schema}.gammaboard_compatibility VALUES (true,99)"
    ))
    .execute(store.pool())
    .await
    .unwrap();
    assert!(gammaboard::init_pg_store(url.as_str(), 1).await.is_err());
    sqlx::query(&format!(
        "UPDATE {schema}.gammaboard_compatibility SET model_version=$1"
    ))
    .bind(gammaboard::compatibility::DATABASE_MODEL_VERSION as i32)
    .execute(store.pool())
    .await
    .unwrap();
    let compatible = gammaboard::init_pg_store(url.as_str(), 1).await.unwrap();
    compatible.pool().close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires postgres"]
async fn batch_notifications_survive_cancelled_waits_and_use_the_existing_pool() {
    let _guard = TEST_LOCK.lock().await;
    let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    let application_name = format!("gammaboard-listener-test-{}", rand::random::<u64>());
    let options = url
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap()
        .application_name(&application_name);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let run_id = -rand::random_range(1..i32::MAX);
    let store = PgStore::new(pool.clone())
        .listen_for_batches(run_id)
        .await
        .unwrap();
    // Subscription precedes the empty claim. An arrival between that query
    // and waiting must remain visible, and sending must fit in this same pool.
    assert!(
        store
            .claim_batch(run_id, "missing-node", "missing-token")
            .await
            .unwrap()
            .is_none()
    );
    store
        .notify_work_available(run_id, WorkHint::ALL)
        .await
        .unwrap();
    let hint = tokio::time::timeout(Duration::from_secs(2), store.wait_for_work(run_id))
        .await
        .expect("hint must not be lost between claim and wait")
        .unwrap();
    assert_eq!(hint, WorkHint::ALL);
    assert_eq!(pool.size(), 2);

    // A thinned hint carries its claim share and named views to every listener.
    let thinned = WorkHint::for_refill(2, 128, vec!["view-a".into(), "view-b".into()]);
    store
        .notify_work_available(run_id, thinned.clone())
        .await
        .unwrap();
    let hint = tokio::time::timeout(Duration::from_secs(2), store.wait_for_work(run_id))
        .await
        .expect("thinned hint must arrive")
        .unwrap();
    assert!((hint.claim_share - thinned.claim_share).abs() < 1e-6);
    assert_eq!(hint.views, thinned.views);

    // Cancelling a wait leaves the listener usable, and another run cannot
    // wake it. Unlike the runner's safety wait, this store wait has no timer.
    store
        .notify_work_available(run_id - 1, WorkHint::ALL)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), store.wait_for_work(run_id))
            .await
            .is_err()
    );
    store
        .notify_work_available(run_id, WorkHint::ALL)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), store.wait_for_work(run_id))
        .await
        .expect("cancelled wait must not lose the subscription")
        .unwrap();

    // PgListener reconnects while receiving notifications, but its SQL executor
    // does not discard a dead connection. Exercise both possible entry points.
    for during_claim in [true, false] {
        sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1 AND pid<>pg_backend_pid()")
            .bind(&application_name).execute(&pool).await.unwrap();
        if during_claim {
            assert!(
                store
                    .claim_batch(run_id, "missing-node", "retry-token")
                    .await
                    .is_err()
            );
        } else {
            let _ = tokio::time::timeout(Duration::from_secs(2), store.wait_for_work(run_id)).await;
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if store
                    .claim_batch(run_id, "missing-node", "retry-token")
                    .await
                    .is_ok()
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("claims must reconnect after the listener backend dies");
        store
            .notify_work_available(run_id, WorkHint::ALL)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), store.wait_for_work(run_id))
            .await
            .expect("reconnection must restore LISTEN")
            .unwrap();
        assert!(pool.size() <= 2);
    }
    drop(store);
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn copy_inputs_round_trip_mixed_payloads_and_row_lengths() {
    use gammaboard::core::AccumulatorConfig;
    use gammaboard::utils::rng::SerializableMonteCarloRng;
    use gammaboard::{LatentBatch, LatentBatchPayload};

    let (_test_guard, store) = locked_test_store().await;
    let (run, task, _, _) = reliability_fixture(&store, 0).await;
    let batches = [
        LatentBatch::from_batch(&Batch::from_iter([
            Point::new(vec![0.25], vec![], 2.0),
            Point::new(vec![0.5, 0.75, 0.125], vec![7, 2], 3.0),
        ]))
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar()),
        LatentBatch {
            nr_samples: 777,
            payload: LatentBatchPayload::HavanaInference {
                rng_states: vec![SerializableMonteCarloRng::new(42, 0)],
                offset: 0,
            },
        }
        .for_evaluation(AccumulatorConfig::scalar()),
        LatentBatch::from_batch(&Batch::from_iter(
            (0..1024).map(|i| Point::new(vec![i as f64 / 1024.0; 6], vec![], 1.0)),
        ))
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar()),
    ];
    let ids = next_batch_ids(batches.len());
    let outcome = store
        .insert_batches(run, task, false, &ids, &batches)
        .await
        .unwrap();
    let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT batch_id, latent_batch FROM batch_inputs WHERE batch_id = ANY($1) ORDER BY batch_id"
    ).bind(&ids).fetch_all(store.pool()).await.unwrap();
    assert_eq!(rows.len(), batches.len());
    assert_eq!(
        outcome.metrics.payload_bytes,
        rows.iter().map(|(_, bytes)| bytes.len()).sum::<usize>()
    );
    for ((id, bytes), (expected_id, batch)) in rows.iter().zip(ids.iter().zip(&batches)) {
        assert_eq!(id, expected_id);
        assert_eq!(*bytes, batch.to_bytes().unwrap());
        assert_eq!(
            gammaboard::core::EvaluationBatch::from_bytes(bytes).unwrap(),
            *batch
        );
    }
    store.remove_run(run).await.unwrap();
}

fn unique_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_nanos();
    format!("{prefix}-{nanos}")
}

async fn locked_test_store() -> (tokio::sync::MutexGuard<'static, ()>, PgStore) {
    let guard = TEST_LOCK.lock().await;
    let db_url = std::env::var("GAMMABOARD_TEST_DATABASE_URL")
        .expect("set GAMMABOARD_TEST_DATABASE_URL to an isolated, migrated test database");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&db_url)
        .await
        .expect("connect to explicitly configured test database");
    // These tests share one isolated database under TEST_LOCK. A removed run
    // leaves its workers alive, so their leases must not affect the next test.
    sqlx::raw_sql("DELETE FROM nodes; DELETE FROM node_launch_requests;")
        .execute(&pool)
        .await
        .expect("clear worker fixtures from preceding tests");
    (guard, PgStore::new(pool))
}

async fn insert_completed_pause_task(store: &PgStore, run_id: i32) -> i64 {
    sqlx::query_scalar(
        r#"
        INSERT INTO run_tasks (run_id, name, sequence_nr, task, task_toml, state)
        VALUES ($1, 'sample-0', 0, '{"kind":"pause"}'::jsonb, $2, 'completed')
        RETURNING id
        "#,
    )
    .bind(run_id)
    .bind("kind = \"pause\"\n")
    .fetch_one(store.pool())
    .await
    .expect("insert run task")
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn active_task_accumulates_declared_cpu_time() {
    let (_test_guard, store) = locked_test_store().await;
    let node_name = unique_id("cpu-node");
    let node_uuid = unique_id("cpu-uuid");
    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (name, integration_params, point_spec)
        VALUES ('cpu-time', '{}'::jsonb, '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb)
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");
    let task = store
        .append_run_tasks(
            run_id,
            &[RunTaskInput {
                name: Some("sample".to_string()),
                task: RunTaskSpec::Sample {
                    estimator: gammaboard::core::Estimator::Pooled,
                    publish_result: true,
                    stop_condition: SampleStopCondition {
                        max_samples: Some(1),
                        ..Default::default()
                    },
                    measurement: None,
                    evaluator: None,
                    sampler: None,
                    accumulator: None,
                    queue_tuning: None,
                    checkpoint: Default::default(),
                    batch_transforms: None,
                },
            }],
        )
        .await
        .expect("append task")
        .remove(0);
    store
        .activate_next_run_task(run_id)
        .await
        .expect("activate task");

    let capabilities = [("cpus".to_string(), 2)].into_iter().collect();
    store
        .announce_node(&node_name, &node_uuid, &capabilities)
        .await
        .expect("announce node");
    store
        .set_current_assignment(&node_uuid, WorkerRole::Evaluator, run_id)
        .await
        .expect("assign node");
    store
        .announce_node(&node_name, &node_uuid, &capabilities)
        .await
        .unwrap();
    // A progress writer may hold the task row while pause/activity updates
    // proceed. Those node updates must not acquire the CPU-accounting lock.
    let mut task_writer = store.pool().begin().await.expect("task writer");
    sqlx::query("SELECT id FROM run_tasks WHERE id = $1 FOR UPDATE")
        .bind(task.id)
        .fetch_one(&mut *task_writer)
        .await
        .expect("lock task");
    tokio::time::timeout(Duration::from_secs(2), async {
        sqlx::query("UPDATE nodes SET activity = '{\"phase\":\"waiting\"}', desired_run_id = NULL, desired_role = NULL WHERE uuid = $1")
            .bind(&node_uuid)
            .execute(store.pool())
            .await
            .expect("activity and pause do not write task CPU time");
        store.announce_node(&node_name, &node_uuid, &capabilities).await
            .expect("renewal updates its own accounting row while task progress is locked");
    })
    .await
    .expect("node metadata must not wait for the task lock");
    task_writer.rollback().await.expect("release task writer");
    sleep(Duration::from_millis(50)).await;
    store
        .announce_node(&node_name, &node_uuid, &capabilities)
        .await
        .expect("account heartbeat");
    let before_completion = store
        .load_run_task(task.id)
        .await
        .unwrap()
        .unwrap()
        .cpu_seconds;
    sleep(Duration::from_millis(30)).await;
    store
        .complete_run_task(task.id)
        .await
        .expect("complete task");

    let completed = store
        .load_run_task(task.id)
        .await
        .expect("load task")
        .expect("task exists");
    assert!(
        completed.cpu_seconds >= 0.08,
        "two allocated CPUs should accumulate about twice the elapsed wall time: {}",
        completed.cpu_seconds
    );
    let accounted = completed.cpu_seconds;
    assert!(
        accounted >= before_completion + 0.04,
        "completion must flush the final accounting interval"
    );
    sleep(Duration::from_millis(20)).await;
    store
        .announce_node(&node_name, &node_uuid, &capabilities)
        .await
        .expect("post-completion heartbeat");
    let unchanged = store
        .load_run_task(task.id)
        .await
        .expect("load completed task")
        .expect("task exists");
    assert_eq!(unchanged.cpu_seconds, accounted);
    let run = store
        .get_run_progress(run_id)
        .await
        .expect("load run")
        .expect("run exists");
    assert_eq!(run.cpu_seconds, accounted);
    assert_eq!(run.cpu_seconds_including_children, accounted);

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn parent_task_and_run_include_child_cpu_time() {
    let (_test_guard, store) = locked_test_store().await;
    let parent_run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (name, integration_params, point_spec)
        VALUES ('cpu-parent', '{}'::jsonb, '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb)
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert parent run");
    let parent_task_id = store
        .append_run_tasks(
            parent_run_id,
            &[RunTaskInput {
                name: Some("controller".to_string()),
                task: RunTaskSpec::SetAccumulator {
                    accumulator: gammaboard::core::AccumulatorConfig::Empty,
                },
            }],
        )
        .await
        .expect("append parent task")[0]
        .id;
    sqlx::query("UPDATE run_tasks SET state = 'completed', cpu_seconds = 60.0 WHERE id = $1")
        .bind(parent_task_id)
        .execute(store.pool())
        .await
        .expect("complete parent task");
    let child_run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name, integration_params, point_spec, parent_run_id, parent_task_id
        ) VALUES (
            'cpu-child', '{}'::jsonb, '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb, $1, $2
        )
        RETURNING id
        "#,
    )
    .bind(parent_run_id)
    .bind(parent_task_id)
    .fetch_one(store.pool())
    .await
    .expect("insert child run");
    let child_task_id = store
        .append_run_tasks(
            child_run_id,
            &[RunTaskInput {
                name: Some("child-task".to_string()),
                task: RunTaskSpec::SetAccumulator {
                    accumulator: gammaboard::core::AccumulatorConfig::Empty,
                },
            }],
        )
        .await
        .expect("append child task")[0]
        .id;
    sqlx::query("UPDATE run_tasks SET state = 'completed', cpu_seconds = 120.0 WHERE id = $1")
        .bind(child_task_id)
        .execute(store.pool())
        .await
        .expect("complete child task");

    let parent_task = store
        .list_run_tasks(parent_run_id)
        .await
        .expect("list parent tasks")
        .remove(0);
    assert_eq!(parent_task.cpu_seconds, 60.0);
    assert_eq!(parent_task.cpu_seconds_including_children, 180.0);
    let parent_run = store
        .get_run_progress(parent_run_id)
        .await
        .expect("load parent run")
        .expect("parent run exists");
    assert_eq!(parent_run.cpu_seconds, 60.0);
    assert_eq!(parent_run.cpu_seconds_including_children, 180.0);

    store.remove_run(parent_run_id).await.expect("cleanup runs");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn task_measurement_output_round_trips() {
    let (_test_guard, store) = locked_test_store().await;

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'task-measurement-output',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    let tasks = store
        .append_run_tasks(
            run_id,
            &[RunTaskInput {
                name: Some("sample".to_string()),
                task: RunTaskSpec::Sample {
                    estimator: gammaboard::core::Estimator::Pooled,
                    publish_result: true,
                    stop_condition: SampleStopCondition {
                        max_samples: Some(10),
                        ..SampleStopCondition::default()
                    },
                    measurement: None,
                    evaluator: None,
                    sampler: None,
                    accumulator: None,
                    queue_tuning: None,
                    checkpoint: Default::default(),
                    batch_transforms: None,
                },
            }],
        )
        .await
        .expect("append task");
    let task_id = tasks[0].id;

    store
        .persist_task_measurement_output(
            task_id,
            &TaskMeasurementOutput::Completed {
                results: vec![MeasurementResult {
                    estimator: gammaboard::core::EstimateKind::Pooled,
                    pooled: None,
                    name: AccumulatorMetricName::Mean,
                    component: None,
                    value: 1.25,
                    uncertainty: Some(0.1),
                    sample_count: 10,
                }],
            },
        )
        .await
        .expect("persist measurement output");

    let task = store
        .load_run_task(task_id)
        .await
        .expect("load task")
        .expect("task exists");
    let Some(TaskMeasurementOutput::Completed { results }) = task.measurement_output else {
        panic!("missing completed measurement output");
    };
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, AccumulatorMetricName::Mean);
    assert_eq!(results[0].value, 1.25);

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn claim_batch_needs_current_assignment_and_claims_one_pending_batch() {
    let (_test_guard, store) = locked_test_store().await;
    let node_name = unique_id("node");
    let node_uuid = unique_id("uuid");

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'claim-batch-single-row',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    store
        .announce_node(&node_name, &node_uuid, &Default::default())
        .await
        .expect("announce node");

    let task_id = insert_completed_pause_task(&store, run_id).await;

    let batch = Batch::from_iter([Point::new(vec![3.0], Vec::new(), 1.0)]);
    let latent_batch = LatentBatch::from_batch(&batch)
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
    let batches = vec![
        latent_batch.clone(),
        latent_batch.clone(),
        latent_batch.clone(),
        latent_batch,
    ];
    let batch_ids = next_batch_ids(batches.len());
    store
        .insert_batches(run_id, task_id, false, &batch_ids, &batches)
        .await
        .expect("insert batches");

    let unassigned_claim = store
        .claim_batch(run_id, &node_uuid, &unique_id("claim"))
        .await
        .expect("claim batch while unassigned");
    assert!(
        unassigned_claim.is_none(),
        "unassigned evaluator should not be able to claim"
    );
    store
        .set_current_assignment(&node_uuid, WorkerRole::Evaluator, run_id)
        .await
        .expect("set current evaluator assignment");
    store
        .clear_current_assignment(&node_uuid)
        .await
        .expect("clear current assignment");
    let inactive_claim = store
        .claim_batch(run_id, &node_uuid, &unique_id("claim"))
        .await
        .expect("claim batch while inactive");
    assert!(
        inactive_claim.is_none(),
        "inactive assignment should not be able to claim"
    );

    store
        .set_current_assignment(&node_uuid, WorkerRole::Evaluator, run_id)
        .await
        .expect("set current evaluator assignment");
    let claimed = store
        .claim_batch(run_id, &node_uuid, &unique_id("claim"))
        .await
        .expect("claim batch");
    assert!(
        claimed.is_some(),
        "assigned evaluator should claim one batch"
    );

    let claimed_count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM batches
        WHERE run_id = $1
          AND status = 'claimed'
          AND claimed_by_node_uuid = $2
        "#,
    )
    .bind(run_id)
    .bind(&node_uuid)
    .fetch_one(store.pool())
    .await
    .expect("count claimed batches");
    assert_eq!(
        claimed_count, 1,
        "claim_batch should claim exactly one pending batch per call"
    );

    let pending_count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM batches
        WHERE run_id = $1
          AND status = 'pending'
        "#,
    )
    .bind(run_id)
    .fetch_one(store.pool())
    .await
    .expect("count pending batches");
    assert_eq!(pending_count, 3, "remaining batches should stay pending");

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn sampler_aggregator_desired_and_current_assignments_are_unique_per_run() {
    let (_test_guard, store) = locked_test_store().await;
    let node_a = unique_id("node-a");
    let node_b = unique_id("node-b");
    let node_a_uuid = unique_id("uuid-a");
    let node_b_uuid = unique_id("uuid-b");

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'test-run',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    store
        .announce_node(&node_a, &node_a_uuid, &Default::default())
        .await
        .expect("announce first node");
    store
        .announce_node(&node_b, &node_b_uuid, &Default::default())
        .await
        .expect("announce second node");

    store
        .assign_worker_pool(&node_a, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("assign first sampler");

    let err = store
        .assign_worker_pool(&node_b, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect_err("second sampler assignment should fail");

    match err {
        StoreError::InvalidInput(message) => {
            assert!(
                message.contains("sampler_aggregator assignment"),
                "unexpected error message: {message}"
            );
        }
        other => panic!("expected invalid input, got {other}"),
    }

    store
        .set_current_assignment(&node_a_uuid, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("set current sampler on node a");
    let err = store
        .set_current_assignment(&node_b_uuid, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect_err("second current sampler should fail");
    match err {
        StoreError::RetryActivation(message) => {
            assert!(
                message.contains("current sampler_aggregator"),
                "unexpected error message: {message}"
            );
        }
        other => panic!("expected a retry, got {other}"),
    }

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn cleanup_consumed_completed_batches_does_not_remove_failed_batches() {
    let (_test_guard, store) = locked_test_store().await;

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'cleanup-failed-batches',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    let task_id = insert_completed_pause_task(&store, run_id).await;

    let batch = Batch::from_iter([Point::new(vec![1.0], Vec::new(), 1.0)]);
    let latent_batch = LatentBatch::from_batch(&batch)
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
    let batch_ids = next_batch_ids(1);
    store
        .insert_batches(run_id, task_id, false, &batch_ids, &[latent_batch])
        .await
        .expect("insert batch");

    let node = unique_id("failure-worker");
    store
        .announce_node(&node, &node, &Default::default())
        .await
        .unwrap();
    store
        .set_current_assignment(&node, WorkerRole::Evaluator, run_id)
        .await
        .unwrap();
    let claim = store
        .claim_batch(run_id, &node, &unique_id("claim"))
        .await
        .unwrap()
        .unwrap();
    let outcome = store
        .fail_batch(batch_ids[0], &node, &claim.claim_token, "forced failure", 1)
        .await
        .expect("fail batch");
    assert!(
        matches!(
            outcome,
            BatchFailOutcome::PermanentlyFailed { retry_count: 1, .. }
        ),
        "batch should become permanently failed at retry limit"
    );

    let removed = store
        .cleanup_consumed_completed_batches(run_id, i64::MAX, 1024)
        .await
        .expect("cleanup completed batches");
    assert_eq!(removed, 0, "cleanup should only remove completed batches");

    let failed_count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM batches
        WHERE run_id = $1
          AND status = 'failed'
        "#,
    )
    .bind(run_id)
    .fetch_one(store.pool())
    .await
    .expect("count failed batches");
    assert_eq!(failed_count, 1, "failed batch must remain persisted");

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn expired_node_leases_clear_desired_assignments_and_refuse_new_ones() {
    let (_test_guard, store) = locked_test_store().await;
    let stale_node = unique_id("stale-sampler");
    let stale_uuid = unique_id("stale-sampler-uuid");
    let fresh_node = unique_id("fresh-sampler");
    let fresh_uuid = unique_id("fresh-sampler-uuid");

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'stale-sampler-assignment-run',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    store
        .announce_node(&stale_node, &stale_uuid, &Default::default())
        .await
        .expect("announce stale node");
    store
        .assign_worker_pool(&stale_node, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("assign stale sampler");

    // Simulate an ungraceful control/database shutdown: the row's lease expires
    // naturally, but the node process never gets to call expire_node_lease().
    sqlx::query(
        r#"
        UPDATE nodes
        SET lease_expires_at = now() - interval '1 second'
        WHERE name = $1
        "#,
    )
    .bind(&stale_node)
    .execute(store.pool())
    .await
    .expect("expire stale node without cleanup");

    store
        .announce_node(&fresh_node, &fresh_uuid, &Default::default())
        .await
        .expect("announce fresh node");
    store
        .assign_worker_pool(&fresh_node, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("fresh sampler assignment should reap stale sampler assignment first");

    let stale_assignment = store
        .get_desired_assignment(&stale_node)
        .await
        .expect("load stale desired assignment");
    assert!(
        stale_assignment.is_none(),
        "stale expired sampler assignment should be cleared"
    );

    // An orderly expiry clears the desired role at once, and the node can no
    // longer be given work.
    store
        .expire_node_lease(&fresh_uuid)
        .await
        .expect("expire node lease");
    assert!(
        store
            .get_desired_assignment(&fresh_node)
            .await
            .expect("load desired assignment after expiry")
            .is_none(),
        "desired assignment should be cleared on lease expiry"
    );
    let err = store
        .assign_worker_pool(&fresh_node, WorkerRole::Evaluator, run_id)
        .await
        .expect_err("dead node assignment should fail");
    match err {
        StoreError::NotFound(message) => {
            assert!(
                message.contains("is not live"),
                "unexpected error message: {message}"
            );
        }
        other => panic!("expected not found, got {other}"),
    }

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn assigning_new_role_replaces_existing_desired_assignment_for_node() {
    let (_test_guard, store) = locked_test_store().await;
    let node_name = unique_id("node");
    let node_uuid = unique_id("uuid");

    let run_a: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'test-run-a',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run a");

    let run_b: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'test-run-b',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run b");

    store
        .announce_node(&node_name, &node_uuid, &Default::default())
        .await
        .expect("announce node");

    store
        .assign_worker_pool(&node_name, WorkerRole::Evaluator, run_a)
        .await
        .expect("assign evaluator");
    store
        .assign_worker_pool(&node_name, WorkerRole::SamplerAggregator, run_b)
        .await
        .expect("replace desired assignment");

    let assignment = store
        .get_desired_assignment(&node_name)
        .await
        .expect("load desired assignment")
        .expect("assignment should exist");
    assert_eq!(assignment.role, WorkerRole::SamplerAggregator);
    assert_eq!(assignment.run_id, run_b);

    let desired_count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM nodes
        WHERE name = $1
          AND desired_run_id IS NOT NULL
          AND desired_role IS NOT NULL
        "#,
    )
    .bind(&node_name)
    .fetch_one(store.pool())
    .await
    .expect("count desired assignments");
    assert_eq!(
        desired_count, 1,
        "node should have exactly one desired assignment"
    );

    store
        .clear_desired_assignment(&node_name)
        .await
        .expect("clear desired assignment");
    assert!(
        store
            .get_desired_assignment(&node_name)
            .await
            .expect("load cleared assignment")
            .is_none(),
        "node desired assignment should be cleared"
    );

    store.remove_run(run_a).await.expect("cleanup run a");
    store.remove_run(run_b).await.expect("cleanup run b");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn shutdown_requests_clear_desired_assignments_and_spare_replacement_nodes() {
    let (_test_guard, store) = locked_test_store().await;
    let node_name = unique_id("shutdown-node");
    let node_uuid = unique_id("shutdown-uuid");

    let run_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO runs (
            name,
            integration_params,
            point_spec
        ) VALUES (
            'shutdown-clears-desired-run',
            '{}'::jsonb,
            '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb
        )
        RETURNING id
        "#,
    )
    .fetch_one(store.pool())
    .await
    .expect("insert run");

    store
        .announce_node(&node_name, &node_uuid, &Default::default())
        .await
        .expect("announce node");
    store
        .assign_worker_pool(&node_name, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("assign desired sampler role");
    store
        .set_current_assignment(&node_uuid, WorkerRole::SamplerAggregator, run_id)
        .await
        .expect("set current sampler role");

    store
        .request_node_shutdown(&node_name)
        .await
        .expect("request node shutdown");

    let row: (
        Option<i32>,
        Option<String>,
        Option<i32>,
        Option<String>,
        bool,
    ) = sqlx::query_as(
        r#"
        SELECT
            desired_run_id,
            desired_role,
            active_run_id,
            active_role,
            shutdown_requested_at IS NOT NULL
        FROM nodes
        WHERE name = $1
        "#,
    )
    .bind(&node_name)
    .fetch_one(store.pool())
    .await
    .expect("load node row");

    assert_eq!(row.0, None);
    assert_eq!(row.1, None);
    assert_eq!(row.2, Some(run_id));
    assert_eq!(row.3.as_deref(), Some("sampler_aggregator"));
    assert!(row.4);

    // A request aimed at an expired node must not stop the node that replaces it.
    let replacement = unique_id("shutdown-replacement-node");
    let old_uuid = unique_id("shutdown-replacement-old");
    let new_uuid = unique_id("shutdown-replacement-new");
    store
        .announce_node(&replacement, &old_uuid, &Default::default())
        .await
        .expect("announce old node");
    store
        .request_node_shutdown(&replacement)
        .await
        .expect("request old node shutdown");
    store
        .expire_node_lease(&old_uuid)
        .await
        .expect("expire old node");
    store
        .announce_node(&replacement, &new_uuid, &Default::default())
        .await
        .expect("announce replacement node");
    assert!(
        !store
            .node_control_state(&replacement, &new_uuid)
            .await
            .expect("consume replacement shutdown request")
            .0
    );

    // Stopping everything reaches every live node and drops all desired roles.
    let evaluator = unique_id("shutdown-all-evaluator");
    store
        .announce_node(&evaluator, &evaluator, &Default::default())
        .await
        .expect("announce evaluator node");
    store
        .assign_worker_pool(&evaluator, WorkerRole::Evaluator, run_id)
        .await
        .expect("assign desired evaluator");
    let shutdown_targets: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes WHERE lease_expires_at > now() OR resume_requested",
    )
    .fetch_one(store.pool())
    .await
    .expect("count live and retained shutdown targets");
    let rows_updated = store
        .request_all_nodes_shutdown()
        .await
        .expect("request all node shutdown");
    assert_eq!(rows_updated, shutdown_targets as u64);
    let desired_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes WHERE name = ANY($1) AND (desired_run_id IS NOT NULL OR pool_run_id IS NOT NULL)",
    )
    .bind(&[node_name.clone(), evaluator.clone()])
    .fetch_one(store.pool())
    .await
    .expect("count desired assignments");
    assert_eq!(desired_count, 0);

    store.remove_run(run_id).await.expect("cleanup run");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn prefetch_can_claim_fresh_work_while_a_peer_is_idle() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, active, ids) = reliability_fixture(&store, 3).await;
    let idle = unique_id("idle-peer");
    store
        .announce_node(&idle, &idle, &Default::default())
        .await
        .unwrap();
    store
        .set_current_assignment(&idle, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    // Keep rows fresh independently of test execution time.
    sqlx::query("UPDATE batches SET created_at=now()+interval '1 hour' WHERE run_id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    let mut claimed = Vec::new();
    for node in [&active, &active, &idle] {
        let claim = store
            .claim_batch(run, node, &unique_id("claim"))
            .await
            .unwrap()
            .expect("available work must not wait for a peer to claim its first batch");
        claimed.push(claim.batch_id);
    }
    assert_eq!(claimed, ids);
    assert!(
        store
            .claim_batch(run, &active, &unique_id("claim"))
            .await
            .unwrap()
            .is_none()
    );
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn sampler_assignment_reserves_extra_connections_until_the_old_role_stops() {
    use gammaboard::core::{AssignmentTarget, NodeAssignmentUpdate};
    let (_guard, store) = locked_test_store().await;
    let capacity: i64 = sqlx::query_scalar(
        "SELECT (current_setting('max_connections')::bigint -
            current_setting('superuser_reserved_connections')::bigint -
            COALESCE(current_setting('reserved_connections',true)::bigint,0) - 16) / 4",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    let launch = store
        .reserve_worker_launch(
            "external",
            vec![serde_json::json!({
                "count": capacity, "name_prefix": unique_id("pool-budget")
            })],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let name: String = sqlx::query_scalar(
        "SELECT name FROM nodes WHERE launch_request_id=$1 ORDER BY name LIMIT 1",
    )
    .bind(launch)
    .fetch_one(store.pool())
    .await
    .unwrap();
    store
        .announce_node(&name, &name, &Default::default())
        .await
        .unwrap();
    let run: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('pool-budget','{}','{\"rectangular\":{\"continuous_dims\":0,\"discrete_cardinalities\":[]}}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    let sampler = AssignmentTarget {
        role: WorkerRole::SamplerAggregator,
        run_id: run,
    };
    // Both operator assignment and controller placement must roll back when
    // the additional sampler connections would spend the launch reservations.
    assert!(
        store
            .assign_worker_pool(&name, WorkerRole::SamplerAggregator, run)
            .await
            .unwrap_err()
            .to_string()
            .contains("connection budget exceeded")
    );
    assert!(
        store
            .update_desired_assignments(&[NodeAssignmentUpdate {
                node_uuid: name.clone(),
                expected: None,
                desired: Some(sampler),
            }])
            .await
            .unwrap_err()
            .to_string()
            .contains("connection budget exceeded")
    );
    assert!(store.get_desired_assignment(&name).await.unwrap().is_none());
    store
        .assign_worker_pool(&name, WorkerRole::Evaluator, run)
        .await
        .unwrap();

    // Releasing one four-connection reservation makes room for the sampler's
    // four extra connections without reducing the evaluator fleet allowance.
    sqlx::query("DELETE FROM nodes WHERE name=(SELECT name FROM nodes WHERE launch_request_id=$1 AND name<>$2 LIMIT 1)")
        .bind(launch).bind(&name).execute(store.pool()).await.unwrap();
    store
        .assign_worker_pool(&name, WorkerRole::SamplerAggregator, run)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET active_run_id=$2,active_role='sampler_aggregator' WHERE name=$1")
        .bind(&name)
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    store
        .assign_worker_pool(&name, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    assert!(
        store
            .reserve_worker_launch(
                "external",
                vec![serde_json::json!({"count":1})],
                serde_json::json!({})
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("connection budget exceeded"),
        "the old sampler still owns its role pool during reassignment"
    );
    sqlx::query("UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE name=$1")
        .bind(&name)
        .execute(store.pool())
        .await
        .unwrap();
    store
        .reserve_worker_launch(
            "external",
            vec![serde_json::json!({"count":1})],
            serde_json::json!({}),
        )
        .await
        .expect("sampler shutdown releases the extra reservation");
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn expired_launch_history_does_not_reserve_connections_or_require_simultaneous_leases() {
    let (_guard, store) = locked_test_store().await;
    let capacity: i64 = sqlx::query_scalar(
        "SELECT (current_setting('max_connections')::bigint -
            current_setting('superuser_reserved_connections')::bigint -
            COALESCE(current_setting('reserved_connections',true)::bigint,0) - 16) / 4",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    let prefix = unique_id("expired-launch");
    let old = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({
                "count":capacity,"name_prefix":prefix,
            })],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    // Every worker connected and exited before the launch's final status was
    // recorded. Together these used to consume the entire admission budget.
    sqlx::query("UPDATE node_launch_requests SET state='starting',started_count=requested_count WHERE id=$1")
        .bind(old).execute(store.pool()).await.unwrap();
    sqlx::query("UPDATE nodes SET uuid=name,last_seen=now(),lease_expires_at=now()-interval '1 second' WHERE launch_request_id=$1")
        .bind(old).execute(store.pool()).await.unwrap();
    let new = store
        .reserve_worker_launch(
            "external",
            vec![serde_json::json!({
                "count":capacity,"name_prefix":prefix,
            })],
            serde_json::json!({}),
        )
        .await
        .expect(
            "expired workers must not consume admission capacity before request reconciliation",
        );
    let next_name: String = sqlx::query_scalar(
        "SELECT name FROM nodes WHERE launch_request_id=$1 ORDER BY name LIMIT 1",
    )
    .bind(new)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(
        next_name
            .strip_prefix(&format!("{prefix}-"))
            .unwrap()
            .parse::<i64>()
            .unwrap()
            > capacity,
        "new launches preserve historical names rather than reusing them"
    );
    assert!(
        store
            .reserve_worker_launch(
                "local",
                vec![serde_json::json!({
                    "count":1,"name_prefix":prefix,
                })],
                serde_json::json!({})
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("awaiting registration"),
        "unannounced external workers must still reserve capacity"
    );
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == old).unwrap().state,
        "fulfilled"
    );
    assert_eq!(
        requests.iter().find(|r| r.id == new).unwrap().state,
        "pending"
    );
    // One worker in a partially started group connected and then stopped;
    // release just its reservation while keeping the other workers reserved.
    sqlx::query("UPDATE node_launch_requests SET state='starting',started_count=requested_count WHERE id=$1")
        .bind(new).execute(store.pool()).await.unwrap();
    sqlx::query("UPDATE nodes SET uuid=name,last_seen=now() WHERE name=$1")
        .bind(&next_name)
        .execute(store.pool())
        .await
        .unwrap();
    let partial = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({
                "count":1,"name_prefix":prefix,
            })],
            serde_json::json!({}),
        )
        .await
        .expect("an expired, already connected worker is no longer a reservation");
    let ids = [old, new, partial];
    sqlx::query("DELETE FROM nodes WHERE launch_request_id=ANY($1)")
        .bind(ids.as_slice())
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM node_launch_requests WHERE id=ANY($1)")
        .bind(ids.as_slice())
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn resumed_worker_requires_a_new_registration_before_its_launch_is_fulfilled() {
    let (_guard, store) = locked_test_store().await;
    let prefix = unique_id("resume-registration");
    let old = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({"count":1,"name_prefix":prefix})],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let name = format!("{prefix}-1");
    store
        .announce_node(&name, &unique_id("old-process"), &Default::default())
        .await
        .unwrap();
    sqlx::query("UPDATE node_launch_requests SET state='fulfilled',started_count=1 WHERE id=$1")
        .bind(old)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET resume_requested=true,lease_expires_at=now()-interval '1 second' WHERE name=$1")
        .bind(&name).execute(store.pool()).await.unwrap();
    assert_eq!(store.restore_saved_workers(true).await.unwrap().len(), 1);
    let new: i64 = sqlx::query_scalar("SELECT launch_request_id FROM nodes WHERE name=$1")
        .bind(&name)
        .fetch_one(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE node_launch_requests SET state='starting',started_count=1 WHERE id=$1")
        .bind(new)
        .execute(store.pool())
        .await
        .unwrap();
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == new).unwrap().state,
        "starting",
        "the old process's heartbeat must not fulfill the replacement launch"
    );
    store
        .announce_node(
            &name,
            &unique_id("replacement-process"),
            &Default::default(),
        )
        .await
        .unwrap();
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == new).unwrap().state,
        "fulfilled"
    );
    sqlx::query("DELETE FROM nodes WHERE name=$1")
        .bind(&name)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM node_launch_requests WHERE id=ANY($1)")
        .bind([old, new].as_slice())
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn launch_history_preserves_outstanding_requests_and_worker_identity() {
    let (_test_guard, store) = locked_test_store().await;
    let prefix = unique_id("launch-history");
    let request_id = store
        .reserve_worker_launch(
            "external",
            vec![serde_json::json!({
                "count": 1, "name_prefix": prefix,
            })],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let name = format!("{prefix}-1");
    let claim = store
        .claim_external_launch("history-test", Some(request_id))
        .await
        .unwrap()
        .unwrap();
    let token = claim["lease_token"].as_str().unwrap();
    store
        .update_external_worker(request_id, token, &name, "submitting", None, None)
        .await
        .unwrap();
    store
        .update_external_worker(request_id, token, &name, "submitted", Some("123"), None)
        .await
        .unwrap();
    // Submission alone does not fulfill a request.
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == request_id).unwrap().state,
        "starting"
    );
    store
        .announce_node(&name, &unique_id("launch-worker"), &Default::default())
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM node_launch_requests WHERE id=$1")
        .bind(request_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(
        state, "fulfilled",
        "success is recorded without polling the request list"
    );
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == request_id).unwrap().state,
        "fulfilled"
    );
    store.save_workers_for_restart().await.unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 minute' WHERE name=$1")
        .bind(&name)
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(store.restore_saved_workers(true).await.unwrap().len(), 1);
    let replacement: i64 = sqlx::query_scalar("SELECT launch_request_id FROM nodes WHERE name=$1")
        .bind(&name)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_ne!(replacement, request_id);
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == request_id).unwrap().state,
        "fulfilled",
        "worker shutdown does not change the historical launch outcome"
    );
    let node_count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE name=$1")
        .bind(&name)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(node_count, 1);
    // A replacement's live lease cannot fulfill an earlier, incomplete attempt.
    sqlx::query("UPDATE external_worker_launches SET state='submitted' WHERE request_id=$1")
        .bind(request_id)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE node_launch_requests SET state='starting' WHERE id=$1")
        .bind(request_id)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=now()+interval '1 minute' WHERE name=$1")
        .bind(&name)
        .execute(store.pool())
        .await
        .unwrap();
    let history_ids: Vec<i64> = sqlx::query_scalar("INSERT INTO node_launch_requests (state,backend,requested_count) SELECT 'fulfilled','external',1 FROM generate_series(1,101) RETURNING id")
        .fetch_all(store.pool()).await.unwrap();
    let requests = store.list_node_launch_requests().await.unwrap();
    assert_eq!(
        requests.iter().find(|r| r.id == request_id).unwrap().state,
        "starting"
    );
    assert_eq!(
        requests.iter().find(|r| r.id == replacement).unwrap().state,
        "pending"
    );
    assert_eq!(
        requests.iter().filter(|r| r.state == "fulfilled").count(),
        100
    );
    sqlx::query("DELETE FROM nodes WHERE name=$1")
        .bind(name)
        .execute(store.pool())
        .await
        .unwrap();
    let mut ids = history_ids;
    ids.extend([request_id, replacement]);
    sqlx::query("DELETE FROM node_launch_requests WHERE id=ANY($1)")
        .bind(ids)
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn completed_cleanup_preserves_committed_checkpoint_work() {
    let (_guard, store) = locked_test_store().await;
    let run: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('checkpoint-cleanup','{}','{\"rectangular\":{\"continuous_dims\":1,\"discrete_cardinalities\":[]}}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    let task = insert_completed_pause_task(&store, run).await;
    let batch = Batch::from_iter([Point::new(vec![1.0], vec![], 1.0)]);
    let ids = next_batch_ids(5);
    store
        .insert_batches(
            run,
            task,
            false,
            &ids,
            &vec![
                LatentBatch::from_batch(&batch)
                    .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
                5
            ],
        )
        .await
        .unwrap();
    sqlx::query("UPDATE batches SET status='completed' WHERE run_id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 100)
            .await
            .unwrap(),
        0,
        "without a checkpoint every result must remain replayable"
    );
    sqlx::query(
        "INSERT INTO run_sampler_checkpoints (run_id,task_id,sampler_checkpoint) VALUES ($1,$2,$3)",
    )
    .bind(run)
    .bind(task)
    .bind(serde_json::json!({"queue":{"last_completed_batch_id":ids[0],"last_produced_batch_id":ids[2]}}))
    .execute(store.pool())
    .await
    .unwrap();
    // Consumed work before the cursor and discarded work after the produced
    // boundary go, oldest first and at most `limit` per call.
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 2)
            .await
            .unwrap(),
        2
    );
    let remaining: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM batches WHERE run_id=$1 ORDER BY id")
            .bind(run)
            .fetch_all(store.pool())
            .await
            .unwrap();
    assert_eq!(remaining, [ids[1], ids[2], ids[4]]);
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 100)
            .await
            .unwrap(),
        1
    );
    let mut tx = store.pool().begin().await.unwrap();
    sqlx::query("UPDATE run_sampler_checkpoints SET sampler_checkpoint=$2 WHERE run_id=$1")
        .bind(run)
        .bind(serde_json::json!({"queue":{"last_completed_batch_id":ids[1],"last_produced_batch_id":ids[2]}}))
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 100)
            .await
            .unwrap(),
        0,
        "an in-flight checkpoint must not authorize cleanup"
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 100)
            .await
            .unwrap(),
        0,
        "a failed checkpoint must not authorize cleanup"
    );
    sqlx::query("UPDATE run_sampler_checkpoints SET sampler_checkpoint=$2 WHERE run_id=$1")
        .bind(run)
        .bind(serde_json::json!({"queue":{"last_completed_batch_id":ids[1],"last_produced_batch_id":ids[2]}}))
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .cleanup_consumed_completed_batches(run, ids[4], 100)
            .await
            .unwrap(),
        1
    );
    let remaining: Vec<i64> = sqlx::query_scalar("SELECT id FROM batches WHERE run_id=$1")
        .bind(run)
        .fetch_all(store.pool())
        .await
        .unwrap();
    assert_eq!(remaining, vec![ids[2]]);
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn checkpoint_and_stage_publish_atomically() {
    use gammaboard::core::{AggregationStore, RunStageSnapshot, SamplerAggregatorCheckpoint};
    use gammaboard::evaluation::AccumulatorState;
    use gammaboard::sampling::SavedSampler;
    use serde_json::json;

    let (_guard, store) = locked_test_store().await;
    let run: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('checkpoint-atomic','{}','{\"rectangular\":{\"continuous_dims\":1,\"discrete_cardinalities\":[]}}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    let task = insert_completed_pause_task(&store, run).await;
    sqlx::query("UPDATE run_tasks SET state='active' WHERE id=$1")
        .bind(task)
        .execute(store.pool())
        .await
        .unwrap();
    let sampler = SavedSampler {
        version: gammaboard::compatibility::MODEL_VERSION,
        config: gammaboard::core::SamplingConfig {
            stratification: None,
            sampler: gammaboard::core::SamplerConfig::NaiveMonteCarlo {
                params: Default::default(),
            },
            materializer: None,
            transforms: None,
        },
        state: json!({}),
    };
    let observable = AccumulatorState::from_config(&gammaboard::AccumulatorConfig::scalar());
    // A current-format checkpoint at the empty initial boundary.
    let saved = json!({
        "format_version":gammaboard::compatibility::MODEL_VERSION, "performance_generation":0, "completed_samples":0, "task_id":task, "output_snapshot_id":null, "batches_completed":0,
        "sampler_snapshot":sampler, "observable_state":observable,
        "runtime_state":{
            "produced_batches_total":0, "produced_samples_total":0,
            "ingested_batches_total":0, "ingested_samples_total":0,
            "sampler_uptime_ms_accumulated":10.0, "accumulator_checkpoint_state":"NeedsInitialRoundTrip"
        },
        "queue":{"last_completed_batch_id":null,"last_produced_batch_id":null,"batch_size_current":128}
    });
    sqlx::query(
        "INSERT INTO run_sampler_checkpoints (run_id,task_id,sampler_checkpoint) VALUES ($1,$2,$3)",
    )
    .bind(run)
    .bind(task)
    .bind(saved)
    .execute(store.pool())
    .await
    .unwrap();
    let mut checkpoint: SamplerAggregatorCheckpoint =
        store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    let mut stale_checkpoint = checkpoint.clone();
    stale_checkpoint.completed_samples += 1;
    let conflict = store
        .restore_sampler_checkpoint(run, &stale_checkpoint)
        .await
        .expect_err("stale checkpoint must not restore");
    assert!(
        conflict.is_retry_activation(),
        "stale checkpoint should request fresh runtime activation: {conflict}"
    );
    store
        .restore_sampler_checkpoint(run, &checkpoint)
        .await
        .expect("checkpoint remains restorable");
    checkpoint.performance_generation =
        sqlx::query_scalar("SELECT performance_generation FROM run_tasks WHERE id=$1")
            .bind(task)
            .fetch_one(store.pool())
            .await
            .unwrap();
    let compact = serde_json::to_value(&checkpoint).unwrap();
    assert_eq!(compact["runtime_state"].as_object().unwrap().len(), 6);
    assert_eq!(compact["batches_completed"], 0);
    let stage = RunStageSnapshot {
        id: None,
        run_id: run,
        task_id: Some(task),
        name: "saved".into(),
        sequence_nr: Some(0),
        queue_empty: true,
        sampler_snapshot: Some(sampler),
        observable_state: Some(observable),
        evaluator: None,
        batch_transforms: vec![],
    };
    store
        .save_sampler_checkpoint(run, &checkpoint, Some(&stage))
        .await
        .unwrap();
    let before = store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    // Fail after the stage INSERT, inside the checkpoint transaction.
    let constraint = format!("reject_test_checkpoint_{run}");
    sqlx::query(&format!("ALTER TABLE run_sampler_checkpoints ADD CONSTRAINT {constraint} CHECK (run_id <> {run} OR (sampler_checkpoint->>'completed_samples')::bigint < 1000)"))
        .execute(store.pool()).await.unwrap();
    checkpoint.completed_samples = 1000;
    assert!(
        store
            .save_sampler_checkpoint(run, &checkpoint, Some(&stage))
            .await
            .is_err()
    );
    sqlx::query(&format!(
        "ALTER TABLE run_sampler_checkpoints DROP CONSTRAINT {constraint}"
    ))
    .execute(store.pool())
    .await
    .unwrap();
    let stages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM run_stage_snapshots WHERE run_id=$1")
            .bind(run)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(
        stages, 1,
        "failed save cannot leave an orphan stage snapshot"
    );
    let after = store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    let status = store.checkpoint_status(run).await.unwrap();
    assert_eq!(status["saved_samples"], 0);
    // A mismatched embedded task must fail instead of silently changing recovery identity.
    sqlx::query("UPDATE run_sampler_checkpoints SET sampler_checkpoint=jsonb_set(sampler_checkpoint,'{task_id}','-1') WHERE run_id=$1")
        .bind(run).execute(store.pool()).await.unwrap();
    assert!(store.load_sampler_checkpoint(run).await.is_err());
    store.remove_run(run).await.unwrap();
}

// Regression fixtures for task isolation and evaluator persistence failures.
async fn reliability_fixture(store: &PgStore, count: usize) -> (i32, i64, String, Vec<i64>) {
    let run: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('queue-reliability','{}','{\"rectangular\":{\"continuous_dims\":1,\"discrete_cardinalities\":[]}}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    let task: RunTaskSpec = serde_json::from_value(serde_json::json!({
        "kind":"sample", "stop_condition":{"max_samples":100},
        "evaluator":{"config":{"kind":"unit"}},
        "sampler":{"config":{"kind":"naive_monte_carlo"}}
    }))
    .unwrap();
    let task_id = store
        .append_run_tasks(
            run,
            &[RunTaskInput {
                name: Some("sample".into()),
                task,
            }],
        )
        .await
        .unwrap()[0]
        .id;
    store.activate_next_run_task(run).await.unwrap();
    let node = unique_id("reliability-node");
    store
        .announce_node(&node, &node, &Default::default())
        .await
        .unwrap();
    store
        .set_current_assignment(&node, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    let batch = Batch::from_iter([Point::new(vec![0.5], Vec::new(), 1.0)]);
    let ids = next_batch_ids(count);
    store
        .insert_batches(
            run,
            task_id,
            false,
            &ids,
            &vec![
                LatentBatch::from_batch(&batch)
                    .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
                count
            ],
        )
        .await
        .unwrap();
    (run, task_id, node, ids)
}

fn empty_batch_result() -> gammaboard::evaluation::BatchResult {
    gammaboard::evaluation::BatchResult::new(
        None,
        gammaboard::evaluation::AccumulatorState::Empty(Default::default()),
    )
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn telemetry_does_not_lock_progress_and_still_cascades() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, _) = reliability_fixture(&store, 0).await;
    sqlx::query("INSERT INTO run_telemetry_workers (run_id,worker_id) VALUES ($1,$2)")
        .bind(run)
        .bind(&node)
        .execute(store.pool())
        .await
        .unwrap();
    let mut writer = store.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM runs WHERE id=$1 FOR UPDATE")
        .bind(run)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let tables = [
        "evaluator_performance_latest",
        "sampler_aggregator_performance_latest",
    ];
    tokio::time::timeout(Duration::from_secs(2), async {
        for table in tables {
            sqlx::query(&format!(
                "WITH owner AS (INSERT INTO run_telemetry_workers VALUES ($1,$2) ON CONFLICT DO NOTHING)
                 INSERT INTO {table} (id,run_id,worker_id) VALUES (0,$1,$2)"
            ))
            .bind(run)
            .bind(&node)
            .execute(store.pool())
            .await
            .unwrap();
        }
    })
    .await
    .expect("telemetry must not lock the mutable run row");
    writer.rollback().await.unwrap();
    store.expire_node_lease(&node).await.unwrap();
    store.remove_run(run).await.unwrap();
    for table in tables
        .into_iter()
        .chain(["run_telemetry_workers", "task_worker_cpu_time"])
    {
        let (column, id) = if table == "task_worker_cpu_time" {
            ("task_id", task)
        } else {
            ("run_id", i64::from(run))
        };
        let remaining: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE {column}=$1"))
                .bind(id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(remaining, 0, "run deletion must cascade through {table}");
    }
    assert!(
        sqlx::query("INSERT INTO evaluator_performance_latest (run_id,worker_id) VALUES ($1,$2)")
            .bind(run)
            .bind(&node)
            .execute(store.pool())
            .await
            .is_err(),
        "missing runs must still be rejected"
    );
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn idle_evaluator_publishes_current_task_without_receiving_work() {
    use gammaboard::core::EvaluatorConfig;
    use gammaboard::runners::{EvaluatorRunner, EvaluatorRunnerParams};
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, _) = reliability_fixture(&store, 0).await;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut runner = EvaluatorRunner::new(
        store.clone(),
        run,
        &node,
        &node,
        EvaluatorConfig::Unit {
            params: Default::default(),
        },
        Box::new(CountingEvaluator(calls.clone())),
        gammaboard::Domain::rectangular(1, 0),
        EvaluatorRunnerParams {
            performance_snapshot_interval_ms: 0,
        },
        3,
    );
    // Reports publish in the background; tick until this task's report lands.
    macro_rules! published {
        ($task:expr) => {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    runner.tick().await.unwrap();
                    let snapshot = gammaboard::api::performance::snapshot(&store, run)
                        .await
                        .unwrap();
                    if let Some(metrics) = snapshot
                        .evaluators
                        .first()
                        .map(|e| e["metrics"].clone())
                        .filter(|m| {
                            m["task_id"].as_str().and_then(|id| id.parse().ok()) == Some($task)
                        })
                    {
                        break metrics;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the evaluator publishes its current task")
        };
    }
    let metrics = &published!(task);
    assert_eq!(metrics["task_id"], task.to_string());
    assert_eq!(metrics["samples_evaluated"], 0);
    assert_eq!(metrics["busy"]["compute_seconds"], 0.0);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    store.complete_run_task(task).await.unwrap();
    let config = store.load_run_task(task).await.unwrap().unwrap().task;
    let next = store
        .append_run_tasks(
            run,
            &[RunTaskInput {
                name: Some("next".into()),
                task: config,
            }],
        )
        .await
        .unwrap()[0]
        .id;
    store.activate_next_run_task(run).await.unwrap();
    let second = published!(next);
    assert_ne!(second["epoch"], metrics["epoch"]);
    // Exercise the idle backoff, then ensure a newly populated queue is served.
    for _ in 0..20 {
        runner.tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let batch = Batch::from_iter([Point::new(vec![0.5], Vec::new(), 1.0)]);
    let ids = next_batch_ids(8);
    store
        .insert_batches(
            run,
            next,
            false,
            &ids,
            &vec![
                LatentBatch::from_batch(&batch)
                    .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
                8
            ],
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            runner.tick().await.unwrap();
            let completed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM batches WHERE run_id=$1 AND status='completed'",
            )
            .bind(run)
            .fetch_one(store.pool())
            .await
            .unwrap();
            if completed == 8 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle backoff must not strand newly queued batches");
    runner.stop().await.unwrap();
    store.expire_node_lease(&node).await.unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn node_control_state_reads_shutdown_by_uuid_and_desired_role_by_name() {
    use gammaboard::core::AssignmentTarget;
    let (_guard, store) = locked_test_store().await;
    let (run, _task, node, _ids) = reliability_fixture(&store, 1).await;
    assert_eq!(
        store.node_control_state(&node, &node).await.unwrap(),
        (false, None)
    );
    store
        .assign_worker_pool(&node, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    let evaluator = Some(AssignmentTarget {
        role: WorkerRole::Evaluator,
        run_id: run,
    });
    assert_eq!(
        store.node_control_state(&node, &node).await.unwrap(),
        (false, evaluator)
    );
    // The desired role belongs to the name; a stale process with another uuid
    // still reads it, as the separate lookup by name did.
    assert_eq!(
        store.node_control_state(&node, "other-uuid").await.unwrap(),
        (false, evaluator)
    );

    store.request_node_shutdown(&node).await.unwrap();
    assert_eq!(
        store.node_control_state(&node, &node).await.unwrap(),
        (true, None),
        "a shutdown request also drops the desired role"
    );
    assert_eq!(
        store.node_control_state(&node, "other-uuid").await.unwrap(),
        (false, None),
        "a request aimed at one process must not stop another under that name"
    );
    assert_eq!(
        store
            .node_control_state("missing-node", "missing-uuid")
            .await
            .unwrap(),
        (false, None)
    );
    store.expire_node_lease(&node).await.unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn failed_task_sweep_discards_only_open_batches_of_failed_tasks() {
    let (_guard, store) = locked_test_store().await;
    let (failed_run, failed_task, failed_node, failed_ids) = reliability_fixture(&store, 3).await;
    let (live_run, _live_task, live_node, live_ids) = reliability_fixture(&store, 2).await;
    // One batch already failed for good: its inputs stay for diagnosis.
    sqlx::query("UPDATE batches SET status='failed', last_error='kept' WHERE id=$1")
        .bind(failed_ids[0])
        .execute(store.pool())
        .await
        .unwrap();
    // A task failure committed, but its queue was never discarded (a crash
    // between the two).
    sqlx::query("UPDATE run_tasks SET state='failed' WHERE id=$1")
        .bind(failed_task)
        .execute(store.pool())
        .await
        .unwrap();

    assert!(store.discard_failed_task_queues().await.unwrap() >= 2);
    let remaining = |ids: Vec<i64>| {
        let pool = store.pool().clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM batches WHERE id = ANY($1) ORDER BY id",
            )
            .bind(ids)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(remaining(failed_ids.clone()).await, ["failed"]);
    assert_eq!(remaining(live_ids.clone()).await, ["pending", "pending"]);

    for (run, node) in [(failed_run, failed_node), (live_run, live_node)] {
        store.expire_node_lease(&node).await.unwrap();
        store.remove_run(run).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn shutdown_deadline_includes_the_initial_database_update() {
    let (_guard, store) = locked_test_store().await;
    let node = unique_id("shutdown-lock");
    store
        .announce_node(&node, &node, &Default::default())
        .await
        .unwrap();
    let mut writer = store.pool().begin().await.unwrap();
    sqlx::query("SELECT name FROM nodes WHERE name=$1 FOR UPDATE")
        .bind(&node)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        gammaboard::api::nodes::stop_workers_for_restart(
            &store,
            gammaboard::api::nodes::GracefulNodeShutdownParams {
                sampler_drain_timeout_seconds: 1,
                node_stop_timeout_seconds: 0,
                poll_interval_ms: 10,
            },
        ),
    )
    .await
    .expect("outer shutdown deadline must bound blocked SQL");
    // Drain and stop deadlines plus the 5 s grace for the wait loop's last poll.
    assert!(result.unwrap_err().to_string().contains("exceeded 6s"));
    writer.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn leader_lookup_tracks_lease_expiry_and_worker_replacement() {
    let (_guard, store) = locked_test_store().await;
    store
        .announce_node("a", "a1", &Default::default())
        .await
        .unwrap();
    store
        .announce_node("b", "b1", &Default::default())
        .await
        .unwrap();
    assert!(store.is_task_control_leader("a", "a1").await.unwrap());
    assert!(!store.is_task_control_leader("b", "b1").await.unwrap());
    store.expire_node_lease("a1").await.unwrap();
    assert!(store.is_task_control_leader("b", "b1").await.unwrap());
    store
        .announce_node("a", "a2", &Default::default())
        .await
        .unwrap();
    assert!(!store.is_task_control_leader("a", "a1").await.unwrap());
    assert!(store.is_task_control_leader("a", "a2").await.unwrap());
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn campaign_stall_checkpoint_jsonb_number_roundtrip_preserves_recovery() {
    use gammaboard::core::{AggregationStore, SamplerAggregatorCheckpoint};
    use gammaboard::evaluation::AccumulatorState;
    use gammaboard::sampling::SavedSampler;
    use serde_json::{Value, json};

    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 2).await;
    for _ in 0..2 {
        let token = unique_id("checkpoint-claim");
        let batch = store
            .claim_batch(run, &node, &token)
            .await
            .unwrap()
            .unwrap();
        store
            .submit_batch_results(batch.batch_id, &node, &token, &empty_batch_result(), 1.0)
            .await
            .unwrap();
    }
    // The actual Jacobian that prevented campaign 55's GL00 sampler from restarting.
    let mut point = Point::new(vec![0.5], vec![], 1.0);
    point.add_weight_factor(
        "gammaloop_parameterization_jacobian",
        7.553_746_958_286_027e18,
    );
    let AccumulatorState::Vector(mut observable) =
        AccumulatorState::from_config(&gammaboard::AccumulatorConfig::scalar())
    else {
        unreachable!()
    };
    observable.ingest_vector(&[1.0], &point).unwrap();
    let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(json!({
        "format_version":gammaboard::compatibility::MODEL_VERSION, "performance_generation": 0, "completed_samples": 1, "task_id": task, "output_snapshot_id": null, "batches_completed": 1,
        "sampler_snapshot": SavedSampler { version: gammaboard::compatibility::MODEL_VERSION, config: gammaboard::core::SamplingConfig {
stratification: None, sampler: gammaboard::core::SamplerConfig::NaiveMonteCarlo { params: Default::default() }, materializer: None, transforms: None }, state: json!({"seed": 1}) },
        "observable_state": AccumulatorState::Vector(observable),
        "runtime_state": {
            "produced_batches_total": 3, "produced_samples_total": 3,
            "ingested_batches_total": 1, "ingested_samples_total": 1,
            "sampler_uptime_ms_accumulated": 10.0, "accumulator_checkpoint_state": "Ready"
        },
        "queue": {"last_completed_batch_id": ids[0] - 1, "last_produced_batch_id": ids[1], "batch_size_current": 1}
    })).unwrap();
    store
        .save_sampler_checkpoint(run, &checkpoint, None)
        .await
        .unwrap();
    let loaded = store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    let raw: Value = sqlx::query_scalar(
        "SELECT sampler_checkpoint FROM run_sampler_checkpoints WHERE run_id=$1",
    )
    .bind(run)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_ne!(
        raw,
        serde_json::to_value(&loaded).unwrap(),
        "fixture must reproduce the JSONB integer/f64 mismatch"
    );
    store
        .restore_sampler_checkpoint(run, &loaded)
        .await
        .expect("unchanged checkpoint must restore despite JSON number representation");
    let restored = store.get_run_progress(run).await.unwrap().unwrap();
    assert_eq!(
        (restored.nr_produced_samples, restored.nr_completed_samples),
        (3, 1)
    );
    let retained = store
        .fetch_completed_batches(run, task, 10, true, None)
        .await
        .unwrap();
    assert_eq!(
        retained
            .iter()
            .map(|batch| batch.batch_id)
            .collect::<Vec<_>>(),
        ids
    );

    // The fix must retain protection against both progress and sampler-state changes.
    let mut changed = loaded.clone();
    changed.completed_samples += 1;
    assert!(
        store
            .restore_sampler_checkpoint(run, &changed)
            .await
            .unwrap_err()
            .is_retry_activation()
    );
    let mut changed = loaded.clone();
    changed.performance_generation = store
        .load_run_task(task)
        .await
        .unwrap()
        .unwrap()
        .performance_generation;
    changed.sampler_snapshot = SavedSampler {
        version: gammaboard::compatibility::MODEL_VERSION,
        config: gammaboard::core::SamplingConfig {
            stratification: None,
            sampler: gammaboard::core::SamplerConfig::NaiveMonteCarlo {
                params: Default::default(),
            },
            materializer: None,
            transforms: None,
        },
        state: json!({"seed": 2}),
    };
    store
        .save_sampler_checkpoint(run, &changed, None)
        .await
        .unwrap();
    assert!(
        store
            .restore_sampler_checkpoint(run, &loaded)
            .await
            .unwrap_err()
            .is_retry_activation()
    );
    store.expire_node_lease(&node).await.unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn campaign_stall_lifecycle_counts_only_live_worker_assignments() {
    use gammaboard::stores::RunLifecycleState;

    let (_guard, store) = locked_test_store().await;
    let parent: i32 = sqlx::query_scalar("INSERT INTO runs (name,integration_params,point_spec) VALUES ('lease-parent','{\"run_kind\":\"integration_campaign\"}','{}') RETURNING id")
        .fetch_one(store.pool()).await.unwrap();
    let mut children = Vec::new();
    let mut nodes = Vec::new();
    for index in 0..2 {
        let child: i32 = sqlx::query_scalar("INSERT INTO runs (name,parent_run_id,integration_params,point_spec) VALUES ($1,$2,'{}','{}') RETURNING id")
            .bind(format!("lease-child-{index}")).bind(parent).fetch_one(store.pool()).await.unwrap();
        let node = unique_id("lease-node");
        store
            .announce_node(&node, &node, &Default::default())
            .await
            .unwrap();
        sqlx::query("UPDATE nodes SET desired_run_id=$2,desired_role='evaluator',active_run_id=$2,active_role='evaluator',lease_expires_at=now()+interval '1 hour' WHERE name=$1")
            .bind(&node).bind(child).execute(store.pool()).await.unwrap();
        children.push(child);
        nodes.push(node);
    }
    // An expired worker retains both desired and active columns after an unclean exit.
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 second' WHERE name=$1")
        .bind(&nodes[0])
        .execute(store.pool())
        .await
        .unwrap();
    let stale = store.get_run_progress(children[0]).await.unwrap().unwrap();
    assert_eq!(stale.desired_assignment_count, 0);
    assert_eq!(stale.active_worker_count, 0);
    assert_eq!(stale.lifecycle_state, RunLifecycleState::Paused);
    let live = store.get_run_progress(children[1]).await.unwrap().unwrap();
    assert_eq!(
        (live.desired_assignment_count, live.active_worker_count),
        (1, 1)
    );
    assert_eq!(live.lifecycle_state, RunLifecycleState::Running);
    assert_eq!(
        store
            .get_run_progress(parent)
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        RunLifecycleState::Running
    );

    // A live draining worker is still pausing; expiry removes it from that count too.
    sqlx::query("UPDATE nodes SET desired_run_id=NULL,desired_role=NULL WHERE name=$1")
        .bind(&nodes[1])
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .get_run_progress(parent)
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        RunLifecycleState::Pausing
    );
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 second' WHERE name=$1")
        .bind(&nodes[1])
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .get_run_progress(parent)
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        RunLifecycleState::Paused
    );
    let listed = store.get_runs_page(500, 0, true).await.unwrap();
    assert!(
        listed
            .iter()
            .filter(|run| run.run_id == parent || children.contains(&run.run_id))
            .all(|run| run.lifecycle_state == RunLifecycleState::Paused)
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE name=ANY($1)")
        .bind(&nodes)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(stored, 2, "lifecycle reads must preserve worker history");
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn completed_fetch_and_counts_isolate_tasks_before_ordering_and_limit() {
    let (_guard, store) = locked_test_store().await;
    let (run, current_task, node, ids) = reliability_fixture(&store, 10).await;
    let token = unique_id("scope-payload");
    store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    store
        .submit_batch_results(ids[0], &node, &token, &empty_batch_result(), 1.0)
        .await
        .unwrap();
    let payload: Vec<u8> =
        sqlx::query_scalar("SELECT accumulator_payload FROM batch_results WHERE batch_id=$1")
            .bind(ids[0])
            .fetch_one(store.pool())
            .await
            .unwrap();
    let old_task = insert_completed_pause_task(&store, run).await;
    sqlx::query("UPDATE batches SET task_id=$2,retry_count=1 WHERE id=ANY($1)")
        .bind(&ids[..6])
        .bind(old_task)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE batches SET status='completed' WHERE run_id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO batch_results (batch_id,accumulator_payload,completed_at) SELECT id,$2,now() FROM batches WHERE run_id=$1 ON CONFLICT(batch_id) DO NOTHING")
        .bind(run).bind(payload).execute(store.pool()).await.unwrap();
    // An old task's unfinished row must not block the new task. Nor may its
    // retained completed results consume the new task's fetch limit.
    sqlx::query("UPDATE batches SET status='claimed' WHERE id=$1")
        .bind(ids[0])
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE batches SET status='pending' WHERE id=$1")
        .bind(ids[8])
        .execute(store.pool())
        .await
        .unwrap();
    for strict in [true, false] {
        let first = store
            .fetch_completed_batches(run, current_task, 1, strict, None)
            .await
            .unwrap();
        assert_eq!(
            first.iter().map(|b| b.batch_id).collect::<Vec<_>>(),
            vec![ids[6]]
        );
        let batches = store
            .fetch_completed_batches(run, current_task, 100, strict, None)
            .await
            .unwrap();
        assert_eq!(batches.len(), if strict { 2 } else { 3 });
        assert!(batches.iter().all(|b| b.task_id == current_task));
    }
    let counts = store
        .get_batch_queue_counts(run, Some(current_task), None)
        .await
        .unwrap();
    assert_eq!(
        (
            counts.pending,
            counts.claimed,
            counts.completed,
            counts.failed
        ),
        (1, 0, 3, 0)
    );
    let counts = store
        .get_batch_queue_counts(run, Some(current_task), Some(ids[7]))
        .await
        .unwrap();
    assert_eq!(counts.completed, 1);
    let blocker = store
        .get_queue_blocker(run, current_task, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocker.batch_id, ids[8]);
    assert_eq!(blocker.status, "pending");
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn a_fast_rejection_gives_another_active_evaluator_the_same_batch() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, first, ids) = reliability_fixture(&store, 2).await;
    let peer = unique_id("retry-peer");
    store
        .announce_node(&peer, &peer, &Default::default())
        .await
        .unwrap();
    store
        .set_current_assignment(&peer, WorkerRole::Evaluator, run)
        .await
        .unwrap();

    let token = unique_id("reject");
    let original = store
        .claim_batch(run, &first, &token)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            store
                .fail_batch(ids[0], &first, &token, "local failure", 3)
                .await
                .unwrap(),
            BatchFailOutcome::Requeued { retry_count: 1, .. }
        ));
    }
    let blocker = store
        .get_queue_blocker(run, task, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocker.batch_id, ids[0]);
    assert_eq!(blocker.status, "pending");
    assert!(blocker.node_name.is_none() && blocker.claimed_at.is_none());
    let other = store
        .claim_batch(run, &first, &unique_id("other"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        other.batch_id, ids[1],
        "the rejecting worker can still process fresh work"
    );
    let retry_token = unique_id("retry");
    let retry = store
        .claim_batch(run, &peer, &retry_token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry.batch_id, ids[0]);
    assert_eq!(retry.latent_batch, original.latent_batch);
    assert!(
        store
            .fail_batch(ids[0], &first, &token, "late", 3)
            .await
            .unwrap_err()
            .is_batch_ownership_lost()
    );
    let result = empty_batch_result();
    store
        .submit_batch_results(ids[0], &peer, &retry_token, &result, 1.0)
        .await
        .unwrap();
    for uuid in [&first, &peer] {
        sqlx::query("DELETE FROM nodes WHERE uuid=$1")
            .bind(uuid)
            .execute(store.pool())
            .await
            .unwrap();
    }
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn a_retry_can_progress_when_no_peer_can_take_it() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, worker, ids) = reliability_fixture(&store, 1).await;
    let peer = unique_id("warming-peer");
    store
        .announce_node(&peer, &peer, &Default::default())
        .await
        .unwrap();
    let mut token = unique_id("first");
    store
        .claim_batch(run, &worker, &token)
        .await
        .unwrap()
        .unwrap();
    store
        .fail_batch(ids[0], &worker, &token, "retry", 3)
        .await
        .unwrap();
    token = unique_id("second");
    // An idle peer cannot evaluate batches from this run.
    assert_eq!(
        store
            .claim_batch(run, &worker, &token)
            .await
            .unwrap()
            .unwrap()
            .batch_id,
        ids[0]
    );
    store
        .set_current_assignment(&peer, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    store
        .fail_batch(ids[0], &worker, &token, "retry", 3)
        .await
        .unwrap();
    assert!(
        store
            .claim_batch(run, &worker, &unique_id("wait"))
            .await
            .unwrap()
            .is_none()
    );
    // Even with an occupied peer the opportunity to take over is bounded.
    sqlx::query("UPDATE batches SET claimed_at=clock_timestamp()-interval '3 seconds' WHERE id=$1")
        .bind(ids[0])
        .execute(store.pool())
        .await
        .unwrap();
    let last = unique_id("last");
    assert_eq!(
        store
            .claim_batch(run, &worker, &last)
            .await
            .unwrap()
            .unwrap()
            .batch_id,
        ids[0]
    );
    assert!(matches!(
        store
            .fail_batch(ids[0], &worker, &last, "persistent", 3)
            .await
            .unwrap(),
        BatchFailOutcome::PermanentlyFailed { retry_count: 3, .. }
    ));
    for uuid in [&worker, &peer] {
        sqlx::query("DELETE FROM nodes WHERE uuid=$1")
            .bind(uuid)
            .execute(store.pool())
            .await
            .unwrap();
    }
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn claim_and_submission_retries_are_idempotent_and_fence_old_generations() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, ids) = reliability_fixture(&store, 2).await;
    let token = unique_id("claim");
    let first = store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    let repeated = store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first.batch_id, repeated.batch_id,
        "lost claim acknowledgement must not claim another batch"
    );
    assert_eq!(first.batch_id, ids[0]);
    store
        .release_claimed_batches_for_worker(run, &node)
        .await
        .unwrap();
    let token2 = unique_id("replacement");
    let replacement = store
        .claim_batch(run, &node, &token2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replacement.batch_id, first.batch_id);
    let result = empty_batch_result();
    assert!(
        store
            .submit_batch_results(first.batch_id, &node, &token, &result, 1.0)
            .await
            .unwrap_err()
            .is_batch_ownership_lost()
    );
    assert!(
        store
            .fail_batch(first.batch_id, &node, &token, "stale failure", 1)
            .await
            .unwrap_err()
            .is_batch_ownership_lost()
    );
    store
        .submit_batch_results(first.batch_id, &node, &token2, &result, 2.0)
        .await
        .unwrap();
    store
        .submit_batch_results(first.batch_id, &node, &token2, &result, 99.0)
        .await
        .unwrap();
    let (count, duration): (i64, f64) = sqlx::query_as(
        "SELECT count(*),min(total_eval_time_ms) FROM batch_results WHERE batch_id=$1",
    )
    .bind(first.batch_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        (count, duration),
        (1, 2.0),
        "retry must preserve the first accepted result"
    );
    let token3 = unique_id("failure");
    let failure = store
        .claim_batch(run, &node, &token3)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            store
                .fail_batch(failure.batch_id, &node, &token3, "failure", 3)
                .await
                .unwrap(),
            BatchFailOutcome::Requeued { retry_count: 1, .. }
        ));
    }
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn claim_reconciliation_preserves_slow_work_and_releases_only_untracked_claims() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, ids) = reliability_fixture(&store, 2).await;
    let tracked = unique_id("tracked");
    let lost = unique_id("lost");
    store
        .claim_batch(run, &node, &tracked)
        .await
        .unwrap()
        .unwrap();
    store.claim_batch(run, &node, &lost).await.unwrap().unwrap();
    sqlx::query("UPDATE batches SET claimed_at=now()-interval '2 hours' WHERE run_id=$1")
        .bind(run)
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        store
            .release_untracked_claims(run, &node, std::slice::from_ref(&tracked), 10)
            .await
            .unwrap(),
        1
    );
    let states: Vec<(i64, String)> =
        sqlx::query_as("SELECT id,status FROM batches WHERE run_id=$1 ORDER BY id")
            .bind(run)
            .fetch_all(store.pool())
            .await
            .unwrap();
    assert_eq!(
        states,
        vec![(ids[0], "claimed".into()), (ids[1], "pending".into())]
    );
    assert_eq!(
        store.reclaim_abandoned_batches(run, 10).await.unwrap(),
        0,
        "live, slow tracked work must not be reclaimed"
    );
    assert!(
        store
            .submit_batch_results(ids[1], &node, &lost, &empty_batch_result(), 1.0)
            .await
            .unwrap_err()
            .is_batch_ownership_lost()
    );
    store
        .submit_batch_results(ids[0], &node, &tracked, &empty_batch_result(), 1.0)
        .await
        .unwrap();
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

struct CountingEvaluator(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl gammaboard::evaluation::Evaluator for CountingEvaluator {
    fn descriptor(&self) -> gammaboard::EvaluatorDescriptor {
        gammaboard::EvaluatorDescriptor::values(gammaboard::Domain::continuous(1), ["value"])
    }
    fn evaluate(
        &mut self,
        batch: &Batch,
        _: &gammaboard::EvaluationRequest,
        emit: &mut dyn FnMut(gammaboard::SampleOutput) -> Result<(), gammaboard::EngineError>,
    ) -> Result<(), gammaboard::EngineError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for _ in batch.points() {
            emit(gammaboard::SampleOutput::values(vec![0.]))?;
        }
        Ok(())
    }
}

async fn fault_test_runner(
    run: i32,
    node: &str,
) -> (
    gammaboard::runners::EvaluatorRunner<PgStore>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout='100ms'")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let config = gammaboard::core::EvaluatorConfig::Unit {
        params: Default::default(),
    };
    let runner = gammaboard::runners::EvaluatorRunner::new(
        PgStore::new(pool),
        run,
        node,
        node,
        config,
        Box::new(CountingEvaluator(calls.clone())),
        gammaboard::Domain::rectangular(1, 0),
        gammaboard::runners::EvaluatorRunnerParams {
            performance_snapshot_interval_ms: 60000,
        },
        3,
    );
    (runner, calls)
}

async fn drain_reliability_runner(
    store: &PgStore,
    run: i32,
    runner: &mut gammaboard::runners::EvaluatorRunner<PgStore>,
    expected: i64,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // A submission that timed out before the lock was released can
            // still deliver that error on the first post-recovery tick.
            if let Err(error) = runner.tick().await {
                assert!(error.to_string().contains("statement timeout"), "{error}");
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM batches WHERE run_id=$1 AND status='completed'",
            )
            .bind(run)
            .fetch_one(store.pool())
            .await
            .unwrap();
            if count == expected {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        runner.stop().await.unwrap();
    })
    .await
    .expect("evaluator should recover without reassignment");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn evaluator_retains_claim_after_task_context_database_timeout() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, _) = reliability_fixture(&store, 3).await;
    let (mut runner, calls) = fault_test_runner(run, &node).await;
    let mut lock = store.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE run_tasks IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let error = runner.tick().await.unwrap_err();
    assert!(error.to_string().contains("statement timeout"), "{error}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    lock.rollback().await.unwrap();
    drain_reliability_runner(&store, run, &mut runner, 3).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn evaluator_retains_both_results_when_submission_database_times_out() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, _) = reliability_fixture(&store, 3).await;
    let (mut runner, calls) = fault_test_runner(run, &node).await;
    let mut lock = store.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE batch_results IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    runner.tick().await.unwrap(); // Computes first result and starts its asynchronous submit.
    let mut errors = 0;
    for _ in 0..6 {
        if let Err(error) = runner.tick().await {
            assert!(error.to_string().contains("statement timeout"), "{error}");
            errors += 1;
        }
    }
    assert!(errors > 0);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the next computed result stays buffered while the first submission retries"
    );
    lock.rollback().await.unwrap();
    drain_reliability_runner(&store, run, &mut runner, 3).await;
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "database retries must not reevaluate samples"
    );
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn launch_connection_budget_rejects_before_creating_workers() {
    let (_guard, store) = locked_test_store().await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let error = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({"count":1000000,"name_prefix":"over-budget"})],
            serde_json::json!({}),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("worker connection budget exceeded"),
        "{error}"
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn suspended_submission_releases_locks_and_rejects_stale_results() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, ids) = reliability_fixture(&store, 1).await;
    let token = unique_id("suspended-claim");
    store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    let worker_pool = gammaboard::get_pg_pool(&url, 1).await.unwrap();
    let mut abandoned = worker_pool.begin().await.unwrap();
    // Simulate suspension after the first submission write, before result/commit.
    // Use the real production timeout; neither the client nor this test rolls back.
    sqlx::query("UPDATE batches SET status='completed' WHERE id=$1")
        .bind(ids[0])
        .execute(&mut *abandoned)
        .await
        .unwrap();
    store.expire_node_lease(&node).await.unwrap();
    let reclaimed = tokio::time::timeout(
        Duration::from_secs(45),
        store.reclaim_abandoned_batches(run, 10),
    )
    .await
    .expect("abandoned submission must release its lock")
    .unwrap();
    assert_eq!(reclaimed, 1);
    assert!(
        abandoned.commit().await.is_err(),
        "expired transaction cannot commit"
    );
    assert!(
        store
            .submit_batch_results(ids[0], &node, &token, &empty_batch_result(), 1.0)
            .await
            .unwrap_err()
            .is_batch_ownership_lost()
    );
    let results: i64 = sqlx::query_scalar("SELECT count(*) FROM batch_results WHERE batch_id=$1")
        .bind(ids[0])
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(results, 0, "aborted submission must not publish a result");
    worker_pool.close().await;
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn run_search_matches_parent_names_and_labels_before_pagination() {
    let (_guard, store) = locked_test_store().await;
    let name = unique_id("Search-Campaign_100%");
    let parent: i32 =
        sqlx::query_scalar("INSERT INTO runs(name,point_spec) VALUES($1,'{}') RETURNING id")
            .bind(&name)
            .fetch_one(store.pool())
            .await
            .unwrap();
    let child: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,parent_run_id,spawn_label,point_spec) VALUES($1,$2,'GL00','{}') RETURNING id",
    )
    .bind("distinct child")
    .bind(parent)
    .fetch_one(store.pool())
    .await
    .unwrap();
    let first = store
        .search_runs_page(1, 0, true, &name.to_uppercase())
        .await
        .unwrap();
    let second = store.search_runs_page(1, 1, true, &name).await.unwrap();
    assert_eq!(first[0].run_id, child);
    assert_eq!(first[0].parent_run_name.as_deref(), Some(name.as_str()));
    assert_eq!(second[0].run_id, parent);
    let roots = store.search_runs_page(100, 0, false, &name).await.unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].run_id, parent);
    assert_eq!(
        store.search_runs_page(100, 0, true, "gl00").await.unwrap()[0].run_id,
        child
    );
    assert_eq!(
        store
            .search_runs_page(100, 0, true, &format!("#{child}"))
            .await
            .unwrap()[0]
            .run_id,
        child
    );
    // SQL wildcard characters are literal search text, not patterns.
    assert!(
        store
            .search_runs_page(100, 0, true, &name.replace('_', "x"))
            .await
            .unwrap()
            .is_empty()
    );
    let loaded = store.get_run_progress(child).await.unwrap().unwrap();
    assert_eq!(loaded.parent_run_name.as_deref(), Some(name.as_str()));
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_dashboard_edits_preserve_grants_and_apply_only_selected_fields() {
    use gammaboard::core::{IntegrationCampaignAllocationSpec, IntegrationCampaignStopCondition};
    use serde_json::{Value, json};
    let (_guard, store) = locked_test_store().await;
    let (parent, parent_task, _, _) = reliability_fixture(&store, 0).await;
    let (left, left_task, _, _) = reliability_fixture(&store, 0).await;
    let (right, right_task, _, _) = reliability_fixture(&store, 0).await;
    let spec: RunTaskSpec=serde_json::from_value(json!({"kind":"integration_campaign","children":[
        {"name":"A","run":"name='a'"},{"name":"B","run":"name='b'"},{"name":"C","run":"name='c'"}],
        "allocation":{"max_active_runs":2,"min_evaluators_per_run":1,"allocation_window_samples":100,"min_samples_per_child":2},
        "stop_condition":{"max_total_samples":1000}})).unwrap();
    sqlx::query("UPDATE run_tasks SET task=$2 WHERE id=$1")
        .bind(parent_task)
        .bind(serde_json::to_value(&spec).unwrap())
        .execute(store.pool())
        .await
        .unwrap();
    for (run, label) in [(left, "A"), (right, "B")] {
        sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label=$4 WHERE id=$1").bind(run).bind(parent).bind(parent_task).bind(label).execute(store.pool()).await.unwrap();
    }
    sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{publish_result}','true') WHERE id=$1")
        .bind(left_task)
        .execute(store.pool())
        .await
        .unwrap();
    store.complete_run_task(right_task).await.unwrap();
    let result = store
        .update_campaign_queue_tuning(
            parent,
            parent_task,
            &["A".into(), "B".into(), "C".into()],
            "all",
            json!({"max_batch_size":64, "training_scheduling":"uniform", "min_training_batch_eval_ms":0.0}),
        )
        .await
        .unwrap();
    assert_eq!(result["updated"].as_array().unwrap().len(), 1);
    assert_eq!(result["skipped"].as_array().unwrap().len(), 1);
    assert!(
        store
            .load_run_task(right_task)
            .await
            .unwrap()
            .unwrap()
            .task
            .sample_queue_tuning()
            .is_none()
    );
    store
        .update_campaign_queue_tuning(
            parent,
            parent_task,
            &["A".into()],
            "publishing",
            json!({"max_batch_size":128}),
        )
        .await
        .unwrap();
    store
        .update_campaign_queue_tuning(
            parent,
            parent_task,
            &["A".into()],
            "all",
            json!({"target_batch_eval_ms":333.0}),
        )
        .await
        .unwrap();
    let tuned = store.load_run_task(left_task).await.unwrap().unwrap();
    let tuning = tuned.task.sample_queue_tuning().unwrap();
    assert_eq!(
        tuning.max_batch_size,
        Some(128),
        "editing a duration must preserve the later stage batch override"
    );
    assert_eq!(tuning.target_batch_eval_ms, Some(333.0));
    assert_eq!(
        tuning.training_scheduling,
        Some(gammaboard::runners::TrainingScheduling::Uniform)
    );
    assert_eq!(tuning.min_training_batch_eval_ms, Some(0.0));
    let rule: String = sqlx::query_scalar("SELECT patch->>'training_scheduling' FROM campaign_queue_tuning_rules WHERE campaign_task_id=$1 AND child_label='A' AND field_name='training_scheduling'")
        .bind(parent_task).fetch_one(store.pool()).await.unwrap();
    assert_eq!(rule, "uniform");
    assert!(tuned.task_toml.contains("uniform"));
    for patch in [
        json!({"training_scheduling":"invalid"}),
        json!({"min_training_batch_eval_ms":-1}),
    ] {
        assert!(
            store
                .update_campaign_queue_tuning(parent, parent_task, &["A".into()], "all", patch)
                .await
                .is_err()
        );
    }
    store
        .update_campaign_queue_tuning(
            parent,
            parent_task,
            &["A".into()],
            "all",
            json!({"training_scheduling":null,"min_training_batch_eval_ms":null}),
        )
        .await
        .unwrap();
    let restored = store.load_run_task(left_task).await.unwrap().unwrap();
    let restored = restored.task.sample_queue_tuning().unwrap();
    assert!(restored.training_scheduling.is_none());
    assert!(restored.min_training_batch_eval_ms.is_none());
    assert_eq!(restored.target_batch_eval_ms, Some(333.0));
    assert!(
        store
            .update_campaign_queue_tuning(
                parent,
                parent_task,
                &["A".into()],
                "all",
                json!({"fixed_batch_size":200})
            )
            .await
            .is_err()
    );
    assert!(
        store
            .update_campaign_queue_tuning(
                parent,
                parent_task,
                &["A".into(), "outsider".into()],
                "all",
                json!({"max_batch_size":256})
            )
            .await
            .is_err()
    );
    assert_eq!(
        store
            .load_run_task(left_task)
            .await
            .unwrap()
            .unwrap()
            .task
            .sample_queue_tuning()
            .unwrap()
            .max_batch_size,
        Some(128)
    );
    let rules: i64=sqlx::query_scalar("SELECT count(*) FROM campaign_queue_tuning_rules WHERE campaign_task_id=$1 AND patch ? 'fixed_batch_size'").bind(parent_task).fetch_one(store.pool()).await.unwrap();
    assert_eq!(rules, 0, "invalid bulk edits roll back their rules too");

    let (future, future_task, _, _) = reliability_fixture(&store, 0).await;
    sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label='C' WHERE id=$1").bind(future).bind(parent).bind(parent_task).execute(store.pool()).await.unwrap();
    store
        .apply_campaign_queue_tuning(parent_task)
        .await
        .unwrap();
    assert_eq!(
        store
            .load_run_task(future_task)
            .await
            .unwrap()
            .unwrap()
            .task
            .sample_queue_tuning()
            .unwrap()
            .max_batch_size,
        Some(64)
    );

    // Once applied, a controller tick must not acquire child task-row locks.
    let future_saved = store.load_run_task(future_task).await.unwrap().unwrap();
    let future_tuning = future_saved.task.sample_queue_tuning().unwrap();
    assert_eq!(
        future_tuning.training_scheduling,
        Some(gammaboard::runners::TrainingScheduling::Uniform)
    );
    assert_eq!(future_tuning.min_training_batch_eval_ms, Some(0.0));
    let mut writer = store.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM run_tasks WHERE id=$1 FOR UPDATE")
        .bind(future_task)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        store.apply_campaign_queue_tuning(parent_task),
    )
    .await
    .unwrap()
    .unwrap();
    writer.rollback().await.unwrap();

    store
        .allocate_campaign_samples(parent_task, &[(left, 400)])
        .await
        .unwrap();
    let value = serde_json::to_value(&spec).unwrap();
    let expected =
        json!({"allocation":value["allocation"],"stop_condition":value["stop_condition"]});
    let allocation = IntegrationCampaignAllocationSpec {
        max_active_runs: 1,
        allocation_window_samples: 50,
        ..serde_json::from_value(value["allocation"].clone()).unwrap()
    };
    let mut stop = IntegrationCampaignStopCondition {
        max_total_samples: Some(300),
        ..Default::default()
    };
    store
        .update_campaign_scheduling(
            parent,
            parent_task,
            expected.clone(),
            allocation.clone(),
            stop.clone(),
        )
        .await
        .unwrap();
    let current = store.load_run_task(parent_task).await.unwrap().unwrap();
    let current = serde_json::to_value(current.task).unwrap();
    let expected =
        json!({"allocation":current["allocation"],"stop_condition":current["stop_condition"]});
    stop.max_total_samples = Some(800);
    store
        .update_campaign_scheduling(
            parent,
            parent_task,
            expected.clone(),
            allocation.clone(),
            stop.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .allocate_campaign_samples(parent_task, &[])
            .await
            .unwrap()[&left],
        400
    );
    assert!(
        store
            .update_campaign_scheduling(parent, parent_task, expected, allocation, stop)
            .await
            .is_err(),
        "stale form cannot overwrite a newer edit"
    );
    let toml: String = sqlx::query_scalar("SELECT task_toml FROM run_tasks WHERE id=$1")
        .bind(parent_task)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(toml.contains("max_active_runs = 1"));
    let recorded: Value = sqlx::query_scalar("SELECT task FROM run_tasks WHERE id=$1")
        .bind(parent_task)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(recorded["stop_condition"]["max_total_samples"], 800);
    store.complete_run_task(parent_task).await.unwrap();
    assert!(
        store
            .update_campaign_queue_tuning(
                parent,
                parent_task,
                &["A".into()],
                "all",
                json!({"max_batch_size":64})
            )
            .await
            .is_err()
    );
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '1 minute'")
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_core_hours_count_only_publishing_sample_tasks() {
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let parent: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,point_spec) VALUES('cpu-campaign','{}') RETURNING id",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml) VALUES($1,'campaign',0,'{\"kind\":\"integration_campaign\",\"stop_condition\":{}}','') RETURNING id").bind(parent).fetch_one(store.pool()).await.unwrap();
    let mut children = vec![];
    for label in ["mixed", "training-only", "other-campaign-task"] {
        let child:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,parent_run_id,parent_task_id,spawn_kind,spawn_label) VALUES($1,'{}',$2,$3,'integration_campaign',$1) RETURNING id")
            .bind(label).bind(parent).bind(if label=="other-campaign-task" {task+1} else {task}).fetch_one(store.pool()).await.unwrap();
        children.push(child);
    }
    for (index, (child, kind, publish, state, seconds)) in [
        (children[0], "sample", Some(false), "completed", 36_000.),
        (children[0], "sample", Some(true), "completed", 3_600.),
        (children[0], "sample", None, "active", 1_800.), // omitted flag defaults to publishing
        (children[0], "set_accumulator", None, "completed", 7_200.),
        (children[1], "sample", Some(false), "completed", 18_000.),
        (children[2], "sample", Some(true), "completed", 72_000.),
    ]
    .into_iter()
    .enumerate()
    {
        let mut spec = json!({"kind":kind});
        if kind == "sample" {
            spec["stop_condition"] = json!({"max_samples":100});
        }
        if let Some(publish) = publish {
            spec["publish_result"] = json!(publish);
        }
        let id:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state,cpu_seconds) VALUES($1,$2,$3,$4,'',$5,$6) RETURNING id")
            .bind(child).bind(format!("stage-{index}")).bind(index as i32).bind(spec).bind(state).bind(seconds).fetch_one(store.pool()).await.unwrap();
        if state == "active" {
            sqlx::query("INSERT INTO task_worker_cpu_time(task_id,node_uuid,cpu_seconds) VALUES($1,'cpu-test-worker',900)").bind(id).execute(store.pool()).await.unwrap();
        }
    }
    let hours = store
        .campaign_publishing_core_hours(parent, task)
        .await
        .unwrap();
    assert_eq!(hours.len(), 2);
    assert_eq!(
        hours[&children[0]], 1.75,
        "completed + active publishing tasks, including live worker accounting"
    );
    assert_eq!(
        hours[&children[1]], 0.0,
        "training-only child is a real zero"
    );
    assert!(!hours.contains_key(&children[2]));
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_with_several_folded_children_can_be_deleted() {
    let (_guard, store) = locked_test_store().await;
    let parent: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,point_spec) VALUES('folded-campaign','{}') RETURNING id",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    let campaign:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml) VALUES($1,'campaign',0,'{\"kind\":\"integration_campaign\",\"stop_condition\":{}}','') RETURNING id").bind(parent).fetch_one(store.pool()).await.unwrap();
    for label in ["a", "b", "c"] {
        let child:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,parent_run_id,parent_task_id,spawn_kind,spawn_label) VALUES($1,'{}',$2,$3,'integration_campaign',$1) RETURNING id")
            .bind(label).bind(parent).bind(campaign).fetch_one(store.pool()).await.unwrap();
        let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,'{\"kind\":\"sample\",\"stop_condition\":{\"max_samples\":100}}','','active') RETURNING id")
            .bind(child).fetch_one(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO task_performance_series(task_id,run_id,first_ms,last_ms) VALUES($1,$2,0,2000)")
            .bind(task).bind(child).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO task_performance_bins(task_id,role,start_ms,from_ms,to_ms,v) VALUES($1,'evaluator',0,0,2000,'{2000,1}')")
            .bind(task).execute(store.pool()).await.unwrap();
        // Finishing the child folds its series into the campaign's.
        sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
            .bind(task)
            .execute(store.pool())
            .await
            .unwrap();
    }
    let folded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_performance_series WHERE campaign_task_id=$1 AND folded",
    )
    .bind(campaign)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(folded, 3);
    // Every child leaves the frozen series while the cascade deletes the
    // campaign task: only the first update of that row skips its key check.
    store.remove_run(parent).await.unwrap();
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM campaign_performance_series WHERE task_id=$1")
            .bind(campaign)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_scheduling_edits_reassign_immediately_without_waiting_for_grants() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    use gammaboard::core::{IntegrationCampaignAllocationSpec, IntegrationCampaignStopCondition};
    use gammaboard::runners::integration_campaign::IntegrationCampaignRunner;
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let child = "name='child'\ntarget=1.0\ntarget_error=0.02\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nkind='sample'\nstop_condition={max_samples=10000}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let card = format!(
        "kind='integration_campaign'\nname='immediate-scheduling'\ntarget={{kind='vector',components={{real=3.0,imag=0.0}}}}\ntarget_error={{real=0.1}}\nstop_condition={{max_total_samples=10000}}\nallocation={{max_active_runs=2,min_evaluators_per_run=1,allocation_window_samples=100,min_samples_per_child=100}}\n{}",
        ["A", "B", "C"]
            .map(|name| format!("[[children]]\nname='{name}'\nrun='''{child}'''\n"))
            .join("")
    );
    let run = create_run(&store, parse_run_add_config_toml(&card).unwrap())
        .await
        .unwrap()
        .run_id;
    for (role, prefix) in [
        (WorkerRole::SamplerAggregator, "sampler"),
        (WorkerRole::Evaluator, "evaluator"),
    ] {
        for i in 0..3 {
            let name = format!("immediate-{prefix}-{i}");
            store
                .announce_node(&name, &name, &Default::default())
                .await
                .unwrap();
            store.assign_worker_pool(&name, role, run).await.unwrap();
        }
    }
    let task = store.activate_next_run_task(run).await.unwrap().unwrap();
    IntegrationCampaignRunner::new(store.clone(), run, task.clone())
        .tick()
        .await
        .unwrap();
    let before = store.load_run_task(task.id).await.unwrap().unwrap();
    let selected = &before
        .controller_output
        .as_ref()
        .unwrap()
        .integration_campaign()
        .unwrap()
        .selected_child_run_ids;
    assert_eq!(selected.len(), 2);
    let grants = store.allocate_campaign_samples(task.id, &[]).await.unwrap();
    assert_eq!(grants.values().sum::<i64>(), 200);
    assert_eq!(grants.values().filter(|grant| **grant == 100).count(), 2);
    let run_info = store.get_run_progress(run).await.unwrap().unwrap();
    assert_eq!(run_info.target_error, Some(json!({"real":0.1})));
    let child_info = store.get_run_progress(selected[0]).await.unwrap().unwrap();
    assert_eq!(child_info.target_error, Some(json!(0.02)));

    let settings = serde_json::to_value(&before.task).unwrap();
    let expected =
        json!({"allocation":settings["allocation"],"stop_condition":settings["stop_condition"]});
    let mut allocation: IntegrationCampaignAllocationSpec =
        serde_json::from_value(settings["allocation"].clone()).unwrap();
    let stop: IntegrationCampaignStopCondition =
        serde_json::from_value(settings["stop_condition"].clone()).unwrap();
    allocation.max_active_runs = 1;
    store
        .update_campaign_scheduling(run, task.id, expected, allocation.clone(), stop.clone())
        .await
        .unwrap();
    assert!(store.campaign_is_draining(task.id).await.unwrap());
    assert_eq!(
        store.allocate_campaign_samples(task.id, &[]).await.unwrap(),
        grants
    );
    for child in selected {
        let revision = store.run_drain_revision(*child).await.unwrap().unwrap();
        store.acknowledge_run_drain(*child, revision).await.unwrap();
    }
    store.maintain_campaign_controls().await.unwrap();
    IntegrationCampaignRunner::new(
        store.clone(),
        run,
        store.load_run_task(task.id).await.unwrap().unwrap(),
    )
    .tick()
    .await
    .unwrap();
    assert!(!store.campaign_is_draining(task.id).await.unwrap());
    let placements:i64=sqlx::query_scalar("SELECT count(DISTINCT desired_run_id) FROM nodes WHERE desired_role='sampler_aggregator' AND desired_run_id<>$1").bind(run).fetch_one(store.pool()).await.unwrap();
    assert_eq!(placements, 1);
    assert_eq!(
        store
            .allocate_campaign_samples(task.id, &[])
            .await
            .unwrap()
            .values()
            .sum::<i64>(),
        100,
        "unused grants were reclaimed, not completed"
    );
    // Already-produced work may exceed a reduced reservation/cap; it must not
    // cause a protocol error or issue negative/new credit.
    sqlx::query("UPDATE campaign_sample_budgets SET granted_samples=120 WHERE campaign_task_id=$1 AND granted_samples>0").bind(task.id).execute(store.pool()).await.unwrap();
    sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{stop_condition,max_total_samples}','50') WHERE id=$1").bind(task.id).execute(store.pool()).await.unwrap();
    let before = store.allocate_campaign_samples(task.id, &[]).await.unwrap();
    let after = store
        .allocate_campaign_samples(task.id, &[(selected[0], 10000)])
        .await
        .unwrap();
    assert_eq!(after, before);
    sqlx::query("DELETE FROM nodes")
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL database"]
async fn cancel_launch_is_idempotent_and_fenced_against_controller_claims() {
    let (_guard, store) = locked_test_store().await;
    let local = store
        .reserve_worker_launch(
            "local",
            vec![serde_json::json!({"count":1,"name_prefix":"cancel-local"})],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    store.cancel_pending_launch(local).await.unwrap();
    store.cancel_pending_launch(local).await.unwrap();
    assert!(store.claim_local_worker_launch().await.unwrap().is_none());
    let external = store
        .reserve_worker_launch(
            "external",
            vec![serde_json::json!({"count":1,"name_prefix":"cancel-external"})],
            serde_json::json!({}),
        )
        .await
        .unwrap();
    store
        .claim_external_launch("test-controller", Some(external))
        .await
        .unwrap()
        .unwrap();
    assert!(store.cancel_pending_launch(external).await.is_err());
    let state: String = sqlx::query_scalar("SELECT state FROM node_launch_requests WHERE id=$1")
        .bind(external)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(state, "starting");
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn atomic_start_waits_for_current_assignment_release() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    let (_guard, store) = locked_test_store().await;
    let raw = include_str!("../resources/templates/runs/installation-smoke.toml");
    let a = create_run(&store, parse_run_add_config_toml(raw).unwrap())
        .await
        .unwrap()
        .run_id;
    let b = create_run(&store, parse_run_add_config_toml(raw).unwrap())
        .await
        .unwrap()
        .run_id;
    store
        .announce_node("atomic-1", "atomic-1", &Default::default())
        .await
        .unwrap();
    let blocked = store.try_start_run(a, None).await.unwrap();
    assert_eq!(blocked["start"]["state"], "blocked");
    assert!(
        store
            .list_nodes(None)
            .await
            .unwrap()
            .iter()
            .all(|n| n.pool_assignment.is_none())
    );
    store
        .announce_node("atomic-2", "atomic-2", &Default::default())
        .await
        .unwrap();
    let (first, second) = tokio::join!(store.try_start_run(a, None), store.try_start_run(b, None));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(
        [&first, &second]
            .iter()
            .filter(|r| r["start"]["state"] == "started")
            .count(),
        1
    );
    let winner = if first["start"]["state"] == "started" {
        a
    } else {
        b
    };
    let other = if winner == a { b } else { a };
    sqlx::query(
        "UPDATE gammaboard_run_starts SET started_at=now()-interval '1 day' WHERE run_id=$1",
    )
    .bind(winner)
    .execute(store.pool())
    .await
    .unwrap();
    assert_eq!(
        store.try_start_run(winner, None).await.unwrap()["start"]["state"],
        "started"
    );
    let current: bool = sqlx::query_scalar(
        "SELECT started_at>now()-interval '1 minute' FROM gammaboard_run_starts WHERE run_id=$1",
    )
    .bind(winner)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(
        current,
        "repeated/resumed starts must remain visible to stop --wait in the current service lifetime"
    );

    for n in store.list_nodes(None).await.unwrap() {
        let assignment = n.pool_assignment.unwrap();
        store
            .set_current_assignment(&n.uuid, assignment.role, winner)
            .await
            .unwrap();
    }
    store.finish_run_assignments(winner).await.unwrap();
    assert_eq!(
        store.try_start_run(other, None).await.unwrap()["start"]["state"],
        "blocked"
    );
    for n in store.list_nodes(None).await.unwrap() {
        store.clear_current_assignment(&n.uuid).await.unwrap();
    }
    assert_eq!(
        store.try_start_run(other, None).await.unwrap()["start"]["state"],
        "started"
    );
    store.remove_run(a).await.unwrap();
    store.remove_run(b).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn concurrent_creation_keys_are_atomic_and_deleted_keys_are_tombstones() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    let (_guard, store) = locked_test_store().await;
    let raw = include_str!("../resources/templates/runs/installation-smoke.toml");
    let key = unique_id("create-key");
    let payload = serde_json::json!({"toml":raw});
    let scoped = store.with_creation_request(key.clone(), payload.clone());
    let (a, b) = tokio::join!(
        create_run(&scoped, parse_run_add_config_toml(raw).unwrap()),
        create_run(&scoped, parse_run_add_config_toml(raw).unwrap())
    );
    let id = a.unwrap().run_id;
    assert_eq!(id, b.unwrap().run_id);
    let other = store.with_creation_request(key.clone(), serde_json::json!({"toml":"different"}));
    assert!(
        create_run(&other, parse_run_add_config_toml(raw).unwrap())
            .await
            .is_err()
    );
    assert_eq!(
        store
            .creation_receipt(&key, &payload)
            .await
            .unwrap()
            .unwrap()["run_id"],
        id
    );
    store.remove_run(id).await.unwrap();
    assert!(
        create_run(&scoped, parse_run_add_config_toml(raw).unwrap())
            .await
            .is_err()
    );
    assert!(store.creation_receipt(&key, &payload).await.is_err());
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_live_edits_preserve_results_validate_bulk_and_adopt_runs() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    use gammaboard::core::{AggregationStore, RunTaskState};
    use gammaboard::runners::integration_campaign::IntegrationCampaignRunner;
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let confirm = |mut value: serde_json::Value, preview: serde_json::Value, id: &str| {
        value["expected"] = browser_preview_numbers(preview);
        value["request_id"] = json!(id);
        value
    };
    let card = "name='child'\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nname='infer'\nkind='sample'\nstop_condition={max_samples=1000}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let parent_card = format!(
        "kind='integration_campaign'\nname='live-edits'\nstop_condition={{max_total_samples=10000}}\n[[children]]\nname='A'\nrun='''{card}'''\n[[children]]\nname='B'\nrun='''{card}'''\n"
    );
    let parent = create_run(&store, parse_run_add_config_toml(&parent_card).unwrap())
        .await
        .unwrap()
        .run_id;
    let task = store.activate_next_run_task(parent).await.unwrap().unwrap();
    IntegrationCampaignRunner::new(store.clone(), parent, task.clone())
        .tick()
        .await
        .unwrap();
    let children = store
        .get_child_runs_for_task(parent, task.id, "integration_campaign")
        .await
        .unwrap();
    let child_id = |label| {
        children
            .iter()
            .find(|r| r.spawn_label.as_deref() == Some(label))
            .unwrap()
            .run_id
    };
    let a = child_id("A");
    let b = child_id("B");
    let source = store.list_run_tasks(a).await.unwrap().remove(0);
    let mut accumulator = gammaboard::evaluation::AccumulatorState::from_config(
        &gammaboard::AccumulatorConfig::scalar(),
    );
    if let gammaboard::evaluation::AccumulatorState::Vector(ref mut vector) = accumulator {
        vector
            .ingest_vector(&[2.], &Point::new(vec![0.], vec![], 1.))
            .unwrap();
        vector
            .ingest_vector(&[4.], &Point::new(vec![0.], vec![], 1.))
            .unwrap();
    }
    store
        .persist_task_result_snapshot(a, source.id, &accumulator.to_json().unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE run_tasks SET nr_produced_samples=2,nr_completed_samples=2 WHERE id=$1")
        .bind(source.id)
        .execute(store.pool())
        .await
        .unwrap();
    store
        .fail_run_task(source.id, "test failure after publication")
        .await
        .unwrap();
    IntegrationCampaignRunner::new(
        store.clone(),
        parent,
        store.load_run_task(task.id).await.unwrap().unwrap(),
    )
    .tick()
    .await
    .unwrap();
    let latest = store.load_run_task(task.id).await.unwrap().unwrap();
    assert_eq!(latest.state, RunTaskState::Active);
    let output = latest.controller_output.unwrap();
    let output = output.integration_campaign().unwrap();
    assert_eq!(output.contributing_children, 1);
    assert_eq!(
        output
            .children
            .iter()
            .find(|c| c.child.child_run_id == Some(a))
            .unwrap()
            .child
            .status,
        gammaboard::core::ControllerChildState::Failed
    );
    let TaskMeasurementOutput::Completed { results } =
        output.combined_measurement.as_ref().unwrap()
    else {
        panic!("partial result missing")
    };
    assert_eq!(results[0].value, 3.);
    let add = json!({"action":"add_task","toml":"[task]\nname='extra'\nkind='sample'\nstop_condition={max_samples=10}","children":[b]});
    let mut edit = serde_json::from_value(add.clone()).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    for row in preview["children"].as_array().unwrap() {
        assert_eq!(row["applicable"], row["run_id"] == b);
    }
    edit = serde_json::from_value(confirm(add.clone(), preview, "bulk-add")).unwrap();
    let response = store
        .apply_campaign_edit(parent, task.id, edit.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .apply_campaign_edit(parent, task.id, edit)
            .await
            .unwrap(),
        response
    );
    assert_eq!(store.list_run_tasks(b).await.unwrap().len(), 2);
    let remove = json!({"action":"remove_task","task_name":"extra","children":[b]});
    let mut edit = serde_json::from_value(remove.clone()).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    sqlx::query("UPDATE run_tasks SET state='active' WHERE run_id=$1 AND name='extra'")
        .bind(b)
        .execute(store.pool())
        .await
        .unwrap();
    edit = serde_json::from_value(confirm(remove.clone(), preview, "stale-remove")).unwrap();
    assert!(
        store
            .apply_campaign_edit(parent, task.id, edit)
            .await
            .is_err()
    );
    let standalone = create_run(&store, parse_run_add_config_toml(card).unwrap())
        .await
        .unwrap()
        .run_id;
    store
        .announce_node("adopting-sampler", "adopting-sampler", &Default::default())
        .await
        .unwrap();
    store
        .assign_worker_pool(
            "adopting-sampler",
            WorkerRole::SamplerAggregator,
            standalone,
        )
        .await
        .unwrap();
    store.activate_next_run_task(standalone).await.unwrap();
    sqlx::query("UPDATE nodes SET active_run_id=$1,active_role='sampler_aggregator' WHERE name='adopting-sampler'").bind(standalone).execute(store.pool()).await.unwrap();
    let adopt = json!({"action":"adopt","run_id":standalone,"label":"C","coefficient":2.});
    let mut edit = serde_json::from_value(adopt.clone()).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    edit = serde_json::from_value(confirm(adopt.clone(), preview, "adopt")).unwrap();
    store
        .apply_campaign_edit(parent, task.id, edit)
        .await
        .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert!(
        store
            .get_run_progress(standalone)
            .await
            .unwrap()
            .unwrap()
            .parent_run_id
            .is_none()
    );
    let revision = store.run_drain_revision(standalone).await.unwrap().unwrap();
    store
        .acknowledge_run_drain(standalone, revision)
        .await
        .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert!(
        store
            .get_run_progress(standalone)
            .await
            .unwrap()
            .unwrap()
            .parent_run_id
            .is_none(),
        "acknowledging does not reparent a still-live sampler"
    );
    sqlx::query(
        "UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE name='adopting-sampler'",
    )
    .execute(store.pool())
    .await
    .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert_eq!(
        store
            .get_run_progress(standalone)
            .await
            .unwrap()
            .unwrap()
            .parent_run_id,
        Some(parent)
    );
    assert_eq!(store.list_run_tasks(standalone).await.unwrap().len(), 1);
    // Release a failed child that already published a result. CPU charged
    // by workers since the last fold belongs in the final edit measurement.
    sqlx::query("UPDATE run_tasks SET cpu_seconds=1800 WHERE id=$1")
        .bind(source.id)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO task_worker_cpu_time VALUES($1,'released-worker',1800)")
        .bind(source.id)
        .execute(store.pool())
        .await
        .unwrap();
    let result_before = store
        .get_task_output_snapshots(a, source.id, None, 1)
        .await
        .unwrap()
        .remove(0);
    let release = json!({"action":"release","run_id":a});
    let mut edit = serde_json::from_value(release.clone()).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    assert_eq!(preview["source"]["produced_samples"], 2);
    edit = serde_json::from_value(confirm(release, preview, "release-a")).unwrap();
    let receipt = store
        .apply_campaign_edit(parent, task.id, edit.clone())
        .await
        .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert_eq!(
        store
            .apply_campaign_edit(parent, task.id, edit)
            .await
            .unwrap(),
        receipt
    );
    let released = store.get_run_progress(a).await.unwrap().unwrap();
    assert!(
        released.parent_run_id.is_none()
            && released.parent_task_id.is_none()
            && released.spawn_kind.is_none()
            && released.spawn_label.is_none()
    );
    assert_eq!(
        store.load_run_task(source.id).await.unwrap().unwrap().state,
        RunTaskState::Failed
    );
    assert_eq!(
        store
            .get_task_output_snapshots(a, source.id, None, 1)
            .await
            .unwrap()
            .remove(0)
            .persisted_output,
        result_before.persisted_output
    );
    assert_eq!(
        store.campaign_sample_allowance(a, source.id).await.unwrap(),
        None
    );
    let grants = store.allocate_campaign_samples(task.id, &[]).await.unwrap();
    assert!(!grants.contains_key(&a));
    let released_work = store
        .campaign_children_editor(parent, task.id)
        .await
        .unwrap()["operations"][0]
        .clone();
    assert_eq!(released_work["state"], "completed");
    assert_eq!(
        released_work["removed_work"],
        json!({"produced_samples":2,"completed_samples":2,"cpu_seconds":3600})
    );
    assert_eq!(released_work["standalone"], true);
    let parent_task = store.load_run_task(task.id).await.unwrap().unwrap();
    IntegrationCampaignRunner::new(store.clone(), parent, parent_task)
        .tick()
        .await
        .unwrap();
    let parent_task = store.load_run_task(task.id).await.unwrap().unwrap();
    assert_eq!(
        parent_task
            .controller_output
            .as_ref()
            .unwrap()
            .integration_campaign()
            .unwrap()
            .total_samples,
        0
    );
    assert!(
        !gammaboard::api::runs::export_run_definition(&store, parent)
            .await
            .unwrap()
            .contains("name = \"A\"")
    );
    // Work accrued while standalone is counted once on readoption.
    sqlx::query("UPDATE run_tasks SET nr_produced_samples=5,nr_completed_samples=4 WHERE id=$1")
        .bind(source.id)
        .execute(store.pool())
        .await
        .unwrap();
    let readopt = json!({"action":"adopt","run_id":a,"label":"A2","coefficient":-0.5});
    let preview = store
        .preview_campaign_edit(
            parent,
            task.id,
            &serde_json::from_value(readopt.clone()).unwrap(),
        )
        .await
        .unwrap();
    let edit = serde_json::from_value(confirm(readopt, preview, "readopt-a")).unwrap();
    store
        .apply_campaign_edit(parent, task.id, edit)
        .await
        .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert_eq!(
        store.allocate_campaign_samples(task.id, &[]).await.unwrap()[&a],
        5
    );
    let delete = json!({"action":"delete","run_id":a});
    let mut edit = serde_json::from_value(delete.clone()).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    edit = serde_json::from_value(confirm(delete.clone(), preview, "delete")).unwrap();
    store
        .apply_campaign_edit(parent, task.id, edit)
        .await
        .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert!(store.get_run_progress(a).await.unwrap().is_none());
    let history = store
        .campaign_children_editor(parent, task.id)
        .await
        .unwrap();
    assert_eq!(
        history["operations"][0]["removed_work"],
        json!({"produced_samples":5,"completed_samples":4,"cpu_seconds":3600})
    );
    assert_eq!(
        history["operations"][2]["removed_work"],
        released_work["removed_work"]
    );
    assert_eq!(
        store
            .allocate_campaign_samples(task.id, &[(b, 10000)])
            .await
            .unwrap()[&b],
        10000
    );
    assert_eq!(
        store.list_run_tasks(parent).await.unwrap()[0].nr_completed_samples_including_children,
        0
    );
    IntegrationCampaignRunner::new(
        store.clone(),
        parent,
        store.load_run_task(task.id).await.unwrap().unwrap(),
    )
    .tick()
    .await
    .unwrap();
    assert_eq!(
        store
            .get_child_runs_for_task(parent, task.id, "integration_campaign")
            .await
            .unwrap()
            .len(),
        2,
        "deleted child must not be recreated"
    );
    // Two previews can be valid before either removal finishes. An active
    // child holds its membership until the sampler acknowledges and exits.
    sqlx::query("UPDATE nodes SET desired_run_id=$1,active_run_id=$1,desired_role='sampler_aggregator',active_role='sampler_aggregator' WHERE name='adopting-sampler'")
        .bind(standalone).execute(store.pool()).await.unwrap();
    for (action, child, key) in [
        ("release", standalone, "release-active"),
        ("delete", b, "delete-last"),
    ] {
        let request = json!({"action":action,"run_id":child});
        let checked = store
            .preview_campaign_edit(
                parent,
                task.id,
                &serde_json::from_value(request.clone()).unwrap(),
            )
            .await
            .unwrap();
        store
            .apply_campaign_edit(
                parent,
                task.id,
                serde_json::from_value(confirm(request, checked, key)).unwrap(),
            )
            .await
            .unwrap();
    }
    let drain = store.run_drain_revision(standalone).await.unwrap().unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT acknowledged FROM run_drain_requests WHERE run_id=$1"
        )
        .bind(standalone)
        .fetch_one(store.pool())
        .await
        .unwrap()
    );
    store
        .acknowledge_run_drain(standalone, drain)
        .await
        .unwrap();
    // Both edits are ready in request order once the assigned worker exits.
    sqlx::query(
        "UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE name='adopting-sampler'",
    )
    .execute(store.pool())
    .await
    .unwrap();
    store.maintain_campaign_controls().await.unwrap();
    assert!(
        store
            .get_run_progress(standalone)
            .await
            .unwrap()
            .unwrap()
            .parent_run_id
            .is_none()
    );
    assert_eq!(
        store
            .get_child_run_ids_for_task(parent, task.id, "integration_campaign")
            .await
            .unwrap(),
        vec![("B".into(), b)]
    );
    let history = store
        .campaign_children_editor(parent, task.id)
        .await
        .unwrap();
    assert_eq!(history["operations"][0]["state"], "failed");
    assert!(
        history["operations"][0]["error"]
            .as_str()
            .unwrap()
            .contains("last child")
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<i32>>(
            "SELECT pool_run_id FROM nodes WHERE name='adopting-sampler'"
        )
        .fetch_one(store.pool())
        .await
        .unwrap(),
        Some(parent)
    );
    store.remove_run(parent).await.unwrap();
    assert!(store.get_run_progress(standalone).await.unwrap().is_some());
    store.remove_run(standalone).await.unwrap();
}

/// Model JSON.parse/JSON.stringify for integer-valued numbers in these fixtures.
/// JavaScript serializes e.g. 1.0 as 1, unlike a direct Rust Value roundtrip.
fn browser_preview_numbers(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Number(ref number) if number.is_f64() => {
            let float = number.as_f64().unwrap();
            if float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0 {
                Value::from(float as i64)
            } else {
                value
            }
        }
        Value::Array(values) => {
            Value::Array(values.into_iter().map(browser_preview_numbers).collect())
        }
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, browser_preview_numbers(value)))
                .collect(),
        ),
        value => value,
    }
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_confirmation_rechecks_definitions_after_waiting_for_controller() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let card = "name='child'\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nname='infer'\nkind='sample'\nstop_condition={max_samples=100}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let parent_card = format!(
        "kind='integration_campaign'\nname='concurrent-edit'\nstop_condition={{max_total_samples=1000}}\n[[children]]\nname='original'\nrun='''{card}'''\n"
    );
    let parent = create_run(&store, parse_run_add_config_toml(&parent_card).unwrap())
        .await
        .unwrap()
        .run_id;
    let task = store.list_run_tasks(parent).await.unwrap().remove(0);
    let mut edit =
        serde_json::from_value(json!({"action":"create","label":"copy","toml":card})).unwrap();
    let preview = store
        .preview_campaign_edit(parent, task.id, &edit)
        .await
        .unwrap();
    edit.expected = Some(preview);
    edit.request_id = Some("waiting-create".into());
    let mut blocker = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(1196245588, 1)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let applying_store = store.clone();
    let applying = tokio::spawn(async move {
        applying_store
            .apply_campaign_edit(parent, task.id, edit)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=1196245588 AND objid=1 AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))")
                .fetch_one(&mut *blocker).await.unwrap();
            if waiting { break; }
            sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("confirmation must reach the controller lock");
    sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{allocation,max_active_runs}','3'::jsonb) WHERE id=$1")
        .bind(task.id).execute(&mut *blocker).await.unwrap();
    blocker.commit().await.unwrap();
    let error = applying.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("review a fresh preview"),
        "{error}"
    );
    let spec = store.load_run_task(task.id).await.unwrap().unwrap().task;
    let RunTaskSpec::IntegrationCampaign { children, .. } = spec else {
        panic!("campaign")
    };
    assert_eq!(children.len(), 1);
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn regular_queue_edits_preserve_domain_and_source_checks() {
    use gammaboard::api::runs::{
        self, create_run, parse_run_add_config_toml, parse_task_queue_toml,
    };
    let (_guard, store) = locked_test_store().await;
    let card = "name='regular-validation'\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nname='first'\nkind='sample'\nstop_condition={max_samples=100}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let run = create_run(&store, parse_run_add_config_toml(card).unwrap())
        .await
        .unwrap()
        .run_id;
    let next = "[task]\nname='second'\nkind='sample'\nstop_condition={max_samples=10}\nevaluator={from_name='first'}\n";
    runs::append_tasks(&store, run, parse_task_queue_toml(next).unwrap())
        .await
        .unwrap();
    let invalid = "[task]\nname='different-domain'\nkind='sample'\nstop_condition={max_samples=10}\nevaluator={config={kind='unit',continuous_dims=2}}\n";
    assert!(
        runs::append_tasks(&store, run, parse_task_queue_toml(invalid).unwrap())
            .await
            .unwrap_err()
            .to_string()
            .contains("does not match run domain")
    );
    let missing_command = "[task]\nname='missing-sampler'\nkind='sample'\nstop_condition={max_samples=10}\nsampler={config={kind='process_sampler',command=['/does-not-exist/gammaboard-validation-sampler']}}\n";
    assert!(
        runs::append_tasks(&store, run, parse_task_queue_toml(missing_command).unwrap())
            .await
            .unwrap_err()
            .to_string()
            .contains("command[0]")
    );
    let tasks = store.list_run_tasks(run).await.unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(
        runs::remove_pending_task(&store, run, tasks[0].id)
            .await
            .is_err(),
        "a referenced source cannot be removed"
    );
    let raw = runs::export_task_definition(&store, run, tasks[1].id, false)
        .await
        .unwrap();
    runs::edit_pending_task(&store, run, tasks[1].id, &raw, &raw)
        .await
        .unwrap();
    runs::remove_pending_task(&store, run, tasks[1].id)
        .await
        .unwrap();
    assert_eq!(store.list_run_tasks(run).await.unwrap().len(), 1);
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_child_template_confirmation_survives_browser_json_roundtrip() {
    use gammaboard::api::runs::{create_run, export_run_definition, parse_run_add_config_toml};
    use gammaboard::runners::integration_campaign::IntegrationCampaignRunner;
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let card = "name='template'\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nname='infer'\nkind='sample'\nstop_condition={max_samples=1000}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let parent_card = format!(
        "kind='integration_campaign'\nname='browser-preview'\nstop_condition={{max_total_samples=10000}}\n[[children]]\nname='original'\ncoefficient=1.0\nrun='''{card}'''\n"
    );
    let parent = create_run(&store, parse_run_add_config_toml(&parent_card).unwrap())
        .await
        .unwrap()
        .run_id;
    let task = store.activate_next_run_task(parent).await.unwrap().unwrap();
    IntegrationCampaignRunner::new(store.clone(), parent, task.clone())
        .tick()
        .await
        .unwrap();
    let source = store
        .get_child_runs_for_task(parent, task.id, "integration_campaign")
        .await
        .unwrap()
        .remove(0);
    let toml = export_run_definition(&store, source.run_id).await.unwrap();
    let mut request = json!({"action":"create", "run_id":source.run_id, "label":"copy", "coefficient":1, "toml":toml});
    let preview = store
        .preview_campaign_edit(
            parent,
            task.id,
            &serde_json::from_value(request.clone()).unwrap(),
        )
        .await
        .unwrap();
    let browser_preview = browser_preview_numbers(preview.clone());
    assert_ne!(
        preview, browser_preview,
        "the fixture must exercise changed numeric representations"
    );
    request["expected"] = browser_preview;
    request["request_id"] = json!("browser-create");
    let response = store
        .apply_campaign_edit(
            parent,
            task.id,
            serde_json::from_value(request.clone()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response["created"], "copy");
    assert_eq!(
        store
            .apply_campaign_edit(parent, task.id, serde_json::from_value(request).unwrap())
            .await
            .unwrap(),
        response,
        "retry must remain idempotent after a database JSON roundtrip"
    );
    IntegrationCampaignRunner::new(
        store.clone(),
        parent,
        store.load_run_task(task.id).await.unwrap().unwrap(),
    )
    .tick()
    .await
    .unwrap();
    let children = store
        .get_child_runs_for_task(parent, task.id, "integration_campaign")
        .await
        .unwrap();
    assert_eq!(children.len(), 2);
    let created = children
        .iter()
        .find(|child| child.spawn_label.as_deref() == Some("copy"))
        .unwrap();
    assert_eq!(
        store.list_run_tasks(created.run_id).await.unwrap()[0].name,
        "infer"
    );

    // Real changes still require another preview, even when both payloads have
    // passed through JavaScript and only the requested coefficient changed.
    let mut changed = json!({"action":"create", "label":"different", "coefficient":1, "toml":toml});
    let preview = store
        .preview_campaign_edit(
            parent,
            task.id,
            &serde_json::from_value(changed.clone()).unwrap(),
        )
        .await
        .unwrap();
    changed["expected"] = browser_preview_numbers(preview);
    changed["request_id"] = json!("changed-coefficient");
    changed["coefficient"] = json!(2);
    assert!(
        store
            .apply_campaign_edit(parent, task.id, serde_json::from_value(changed).unwrap())
            .await
            .unwrap_err()
            .to_string()
            .contains("review a fresh preview")
    );
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn campaign_edits_reject_archived_parents_and_adoption_sources() {
    use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let card = "name='archive-source'\n[evaluator]\nkind='unit'\ncontinuous_dims=1\n[[task_queue]]\nname='infer'\nkind='sample'\nstop_condition={max_samples=10}\naccumulator={config='scalar'}\nsampler={config={kind='naive_monte_carlo'}}\n";
    let parent_card = format!(
        "kind='integration_campaign'\nname='archive-parent'\nstop_condition={{max_total_samples=1000}}\n[[children]]\nname='A'\nrun='''{card}'''\n[[children]]\nname='B'\nrun='''{card}'''\n"
    );
    let parent = create_run(&store, parse_run_add_config_toml(&parent_card).unwrap())
        .await
        .unwrap()
        .run_id;
    let source = create_run(&store, parse_run_add_config_toml(card).unwrap())
        .await
        .unwrap()
        .run_id;
    let task = store.list_run_tasks(parent).await.unwrap().remove(0);
    sqlx::query("UPDATE runs SET archived=true WHERE id=$1")
        .bind(source)
        .execute(store.pool())
        .await
        .unwrap();
    let edit =
        serde_json::from_value(json!({"action":"adopt","run_id":source,"label":"extra"})).unwrap();
    assert!(
        store
            .preview_campaign_edit(parent, task.id, &edit)
            .await
            .unwrap_err()
            .to_string()
            .contains("archived")
    );
    sqlx::query("UPDATE runs SET archived=true WHERE id=$1")
        .bind(parent)
        .execute(store.pool())
        .await
        .unwrap();
    let mut edit =
        serde_json::from_value(json!({"action":"create","label":"extra","toml":card})).unwrap();
    assert!(
        store
            .preview_campaign_edit(parent, task.id, &edit)
            .await
            .unwrap_err()
            .to_string()
            .contains("archived")
    );
    edit.request_id = Some("archived-rejected".into());
    assert!(
        store
            .apply_campaign_edit(parent, task.id, edit)
            .await
            .unwrap_err()
            .to_string()
            .contains("archived")
    );
    sqlx::query("UPDATE runs SET archived=false WHERE id=ANY($1)")
        .bind(vec![parent, source])
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(source).await.unwrap();
    store.remove_run(parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn lost_claims_are_capped_and_fail_the_task_without_stranding_its_queue() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 3).await;
    // An evaluator that dies on the same batch every time it claims it.
    for round in 1..=3 {
        store
            .announce_node(&node, &node, &Default::default())
            .await
            .unwrap();
        store
            .set_current_assignment(&node, WorkerRole::Evaluator, run)
            .await
            .unwrap();
        let token = unique_id("lost");
        let claim = store
            .claim_batch(run, &node, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.batch_id, ids[0], "round {round}");
        store.expire_node_lease(&node).await.unwrap();
        assert_eq!(store.reclaim_abandoned_batches(run, 3).await.unwrap(), 1);
    }
    let (state, reason): (String, Option<String>) =
        sqlx::query_as("SELECT state,failure_reason FROM run_tasks WHERE id=$1")
            .bind(task)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert!(
        reason
            .as_deref()
            .unwrap_or("")
            .contains("claim lost 3 times"),
        "{reason:?}"
    );
    // Lost claims are not failed evaluations. Only the failed batch remains.
    let rows: Vec<(i64, String, i32, i32)> = sqlx::query_as(
        "SELECT id,status,reclaim_count,COALESCE(retry_count,0) FROM batches WHERE run_id=$1 ORDER BY id",
    )
    .bind(run)
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(rows, vec![(ids[0], "failed".into(), 3, 0)]);
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(&node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn an_invalid_result_is_refused_as_the_results_fault_without_completing_the_batch() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, ids) = reliability_fixture(&store, 1).await;
    let token = unique_id("invalid");
    store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    let invalid = gammaboard::evaluation::BatchResult::new(
        None,
        gammaboard::evaluation::AccumulatorState::FullVector(
            gammaboard::evaluation::FullVectorAccumulatorState {
                components: vec!["value".into()],
                values_row_major: vec![f64::NAN],
            },
        ),
    );
    let error = store
        .submit_batch_results(ids[0], &node, &token, &invalid, 1.0)
        .await
        .unwrap_err();
    // Retrying cannot help, so the evaluator fails the batch instead.
    assert!(error.is_invalid_result(), "{error}");
    assert!(!error.is_database_error());
    let status: String = sqlx::query_scalar("SELECT status FROM batches WHERE id=$1")
        .bind(ids[0])
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(status, "claimed");
    sqlx::query("DELETE FROM nodes WHERE uuid=$1")
        .bind(&node)
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

/// (id, status, view) of the run's open batches, in id order.
async fn open_batch_views(store: &PgStore, run: i32) -> Vec<(i64, String, Option<String>)> {
    sqlx::query_as(
        "SELECT id, status::text, view_node_uuid FROM batches
         WHERE run_id=$1 AND status IN ('pending','claimed') ORDER BY id",
    )
    .bind(run)
    .fetch_all(store.pool())
    .await
    .unwrap()
}

fn view_of(views: &[(i64, String, Option<String>)], id: i64) -> Option<String> {
    views.iter().find(|row| row.0 == id).unwrap().2.clone()
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn ledger_views_fill_free_slots_claim_oldest_first_and_return_to_the_shared_section() {
    let (_guard, store) = locked_test_store().await;
    // One evaluator, three batches: two fill its view (depth 2), one is shared.
    let (run, task, a, first) = reliability_fixture(&store, 3).await;
    let views = open_batch_views(&store, run).await;
    assert_eq!(view_of(&views, first[0]), Some(a.clone()));
    assert_eq!(view_of(&views, first[1]), Some(a.clone()));
    assert_eq!(view_of(&views, first[2]), None);

    let b = unique_id("view-peer");
    store
        .announce_node(&b, &b, &Default::default())
        .await
        .unwrap();
    store
        .set_current_assignment(&b, WorkerRole::Evaluator, run)
        .await
        .unwrap();
    let batch = Batch::from_iter([Point::new(vec![0.5], Vec::new(), 1.0)]);
    let work = LatentBatch::from_batch(&batch)
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
    // A guided packet is shared even though B has free slots.
    let mut guided = work.clone();
    guided.allow_prefetch = false;
    let guided_id = next_batch_ids(1);
    let outcome = store
        .insert_batches(run, task, false, &guided_id, &[guided])
        .await
        .unwrap();
    assert!(outcome.views.is_empty());
    // A's view is full, so B's two free slots take the first two; the rest is shared.
    let second = next_batch_ids(3);
    let outcome = store
        .insert_batches(run, task, false, &second, &vec![work.clone(); 3])
        .await
        .unwrap();
    assert_eq!(outcome.views, vec![b.clone(), b.clone()]);
    let views = open_batch_views(&store, run).await;
    assert_eq!(view_of(&views, guided_id[0]), None);
    assert_eq!(view_of(&views, second[0]), Some(b.clone()));
    assert_eq!(view_of(&views, second[1]), Some(b.clone()));
    assert_eq!(view_of(&views, second[2]), None);

    // Each claim takes the older of the evaluator's own view head and the
    // shared head, so a view never jumps ahead of older shared work.
    let mut claims = Vec::new();
    for (node, expected) in [
        (&a, first[0]),
        (&a, first[1]),
        (&a, first[2]),
        (&b, guided_id[0]),
        (&b, second[0]),
        (&b, second[1]),
    ] {
        let token = unique_id("view-claim");
        let claim = store
            .claim_batch(run, node, &token)
            .await
            .unwrap()
            .expect("open work must be claimable");
        assert_eq!(claim.batch_id, expected);
        claims.push((claim.batch_id, token));
    }

    // A requeued failure leaves the view: anyone may retry it.
    let (failed, token) = &claims[4];
    assert!(matches!(
        store
            .fail_batch(*failed, &b, token, "view failure", 3)
            .await
            .unwrap(),
        BatchFailOutcome::Requeued { .. }
    ));
    assert_eq!(view_of(&open_batch_views(&store, run).await, *failed), None);

    // A leaving worker returns its claims and its unclaimed view.
    store
        .release_claimed_batches_for_worker(run, &b)
        .await
        .unwrap();
    // A holds three claims, so only B (now empty) gets view slots.
    let outcome = store
        .insert_batches(run, task, false, &next_batch_ids(2), &vec![work.clone(); 2])
        .await
        .unwrap();
    assert_eq!(outcome.views, vec![b.clone(), b.clone()]);
    store
        .release_claimed_batches_for_worker(run, &b)
        .await
        .unwrap();
    let views = open_batch_views(&store, run).await;
    assert!(
        views
            .iter()
            .all(|row| row.1 == "claimed" || row.2.is_none()),
        "a released worker keeps no view: {views:?}"
    );

    // Views age back to the shared section.
    let outcome = store
        .insert_batches(run, task, false, &next_batch_ids(2), &vec![work.clone(); 2])
        .await
        .unwrap();
    assert_eq!(outcome.views, vec![b.clone(), b.clone()]);
    assert_eq!(
        store
            .release_stale_views(run, Duration::from_secs(3600))
            .await
            .unwrap(),
        0
    );
    sqlx::query(
        "UPDATE batches SET created_at=now()-interval '10 seconds'
         WHERE run_id=$1 AND view_node_uuid IS NOT NULL AND status='pending'",
    )
    .bind(run)
    .execute(store.pool())
    .await
    .unwrap();
    assert_eq!(
        store
            .release_stale_views(run, Duration::from_secs(5))
            .await
            .unwrap(),
        2
    );

    // And at once when their evaluator leaves the run.
    let outcome = store
        .insert_batches(run, task, false, &next_batch_ids(2), &vec![work.clone(); 2])
        .await
        .unwrap();
    assert_eq!(outcome.views, vec![b.clone(), b.clone()]);
    store.clear_current_assignment(&b).await.unwrap();
    assert_eq!(
        store
            .release_stale_views(run, Duration::from_secs(3600))
            .await
            .unwrap(),
        2
    );

    // Reclaimed claims of a lapsed evaluator are shared again, even those
    // that came from its view.
    store.expire_node_lease(&a).await.unwrap();
    assert_eq!(store.reclaim_abandoned_batches(run, 3).await.unwrap(), 3);
    let views = open_batch_views(&store, run).await;
    assert!(
        views
            .iter()
            .all(|row| row.1 == "pending" && row.2.is_none()),
        "{views:?}"
    );

    sqlx::query("DELETE FROM nodes WHERE uuid = ANY($1)")
        .bind(vec![a, b])
        .execute(store.pool())
        .await
        .unwrap();
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires postgres with project migrations applied"]
async fn results_are_announced_only_while_the_sampler_waits_or_never_asked() {
    let (_guard, store) = locked_test_store().await;
    let (run, _, node, ids) = reliability_fixture(&store, 3).await;
    let sampler = PgStore::new(store.pool().clone())
        .listen_for_results(run)
        .await
        .unwrap();
    let mut announced = Vec::new();
    for (index, window) in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))]
        .into_iter()
        .enumerate()
    {
        if let Some(window) = window {
            store.await_results(run, window).await.unwrap();
        }
        let token = unique_id("result-wait");
        let claim = store
            .claim_batch(run, &node, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.batch_id, ids[index]);
        store
            .submit_batch_results(claim.batch_id, &node, &token, &empty_batch_result(), 1.0)
            .await
            .unwrap();
        announced.push(
            tokio::time::timeout(Duration::from_millis(500), sampler.wait_for_completed(run))
                .await
                .is_ok(),
        );
    }
    // Without a request (none yet, or emptied by crash recovery) every result
    // is announced. A lapsed request silences them, a current one announces
    // them again.
    assert_eq!(announced, vec![true, false, true]);
    // The request goes with its run. The listener holds one of two connections.
    drop(sampler);
    store.remove_run(run).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM run_result_waiters WHERE run_id=$1")
        .bind(run)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
}
