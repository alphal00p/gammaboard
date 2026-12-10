//! Queue transport, completion ordering, and transactional queue-read regressions.
use super::*;

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn task_training_tuning_persists_validates_and_clears() {
    use gammaboard::core::SamplerQueueTuning;
    use gammaboard::runners::TrainingScheduling;
    let (_guard, store) = locked_test_store().await;
    let (run, task, _, _) = reliability_fixture(&store, 0).await;
    let tuning = SamplerQueueTuning {
        training_scheduling: Some(TrainingScheduling::Guided),
        min_training_batch_eval_ms: Some(7.5),
        ..Default::default()
    };
    gammaboard::api::runs::update_task_queue_tuning(&store, run, task, Some(tuning.clone()))
        .await
        .unwrap();
    let saved = store.load_run_task(task).await.unwrap().unwrap();
    assert_eq!(saved.task.sample_queue_tuning(), Some(&tuning));
    assert!(saved.task_toml.contains("min_training_batch_eval_ms = 7.5"));
    assert!(saved.task_toml.contains("training_scheduling = \"guided\""));
    let invalid = SamplerQueueTuning {
        min_training_batch_eval_ms: Some(-1.0),
        ..tuning.clone()
    };
    assert!(
        gammaboard::api::runs::update_task_queue_tuning(&store, run, task, Some(invalid))
            .await
            .is_err()
    );
    assert_eq!(
        store
            .load_run_task(task)
            .await
            .unwrap()
            .unwrap()
            .task
            .sample_queue_tuning(),
        Some(&tuning)
    );
    gammaboard::api::runs::update_task_queue_tuning(&store, run, task, None)
        .await
        .unwrap();
    assert!(
        store
            .load_run_task(task)
            .await
            .unwrap()
            .unwrap()
            .task
            .sample_queue_tuning()
            .is_none()
    );
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated migrated postgres"]
async fn scheduling_flags_and_worker_identity_survive_queue_and_all_result_reads() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, _) = reliability_fixture(&store, 0).await;
    let ids = next_batch_ids(2);
    let regular = LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], 1.0)]))
        .for_evaluation(gammaboard::AccumulatorConfig::scalar());
    let mut guided = regular.clone();
    guided.allow_prefetch = false;
    store
        .insert_batches(run, task, false, &ids, &[regular, guided])
        .await
        .unwrap();
    for (id, prefetch) in ids.iter().zip([true, false]) {
        let token = unique_id("scheduling");
        let claim = store
            .claim_batch(run, &node, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.batch_id, *id);
        assert_eq!(claim.allow_prefetch, prefetch);
        store
            .submit_batch_results(*id, &node, &token, &empty_batch_result(), 3.0)
            .await
            .unwrap();
    }
    for strict in [false, true] {
        let results = store
            .fetch_completed_batches(run, task, 10, strict, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|r| r.worker_uuid.as_deref() == Some(node.as_str()))
        );
    }
    let results = store
        .fetch_completed_window(run, task, 10, None, ids[1] + 1, &[])
        .await
        .unwrap();
    assert_eq!(results.completed.len(), 2);
    assert!(
        results
            .completed
            .iter()
            .all(|r| r.worker_uuid.as_deref() == Some(node.as_str()))
    );
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated migrated postgres"]
async fn rejected_result_insert_rolls_back_completion_and_can_be_retried() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 1).await;
    let token = unique_id("rejected-result");
    store
        .claim_batch(run, &node, &token)
        .await
        .unwrap()
        .unwrap();
    let constraint = format!("reject_result_{}", ids[0]);
    sqlx::query(&format!(
        "ALTER TABLE batch_results ADD CONSTRAINT {constraint} CHECK (batch_id != {})",
        ids[0]
    ))
    .execute(store.pool())
    .await
    .unwrap();
    let rejected = store
        .submit_batch_results(ids[0], &node, &token, &empty_batch_result(), 1.0)
        .await;
    sqlx::query(&format!(
        "ALTER TABLE batch_results DROP CONSTRAINT {constraint}"
    ))
    .execute(store.pool())
    .await
    .unwrap();
    assert!(rejected.is_err());
    let counts = store
        .get_batch_queue_counts(run, Some(task), None)
        .await
        .unwrap();
    assert_eq!((counts.claimed, counts.completed), (1, 0));
    let results: i64 = sqlx::query_scalar("SELECT count(*) FROM batch_results WHERE batch_id=$1")
        .bind(ids[0])
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(results, 0);
    store
        .submit_batch_results(ids[0], &node, &token, &empty_batch_result(), 2.0)
        .await
        .unwrap();
    let counts = store
        .get_batch_queue_counts(run, Some(task), None)
        .await
        .unwrap();
    assert_eq!((counts.claimed, counts.completed), (0, 1));
    store.remove_run(run).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated migrated postgres"]
