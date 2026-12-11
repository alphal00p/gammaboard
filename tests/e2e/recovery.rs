//! Seeded, real-process fault sequences. See docs/operations.md#backup-and-recovery for guarantees.
use super::*;
use gammaboard::core::{SamplerAggregatorCheckpoint, SamplerQueueTuning};
use gammaboard::evaluation::AccumulatorState;
use rand::{Rng, seq::SliceRandom};

const SAMPLES: i64 = 16381;

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Pause,
    KillSampler,
    KillEvaluator,
    RestartFleet,
    DisconnectDatabase,
    Tune,
    StaleEvaluator,
    AbortCheckpoint,
}

/// Dyadic values make exact equality valid, independently of floating-point reduction order.
fn check_prefix(value: &JsonValue, offset: i64) -> anyhow::Result<usize> {
    let AccumulatorState::FullVector(state) = AccumulatorState::from_json(value)? else {
        anyhow::bail!("expected the full-vector recovery oracle");
    };
    anyhow::ensure!(
        state.values_row_major.iter().all(|value| value.is_finite()),
        "invalid accepted samples"
    );
    anyhow::ensure!(
        state.values_row_major.len() <= SAMPLES as usize,
        "sample budget exceeded"
    );
    for (index, value) in state.values_row_major.iter().enumerate() {
        anyhow::ensure!(
            *value == (offset + index as i64 + 1) as f64 / 32768.0,
            "accepted sample {index}: {value}; missing, duplicate, reordered, cross-run or incorrectly weighted contribution"
        );
    }
    Ok(state.values_row_major.len())
}

#[test]
fn exact_oracle_rejects_corruption() {
    let original = json!({"kind":"full_vector", "components":["value"],
        "values_row_major":[1.0/32768.0,2.0/32768.0,3.0/32768.0]});
    assert_eq!(check_prefix(&original, 0).unwrap(), 3);
    for corrupted in [
        json!([1.0 / 32768.0, 1.0 / 32768.0, 3.0 / 32768.0]), // duplication
        json!([1.0 / 32768.0, 3.0 / 32768.0]),                // missing contribution
        json!([2.0 / 32768.0, 1.0 / 32768.0, 3.0 / 32768.0]), // ordering
        json!([1.0 / 65536.0, 2.0 / 65536.0, 3.0 / 65536.0]), // lost weights
    ] {
        let mut value = original.clone();
        value["values_row_major"] = corrupted;
        assert!(check_prefix(&value, 0).is_err());
    }
    assert!(check_prefix(&original, 4096).is_err()); // another run's values
}

struct Recovery {
    harness: FullStackHarness,
    run: i32,
    task: i64,
    offset: i64,
    training: bool,
    trace: Vec<JsonValue>,
    checks: usize,
}

impl Recovery {
    async fn new(seed: u64, training: bool) -> anyhow::Result<Self> {
        Self::new_with_checkpoint(seed, training, Default::default()).await
    }

