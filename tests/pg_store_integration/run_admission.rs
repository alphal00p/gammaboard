//! Run admission under concurrent worker traffic, disabled or lapsed pool members,
//! caps and races.
use super::*;
use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::env;
use std::pin::pin;
use tokio::time;

// A start taking this long is waiting behind a lock outside its own admission.
const UNBLOCKED_START: Duration = Duration::from_secs(5);

type Target = Option<(i32, String)>;

/// Pool, desired and active assignments of a node, whether or not it is live.
#[derive(Debug, Default, PartialEq)]
struct Reservation {
    pool: Target,
    desired: Target,
    active: Target,
}

impl Reservation {
    async fn of(store: &PgStore, node: &str) -> Self {
        type Row = (
            Option<i32>,
            Option<String>,
            Option<i32>,
            Option<String>,
            Option<i32>,
            Option<String>,
        );
        let (pool_run, pool_role, desired_run, desired_role, active_run, active_role): Row =
            sqlx::query_as(
                "SELECT pool_run_id,pool_role,desired_run_id,desired_role,active_run_id,active_role
                 FROM nodes WHERE name=$1",
            )
            .bind(node)
            .fetch_one(store.pool())
            .await
            .unwrap();
        Self {
            pool: pool_run.zip(pool_role),
            desired: desired_run.zip(desired_role),
            active: active_run.zip(active_role),
        }
    }

    /// Reserved for and placed on `run` as `role`, without a claimed role.
    fn placed(run: i32, role: WorkerRole) -> Self {
        let target = Some((run, role.as_str().to_owned()));
        Self {
            pool: target.clone(),
            desired: target,
            active: None,
        }
    }
}

async fn smoke_run(store: &PgStore) -> i32 {
    let card = include_str!("../../resources/templates/runs/installation-smoke.toml");
    create_run(store, parse_run_add_config_toml(card).unwrap())
        .await
        .unwrap()
        .run_id
}

async fn announce(store: &PgStore, names: &[&str]) {
    for name in names {
        store
            .announce_node(name, name, &Default::default())
            .await
            .unwrap();
    }
}

/// Starts `run`, failing instead of waiting behind a lock it must not take.
async fn start_unblocked(store: &PgStore, run: i32, cap: Option<usize>) -> Value {
    time::timeout(UNBLOCKED_START, store.try_start_run(run, cap))
        .await
        .expect("run start waited for a lock outside its own admission")
        .unwrap()
}

/// Takes the row lock that a heartbeat holds while it renews `node`.
async fn hold_node_row(connection: &mut PgConnection, node: &str) {
    sqlx::query("UPDATE nodes SET last_seen=clock_timestamp() WHERE name=$1")
        .bind(node)
        .execute(connection)
        .await
        .unwrap();
}

