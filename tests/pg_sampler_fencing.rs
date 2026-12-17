//! Sampler write fencing: a sampler_aggregator role store commits a durable
//! write only while its node holds a live lease as the run's current sampler,
//! its task keeps the generation the role restored or started from, and no
//! later task of the run is active. A rejected write is `RetryActivation` and
//! changes nothing; stores without a fence keep writing unconditionally.
use gammaboard::core::{
    AccumulatorConfig, AggregationPublication, AggregationStore, ControlPlaneStore,
    EvaluationBatch, RunTaskInput, RunTaskSpec, RunTaskStore, SamplerAggregatorCheckpoint,
    SamplerConfig, SamplingConfig, StoreError, TaskMeasurementOutput, WorkQueueStore, WorkerRole,
    next_batch_ids,
};
use gammaboard::evaluation::AccumulatorState;
use gammaboard::sampling::SavedSampler;
use gammaboard::stores::SamplerFence;
use gammaboard::{Batch, LatentBatch, PgStore, Point};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::time::{Duration, Instant};

/// Offset of the task advisory lock that checkpoint recovery holds exclusively.
const TASK_LOCK_OFFSET: i64 = 0x4742504500000000;

struct Database {
    pool: PgPool,
    admin: PgPool,
    name: String,
    /// Unfenced, like the control plane and benchmarks.
    store: PgStore,
}

/// A run with an active sample task and a live node as its current sampler.
struct Sampler {
    run: i32,
    task: i64,
    drain_revision: i64,
    fence: SamplerFence,
}

/// Durable state that sampler writes change.
#[derive(Debug, PartialEq)]
struct Durable {
    batches: i64,
    /// Produced and completed samples, state, and whether a measurement exists.
    task: (i64, i64, String, bool),
    /// Produced and completed samples, completed batches, and checkpoint status.
    run: (i64, i64, i32, Value),
    drain_acknowledged: bool,
}

/// Ways in which a sampler role stops owning its run.
#[derive(Debug, Clone, Copy)]
enum Stale {
    RoleCleared,
    LeaseExpired,
    ReplacedUuid,
    EvaluatorRole,
    OtherRun,
    RecoveredGeneration,
    LaterTaskActive,
}

impl Database {
    async fn new() -> anyhow::Result<Self> {
        let mut url = url::Url::parse(&std::env::var("GAMMABOARD_TEST_DATABASE_URL")?)?;
        url.set_path("/postgres");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(url.as_str())
            .await?;
        let name = format!("gammaboard_fence_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await?;
        url.set_path(&name);
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect(url.as_str())
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let store = PgStore::new(pool.clone());
        Ok(Self {
            pool,
            admin,
            name,
            store,
        })
    }

    async fn finish(self) -> anyhow::Result<()> {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.admin)
            .await?;
        self.admin.close().await;
        Ok(())
    }

    fn fenced(&self, fence: &SamplerFence) -> PgStore {
        PgStore::new(self.pool.clone()).with_sampler_fence(fence.clone())
    }

