//! Supervisor tests in paused time. A scripted control plane plays outages,
//! stalls, slow renewals and takeovers against the real lease renewal task and
//! supervisor loop, while a fake role records how it was ticked, stopped and
//! dropped. With the default timing and renewals every 2 s, the renewal sent at
//! 10 s is the last one before the database changes at 11 s: the role may run
//! until 16 s, and the lease lasts until at least 20 s.

mod store;

use super::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

use self::store::{Call, Database, NodeScript, ScriptedStore};

const NODE: &str = "node-a";
const TARGET: AssignmentTarget = AssignmentTarget {
    role: WorkerRole::Evaluator,
    run_id: 7,
};

/// What the supervisor did with the fake role.
#[derive(Default)]
struct RoleLog {
    ticks: Mutex<Vec<Instant>>,
    stops: AtomicU32,
    drops: AtomicU32,
}

impl RoleLog {
    fn last_tick(&self) -> Option<Instant> {
        self.ticks.lock().unwrap().last().copied()
    }

    fn tick_count(&self) -> usize {
        self.ticks.lock().unwrap().len()
    }

    /// Stops begun, and runners dropped with or without a stop.
    fn stops_and_drops(&self) -> (u32, u32) {
        (
            self.stops.load(Ordering::SeqCst),
            self.drops.load(Ordering::SeqCst),
        )
    }
}

/// A role whose ticks and stop write through the scripted database.
struct FakeRole {
    script: Arc<NodeScript>,
    log: Arc<RoleLog>,
}

#[async_trait(?Send)]
impl RoleRunner for FakeRole {
    async fn tick(&mut self) -> Result<bool, StoreError> {
        self.log.ticks.lock().unwrap().push(Instant::now());
        self.script.role_write().await.map(|()| false)
    }

    async fn stop(&mut self) -> Result<(), StoreError> {
        self.log.stops.fetch_add(1, Ordering::SeqCst);
        self.script.role_write().await
    }

    fn min_tick_time(&self) -> Duration {
        Duration::from_millis(100)
    }
}