async fn controller_child_identity_lookup_does_not_read_batch_state() {
    let (_guard, store) = locked_test_store().await;
    let (parent, task, _, _) = reliability_fixture(&store, 0).await;
    let (other_parent, other_task, _, _) = reliability_fixture(&store, 0).await;
    let mut expected = std::collections::BTreeMap::new();
    for (owner, source_task, kind, label) in [
        (parent, task, "integration_campaign", Some("a")),
        (parent, task, "integration_campaign", Some("b")),
        (parent, task, "integration_campaign", None),
        (parent, task, "parameter_scan", Some("wrong-kind")),
        (
            other_parent,
            other_task,
            "integration_campaign",
            Some("wrong-parent"),
        ),
        (
            parent,
            other_task,
            "integration_campaign",
            Some("wrong-task"),
        ),
    ] {
        let child: i32 = sqlx::query_scalar(
            "INSERT INTO runs(name,point_spec,parent_run_id,parent_task_id,spawn_kind,spawn_label)
             VALUES('identity-child','{}',$1,$2,$3,$4) RETURNING id",
        )
        .bind(owner)
        .bind(source_task)
        .bind(kind)
        .bind(label)
        .fetch_one(store.pool())
        .await
        .unwrap();
        if matches!(label, Some("a" | "b")) {
            expected.insert(label.unwrap().to_owned(), child);
        }
    }
    let mut blocked_batches = store.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE batches IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocked_batches)
        .await
        .unwrap();
    let actual = tokio::time::timeout(
        Duration::from_secs(2),
        store.get_child_run_ids_for_task(parent, task, "integration_campaign"),
    )
    .await
    .expect("controller discovery must not query queue summaries")
    .unwrap();
    assert_eq!(
        actual
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        expected
    );
    blocked_batches.rollback().await.unwrap();
    store.remove_run(parent).await.unwrap();
    store.remove_run(other_parent).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated migrated postgres"]
