//! Node-local worker orchestration and role reconciliation.
//!
//! A `node run` process is role-agnostic. Desired role/run comes from DB.
//! The supervisor loop polls desired assignment, reconciles one in-process role runner,
//! and ticks it until desired assignment changes or the role finishes.
//!
//! # Lease contract
//!
//! A background task renews the node lease every `announce_interval`, measured
//! between send times, and abandons an attempt after `announce_timeout`. A
//! renewal sent at `t` that succeeds extends the lease to at least
//! `t + lease_duration` (`announce_node`). The active role may run until
//! `t + lease_duration - lease_stop_margin` for the latest such `t`. Renewals
//! are sequential, so the next one is sent by `t + max(announce_interval,
//! announce_timeout)`; the configuration requires that it can still succeed
//! before the deadline, so a role stops only when a renewal fails or times out.
//! A discontinuity invalidates the in-memory role. At the next poll the
//! supervisor drops it without a final checkpoint. Synchronous work cannot be
//! preempted, so a later heartbeat must never hide an intervening lapse.
//! Database ownership checks protect writes already in flight.
//!
//! The node then only keeps renewing. Once a renewal succeeds again, it re-reads
//! shutdown requests, clears the abandoned role's current-assignment record and
//! reconciles its desired assignment afresh, so a role restarts only while it is
//! still desired. The node exits with an error when no renewal succeeds within
//! `lease_recovery_timeout` of the last success, or when a renewal fails with a
//! non-database error.

mod active_worker;
mod reconcile;
mod role_runner;
#[cfg(test)]
mod tests;

use crate::core::traits::{NODE_INTENT_RETENTION, NODE_LEASE};
use crate::core::{
    AggregationStore, AssignmentTarget, ControlPlaneStore, NodeCapabilities, NodeLeaseRenewal,
    RunReadStore, RunSpecStore, RunTaskStore, StoreError, WorkQueueStore, WorkerRole,
};
use crate::runners::activity::{self, CURRENT};
use crate::runners::{TaskControlLoop, TaskControlLoopConfig, role_db_pool_size};
use crate::stores::init_pg_store;
use rand::Rng;
use std::future;
use std::pin::Pin;
use std::time::Duration;
use tokio::signal;
#[cfg(unix)]
use tokio::signal::unix::{self, SignalKind};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant, Sleep};
use tracing::{Instrument, Level, Span, debug, error, info, span, warn};
use uuid::Uuid;

use self::active_worker::ActiveWorker;
use self::role_runner::RoleRunner;

/// Lease renewal leaves CPU accounting out. Charge the interval since the last
/// accounting this often; task transitions close their own interval.
const CPU_ACCOUNTING_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct NodeRunnerConfig {
    pub capabilities: NodeCapabilities,
    pub max_consecutive_start_failures: u32,
    pub reconcile_initial_backoff: Duration,
    pub reconcile_backoff_factor: f64,
    pub reconcile_max_backoff: Duration,
    /// Period of lease renewals, measured between send times.
    pub announce_interval: Duration,
    /// Delay before retrying a failed renewal during startup or while the
    /// lease may still be valid; later retries follow a jittered
    /// `announce_interval`.
    pub announce_retry_interval: Duration,
    /// Bound on one renewal attempt.
    pub announce_timeout: Duration,
    /// Startup only: stop without an error when no announce succeeded this long.
    pub announce_failure_timeout: Duration,
    /// Lease granted by one successful renewal. Must not exceed the lease that
    /// `announce_node` grants.
    pub lease_duration: Duration,
    /// The active role stops this long before the earliest possible expiry.
    pub lease_stop_margin: Duration,
    /// After startup, exit with an error once no renewal succeeded this long.
    pub lease_recovery_timeout: Duration,
}

pub trait NodeRunnerStore:
    RunSpecStore
    + RunTaskStore
    + ControlPlaneStore
    + AggregationStore
    + RunReadStore
    + WorkQueueStore
    + Clone
    + Send
    + Sync
    + 'static
{
}

impl<T> NodeRunnerStore for T where
    T: RunSpecStore
        + RunTaskStore
        + ControlPlaneStore
        + AggregationStore
        + RunReadStore
        + WorkQueueStore
        + Clone
        + Send
        + Sync
        + 'static
{
}

