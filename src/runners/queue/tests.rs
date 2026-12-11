use super::*;
use crate::core::EvaluationBatch;
use crate::evaluation::{Batch, Point};
use crate::sampling::LatentBatch;
use crate::test_support::RecordingStore;

#[tokio::test(start_paused = true)]
async fn committed_round_wakes_early_without_unbounded_broadcasts_or_waits() {
    let store = RecordingStore::default();
    let ready = Arc::new(Notify::new());
    let committed = Arc::new(AtomicUsize::new(0));
    let target = Arc::new(AtomicUsize::new(8));
    let evaluators = Arc::new(AtomicUsize::new(0));
    let views = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let notifier = tokio::spawn(notify_committed_work(
        store.clone(),
        1,
        ready.clone(),
        committed.clone(),
        target.clone(),
        evaluators.clone(),
        views.clone(),
    ));
    let commit = |count| {
        committed.fetch_add(count, Ordering::Release);
        ready.notify_one();
    };
    let hints = || *store.work_notifications.lock().unwrap();
    commit(4);
    tokio::task::yield_now().await;
    assert_eq!(hints(), 0, "wait for the rest of the initial worker round");
    commit(4);
    tokio::task::yield_now().await;
    assert_eq!(hints(), 1, "a complete round needs no timer delay");
    commit(8);
    tokio::task::yield_now().await;
    assert_eq!(
        hints(),
        1,
        "coalesce a burst rather than broadcasting per bundle"
    );
    tokio::time::advance(Duration::from_millis(2)).await;
    tokio::task::yield_now().await;
    assert_eq!(hints(), 2);
    target.store(128, Ordering::Relaxed);
    commit(4);
    tokio::task::yield_now().await;
    assert_eq!(hints(), 2);
    tokio::time::advance(Duration::from_millis(2)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        hints(),
        3,
        "an incomplete round still wakes after the bounded wait"
    );
    ready.notify_one();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_eq!(hints(), 3, "stale permits must not cause empty broadcasts");
    target.store(1, Ordering::Relaxed);
    commit(1);
    tokio::task::yield_now().await;
    assert_eq!(
        hints(),
        4,
        "single-packet work wakes immediately after idle"
    );
    // Until the evaluator count is known, every hint wakes everyone. Then a
    // small refill asks only about twice its batches, plus a floor, to claim.
    assert!(
        store
            .work_hints
            .lock()
            .unwrap()
            .iter()
            .all(|hint| *hint == crate::core::WorkHint::ALL)
    );
    evaluators.store(128, Ordering::Relaxed);
    tokio::time::advance(Duration::from_millis(2)).await;
    commit(1);
    tokio::task::yield_now().await;
    assert_eq!(hints(), 5);
    let last_hint = || store.work_hints.lock().unwrap().last().unwrap().clone();
    let hint = last_hint();
    assert_eq!(hint, crate::core::WorkHint::for_refill(1, 128, Vec::new()));
    assert!((hint.claim_share - 10.0 / 128.0).abs() < 1e-12);
    // Batches in views name their evaluators; only the rest are shared.
    tokio::time::advance(Duration::from_millis(2)).await;
    views
        .lock()
        .unwrap()
        .extend(["a".to_owned(), "b".to_owned()]);
    commit(2);
    tokio::task::yield_now().await;
    assert_eq!(hints(), 6);
    let hint = last_hint();
    assert_eq!(hint.views, ["a", "b"]);
    assert_eq!(hint.claim_share, 0.0, "no shared batch, no extra claimers");
    tokio::time::advance(Duration::from_millis(2)).await;
    views.lock().unwrap().push("c".to_owned());
    commit(3);
    tokio::task::yield_now().await;
    let hint = last_hint();
    assert_eq!(hint.views, ["c"]);
    assert!((hint.claim_share - 12.0 / 128.0).abs() < 1e-12);
    notifier.abort();
}

#[test]
fn work_hint_shares_round_trip_and_default_to_everyone() {
    use crate::core::WorkHint;
    assert_eq!(WorkHint::for_refill(4, 12, Vec::new()), WorkHint::ALL);
    assert_eq!(WorkHint::for_refill(64, 128, Vec::new()), WorkHint::ALL);
    let share = WorkHint::for_refill(2, 128, Vec::new());
    assert!((share.claim_share - 12.0 / 128.0).abs() < 1e-12);
    let [payload] = share.payloads().try_into().unwrap();
    let parsed = WorkHint::from_payload(&payload);
    assert!((parsed.claim_share - share.claim_share).abs() < 1e-6);
    assert!(parsed.views.is_empty());
    assert_eq!(WorkHint::ALL.payloads(), [""]);
    // Older samplers send an empty payload; malformed hints wake everyone.
    for payload in [
        "",
        "claim=",
        "claim=nan",
        "claim=0",
        "claim=-1",
        "claim=1.5",
        "claim=0.5;views=",
        "claim=0.5;other=x",
        "claim=0.5;views=a;views=b",
        "other",
    ] {
        assert_eq!(WorkHint::from_payload(payload), WorkHint::ALL, "{payload}");
    }
    assert!(WorkHint::ALL.should_claim("anyone"));

    // Named views always claim; with nothing shared, nobody else does.
    let named = WorkHint::for_refill(0, 128, vec!["a".into(), "b".into()]);
    let [payload] = named.payloads().try_into().unwrap();
    assert_eq!(payload, "claim=0.000000;views=a,b");
    let parsed = WorkHint::from_payload(&payload);
    assert_eq!(parsed, named);
    assert!(parsed.should_claim("a") && parsed.should_claim("b"));
    assert!((0..100).all(|_| !parsed.should_claim("c")));

    // Long view lists are split below PostgreSQL's 8000-byte payload limit,
    // and only the first part carries the shared claim share.
    let views: Vec<String> = (0..400).map(|i| format!("{i:036}")).collect();
    let many = WorkHint::for_refill(3, 1000, views.clone());
    let payloads = many.payloads();
    assert_eq!(payloads.len(), 3);
    assert!(payloads.iter().all(|payload| payload.len() < 8000));
    let parts: Vec<_> = payloads.iter().map(|p| WorkHint::from_payload(p)).collect();
    assert!((parts[0].claim_share - many.claim_share).abs() < 1e-6);
    assert!(parts[1..].iter().all(|part| part.claim_share == 0.0));
    let rejoined: Vec<String> = parts.into_iter().flat_map(|part| part.views).collect();
    assert_eq!(rejoined, views);
}

