use super::*;
use crate::Domain;
use crate::core::{BatchQueueCounts, RunTaskSpec};
use crate::test_support::RecordingStore;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct NotificationRecording {
    sequence: u64,
    attempts: Vec<JsonValue>,
    failures_remaining: usize,
}

struct NotifyingSampler {
    store: RecordingStore,
    recording: Arc<Mutex<NotificationRecording>>,
}

impl Sampler for NotifyingSampler {
    fn validate_domain(&self, _: &Domain) -> Result<(), EngineError> {
        Ok(())
    }

    fn generate(&mut self, _: usize) -> Result<Generation, EngineError> {
        Ok(Generation::Finished)
    }

    fn feedback(&mut self, _: &crate::sampling::Feedback) -> Result<(), EngineError> {
        Ok(())
    }

    fn snapshot(&mut self) -> Result<JsonValue, EngineError> {
        let mut log = self.recording.lock().unwrap();
        log.sequence += 1;
        Ok(json!({"artifact_id": log.sequence, "optional": null, "nested": [0, false]}))
    }

    fn checkpoint_committed(&mut self, snapshot: &JsonValue) -> Result<(), EngineError> {
        let mut guard = self.store.checkpoints.lock().unwrap();
        let committed = guard.as_mut().unwrap();
        assert_eq!(
            &committed.saved.last().unwrap().0.sampler_snapshot.state,
            snapshot,
            "the exact payload must already be committed before the callback"
        );
        committed.events.push("notification");
        let mut log = self.recording.lock().unwrap();
        log.attempts.push(snapshot.clone());
        if log.failures_remaining > 0 {
            log.failures_remaining -= 1;
            return Err(EngineError::engine("notification failed"));
        }
        Ok(())
    }
}

fn notifying_runner() -> (
    SamplerAggregatorRunner<RecordingStore>,
    Arc<Mutex<NotificationRecording>>,
) {
    let mut run = runner(0, 100, 1000);
    *run.store.checkpoints.lock().unwrap() = Some(Default::default());
    let recording = Arc::new(Mutex::new(NotificationRecording::default()));
    run.sampler = Box::new(NotifyingSampler {
        store: run.store.clone(),
        recording: recording.clone(),
    });
    (run, recording)
}

