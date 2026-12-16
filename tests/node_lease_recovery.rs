//! Lease-lapse recovery contracts: a worker process whose lease lapses during a
//! database stall keeps its pool and desired intent for a bounded window, while
//! its active authority is fenced until it claims the role again.
use gammaboard::PgStore;
use gammaboard::api::runs::{create_run, parse_run_add_config_toml};
use gammaboard::core::{
    AssignmentTarget, ControlPlaneStore, NodeLeaseRenewal, StoreError, WorkerRole,
};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use tokio::time;

type Assignment = Option<(i32, String)>;

#[derive(Debug, PartialEq, Eq)]
struct NodeState {
    live: bool,
    pool: Assignment,
    desired: Assignment,
    active: Assignment,
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    name: String,
    store: PgStore,
}

impl Database {
    async fn new() -> anyhow::Result<Self> {
        let mut url = url::Url::parse(&std::env::var("GAMMABOARD_TEST_DATABASE_URL")?)?;
        url.set_path("/postgres");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(url.as_str())
            .await?;
        let name = format!("gammaboard_lease_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await?;
        url.set_path(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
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

    async fn smoke_run(&self) -> anyhow::Result<i32> {
        let card = include_str!("../resources/templates/runs/installation-smoke.toml");
        Ok(create_run(&self.store, parse_run_add_config_toml(card)?)
            .await?
            .run_id)
    }

    async fn run(&self, name: &str) -> anyhow::Result<i32> {
        Ok(sqlx::query_scalar(
            r#"INSERT INTO runs (name, integration_params, point_spec)
               VALUES ($1, '{}'::jsonb,
                 '{"rectangular": {"discrete_cardinalities": [], "continuous_dims": 0}}'::jsonb)
               RETURNING id"#,
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Announces `name` (UUID `<name>-uuid`) and places it in the run's pool.
    async fn worker(&self, name: &str, role: WorkerRole, run: i32) -> anyhow::Result<String> {
        let uuid = format!("{name}-uuid");
        self.store
            .announce_node(name, &uuid, &Default::default())
            .await?;
        self.store.assign_worker_pool(name, role, run).await?;
        Ok(uuid)
    }

    /// Lets the lease lapse without the process calling `expire_node_lease`.
    async fn lapse(&self, name: &str, ago: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE nodes SET lease_expires_at = now() - $2::interval WHERE name = $1")
            .bind(name)
            .bind(ago)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Runs the expiry sweep through an assignment of an unrelated worker.
    async fn unrelated_sweep(&self, bystander: &str) -> anyhow::Result<()> {
        let run = self.run(&format!("{bystander}-run")).await?;
        self.worker(bystander, WorkerRole::Evaluator, run).await?;
        Ok(())
    }

    async fn state(&self, name: &str) -> anyhow::Result<NodeState> {
        type Row = (
            bool,
            Option<i32>,
            Option<String>,
            Option<i32>,
            Option<String>,
            Option<i32>,
            Option<String>,
        );
        let row: Row = sqlx::query_as(
            "SELECT lease_expires_at > now(), pool_run_id, pool_role, desired_run_id,
                    desired_role, active_run_id, active_role
             FROM nodes WHERE name = $1",
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await?;
        let (live, pool_run, pool_role, desired_run, desired_role, active_run, active_role) = row;
        Ok(NodeState {
            live,
            pool: pool_run.zip(pool_role),
            desired: desired_run.zip(desired_role),
            active: active_run.zip(active_role),
        })
    }
}

fn placed(run: i32, role: WorkerRole) -> Assignment {
    Some((run, role.as_str().to_string()))
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn same_uuid_recovers_intent_after_unrelated_sweep_but_must_claim_its_role_again()
-> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("recovered").await?;
    let sampler = db
        .worker("sampler", WorkerRole::SamplerAggregator, run)
        .await?;
    let evaluator = db.worker("evaluator", WorkerRole::Evaluator, run).await?;
    for (uuid, role) in [
        (&sampler, WorkerRole::SamplerAggregator),
        (&evaluator, WorkerRole::Evaluator),
    ] {
        db.store.set_current_assignment(uuid, role, run).await?;
    }
    db.lapse("sampler", "20 seconds").await?;
    db.lapse("evaluator", "20 seconds").await?;

    // An unrelated assignment sweeps expired nodes: active authority goes, intent stays.
    db.unrelated_sweep("bystander").await?;
    for (name, role) in [
        ("sampler", WorkerRole::SamplerAggregator),
        ("evaluator", WorkerRole::Evaluator),
    ] {
        assert_eq!(
            db.state(name).await?,
            NodeState {
                live: false,
                pool: placed(run, role),
                desired: placed(run, role),
                active: None,
            },
            "{name}"
        );
    }
    let available = db.store.list_nodes(None).await?;
    assert!(
        available.iter().all(|node| node.name == "bystander"),
        "expired workers are never available: {:?}",
        available.iter().map(|node| &node.name).collect::<Vec<_>>()
    );

    // The same processes renew: intent is intact and no active role is revived.
    db.store
        .announce_node("sampler", &sampler, &Default::default())
        .await?;
    db.store
        .announce_node("evaluator", &evaluator, &Default::default())
        .await?;
    let desired = db.store.get_desired_assignment("sampler").await?.unwrap();
    assert_eq!(
        (desired.run_id, desired.role),
        (run, WorkerRole::SamplerAggregator)
    );
    assert_eq!(
        db.state("sampler").await?,
        NodeState {
            live: true,
            pool: placed(run, WorkerRole::SamplerAggregator),
            desired: placed(run, WorkerRole::SamplerAggregator),
            active: None,
        }
    );

    // Controlled promotion: each role is claimed again explicitly.
    db.store
        .set_current_assignment(&sampler, WorkerRole::SamplerAggregator, run)
        .await?;
    db.store
        .set_current_assignment(&evaluator, WorkerRole::Evaluator, run)
        .await?;
    assert_eq!(
        db.state("sampler").await?.active,
        placed(run, WorkerRole::SamplerAggregator)
    );
    assert_eq!(
        db.state("evaluator").await?.active,
        placed(run, WorkerRole::Evaluator)
    );
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn late_renewal_fences_active_role_even_without_a_sweep() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("fenced").await?;
    let sampler = db
        .worker("sampler", WorkerRole::SamplerAggregator, run)
        .await?;
    db.store
        .set_current_assignment(&sampler, WorkerRole::SamplerAggregator, run)
        .await?;
    db.lapse("sampler", "20 seconds").await?;
    db.store
        .announce_node("sampler", &sampler, &Default::default())
        .await?;
    assert_eq!(
        db.state("sampler").await?,
        NodeState {
            live: true,
            pool: placed(run, WorkerRole::SamplerAggregator),
            desired: placed(run, WorkerRole::SamplerAggregator),
            active: None,
        },
        "renewal and sweep apply the same retention and fencing"
    );
    // A live renewal is the ordinary heartbeat and keeps the claimed role.
    db.store
        .set_current_assignment(&sampler, WorkerRole::SamplerAggregator, run)
        .await?;
    db.store
        .announce_node("sampler", &sampler, &Default::default())
        .await?;
    assert_eq!(
        db.state("sampler").await?.active,
        placed(run, WorkerRole::SamplerAggregator)
    );
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn explicit_unassign_pause_and_shutdown_during_lapse_are_preserved() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.smoke_run().await?;
    let _sampler = db
        .worker("sampler", WorkerRole::SamplerAggregator, run)
        .await?;
    let unassigned = db.worker("unassigned", WorkerRole::Evaluator, run).await?;
    let paused = db.worker("paused", WorkerRole::Evaluator, run).await?;
    let stopped = db.worker("stopped", WorkerRole::Evaluator, run).await?;
    for name in ["unassigned", "paused", "stopped"] {
        db.lapse(name, "20 seconds").await?;
    }
    db.store.clear_desired_assignment("unassigned").await?;
    db.store.pause_worker_pool(run).await?;
    db.store.request_node_shutdown("stopped").await?;
    db.unrelated_sweep("bystander").await?;
    for (name, uuid) in [
        ("unassigned", &unassigned),
        ("paused", &paused),
        ("stopped", &stopped),
    ] {
        db.store
            .announce_node(name, uuid, &Default::default())
            .await?;
    }
    assert_eq!(
        db.state("unassigned").await?,
        NodeState {
            live: true,
            pool: None,
            desired: None,
            active: None,
        }
    );
    // Pause keeps the pool reservation but no placement; starting restores it.
    assert_eq!(
        db.state("paused").await?,
        NodeState {
            live: true,
            pool: placed(run, WorkerRole::Evaluator),
            desired: None,
            active: None,
        }
    );
    let started = db.store.try_start_run(run, None).await?;
    assert_eq!(started["start"]["state"], "started");
    assert_eq!(
        db.state("paused").await?.desired,
        placed(run, WorkerRole::Evaluator)
    );
    assert_eq!(db.state("stopped").await?.desired, None);
    assert!(db.store.node_control_state("stopped", &stopped).await?.0);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn graceful_expiry_and_long_lapses_clear_plain_intent() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("long").await?;
    let swept = db
        .worker("swept", WorkerRole::SamplerAggregator, run)
        .await?;
    let renewed = db.worker("renewed", WorkerRole::Evaluator, run).await?;
    let graceful = db.worker("graceful", WorkerRole::Evaluator, run).await?;
    db.store
        .set_current_assignment(&renewed, WorkerRole::Evaluator, run)
        .await?;
    db.lapse("swept", "16 minutes").await?;
    db.lapse("renewed", "16 minutes").await?;
    db.store.expire_node_lease(&graceful).await?;
    db.unrelated_sweep("bystander").await?;
    let cleared = NodeState {
        live: false,
        pool: None,
        desired: None,
        active: None,
    };
    assert_eq!(db.state("swept").await?, cleared);
    assert_eq!(db.state("graceful").await?, cleared);

    // Without a sweep, the late renewal applies the same bound itself.
    sqlx::query("UPDATE nodes SET pool_run_id=$1, pool_role='evaluator', desired_run_id=$1, desired_role='evaluator', active_run_id=$1, active_role='evaluator' WHERE name='renewed'")
        .bind(run)
        .execute(&db.pool)
        .await?;
    db.store
        .announce_node("renewed", &renewed, &Default::default())
        .await?;
    assert_eq!(
        db.state("renewed").await?,
        NodeState {
            live: true,
            ..cleared
        }
    );
    db.store
        .announce_node("swept", &swept, &Default::default())
        .await?;
    assert_eq!(db.store.get_desired_assignment("swept").await?, None);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn renewals_report_lapses_and_cannot_take_a_replaced_identity_back() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("renewals").await?;
    let name = "returning";
    let original = db.worker(name, WorkerRole::Evaluator, run).await?;
    let caps = Default::default();
    db.store
        .set_current_assignment(&original, WorkerRole::Evaluator, run)
        .await?;
    assert_eq!(
        db.store.renew_node_lease(name, &original, &caps).await?,
        NodeLeaseRenewal::Continuous
    );
    assert!(db.state(name).await?.active.is_some());
    db.lapse(name, "2 seconds").await?;
    assert_eq!(
        db.store.renew_node_lease(name, &original, &caps).await?,
        NodeLeaseRenewal::Recovered
    );
    assert_eq!(db.state(name).await?.active, None);
    db.lapse(name, "2 seconds").await?;
    db.store.announce_node(name, "successor", &caps).await?;
    assert!(matches!(
        db.store.announce_node(name, &original, &caps).await,
        Err(StoreError::InvalidInput(_))
    ));
    for live in [true, false] {
        if !live {
            db.store.expire_node_lease("successor").await?;
        }
        let error = db
            .store
            .renew_node_lease(name, &original, &caps)
            .await
            .unwrap_err();
        assert!(!error.is_database_error(), "duplicate owner is terminal");
        assert_eq!(db.state(name).await?.live, live);
        let owner: String = sqlx::query_scalar("SELECT uuid FROM nodes WHERE name=$1")
            .bind(name)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(owner, "successor");
    }
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn only_the_replacement_can_acknowledge_an_offline_launch() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("offline").await?;
    let name = "restarting";
    let old = db.worker(name, WorkerRole::Evaluator, run).await?;
    sqlx::query(
        "WITH recipe AS (INSERT INTO node_launch_requests(state,backend,requested_count,args)
         VALUES('fulfilled','local',1,'{}') RETURNING id)
         UPDATE nodes SET launch_request_id=(SELECT id FROM recipe),launch_group='{}' WHERE name=$1"
    ).bind(name).execute(&db.pool).await?;
    db.lapse(name, "1 second").await?;
    let launch = db.store.start_offline_node(name, &old, true, false).await?;
    let error = db
        .store
        .renew_node_lease(name, &old, &Default::default())
        .await
        .unwrap_err();
    assert!(!error.is_database_error());
    assert!(!db.state(name).await?.live);
    let pending: bool = sqlx::query_scalar(
        "SELECT worker_launch_pending(name,launch_request_id,last_seen) FROM nodes
         WHERE name=$1 AND launch_request_id=$2",
    )
    .bind(name)
    .bind(launch)
    .fetch_one(&db.pool)
    .await?;
    assert!(pending);
    db.store
        .announce_node(name, "replacement", &Default::default())
        .await?;
    let row = db.state(name).await?;
    assert!(row.live);
    assert_eq!(row.desired, placed(run, WorkerRole::Evaluator));
    assert_eq!(row.active, None);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn a_renewal_waiting_on_relaunch_must_observe_the_new_request() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("relaunch-race").await?;
    let name = "race";
    let uuid = db.worker(name, WorkerRole::Evaluator, run).await?;
    db.lapse(name, "2 seconds").await?;
    // Pause the relaunch transaction just before commit. Its request is
    // invisible to the old worker's statement snapshot until the next command.
    let mut tx = db.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("SELECT 1 FROM nodes WHERE name=$1 FOR UPDATE")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "WITH request AS (INSERT INTO node_launch_requests(state,backend,requested_count,args)
         VALUES('pending','local',1,'{}') RETURNING id)
         UPDATE nodes SET resume_requested=false,launch_request_id=(SELECT id FROM request),
         shutdown_requested_at=NULL WHERE name=$1",
    )
    .bind(name)
    .execute(&mut *tx)
    .await?;
    let observer = db.store.clone();
    let renewal = tokio::spawn(async move {
        observer
            .renew_node_lease(name, &uuid, &Default::default())
            .await
    });
    time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    tx.commit().await?;
    let outcome = renewal.await?;
    let pending: bool = sqlx::query_scalar(
        "SELECT lease_expires_at<=now() AND worker_launch_pending(name,launch_request_id,last_seen)
         FROM nodes WHERE name=$1",
    )
    .bind(name)
    .fetch_one(&db.pool)
    .await?;
    db.finish().await?;
    assert!(
        matches!(outcome, Err(StoreError::InvalidInput(_))),
        "{outcome:?}"
    );
    assert!(
        pending,
        "the old process acknowledged a launch it did not own"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn resume_applies_during_a_brief_lapse_only() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.smoke_run().await?;
    let _sampler = db
        .worker("sampler", WorkerRole::SamplerAggregator, run)
        .await?;
    let _live = db.worker("live", WorkerRole::Evaluator, run).await?;
    let brief = db.worker("brief", WorkerRole::Evaluator, run).await?;
    db.worker("gone", WorkerRole::Evaluator, run).await?;
    db.store.pause_worker_pool(run).await?;
    db.lapse("brief", "10 seconds").await?;
    db.lapse("gone", "16 minutes").await?;
    let started = db.store.try_start_run(run, None).await?;
    db.store
        .renew_node_lease("brief", &brief, &Default::default())
        .await?;
    let current = db.state("brief").await?;
    let gone = db.state("gone").await?;
    db.finish().await?;
    assert_eq!(started["start"]["state"], "started");
    assert_eq!(current.desired, placed(run, WorkerRole::Evaluator));
    assert!(current.active.is_none());
    assert!(gone.desired.is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn rejected_build_identity_is_not_a_retryable_outage() -> anyhow::Result<()> {
    let db = Database::new().await?;
    sqlx::query("INSERT INTO gammaboard_deployment(deployment_id,build_id) VALUES('other-site','other-build')")
        .execute(&db.pool).await?;
    let error = db
        .store
        .announce_node("alien", "other-uuid", &Default::default())
        .await
        .unwrap_err();
    assert!(!error.is_database_error());
    assert!(error.to_string().contains("deployment/build identity"));
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn activation_checks_current_intent_and_retries_a_locked_expired_slot() -> anyhow::Result<()>
{
    let db = Database::new().await?;
    let run_id = db.run("activation").await?;
    let role = WorkerRole::SamplerAggregator;
    let target = AssignmentTarget { role, run_id };
    let old = db.worker("old", role, run_id).await?;
    db.store.activate_desired_assignment(&old, target).await?;
    // A replacement has intent but the expiry sweep skips the old row.
    db.lapse("old", "1 second").await?;
    db.store
        .announce_node("new", "new-uuid", &Default::default())
        .await?;
    sqlx::query("UPDATE nodes SET pool_role=$1,pool_run_id=$2,desired_role=$1,desired_run_id=$2 WHERE name='new'")
        .bind(role.as_str()).bind(run_id).execute(&db.pool).await?;
    let mut hold = db.pool.begin().await?;
    sqlx::query("SELECT 1 FROM nodes WHERE name='old' FOR NO KEY UPDATE")
        .execute(&mut *hold)
        .await?;
    let first = db
        .store
        .activate_desired_assignment("new-uuid", target)
        .await
        .unwrap_err();
    assert!(first.is_retry_activation(), "{first}");
    hold.rollback().await?;
    db.store
        .activate_desired_assignment("new-uuid", target)
        .await?;
    assert_eq!(db.state("new").await?.active, placed(run_id, role));
    // A target read just before unassignment must not reactivate the role.
    db.store.clear_current_assignment("new-uuid").await?;
    db.store.clear_desired_assignment("new").await?;
    assert!(
        db.store
            .activate_desired_assignment("new-uuid", target)
            .await
            .unwrap_err()
            .is_retry_activation()
    );
    assert_eq!(db.state("new").await?.active, None);
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn new_uuid_under_the_same_name_does_not_inherit_plain_intent() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("replaced-process").await?;
    let old = db
        .worker("worker", WorkerRole::SamplerAggregator, run)
        .await?;
    db.store
        .set_current_assignment(&old, WorkerRole::SamplerAggregator, run)
        .await?;
    db.lapse("worker", "20 seconds").await?;
    db.store
        .announce_node("worker", "worker-restarted", &Default::default())
        .await?;
    assert_eq!(
        db.state("worker").await?,
        NodeState {
            live: true,
            pool: None,
            desired: None,
            active: None,
        }
    );
    // The previous incarnation is fenced out entirely.
    assert!(
        db.store
            .announce_node("worker", &old, &Default::default())
            .await
            .is_err()
    );
    assert!(
        db.store
            .set_current_assignment(&old, WorkerRole::SamplerAggregator, run)
            .await
            .is_err()
    );
    db.finish().await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with CREATE DATABASE permission"]
async fn replacement_sampler_wins_over_a_returning_lapsed_owner() -> anyhow::Result<()> {
    let db = Database::new().await?;
    let run = db.run("replacement").await?;
    let old = db.worker("old", WorkerRole::SamplerAggregator, run).await?;
    db.store
        .set_current_assignment(&old, WorkerRole::SamplerAggregator, run)
        .await?;
    db.lapse("old", "20 seconds").await?;

    // Retained intent does not block an explicit replacement of a dead owner.
    db.store
        .announce_node("fresh", "fresh-uuid", &Default::default())
        .await?;
    db.store
        .assign_worker_pool("fresh", WorkerRole::SamplerAggregator, run)
        .await?;
    db.store
        .set_current_assignment("fresh-uuid", WorkerRole::SamplerAggregator, run)
        .await?;

    // The returning owner comes back idle and cannot take the slot back.
    db.store
        .announce_node("old", &old, &Default::default())
        .await?;
    assert_eq!(
        db.state("old").await?,
        NodeState {
            live: true,
            pool: None,
            desired: None,
            active: None,
        }
    );
    assert!(
        db.store
            .set_current_assignment(&old, WorkerRole::SamplerAggregator, run)
            .await
            .is_err()
    );
    assert!(
        matches!(
            db.store
                .assign_worker_pool("old", WorkerRole::SamplerAggregator, run)
                .await,
            Err(StoreError::InvalidInput(_))
        ),
        "the replacement now owns the sampler slot"
    );
    assert_eq!(
        db.state("fresh").await?.active,
        placed(run, WorkerRole::SamplerAggregator)
    );

    // Conversely, an owner that renewed first keeps the slot against a replacement.
    let other = db.run("returned-first").await?;
    let owner = db
        .worker("owner", WorkerRole::SamplerAggregator, other)
        .await?;
    db.lapse("owner", "20 seconds").await?;
    db.store
        .announce_node("owner", &owner, &Default::default())
        .await?;
    db.store
        .announce_node("challenger", "challenger-uuid", &Default::default())
        .await?;
    assert!(
        matches!(
            db.store
                .assign_worker_pool("challenger", WorkerRole::SamplerAggregator, other)
                .await,
            Err(StoreError::InvalidInput(_))
        ),
        "a live owner's retained reservation still occupies the sampler slot"
    );
    db.finish().await
}