fn latent_batch_with_weight(weight: f64) -> EvaluationBatch {
    let batch = Batch::from_iter([Point::new(vec![weight], vec![], weight)]);
    LatentBatch::from_batch(&batch).for_evaluation(crate::core::AccumulatorConfig::scalar())
}

fn test_insert_bundle(ids: &[i64]) -> Arc<InsertBundle> {
    Arc::new(InsertBundle {
        batch_ids: ids.to_vec(),
        batches: ids
            .iter()
            .map(|&id| latent_batch_with_weight(id as f64))
            .collect(),
        requires_training_values: true,
    })
}

fn recording_queue(store: RecordingStore) -> SamplerQueue<RecordingStore> {
    SamplerQueue::new(
        store,
        1,
        1,
        SamplerQueueConfig {
            training_scheduling: Default::default(),
            min_training_batch_eval_ms: default_min_training_batch_eval_ms(),
            max_generation_size: default_max_generation_size(),
            target_batch_eval_ms: 500.0,

            max_batch_size: 4096,
            fixed_batch_size: None,

            max_batches_per_tick: 16,
            max_insert_bundle_size: 1,
            max_concurrent_insert_tasks: 2,
            completed_batch_fetch_limit: 16,
            max_batch_retries: 3,
            max_batch_reclaims: 10,
        },
        SamplerQueueCheckpoint {
            batch_size_current: 128,
            ..SamplerQueueCheckpoint::default()
        },
        tokio::runtime::Handle::current(),
    )
}

#[tokio::test]
async fn result_waits_are_requested_only_while_batches_are_out_and_renewed_near_expiry() {
    let store = RecordingStore::default();
    let mut queue = recording_queue(store.clone());
    let requests = || store.result_waits.lock().unwrap().len();
    async fn settle(queue: &mut SamplerQueue<RecordingStore>) {
        if let Some(task) = queue.result_wait_task.take() {
            task.await.unwrap();
        }
    }
    // Nothing produced yet, so nothing to wait for.
    queue.waiting_for_results();
    settle(&mut queue).await;
    assert_eq!(requests(), 0);

    queue.checkpoint.last_produced_batch_id = Some(10);
    let revision = queue.result_revision.load(Ordering::Relaxed);
    queue.waiting_for_results();
    settle(&mut queue).await;
    assert_eq!(requests(), 1);
    // Results committed before the request took effect were not announced.
    assert!(queue.result_revision.load(Ordering::Relaxed) > revision);

    // A waiting sampler renews only when the window is nearly over.
    queue.waiting_for_results();
    settle(&mut queue).await;
    assert_eq!(requests(), 1);
    queue.result_wait_until = Some(Instant::now() + Duration::from_millis(50));
    queue.waiting_for_results();
    settle(&mut queue).await;
    assert_eq!(requests(), 2);

    // Once every produced batch was taken, it stops asking.
    queue.fetch_cursor = Some(10);
    queue.result_wait_until = None;
    queue.waiting_for_results();
    settle(&mut queue).await;
    assert_eq!(requests(), 2);
}

#[tokio::test]
async fn committed_work_target_covers_prefetch_but_not_more_than_the_queued_work() {
    for (packets, expected) in [(1, 1), (8, 8), (100, 16)] {
        let mut queue = recording_queue(RecordingStore::default());
        queue.cached_active_evaluator_count = Some(8);
        queue.ingest(vec![latent_batch_with_weight(1.0); packets], false);
        assert_eq!(queue.work_hint_target.load(Ordering::Relaxed), expected);
        queue.flush().await.unwrap();
    }
}

#[tokio::test]
async fn live_fixed_batch_override_preserves_other_defaults() {
    let base = recording_queue(RecordingStore::default()).config().clone();
    let mut config = base.clone();
    let tuning: SamplerQueueTuning = serde_json::from_value(serde_json::json!({
        "fixed_batch_size": 512, "max_batch_size": 1024
    }))
    .unwrap();
    tuning.validate().unwrap();
    config.apply_tuning(&tuning);
    assert_eq!(config.fixed_batch_size, Some(512));
    assert_eq!(config.max_batch_size, 1024);
    let mut restored = base.clone();
    restored.apply_tuning(&SamplerQueueTuning::default());
    assert_eq!(restored, base);
    let invalid: SamplerQueueTuning =
        serde_json::from_value(serde_json::json!({"fixed_batch_size": 0})).unwrap();
    assert!(invalid.validate().is_err());
}