#[tokio::test]
async fn checkpoint_notifications_follow_initial_periodic_and_stage_commits() {
    let (mut run, recording) = notifying_runner();
    for kind in [
        CheckpointKind::Initial,
        CheckpointKind::Periodic,
        CheckpointKind::Stage,
    ] {
        run.persist_sampler_checkpoint(kind).await.unwrap();
    }
    let guard = run.store.checkpoints.lock().unwrap();
    let committed = guard.as_ref().unwrap();
    assert!(committed.saved[0].1.is_none());
    assert!(committed.saved[1].1.is_none());
    assert!(committed.saved[2].1.is_some());
    assert_eq!(
        recording.lock().unwrap().attempts,
        committed
            .saved
            .iter()
            .map(|(saved, _)| saved.sampler_snapshot.state.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        committed
            .events
            .iter()
            .filter(|event| ["checkpoint", "notification"].contains(event))
            .copied()
            .collect::<Vec<_>>(),
        [
            "checkpoint",
            "notification",
            "checkpoint",
            "notification",
            "checkpoint",
            "notification"
        ]
    );
    assert!(run.pending_checkpoint_notification.is_none());
}

#[tokio::test]
async fn failed_checkpoint_suppresses_older_notifications_until_another_commit() {
    let (mut run, recording) = notifying_runner();
    recording.lock().unwrap().failures_remaining = 1;
    run.save_initial_checkpoint().await.unwrap();
    let boundary = run.last_checkpoint_at;
    assert!(run.pending_checkpoint_notification.is_some());
    run.store
        .checkpoints
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .errors
        .push_back(StoreError::RetryableTransaction {
            sqlstate: "55P03".into(),
            message: "save failed".into(),
        });
    assert!(
        run.persist_sampler_checkpoint(CheckpointKind::Periodic)
            .await
            .is_err()
    );
    assert_eq!(run.last_checkpoint_at, boundary);
    // The second save's outcome is not known to the notification mechanism.
    // Sending the first notice now could authorize deleting its newer artifact.
    assert!(run.pending_checkpoint_notification.is_none());
    run.notify_checkpoint_committed();
    assert_eq!(recording.lock().unwrap().attempts.len(), 1);
    run.persist_sampler_checkpoint(CheckpointKind::Periodic)
        .await
        .unwrap();
    assert_eq!(
        recording
            .lock()
            .unwrap()
            .attempts
            .iter()
            .map(|s| s["artifact_id"].clone())
            .collect::<Vec<_>>(),
        [json!(1), json!(3)]
    );
}

#[tokio::test]
async fn notification_failure_retries_without_resaving_or_resetting_the_boundary() {
    let (mut run, recording) = notifying_runner();
    recording.lock().unwrap().failures_remaining = 1;
    run.save_initial_checkpoint().await.unwrap();
    let boundary = run.last_checkpoint_at;
    assert!(!run.periodic_checkpoint_due());
    run.notify_checkpoint_committed();
    assert_eq!(
        recording.lock().unwrap().attempts.len(),
        1,
        "notification retries have backoff"
    );
    run.pending_checkpoint_notification
        .as_mut()
        .unwrap()
        .last_attempt_at = Some(Instant::now() - CHECKPOINT_RETRY_INTERVAL);
    // A normal tick retries the notification; the sampler finishes immediately.
    assert!(run.tick().await.unwrap());
    assert!(run.pending_checkpoint_notification.is_none());
    assert_eq!(run.last_checkpoint_at, boundary);
    assert_eq!(
        run.store
            .checkpoints
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .saved
            .len(),
        1
    );
    let log = recording.lock().unwrap();
    assert_eq!(log.attempts.len(), 2);
    assert_eq!(log.attempts[0], log.attempts[1]);
}

#[tokio::test]
async fn newer_commit_supersedes_a_failed_notification_without_waiting_for_backoff() {
    let (mut run, recording) = notifying_runner();
    recording.lock().unwrap().failures_remaining = 1;
    run.save_initial_checkpoint().await.unwrap();
    run.persist_sampler_checkpoint(CheckpointKind::Periodic)
        .await
        .unwrap();
    run.notify_checkpoint_committed();
    assert_eq!(
        recording
            .lock()
            .unwrap()
            .attempts
            .iter()
            .map(|s| s["artifact_id"].clone())
            .collect::<Vec<_>>(),
        [json!(1), json!(2)]
    );
    assert!(run.pending_checkpoint_notification.is_none());
}

fn runner(
    training_window: usize,
    max_batch: usize,
    budget: usize,
) -> SamplerAggregatorRunner<RecordingStore> {
    let defaults: toml::Value =
        toml::from_str(include_str!("../config_defaults/run.toml")).unwrap();
    let mut params: SamplerAggregatorRunnerParams = defaults["sampler_aggregator_runner_params"]
        .clone()
        .try_into()
        .unwrap();
    params.queue.max_batch_size = max_batch;
    params.queue.max_generation_size = max_batch.try_into().unwrap();
    params.queue.max_batches_per_tick = 20;
    let config: SamplingConfig = serde_json::from_value(json!({
        "kind": "naive_monte_carlo", "seed": 42, "training_window_samples": training_window,
    }))
    .unwrap();
    let sampler = config
        .create(Domain::rectangular(2, 0), Some(budget), json!({}))
        .unwrap();
    let task = serde_json::from_value(json!({
        "id": 1, "run_id": 1, "name": "test", "sequence_nr": 1,
        "state": "active", "nr_produced_samples": 0, "nr_completed_samples": 0,
        "created_at": "2026-09-23T00:00:00Z", "task_toml": "",
        "task": { "kind": "sample", "stop_condition": {"max_samples": budget} },
    }))
    .unwrap();
    SamplerAggregatorRunner::new(
        RecordingStore::default(),
        1,
        "sampler",
        "sampler-uuid",
        task,
        sampler,
        AccumulatorState::from_config(&crate::AccumulatorConfig::scalar()),
        serde_json::from_value(json!({"kind":"unit", "continuous_dims":2, "discrete_dims":0}))
            .unwrap(),
        &Domain::continuous(2),
        config,
        vec![],
        params.clone(),
        params.queue,
        1000,
        RunSampleProgress::default(),
        None,
    )
    .unwrap()
}

fn draw_count(runner: &mut SamplerAggregatorRunner<RecordingStore>) -> usize {
    let raw = runner.sampler.snapshot().unwrap();
    raw["produced_batches_total"].as_u64().unwrap() as usize
}

fn two_sample_accumulator() -> AccumulatorState {
    let mut state = AccumulatorState::from_config(&crate::AccumulatorConfig::scalar());
    let AccumulatorState::Vector(vector) = &mut state else {
        unreachable!()
    };
    let point = crate::Point::new(vec![0.5, 0.5], vec![], 1.0);
    vector.ingest_vector(&[1.0], &point).unwrap();
    vector.ingest_vector(&[2.0], &point).unwrap();
    state
}

#[tokio::test]
async fn feedback_starts_next_draw_before_decode_but_checkpoint_joins_the_merge() {
    let mut run = runner(2, 100, 10);
    *run.store.checkpoints.lock().unwrap() = Some(Default::default());
    run.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    run.produce(BatchQueueCounts::default()).await.unwrap();
    let batch_id = run.queue.checkpoint().last_produced_batch_id.unwrap();
    let (release, blocked) = tokio::sync::oneshot::channel();
    run.accept_completed_feedback(vec![crate::runners::queue::PreparedBatch {
        batch_id,
        task_id: 1,
        batch_size: 2,
        requires_training_values: true,
        feedback: Some(crate::sampling::Feedback::from(vec![1.0, 2.0])),
        completed_at: None,
        total_eval_time_ms: Some(2.0),
        worker_uuid: None,
        accumulator: ReadyTask::spawn(run.io.handle(), run.queue.wake_notification(), async move {
            blocked.await.unwrap();
            Ok(two_sample_accumulator())
        }),
    }])
    .unwrap();
    assert_eq!(run.runtime_state.ingested_samples_total, 2);
    assert_eq!(run.task.nr_completed_samples, 0);
    assert_eq!(run.queue.last_completed_batch_id(), None);
    assert_eq!(run.window_state.eval_ms_per_sample.snapshot().count, 2);
    assert_eq!(
        run.window_state.eval_ms_per_sample.snapshot().mean,
        Some(1.0)
    );
    assert!(
        run.queue.current_batch_size() > 16,
        "tuning must see the completed cost before decoding"
    );
    run.produce(BatchQueueCounts::default()).await.unwrap();
    assert_eq!(
        draw_count(&mut run),
        2,
        "next draw must not wait for accumulator decoding"
    );
    let checkpoints = run.store.checkpoints.clone();
    {
        let save = run.persist_sampler_checkpoint(CheckpointKind::Periodic);
        tokio::pin!(save);
        tokio::select! {
            result = &mut save => panic!("checkpoint bypassed pending accumulator: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        assert!(
            checkpoints
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .saved
                .is_empty()
        );
        release.send(()).unwrap();
        save.await.unwrap();
    }
    let guard = checkpoints.lock().unwrap();
    let saved = &guard.as_ref().unwrap().saved[0].0;
    assert_eq!(saved.completed_samples, 2);
    assert_eq!(saved.observable_state.sample_count(), 2);
    assert_eq!(saved.queue.last_completed_batch_id, Some(batch_id));
    assert_eq!(saved.produced_samples(), 4);
}

#[tokio::test]
async fn merging_does_not_record_accepted_evaluation_timings_twice() {
    let mut run = runner(0, 100, 10);
    run.accept_completed_feedback(vec![crate::runners::queue::PreparedBatch {
        batch_id: 42,
        task_id: 1,
        batch_size: 2,
        requires_training_values: false,
        feedback: None,
        completed_at: None,
        total_eval_time_ms: Some(2.0),
        worker_uuid: None,
        accumulator: ReadyTask::spawn(run.io.handle(), run.queue.wake_notification(), async {
            Ok(two_sample_accumulator())
        }),
    }])
    .unwrap();
    assert_eq!(run.window_state.eval_ms_per_sample.snapshot().count, 2);
    assert_eq!(run.task.nr_completed_samples, 0);
    run.merge_ready_accumulators(true).await.unwrap();
    assert_eq!(run.window_state.eval_ms_per_sample.snapshot().count, 2);
    assert_eq!(run.window_state.eval_ms_per_batch.snapshot().count, 1);
    assert_eq!(run.task.nr_completed_samples, 2);
}

#[tokio::test]
async fn decoding_failure_after_feedback_cannot_publish_a_checkpoint() {
    let mut run = runner(2, 100, 10);
    *run.store.checkpoints.lock().unwrap() = Some(Default::default());
    run.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    run.produce(BatchQueueCounts::default()).await.unwrap();
    let batch_id = run.queue.checkpoint().last_produced_batch_id.unwrap();
    run.accept_completed_feedback(vec![crate::runners::queue::PreparedBatch {
        batch_id,
        task_id: 1,
        batch_size: 2,
        requires_training_values: true,
        feedback: Some(crate::sampling::Feedback::from(vec![1.0, 2.0])),
        completed_at: None,
        total_eval_time_ms: None,
        worker_uuid: None,
        accumulator: ReadyTask::spawn(run.io.handle(), run.queue.wake_notification(), async {
            Err(StoreError::store("corrupt payload"))
        }),
    }])
    .unwrap();
    assert!(run.merge_ready_accumulators(true).await.is_err());
    assert!(
        run.persist_sampler_checkpoint(CheckpointKind::Periodic)
            .await
            .is_err()
    );
    assert!(
        run.store
            .checkpoints
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .saved
            .is_empty()
    );
    assert_eq!(run.queue.last_completed_batch_id(), None);
    run.queue.flush().await.unwrap();
}

#[test]
fn observable_publication_and_progress_have_independent_cadences() {
    let mut run = runner(0, 100, 1000);
    run.frontend_sync_interval = Duration::ZERO;
    run.params.observable_sync_interval_ms = Some(10_000);
    run.last_frontend_sync_at = Instant::now() - Duration::from_secs(3);
    assert!(run.progress_sync_due(false));
    assert!(!run.aggregation_flush_due(false));
    assert!(run.aggregation_flush_due(true));
}

#[tokio::test]
async fn campaign_allowance_bounds_buffered_draws_and_waits_for_another_window() {
    let mut runner = runner(0, 32_768, 40_000);
    *runner.store.campaign_allowance.lock().unwrap() = Some(32);
    runner.produce(BatchQueueCounts::default()).await.unwrap();
    assert_eq!(
        runner.task.nr_produced_samples + runner.runtime_state.generation.pending_samples() as i64,
        32
    );
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    runner.produce(BatchQueueCounts::default()).await.unwrap();
    assert_eq!(runner.task.nr_produced_samples, 32);
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap().0,
        0
    );
    assert!(runner.waiting_for_campaign_budget);
    assert!(
        !runner
            .check_tick_terminal_state(BatchQueueCounts::default(), 0, 0, true)
            .unwrap()
    );
    *runner.store.campaign_allowance.lock().unwrap() = Some(48);
    runner.produce(BatchQueueCounts::default()).await.unwrap();
    assert_eq!(
        runner.task.nr_produced_samples + runner.runtime_state.generation.pending_samples() as i64,
        48
    );
    runner.queue.flush().await.unwrap();
}

#[tokio::test]
async fn persistence_reports_execution_time_returned_by_the_operation() {
    let mut runner = runner(100, 100, 100);
    runner
        .consume_aggregation_flush_task(PendingAggregationFlushTask {
            flushed_completed_batches: 0,
            cleared_initial_round_trip: false,
            handle: crate::runners::ready_task::spawn_test(async { Ok(Duration::from_millis(7)) }),
        })
        .await
        .unwrap();
    assert_eq!(
        runner.window_state.persist_accumulator_ms.snapshot().total,
        Some(7.0)
    );
}

#[tokio::test]
async fn training_draws_survive_soft_queue_overshoot() {
    let mut runner = runner(20_000, 20_000, 40_000);
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (20, true)
    );
    assert_eq!(draw_count(&mut runner), 1);
    assert_eq!(runner.task.nr_produced_samples, 10_000);
    assert_eq!(runner.runtime_state.generation.pending_samples(), 10_000);
    assert!(matches!(
        runner.sampler.generate(20_000).unwrap(),
        Generation::Waiting
    ));

    // A draw already started continues dispatching above the refill threshold.
    for _ in 0..1 {
        assert_eq!(
            runner
                .produce(BatchQueueCounts {
                    pending: 80,
                    ..Default::default()
                })
                .await
                .unwrap(),
            (20, true)
        );
    }
    assert_eq!(draw_count(&mut runner), 1);
    assert_eq!(runner.task.nr_produced_samples, 20_000);
    assert!(!runner.runtime_state.generation.has_pending());
    for batch in 0..40 {
        let result = runner
            .runtime_state
            .generation
            .accept_feedback(&crate::sampling::Feedback::from((vec![1.0; 500]).to_vec()))
            .unwrap();
        if batch == 39 {
            let values = result.unwrap();
            assert_eq!(values.len(), 20_000);
            runner.sampler.feedback(&values).unwrap();
        } else {
            assert!(result.is_none());
        }
    }
    assert!(runner.runtime_state.generation.is_empty());
    assert_eq!(runner.sampler.diagnostics()["pending_training_samples"], 0);
    runner.queue.flush().await.unwrap();
}