async fn queue_status_writers_are_independent_and_counts_follow_commits() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 128).await;
    let mut blocker = store.pool().begin().await.unwrap();
    sqlx::query("UPDATE batches SET status='claimed' WHERE id=$1")
        .bind(ids[0])
        .execute(&mut *blocker)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("UPDATE batches SET status='claimed' WHERE id=$1")
            .bind(ids[1])
            .execute(store.pool()),
    )
    .await
    .expect("a different batch must commit independently")
    .unwrap();
    let visible = store
        .get_batch_queue_counts(run, Some(task), None)
        .await
        .unwrap();
    assert_eq!((visible.pending, visible.claimed), (127, 1));
    blocker.rollback().await.unwrap();

    // Keep an input transaction open where COPY would run: committed work must
    // still be claimable and completable, and the new batch stays invisible.
    let mut writer = store.pool().begin().await.unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO batches (run_id, task_id, batch_size) VALUES ($1,$2,1) RETURNING id",
    )
    .bind(run)
    .bind(task)
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    let batch = LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], 1.0)]))
        .for_evaluation(gammaboard::core::AccumulatorConfig::scalar());
    sqlx::query("INSERT INTO batch_inputs (batch_id,latent_batch) VALUES ($1,$2)")
        .bind(id)
        .bind(batch.to_bytes().unwrap())
        .execute(&mut *writer)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        let token = unique_id("counter-claim");
        let claim = store
            .claim_batch(run, &node, &token)
            .await
            .unwrap()
            .unwrap();
        store
            .submit_batch_results(claim.batch_id, &node, &token, &empty_batch_result(), 1.0)
            .await
            .unwrap();
    })
    .await
    .expect("payload writer must not block unrelated queue transitions");
    let visible = store.get_batch_queue_counts(run, None, None).await.unwrap();
    assert_eq!(
        (visible.pending, visible.claimed, visible.completed),
        (126, 1, 1),
        "uncommitted inputs must not affect visible counts"
    );
    writer.commit().await.unwrap();
    let progress = store.get_run_progress(run).await.unwrap().unwrap();
    assert_eq!(
        (
            progress.total_batches,
            progress.pending_batches,
            progress.claimed_batches,
            progress.completed_batches
        ),
        (129, 127, 1, 1)
    );

    let mut transaction = store.pool().begin().await.unwrap();
    sqlx::query("UPDATE batches SET status='completed' WHERE run_id=$1")
        .bind(run)
        .execute(&mut *transaction)
        .await
        .unwrap();
    let visible = store.get_batch_queue_counts(run, None, None).await.unwrap();
    assert_eq!(
        (visible.pending, visible.claimed, visible.completed),
        (127, 1, 1)
    );
    sqlx::query("SAVEPOINT after_update")
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM batches WHERE run_id=$1")
        .bind(run)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("ROLLBACK TO after_update")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    let visible = store.get_batch_queue_counts(run, None, None).await.unwrap();
    assert_eq!(
        (visible.pending, visible.claimed, visible.completed),
        (0, 0, 129)
    );
    store.remove_run(run).await.unwrap();
    let removed = store.get_batch_queue_counts(run, None, None).await.unwrap();
    assert_eq!(
        (
            removed.pending,
            removed.claimed,
            removed.completed,
            removed.failed
        ),
        (0, 0, 0, 0)
    );
}