impl Default for NodeRunnerConfig {
    fn default() -> Self {
        Self {
            capabilities: NodeCapabilities::default(),
            max_consecutive_start_failures: 3,
            reconcile_initial_backoff: Duration::from_millis(50),
            reconcile_backoff_factor: 2.0,
            reconcile_max_backoff: Duration::from_millis(2_000),
            announce_interval: Duration::from_secs(2),
            announce_retry_interval: Duration::from_millis(500),
            announce_timeout: Duration::from_secs(3),
            announce_failure_timeout: Duration::from_secs(30),
            // `announce_node` grants 10 s. A role stops 6 s after the last
            // successful renewal was sent: the next renewal is sent within 3 s
            // and succeeds within 3 s more, or the role stops 4 s before the
            // lease can expire.
            lease_duration: NODE_LEASE,
            lease_stop_margin: Duration::from_secs(4),
            lease_recovery_timeout: Duration::from_secs(600),
        }
    }
}

impl NodeRunnerConfig {
    /// How long after a successful renewal was sent the active role may run.
    fn role_window(&self) -> Duration {
        self.lease_duration.saturating_sub(self.lease_stop_margin)
    }

    /// The renewal after a successful one, sent once both the interval and
    /// that renewal are over, must be able to succeed before the role deadline,
    /// so that slow but successful renewals never stop a healthy role.
    fn validate_lease_timing(&self) -> Result<(), StoreError> {
        if self.lease_duration > NODE_LEASE || self.lease_recovery_timeout > NODE_INTENT_RETENTION {
            return Err(StoreError::invalid_input(format!(
                "worker lease and recovery timers must fit the store grant of {NODE_LEASE:?} and retention of {NODE_INTENT_RETENTION:?}"
            )));
        }
        let next_renewal_sent = self.announce_interval.max(self.announce_timeout);
        if self.lease_stop_margin.is_zero()
            || next_renewal_sent + self.announce_timeout > self.role_window()
        {
            return Err(StoreError::invalid_input(format!(
                "inconsistent node lease timing: max(announce_interval ({:?}), announce_timeout \
                 ({:?})) + announce_timeout must not exceed lease_duration ({:?}) - \
                 lease_stop_margin ({:?}), and the margin must be positive",
                self.announce_interval,
                self.announce_timeout,
                self.lease_duration,
                self.lease_stop_margin
            )));
        }
        Ok(())
    }
}

/// Lease state published by the renewal task.
#[derive(Debug, Clone, Default)]
struct LeaseStatus {
    /// Incremented on every break in continuity. The watch channel may
    /// collapse any number of outage and recovery notifications into one.
    generation: u64,
    /// Send time of the latest successful renewal: the lease lasts at least
    /// until this instant plus the lease duration.
    renewed_at: Option<Instant>,
    /// Failed renewal attempts since then, and the latest failure.
    failures: u32,
    last_error: Option<String>,
    /// A renewal failed with a non-database error: this process cannot hold
    /// the lease anymore, and renewal has stopped.
    rejected: Option<StoreError>,
}

/// Background lease renewal of this node.
struct LeaseRenewal {
    status: watch::Receiver<LeaseStatus>,
    task: JoinHandle<()>,
}

impl LeaseRenewal {
    async fn stop(self) {
        self.task.abort();
        if let Err(err) = self.task.await
            && !err.is_cancelled()
        {
            warn!("lease renewal task failed: {err}");
        }
    }
}

/// How waiting for a renewal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseWait {
    Renewed,
    Stopped,
    TimedOut,
}

/// The supervisor's view of the lease kept by the renewal task.
struct LeaseMonitor {
    status: watch::Receiver<LeaseStatus>,
    /// A new generation is accepted only after the previous role is gone.
    generation: u64,
    /// How long after a successful renewal was sent the active role may run.
    role_window: Duration,
    /// Role deadline timer, re-armed only when a renewal has moved the deadline.
    deadline: Pin<Box<Sleep>>,
}

impl LeaseMonitor {
    fn new(status: watch::Receiver<LeaseStatus>, role_window: Duration) -> Self {
        Self {
            status,
            generation: 0,
            role_window,
            deadline: Box::pin(time::sleep_until(Instant::now())),
        }
    }

    fn status(&self) -> LeaseStatus {
        self.status.borrow().clone()
    }

    /// Instant from which no role may run, or `None` when none may run at all.
    fn role_deadline(&self) -> Option<Instant> {
        Self::deadline_for(&self.status, self.generation, self.role_window)
    }