impl Drop for FakeRole {
    fn drop(&mut self) {
        self.log.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn scripted_node(
    desired: Option<AssignmentTarget>,
    config: NodeRunnerConfig,
) -> (NodeRunner<ScriptedStore>, Arc<NodeScript>) {
    let script = NodeScript::new(desired);
    let store = ScriptedStore {
        script: Arc::clone(&script),
    };
    (
        NodeRunner::new(store, "postgres://unused", NODE, config),
        script,
    )
}

/// A node running its desired role, as after a normal start.
fn node_running_its_role(
    config: NodeRunnerConfig,
) -> (NodeRunner<ScriptedStore>, Arc<NodeScript>, Arc<RoleLog>) {
    let (mut node, script) = scripted_node(Some(TARGET), config);
    let log = Arc::new(RoleLog::default());
    node.active_runner = Some(ActiveRoleRunner {
        target: TARGET,
        worker: ActiveWorker::new(
            node.store.clone(),
            NODE,
            node.node_uuid.clone(),
            TARGET.role,
            TARGET.run_id,
        ),
        context_span: Span::none(),
        runner: Box::new(FakeRole {
            script: Arc::clone(&script),
            log: Arc::clone(&log),
        }),
    });
    (node, script, log)
}

/// Stop signals fired through the returned sender, as by SIGTERM.
fn stop_signals() -> (oneshot::Sender<()>, StopSignals) {
    let (stop, stopped) = oneshot::channel();
    let signals = StopSignals::new(async move {
        if stopped.await.is_err() {
            // Dropping the sender does not stop the node.
            future::pending::<()>().await;
        }
    });
    (stop, signals)
}

/// Start lease renewal and wait for the first renewal, as `run` does.
async fn renew_lease(
    node: &NodeRunner<ScriptedStore>,
    signals: &mut StopSignals,
) -> (LeaseRenewal, LeaseMonitor) {
    let renewal = node.spawn_lease_renewal_task();
    let mut lease = LeaseMonitor::new(renewal.status.clone(), node.config.role_window());
    let startup_deadline = Instant::now() + node.config.announce_failure_timeout;
    let started = lease.wait_for_renewal(signals, startup_deadline).await;
    assert_eq!(started.unwrap(), LeaseWait::Renewed);
    (renewal, lease)
}

/// Let the supervisor run until `until`; it must not return before.
async fn run_until<F>(supervisor: Pin<&mut F>, until: Instant)
where
    F: Future<Output = Result<NodeExit, StoreError>>,
{
    tokio::select! {
        biased;
        result = supervisor => panic!("supervisor returned {result:?} before {until:?}"),
        () = time::sleep_until(until) => {}
    }
}

/// Store calls in `[from, to)` other than lease renewals and telemetry.
fn control_calls(script: &NodeScript, from: Instant, to: Instant) -> Vec<(Instant, Call)> {
    script
        .calls()
        .into_iter()
        .filter(|&(when, call)| {
            (from..to).contains(&when) && !matches!(call, Call::Announce | Call::RecordActivity)
        })
        .collect()
}

fn kinds(calls: &[(Instant, Call)]) -> Vec<Call> {
    calls.iter().map(|&(_, call)| call).collect()
}

fn first_kinds(calls: &[(Instant, Call)], count: usize) -> Vec<Call> {
    kinds(&calls[..count.min(calls.len())])
}

fn announce_times(script: &NodeScript) -> Vec<Instant> {
    script
        .calls()
        .into_iter()
        .filter_map(|(when, call)| (call == Call::Announce).then_some(when))
        .collect()
}

/// Whether the node never tried to start a role.
fn never_restarted(script: &NodeScript) -> bool {
    !script
        .calls()
        .iter()
        .any(|&(_, call)| matches!(call, Call::LoadRunSpec(_)))
}

#[test]
fn retryable_activation_errors_do_not_consume_start_failure_budget() {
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

#[test]
fn default_lease_timing_lets_successful_renewals_keep_the_role() {
    let config = NodeRunnerConfig::default();
    config.validate_lease_timing().unwrap();
    // `announce_node` grants 10 s. The role stops 6 s after a successful
    // renewal was sent; the next renewal is sent within 3 s and succeeds
    // within 3 s more, or the role stops 4 s before the lease can expire.
    assert_eq!(config.lease_duration, Duration::from_secs(10));
    assert_eq!(config.role_window(), Duration::from_secs(6));
    assert_eq!(config.announce_timeout, Duration::from_secs(3));

    for invalid in [
        NodeRunnerConfig {
            lease_duration: NODE_LEASE + Duration::from_secs(1),
            ..NodeRunnerConfig::default()
        },
        NodeRunnerConfig {
            lease_recovery_timeout: NODE_INTENT_RETENTION + Duration::from_secs(1),
            ..NodeRunnerConfig::default()
        },
        NodeRunnerConfig {
            announce_timeout: Duration::from_millis(3_001),
            ..NodeRunnerConfig::default()
        },
        NodeRunnerConfig {
            announce_interval: Duration::from_secs(4),
            announce_timeout: Duration::from_millis(2_500),
            ..NodeRunnerConfig::default()
        },
        NodeRunnerConfig {
            lease_stop_margin: Duration::ZERO,
            ..NodeRunnerConfig::default()
        },
    ] {
        assert!(invalid.validate_lease_timing().is_err(), "{invalid:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn healthy_lease_keeps_the_role_running() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), t0 + Duration::from_secs(61)).await;
    }
    assert_eq!(role.stops_and_drops(), (0, 0));
    assert!(role.tick_count() >= 600, "ticks: {}", role.tick_count());
    let every_two_seconds: Vec<Instant> =
        (0..=30).map(|k| t0 + Duration::from_secs(2 * k)).collect();
    assert_eq!(announce_times(&script), every_two_seconds);
    let calls = control_calls(&script, t0, Instant::now());
    assert!(
        calls.iter().all(|&(_, call)| call == Call::ControlState),
        "only the periodic control poll: {calls:?}"
    );
    assert!(lease.role_may_run());
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_release_is_retried_even_without_a_new_assignment() {
    let (mut node, script, _) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    script.set_database(Database::Down);
    node.stop_current().await;
    assert!(node.stale_current_record);
    assert!(node.active_runner.is_none());
    script.set_desired(None);
    script.set_database(Database::Up);
    let t0 = Instant::now();
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), t0 + Duration::from_secs(1)).await;
    }
    assert!(!node.stale_current_record);
    assert_eq!(
        control_calls(&script, t0, Instant::now())
            .iter()
            .filter(|(_, call)| *call == Call::ClearCurrent)
            .count(),
        2,
        "the failed release and its successful retry"
    );
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_tick_finishing_after_recovery_cannot_finish_the_old_assignment() {
    struct CompletedAcrossLapse(watch::Sender<LeaseStatus>);

    #[async_trait(?Send)]
    impl RoleRunner for CompletedAcrossLapse {
        async fn tick(&mut self) -> Result<bool, StoreError> {
            // Simulate a heartbeat task recovering on another thread during
            // non-yielding work, before the deadline future can run again.
            self.0.send_modify(|status| {
                status.generation += 1;
                status.renewed_at = Some(Instant::now());
            });
            Ok(true)
        }
        async fn stop(&mut self) -> Result<(), StoreError> {
            panic!("stale completion must not stop and persist the old role")
        }
        fn min_tick_time(&self) -> Duration {
            Duration::ZERO
        }
    }

    let (mut node, script, _) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let (sender, receiver) = watch::channel(LeaseStatus {
        renewed_at: Some(t0),
        ..LeaseStatus::default()
    });
    let mut lease = LeaseMonitor::new(receiver, node.config.role_window());
    node.active_runner.as_mut().unwrap().runner = Box::new(CompletedAcrossLapse(sender.clone()));
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), t0 + Duration::from_millis(1)).await;
    }
    assert_eq!(lease.generation, 1);
    assert!(node.active_runner.is_none());
    assert_eq!(
        control_calls(&script, t0, Instant::now())
            .iter()
            .filter(|(_, call)| *call == Call::ClearCurrent)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn a_lease_gap_during_a_synchronous_tick_survives_subsequent_renewals() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;

    // An evaluator executes a synchronous batch on the supervisor's thread.
    // Don't poll the supervisor while the renewal task stalls, recovers and
    // publishes several newer successes. The old role is still in memory.
    script.set_database(Database::Down);
    time::sleep_until(t0 + Duration::from_secs(13)).await;
    script.set_database(Database::Up);
    time::sleep_until(t0 + Duration::from_secs(20)).await;
    assert!(lease.status().renewed_at.unwrap() >= t0 + Duration::from_secs(17));
    assert_eq!(lease.status().failures, 0);
    assert!(
        !lease.role_may_run(),
        "a fresh timestamp must not hide the lapse"
    );
    let resumed = Instant::now();
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), resumed + Duration::from_millis(1)).await;
    }
    assert_eq!(role.stops_and_drops(), (0, 1));
    assert_eq!(role.tick_count(), 0);
    assert_eq!(
        first_kinds(&control_calls(&script, resumed, Instant::now()), 3),
        [
            Call::ControlState,
            Call::ClearCurrent,
            Call::LoadRunSpec(TARGET.run_id)
        ]
    );
    assert!(lease.role_may_run());
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn lapsed_lease_drops_the_role_and_renewal_restarts_the_desired_role() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::Down);
        run_until(supervisor.as_mut(), at(15_999)).await;
        assert_eq!(
            role.stops_and_drops(),
            (0, 0),
            "database errors are retried within the lease"
        );
        run_until(supervisor.as_mut(), at(16_001)).await;
        assert_eq!(
            role.stops_and_drops(),
            (0, 1),
            "dropped at 16 s without persisting"
        );
        assert!(role.last_tick().unwrap() < at(16_000));
        run_until(supervisor.as_mut(), at(40_000)).await;
        script.set_database(Database::Up);
        run_until(supervisor.as_mut(), at(45_000)).await;
    }
    let suspended = control_calls(&script, at(16_000), at(40_000));
    assert!(
        suspended.is_empty(),
        "no control traffic while suspended: {suspended:?}"
    );

    let resumed = control_calls(&script, at(40_000), at(45_000));
    assert_eq!(
        first_kinds(&resumed, 3),
        [
            Call::ControlState,
            Call::ClearCurrent,
            Call::LoadRunSpec(TARGET.run_id),
        ],
        "after renewal: control poll, stale record cleared, role restarted"
    );
    let renewed_at = resumed[0].0;
    assert!(resumed[..3].iter().all(|&(when, _)| when == renewed_at));
    let announces = announce_times(&script);
    assert!(
        announces.contains(&renewed_at),
        "resumed on a successful renewal"
    );
    assert!(renewed_at <= at(42_501));

    // Retries every 0.5 s while the lease may be valid, then every 2 s ± 25 %.
    for pair in announces.windows(2) {
        let (sent, next) = (pair[0], pair[1]);
        if sent < at(11_000) || next > renewed_at {
            continue;
        }
        let gap = next - sent;
        if sent < at(20_000) {
            assert_eq!(gap, Duration::from_millis(500), "after {:?}", sent - t0);
        } else {
            let jittered = Duration::from_millis(1_500)..=Duration::from_millis(2_501);
            assert!(jittered.contains(&gap), "after {:?}: {gap:?}", sent - t0);
        }
    }
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn role_unassigned_during_a_lapse_is_not_restarted() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::Down);
        run_until(supervisor.as_mut(), at(20_000)).await;
        script.set_desired(None);
        run_until(supervisor.as_mut(), at(40_000)).await;
        script.set_database(Database::Up);
        run_until(supervisor.as_mut(), at(45_000)).await;
    }
    let resumed = control_calls(&script, at(40_000), at(45_000));
    assert_eq!(
        first_kinds(&resumed, 2),
        [Call::ControlState, Call::ClearCurrent]
    );
    assert!(never_restarted(&script));
    assert_eq!(role.stops_and_drops(), (0, 1));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_requested_during_a_lapse_stops_the_node_once_renewed() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::Down);
        run_until(supervisor.as_mut(), at(20_000)).await;
        script.request_shutdown();
        run_until(supervisor.as_mut(), at(40_000)).await;
        script.set_database(Database::Up);
        let stopped = time::timeout_at(at(45_000), supervisor.as_mut()).await;
        stopped.expect("the node stops once renewed").unwrap();
    }
    let resumed = control_calls(&script, at(40_000), at(45_000));
    assert_eq!(kinds(&resumed), [Call::ControlState]);
    assert_eq!(
        resumed[0].0,
        Instant::now(),
        "stopped on the first control poll"
    );
    assert!(never_restarted(&script));
    assert_eq!(role.stops_and_drops(), (0, 1));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stop_signal_ends_a_lapsed_node_at_once() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::Down);
        run_until(supervisor.as_mut(), at(30_000)).await;
        stop.send(()).unwrap();
        supervisor.await.unwrap();
    }
    assert_eq!(Instant::now(), at(30_000));
    assert_eq!(role.stops_and_drops(), (0, 1));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn slow_renewals_that_succeed_keep_the_role_running() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        // Every call now takes just under the timeout, so each renewal is sent
        // as the previous one returns, 2.999 s after it was sent.
        script.set_database(Database::Slow(Duration::from_millis(2_999)));
        run_until(supervisor.as_mut(), at(71_000)).await;
    }
    assert_eq!(role.stops_and_drops(), (0, 0));
    assert!(
        role.last_tick().unwrap() > at(60_000),
        "the role kept ticking"
    );
    assert!(lease.role_may_run());
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stalled_database_step_is_abandoned_at_the_role_deadline() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::Stalled);
        run_until(supervisor.as_mut(), at(15_999)).await;
        assert_eq!(role.stops_and_drops(), (0, 0));
        let stalled_tick = role.last_tick();
        run_until(supervisor.as_mut(), at(16_001)).await;
        assert_eq!(
            role.stops_and_drops(),
            (0, 1),
            "the stalled step was abandoned with its role"
        );
        run_until(supervisor.as_mut(), at(30_000)).await;
        assert_eq!(role.last_tick(), stalled_tick, "no tick after the stall");
        // Stalled renewals are abandoned after 3 s, so one is sent soon.
        script.set_database(Database::Up);
        run_until(supervisor.as_mut(), at(40_000)).await;
    }
    let resumed = control_calls(&script, at(30_000), at(40_000));
    assert_eq!(
        first_kinds(&resumed, 3),
        [
            Call::ControlState,
            Call::ClearCurrent,
            Call::LoadRunSpec(TARGET.run_id),
        ]
    );
    assert!(resumed[0].0 <= at(35_501));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn node_whose_name_was_taken_over_never_restarts_its_role_and_gives_up() {
    let config = NodeRunnerConfig {
        lease_recovery_timeout: Duration::from_secs(60),
        ..NodeRunnerConfig::default()
    };
    let (mut node, script, role) = node_running_its_role(config);
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    let result = {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        // Another node uuid owns the name: every call succeeds but renewals.
        script.set_database(Database::TakenOver);
        supervisor.await
    };
    let err = result.unwrap_err();
    assert!(err.is_database_error(), "{err}");
    assert_eq!(
        Instant::now(),
        at(70_000),
        "60 s after the last successful renewal was sent"
    );
    assert_eq!(role.stops_and_drops(), (0, 1));
    let suspended = control_calls(&script, at(16_000), at(70_001));
    assert!(suspended.is_empty(), "{suspended:?}");
    assert!(never_restarted(&script));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn rejected_renewal_drops_the_role_and_stops_the_node_with_that_error() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    let result = {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(11_000)).await;
        script.set_database(Database::RejectsRenewal);
        supervisor.await
    };
    let err = result.unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)), "{err}");
    assert!(
        Instant::now() <= at(12_100),
        "taken at the step after the renewal sent at 12 s"
    );
    assert_eq!(role.stops_and_drops(), (0, 1));
    assert!(never_restarted(&script));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stuck_activity_writes_do_not_delay_renewals() {
    let (node, script) = scripted_node(None, NodeRunnerConfig::default());
    script.block_activity_writes();
    let t0 = Instant::now();
    CURRENT
        .scope(activity::new(NODE.to_owned()), async {
            let (_stop, mut signals) = stop_signals();
            let (renewal, lease) = renew_lease(&node, &mut signals).await;
            time::sleep_until(t0 + Duration::from_millis(20_500)).await;
            assert!(lease.role_may_run());
            renewal.stop().await;
        })
        .await;
    let every_two_seconds: Vec<Instant> =
        (0..=10).map(|k| t0 + Duration::from_secs(2 * k)).collect();
    assert_eq!(announce_times(&script), every_two_seconds);
    let activity_writes = script
        .calls()
        .iter()
        .filter(|&&(_, call)| call == Call::RecordActivity)
        .count();
    assert_eq!(
        activity_writes, 11,
        "each renewal is followed by an activity write"
    );
}