    async fn new_with_checkpoint(
        seed: u64,
        training: bool,
        checkpoint: gammaboard::core::CheckpointPolicy,
    ) -> anyhow::Result<Self> {
        let mut harness = FullStackHarness::new().await?;
        let python =
            std::env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recovery_sampler.py");
        let offset = (seed % 16) as i64 * 4096;
        let checkpoint_seconds = checkpoint.interval_seconds;
        let checkpoint_samples = checkpoint.interval_samples;
        let config = format!(
            r#"
name = "recovery"
[evaluator]
kind = "unit"
value_coordinate = 0
timing = {{ overhead_seconds = 0.04, sigma_overhead_seconds = 0.025, seed = {seed} }}
[sampler_aggregator_runner_params]
min_tick_time_ms = 20
frontend_sync_interval_ms = 20
performance_snapshot_interval_ms = 20
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 17
max_batch_size = 63
max_generation_size = 8191
max_batches_per_tick = 1
completed_batch_fetch_limit = 2
[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = {{ max_samples = {SAMPLES} }}
checkpoint = {{ interval_seconds = {checkpoint_seconds}, interval_samples = {checkpoint_samples} }}
accumulator = {{ config = "full_vector" }}
[task_queue.sampler.config]
kind = "process_sampler"
command = [{python:?}, "-u", {fixture:?}]

args = {{ training = {training}, window = 8191, offset = {offset} }}
"#
        );
        std::fs::write(harness.artifacts.join("run.toml"), &config)?;
        harness.add_run(&temp_config(&config));
        let run = harness.run_id("recovery").await?;
        let task = sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id=$1")
            .bind(run)
            .fetch_one(&harness.pool)
            .await?;
        harness.start_nodes(&["s", "e0", "e1"]).await?;
        let test = Self {
            harness,
            run,
            task,
            offset,
            training,
            trace: vec![],
            checks: 0,
        };
        test.resume().await?;
        test.wait_progress(7).await?;
        Ok(test)
    }

    fn event(&mut self, event: JsonValue) -> anyhow::Result<()> {
        self.trace.push(event);
        std::fs::write(
            self.harness.artifacts.join("trace.json"),
            serde_json::to_vec_pretty(&self.trace)?,
        )?;
        Ok(())
    }

    async fn resume(&self) -> anyhow::Result<()> {
        self.harness
            .assign_node("s", "sampler_aggregator", "recovery");
        for node in ["e0", "e1"] {
            self.harness.assign_node(node, "evaluator", "recovery");
        }
        Ok(())
    }

    async fn wait_progress(&self, completed: i64) -> anyhow::Result<()> {
        self.harness
            .wait_for(
                format!("at least {completed} samples"),
                Duration::from_secs(30),
                || async {
                    let (state, failure, count): (String, Option<String>, i64) = sqlx::query_as(
                "SELECT state,failure_reason,nr_completed_samples FROM run_tasks WHERE id=$1")
                .bind(self.task).fetch_one(&self.harness.pool).await?;
                    anyhow::ensure!(state != "failed", "recovery task failed: {failure:?}");
                    Ok(count >= completed)
                },
            )
            .await
    }

    async fn pause(&mut self) -> anyhow::Result<JsonValue> {
        let store = gammaboard::PgStore::new(self.harness.pool.clone());
        // Repeated pause must be idempotent, including while the first is draining.
        gammaboard::api::runs::pause_run(&store, self.run).await?;
        gammaboard::api::runs::pause_run(&store, self.run).await?;
        self.harness
            .wait_for(
                "pause drains all roles",
                Duration::from_secs(20),
                || async {
                    Ok(sqlx::query_scalar::<_, i64>(
                        "SELECT count(*) FROM nodes WHERE desired_run_id=$1 OR active_run_id=$1",
                    )
                    .bind(self.run)
                    .fetch_one(&self.harness.pool)
                    .await?
                        == 0)
                },
            )
            .await?;
        self.check().await?;
        let saved = self
            .harness
            .run_sampler_checkpoint(self.run)
            .await?
            .expect("paused checkpoint");
        self.event(json!({"paused_at":saved["completed_samples"], "generation":saved["runtime_state"]["generation"]}))?;
        Ok(saved)
    }

    async fn check(&mut self) -> anyhow::Result<()> {
        // Read one consistent database image: concurrent flushes are legitimate.
        let mut tx = self.harness.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let (state, failure, produced, completed): (String, Option<String>, i64, i64) = sqlx::query_as(
            "SELECT state,failure_reason,nr_produced_samples,nr_completed_samples FROM run_tasks WHERE id=$1")
            .bind(self.task).fetch_one(&mut *tx).await?;
        anyhow::ensure!(
            state != "failed",
            "unexpected terminal failure: {failure:?}"
        );
        anyhow::ensure!(
            0 <= completed && completed <= produced && produced <= SAMPLES,
            "invalid task accounting: {completed} <= {produced} <= {SAMPLES}"
        );
        let observable: Option<JsonValue> =
            sqlx::query_scalar("SELECT read_publication(current_observable) FROM runs WHERE id=$1")
                .bind(self.run)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(value) = observable {
            check_prefix(&value, self.offset)?;
        }
        let value: JsonValue = sqlx::query_scalar(
            "SELECT jsonb_set(sampler_checkpoint,'{observable_state}',read_publication(sampler_checkpoint->'observable_state')) FROM run_sampler_checkpoints WHERE run_id=$1",
        )
        .bind(self.run)
        .fetch_one(&mut *tx)
        .await?;
        let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(value.clone())?;
        anyhow::ensure!(
            checkpoint.task_id == self.task,
            "checkpoint changed task identity"
        );
        let saved_count = check_prefix(&checkpoint.observable_state.to_json()?, self.offset)?;
        anyhow::ensure!(
            saved_count as i64 == checkpoint.completed_samples,
            "checkpoint accumulator/cursor disagree"
        );
        let retained: i64 = sqlx::query_scalar("SELECT COALESCE(sum(batch_size),0)::bigint FROM batches WHERE run_id=$1 AND task_id=$2 AND id>$3 AND id<=$4")
            .bind(self.run).bind(self.task).bind(value["queue"]["last_completed_batch_id"].as_i64().unwrap_or(0))
            .bind(value["queue"]["last_produced_batch_id"].as_i64().unwrap_or(0)).fetch_one(&mut *tx).await?;
        let durable_produced = value["runtime_state"]["produced_samples_total"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("checkpoint has no produced cursor"))?;
        anyhow::ensure!(
            retained == durable_produced - checkpoint.completed_samples,
            "cleanup removed work needed by the durable checkpoint"
        );
        let owners: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE active_run_id=$1 AND active_role='sampler_aggregator' AND lease_expires_at>now()")
            .bind(self.run).fetch_one(&mut *tx).await?;
        anyhow::ensure!(owners <= 1, "multiple live sampler owners");
        tx.commit().await?;
        self.checks += 1;
        self.event(json!({"checked":self.checks,"state":state,"produced":produced,"completed":completed,"durable_completed":saved_count}))
    }

    async fn replace(&mut self, node: &str) -> anyhow::Result<()> {
        self.harness.kill_child(node).await?;
        self.harness.expire_node(node).await?;
        self.harness.start_node(node).await
    }

    async fn act(&mut self, action: Action, rng: &mut Xoshiro256StarStar) -> anyhow::Result<()> {
        let before = self.harness.run_sample_progress(self.run).await?.1;
        anyhow::ensure!(
            before + 17 < SAMPLES,
            "workload ended before all faults were exercised"
        );
        self.wait_progress(before + 17).await?;
        self.event(json!({"action":action}))?;
        match action {
            Action::Pause => {
                let saved = self.pause().await?;
                sleep(Duration::from_millis(rng.random_range(1..40))).await;
                anyhow::ensure!(
                    self.harness
                        .run_sampler_checkpoint(self.run)
                        .await?
                        .as_ref()
                        == Some(&saved),
                    "paused checkpoint changed without a resume"
                );
            }
            Action::KillSampler => {
                let saved = self.harness.run_sampler_checkpoint(self.run).await?;
                self.harness.kill_child("s").await?;
                anyhow::ensure!(
                    self.harness.run_sampler_checkpoint(self.run).await? == saved,
                    "SIGKILL unexpectedly advanced the durable checkpoint"
                );
                self.harness.expire_node("s").await?;
                self.harness.start_node("s").await?;
            }
            Action::KillEvaluator => {
                // Kill an evaluator while it holds claimed work. Once its lease
                // is gone the claims reopen and the survivor picks them up.
                let node = if rng.random() { "e0" } else { "e1" };
                let claimed = "SELECT count(*) FROM batches WHERE run_id=$1 AND status='claimed' AND claimed_by_node_name=$2";
                self.harness
                    .wait_for(
                        format!("{node} owns work before it dies"),
                        Duration::from_secs(10),
                        || async {
                            Ok(sqlx::query_scalar::<_, i64>(claimed)
                                .bind(self.run)
                                .bind(node)
                                .fetch_one(&self.harness.pool)
                                .await?
                                > 0)
                        },
                    )
                    .await?;
                self.harness.kill_child(node).await?;
                let stranded: i64 = sqlx::query_scalar(claimed)
                    .bind(self.run)
                    .bind(node)
                    .fetch_one(&self.harness.pool)
                    .await?;
                self.event(json!({"killed":node,"stranded_claims":stranded}))?;
                self.harness.expire_node(node).await?;
                self.harness
                    .wait_for(
                        "dead worker claims are reclaimed",
                        Duration::from_secs(45),
                        || async {
                            Ok(sqlx::query_scalar::<_, i64>(claimed)
                                .bind(self.run)
                                .bind(node)
                                .fetch_one(&self.harness.pool)
                                .await?
                                == 0)
                        },
                    )
                    .await?;
                self.harness.start_node(node).await?;
            }
            Action::RestartFleet => {
                // No orderly checkpoint: all new processes recover using the existing DB.
                for node in ["s", "e0", "e1"] {
                    // Keep the control API alive; the CLI now uses it for resume.
                    self.harness.kill_child(node).await?;
                    self.harness.expire_node(node).await?;
                }
                self.harness.start_nodes(&["s", "e0", "e1"]).await?;
            }
            Action::DisconnectDatabase => {
                sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid()")
                    .execute(&self.harness.pool).await?;
                // This fault is scoped to this test database, never another deployment.
                sleep(Duration::from_millis(150)).await;
            }
            Action::Tune => {
                let batch = rng.random_range(17..62);
                let generation = rng.random_range(97..1537);
                self.event(json!({"batch":batch,"generation":generation}))?;
                gammaboard::api::runs::update_task_queue_tuning(
                    &gammaboard::PgStore::new(self.harness.pool.clone()),
                    self.run,
                    self.task,
                    Some(SamplerQueueTuning {
                        fixed_batch_size: Some(batch),
                        max_generation_size: std::num::NonZeroUsize::new(generation),
                        ..Default::default()
                    }),
                )
                .await?;
            }
            Action::StaleEvaluator => {
                self.harness.wait_for("e0 owns work before suspension", Duration::from_secs(10), || async {
                    Ok(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM batches WHERE run_id=$1 AND status='claimed' AND claimed_by_node_name='e0')")
                        .bind(self.run).fetch_one(&self.harness.pool).await?)
                }).await?;
                self.harness.signal_child("e0", libc::SIGSTOP)?;
                self.harness.expire_node("e0").await?;
                // Suspension can catch a submission transaction holding a row lock.
                // Allow its 30s idle/statement timeout plus reclamation retries.
                self.harness.wait_for("expired worker claims are reclaimed", Duration::from_secs(45), || async {
                    Ok(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM batches WHERE run_id=$1 AND status='claimed' AND claimed_by_node_name='e0'")
                        .bind(self.run).fetch_one(&self.harness.pool).await? == 0)
                }).await?;
                self.harness.signal_child("e0", libc::SIGCONT)?;
                sleep(Duration::from_millis(50)).await;
                self.replace("e0").await?;
            }
            Action::AbortCheckpoint => {
                let saved = self.harness.run_sampler_checkpoint(self.run).await?;
                let stages = self.harness.run_stage_snapshot_count(self.run).await?;
                let mut lock = self.harness.pool.begin().await?;
                // Block only publication, allowing maintenance readers to finish.
                sqlx::query(
                    "SELECT run_id FROM run_sampler_checkpoints WHERE run_id=$1 FOR UPDATE",
                )
                .bind(self.run)
                .execute(&mut *lock)
                .await?;
                gammaboard::api::runs::pause_run(
                    &gammaboard::PgStore::new(self.harness.pool.clone()),
                    self.run,
                )
                .await?;
                self.harness.wait_for("checkpoint writer blocked before commit",Duration::from_secs(15),|| async {
                    Ok(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%INSERT INTO run_sampler_checkpoints%')")
                        .fetch_one(&self.harness.pool).await?)
                }).await?;
                self.harness.kill_child("s").await?;
                // Abort the blocked server transaction too: a client dying alone need not cancel it.
                sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%INSERT INTO run_sampler_checkpoints%'")
                    .execute(&self.harness.pool).await?;
                lock.rollback().await?;
                anyhow::ensure!(
                    self.harness.run_sampler_checkpoint(self.run).await? == saved,
                    "aborted checkpoint became visible"
                );
                anyhow::ensure!(
                    self.harness.run_stage_snapshot_count(self.run).await? == stages,
                    "aborted checkpoint published a partial stage"
                );
                self.harness.expire_node("s").await?;
                self.harness.start_node("s").await?;
            }
        }
        self.resume().await?;
        sleep(Duration::from_millis(rng.random_range(15..90))).await;
        self.check().await
    }

