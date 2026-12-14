//! Node-local worker orchestration and role reconciliation.
//!
//! A `node run` process is role-agnostic. Desired role/run comes from DB.
//! The supervisor loop polls desired assignment, reconciles one in-process role runner,
//! and ticks it until desired assignment changes or the role finishes.

mod active_worker;
mod reconcile;
mod role_runner;

use crate::core::{
    AggregationStore, AssignmentTarget, ControlPlaneStore, NodeCapabilities, RunReadStore,
    RunSpecStore, RunTaskStore, StoreError, WorkQueueStore, WorkerRole,
};
use crate::runners::{TaskControlLoop, TaskControlLoopConfig, role_db_pool_size};
use crate::stores::init_pg_store;
use rand::Rng;
use std::time::{Duration, Instant};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::sleep,
};
use tracing::{Instrument, info, warn};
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
    pub announce_interval: Duration,
    pub announce_retry_interval: Duration,
    pub announce_failure_timeout: Duration,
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
            announce_failure_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug)]
enum LeaseEvent {
    Ready,
    Fatal {
        startup: bool,
        retries: u32,
        last_error: String,
    },
}

struct LeaseRenewalHandle {
    shutdown: watch::Sender<bool>,
    events: mpsc::UnboundedReceiver<LeaseEvent>,
    join_handle: JoinHandle<()>,
}

pub(super) struct ActiveRoleRunner<S: NodeRunnerStore> {
    target: AssignmentTarget,
    worker: ActiveWorker<S>,
    context_span: tracing::Span,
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