#[tokio::test(start_paused = true)]
async fn startup_retries_for_the_announce_failure_timeout_then_gives_up() {
    let (node, script) = scripted_node(None, NodeRunnerConfig::default());
    script.set_database(Database::Down);
    let (stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let renewal = node.spawn_lease_renewal_task();
    let mut lease = LeaseMonitor::new(renewal.status.clone(), node.config.role_window());
    let startup_deadline = t0 + node.config.announce_failure_timeout;
    // `run` then exits without an error, as before.
    let waited = lease.wait_for_renewal(&mut signals, startup_deadline).await;
    assert_eq!(waited.unwrap(), LeaseWait::TimedOut);
    assert_eq!(Instant::now(), t0 + Duration::from_secs(30));
    let announces = announce_times(&script);
    assert!(announces.len() >= 60, "{} attempts", announces.len());
    assert!(
        announces
            .windows(2)
            .all(|pair| pair[1] - pair[0] == Duration::from_millis(500)),
        "startup retries every 0.5 s"
    );

    // A stop request ends the wait at once.
    stop.send(()).unwrap();
    let waited = lease
        .wait_for_renewal(&mut signals, t0 + Duration::from_secs(60))
        .await;
    assert_eq!(waited.unwrap(), LeaseWait::Stopped);
    assert_eq!(Instant::now(), t0 + Duration::from_secs(30));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn control_plane_shutdown_stops_a_healthy_node_and_exit_persists_its_role() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(5_000)).await;
        script.request_shutdown();
        let stopped = time::timeout_at(at(5_400), supervisor.as_mut()).await;
        stopped
            .expect("shutdown requests are polled every 250 ms")
            .unwrap();
    }
    assert_eq!(role.stops_and_drops(), (0, 0));
    // Within the lease, exit stops the role cleanly and clears its record.
    let calls_before_exit = script.calls().len();
    node.stop_current_within_lease(&mut lease).await;
    assert_eq!(role.stops_and_drops(), (1, 1));
    assert_eq!(
        kinds(&script.calls()[calls_before_exit..]),
        [Call::ClearCurrent]
    );
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stop_signal_ends_a_healthy_node_between_role_ticks() {
    let (mut node, _script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    {
        let supervisor = node.supervise(&mut lease, &mut signals);
        tokio::pin!(supervisor);
        run_until(supervisor.as_mut(), at(5_050)).await;
        stop.send(()).unwrap();
        supervisor.await.unwrap();
    }
    assert_eq!(Instant::now(), at(5_050));
    assert_eq!(role.stops_and_drops(), (0, 0));
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn exit_abandons_a_role_stop_that_outlives_the_lease() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    // The renewal sent at 0 s is the last one: the role may run until 6 s.
    script.set_database(Database::Stalled);
    time::sleep_until(t0 + Duration::from_secs(1)).await;
    node.stop_current_within_lease(&mut lease).await;
    assert_eq!(Instant::now(), t0 + Duration::from_secs(6));
    assert_eq!(
        role.stops_and_drops(),
        (1, 1),
        "the stalled stop was abandoned"
    );
    assert!(node.active_runner.is_none());
    assert!(
        !script
            .calls()
            .iter()
            .any(|&(_, call)| call == Call::ClearCurrent)
    );
    renewal.stop().await;
}

#[tokio::test(start_paused = true)]
async fn exit_after_the_role_deadline_drops_the_role_without_stopping_it() {
    let (mut node, script, role) = node_running_its_role(NodeRunnerConfig::default());
    let (_stop, mut signals) = stop_signals();
    let t0 = Instant::now();
    let (renewal, mut lease) = renew_lease(&node, &mut signals).await;
    script.set_database(Database::Down);
    time::sleep_until(t0 + Duration::from_secs(7)).await;
    node.stop_current_within_lease(&mut lease).await;
    assert_eq!(Instant::now(), t0 + Duration::from_secs(7));
    assert_eq!(role.stops_and_drops(), (0, 1));
    assert!(node.active_runner.is_none());
    renewal.stop().await;
}