    async fn run(&self, name: &str) -> anyhow::Result<i32> {
        Ok(sqlx::query_scalar(
            r#"INSERT INTO runs (name, integration_params, point_spec)
               VALUES ($1, '{}'::jsonb,
                 '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 1}}'::jsonb)
               RETURNING id"#,
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn sample_task(&self, run: i32, name: &str) -> anyhow::Result<i64> {
        let task: RunTaskSpec = serde_json::from_value(json!({
            "kind": "sample", "stop_condition": {"max_samples": 100},
            "evaluator": {"config": {"kind": "unit"}},
            "sampler": {"config": {"kind": "naive_monte_carlo"}}
        }))?;
        let tasks = self
            .store
            .append_run_tasks(
                run,
                &[RunTaskInput {
                    name: Some(name.into()),
                    task,
                }],
            )
            .await?;
        Ok(tasks[0].id)
    }

    async fn generation(&self, task: i64) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT performance_generation FROM run_tasks WHERE id = $1")
                .bind(task)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn sampler(&self, label: &str) -> anyhow::Result<Sampler> {
        let run = self.run(label).await?;
        let task = self.sample_task(run, "first").await?;
        self.store.activate_next_run_task(run).await?;
        let node_name = format!("{label}-sampler");
        let node_uuid = format!("{node_name}-uuid");
        self.store
            .announce_node(&node_name, &node_uuid, &Default::default())
            .await?;
        // The fence reads only the current assignment, not pool or desired intent.
        self.store
            .set_current_assignment(&node_uuid, WorkerRole::SamplerAggregator, run)
            .await?;
        let drain_revision =
            sqlx::query_scalar("INSERT INTO run_drain_requests (run_id) VALUES ($1) RETURNING id")
                .bind(run)
                .fetch_one(&self.pool)
                .await?;
        let generation = self.generation(task).await?;
        Ok(Sampler {
            run,
            task,
            drain_revision,
            fence: SamplerFence {
                node_name,
                node_uuid,
                run_id: run,
                task_id: task,
                generation,
            },
        })
    }

    /// Make `sampler` stale; returns the fence its old role instance still uses.
    async fn make_stale(&self, sampler: &Sampler, stale: Stale) -> anyhow::Result<SamplerFence> {
        let fence = sampler.fence.clone();
        match stale {
            Stale::RoleCleared => {
                self.store
                    .clear_current_assignment(&fence.node_uuid)
                    .await?;
            }
            Stale::LeaseExpired => {
                sqlx::query(
                    "UPDATE nodes SET lease_expires_at = now() - interval '1 second' WHERE name = $1",
                )
                .bind(&fence.node_name)
                .execute(&self.pool)
                .await?;
            }
            Stale::ReplacedUuid => {
                // A new process of the same node holds the role.
                sqlx::query("UPDATE nodes SET uuid = $2 WHERE name = $1")
                    .bind(&fence.node_name)
                    .bind(format!("{}-replacement", fence.node_uuid))
                    .execute(&self.pool)
                    .await?;
            }
            Stale::EvaluatorRole => {
                self.store
                    .set_current_assignment(&fence.node_uuid, WorkerRole::Evaluator, sampler.run)
                    .await?;
            }
            Stale::OtherRun => {
                let other = self.run(&format!("{}-other", fence.node_name)).await?;
                self.store
                    .set_current_assignment(&fence.node_uuid, WorkerRole::SamplerAggregator, other)
                    .await?;
            }
            Stale::RecoveredGeneration => {
                // Another instance under the same UUID recovered the task.
                sqlx::query(
                    "UPDATE run_tasks SET performance_generation = performance_generation + 1 WHERE id = $1",
                )
                .bind(sampler.task)
                .execute(&self.pool)
                .await?;
            }
            Stale::LaterTaskActive => {
                self.store.complete_run_task(sampler.task).await?;
                self.sample_task(sampler.run, "second").await?;
                self.store.activate_next_run_task(sampler.run).await?;
            }
        }
        Ok(fence)
    }

    async fn durable(&self, sampler: &Sampler) -> anyhow::Result<Durable> {
        let batches = sqlx::query_scalar("SELECT count(*) FROM batches WHERE run_id = $1")
            .bind(sampler.run)
            .fetch_one(&self.pool)
            .await?;
        let task = sqlx::query_as(
            "SELECT nr_produced_samples, nr_completed_samples, state, measurement_output IS NOT NULL
             FROM run_tasks WHERE id = $1",
        )
        .bind(sampler.task)
        .fetch_one(&self.pool)
        .await?;
        let run = sqlx::query_as(
            "SELECT nr_produced_samples, nr_completed_samples, COALESCE(batches_completed, 0),
                    checkpoint_status
             FROM runs WHERE id = $1",
        )
        .bind(sampler.run)
        .fetch_one(&self.pool)
        .await?;
        let drain_acknowledged =
            sqlx::query_scalar("SELECT acknowledged FROM run_drain_requests WHERE run_id = $1")
                .bind(sampler.run)
                .fetch_one(&self.pool)
                .await?;
        Ok(Durable {
            batches,
            task,
            run,
            drain_acknowledged,
        })
    }

    /// The empty initial checkpoint of `sampler`'s task at its current generation.
    async fn save_initial_checkpoint(&self, sampler: &Sampler) -> anyhow::Result<()> {
        let saved_sampler = SavedSampler {
            version: gammaboard::compatibility::MODEL_VERSION,
            config: SamplingConfig {
                stratification: None,
                sampler: SamplerConfig::NaiveMonteCarlo {
                    params: Default::default(),
                },
                materializer: None,
                transforms: None,
            },
            state: json!({}),
        };
        let checkpoint = json!({
            "format_version": gammaboard::compatibility::MODEL_VERSION,
            "performance_generation": sampler.fence.generation,
            "completed_samples": 0, "task_id": sampler.task,
            "output_snapshot_id": null, "batches_completed": 0,
            "sampler_snapshot": saved_sampler,
            "observable_state": AccumulatorState::empty(),
            "runtime_state": {
                "produced_batches_total": 0, "produced_samples_total": 0,
                "ingested_batches_total": 0, "ingested_samples_total": 0,
                "sampler_uptime_ms_accumulated": 10.0,
                "accumulator_checkpoint_state": "NeedsInitialRoundTrip"
            },
            "queue": {
                "last_completed_batch_id": null, "last_produced_batch_id": null,
                "batch_size_current": 128
            }
        });
        sqlx::query(
            "INSERT INTO run_sampler_checkpoints (run_id, task_id, sampler_checkpoint) VALUES ($1, $2, $3)",
        )
        .bind(sampler.run)
        .bind(sampler.task)
        .bind(checkpoint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Wait until a session of this database waits for an advisory lock.
    async fn wait_for_advisory_lock_waiter(&self) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                     WHERE d.datname = current_database()
                       AND l.locktype = 'advisory' AND NOT l.granted
                 )",
            )
            .fetch_one(&self.pool)
            .await?;
            if waiting {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "no session waited for the task lock"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn batches(count: usize) -> Vec<EvaluationBatch> {
    let batch = Batch::from_iter([Point::new(vec![0.5], Vec::new(), 1.0)]);
    vec![LatentBatch::from_batch(&batch).for_evaluation(AccumulatorConfig::scalar()); count]
}

/// Every fenced write of a running sampler role, except finishing its task.
async fn sampler_writes(
    store: &PgStore,
    sampler: &Sampler,
) -> Vec<(&'static str, Result<(), StoreError>)> {
    let (run, task) = (sampler.run, sampler.task);
    let ids = next_batch_ids(2);
    let mut writes = Vec::new();
    let result = store
        .insert_batches(run, task, false, &ids, &batches(2))
        .await;
    writes.push(("insert_batches", result.map(drop)));
    let result = store.update_run_task_progress(task, 2, 1).await;
    writes.push(("update_run_task_progress", result));
    let result = store.save_run_sample_progress(run, 2, 1, 10.0).await;
    writes.push(("save_run_sample_progress", result));
    let status = json!({"probe": "written"});
    let result = store.record_checkpoint_status(run, &status).await;
    writes.push(("record_checkpoint_status", result));
    let publication = AggregationPublication {
        current: AccumulatorState::empty()
            .to_json()
            .expect("an empty scalar accumulator encodes"),
        output: None,
        publish_current: true,
    };
    let result = store
        .publish_aggregation(run, task, publication, 1, 10.0)
        .await;
    writes.push(("publish_aggregation", result));
    let result = store
        .acknowledge_run_drain(run, sampler.drain_revision)
        .await;
    writes.push(("acknowledge_run_drain", result));
    let result = store
        .cleanup_consumed_completed_batches(run, ids[1], 10)
        .await;
    writes.push(("cleanup_consumed_completed_batches", result.map(drop)));
    let output = TaskMeasurementOutput::Failed {
        reason: "fence probe".into(),
    };
    let result = store.persist_task_measurement_output(task, &output).await;
    writes.push(("persist_task_measurement_output", result));
    writes
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn owned_sampler_writes_commit_and_unfenced_stores_are_unchanged() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let sampler = db.sampler("owned").await?;
    let store = db.fenced(&sampler.fence);
    for (write, result) in sampler_writes(&store, &sampler).await {
        result.map_err(|error| anyhow::anyhow!("{write}: {error}"))?;
    }
    store.complete_run_task(sampler.task).await?;
    assert_eq!(
        db.durable(&sampler).await?,
        Durable {
            batches: 2,
            task: (2, 1, "completed".into(), true),
            run: (2, 1, 1, json!({"probe": "written"})),
            drain_acknowledged: true,
        }
    );

    // Benchmarks and the control plane write without a fence or a current role.
    db.store
        .clear_current_assignment(&sampler.fence.node_uuid)
        .await?;
    db.store
        .insert_batches(
            sampler.run,
            sampler.task,
            false,
            &next_batch_ids(1),
            &batches(1),
        )
        .await?;
    db.store
        .record_checkpoint_status(sampler.run, &json!({"probe": "unfenced"}))
        .await?;
    let durable = db.durable(&sampler).await?;
    assert_eq!(durable.batches, 3);
    assert_eq!(durable.run.3, json!({"probe": "unfenced"}));
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn stale_sampler_writes_are_rejected_without_changes() -> anyhow::Result<()> {
    let db = Database::new().await?;
    for (index, stale) in [
        Stale::RoleCleared,
        Stale::LeaseExpired,
        Stale::ReplacedUuid,
        Stale::EvaluatorRole,
        Stale::OtherRun,
        Stale::RecoveredGeneration,
        Stale::LaterTaskActive,
    ]
    .into_iter()
    .enumerate()
    {
        let sampler = db.sampler(&format!("stale-{index}")).await?;
        let fence = db.make_stale(&sampler, stale).await?;
        let store = db.fenced(&fence);
        let before = db.durable(&sampler).await?;
        let mut writes = sampler_writes(&store, &sampler).await;
        writes.push((
            "complete_run_task",
            store.complete_run_task(sampler.task).await,
        ));
        writes.push((
            "fail_run_task",
            store.fail_run_task(sampler.task, "stale").await,
        ));
        for (write, result) in writes {
            let error = result
                .err()
                .ok_or_else(|| anyhow::anyhow!("{stale:?}: {write} committed"))?;
            assert!(
                error.is_retry_activation(),
                "{stale:?}: {write} must retry the activation: {error}"
            );
        }
        assert_eq!(db.durable(&sampler).await?, before, "{stale:?}");
    }
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn a_task_that_finished_while_loading_its_checkpoint_retries_activation() -> anyhow::Result<()>
{
    let db = Database::new().await?;
    let sampler = db.sampler("finished").await?;
    db.save_initial_checkpoint(&sampler).await?;
    let scoped = db.fenced(&sampler.fence);
    let checkpoint = scoped
        .load_sampler_checkpoint(sampler.run)
        .await?
        .expect("initial checkpoint");
    db.store.complete_run_task(sampler.task).await?;
    let before = db.durable(&sampler).await?;
    let error = scoped
        .restore_sampler_checkpoint(sampler.run, &checkpoint)
        .await
        .unwrap_err();
    assert!(error.is_retry_activation(), "{error}");
    assert_eq!(db.durable(&sampler).await?, before);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn checkpoint_recovery_fences_the_previous_instance_of_the_same_node() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let sampler = db.sampler("recovered").await?;
    db.save_initial_checkpoint(&sampler).await?;
    let previous = db.fenced(&sampler.fence);
    let checkpoint: SamplerAggregatorCheckpoint = previous
        .load_sampler_checkpoint(sampler.run)
        .await?
        .expect("initial checkpoint");
    // Work beyond the checkpoint, then the node restarts the role under its UUID.
    previous
        .insert_batches(
            sampler.run,
            sampler.task,
            false,
            &next_batch_ids(2),
            &batches(2),
        )
        .await?;
    db.fenced(&sampler.fence)
        .restore_sampler_checkpoint(sampler.run, &checkpoint)
        .await?;
    let generation = db.generation(sampler.task).await?;
    assert_eq!(generation, sampler.fence.generation + 1);
    assert_eq!(db.durable(&sampler).await?.batches, 0);

    // The previous instance can neither write nor roll the recovery back.
    let before = db.durable(&sampler).await?;
    let stale = [
        previous
            .insert_batches(
                sampler.run,
                sampler.task,
                false,
                &next_batch_ids(1),
                &batches(1),
            )
            .await
            .map(drop),
        previous
            .save_sampler_checkpoint(sampler.run, &checkpoint, None)
            .await,
        previous
            .restore_sampler_checkpoint(sampler.run, &checkpoint)
            .await,
    ];
    for result in stale {
        let error = result.expect_err("the previous instance is fenced");
        assert!(error.is_retry_activation(), "{error}");
    }
    assert_eq!(db.generation(sampler.task).await?, generation);
    assert_eq!(db.durable(&sampler).await?, before);

    // The recovered instance continues at the new generation.
    let recovered = db.fenced(&SamplerFence {
        generation,
        ..sampler.fence.clone()
    });
    recovered
        .insert_batches(
            sampler.run,
            sampler.task,
            false,
            &next_batch_ids(1),
            &batches(1),
        )
        .await?;
    let mut saved = checkpoint.clone();
    saved.performance_generation = generation;
    recovered
        .save_sampler_checkpoint(sampler.run, &saved, None)
        .await?;
    assert_eq!(db.durable(&sampler).await?.batches, 1);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn a_write_waiting_for_recovery_observes_the_new_generation() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let sampler = db.sampler("ordered").await?;
    // Recovery holds the task lock exclusively while it advances the generation.
    let mut recovery = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(sampler.task ^ TASK_LOCK_OFFSET)
        .execute(&mut *recovery)
        .await?;
    sqlx::query(
        "UPDATE run_tasks SET performance_generation = performance_generation + 1 WHERE id = $1",
    )
    .bind(sampler.task)
    .execute(&mut *recovery)
    .await?;
    let store = db.fenced(&sampler.fence);
    let task = sampler.task;
    let write = tokio::spawn(async move { store.update_run_task_progress(task, 2, 1).await });
    db.wait_for_advisory_lock_waiter().await?;
    assert!(!write.is_finished(), "the fenced write waits for recovery");
    recovery.commit().await?;
    let error = write
        .await?
        .expect_err("a write ordered after recovery is fenced");
    assert!(error.is_retry_activation(), "{error}");
    assert_eq!(db.durable(&sampler).await?.task.0, 0);

    let recovered = db.fenced(&SamplerFence {
        generation: sampler.fence.generation + 1,
        ..sampler.fence.clone()
    });
    recovered.update_run_task_progress(task, 2, 1).await?;
    assert_eq!(db.durable(&sampler).await?.task.0, 2);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn the_next_task_retires_the_previous_instance_on_the_same_node() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let sampler = db.sampler("handoff").await?;
    let first = db.fenced(&sampler.fence);
    first.complete_run_task(sampler.task).await?;
    let next = db.sample_task(sampler.run, "second").await?;
    db.store.activate_next_run_task(sampler.run).await?;
    let second = db.fenced(&SamplerFence {
        task_id: next,
        generation: db.generation(next).await?,
        ..sampler.fence.clone()
    });
    second
        .insert_batches(sampler.run, next, false, &next_batch_ids(1), &batches(1))
        .await?;
    let status = json!({"probe": "previous task"});
    let error = first
        .record_checkpoint_status(sampler.run, &status)
        .await
        .expect_err("the previous task's instance is fenced");
    assert!(error.is_retry_activation(), "{error}");
    let error = first
        .insert_batches(
            sampler.run,
            sampler.task,
            false,
            &next_batch_ids(1),
            &batches(1),
        )
        .await
        .expect_err("the previous task's instance is fenced");
    assert!(error.is_retry_activation(), "{error}");
    assert_eq!(db.durable(&sampler).await?.batches, 1);
    db.finish().await
}