    async fn exercise(&mut self, seed: u64) -> anyhow::Result<()> {
        let mut rng = Xoshiro256StarStar::seed_from_u64(seed);
        // Establish an actual partial-generation checkpoint before randomized interruption.
        let saved = self.pause().await?;
        anyhow::ensure!(
            saved["runtime_state"]["generation"]["pending"].is_object(),
            "fixture failed to reach an undispatched generation boundary"
        );
        if self.training {
            anyhow::ensure!(
                saved["runtime_state"]["generation"]["training_groups"][0]["feedback"]["unmasked_values"]
                    .as_array()
                    .is_some_and(|values| !values.is_empty()),
                "fixture did not checkpoint partial training feedback"
            );
        }
        self.resume().await?;
        self.wait_progress(saved["completed_samples"].as_i64().unwrap() + 7)
            .await?;
        let mut actions = vec![
            Action::Pause,
            Action::KillSampler,
            Action::KillEvaluator,
            Action::RestartFleet,
            Action::DisconnectDatabase,
            Action::Tune,
            Action::StaleEvaluator,
            Action::AbortCheckpoint,
        ];
        actions.shuffle(&mut rng);
        for _ in 0..rng.random_range(1..=4) {
            actions.push(
                [
                    Action::Pause,
                    Action::KillEvaluator,
                    Action::Tune,
                    Action::KillSampler,
                ][rng.random_range(0..4)],
            );
        }
        for action in actions {
            self.act(action, &mut rng).await?;
        }
        self.event(json!({"faults_stopped":true}))?;
        // Completion includes every remaining timed batch, unlike the small
        // progress checks between faults. Keep one bounded completion wait;
        // final invariants below still require the entire exact sequence.
        wait_for_task_state(
            &self.harness,
            self.run,
            "completed",
            Duration::from_secs(120),
        )
        .await?;
        self.check().await?;
        let saved = self
            .harness
            .run_sampler_checkpoint(self.run)
            .await?
            .unwrap();
        let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(saved.clone())?;
        anyhow::ensure!(
            check_prefix(&checkpoint.observable_state.to_json()?, self.offset)? == SAMPLES as usize,
            "final exact sequence is incomplete"
        );
        let sampler = &saved["sampler_snapshot"]["state"];
        anyhow::ensure!(
            sampler["produced"] == SAMPLES,
            "sampler lost its generation cursor"
        );
        anyhow::ensure!(
            sampler["accepted"] == if self.training { SAMPLES } else { 0 },
            "feedback missing or delivered during inference"
        );
        anyhow::ensure!(
            sampler["pending"].as_array().is_some_and(Vec::is_empty),
            "undelivered feedback after completion"
        );
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM batches WHERE run_id=$1 AND status IN ('pending','claimed')",
        )
        .bind(self.run)
        .fetch_one(&self.harness.pool)
        .await?;
        anyhow::ensure!(open == 0, "orphan work after completion");
        self.event(json!({"passed":true,"seed":seed,"training":self.training,"samples":SAMPLES,"invariant_checks":self.checks}))
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires PostgreSQL and Python with NumPy; seeded real-process recovery test"]
async fn recovery_state_machine() -> anyhow::Result<()> {
    let seeds = std::env::var("GAMMABOARD_RECOVERY_SEEDS").unwrap_or_else(|_| "17,41".into());
    let mut cases = Vec::new();
    for seed in seeds.split(',').map(str::parse::<u64>) {
        let seed = seed?;
        for training in [false, true] {
            let started = Instant::now();
            let mut test = Recovery::new(seed, training).await?;
            test.event(json!({"seed":seed,"training":training,"samples":SAMPLES,"started_at":chrono::Utc::now()}))?;
            let result = tokio::time::timeout(Duration::from_secs(180), test.exercise(seed))
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow::anyhow!("recovery case exceeded its 180s deadline"))
                });
            if let Err(error) = &result {
                let rows: JsonValue = tokio::time::timeout(Duration::from_secs(5),sqlx::query_scalar("SELECT jsonb_build_object('sessions',(SELECT jsonb_agg(jsonb_build_object('pid',a.pid,'state',a.state,'query',a.query,'wait_event_type',a.wait_event_type,'wait_event',a.wait_event,'blocking',pg_blocking_pids(a.pid))) FROM pg_stat_activity a WHERE a.datname=current_database()),'nodes',(SELECT jsonb_agg(to_jsonb(n)) FROM nodes n),'logs',(SELECT jsonb_agg(to_jsonb(l)) FROM runtime_logs l),'runs',(SELECT jsonb_agg(to_jsonb(r)) FROM runs r),'tasks',(SELECT jsonb_agg(to_jsonb(t)) FROM run_tasks t),'checkpoints',(SELECT jsonb_agg(to_jsonb(c)) FROM run_sampler_checkpoints c),'batches',(SELECT jsonb_agg(to_jsonb(b)) FROM batches b))")
                    .fetch_one(&test.harness.pool)).await.ok().and_then(Result::ok).unwrap_or(json!(null));
                std::fs::write(
                    test.harness.artifacts.join("failure.json"),
                    serde_json::to_vec_pretty(
                        &json!({"error":format!("{error:#}"),"database":rows}),
                    )?,
                )?;
                eprintln!(
                    "Recovery seed {seed}, training={training}: {error:#}; evidence: {}",
                    test.harness.artifacts.display()
                );
            }
            cases.push(
                json!({"seed":seed,"training":training,"passed":result.is_ok(),
                "seconds":started.elapsed().as_secs_f64(),"samples":SAMPLES,
                "invariant_checks":test.checks,"artifacts":test.harness.artifacts,
                "actions":test.trace.iter().filter_map(|e|e.get("action")).collect::<Vec<_>>()}),
            );
            std::fs::write(
                test.harness
                    .artifacts
                    .parent()
                    .unwrap()
                    .join("recovery-summary.json"),
                serde_json::to_vec_pretty(&json!({"cases":cases}))?,
            )?;
            let cleanup = test.harness.cleanup().await;
            result?;
            cleanup?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires PostgreSQL and the Python process SDK"]
async fn periodic_checkpoints_recover_active_training_and_inference() -> anyhow::Result<()> {
    for (training, policy) in [
        (
            true,
            gammaboard::core::CheckpointPolicy {
                interval_seconds: 0.5,
                interval_samples: 0,
            },
        ),
        (
            false,
            gammaboard::core::CheckpointPolicy {
                interval_seconds: 0.,
                interval_samples: 255,
            },
        ),
    ] {
        let mut test = Recovery::new_with_checkpoint(17, training, policy).await?;
        test.harness.wait_for("periodic checkpoint while task is active",Duration::from_secs(30),||async {
            let (samples,state):(i64,String)=sqlx::query_as("SELECT (c.sampler_checkpoint->>'completed_samples')::bigint,t.state FROM run_sampler_checkpoints c JOIN run_tasks t ON t.id=c.task_id WHERE c.run_id=$1")
                .bind(test.run).fetch_one(&test.harness.pool).await?;
            anyhow::ensure!(state!="failed","task failed before periodic save");
            Ok(samples>=255 && state=="active")
        }).await?;
        test.check().await?;
        let stages: i64 =
            sqlx::query_scalar("SELECT count(*) FROM run_stage_snapshots WHERE task_id=$1")
                .bind(test.task)
                .fetch_one(&test.harness.pool)
                .await?;
        anyhow::ensure!(stages == 0, "periodic save created a task stage");
        let saved = test
            .harness
            .run_sampler_checkpoint(test.run)
            .await?
            .unwrap();
        let count = saved["completed_samples"].as_i64().unwrap();
        anyhow::ensure!(count < SAMPLES, "checkpoint was only made on completion");
        if training {
            anyhow::ensure!(
                saved["runtime_state"]["generation"]["training_groups"]
                    .as_array()
                    .is_some_and(|groups| !groups.is_empty()),
                "training checkpoint lost outstanding feedback"
            );
        }
        test.harness.kill_child("s").await?;
        test.harness.expire_node("s").await?;
        test.harness.start_node("s").await?;
        test.resume().await?;
        test.wait_progress(count + 17).await?;
        test.check().await?;
        wait_for_task_state(
            &test.harness,
            test.run,
            "completed",
            Duration::from_secs(120),
        )
        .await?;
        test.check().await?;
        let final_state = test
            .harness
            .run_sampler_checkpoint(test.run)
            .await?
            .unwrap();
        let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(final_state.clone())?;
        anyhow::ensure!(
            check_prefix(&checkpoint.observable_state.to_json()?, test.offset)? == SAMPLES as usize,
            "periodic recovery lost or duplicated samples"
        );
        anyhow::ensure!(
            final_state["sampler_snapshot"]["state"]["accepted"]
                == if training { SAMPLES } else { 0 },
            "feedback changed across periodic recovery"
        );
        test.harness.cleanup().await?;
    }
    Ok(())
}

/// Two nodes can briefly want one run's sampler: a restarted node keeps its
/// campaign placement while the scheduler hands the slot to another node.
/// The node without the slot must leave the run alone and wait for it.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires PostgreSQL and the Python process SDK"]
async fn sampler_waits_for_a_held_slot_before_recovering() -> anyhow::Result<()> {
    let policy = gammaboard::core::CheckpointPolicy {
        interval_seconds: 0.,
        interval_samples: 255,
    };
    let mut test = Recovery::new_with_checkpoint(41, false, policy).await?;
    test.harness.wait_for("periodic checkpoint while task is active", Duration::from_secs(30), || async {
        let samples: i64 = sqlx::query_scalar("SELECT (sampler_checkpoint->>'completed_samples')::bigint FROM run_sampler_checkpoints WHERE run_id=$1")
            .bind(test.run).fetch_one(&test.harness.pool).await?;
        Ok(samples >= 255)
    }).await?;
    test.harness.kill_child("s").await?;
    test.harness.expire_node("s").await?;
    // Stand in for a sampler that won the slot: a live node holding it. The
    // dead sampler's slot is released as any claim would do first.
    sqlx::query("UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE name='s'")
        .execute(&test.harness.pool)
        .await?;
    sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES('slot-holder','slot-holder',now()+interval '1 hour',$1,'sampler_aggregator')")
        .bind(test.run).execute(&test.harness.pool).await?;
    let (pool, task) = (test.harness.pool.clone(), test.task);
    let state = || async {
        Ok::<(i64, i64, i64, i64), anyhow::Error>(sqlx::query_as("SELECT t.performance_generation,t.nr_produced_samples,(SELECT count(*) FROM batches b WHERE b.task_id=t.id),(SELECT COALESCE(max(b.id),0) FROM batches b WHERE b.task_id=t.id) FROM run_tasks t WHERE t.id=$1")
            .bind(task).fetch_one(&pool).await?)
    };
    let before = state().await?;
    test.harness.start_node("s").await?;
    test.resume().await?;
    // A crash on the first attempt never logs a second one.
    test.harness.wait_for("s retries while the slot is held", Duration::from_secs(30), || async {
        let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM runtime_logs WHERE node_name='s' AND fields::text LIKE '%current sampler_aggregator%'")
            .fetch_one(&test.harness.pool).await?;
        Ok(attempts >= 2)
    }).await?;
    anyhow::ensure!(
        state().await? == before,
        "a node without the sampler slot rolled back the run"
    );
    sqlx::query("DELETE FROM nodes WHERE name='slot-holder'")
        .execute(&test.harness.pool)
        .await?;
    let count = test.harness.run_sample_progress(test.run).await?.1;
    test.wait_progress(count + 17).await?;
    test.check().await?;
    wait_for_task_state(
        &test.harness,
        test.run,
        "completed",
        Duration::from_secs(120),
    )
    .await?;
    test.check().await?;
    let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(
        test.harness
            .run_sampler_checkpoint(test.run)
            .await?
            .unwrap(),
    )?;
    anyhow::ensure!(
        check_prefix(&checkpoint.observable_state.to_json()?, test.offset)? == SAMPLES as usize,
        "recovery after the slot was released lost or duplicated samples"
    );
    test.harness.cleanup().await?;
    Ok(())
}