/// Waits until a backend waits for a lock held by backend `holder`, and returns its pid.
async fn blocked_by(observer: &PgPool, holder: i32) -> i32 {
    loop {
        let blocked: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) LIMIT 1",
        )
        .bind(holder)
        .fetch_optional(observer)
        .await
        .unwrap();
        if let Some(pid) = blocked {
            return pid;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

/// Takes the foreign-key lock of a queue write that references `run`.
async fn hold_run_reference(connection: &mut PgConnection, run: i32) {
    sqlx::query("SELECT 1 FROM runs WHERE id=$1 FOR KEY SHARE")
        .bind(run)
        .execute(connection)
        .await
        .unwrap();
}

async fn remove_runs(store: &PgStore, runs: &[i32]) {
    // Removal waits for live workers that still execute a removed run.
    for node in store.list_nodes(None).await.unwrap() {
        store.expire_node_lease(&node.uuid).await.unwrap();
    }
    for &run in runs {
        store.remove_run(run).await.unwrap();
    }
}

/// Every live pool member of `run` claims its role, as its node runner would.
async fn claim_roles(store: &PgStore, run: i32) {
    for node in store.list_nodes(None).await.unwrap() {
        if let Some(pool) = node.pool_assignment {
            store
                .set_current_assignment(&node.uuid, pool.role, run)
                .await
                .unwrap();
        }
    }
}

/// Lets the lease of `node` lapse within its recovery window. No expiry sweep
/// runs, so the row keeps its stale active role.
async fn lapse(store: &PgStore, node: &str) {
    sqlx::query("UPDATE nodes SET lease_expires_at=now()-interval '20 seconds' WHERE name=$1")
        .bind(node)
        .execute(store.pool())
        .await
        .unwrap();
}

/// A started run whose sampler `old` lapsed while recorded as active; its
/// evaluator `pool-evaluator` stays live and active.
async fn lapsed_sampler_pool(store: &PgStore) -> i32 {
    let run = smoke_run(store).await;
    announce(store, &["old", "pool-evaluator"]).await;
    start_unblocked(store, run, None).await;
    claim_roles(store, run).await;
    lapse(store, "old").await;
    assert_eq!(
        Reservation::of(store, "old").await,
        Reservation {
            active: Some((run, "sampler_aggregator".into())),
            ..Reservation::placed(run, WorkerRole::SamplerAggregator)
        }
    );
    run
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn repeated_start_ignores_locks_of_pool_traffic_and_idle_workers() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["started-1", "started-2"]).await;
    assert_eq!(
        start_unblocked(&store, run, None).await["start"]["state"],
        "started"
    );
    announce(&store, &["idle-1"]).await;
    // A worker of the started run mid-update, and an unrelated idle heartbeat.
    let mut traffic = store.pool().begin().await.unwrap();
    hold_node_row(&mut traffic, "started-1").await;
    hold_run_reference(&mut traffic, run).await;
    hold_node_row(&mut traffic, "idle-1").await;
    let repeated = start_unblocked(&store, run, None).await;
    traffic.rollback().await.unwrap();
    assert_eq!(
        repeated["start"],
        json!({"state":"started","already_started":true,"assignments":[]})
    );
    let idle = store.list_nodes(Some("idle-1")).await.unwrap();
    assert!(idle[0].pool_assignment.is_none() && idle[0].desired_assignment.is_none());
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn admission_never_waits_for_workers_busy_on_another_run() {
    let (_guard, store) = locked_test_store().await;
    let busy_run = smoke_run(&store).await;
    let run = smoke_run(&store).await;
    announce(&store, &["busy-1", "busy-2"]).await;
    assert_eq!(
        start_unblocked(&store, busy_run, None).await["start"]["state"],
        "started"
    );
    for node in store.list_nodes(None).await.unwrap() {
        let role = node.pool_assignment.unwrap().role;
        store
            .set_current_assignment(&node.uuid, role, busy_run)
            .await
            .unwrap();
    }
    announce(&store, &["idle-1", "idle-2"]).await;
    let mut traffic = store.pool().begin().await.unwrap();
    hold_node_row(&mut traffic, "busy-1").await;
    hold_run_reference(&mut traffic, busy_run).await;
    let admitted = start_unblocked(&store, run, None).await;
    traffic.rollback().await.unwrap();
    assert_eq!(
        admitted["start"]["assignments"],
        json!([
            {"worker":"idle-1","role":"sampler_aggregator"},
            {"worker":"idle-2","role":"evaluator"}
        ])
    );
    for node in store.list_nodes(None).await.unwrap() {
        let owner = if node.name.starts_with("busy") {
            busy_run
        } else {
            run
        };
        assert_eq!(
            node.pool_assignment.map(|a| a.run_id),
            Some(owner),
            "{}",
            node.name
        );
    }
    remove_runs(&store, &[busy_run, run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn admission_waits_for_an_idle_heartbeat_instead_of_skipping_the_worker() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["idle-1", "idle-2"]).await;
    let mut heartbeat = store.pool().begin().await.unwrap();
    hold_node_row(&mut heartbeat, "idle-2").await;
    let mut admission = pin!(store.try_start_run(run, None));
    assert!(
        time::timeout(Duration::from_millis(300), &mut admission)
            .await
            .is_err(),
        "skipping a heartbeating idle worker would change the admitted group"
    );
    heartbeat.commit().await.unwrap();
    assert_eq!(
        admission.await.unwrap()["start"]["assignments"],
        json!([
            {"worker":"idle-1","role":"sampler_aggregator"},
            {"worker":"idle-2","role":"evaluator"}
        ])
    );
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn start_reenables_a_sampler_that_missed_resume_without_claiming_idle_workers() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["pool-1", "pool-2"]).await;
    start_unblocked(&store, run, None).await;
    announce(&store, &["spare"]).await;
    // A paused pool that predates this fix can have a desired evaluator
    // and a live sampler that missed the corresponding resume.
    store.pause_worker_pool(run).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET desired_run_id=pool_run_id, desired_role=pool_role WHERE name='pool-2'",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let sampler = store.list_nodes(Some("pool-1")).await.unwrap();
    assert_eq!(
        sampler[0].pool_assignment.map(|a| a.role),
        Some(WorkerRole::SamplerAggregator)
    );
    assert!(sampler[0].desired_assignment.is_none());
    // A complete pool is re-enabled without inspecting idle workers.
    let mut heartbeat = store.pool().begin().await.unwrap();
    hold_node_row(&mut heartbeat, "spare").await;
    let restarted = start_unblocked(&store, run, None).await;
    heartbeat.rollback().await.unwrap();
    assert_eq!(
        restarted["start"],
        json!({"state":"started","assignments":[]}),
        "a pool with a disabled sampler is not started"
    );
    for node in store.list_nodes(None).await.unwrap() {
        if node.name == "spare" {
            assert!(node.pool_assignment.is_none() && node.desired_assignment.is_none());
        } else {
            assert_eq!(
                node.desired_assignment, node.pool_assignment,
                "{}",
                node.name
            );
        }
    }
    assert_eq!(
        start_unblocked(&store, run, None).await["start"]["already_started"],
        true
    );
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn a_capped_start_resumes_a_retained_evaluator_without_reviving_it() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["a-sampler", "b-live", "c-late"]).await;
    start_unblocked(&store, run, Some(2)).await;
    store.pause_worker_pool(run).await.unwrap();
    lapse(&store, "c-late").await;
    start_unblocked(&store, run, Some(2)).await;
    assert!(store.list_nodes(Some("c-late")).await.unwrap().is_empty());
    assert_eq!(
        Reservation::of(&store, "c-late").await,
        Reservation::placed(run, WorkerRole::Evaluator)
    );
    store
        .renew_node_lease("c-late", "c-late", &Default::default())
        .await
        .unwrap();
    let returned = store.list_nodes(Some("c-late")).await.unwrap();
    assert_eq!(returned[0].desired_assignment, returned[0].pool_assignment);
    assert!(returned[0].current_assignment.is_none());
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn concurrent_starts_of_one_run_admit_one_capped_group() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["cap-1", "cap-2", "cap-3", "cap-4"]).await;
    let (first, second) = tokio::join!(
        start_unblocked(&store, run, Some(2)),
        start_unblocked(&store, run, Some(2))
    );
    let mut starts = [first, second];
    // The admitting start sorts first: only the repeated one reports `already_started`.
    starts.sort_by_key(|start| start["start"]["already_started"] == true);
    assert_eq!(
        starts[0]["start"]["assignments"].as_array().unwrap().len(),
        3,
        "one sampler and the two evaluators allowed by the cap"
    );
    assert_eq!(
        starts[1]["start"],
        json!({"state":"started","already_started":true,"assignments":[]})
    );
    let error = store.try_start_run(run, Some(1)).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("more evaluators than the requested cap"),
        "{error:#}"
    );
    let pooled = store
        .list_nodes(None)
        .await
        .unwrap()
        .into_iter()
        .filter(|node| node.pool_assignment.is_some())
        .count();
    assert_eq!(pooled, 3, "the idle worker must remain unclaimed");
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn start_replaces_a_lapsed_sampler_whose_renewal_comes_back_idle() {
    let (_guard, store) = locked_test_store().await;
    let run = lapsed_sampler_pool(&store).await;
    announce(&store, &["fresh"]).await;
    assert_eq!(
        start_unblocked(&store, run, None).await["start"],
        json!({"state":"started","assignments":[{"worker":"fresh","role":"sampler_aggregator"}]})
    );
    // The replaced owner loses its reservation and its stale active role with the claim.
    assert_eq!(Reservation::of(&store, "old").await, Reservation::default());
    // Its process renews within the recovery window, but comes back idle.
    announce(&store, &["old"]).await;
    assert_eq!(Reservation::of(&store, "old").await, Reservation::default());
    store
        .set_current_assignment("fresh", WorkerRole::SamplerAggregator, run)
        .await
        .unwrap();
    assert!(
        store
            .set_current_assignment("old", WorkerRole::SamplerAggregator, run)
            .await
            .is_err(),
        "the new owner holds the sampler slot"
    );
    assert_eq!(
        start_unblocked(&store, run, None).await["start"]["already_started"],
        true
    );
    assert_eq!(Reservation::of(&store, "old").await, Reservation::default());
    assert_eq!(
        Reservation::of(&store, "pool-evaluator").await,
        Reservation {
            active: Some((run, "evaluator".into())),
            ..Reservation::placed(run, WorkerRole::Evaluator)
        },
        "the retained evaluator is untouched"
    );
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn a_sampler_renewing_before_the_start_keeps_its_slot() {
    let (_guard, store) = locked_test_store().await;
    let run = lapsed_sampler_pool(&store).await;
    announce(&store, &["fresh", "old"]).await;
    // Renewal restores the reservation but fences the role it held.
    assert_eq!(
        Reservation::of(&store, "old").await,
        Reservation::placed(run, WorkerRole::SamplerAggregator)
    );
    assert_eq!(
        start_unblocked(&store, run, None).await["start"],
        json!({"state":"started","already_started":true,"assignments":[]})
    );
    assert_eq!(
        Reservation::of(&store, "fresh").await,
        Reservation::default()
    );
    store
        .set_current_assignment("old", WorkerRole::SamplerAggregator, run)
        .await
        .unwrap();
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn a_lapsed_sampler_cannot_renew_while_its_replacement_is_admitted() {
    let (_guard, store) = locked_test_store().await;
    let run = lapsed_sampler_pool(&store).await;
    announce(&store, &["fresh"]).await;
    // The shared test pool's two connections serve the heartbeat and admission;
    // this one serves the renewal and observes lock waits.
    let url = env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    let other = PgStore::new(
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap(),
    );
    // Admission locks the pool, decides to replace `old`, then waits for an idle heartbeat.
    let mut heartbeat = store.pool().begin().await.unwrap();
    hold_node_row(&mut heartbeat, "fresh").await;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *heartbeat)
        .await
        .unwrap();
    let mut admission = pin!(store.try_start_run(run, None));
    let admitting = tokio::select! {
        _ = &mut admission => panic!("admission did not wait for the idle heartbeat"),
        admitting = blocked_by(other.pool(), holder) => admitting,
    };
    let capabilities = Default::default();
    let mut renewal = pin!(other.announce_node("old", "old", &capabilities));
    tokio::select! {
        _ = &mut renewal => panic!("the replaced owner renewed during its replacement"),
        _ = blocked_by(other.pool(), admitting) => {}
    }
    heartbeat.commit().await.unwrap();
    assert_eq!(
        admission.await.unwrap()["start"]["assignments"],
        json!([{"worker":"fresh","role":"sampler_aggregator"}])
    );
    renewal.await.unwrap();
    assert_eq!(Reservation::of(&store, "old").await, Reservation::default());
    assert_eq!(
        Reservation::of(&store, "fresh").await,
        Reservation::placed(run, WorkerRole::SamplerAggregator)
    );
    other.pool().close().await;
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn replacement_keeps_queued_launches_and_restoration_intent() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["lapsed", "saved"]).await;
    for node in ["lapsed", "saved"] {
        store
            .assign_worker_pool(node, WorkerRole::Evaluator, run)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE nodes SET resume_requested=(name='saved') WHERE name IN ('lapsed','saved')",
    )
    .execute(store.pool())
    .await
    .unwrap();
    lapse(&store, "lapsed").await;
    lapse(&store, "saved").await;
    // A launch queued for the sampler slot, its worker not yet registered.
    let launch: i64 = sqlx::query_scalar(
        "INSERT INTO node_launch_requests(state,backend,requested_count,args)
         VALUES('pending','local',1,'{}') RETURNING id",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(name,uuid,lease_expires_at,launch_request_id,
            pool_run_id,pool_role,desired_run_id,desired_role)
         VALUES('queued','',to_timestamp(0),$1,$2,'sampler_aggregator',$2,'sampler_aggregator')",
    )
    .bind(launch)
    .bind(run)
    .execute(store.pool())
    .await
    .unwrap();
    announce(&store, &["fresh-1", "fresh-2"]).await;
    assert_eq!(
        start_unblocked(&store, run, None).await["start"]["assignments"],
        json!([
            {"worker":"fresh-1","role":"evaluator"},
            {"worker":"fresh-2","role":"evaluator"}
        ]),
        "the queued launch keeps the sampler slot"
    );
    assert_eq!(
        Reservation::of(&store, "queued").await,
        Reservation::placed(run, WorkerRole::SamplerAggregator)
    );
    assert_eq!(
        Reservation::of(&store, "saved").await,
        Reservation::placed(run, WorkerRole::Evaluator)
    );
    let saved: bool = sqlx::query_scalar("SELECT resume_requested FROM nodes WHERE name='saved'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(saved, "restoration intent survives the replacement");
    // There is no evaluator cap. Filling an empty pool during a database
    // stall must not evict the rest of its returning fleet.
    let expected = Reservation::placed(run, WorkerRole::Evaluator);
    assert_eq!(Reservation::of(&store, "lapsed").await, expected);
    announce(&store, &["lapsed"]).await;
    assert_eq!(Reservation::of(&store, "lapsed").await, expected);
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn repeated_start_releases_only_the_excess_lapsed_evaluators() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["a-sampler", "b-first", "c-next", "d-steady"]).await;
    start_unblocked(&store, run, None).await;
    lapse(&store, "b-first").await;
    lapse(&store, "c-next").await;
    // This pool is already running. One absent member can return under
    // the lower cap. No new assignment is required to enforce the cap.
    let first = start_unblocked(&store, run, Some(2)).await;
    assert_eq!(first["start"]["assignments"], json!([]));
    assert_eq!(
        Reservation::of(&store, "c-next").await,
        Reservation::default()
    );
    assert_eq!(
        Reservation::of(&store, "b-first").await,
        Reservation::placed(run, WorkerRole::Evaluator)
    );
    announce(&store, &["b-first", "c-next"]).await;
    assert_eq!(
        start_unblocked(&store, run, Some(2)).await["start"]["already_started"],
        true
    );
    assert_eq!(
        Reservation::of(&store, "c-next").await,
        Reservation::default()
    );
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn an_actual_sampler_replacement_supersedes_unlaunched_restoration() {
    let (_guard, store) = locked_test_store().await;
    let run = lapsed_sampler_pool(&store).await;
    sqlx::query("UPDATE nodes SET resume_requested=true WHERE name='old'")
        .execute(store.pool())
        .await
        .unwrap();
    announce(&store, &["fresh"]).await;
    start_unblocked(&store, run, Some(1)).await;
    assert_eq!(
        Reservation::of(&store, "fresh").await,
        Reservation::placed(run, WorkerRole::SamplerAggregator)
    );
    assert_eq!(Reservation::of(&store, "old").await, Reservation::default());
    let restore: bool = sqlx::query_scalar("SELECT resume_requested FROM nodes WHERE name='old'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(!restore);
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn capped_resume_replaces_a_lapsed_evaluator_without_exceeding_the_cap() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["keeper", "lapsing"]).await;
    start_unblocked(&store, run, Some(1)).await;
    claim_roles(&store, run).await;
    store.pause_worker_pool(run).await.unwrap();
    lapse(&store, "lapsing").await;
    announce(&store, &["spare"]).await;
    assert_eq!(
        start_unblocked(&store, run, Some(1)).await["start"],
        json!({"state":"started","assignments":[{"worker":"spare","role":"evaluator"}]})
    );
    assert_eq!(
        Reservation::of(&store, "keeper").await,
        Reservation {
            active: Some((run, "sampler_aggregator".into())),
            ..Reservation::placed(run, WorkerRole::SamplerAggregator)
        },
        "the paused live sampler is re-enabled"
    );
    assert_eq!(
        Reservation::of(&store, "lapsing").await,
        Reservation::default()
    );
    // The returning evaluator would otherwise exceed the cap of the started group.
    announce(&store, &["lapsing"]).await;
    assert_eq!(
        start_unblocked(&store, run, Some(1)).await["start"],
        json!({"state":"started","already_started":true,"assignments":[]})
    );
    assert_eq!(
        Reservation::of(&store, "lapsing").await,
        Reservation::default()
    );
    remove_runs(&store, &[run]).await;
}