#[tokio::test]
#[ignore = "requires isolated migrated postgres"]
async fn queue_reads_agree_after_rollback_failure_cleanup_and_empty_runs() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, _, ids) = reliability_fixture(&store, 8).await;
    let (empty_run, _, _, _) = reliability_fixture(&store, 0).await;
    let mut tx = store.pool().begin().await.unwrap();
    sqlx::query("UPDATE batches SET status='claimed' WHERE run_id=$1")
        .bind(run)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE batches SET status='completed' WHERE run_id=$1")
        .bind(run)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    for (id, status) in ids.iter().zip([
        "pending",
        "pending",
        "claimed",
        "claimed",
        "completed",
        "completed",
        "failed",
        "failed",
    ]) {
        sqlx::query("UPDATE batches SET status=$2,batch_size=3 WHERE id=$1")
            .bind(id)
            .bind(status)
            .execute(store.pool())
            .await
            .unwrap();
    }
    let counts = store
        .get_batch_queue_counts(run, Some(task), Some(ids[4]))
        .await
        .unwrap();
    assert_eq!(
        (
            counts.pending,
            counts.claimed,
            counts.completed,
            counts.failed
        ),
        (2, 2, 1, 2)
    );
    let other_task = store
        .get_batch_queue_counts(empty_run, Some(task), None)
        .await
        .unwrap();
    assert_eq!(
        (
            other_task.pending,
            other_task.claimed,
            other_task.completed,
            other_task.failed
        ),
        (0, 0, 0, 0)
    );
    for cleaned in [false, true] {
        if cleaned {
            sqlx::query("DELETE FROM batches WHERE run_id=$1")
                .bind(run)
                .execute(store.pool())
                .await
                .unwrap();
        }
        let runs = store.get_all_runs().await.unwrap();
        for id in [run, empty_run] {
            let expected = if id == run && !cleaned {
                (8, 24, 2, 2, 2, 2)
            } else {
                (0, 0, 0, 0, 0, 0)
            };
            let listed = runs.iter().find(|r| r.run_id == id).unwrap();
            let detail = store.get_run_progress(id).await.unwrap().unwrap();
            for row in [listed, &detail] {
                assert_eq!(
                    (
                        row.total_batches,
                        row.total_samples,
                        row.pending_batches,
                        row.claimed_batches,
                        row.completed_batches,
                        row.failed_batches
                    ),
                    expected
                );
            }
            let snapshot = gammaboard::api::performance::snapshot(&store, id)
                .await
                .unwrap();
            assert_eq!(
                snapshot.queue,
                serde_json::json!({
                    "total_batches":expected.0, "total_samples":expected.1,
                    "pending_batches":expected.2, "claimed_batches":expected.3,
                    "completed_batches":expected.4, "failed_batches":expected.5,
                })
            );
            let counts = store.get_batch_queue_counts(id, None, None).await.unwrap();
            assert_eq!(
                (
                    counts.pending,
                    counts.claimed,
                    counts.completed,
                    counts.failed
                ),
                (expected.2, expected.3, expected.4, expected.5)
            );
        }
    }
    store.remove_run(run).await.unwrap();
    store.remove_run(empty_run).await.unwrap();
}

