//! A transaction holds the active sampler's node row past its lease, as a
//! database stall did on UBELIX. Real processes must fence the role, keep the
//! worker's registration and intent, resume without an operator and finish
//! with the exact result; a pause issued during the outage must still win.
use super::*;
use anyhow::Context;
use chrono::{DateTime, Utc};
use gammaboard::core::SamplerAggregatorCheckpoint;
use gammaboard::evaluation::AccumulatorState;
use sqlx::FromRow;

const RUN: &str = "lease-stall";
const BYSTANDER: &str = "bystander";
const SAMPLER: &str = "sampler_aggregator";
const SAMPLES: i64 = 8192;
/// Outlasts b7d368c5's renewal give-up: 30s from the first failed renewal,
/// which itself surfaces up to 12s after the row is locked.
const STALL: Duration = Duration::from_secs(50);

const EVIDENCE: &str = r#"
SELECT jsonb_build_object(
    'sessions', (SELECT jsonb_agg(jsonb_build_object('pid', a.pid, 'state', a.state,
        'wait_event_type', a.wait_event_type, 'blocked_by', pg_blocking_pids(a.pid),
        'query', a.query)) FROM pg_stat_activity a WHERE a.datname = current_database()),
    'nodes', (SELECT jsonb_agg(to_jsonb(n)) FROM nodes n),
    'tasks', (SELECT jsonb_agg(to_jsonb(t) - 'task' - 'task_toml') FROM run_tasks t),
    'runs', (SELECT jsonb_agg(jsonb_build_object('id', r.id, 'name', r.name,
        'produced', r.nr_produced_samples, 'completed', r.nr_completed_samples,
        'checkpoint_status', r.checkpoint_status)) FROM runs r),
    'batches', (SELECT jsonb_agg(b) FROM (SELECT run_id, status, count(*), max(retry_count)
        FROM batches GROUP BY run_id, status) b),
    'logs', (SELECT jsonb_agg(to_jsonb(l)) FROM runtime_logs l))
"#;

/// Columns that only the run's active sampler, or its checkpoint restore, writes.
#[derive(Debug, PartialEq, FromRow)]
struct Progress {
    task_state: String,
    failure_reason: Option<String>,
    task_produced: i64,
    task_completed: i64,
    run_produced: i64,
    run_completed: i64,
    batches_completed: Option<i32>,
    last_batch: Option<i64>,
    checkpoint_samples: Option<i64>,
    restored_at: Option<String>,
    restored_by: Option<String>,
    restored_samples: Option<i64>,
}

#[derive(Debug, FromRow)]
struct Node {
    uuid: String,
    live: bool,
    resume_requested: bool,
    pool_run_id: Option<i32>,
    pool_role: Option<String>,
    desired_run_id: Option<i32>,
    desired_role: Option<String>,
    active_run_id: Option<i32>,
    active_role: Option<String>,
    last_seen: Option<DateTime<Utc>>,
}

impl Node {
    fn pool(&self) -> Option<(i32, &str)> {
        self.pool_run_id.zip(self.pool_role.as_deref())
    }

    fn desired(&self) -> Option<(i32, &str)> {
        self.desired_run_id.zip(self.desired_role.as_deref())
    }

    fn active(&self) -> Option<(i32, &str)> {
        self.active_run_id.zip(self.active_role.as_deref())
    }
}

/// The fixture's values are distinct dyadics in generation order, so exact
/// equality detects lost, duplicated, reordered or re-weighted samples.
fn exact_prefix(observable: &JsonValue) -> anyhow::Result<i64> {
    let AccumulatorState::FullVector(state) = AccumulatorState::from_json(observable)? else {
        anyhow::bail!("expected a full-vector accumulator");
    };
    for (index, value) in state.values_row_major.iter().enumerate() {
        anyhow::ensure!(
            *value == (index + 1) as f64 / 32768.0,
            "sample {index} is {value}: lost, duplicated, reordered or re-weighted"
        );
    }
    Ok(state.values_row_major.len() as i64)
}