    fn spawn_lease_renewal_task(&self) -> LeaseRenewalHandle {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let store = self.store.clone();
        let node_name = self.node_name.clone();
        let node_uuid = self.node_uuid.clone();
        let capabilities = self.config.capabilities.clone();
        let announce_interval = self.config.announce_interval;
        let announce_retry_interval = self.config.announce_retry_interval;
        let announce_failure_timeout = self.config.announce_failure_timeout;
        let activity = crate::runners::activity::current();
        let join_handle = tokio::spawn(async move {
            let mut startup = true;
            let mut announce_failures = 0u32;
            let mut announce_failed_at: Option<Instant> = None;
            let mut last_cpu_accounting = Instant::now();
            loop {
                let announced = tokio::time::timeout(
                    Duration::from_secs(5),
                    store.announce_node(&node_name, &node_uuid, &capabilities),
                )
                .await
                .unwrap_or_else(|_| Err(StoreError::Database("heartbeat exceeded 5s".into())));
                match announced {
                    Ok(()) => {
                        // Neither write may hold up the next renewal.
                        if let Some(handle) = &activity {
                            let snapshot = crate::runners::activity::snapshot(handle);
                            match tokio::time::timeout(
                                Duration::from_secs(2),
                                store.record_worker_activity(&node_uuid, &snapshot),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    warn!(%error, "failed to persist worker activity")
                                }
                                Err(_) => warn!("persisting worker activity exceeded 2s"),
                            }
                        }
                        if last_cpu_accounting.elapsed() >= CPU_ACCOUNTING_INTERVAL {
                            match tokio::time::timeout(
                                Duration::from_secs(2),
                                store.account_node_cpu_time(&node_name, &node_uuid),
                            )
                            .await
                            {
                                Ok(Ok(())) => last_cpu_accounting = Instant::now(),
                                Ok(Err(error)) => {
                                    warn!(%error, "failed to account worker CPU time")
                                }
                                Err(_) => warn!("accounting worker CPU time exceeded 2s"),
                            }
                        }
                        if announce_failures > 0 {
                            info!(
                                startup,
                                retries = announce_failures,
                                downtime_ms = announce_failed_at
                                    .map(|failed_at| failed_at.elapsed().as_millis() as u64)
                                    .unwrap_or(0),
                                "node announce recovered after retries"
                            );
                        }
                        if startup {
                            let _ = event_tx.send(LeaseEvent::Ready);
                            info!("node startup announce succeeded");
                            startup = false;
                        }
                        announce_failures = 0;
                        announce_failed_at = None;
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = sleep(announce_interval) => {}
                        }
                    }
                    Err(err) => {
                        announce_failures = announce_failures.saturating_add(1);
                        let failed_at = *announce_failed_at.get_or_insert_with(Instant::now);
                        let elapsed = failed_at.elapsed();
                        let should_log =
                            announce_failures == 1 || announce_failures.is_multiple_of(10);
                        if should_log {
                            warn!(
                                startup,
                                retries = announce_failures,
                                elapsed_ms = elapsed.as_millis() as u64,
                                last_error = %err,
                                "node announce failed; retrying"
                            );
                        }
                        if elapsed >= announce_failure_timeout {
                            let _ = event_tx.send(LeaseEvent::Fatal {
                                startup,
                                retries: announce_failures,
                                last_error: err.to_string(),
                            });
                            return;
                        }
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = sleep(announce_retry_interval) => {}
                        }
                    }
                }
            }
        });

        LeaseRenewalHandle {
            shutdown: shutdown_tx,
            events: event_rx,
            join_handle,
        }
    }

    async fn stop_lease_renewal_task(handle: LeaseRenewalHandle) {
        let LeaseRenewalHandle {
            shutdown,
            join_handle,
            ..
        } = handle;
        let _ = shutdown.send(true);
        if let Err(err) = join_handle.await {
            warn!("lease renewal task failed to join cleanly: {err}");
        }
    }

    async fn wait_for_initial_lease(
        lease_events: &mut mpsc::UnboundedReceiver<LeaseEvent>,
        shutdown: &mut std::pin::Pin<
            &mut impl std::future::Future<Output = Result<(), std::io::Error>>,
        >,
        #[cfg(unix)] sigterm: &mut tokio::signal::unix::Signal,
    ) -> Result<bool, StoreError> {
        #[cfg(unix)]
        tokio::select! {
            _ = shutdown.as_mut() => {
                info!("stopping node-runner");
                Ok(false)
            }
            _ = sigterm.recv() => {
                info!("stopping node-runner (SIGTERM)");
                Ok(false)
            }
            event = lease_events.recv() => match event {
                Some(LeaseEvent::Ready) => Ok(true),
                Some(LeaseEvent::Fatal { startup, retries, last_error }) => {
                    warn!(
                        startup,
                        retries,
                        last_error = %last_error,
                        "node announce failed for too long; shutting down node-runner"
                    );
                    Ok(false)
                }
                None => Err(StoreError::store("lease renewal task exited before startup completed")),
            }
        }
        #[cfg(not(unix))]
        tokio::select! {
            _ = shutdown.as_mut() => {
                info!("stopping node-runner");
                Ok(false)
            }
            event = lease_events.recv() => match event {
                Some(LeaseEvent::Ready) => Ok(true),
                Some(LeaseEvent::Fatal { startup, retries, last_error }) => {
                    warn!(
                        startup,
                        retries,
                        last_error = %last_error,
                        "node announce failed for too long; shutting down node-runner"
                    );
                    Ok(false)
                }
                None => Err(StoreError::store("lease renewal task exited before startup completed")),
            }
        }
    }

    async fn poll_lease_failure(
        lease_events: &mut mpsc::UnboundedReceiver<LeaseEvent>,
    ) -> Result<bool, StoreError> {
        match lease_events.try_recv() {
            Ok(LeaseEvent::Ready) => Ok(false),
            Ok(LeaseEvent::Fatal {
                startup,
                retries,
                last_error,
            }) => {
                warn!(
                    startup,
                    retries,
                    last_error = %last_error,
                    "node announce failed for too long; shutting down node-runner"
                );
                Ok(true)
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(false),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                Err(StoreError::store("lease renewal task exited unexpectedly"))
            }
        }
    }

    async fn sleep_after_database_error(&mut self, err: &StoreError) {
        warn!(
            node_name = %self.node_name,
            node_uuid = %self.node_uuid,
            run_id = self.current_target().map(|target| target.run_id),
            error = %err,
            "node database operation failed; retrying while lease renewal remains within failure timeout"
        );
        sleep(self.next_reconcile_sleep()).await;
    }

    pub async fn run(mut self) -> Result<NodeExit, StoreError> {
        let span = tracing::span!(
            tracing::Level::TRACE,
            "node_runner_context",
            source = "worker",
            node_name = %self.node_name,
            node_uuid = %self.node_uuid
        );
        let activity = crate::runners::activity::new(self.node_name.clone());
        crate::runners::activity::CURRENT
            .scope(
                activity,
                async move {
                    let mut shutdown = std::pin::pin!(tokio::signal::ctrl_c());
                    #[cfg(unix)]
                    let mut sigterm =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .map_err(|err| {
                            StoreError::store(format!("failed to install SIGTERM handler: {err}"))
                        })?;
                    let mut lease_renewal = self.spawn_lease_renewal_task();

                    #[cfg(unix)]
                    let startup_announced = Self::wait_for_initial_lease(
                        &mut lease_renewal.events,
                        &mut shutdown,
                        &mut sigterm,
                    )
                    .await?;
                    #[cfg(not(unix))]
                    let startup_announced =
                        Self::wait_for_initial_lease(&mut lease_renewal.events, &mut shutdown)
                            .await?;

                    if !startup_announced {
                        Self::stop_lease_renewal_task(lease_renewal).await;
                        if let Err(err) = self.store.expire_node_lease(&self.node_uuid).await {
                            warn!("failed to expire node lease on shutdown: {err}");
                        }
                        return Ok(NodeExit::Stopped);
                    }

                    // Only a registered node can lead. Started earlier, the first
                    // check would miss the registration and wait a follower interval.
                    let (task_control_shutdown, task_control_rx) = watch::channel(false);
                    let task_control = tokio::spawn(
                        TaskControlLoop::new(
                            self.store.clone(),
                            TaskControlLoopConfig::default(),
                            self.node_name.clone(),
                            self.node_uuid.clone(),
                        )
                        .run(task_control_rx),
                    );

                    let mut next_control_poll = Instant::now();
                    let mut restart = None;
                    loop {
                        // Check signals even when every tick exceeds min_tick_time
                        // and the usual sleep/select branch is never reached.
                        #[cfg(unix)]
                        tokio::select! {
                            biased;
                            _ = &mut shutdown => break,
                            _ = sigterm.recv() => break,
                            _ = std::future::ready(()) => {}
                        }
                        #[cfg(not(unix))]
                        tokio::select! {
                            biased;
                            _ = &mut shutdown => break,
                            _ = std::future::ready(()) => {}
                        }
                        let tick_started = Instant::now();
                        if Self::poll_lease_failure(&mut lease_renewal.events).await? {
                            break;
                        }

                        // Assignment changes and shutdown requests need a bounded
                        // response time, not a database round trip per batch tick.
                        if Instant::now() >= next_control_poll {
                            let (shutdown_requested, desired_target) = match self
                                .store
                                .node_control_state(&self.node_name, &self.node_uuid)
                                .await
                            {
                                Ok(value) => value,
                                Err(err) if err.is_database_error() => {
                                    self.sleep_after_database_error(&err).await;
                                    continue;
                                }
                                Err(err) => return Err(err),
                            };
                            if shutdown_requested {
                                info!("node shutdown requested by control-plane");
                                break;
                            }

                            match self.reconcile(desired_target).await {
                                Ok(()) => {}
                                Err(StoreError::RestartProcess(reason)) => {
                                    restart = Some(reason);
                                    break;
                                }
                                Err(err) if err.is_database_error() => {
                                    self.sleep_after_database_error(&err).await;
                                    continue;
                                }
                                Err(err) => return Err(err),
                            }
                            next_control_poll = Instant::now() + Duration::from_millis(250);
                        }

                        if self.active_runner.is_some() {
                            let tick_outcome = {
                                let active_runner =
                                    self.active_runner.as_mut().expect("checked above");
                                let target = active_runner.target;
                                let result = active_runner
                                    .runner
                                    .tick()
                                    .instrument(active_runner.context_span.clone())
                                    .await;
                                (target, result)
                            };
                            let (target, result) = tick_outcome;
                            let done = match result {
                                Ok(done) => done,
                                Err(err) if err.is_database_error() => {
                                    self.sleep_after_database_error(&err).await;
                                    false
                                }
                                Err(err) if err.is_retry_activation() => {
                                    warn!("restoring role from its durable checkpoint: {err}");
                                    self.finish_current_assignment().await?;
                                    false
                                }
                                Err(StoreError::RestartProcess(reason)) => {
                                    restart = Some(reason);
                                    break;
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
                                next_control_poll = Instant::now();
                                continue;
                            }
                            if self.active_runner.is_none() {
                                self.reset_reconcile_backoff();
                                next_control_poll = Instant::now();
                                continue;
                            }
                            let elapsed = tick_started.elapsed();
                            let min_tick_time = self
                                .active_runner
                                .as_ref()
                                .map(|runner| runner.runner.min_tick_time())
                                .unwrap_or_default();
                            if elapsed < min_tick_time {
                                let wake = self
                                    .active_runner
                                    .as_ref()
                                    .and_then(|runner| runner.runner.wake_notification());
                                let completion = async {
                                    if let Some(wake) = wake {
                                        wake.notified().await;
                                    } else {
                                        std::future::pending::<()>().await;
                                    }
                                };
                                tokio::pin!(completion);
                                #[cfg(unix)]
                                tokio::select! {
                                    _ = &mut shutdown => {
                                        info!("stopping node-runner");
                                        break;
                                    }
                                    _ = sigterm.recv() => {
                                        info!("stopping node-runner (SIGTERM)");
                                        break;
                                    }
                                    _ = sleep(min_tick_time - elapsed) => {}
                                    _ = &mut completion => {}
                                }
                                #[cfg(not(unix))]
                                tokio::select! {
                                    _ = &mut shutdown => {
                                        info!("stopping node-runner");
                                        break;
                                    }
                                    _ = sleep(min_tick_time - elapsed) => {}
                                    _ = &mut completion => {}
                                }
                                continue;
                            }
                            continue;
                        }

                        #[cfg(unix)]
                        tokio::select! {
                            _ = &mut shutdown => {
                                info!("stopping node-runner");
                                break;
                            }
                            _ = sigterm.recv() => {
                                info!("stopping node-runner (SIGTERM)");
                                break;
                            }
                            _ = sleep(self.next_reconcile_sleep()) => {}
                        }
                        #[cfg(not(unix))]
                        tokio::select! {
                            _ = &mut shutdown => {
                                info!("stopping node-runner");
                                break;
                            }
                            _ = sleep(self.next_reconcile_sleep()) => {}
                        }
                    }

                    crate::runners::activity::set("shutdown");
                    self.stop_current().await;
                    Self::stop_lease_renewal_task(lease_renewal).await;
                    let _ = task_control_shutdown.send(true);
                    let _ = task_control.await;
                    if let Some(reason) = restart {
                        // The new process announces under this UUID, which keeps the
                        // assignment. Renew the lease so it has the full term to do so.
                        if let Err(err) = self
                            .store
                            .announce_node(
                                &self.node_name,
                                &self.node_uuid,
                                &self.config.capabilities,
                            )
                            .await
                        {
                            warn!("failed to renew node lease before restart: {err}");
                        }
                        info!(%reason, "restarting node process");
                        return Ok(NodeExit::Restart {
                            node_uuid: self.node_uuid.clone(),
                        });
                    }
                    if let Err(err) = self.store.expire_node_lease(&self.node_uuid).await {
                        warn!("failed to expire node lease on shutdown: {err}");
                    }
                    Ok(NodeExit::Stopped)
                }
                .instrument(span),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_activation_and_restart_errors_do_not_consume_start_failure_budget() {
        let target = AssignmentTarget {
            role: WorkerRole::SamplerAggregator,
            run_id: 7,
        };
        let mut state = RetryState::default();
        let retry = StoreError::retry_activation("checkpoint changed");

        for _ in 0..10 {
            assert_eq!(
                state.note_start_error(target, &retry, 3),
                StartErrorDisposition::Retry
            );
        }
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.failure_target, None);
        assert_eq!(state.blocked_target, None);

        let restart = StoreError::restart_process("another GammaLoop state is loaded");
        for _ in 0..10 {
            assert_eq!(
                state.note_start_error(target, &restart, 3),
                StartErrorDisposition::Propagate
            );
        }
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.blocked_target, None);

        let permanent = StoreError::store("invalid sampler configuration");
        assert_eq!(
            state.note_start_error(target, &permanent, 2),
            StartErrorDisposition::Counted { blocked: false }
        );
        assert_eq!(
            state.note_start_error(target, &permanent, 2),
            StartErrorDisposition::Counted { blocked: true }
        );
    }
}