#[tokio::test]
async fn generation_preserves_initial_probe_and_checkpointed_remainder() {
    let mut runner = runner(20_000, 20_000, 40_000);
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (1, true)
    );
    assert_eq!(draw_count(&mut runner), 1);
    assert_eq!(runner.task.nr_produced_samples, 16);
    assert_eq!(runner.runtime_state.generation.pending_samples(), 19_984);
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (0, true)
    );
    assert!(
        runner
            .runtime_state
            .generation
            .accept_feedback(&crate::sampling::Feedback::from(([1.0; 16]).to_vec()))
            .unwrap()
            .is_none()
    );
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    // Model a pause after the probe has completed: no DB samples outstanding.
    let value = serde_json::to_value(&runner.runtime_state).unwrap();
    runner.runtime_state = serde_json::from_value(value).unwrap();
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (20, true)
    );
    assert_eq!(draw_count(&mut runner), 1);
    runner.queue.flush().await.unwrap();
}

#[tokio::test]
async fn draw_respects_queue_limit_and_task_budget_and_works_after_training() {
    for (window, maximum, budget, expected) in [
        (20_000, 8000, 40_000, 8000),
        (20_000, 20_000, 777, 777),
        (0, 20_000, 40_000, 20_000),
    ] {
        let mut runner = runner(window, maximum, budget);
        runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
        runner.produce(BatchQueueCounts::default()).await.unwrap();
        assert_eq!(draw_count(&mut runner), 1);
        assert_eq!(
            runner.task.nr_produced_samples as usize
                + runner.runtime_state.generation.pending_samples(),
            expected
        );
        runner.queue.flush().await.unwrap();
    }
}