#[tokio::test]
#[ignore = "requires an isolated postgres database with project migrations applied"]
async fn capped_resume_without_claims_releases_lapsed_evaluators_above_the_cap() {
    let (_guard, store) = locked_test_store().await;
    let run = smoke_run(&store).await;
    announce(&store, &["keeper", "lapsing", "steady"]).await;
    assert_eq!(
        start_unblocked(&store, run, None).await["start"]["assignments"],
        json!([
            {"worker":"keeper","role":"sampler_aggregator"},
            {"worker":"lapsing","role":"evaluator"},
            {"worker":"steady","role":"evaluator"}
        ])
    );
    claim_roles(&store, run).await;
    store.pause_worker_pool(run).await.unwrap();
    lapse(&store, "lapsing").await;
    // The live members fill the lower cap, so the resume claims nobody.
    assert_eq!(
        start_unblocked(&store, run, Some(1)).await["start"],
        json!({"state":"started","assignments":[]})
    );
    assert_eq!(
        Reservation::of(&store, "steady").await,
        Reservation {
            active: Some((run, "evaluator".into())),
            ..Reservation::placed(run, WorkerRole::Evaluator)
        }
    );
    assert_eq!(
        Reservation::of(&store, "lapsing").await,
        Reservation::default()
    );
    announce(&store, &["lapsing"]).await;
    assert_eq!(
        start_unblocked(&store, run, Some(1)).await["start"],
        json!({"state":"started","already_started":true,"assignments":[]}),
        "the returning evaluator would exceed the cap"
    );
    assert_eq!(
        Reservation::of(&store, "lapsing").await,
        Reservation::default()
    );
    remove_runs(&store, &[run]).await;
}