#[cfg(feature = "symbolica")]
#[tokio::test]
#[ignore = "requires an isolated migrated postgres database"]
async fn histogram_layout_is_shared_per_task_and_removed_with_its_results() {
    use gammaboard::{AccumulatorState, GammaLoopAccumulatorState};
    use serde_json::json;
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 2).await;
    use gammaboard::evaluation::observables::{
        BatchContribution, Event, ObservableBundleDefinition,
    };
    let settings = serde_json::from_value(json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},
        "observables":{"h_002":{"quantity":"x","title":"duplicate","x_min":0.0,"x_max":1.0,"n_bins":2},"h_010":{"quantity":"x","title":"duplicate","x_min":0.0,"x_max":1.0,"n_bins":2}}})).unwrap();
    let definition = ObservableBundleDefinition::new(&settings).unwrap();
    let mut worker = definition.worker();
    let event = Event::<f64>::new(
        vec![],
        vec![[4., 0.5, 0., 0.].into()],
        vec![],
        vec![1],
        1.0_f64.into(),
        Default::default(),
    )
    .unwrap();
    worker.accumulate_sample(&[vec![event]], &1.0).unwrap();
    let mut state = GammaLoopAccumulatorState {
        observable_batch: Some(BatchContribution {
            definition,
            delta: worker.take_delta(),
        }),
        ..Default::default()
    };
    state
        .estimate
        .ingest_vector(&[1., 0.], &Point::new(vec![0.5], vec![], 1.))
        .unwrap();
    let result = gammaboard::BatchResult::new(None, AccumulatorState::Gammaloop(Box::new(state)));
    for id in &ids {
        let token = unique_id("schema-claim");
        assert_eq!(
            store
                .claim_batch(run, &node, &token)
                .await
                .unwrap()
                .unwrap()
                .batch_id,
            *id
        );
        store
            .submit_batch_results(*id, &node, &token, &result, 1.)
            .await
            .unwrap();
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM batch_accumulator_schemas WHERE task_id=$1")
            .bind(task)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(count, 1, "identical layouts must be registered only once");
    for batch in store
        .fetch_completed_batches(run, task, 10, true, None)
        .await
        .unwrap()
    {
        assert_eq!(
            batch.result.accumulator.to_json().unwrap(),
            result.accumulator.to_json().unwrap()
        );
    }
    for batch in store
        .fetch_completed_window(run, task, 10, None, ids[1] + 1, &[])
        .await
        .unwrap()
        .completed
    {
        assert_eq!(
            batch.accumulator.decode().unwrap().to_json().unwrap(),
            result.accumulator.to_json().unwrap()
        );
    }
    store.remove_run(run).await.unwrap();
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM batch_accumulator_schemas WHERE task_id=$1")
            .bind(task)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
#[ignore = "requires an isolated migrated postgres database"]
async fn compact_results_prefetch_past_holes_and_signal_completion() {
    let (_guard, store) = locked_test_store().await;
    let (run, task, node, ids) = reliability_fixture(&store, 3).await;
    let listening = store.clone().listen_for_results(run).await.unwrap();
    let mut tokens = Vec::new();
    for expected in &ids {
        let token = unique_id("payload-claim");
        assert_eq!(
            store
                .claim_batch(run, &node, &token)
                .await
                .unwrap()
                .unwrap()
                .batch_id,
            *expected
        );
        tokens.push(token);
    }
    store
        .submit_batch_results(ids[1], &node, &tokens[1], &empty_batch_result(), 1.0)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), listening.wait_for_completed(run))
        .await
        .unwrap()
        .unwrap();
    let compact: bool = sqlx::query_scalar(
        "SELECT accumulator_payload IS NOT NULL FROM batch_results WHERE batch_id=$1",
    )
    .bind(ids[1])
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(compact);
    store
        .submit_batch_results(ids[2], &node, &tokens[2], &empty_batch_result(), 1.0)
        .await
        .unwrap();
    assert!(
        store
            .fetch_completed_batches(run, task, 10, true, None)
            .await
            .unwrap()
            .is_empty()
    );
    let window = store
        .fetch_completed_window(run, task, 10, None, ids[2] + 1, &[])
        .await
        .unwrap();
    assert_eq!(window.batch_ids, ids);
    assert_eq!(
        window
            .completed
            .iter()
            .map(|b| b.batch_id)
            .collect::<Vec<_>>(),
        ids[1..]
    );
    for batch in window.completed {
        assert_eq!(
            batch.accumulator.decode().unwrap().to_json().unwrap(),
            empty_batch_result().accumulator.to_json().unwrap()
        );
    }
    let cached = store
        .fetch_completed_window(run, task, 10, None, ids[2] + 1, &ids[1..])
        .await
        .unwrap();
    assert_eq!(
        cached.batch_ids,
        ids[..1],
        "beyond the first unfinished batch only uncached results are listed"
    );
    assert!(
        cached.completed.is_empty(),
        "cached payloads must not cross the connection again"
    );
    store
        .submit_batch_results(ids[0], &node, &tokens[0], &empty_batch_result(), 1.0)
        .await
        .unwrap();
    let settled = store
        .fetch_completed_window(run, task, 10, None, ids[2] + 1, &ids[1..])
        .await
        .unwrap();
    assert_eq!(
        settled.batch_ids, ids,
        "a settled window lists every batch in order"
    );
    assert_eq!(
        settled
            .completed
            .iter()
            .map(|b| b.batch_id)
            .collect::<Vec<_>>(),
        ids[..1]
    );
    let all = store
        .fetch_completed_batches(run, task, 10, true, None)
        .await
        .unwrap();
    assert_eq!(all.iter().map(|b| b.batch_id).collect::<Vec<_>>(), ids);
    let bounded = store
        .fetch_completed_window(run, task, 10, None, ids[1], &[])
        .await
        .unwrap();
    assert_eq!(
        bounded.batch_ids,
        ids[..1],
        "unsettled insert boundaries must be applied in SQL"
    );
    drop(listening);
    store.remove_run(run).await.unwrap();
}