#[tokio::test]
async fn inference_chunks_adapt_after_probe_without_another_generation_call() {
    let mut runner = runner(0, 20_000, 40_000);
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (1, true)
    );
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    runner.queue.observe_completed_eval_batch(16, 160.0);
    assert_eq!(runner.queue.current_batch_size(), 200);
    assert_eq!(
        runner.produce(BatchQueueCounts::default()).await.unwrap(),
        (20, true)
    );
    assert_eq!(runner.task.nr_produced_samples, 4016);
    assert_eq!(runner.runtime_state.generation.pending_samples(), 15_984);
    assert_eq!(draw_count(&mut runner), 1);
    runner.queue.flush().await.unwrap();
}

#[tokio::test]
async fn generation_size_is_independent_of_evaluator_limit_and_queue_target() {
    let mut runner = runner(0, 20_000, 40_000);
    runner.params.queue.max_batch_size = 100;
    let mut config = runner.queue.config().clone();
    config.max_batch_size = 100;
    config.fixed_batch_size = Some(100);
    runner.queue.apply_config(config);
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    for _ in 0..10 {
        assert_eq!(
            runner
                .produce(BatchQueueCounts {
                    pending: if runner.runtime_state.generation.has_pending() {
                        200
                    } else {
                        0
                    },
                    ..Default::default()
                })
                .await
                .unwrap()
                .0,
            20
        );
    }
    assert_eq!(draw_count(&mut runner), 1);
    assert_eq!(runner.task.nr_produced_samples, 20_000);
    assert_eq!(
        runner
            .produce(BatchQueueCounts {
                pending: 200,
                ..Default::default()
            })
            .await
            .unwrap()
            .0,
        0
    );
    assert_eq!(draw_count(&mut runner), 1);
    runner.queue.flush().await.unwrap();
}