/// Runs `gb` off the async runtime and returns its failure instead of
/// panicking, so cleanup still runs.
async fn gb(harness: &FullStackHarness, args: &[&str]) -> anyhow::Result<()> {
    let mut command = harness.cli();
    command.args(args).timeout(Duration::from_secs(60));
    let output = tokio::task::spawn_blocking(move || command.output()).await??;
    anyhow::ensure!(
        output.status.success(),
        "gb {}: {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

async fn create_run(harness: &FullStackHarness, name: &str, card: &str) -> anyhow::Result<()> {
    let card_path = harness.artifacts.join(format!("{name}.toml"));
    std::fs::write(&card_path, card)?;
    let card_path = card_path.display().to_string();
    let base_dir = harness.artifacts.display().to_string();
    gb(
        harness,
        &[
            "run",
            "create",
            card_path.as_str(),
            "--base-dir",
            base_dir.as_str(),
        ],
    )
    .await
}

/// Leaves the database state beside the process logs in the artifacts.
async fn write_evidence(harness: &FullStackHarness, error: &anyhow::Error) {
    let database: JsonValue = tokio::time::timeout(
        Duration::from_secs(10),
        sqlx::query_scalar(EVIDENCE).fetch_one(&harness.pool),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(JsonValue::Null);
    let evidence = json!({"error": format!("{error:#}"), "database": database});
    if let Err(write) = std::fs::write(harness.artifacts.join("failure.json"), evidence.to_string())
    {
        eprintln!("could not write failure.json: {write}");
    }
    eprintln!(
        "lease stall: {error:#}; evidence: {}",
        harness.artifacts.display()
    );
}

struct Stall<'a> {
    harness: &'a mut FullStackHarness,
    run: i32,
    task: i64,
    /// Registration of sampler `s`; it must never change.
    uuid: String,
}

impl<'a> Stall<'a> {
    /// Starts sampler `s`, evaluator `e` (the task-control leader, as the
    /// lowest live name) and idle bystander `x`, then waits for a periodic
    /// checkpoint of the run.
    async fn start(harness: &'a mut FullStackHarness) -> anyhow::Result<Self> {
        let python =
            std::env::var("GAMMABOARD_PROCESS_PYTHON").unwrap_or_else(|_| "python3".into());
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recovery_sampler.py");
        // One evaluator takes 80ms per batch, so the run needs about 40s of
        // evaluation and is still in flight when the outage begins.
        let card = format!(
            r#"
name = "{RUN}"
[evaluator]
kind = "unit"
value_coordinate = 0
timing = {{ per_sample_seconds = 0.005 }}
[sampler_aggregator_runner_params]
frontend_sync_interval_ms = 500
[sampler_aggregator_runner_params.queue]
fixed_batch_size = 16
max_generation_size = 1024
[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = {{ max_samples = {SAMPLES} }}
checkpoint = {{ interval_seconds = 0.0, interval_samples = 512 }}
accumulator = {{ config = "full_vector" }}
[task_queue.sampler.config]
kind = "process_sampler"
command = [{python:?}, "-u", {fixture:?}]
args = {{ training = false, offset = 0 }}
"#
        );
        create_run(harness, RUN, &card).await?;
        // Has an evaluator pool but no sampler: assigning to it is unrelated.
        let bystander = format!(
            r#"
name = "{BYSTANDER}"
[evaluator]
kind = "unit"
[[task_queue]]
kind = "sample"
stop_condition = {{ max_samples = 64 }}
accumulator = {{ config = "scalar" }}
sampler = {{ config = {{ kind = "naive_monte_carlo" }} }}
"#
        );
        create_run(harness, BYSTANDER, &bystander).await?;
        harness.start_nodes(&["e", "s", "x"]).await?;
        gb(harness, &["worker", "assign", "s", RUN, "--role", SAMPLER]).await?;
        gb(
            harness,
            &["worker", "assign", "e", RUN, "--role", "evaluator"],
        )
        .await?;
        let run = harness.run_id(RUN).await?;
        let task = sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id = $1")
            .bind(run)
            .fetch_one(&harness.pool)
            .await?;
        let mut stall = Self {
            harness,
            run,
            task,
            uuid: String::new(),
        };
        let (sampler, _) = stall
            .wait(
                "a periodic checkpoint",
                Duration::from_secs(60),
                |node, progress| {
                    node.active() == Some((run, SAMPLER))
                        && progress
                            .checkpoint_samples
                            .is_some_and(|samples| samples >= 512)
                },
            )
            .await?;
        stall.uuid = sampler.uuid;
        Ok(stall)
    }

    async fn node(&self, name: &str) -> anyhow::Result<Node> {
        Ok(sqlx::query_as(
            "SELECT uuid, lease_expires_at > now() AS live, resume_requested, pool_run_id,
                pool_role, desired_run_id, desired_role, active_run_id, active_role, last_seen
             FROM nodes WHERE name = $1",
        )
        .bind(name)
        .fetch_one(&self.harness.pool)
        .await?)
    }

    async fn progress(&self) -> anyhow::Result<Progress> {
        Ok(sqlx::query_as(
            r#"
            SELECT t.state AS task_state, t.failure_reason,
                t.nr_produced_samples AS task_produced, t.nr_completed_samples AS task_completed,
                r.nr_produced_samples AS run_produced, r.nr_completed_samples AS run_completed,
                r.batches_completed,
                (SELECT max(id) FROM batches WHERE run_id = r.id) AS last_batch,
                (SELECT (sampler_checkpoint->>'completed_samples')::bigint
                 FROM run_sampler_checkpoints WHERE run_id = r.id) AS checkpoint_samples,
                r.checkpoint_status->>'restored_at' AS restored_at,
                r.checkpoint_status->>'restored_by' AS restored_by,
                (r.checkpoint_status->>'restored_samples')::bigint AS restored_samples
            FROM runs r JOIN run_tasks t ON t.run_id = r.id
            WHERE r.id = $1
            "#,
        )
        .bind(self.run)
        .fetch_one(&self.harness.pool)
        .await?)
    }

    /// The test never restarts a process, so any exit is a failure.
    fn running(&mut self) -> anyhow::Result<()> {
        for managed in &mut self.harness.children {
            if let Some(status) = managed.child.try_wait()? {
                anyhow::bail!("process {} exited with {status}", managed.label);
            }
        }
        Ok(())
    }

    /// Polls sampler `s` and the run until `done`, failing early when a
    /// process exits, the task fails or the sampler's registration changes.
    async fn wait(
        &mut self,
        what: &str,
        timeout: Duration,
        mut done: impl FnMut(&Node, &Progress) -> bool,
    ) -> anyhow::Result<(Node, Progress)> {
        let deadline = Instant::now() + timeout;
        loop {
            self.running()?;
            let (node, progress) = (self.node("s").await?, self.progress().await?);
            anyhow::ensure!(
                self.uuid.is_empty() || node.uuid == self.uuid,
                "sampler registration changed while waiting for {what}: {node:?}"
            );
            anyhow::ensure!(
                progress.task_state != "failed",
                "task failed while waiting for {what}: {:?}",
                progress.failure_reason
            );
            if done(&node, &progress) {
                return Ok((node, progress));
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {node:?} {progress:?}"
            );
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until some session (`blocked`) queues behind `locker`, or until no
    /// session on this database is blocked directly or transitively behind it.
    async fn blocked_by(&self, locker: i32, blocked: bool) -> anyhow::Result<()> {
        let query = if blocked {
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))"
        } else {
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database()
               AND pid <> $1
               AND (cardinality(pg_blocking_pids(pid)) > 0
                    OR (state = 'idle in transaction' AND query LIKE '%nodes%'))"
        };
        self.harness
            .wait_for(
                format!("sessions blocked by the row lock: {blocked}"),
                Duration::from_secs(20),
                || async {
                    let count: i64 = sqlx::query_scalar(query)
                        .bind(locker)
                        .fetch_one(&self.harness.pool)
                        .await?;
                    Ok((count > 0) == blocked)
                },
            )
            .await
    }

    /// Locks the sampler's node row until its lease lapses and `hold` has
    /// passed, then releases it while the worker is stopped and sweeps again,
    /// so the expired row is processed before the worker's late renewal.
    /// Returns the progress frozen by the outage.
    async fn outlast_lease(&mut self, hold: Duration) -> anyhow::Result<Progress> {
        let run = self.run;
        let mut locker = self.harness.pool.begin().await?;
        sqlx::query("SET LOCAL idle_in_transaction_session_timeout = 0")
            .execute(&mut *locker)
            .await?;
        let locker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *locker)
            .await?;
        sqlx::query("SELECT 1 FROM nodes WHERE name = 's' FOR UPDATE")
            .execute(&mut *locker)
            .await?;
        let locked_at = Instant::now();
        self.blocked_by(locker_pid, true)
            .await
            .context("the sampler's renewal never queued behind the row lock")?;
        let (lapsed, progress) = self
            .wait(
                "the sampler lease to lapse",
                Duration::from_secs(30),
                |node, _| !node.live,
            )
            .await?;
        anyhow::ensure!(
            lapsed.active() == Some((run, SAMPLER))
                && progress.task_state == "active"
                && progress.task_completed < SAMPLES,
            "the outage must start mid-run: {lapsed:?} {progress:?}"
        );
        // An unrelated assignment sweeps expired leases; it must skip this row.
        let bystander = self.harness.run_id(BYSTANDER).await?;
        gb(
            self.harness,
            &["worker", "assign", "x", BYSTANDER, "--role", "evaluator"],
        )
        .await
        .context("unrelated assignment while the sampler row is locked")?;
        anyhow::ensure!(
            self.node("x").await?.desired() == Some((bystander, "evaluator")),
            "the unrelated assignment did not apply"
        );
        // The worker dropped its role before the lease lapsed. Statements it
        // left queued on the lock end within the 5s lock_timeout.
        sleep(Duration::from_secs(2)).await;
        let frozen = self.progress().await?;
        sleep(hold.saturating_sub(locked_at.elapsed())).await;
        self.running()?;
        let progress = self.progress().await?;
        anyhow::ensure!(
            progress == frozen,
            "the sampler kept writing after its lease lapsed: {frozen:?} -> {progress:?}"
        );
        // Stopped, the worker cannot renew, and its queued statements time out.
        self.harness.signal_child("s", libc::SIGSTOP)?;
        self.blocked_by(locker_pid, false).await?;
        locker.rollback().await?;
        gb(
            self.harness,
            &["worker", "assign", "x", BYSTANDER, "--role", "evaluator"],
        )
        .await?;
        let swept = self.node("s").await?;
        anyhow::ensure!(
            !swept.live
                && !swept.resume_requested
                && swept.pool() == Some((run, SAMPLER))
                && swept.desired() == Some((run, SAMPLER))
                && swept.active().is_none(),
            "the sweep must revoke the expired role and keep its intent: {swept:?}"
        );
        Ok(frozen)
    }

    /// No operator acts: the same worker reclaims its role from the checkpoint
    /// the outage left behind.
    async fn recover_without_resume(&mut self) -> anyhow::Result<()> {
        let frozen = self.outlast_lease(STALL).await?;
        self.harness.signal_child("s", libc::SIGCONT)?;
        let run = self.run;
        self.wait(
            "the worker to reclaim its role",
            Duration::from_secs(60),
            |node, progress| {
                node.live
                    && node.active() == Some((run, SAMPLER))
                    && progress.restored_at != frozen.restored_at
            },
        )
        .await?;
        self.complete(&frozen).await
    }

    /// A pause issued during the outage wins: the recovered worker idles until
    /// an operator assigns the run again.
    async fn pause_during_outage(&mut self) -> anyhow::Result<()> {
        let frozen = self.outlast_lease(Duration::ZERO).await?;
        gb(self.harness, &["run", "pause", RUN]).await?;
        self.harness.signal_child("s", libc::SIGCONT)?;
        // Each renewal of the recovered lease is followed by a reconcile pass.
        let mut renewals = HashSet::new();
        let (idle, progress) = self
            .wait(
                "three renewals of the recovered lease",
                Duration::from_secs(30),
                |node, _| {
                    if node.live {
                        renewals.insert(node.last_seen);
                    }
                    renewals.len() >= 3
                },
            )
            .await?;
        anyhow::ensure!(
            idle.pool() == Some((self.run, SAMPLER))
                && idle.desired().is_none()
                && idle.active().is_none()
                && progress == frozen,
            "lease recovery resumed a paused run: {idle:?} {frozen:?} -> {progress:?}"
        );
        gb(
            self.harness,
            &["worker", "assign", "s", RUN, "--role", SAMPLER],
        )
        .await?;
        gb(
            self.harness,
            &["worker", "assign", "e", RUN, "--role", "evaluator"],
        )
        .await?;
        self.complete(&frozen).await
    }

    /// The task ends with exactly `SAMPLES` distinct samples. Its last
    /// restore was by `s` from the checkpoint the outage left, and nothing
    /// failed.
    async fn complete(&mut self, frozen: &Progress) -> anyhow::Result<()> {
        let (sampler, progress) = self
            .wait(
                "task completion",
                Duration::from_secs(150),
                |_, progress| {
                    progress.task_state == "completed"
                        && progress.run_completed == progress.task_completed
                },
            )
            .await?;
        anyhow::ensure!(
            sampler.live && !sampler.resume_requested,
            "sampler at completion: {sampler:?}"
        );
        anyhow::ensure!(
            [
                progress.task_produced,
                progress.task_completed,
                progress.run_produced,
                progress.run_completed
            ] == [SAMPLES; 4],
            "sample accounting: {progress:?}"
        );
        anyhow::ensure!(
            progress.restored_by.as_deref() == Some("s")
                && progress.restored_samples == frozen.checkpoint_samples,
            "expected a restore by s from the checkpoint the outage left: {frozen:?} -> {progress:?}"
        );
        let unfinished: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM run_tasks WHERE state = 'failed')
                + (SELECT count(*) FROM batches WHERE status IN ('failed', 'pending', 'claimed'))",
        )
        .fetch_one(&self.harness.pool)
        .await?;
        anyhow::ensure!(
            unfinished == 0,
            "{unfinished} failed tasks or unfinished batches"
        );
        let saved = self
            .harness
            .run_sampler_checkpoint(self.run)
            .await?
            .context("missing final checkpoint")?;
        let checkpoint: SamplerAggregatorCheckpoint = serde_json::from_value(saved.clone())?;
        anyhow::ensure!(
            checkpoint.task_id == self.task
                && checkpoint.completed_samples == SAMPLES
                && exact_prefix(&checkpoint.observable_state.to_json()?)? == SAMPLES,
            "the final checkpoint is not the exact result"
        );
        let cursor = &saved["sampler_snapshot"]["state"];
        anyhow::ensure!(
            cursor["produced"].as_i64() == Some(SAMPLES) && cursor["accepted"].as_i64() == Some(0),
            "sampler generation cursor: {cursor}"
        );
        if let Some(current) = self.harness.run_current_accumulator(self.run).await? {
            exact_prefix(&current)?;
        }
        self.running()
    }
}

enum Outage {
    Unattended,
    Paused,
}

async fn lease_stall(outage: Outage) -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let scenario = async {
        let mut stall = Stall::start(&mut harness).await?;
        match outage {
            Outage::Unattended => stall.recover_without_resume().await,
            Outage::Paused => stall.pause_during_outage().await,
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(300), scenario)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("lease stall exceeded its 300s deadline")));
    if let Err(error) = &result {
        write_evidence(&harness, error).await;
    }
    // Kills every process group, stopped or not, and drops the database.
    let cleanup = harness.cleanup().await;
    result.and(cleanup)
}

#[tokio::test]
#[ignore = "requires PostgreSQL with CREATE DATABASE and Python with NumPy; ~2 min outage"]
async fn sampler_resumes_after_its_node_row_is_locked_past_its_lease() -> anyhow::Result<()> {
    lease_stall(Outage::Unattended).await
}

#[tokio::test]
#[ignore = "requires PostgreSQL with CREATE DATABASE and Python with NumPy; ~1.5 min outage"]
async fn pause_during_a_lease_outage_keeps_the_recovered_sampler_idle() -> anyhow::Result<()> {
    lease_stall(Outage::Paused).await
}