#[tokio::test]
async fn training_tuning_inherits_defaults_and_round_trips_policy() {
    let base = recording_queue(RecordingStore::default()).config().clone();
    let tuning: SamplerQueueTuning = serde_json::from_value(serde_json::json!({
        "training_scheduling": "uniform", "min_training_batch_eval_ms": 0.0
    }))
    .unwrap();
    tuning.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&tuning).unwrap()["training_scheduling"],
        "uniform"
    );
    let mut config = base.clone();
    config.apply_tuning(&tuning);
    assert_eq!(
        config.training_scheduling,
        super::super::TrainingScheduling::Uniform
    );
    assert_eq!(config.min_training_batch_eval_ms, 0.0);
    assert_eq!(config.target_batch_eval_ms, base.target_batch_eval_ms);
    let mut restored = base.clone();
    restored.apply_tuning(&SamplerQueueTuning::default());
    assert_eq!(restored, base);

    // Both keys are optional in a queue configuration.
    let mut omitted = serde_json::to_value(&base).unwrap();
    omitted
        .as_object_mut()
        .unwrap()
        .remove("min_training_batch_eval_ms");
    omitted
        .as_object_mut()
        .unwrap()
        .remove("training_scheduling");
    let omitted: SamplerQueueConfig = serde_json::from_value(omitted).unwrap();
    assert_eq!(omitted.min_training_batch_eval_ms, 2.0);
    assert_eq!(
        omitted.training_scheduling,
        super::super::TrainingScheduling::Auto
    );
    let encoded = toml::to_string(&tuning).unwrap();
    assert!(encoded.contains("uniform"));
    assert_eq!(
        toml::from_str::<SamplerQueueTuning>(&encoded).unwrap(),
        tuning
    );
    for bad in [f64::NAN, f64::INFINITY, -0.1] {
        let invalid = SamplerQueueTuning {
            min_training_batch_eval_ms: Some(bad),
            ..Default::default()
        };
        assert!(invalid.validate().is_err());
    }
    for bad in ["nan", "inf", "-0.1"] {
        let encoded = format!(
            "{}\nmin_training_batch_eval_ms = {bad}\n",
            toml::to_string(&base)
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("min_training_batch_eval_ms"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(toml::from_str::<SamplerQueueConfig>(&encoded).is_err());
    }
}

#[tokio::test]
async fn configurable_useful_floor_applies_to_both_training_policies_only() {
    for mode in [
        super::super::TrainingScheduling::Uniform,
        super::super::TrainingScheduling::Guided,
    ] {
        let mut queue = recording_queue(RecordingStore::default());
        queue.cached_active_evaluator_count = Some(8);
        queue.checkpoint.batch_size_current = 4096;
        queue.config.training_scheduling = mode;
        queue.config.min_training_batch_eval_ms = 10.0;
        queue.eval_ms_per_sample.observe_batch(10.0, 1000); // 0.01 ms/sample
        queue.begin_training_draw(5000, Some(5000));
        assert_eq!(queue.production_batch_size(Some(5000)), 1000);
        queue.config.min_training_batch_eval_ms = 1000.0; // target caps floor at 500 ms
        assert_eq!(queue.config.effective_min_training_batch_eval_ms(), 500.0);
        assert_eq!(queue.production_batch_size(Some(5000)), 4096); // batch cap wins
        queue.config.min_training_batch_eval_ms = 0.0;
        assert!(queue.production_batch_size(Some(5000)) < 1000);
        queue.begin_training_draw(5000, None);
        assert!(!queue.guided_training());
        assert_eq!(queue.production_batch_size(None), 4096);
        queue.config.fixed_batch_size = Some(100);
        queue.checkpoint.batch_size_current = 100;
        queue.begin_training_draw(5000, Some(5000));
        assert!(!queue.guided_training());
        assert_eq!(queue.production_batch_size(Some(5000)), 100);
    }
}

#[tokio::test]
async fn fixed_batches_survive_adaptation_and_config_updates() {
    let mut queue = recording_queue(RecordingStore::default());
    let mut config = queue.config().clone();
    config.fixed_batch_size = Some(256);
    queue.apply_config(config.clone());
    assert_eq!(queue.current_batch_size(), 256);
    queue.eval_ms_per_sample.observe_batch(10000.0, 16);
    queue.tune_batch_size();
    assert_eq!(queue.current_batch_size(), 256);
    config.max_batch_size = 128;
    queue.apply_config(config);
    assert_eq!(queue.current_batch_size(), 128);
}

#[tokio::test]
async fn stopping_waits_for_cleanup_before_allowing_checkpoint_or_removal() {
    let mut queue = recording_queue(RecordingStore::default());
    let (release, blocked) = tokio::sync::oneshot::channel();
    queue.pending_completed_cleanup = Some(crate::runners::ready_task::spawn_test(async move {
        blocked.await.expect("cleanup was released");
        Ok(Duration::ZERO)
    }));
    let finish = queue.finish_background_maintenance();
    tokio::pin!(finish);
    tokio::select! {
        biased;
        result = &mut finish => panic!("cleanup still holds database locks: {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    release.send(()).unwrap();
    finish
        .await
        .expect("cleanup finished before shutdown continued");
}

#[tokio::test]
async fn saturated_cleanup_continues_bounded_chunks_without_an_idle_interval() {
    let store = RecordingStore::default();
    *store.checkpoints.lock().unwrap() = Some(Default::default());
    *store.cleanup_sizes.lock().unwrap() = [
        COMPLETED_CLEANUP_BATCH_LIMIT as u64,
        COMPLETED_CLEANUP_BATCH_LIMIT as u64,
        1,
    ]
    .into();
    let mut queue = recording_queue(store.clone());
    queue.checkpoint.last_completed_batch_id = Some(123);
    for _ in 0..3 {
        queue.ensure_completed_cleanup_if_due();
        let job = queue
            .pending_completed_cleanup
            .take()
            .expect("the next bounded chunk starts immediately");
        queue.consume_completed_cleanup_task(job).await.unwrap();
    }
    queue.ensure_completed_cleanup_if_due();
    assert!(
        queue.pending_completed_cleanup.is_none(),
        "return to normal cadence after catching up"
    );
    assert_eq!(
        store
            .checkpoints
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .events
            .iter()
            .filter(|e| **e == "cleanup")
            .count(),
        3
    );
}

#[tokio::test]
async fn io_metrics_use_operation_durations_not_collection_time() {
    let mut queue = recording_queue(RecordingStore::default());
    queue
        .consume_insert_task(PendingInsertTask {
            first_batch_id: 1,
            bundle: test_insert_bundle(&[1, 2]),
            retry_attempt: 0,
            batch_count: 2,
            local_pending_at_start: 2,
            db_pending_at_start: Some(0),
            handle: Some(crate::runners::ready_task::spawn_test(async {
                Ok(InsertBatchesMetrics {
                    end_to_end_ms: 24.0,
                    ..Default::default()
                })
            })),
        })
        .await
        .expect("insert completed");
    queue
        .consume_processed_fetch_task(crate::runners::ready_task::spawn_test(async {
            Ok((
                crate::core::CompletedWindow::default(),
                Duration::from_millis(7),
            ))
        }))
        .await
        .expect("fetch completed");
    let cleanup = queue
        .consume_completed_cleanup_task(crate::runners::ready_task::spawn_test(async {
            Ok(Duration::from_millis(11))
        }))
        .await
        .expect("cleanup completed");
    assert_eq!(cleanup, Duration::from_millis(11));
    let metrics = queue.take_metrics_snapshot();
    assert_eq!(metrics.insert_bundle_ms.mean, Some(24.0));
    assert_eq!(metrics.insert_bundle_ms_per_batch.mean, Some(12.0));
    assert_eq!(metrics.fetch_completed_ms.mean, Some(7.0));
    assert_eq!(queue.take_metrics_snapshot().insert_bundle_ms.count, 0);
}

#[tokio::test]
async fn enqueue_fills_free_slots_without_exceeding_the_bound() {
    let store = RecordingStore::default();
    let mut queue = recording_queue(store.clone());
    queue.ingest(vec![latent_batch_with_weight(1.0)], true);
    queue.ingest(vec![latent_batch_with_weight(2.0)], true);
    assert_eq!(queue.pending_insert_tasks.len(), 2);
    queue.ingest(vec![latent_batch_with_weight(3.0)], true);
    assert_eq!(queue.pending_insert_tasks.len(), 3);
    assert!(queue.pending_insert.is_empty());
    // No main-loop reap/refill is needed to start the third queued job.
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.recorded_inserts().len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    queue.flush().await.unwrap();
    assert_eq!(store.recorded_inserts().len(), 3);
}

#[tokio::test]
async fn completed_fetch_handle_does_not_keep_io_busy() {
    let mut queue = recording_queue(RecordingStore::default());
    queue.ensure_processed_prefetch();
    while !queue
        .pending_processed_fetch
        .as_ref()
        .unwrap()
        .is_finished()
    {
        tokio::task::yield_now().await;
    }
    let occupied = queue.busy.snapshot().io_seconds;
    tokio::task::yield_now().await;
    assert_eq!(queue.busy.snapshot().io_seconds, occupied);
    queue.drain_finished_processed_fetch().await.unwrap();
    assert_eq!(queue.busy.snapshot().io_seconds, occupied);
}

#[tokio::test]
async fn concurrent_insert_tasks_keep_batch_ids_in_production_order() {
    let mut store = RecordingStore::default();
    let commit_first = store.block_first_insert();
    let mut queue = recording_queue(store.clone());

    queue.ingest(
        vec![latent_batch_with_weight(1.0), latent_batch_with_weight(2.0)],
        true,
    );
    store.inserted.notified().await;
    assert_eq!(
        store.recorded_inserts()[0].0,
        2.0,
        "second insert commits first"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while *store.work_notifications.lock().unwrap() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("committed work must wake evaluators while an earlier insert is blocked");
    commit_first.notify_one();
    queue.flush().await.expect("queue flush");
    tokio::time::timeout(Duration::from_secs(2), async {
        while *store.work_notifications.lock().unwrap() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let notifications = *store.work_notifications.lock().unwrap();
    queue.flush().await.unwrap();
    assert_eq!(*store.work_notifications.lock().unwrap(), notifications);

    let recorded = store.recorded_inserts();
    assert_eq!(recorded.len(), 2);

    let first_ids = recorded
        .iter()
        .find(|(weight, _)| *weight == 1.0)
        .expect("first logical batch")
        .1
        .clone();
    let second_ids = recorded
        .iter()
        .find(|(weight, _)| *weight == 2.0)
        .expect("second logical batch")
        .1
        .clone();

    assert_eq!(first_ids.len(), 1);
    assert_eq!(second_ids.len(), 1);
    assert!(
        first_ids[0] < second_ids[0],
        "production-order batch ids must stay monotonic: first={:?} second={:?}",
        first_ids,
        second_ids
    );
}

#[tokio::test]
async fn aborted_insert_retries_exact_payload_and_ids_without_advancing_or_poisoning_queue() {
    let store = RecordingStore::default();
    *store.insert_errors.lock().unwrap() = ["55P03", "40P01", "40001"]
        .into_iter()
        .map(|code| StoreError::RetryableTransaction {
            sqlstate: code.into(),
            message: "test rollback".into(),
        })
        .collect();
    let mut queue = recording_queue(store.clone());
    queue.config.max_insert_bundle_size = 2;
    queue.ingest(
        vec![
            latent_batch_with_weight(3.5),
            latent_batch_with_weight(7.25),
        ],
        true,
    );
    let ids = queue.pending_insert_tasks[0].bundle.batch_ids.clone();
    for code in ["55P03", "40P01", "40001"] {
        let error = tokio::time::timeout(Duration::from_secs(5), queue.flush())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::RetryableTransaction { sqlstate, .. } if sqlstate == code)
        );
        assert!(error.is_database_error());
        assert!(!error.is_retry_activation());
        assert!(queue.insert_error.is_none());
        assert_eq!(queue.pending_insert_tasks.len(), 1);
        assert_eq!(queue.pending_insert_tasks[0].bundle.batch_ids, ids);
        assert_eq!(queue.checkpoint.last_produced_batch_id, ids.last().copied());
        assert_eq!(queue.checkpoint.last_completed_batch_id, None);
    }
    // Even if a later bundle has finished evaluating, the uncommitted retry
    // remains an ordering barrier and cannot be skipped by aggregation.
    let later = next_batch_ids(1)[0];
    *store.completed_ids.lock().unwrap() = vec![later];
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert!(queue.take_ready_processed().is_empty());
    queue.last_fetch_at = Instant::now();
    queue.ensure_processed_prefetch();
    assert!(
        queue.pending_processed_fetch.is_none(),
        "an unfinished hole must not trigger a tight polling loop"
    );
    tokio::time::timeout(Duration::from_secs(5), queue.flush())
        .await
        .unwrap()
        .unwrap();
    assert!(queue.pending_insert_tasks.is_empty());
    assert_eq!(store.recorded_inserts().len(), 1);
    let attempts = store.insert_attempts.lock().unwrap();
    assert_eq!(attempts.len(), 4);
    assert!(attempts.iter().all(|attempt| attempt == &attempts[0]));
    assert_eq!(attempts[0].0, ids);
    assert!(attempts[0].2);
}

#[test]
fn insert_retries_back_off_without_exceeding_five_seconds() {
    assert_eq!(insert_retry_delay(0), Duration::ZERO);
    assert!(insert_retry_delay(1) >= Duration::from_millis(100));
    assert!(insert_retry_delay(2) >= Duration::from_millis(200));
    assert_eq!(insert_retry_delay(u32::MAX), Duration::from_secs(5));
}

#[tokio::test]
async fn aborted_flush_settles_other_writes_before_leaving_retry_dormant() {
    let mut queue = recording_queue(RecordingStore::default());
    let (release, pending) = tokio::sync::oneshot::channel();
    let rejected = crate::runners::ready_task::spawn_test(async {
        Err(StoreError::RetryableTransaction {
            sqlstate: "55P03".into(),
            message: "lock timeout".into(),
        })
    });
    while !rejected.is_finished() {
        tokio::task::yield_now().await;
    }
    queue.pending_insert_tasks.push(PendingInsertTask {
        first_batch_id: 1,
        batch_count: 1,
        local_pending_at_start: 2,
        db_pending_at_start: None,
        bundle: test_insert_bundle(&[1]),
        retry_attempt: 0,
        handle: Some(rejected),
    });
    queue.pending_insert_tasks.push(PendingInsertTask {
        first_batch_id: 2,
        batch_count: 1,
        local_pending_at_start: 2,
        db_pending_at_start: None,
        bundle: test_insert_bundle(&[2]),
        retry_attempt: 0,
        handle: Some(crate::runners::ready_task::spawn_test(async {
            pending.await.unwrap();
            Ok(InsertBatchesMetrics::default())
        })),
    });
    {
        let flush = queue.flush();
        tokio::pin!(flush);
        tokio::select! {
            biased;
            result = &mut flush => panic!("later transaction is still running: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        release.send(()).unwrap();
        assert!(flush.await.unwrap_err().is_retryable_transaction());
    }
    assert_eq!(queue.pending_insert_tasks.len(), 1);
    assert!(queue.pending_insert_tasks[0].handle.is_none());
    assert!(queue.insert_error.is_none());
    queue.flush().await.unwrap();
}

#[tokio::test]
async fn uncertain_insert_settles_writes_and_blocks_progress_and_checkpointing() {
    let mut queue = recording_queue(RecordingStore::default());
    let (release, pending) = tokio::sync::oneshot::channel();
    queue.pending_insert_tasks.push(PendingInsertTask {
        first_batch_id: 2,
        bundle: test_insert_bundle(&[2]),
        retry_attempt: 0,
        batch_count: 1,
        local_pending_at_start: 1,
        db_pending_at_start: None,
        handle: Some(crate::runners::ready_task::spawn_test(async move {
            pending.await.unwrap();
            Ok(InsertBatchesMetrics::default())
        })),
    });
    let failure = PendingInsertTask {
        first_batch_id: 1,
        bundle: test_insert_bundle(&[1]),
        retry_attempt: 0,
        batch_count: 1,
        local_pending_at_start: 2,
        db_pending_at_start: None,
        handle: Some(crate::runners::ready_task::spawn_test(async {
            Err(StoreError::Database("connection lost".into()))
        })),
    };
    {
        let recovery = queue.consume_insert_task(failure);
        tokio::pin!(recovery);
        tokio::select! {
            biased;
            result = &mut recovery => panic!("later write is still running: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        release.send(()).unwrap();
        assert!(recovery.await.unwrap_err().is_retry_activation());
    }
    assert!(queue.pending_insert_tasks.is_empty());
    assert!(
        queue
            .tick()
            .await
            .err()
            .expect("uncertain insertion must block the next tick")
            .is_retry_activation()
    );
    assert!(queue.flush().await.unwrap_err().is_retry_activation());
    assert_eq!(queue.last_completed_batch_id(), None);
}

#[tokio::test]
async fn completed_cursor_cannot_skip_uncommitted_or_future_inserts() {
    let store = RecordingStore::default();
    let mut queue = recording_queue(store.clone());
    let ids = next_batch_ids(3);
    *store.completed_ids.lock().unwrap() = vec![ids[0], ids[2]];
    let (commit, committed) = tokio::sync::oneshot::channel();
    queue.pending_insert_tasks.push(PendingInsertTask {
        first_batch_id: ids[1],
        bundle: test_insert_bundle(&[ids[1]]),
        retry_attempt: 0,
        batch_count: 1,
        local_pending_at_start: 1,
        db_pending_at_start: None,
        handle: Some(crate::runners::ready_task::spawn_test(async move {
            committed.await.unwrap();
            Ok(InsertBatchesMetrics::default())
        })),
    });
    queue.last_fetch_at = Instant::now() - Duration::from_secs(1);
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    let completed = queue.take_ready_processed();
    assert_eq!(
        completed.iter().map(|b| b.batch_id).collect::<Vec<_>>(),
        vec![ids[0]]
    );
    queue.mark_processed(&completed);

    // The delayed bundle commits; it and the previously deferred result are
    // now both visible. A newer insert racing the fetch must still wait.
    commit.send(()).unwrap();
    let insert = queue.pending_insert_tasks.pop().unwrap();
    queue.consume_insert_task(insert).await.unwrap();
    queue.last_fetch_at = Instant::now() - Duration::from_secs(1);
    queue.ensure_processed_prefetch();
    let future_id = next_batch_ids(1)[0];
    *store.completed_ids.lock().unwrap() = vec![ids[0], ids[1], ids[2], future_id];
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    let completed = queue.take_ready_processed();
    assert_eq!(
        completed.iter().map(|b| b.batch_id).collect::<Vec<_>>(),
        vec![ids[1], ids[2]]
    );
    queue.mark_processed(&completed);
    queue.last_fetch_at = Instant::now() - Duration::from_secs(1);
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert_eq!(queue.take_ready_processed()[0].batch_id, future_id);
}

#[tokio::test]
async fn get_processed_ready_does_not_start_completed_fetch() {
    let store = RecordingStore::default();
    let mut queue = recording_queue(store.clone());

    let processed = queue
        .get_processed_ready()
        .await
        .expect("non-blocking processed drain");

    assert!(processed.is_empty());
    assert_eq!(store.fetch_completed_calls(), 0);
}

#[tokio::test]
async fn failed_bookkeeping_retains_completed_results_until_handoff() {
    let store = RecordingStore::default();
    *store.checkpoints.lock().unwrap() = Some(Default::default());
    *store.completed_ids.lock().unwrap() = vec![1, 2];
    store
        .queue_count_errors
        .lock()
        .unwrap()
        .push_back(StoreError::RetryableTransaction {
            sqlstate: "55P03".into(),
            message: "count query timeout".into(),
        });
    let mut queue = recording_queue(store);
    queue.cached_active_evaluator_count = Some(1);
    queue.last_evaluators_at = Instant::now();
    queue.last_reclaim_at = Instant::now();
    queue.ensure_processed_prefetch();
    let job = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(job).await.unwrap();
    assert_eq!(queue.ready_processed.len(), 2);
    assert!(queue.tick().await.is_err());
    assert_eq!(queue.fetch_cursor, None);
    assert_eq!(queue.ready_processed.len(), 2);
    let result = queue.tick().await.unwrap();
    assert_eq!(
        result
            .completed
            .iter()
            .map(|b| b.batch_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(queue.fetch_cursor, Some(2));
    assert_eq!(queue.last_completed_batch_id(), None);
    assert!(
        queue.cached_db_queue_counts.is_some(),
        "handoff must not discard the counts just refreshed by this tick"
    );
}
#[tokio::test]
async fn refill_threshold_counts_local_work_and_allows_overshoot() {
    let mut queue = recording_queue(RecordingStore::default());
    queue
        .pending_insert
        .push_back((latent_batch_with_weight(1.0), false));
    let counts = queue.queue_counts_with_local_buffer(BatchQueueCounts {
        pending: 19,
        ..Default::default()
    });
    assert_eq!(counts.pending, 20);
    assert!(!queue.needs_generation(counts).await.unwrap());
    assert!(
        queue
            .needs_generation(BatchQueueCounts {
                pending: 19,
                ..Default::default()
            })
            .await
            .unwrap()
    );
    assert!(
        !queue
            .needs_generation(BatchQueueCounts {
                pending: 80,
                ..Default::default()
            })
            .await
            .unwrap()
    );
}

#[test]
fn training_chunks_cover_workers_without_shrinking_the_tail() {
    let mut sizing = TrainingBatchSizing::default();
    assert_eq!(
        sizing.batch_size(5000, Some(10000), 2, 4, MIN_BATCH_SIZE),
        1250
    );
    assert_eq!(
        sizing.batch_size(5000, Some(7500), 2, 4, MIN_BATCH_SIZE),
        1250
    );
    assert_eq!(
        sizing.batch_size(5000, Some(100), 2, 4, MIN_BATCH_SIZE),
        1250
    );
    assert_eq!(sizing.batch_size(500, Some(100), 2, 4, MIN_BATCH_SIZE), 500);
    assert_eq!(
        sizing.batch_size(5000, Some(20000), 2, 4, MIN_BATCH_SIZE),
        2500
    );
    assert_eq!(sizing.batch_size(5000, None, 2, 4, MIN_BATCH_SIZE), 5000);
    assert_eq!(
        sizing.batch_size(5000, Some(10000), 4, 4, MIN_BATCH_SIZE),
        625
    );
    sizing.batch_size(5000, Some(0), 4, 4, MIN_BATCH_SIZE);
    assert_eq!(
        sizing.batch_size(5000, Some(8), 4, 4, MIN_BATCH_SIZE),
        MIN_BATCH_SIZE
    );
    assert_eq!(sizing.batch_size(5000, Some(8), 0, 4, MIN_BATCH_SIZE), 5000);
}

#[test]
fn training_packet_cap_adds_complete_worker_rounds() {
    let mut sizing = TrainingBatchSizing::default();
    let size = sizing.batch_size(1024, Some(20000), 8, 2, MIN_BATCH_SIZE);
    assert_eq!(size, 834);
    assert_eq!(20000_usize.div_ceil(size), 24);
    assert_eq!(
        sizing.batch_size(1024, Some(1000), 8, 2, MIN_BATCH_SIZE),
        size
    );
    assert_eq!(
        sizing.batch_size(2048, Some(1000), 8, 2, MIN_BATCH_SIZE),
        1250
    );
    // A small probe must not lock the rest of the window to tiny packets.
    sizing.batch_size(16, Some(20000), 8, 2, MIN_BATCH_SIZE);
    assert_eq!(
        sizing.batch_size(1024, Some(19984), 8, 2, MIN_BATCH_SIZE),
        834
    );
    assert_eq!(sizing.batch_size(1024, None, 8, 2, MIN_BATCH_SIZE), 1024);
}

#[tokio::test]
async fn insert_acknowledgement_releases_results_without_a_second_completion_notice() {
    let store = RecordingStore::default();
    *store.completed_ids.lock().unwrap() = vec![42];
    let mut queue = recording_queue(store);
    let (release, blocked) = tokio::sync::oneshot::channel();
    queue.pending_insert_tasks.push(PendingInsertTask {
        first_batch_id: 42,
        batch_count: 1,
        local_pending_at_start: 1,
        db_pending_at_start: Some(0),
        bundle: test_insert_bundle(&[42]),
        retry_attempt: 0,
        handle: Some(crate::runners::ready_task::spawn_test(async move {
            blocked.await.unwrap();
            Ok(InsertBatchesMetrics::default())
        })),
    });
    // A fast evaluator's completion notice arrives before the sampler collects
    // the insert acknowledgement. The ordering barrier hides that result.
    queue.result_revision.store(1, Ordering::Relaxed);
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert!(queue.ready_processed.is_empty());
    release.send(()).unwrap();
    let insert = queue.pending_insert_tasks.pop().unwrap();
    queue.consume_insert_task(insert).await.unwrap();
    queue.last_fetch_at = Instant::now();
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().expect(
        "a widened insert barrier must bypass the 50 ms fallback even without a new notice",
    );
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert_eq!(queue.take_ready_processed()[0].batch_id, 42);
}

#[tokio::test]
async fn fixed_training_batches_are_not_silently_split_into_four_rounds() {
    let mut queue = recording_queue(RecordingStore::default());
    queue.config.fixed_batch_size = Some(200);
    queue.checkpoint.batch_size_current = 200;
    queue.cached_active_evaluator_count = Some(19);
    assert_eq!(queue.production_batch_size(Some(5000)), 200);
    queue.config.fixed_batch_size = None;
    assert_eq!(queue.production_batch_size(Some(5000)), 132);
}

#[tokio::test]
async fn a_consumed_full_result_window_refills_without_a_new_notice() {
    let store = RecordingStore::default();
    *store.completed_ids.lock().unwrap() = vec![1, 2, 3, 4];
    let mut queue = recording_queue(store);
    queue.config.completed_batch_fetch_limit = 2;
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert_eq!(queue.take_ready_processed().len(), 2);
    assert_eq!(queue.fetch_cursor, Some(2));
    // consume_processed_fetch_task already marks this read overdue. Do not
    // overwrite that scheduling state: it is the mechanism being tested.
    queue.ensure_processed_prefetch();
    let fetch = queue
        .pending_processed_fetch
        .take()
        .expect("the next completed window must not wait for the 50 ms fallback");
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert_eq!(queue.take_ready_processed().len(), 2);
    assert_eq!(queue.fetch_cursor, Some(4));
    queue.ensure_processed_prefetch();
    let fetch = queue.pending_processed_fetch.take().unwrap();
    queue.consume_processed_fetch_task(fetch).await.unwrap();
    assert!(queue.take_ready_processed().is_empty());
    queue.ensure_processed_prefetch();
    assert!(
        queue.pending_processed_fetch.is_none(),
        "empty queues must not spin"
    );
}

#[tokio::test]
async fn cheap_windows_use_useful_packets_while_expensive_windows_stay_balanced() {
    let mut queue = recording_queue(RecordingStore::default());
    queue.config.max_batch_size = 32768;
    queue.cached_active_evaluator_count = Some(19);
    queue.checkpoint.batch_size_current = 32768;
    queue.eval_ms_per_sample.observe_batch(1.0, 5000);
    let size = queue.production_batch_size(Some(5000));
    assert!(
        size >= 5000,
        "sub-millisecond windows need no forced worker splitting"
    );
    assert!(size <= queue.current_batch_size());
    queue.config.fixed_batch_size = Some(200);
    queue.checkpoint.batch_size_current = 200;
    assert_eq!(queue.production_batch_size(Some(5000)), 200);
    queue.config.fixed_batch_size = None;
    queue.checkpoint.batch_size_current = 32768;
    queue.eval_ms_per_sample = RollingMetric::default();
    queue.eval_ms_per_sample.observe_batch(15000.0, 5000);
    assert_eq!(queue.production_batch_size(Some(5000)), 66);
}

#[tokio::test]
async fn costly_windows_get_finer_packets_without_coarsening_the_tail() {
    let mut queue = recording_queue(RecordingStore::default());
    queue.cached_active_evaluator_count = Some(8);
    queue.checkpoint.batch_size_current = 4096;
    queue.eval_ms_per_sample.observe_batch(100.0, 1000);
    assert_eq!(queue.production_batch_size(Some(1000)), 63);
    queue.eval_ms_per_sample = RollingMetric::default();
    queue.eval_ms_per_sample.observe_batch(1000.0, 1000);
    assert_eq!(queue.production_batch_size(Some(1000)), 63);
    queue.eval_ms_per_sample = RollingMetric::default();
    queue.eval_ms_per_sample.observe_batch(2000.0, 1000);
    assert_eq!(queue.production_batch_size(Some(1000)), 32);
    queue.eval_ms_per_sample = RollingMetric::default();
    queue.eval_ms_per_sample.observe_batch(10000.0, 1000);
    assert_eq!(queue.production_batch_size(Some(1000)), 32);
    queue.eval_ms_per_sample.observe_batch(14000.0, 1000);
    assert_eq!(queue.production_batch_size(Some(1000)), 8);
    // Do not coarsen the last few packets as the remaining budget shrinks.
    assert_eq!(queue.production_batch_size(Some(16)), 8);
    assert_eq!(queue.production_batch_size(None), 4096);
    queue.config.fixed_batch_size = Some(200);
    queue.checkpoint.batch_size_current = 200;
    assert_eq!(queue.production_batch_size(Some(1000)), 200);
}

#[tokio::test]
async fn later_results_decode_before_a_hole_but_do_not_advance_the_cursor() {
    use crate::core::{CompletedWindow, FetchedBatch};
    use crate::evaluation::accumulator_payload::AccumulatorPayload;
    let mut queue = recording_queue(RecordingStore::default());
    queue.config.completed_batch_fetch_limit = 3;
    let batch = |id| FetchedBatch {
        batch_id: id,
        task_id: 1,
        batch_size: 1,
        requires_training_values: true,
        feedback: Some(crate::sampling::Feedback::new(vec![id as f64])),
        accumulator: AccumulatorPayload::Decoded(Box::new(crate::AccumulatorState::Empty(
            Default::default(),
        ))),
        completed_at: None,
        total_eval_time_ms: None,
        worker_uuid: None,
    };
    queue.last_fetch_at = Instant::now();
    queue
        .consume_processed_fetch_task(crate::runners::ready_task::spawn_test(async move {
            Ok((
                CompletedWindow {
                    batch_ids: vec![1, 2, 3],
                    completed: vec![batch(2), batch(3)],
                },
                Duration::ZERO,
            ))
        }))
        .await
        .unwrap();
    assert!(queue.take_ready_processed().is_empty());
    queue.ensure_processed_prefetch();
    assert!(
        queue.pending_processed_fetch.is_none(),
        "an unfinished hole must not trigger a tight polling loop"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !queue
            .prefetched
            .values()
            .all(|b| b.accumulator.is_finished())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(queue.last_completed_batch_id(), None);
    queue
        .consume_processed_fetch_task(crate::runners::ready_task::spawn_test(async move {
            Ok((
                CompletedWindow {
                    batch_ids: vec![1, 2, 3],
                    completed: vec![batch(1)],
                },
                Duration::ZERO,
            ))
        }))
        .await
        .unwrap();
    queue.cached_db_queue_counts = Some(BatchQueueCounts {
        pending: 3,
        ..Default::default()
    });
    let ready = queue.get_processed_ready().await.unwrap();
    assert!(queue.cached_db_queue_counts.is_none());
    assert_eq!(
        ready.iter().map(|b| b.batch_id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(queue.fetch_cursor, Some(3));
    assert_eq!(
        queue.last_completed_batch_id(),
        None,
        "feedback delivery is not a committed merge"
    );
    for batch in ready {
        let completed = batch.finish().await.unwrap();
        queue.mark_merged(completed.batch_id);
    }
    assert_eq!(queue.last_completed_batch_id(), Some(3));
}
#[tokio::test]
async fn timing_smoothing_preserves_history_and_is_batch_partition_invariant() {
    let mut whole = recording_queue(RecordingStore::default());
    let mut split = recording_queue(RecordingStore::default());
    whole.observe_completed_eval_batch(5000, 5000.0);
    split.observe_completed_eval_batch(5000, 5000.0);
    whole.observe_completed_eval_batch(5000, 10000.0);
    for _ in 0..10 {
        split.observe_completed_eval_batch(500, 1000.0);
    }
    let mean = whole.eval_ms_per_sample.value().unwrap();
    assert!(
        mean > 1.0 && mean < 2.0,
        "large batches must retain timing history"
    );
    assert!((mean - split.eval_ms_per_sample.value().unwrap()).abs() < 1e-12);
}