#[test]
fn sampler_io_threads_default_to_one_and_reject_zero() {
    let defaults: toml::Value =
        toml::from_str(include_str!("../config_defaults/run.toml")).unwrap();
    let mut params = defaults["sampler_aggregator_runner_params"].clone();
    params.as_table_mut().unwrap().remove("io_threads");
    let defaulted: SamplerAggregatorRunnerParams = params.clone().try_into().unwrap();
    assert_eq!(defaulted.io_threads.get(), 1);
    params
        .as_table_mut()
        .unwrap()
        .insert("io_threads".into(), toml::Value::Integer(3));
    let configured: SamplerAggregatorRunnerParams = params.clone().try_into().unwrap();
    assert_eq!(configured.io_threads.get(), 3);
    params["io_threads"] = toml::Value::Integer(0);
    assert!(params.try_into::<SamplerAggregatorRunnerParams>().is_err());
}

#[tokio::test]
async fn live_generation_limit_preserves_buffered_draw_and_feedback_boundaries() {
    let mut runner = runner(30_000, 20_000, 40_000);
    runner.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    runner.produce(BatchQueueCounts::default()).await.unwrap();
    assert_eq!(
        runner.task.nr_produced_samples as usize
            + runner.runtime_state.generation.pending_samples(),
        20_000
    );

    let mut task = runner.task.clone();
    task.task
        .set_sample_queue_tuning(Some(
            serde_json::from_value(json!({
                "max_generation_size": 8000,
            }))
            .unwrap(),
        ))
        .unwrap();
    *runner.store.active_task.lock().unwrap() = Some(task);
    runner.last_task_config_refresh_at = Instant::now() - TASK_CONFIG_REFRESH_INTERVAL;
    runner.refresh_live_queue_tuning().await.unwrap();
    assert_eq!(runner.params.queue.max_generation_size.get(), 8000);
    assert_eq!(runner.queue.config().max_generation_size.get(), 8000);

    // Finish the already-buffered 20k draw, even after lowering the limit.
    while runner.runtime_state.generation.has_pending() {
        runner.produce(BatchQueueCounts::default()).await.unwrap();
    }
    assert_eq!(draw_count(&mut runner), 1);
    assert_eq!(runner.task.nr_produced_samples, 20_000);
    // New draws are 8k and 2k: the training boundary is still at 30k.
    for expected in [28_000, 30_000] {
        runner.produce(BatchQueueCounts::default()).await.unwrap();
        while runner.runtime_state.generation.has_pending() {
            runner.produce(BatchQueueCounts::default()).await.unwrap();
        }
        assert_eq!(runner.task.nr_produced_samples, expected);
    }
    assert_eq!(draw_count(&mut runner), 3);
    assert!(matches!(
        runner.sampler.generate(8000).unwrap(),
        Generation::Waiting
    ));
    for size in [20_000, 8000, 2000] {
        let values = runner
            .runtime_state
            .generation
            .accept_feedback(&crate::sampling::Feedback::from((vec![1.0; size]).to_vec()))
            .unwrap()
            .unwrap();
        assert_eq!(values.len(), size);
        runner.sampler.feedback(&values).unwrap();
    }
    assert_eq!(runner.sampler.diagnostics()["training_updates"], 1);
    runner.queue.flush().await.unwrap();
}