    fn deadline_for(
        status: &watch::Receiver<LeaseStatus>,
        generation: u64,
        window: Duration,
    ) -> Option<Instant> {
        if status.has_changed().is_err() {
            return None;
        }
        let status = status.borrow();
        if status.rejected.is_some() || generation != status.generation {
            return None;
        }
        status.renewed_at.map(|sent| sent + window)
    }

    fn role_may_run(&self) -> bool {
        self.role_deadline()
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    /// Resolves once the role deadline has passed; renewals meanwhile move it.
    async fn role_deadline_passed(&mut self) {
        while let Some(deadline) = self.role_deadline() {
            if Instant::now() >= deadline {
                return;
            }
            if self.deadline.deadline() != deadline {
                self.deadline.as_mut().reset(deadline);
            }
            tokio::select! {
                () = self.deadline.as_mut() => {}
                changed = self.status.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Wait, without touching the database, until a role may run again.
    async fn wait_for_renewal(
        &mut self,
        signals: &mut StopSignals,
        give_up_at: Instant,
    ) -> Result<LeaseWait, StoreError> {
        loop {
            {
                let latest = self.status.borrow_and_update();
                if let Some(err) = latest.rejected.clone() {
                    return Err(err);
                }
                self.generation = latest.generation;
            }
            if self.role_may_run() {
                return Ok(LeaseWait::Renewed);
            }
            tokio::select! {
                biased;
                () = signals.recv() => return Ok(LeaseWait::Stopped),
                changed = self.status.changed() => {
                    if changed.is_err() {
                        return Err(StoreError::store("lease renewal task exited unexpectedly"));
                    }
                }
                () = time::sleep_until(give_up_at) => return Ok(LeaseWait::TimedOut),
            }
        }
    }
}

/// Process stop requests: Ctrl-C and, on Unix, SIGTERM.
struct StopSignals {
    stop: Pin<Box<dyn Future<Output = ()>>>,
    fired: bool,
}

impl StopSignals {
    fn new(stop: impl Future<Output = ()> + 'static) -> Self {
        Self {
            stop: Box::pin(stop),
            fired: false,
        }
    }

    #[cfg(unix)]
    fn os() -> Result<Self, StoreError> {
        let mut sigterm = unix::signal(SignalKind::terminate()).map_err(|err| {
            StoreError::store(format!("failed to install SIGTERM handler: {err}"))
        })?;
        Ok(Self::new(async move {
            tokio::select! {
                _ = signal::ctrl_c() => info!("stopping node-runner"),
                _ = sigterm.recv() => info!("stopping node-runner (SIGTERM)"),
            }
        }))
    }

    #[cfg(not(unix))]
    fn os() -> Result<Self, StoreError> {
        Ok(Self::new(async {
            let _ = signal::ctrl_c().await;
            info!("stopping node-runner");
        }))
    }

    /// Resolves once a stop was requested, and immediately from then on.
    async fn recv(&mut self) {
        if !self.fired {
            self.stop.as_mut().await;
            self.fired = true;
        }
    }

    async fn fired_now(&mut self) -> bool {
        tokio::select! {
            biased;
            () = self.recv() => true,
            () = future::ready(()) => false,
        }
    }
}

/// Whether the supervisor continues after one step.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StepOutcome {
    Continue,
    Stop,
    Restart(String),
}

pub(super) struct ActiveRoleRunner<S: NodeRunnerStore> {
    target: AssignmentTarget,
    worker: ActiveWorker<S>,
    context_span: Span,
    runner: Box<dyn RoleRunner>,
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct RetryState {
    pub(super) blocked_target: Option<AssignmentTarget>,
    pub(super) failure_target: Option<AssignmentTarget>,
    pub(super) consecutive_failures: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartErrorDisposition {
    Propagate,
    Retry,
    Counted { blocked: bool },
}

impl RetryState {
    fn reset_for_desired_target_change(&mut self, desired_target: Option<AssignmentTarget>) {
        if desired_target != self.failure_target {
            self.failure_target = desired_target;
            self.consecutive_failures = 0;
            if self.blocked_target != desired_target {
                self.blocked_target = None;
            }
        }
    }

    fn is_blocked(&self, target: AssignmentTarget) -> bool {
        self.blocked_target == Some(target)
    }

    fn clear(&mut self) {
        self.failure_target = None;
        self.consecutive_failures = 0;
        self.blocked_target = None;
    }

    fn note_failure(&mut self, target: AssignmentTarget, max_consecutive_failures: u32) -> bool {
        if self.failure_target == Some(target) {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.failure_target = Some(target);
            self.consecutive_failures = 1;
        }
        if self.consecutive_failures >= max_consecutive_failures {
            self.blocked_target = Some(target);
            return true;
        }
        false
    }

    fn note_start_error(
        &mut self,
        target: AssignmentTarget,
        error: &StoreError,
        max_consecutive_failures: u32,
    ) -> StartErrorDisposition {
        // The run loop handles both; a restart is not a failed start.
        if error.is_database_error() || error.is_restart_process() {
            StartErrorDisposition::Propagate
        } else if error.is_retry_activation() {
            StartErrorDisposition::Retry
        } else {
            StartErrorDisposition::Counted {
                blocked: self.note_failure(target, max_consecutive_failures),
            }
        }
    }
}

/// Environment variable through which a restarted node process keeps its node
/// UUID, and with it its assignment; see [`NodeExit::Restart`].
pub const NODE_UUID_ENV: &str = "GAMMABOARD_NODE_UUID";

/// How [`NodeRunner::run`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeExit {
    Stopped,
    /// The assignment needs a fresh process ([`StoreError::RestartProcess`]).
    /// The caller replaces this process with a new one, keeping `node_uuid`
    /// through [`NODE_UUID_ENV`]. The node's lease has just been renewed and
    /// its assignment is kept.
    Restart {
        node_uuid: String,
    },
}

pub struct NodeRunner<S: NodeRunnerStore> {
    store: S,
    database_url: String,
    node_name: String,
    node_uuid: String,
    config: NodeRunnerConfig,
    active_runner: Option<ActiveRoleRunner<S>>,
    retry_state: RetryState,
    reconcile_backoff: Duration,
    /// A lapse or inconclusive claim/release may have left an active database
    /// assignment without a corresponding in-memory runner.
    stale_current_record: bool,
}

impl<S: NodeRunnerStore> NodeRunner<S> {
    pub fn new(
        store: S,
        database_url: impl Into<String>,
        node_name: impl Into<String>,
        config: NodeRunnerConfig,
    ) -> Self {
        Self {
            store,
            database_url: database_url.into(),
            node_name: node_name.into(),
            node_uuid: Uuid::new_v4().to_string(),
            reconcile_backoff: config.reconcile_initial_backoff,
            config,
            active_runner: None,
            retry_state: RetryState::default(),
            stale_current_record: false,
        }
    }

    /// Continue as the node UUID of the process this one replaced.
    pub fn with_node_uuid(mut self, node_uuid: impl Into<String>) -> Self {
        self.node_uuid = node_uuid.into();
        self
    }

    pub(super) fn reset_reconcile_backoff(&mut self) {
        self.reconcile_backoff = self.config.reconcile_initial_backoff;
    }

    fn next_reconcile_sleep(&mut self) -> Duration {
        let current = self.reconcile_backoff;
        let next_secs = (current.as_secs_f64() * self.config.reconcile_backoff_factor)
            .min(self.config.reconcile_max_backoff.as_secs_f64());
        self.reconcile_backoff = Duration::from_secs_f64(next_secs);
        let mut rng = rand::rng();
        let jitter = rng.random_range(0.5..=1.5);
        Duration::from_secs_f64((current.as_secs_f64() * jitter).max(0.0))
    }

    fn current_target(&self) -> Option<AssignmentTarget> {
        self.active_runner.as_ref().map(|runner| runner.target)
    }

    async fn init_role_store(
        &self,
        role: WorkerRole,
        max_connections: u32,
    ) -> Result<crate::PgStore, StoreError> {
        let effective = role_db_pool_size(role, max_connections);
        if effective != max_connections {
            warn!(
                requested = max_connections,
                effective,
                ?role,
                "worker DB pool size capped for role"
            );
        }
        init_pg_store(&self.database_url, effective)
            .await
            .map_err(StoreError::from)
    }

    /// Renew the lease until aborted, publishing every outcome. Telemetry is
    /// written only between renewals and never delays the next one.
    fn spawn_lease_renewal_task(&self) -> LeaseRenewal {
        let (status_tx, status) = watch::channel(LeaseStatus::default());
        let store = self.store.clone();
        let node_name = self.node_name.clone();
        let node_uuid = self.node_uuid.clone();
        let capabilities = self.config.capabilities.clone();
        let announce_interval = self.config.announce_interval;
        let announce_retry_interval = self.config.announce_retry_interval;
        let announce_timeout = self.config.announce_timeout;
        let lease_duration = self.config.lease_duration;
        let role_window = self.config.role_window();
        let activity_handle = activity::current();
        let task = tokio::spawn(async move {
            let mut failing_since: Option<Instant> = None;
            let mut last_cpu_accounting = Instant::now();
            loop {
                let sent = Instant::now();
                let registered = status_tx.borrow().renewed_at.is_some();
                let renewed = time::timeout(announce_timeout, async {
                    if registered {
                        store
                            .renew_node_lease(&node_name, &node_uuid, &capabilities)
                            .await
                    } else {
                        store
                            .announce_node(&node_name, &node_uuid, &capabilities)
                            .await
                            .map(|()| NodeLeaseRenewal::Continuous)
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    Err(StoreError::Database(format!(
                        "heartbeat exceeded {}s",
                        announce_timeout.as_secs_f64()
                    )))
                });
                let next_attempt = match renewed {
                    Ok(outcome) => {
                        let generation = {
                            let last = status_tx.borrow();
                            let missed_deadline = last
                                .renewed_at
                                .is_some_and(|before| Instant::now() >= before + role_window);
                            last.generation
                                + u64::from(
                                    missed_deadline || outcome == NodeLeaseRenewal::Recovered,
                                )
                        };
                        let previous = status_tx.send_replace(LeaseStatus {
                            generation,
                            renewed_at: Some(sent),
                            ..LeaseStatus::default()
                        });
                        if let Some(since) = failing_since.take() {
                            info!(
                                startup = previous.renewed_at.is_none(),
                                retries = previous.failures,
                                downtime_ms = since.elapsed().as_millis() as u64,
                                "node announce recovered after retries"
                            );
                        }
                        if previous.renewed_at.is_none() {
                            info!("node startup announce succeeded");
                        }
                        let next_attempt = sent + announce_interval;
                        if let Some(handle) = &activity_handle
                            && Instant::now() < next_attempt
                        {
                            let snapshot = activity::snapshot(handle);
                            match time::timeout_at(
                                next_attempt,
                                store.record_worker_activity(&node_uuid, &snapshot),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => warn!(%err, "failed to persist worker activity"),
                                Err(_) => debug!(
                                    "worker activity write outlasted the renewal interval; skipped"
                                ),
                            }
                        }
                        if last_cpu_accounting.elapsed() >= CPU_ACCOUNTING_INTERVAL
                            && Instant::now() < next_attempt
                        {
                            match time::timeout_at(
                                next_attempt,
                                store.account_node_cpu_time(&node_name, &node_uuid),
                            )
                            .await
                            {
                                Ok(Ok(())) => last_cpu_accounting = Instant::now(),
                                Ok(Err(err)) => warn!(%err, "failed to account worker CPU time"),
                                Err(_) => debug!(
                                    "worker CPU accounting outlasted the renewal interval; skipped"
                                ),
                            }
                        }
                        next_attempt
                    }
                    Err(err) => {
                        let since = *failing_since.get_or_insert(sent);
                        let rejected = !err.is_database_error();
                        let mut failures = 0;
                        let mut renewed_at = None;
                        status_tx.send_modify(|status| {
                            status.failures = status.failures.saturating_add(1);
                            status.last_error = Some(err.to_string());
                            if rejected {
                                status.rejected = Some(err.clone());
                            }
                            failures = status.failures;
                            renewed_at = status.renewed_at;
                        });
                        if rejected {
                            error!(
                                retries = failures,
                                error = %err,
                                "node announce was rejected; this process cannot hold the node lease"
                            );
                            return;
                        }
                        if failures == 1 || failures.is_multiple_of(10) {
                            warn!(
                                startup = renewed_at.is_none(),
                                retries = failures,
                                elapsed_ms = since.elapsed().as_millis() as u64,
                                last_error = %err,
                                "node announce failed; retrying"
                            );
                        }
                        // Retry quickly while a renewal can still keep the lease,
                        // then at the jittered renewal cadence, so that workers
                        // do not reconnect in lockstep after an outage.
                        let now = Instant::now();
                        let delay = if renewed_at.is_none_or(|sent| now < sent + lease_duration) {
                            announce_retry_interval
                        } else {
                            announce_interval.mul_f64(rand::rng().random_range(0.75..=1.25))
                        };
                        now + delay
                    }
                };
                time::sleep_until(next_attempt).await;
            }
        });

        LeaseRenewal { status, task }
    }

    /// Abandon the active role without persisting it. Recovery reads the
    /// assignment and durable state again, even if a renewal already arrived.
    fn suspend_for_lease(&mut self, lease: &LeaseMonitor) {
        let status = lease.status();
        let last_error = status.last_error.as_deref().unwrap_or("");
        self.stale_current_record = true;
        match self.active_runner.take() {
            Some(active) => error!(
                node_name = %self.node_name,
                node_uuid = %self.node_uuid,
                run_id = active.target.run_id,
                role = %active.target.role,
                retries = status.failures,
                last_error,
                "node lease continuity lost, abandoned the active role"
            ),
            None => warn!(
                node_name = %self.node_name,
                node_uuid = %self.node_uuid,
                retries = status.failures,
                last_error,
                "node lease renewal is failing; pausing assignment control until it is renewed"
            ),
        }
    }

    /// Stop the active role on exit. Its state is persisted only while the
    /// lease is certainly valid; otherwise the role is dropped.
    async fn stop_current_within_lease(&mut self, lease: &mut LeaseMonitor) {
        if self.active_runner.is_some() && lease.role_may_run() {
            tokio::select! {
                biased;
                () = lease.role_deadline_passed() => {
                    warn!("node lease deadline passed while stopping the active role; abandoned it");
                }
                () = self.stop_current() => {}
            }
        }
        if let Some(active) = self.active_runner.take() {
            error!(
                run_id = active.target.run_id,
                role = %active.target.role,
                "node lease is not renewed; dropped the active role without persisting it"
            );
        }
    }

    async fn sleep_after_database_error(
        &mut self,
        err: &StoreError,
        signals: &mut StopSignals,
    ) -> StepOutcome {
        warn!(
            node_name = %self.node_name,
            node_uuid = %self.node_uuid,
            run_id = self.current_target().map(|target| target.run_id),
            error = %err,
            "node database operation failed; retrying"
        );
        tokio::select! {
            () = signals.recv() => StepOutcome::Stop,
            () = time::sleep(self.next_reconcile_sleep()) => StepOutcome::Continue,
        }
    }

    pub async fn run(mut self) -> Result<NodeExit, StoreError> {
        self.config.validate_lease_timing()?;
        let span = span!(
            Level::TRACE,
            "node_runner_context",
            source = "worker",
            node_name = %self.node_name,
            node_uuid = %self.node_uuid
        );
        let node_activity = activity::new(self.node_name.clone());
        CURRENT
            .scope(
                node_activity,
                async move {
                    let mut signals = StopSignals::os()?;
                    let lease_renewal = self.spawn_lease_renewal_task();
                    let mut lease =
                        LeaseMonitor::new(lease_renewal.status.clone(), self.config.role_window());

                    let startup_deadline = Instant::now() + self.config.announce_failure_timeout;
                    let startup = lease.wait_for_renewal(&mut signals, startup_deadline).await;
                    let (task_control_shutdown, task_control) = match &startup {
                        Ok(LeaseWait::Renewed) => {
                            // Only a registered node can lead. Started earlier, the first
                            // check would miss the registration and wait a follower interval.
                            let (tx, rx) = watch::channel(false);
                            let handle = tokio::spawn(
                                TaskControlLoop::new(
                                    self.store.clone(),
                                    TaskControlLoopConfig::default(),
                                    self.node_name.clone(),
                                    self.node_uuid.clone(),
                                )
                                .run(rx),
                            );
                            (Some(tx), Some(handle))
                        }
                        _ => (None, None),
                    };

                    let result = match startup {
                        Ok(LeaseWait::Renewed) => self.supervise(&mut lease, &mut signals).await,
                        Ok(LeaseWait::Stopped) => Ok(NodeExit::Stopped),
                        Ok(LeaseWait::TimedOut) => {
                            let status = lease.status();
                            warn!(
                                startup = true,
                                retries = status.failures,
                                last_error = status.last_error.as_deref().unwrap_or(""),
                                "node announce failed for too long; shutting down node-runner"
                            );
                            Ok(NodeExit::Stopped)
                        }
                        Err(err) => Err(err),
                    };

                    activity::set("shutdown");
                    self.stop_current_within_lease(&mut lease).await;
                    lease_renewal.stop().await;
                    if let Some(tx) = task_control_shutdown {
                        let _ = tx.send(true);
                    }
                    if let Some(handle) = task_control {
                        let _ = handle.await;
                    }
                    if matches!(result, Ok(NodeExit::Restart { .. })) {
                        // The new process announces under this UUID, which keeps the
                        // assignment. Renew the lease so it has the full term to do so.
                        match time::timeout(
                            self.config.announce_timeout,
                            self.store.announce_node(
                                &self.node_name,
                                &self.node_uuid,
                                &self.config.capabilities,
                            ),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                warn!("failed to renew node lease before restart: {err}")
                            }
                            Err(_) => warn!("renewing the node lease before restart timed out"),
                        }
                        return result;
                    }
                    match time::timeout(
                        self.config.announce_timeout,
                        self.store.expire_node_lease(&self.node_uuid),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => warn!("failed to expire node lease on shutdown: {err}"),
                        Err(_) => warn!("expiring the node lease on shutdown timed out"),
                    }
                    result
                }
                .instrument(span),
            )
            .await
    }

    async fn supervise(
        &mut self,
        lease: &mut LeaseMonitor,
        signals: &mut StopSignals,
    ) -> Result<NodeExit, StoreError> {
        let mut next_control_poll = Instant::now();
        // A tick can do synchronous work between awaits. Check its result
        // against the same generation as the deadline future, before allowing
        // that result to complete or fail an assignment.
        let status = lease.status.clone();
        let window = lease.role_window;
        loop {
            // Check signals even when every tick exceeds min_tick_time
            // and the waiting branches of a step are never reached.
            if signals.fired_now().await {
                return Ok(NodeExit::Stopped);
            }
            if !lease.role_may_run() {
                self.suspend_for_lease(lease);
                let suspended_at = Instant::now();
                let give_up_at = lease.status().renewed_at.unwrap_or(suspended_at)
                    + self.config.lease_recovery_timeout;
                match lease.wait_for_renewal(signals, give_up_at).await? {
                    LeaseWait::Renewed => {
                        info!(
                            node_name = %self.node_name,
                            node_uuid = %self.node_uuid,
                            downtime_ms = suspended_at.elapsed().as_millis() as u64,
                            "node lease renewed again; resuming assignment control"
                        );
                        self.reset_reconcile_backoff();
                        next_control_poll = Instant::now();
                        continue;
                    }
                    LeaseWait::Stopped => return Ok(NodeExit::Stopped),
                    LeaseWait::TimedOut => {
                        let status = lease.status();
                        return Err(StoreError::Database(format!(
                            "node lease could not be renewed for {}s (last error: {}); giving up",
                            self.config.lease_recovery_timeout.as_secs(),
                            status.last_error.as_deref().unwrap_or("none")
                        )));
                    }
                }
            }
            // Drop an unfinished step when the lease lapses. A synchronous
            // section can run across the deadline and recovery. Recheck the
            // generation before acting on its outcome, including errors.
            let generation = lease.generation;
            let still_current = || {
                LeaseMonitor::deadline_for(&status, generation, window)
                    .is_some_and(|deadline| Instant::now() < deadline)
            };
            let outcome = tokio::select! {
                biased;
                () = lease.role_deadline_passed() => continue,
                outcome = self.supervise_step(&mut next_control_poll, signals, still_current) => outcome,
            };
            if !lease.role_may_run() {
                continue;
            }
            match outcome? {
                StepOutcome::Continue => {}
                StepOutcome::Stop => return Ok(NodeExit::Stopped),
                StepOutcome::Restart(reason) => {
                    info!(%reason, "restarting node process");
                    return Ok(NodeExit::Restart {
                        node_uuid: self.node_uuid.clone(),
                    });
                }
            }
        }
    }

    /// Poll the control plane when due, then tick the active role or wait.
    /// Stop requests are taken only between role ticks.
    async fn supervise_step(
        &mut self,
        next_control_poll: &mut Instant,
        signals: &mut StopSignals,
        still_current: impl Fn() -> bool,
    ) -> Result<StepOutcome, StoreError> {
        let tick_started = Instant::now();

        // Assignment changes and shutdown requests need a bounded
        // response time, not a database round trip per batch tick.
        if tick_started >= *next_control_poll {
            let (shutdown_requested, desired_target) = match self
                .store
                .node_control_state(&self.node_name, &self.node_uuid)
                .await
            {
                Ok(value) => value,
                Err(err) if err.is_database_error() => {
                    return Ok(self.sleep_after_database_error(&err, signals).await);
                }
                Err(err) => return Err(err),
            };
            if shutdown_requested {
                info!("node shutdown requested by control-plane");
                return Ok(StepOutcome::Stop);
            }
            if self.stale_current_record {
                match self.store.clear_current_assignment(&self.node_uuid).await {
                    Ok(()) => self.stale_current_record = false,
                    Err(err) if err.is_database_error() => {
                        return Ok(self.sleep_after_database_error(&err, signals).await);
                    }
                    Err(err) => return Err(err),
                }
            }

            if let Err(err) = self.reconcile(desired_target).await {
                if let StoreError::RestartProcess(reason) = err {
                    return Ok(StepOutcome::Restart(reason));
                }
                if err.is_retry_activation() {
                    debug!(%err, "activation conflict, re-reading desired assignment");
                    return Ok(tokio::select! {
                        () = signals.recv() => StepOutcome::Stop,
                        () = time::sleep(self.next_reconcile_sleep()) => StepOutcome::Continue,
                    });
                }
                if err.is_database_error() {
                    return Ok(self.sleep_after_database_error(&err, signals).await);
                }
                return Err(err);
            }
            if !still_current() {
                return Ok(StepOutcome::Continue);
            }
            *next_control_poll = Instant::now() + Duration::from_millis(250);
        }

        if self.active_runner.is_none() {
            return Ok(tokio::select! {
                () = signals.recv() => StepOutcome::Stop,
                () = time::sleep(self.next_reconcile_sleep()) => StepOutcome::Continue,
            });
        }

        let tick_outcome = {
            let active_runner = self.active_runner.as_mut().expect("checked above");
            let target = active_runner.target;
            let result = active_runner
                .runner
                .tick()
                .instrument(active_runner.context_span.clone())
                .await;
            (target, result)
        };
        let (target, result) = tick_outcome;
        if !matches!(result, Ok(false)) && !still_current() {
            return Ok(StepOutcome::Continue);
        }
        let done = match result {
            Ok(done) => done,
            Err(err) if err.is_database_error() => {
                if self.sleep_after_database_error(&err, signals).await == StepOutcome::Stop {
                    return Ok(StepOutcome::Stop);
                }
                false
            }
            Err(err) if err.is_retry_activation() => {
                warn!("restoring role from its durable checkpoint: {err}");
                self.finish_current_assignment().await?;
                false
            }
            Err(StoreError::RestartProcess(reason)) => {
                return Ok(StepOutcome::Restart(reason));
            }
            Err(err) => {
                warn!("role runner tick failed: {err}");
                self.fail_current_assignment(target, &err).await?;
                self.reset_reconcile_backoff();
                false
            }
        };
        if done {
            self.finish_current_assignment().await?;
            self.reset_reconcile_backoff();
            *next_control_poll = Instant::now();
            return Ok(StepOutcome::Continue);
        }
        if self.active_runner.is_none() {
            self.reset_reconcile_backoff();
            *next_control_poll = Instant::now();
            return Ok(StepOutcome::Continue);
        }
        let elapsed = tick_started.elapsed();
        let min_tick_time = self
            .active_runner
            .as_ref()
            .map(|runner| runner.runner.min_tick_time())
            .unwrap_or_default();
        if elapsed >= min_tick_time {
            return Ok(StepOutcome::Continue);
        }
        let wake = self
            .active_runner
            .as_ref()
            .and_then(|runner| runner.runner.wake_notification());
        let completion = async {
            if let Some(wake) = wake {
                wake.notified().await;
            } else {
                future::pending::<()>().await;
            }
        };
        Ok(tokio::select! {
            () = signals.recv() => StepOutcome::Stop,
            () = time::sleep(min_tick_time - elapsed) => StepOutcome::Continue,
            () = completion => StepOutcome::Continue,
        })
    }
}