#[test]
fn generation_limit_defaults_and_validation() {
    let defaults: toml::Value =
        toml::from_str(include_str!("../config_defaults/run.toml")).unwrap();
    let mut queue = defaults["sampler_aggregator_runner_params"]["queue"].clone();
    assert_eq!(
        queue
            .clone()
            .try_into::<SamplerQueueConfig>()
            .unwrap()
            .max_generation_size
            .get(),
        262_144
    );
    queue.as_table_mut().unwrap().remove("max_generation_size");
    assert_eq!(
        queue
            .clone()
            .try_into::<SamplerQueueConfig>()
            .unwrap()
            .max_generation_size
            .get(),
        262_144
    );
    queue
        .as_table_mut()
        .unwrap()
        .insert("max_generation_size".into(), toml::Value::Integer(0));
    assert!(queue.try_into::<SamplerQueueConfig>().is_err());
    assert!(
        serde_json::from_value::<SamplerQueueTuning>(json!({"max_generation_size": 0})).is_err()
    );
}

#[test]
fn periodic_checkpoint_defaults_and_task_local_thresholds() {
    let mut run = runner(0, 100, 1000);
    let policy = run.task.task.checkpoint_policy().unwrap();
    assert_eq!(policy.interval_seconds, 3600.0);
    assert_eq!(policy.interval_samples, 0);
    run.runtime_state.sampler_uptime_ms_accumulated = 100.0 * 3600.0 * 1000.0;
    run.task.nr_completed_samples = 900;
    assert!(
        !run.periodic_checkpoint_due(),
        "prior uptime or sample volume cannot trigger the default time-only policy"
    );
    run.last_checkpoint_at = Instant::now() - Duration::from_secs(3601);
    assert!(run.periodic_checkpoint_due());
    if let RunTaskSpec::Sample { checkpoint, .. } = &mut run.task.task {
        checkpoint.interval_seconds = 0.0;
        checkpoint.interval_samples = 100;
    }
    run.last_checkpoint_samples = 850;
    assert!(!run.periodic_checkpoint_due());
    run.task.nr_completed_samples = 950;
    assert!(run.periodic_checkpoint_due());
    run.last_checkpoint_samples = 950;
    assert!(
        !run.periodic_checkpoint_due(),
        "threshold counts newly completed task samples"
    );
    if let RunTaskSpec::Sample { checkpoint, .. } = &mut run.task.task {
        checkpoint.interval_samples = 0;
    }
    assert!(
        !run.periodic_checkpoint_due(),
        "both triggers can be disabled"
    );
}

#[test]
fn periodic_checkpoint_config_roundtrips_and_rejects_invalid_thresholds() {
    let mut task = runner(0, 100, 1000).task.task;
    for value in [
        json!({}),
        json!({"interval_seconds":0.25,"interval_samples":7}),
        json!({"interval_seconds":0,"interval_samples":0}),
    ] {
        let mut encoded = serde_json::to_value(&task).unwrap();
        encoded["checkpoint"] = value;
        task = serde_json::from_value(encoded).unwrap();
        task.validate().unwrap();
        let input = crate::core::RunTaskInput {
            name: Some("sample".into()),
            task: task.clone(),
        };
        let text = crate::core::canonical_task_toml(&input).unwrap();
        let document: toml::Value = toml::from_str(&text).unwrap();
        let restored: crate::core::RunTaskInput = document["task"].clone().try_into().unwrap();
        assert_eq!(restored.task.checkpoint_policy(), task.checkpoint_policy());
    }
    for seconds in [-1.0, f64::NAN, f64::INFINITY, f64::MAX] {
        assert!(
            crate::core::CheckpointPolicy {
                interval_seconds: seconds,
                interval_samples: 0
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        crate::core::CheckpointPolicy {
            interval_seconds: 3600.,
            interval_samples: u64::MAX
        }
        .validate()
        .is_err()
    );
}

#[tokio::test]
async fn periodic_checkpoint_flushes_pending_draws_and_does_not_create_a_stage() {
    let mut run = runner(20_000, 20_000, 40_000);
    *run.store.checkpoints.lock().unwrap() = Some(Default::default());
    run.save_initial_checkpoint().await.unwrap();
    run.produce(BatchQueueCounts::default()).await.unwrap();
    assert!(run.runtime_state.generation.has_pending());
    let pending = run.runtime_state.generation.pending_samples();
    run.last_checkpoint_at = Instant::now() - Duration::from_secs(3601);
    run.maybe_checkpoint().await.unwrap();
    assert!(!run.periodic_checkpoint_due());
    let guard = run.store.checkpoints.lock().unwrap();
    let recorded = guard.as_ref().unwrap();
    assert_eq!(recorded.saved.len(), 2);
    let (saved, stage) = recorded.saved.last().unwrap();
    assert!(
        stage.is_none(),
        "periodic checkpoints replace active recovery state, not named stages"
    );
    assert_eq!(saved.runtime_state.generation.pending_samples(), pending);
    assert_eq!(saved.produced_samples(), run.task.nr_produced_samples);
    assert_eq!(saved.completed_samples, 0);
    assert!(
        !run.store.recorded_inserts().is_empty(),
        "pending insert work was committed before saving"
    );
    let checkpoint = recorded
        .events
        .iter()
        .rposition(|e| *e == "checkpoint")
        .unwrap();
    for step in [
        "aggregation",
        "performance",
        "task_progress",
        "run_progress",
    ] {
        assert!(
            recorded.events[..checkpoint].contains(&step),
            "{step} precedes the recovery boundary"
        );
    }
}

#[tokio::test]
async fn failed_periodic_checkpoint_keeps_the_last_boundary_and_retries_with_backoff() {
    let mut run = runner(0, 100, 1000);
    *run.store.checkpoints.lock().unwrap() = Some(Default::default());
    run.save_initial_checkpoint().await.unwrap();
    run.last_checkpoint_at = Instant::now() - Duration::from_secs(3601);
    let previous = run.last_checkpoint_at;
    run.store
        .checkpoints
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .errors
        .push_back(StoreError::RetryableTransaction {
            sqlstate: "55P03".into(),
            message: "lock timeout".into(),
        });
    run.maybe_checkpoint().await.unwrap();
    assert_eq!(run.last_checkpoint_at, previous);
    assert!(run.periodic_checkpoint_due());
    run.maybe_checkpoint().await.unwrap();
    assert_eq!(
        run.store
            .checkpoints
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .saved
            .len(),
        1
    );
    run.last_checkpoint_attempt_at = Some(Instant::now() - CHECKPOINT_RETRY_INTERVAL);
    run.maybe_checkpoint().await.unwrap();
    assert!(!run.periodic_checkpoint_due());
    assert_eq!(
        run.store
            .checkpoints
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .saved
            .len(),
        2
    );
}

#[tokio::test]
async fn campaign_drain_finishes_buffered_draw_without_generating_more() {
    let mut run = runner(0, 32_768, 40_000);
    run.produce(BatchQueueCounts::default()).await.unwrap();
    let generated =
        run.task.nr_produced_samples + run.runtime_state.generation.pending_samples() as i64;
    let draws = draw_count(&mut run);
    run.drain_requested = true;
    run.runtime_state.accumulator_checkpoint_state = AccumulatorCheckpointState::Ready;
    for _ in 0..100 {
        run.produce(BatchQueueCounts::default()).await.unwrap();
        if !run.runtime_state.generation.has_pending() {
            break;
        }
    }
    assert_eq!(run.task.nr_produced_samples, generated);
    assert_eq!(draw_count(&mut run), draws);
    assert_eq!(run.produce(BatchQueueCounts::default()).await.unwrap().0, 0);
    assert!(run.waiting_for_campaign_budget);
    assert!(
        !run.check_tick_terminal_state(BatchQueueCounts::default(), 0, 0, true)
            .unwrap()
    );
    run.queue.flush().await.unwrap();
}

#[tokio::test]
async fn task_performance_counters_do_not_replace_run_progress_totals() {
    let (mut run, _) = notifying_runner();
    run.nr_produced_samples = 1050;
    run.nr_completed_samples = 1000;
    run.task.nr_produced_samples = 50;
    run.task.nr_completed_samples = 40;
    run.flush_progress_sync(true).await.unwrap();
    run.flush_performance_snapshot(true).await.unwrap();
    let guard = run.store.checkpoints.lock().unwrap();
    let saved = guard.as_ref().unwrap();
    assert_eq!(saved.run_progress.last(), Some(&(1050, 1000)));
    assert_eq!(
        saved
            .performance
            .last()
            .unwrap()
            .metrics
            .completed_samples_total,
        40
    );
}

#[tokio::test]
async fn failed_performance_publication_retries_the_same_window_before_advancing() {
    let (mut run, _) = notifying_runner();
    run.window_state.produce_ms.observe(3.);
    run.store
        .checkpoints
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .performance_errors
        .push_back(StoreError::store("temporary failure"));
    assert!(run.flush_performance_snapshot(true).await.is_err());
    run.window_state.produce_ms.observe(7.);
    run.flush_performance_snapshot(true).await.unwrap();
    let guard = run.store.checkpoints.lock().unwrap();
    let saved = guard.as_ref().unwrap();
    let windows: Vec<_> = saved
        .performance
        .iter()
        .map(|s| {
            (
                s.metrics.worker.report_sequence,
                s.metrics.sampler.produce_ms.total,
            )
        })
        .collect();
    assert_eq!(windows, vec![(1, Some(3.)), (2, Some(7.))]);
}
