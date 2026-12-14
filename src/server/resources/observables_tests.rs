//! End-to-end storage/reduction/read-model checks against an isolated database.
use super::{observables, task::CachedTask};
use crate::core::{AggregationPublication, AggregationStore};
use crate::evaluation::observables::*;
use crate::test_support::observable_state;
use crate::{AccumulatorState, PgStore};
use serde_json::{Value, json};
use sqlx::PgPool;

fn samples(values: &[f64]) -> AccumulatorState {
    observable_state(values, 4)
}

#[test]
fn complete_receiver_checkpoints_continue_and_reject_partial_or_unknown_versions() {
    let original = samples(&[1., 3.]);
    let saved = original.to_json().unwrap();
    let mut restored = AccumulatorState::from_json(&saved).unwrap();
    let mut expected = original;
    restored.merge(samples(&[2., 4.])).unwrap();
    expected.merge(samples(&[2., 4.])).unwrap();
    // Whether settings write their defaults is a process-wide policy that other
    // tests toggle, so compare the definition by identity, not by its JSON.
    let comparable = |state: &AccumulatorState| {
        let mut value = state.to_json().unwrap();
        value["observable_receiver"]
            .as_object_mut()
            .unwrap()
            .remove("definition");
        value
    };
    assert_eq!(comparable(&restored), comparable(&expected));
    let mut partial = saved.clone();
    partial["observable_receiver"]["statistics"]["histograms"]
        .as_object_mut()
        .unwrap()
        .remove("h_010");
    assert!(AccumulatorState::from_json(&partial).is_err());
    let mut invalid = saved;
    invalid["observable_receiver"]["statistics"]["version"] = json!(99);
    assert!(AccumulatorState::from_json(&invalid).is_err());
}

async fn pool() -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").expect("isolated database URL"))
        .await
        .unwrap()
}
async fn run(pool: &PgPool, name: &str) -> (i32, i64) {
    let run: i32 =
        sqlx::query_scalar("INSERT INTO runs(name,point_spec) VALUES($1,'{}') RETURNING id")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap();
    let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,'{\"kind\":\"sample\",\"stop_condition\":{\"max_samples\":100},\"publish_result\":true}','', 'active') RETURNING id")
        .bind(run).fetch_one(pool).await.unwrap();
    (run, task)
}
async fn publish(store: &PgStore, run: i32, task: i64, values: &[f64]) {
    let state = samples(values);
    store
        .publish_aggregation(
            run,
            task,
            AggregationPublication {
                current: state.to_json().unwrap(),
                output: None,
                publish_current: true,
            },
            1,
            100.,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE run_tasks SET nr_completed_samples=$2,nr_produced_samples=$2 WHERE id=$1")
        .bind(task)
        .bind(values.len() as i64)
        .execute(store.pool())
        .await
        .unwrap();
}
async fn body(pool: &PgPool, id: i64) -> Value {
    sqlx::query_scalar(
        "SELECT expand_publication_fields(body,id) FROM task_publications WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn publication_views_share_sources_and_validate_unchanged_changed_and_restart_reads() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (run, task) = run(&pool, "publication-views").await;
    publish(&store, run, task, &[1., 3.]).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE run_id=$1")
        .bind(run)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 1,
        "current and persisted heads share one scientific generation"
    );
    let ids:(String,String,i64)=sqlx::query_as("SELECT r.current_observable->>'id',s.persisted_observable->>'id',s.sample_count FROM runs r JOIN persisted_observable_snapshots s ON s.run_id=r.id WHERE r.id=$1")
        .bind(run).fetch_one(&pool).await.unwrap();
    assert_eq!(ids.0, ids.1);
    assert_eq!(ids.2, 2);
    let restored = store.load_current_accumulator(run).await.unwrap().unwrap();
    let restored = AccumulatorState::from_json(&restored).unwrap();
    assert_eq!(restored.sample_count(), 2);
    assert!(
        restored
            .gammaloop()
            .unwrap()
            .observable_accumulator
            .is_some()
    );
    let params = json!({"section":"observables","state":{}});
    let cache = CachedTask::new(&pool, run, task, "observables", &params)
        .await
        .unwrap();
    let panel = observables::task_panels(&pool, run, task, &json!({}), &cache.source_revision)
        .await
        .unwrap()
        .unwrap();
    let payload = &panel["updates"][0]["panel"]["payload"];
    assert_eq!(payload["histogram_catalog"].as_object().unwrap().len(), 2);
    assert_eq!(payload["histograms"].as_object().unwrap().len(), 1);
    assert_eq!(
        payload["histograms"]["h_002"]["statistics_payload"]["kind"],
        "source"
    );
    assert!(payload["histograms"]["h_002"].get("correlations").is_none());
    cache.finish(&pool, panel).await.unwrap();
    let restarted = CachedTask::new(&pool, run, task, "observables", &params)
        .await
        .unwrap();
    assert_eq!(restarted.revision, cache.revision);
    assert!(restarted.read(&pool).await.unwrap().is_some());
    let second = observables::task_panels(
        &pool,
        run,
        task,
        &json!({"gammaloop_histogram_bundle":{"selected_histogram":"h_010"}}),
        &cache.source_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        second["updates"][0]["panel"]["payload"]["primary_histogram_name"],
        "h_010"
    );
    publish(&store, run, task, &[2., 4., 6.]).await;
    let changed = CachedTask::new(&pool, run, task, "observables", &params)
        .await
        .unwrap();
    assert_ne!(changed.revision, cache.revision);
    assert!(changed.read(&pool).await.unwrap().is_none());
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn campaign_baseline_tracks_activity_replacement_coefficients_and_deletion() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (parent, parent_task) = run(&pool, "observable-campaign").await;
    let spec = crate::RunTaskSpec::IntegrationCampaign {
        children: vec![],
        measurement: Default::default(),
        allocation: Default::default(),
        stop_condition: Default::default(),
    };
    sqlx::query("UPDATE run_tasks SET task=$2 WHERE id=$1")
        .bind(parent_task)
        .bind(json!(spec))
        .execute(&pool)
        .await
        .unwrap();
    let (a, ta) = run(&pool, "observable-child-a").await;
    let (b, tb) = run(&pool, "observable-child-b").await;
    for (run, name, coefficient) in [(a, "a", 2.), (b, "b", -1.)] {
        sqlx::query(
            "INSERT INTO campaign_resource_definitions(task_id,label,coefficient) VALUES($1,$2,$3)",
        )
        .bind(parent_task)
        .bind(name)
        .bind(coefficient)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label=$4 WHERE id=$1").bind(run).bind(parent).bind(parent_task).bind(name).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE campaign_resource_settings SET defined_children=2 WHERE task_id=$1")
        .bind(parent_task)
        .execute(&pool)
        .await
        .unwrap();
    publish(&store, a, ta, &[1., 3.]).await;
    publish(&store, b, tb, &[2., 4.]).await;
    let get = || async {
        let cache = CachedTask::new(&pool, parent, parent_task, "observables", &json!({}))
            .await
            .unwrap();
        crate::stores::campaign_resources::observables::publication(
            &pool,
            parent,
            parent_task,
            &cache.source_revision,
        )
        .await
        .unwrap()
        .unwrap()
    };
    let (first, concurrent) = tokio::join!(get(), get());
    assert_eq!(
        first, concurrent,
        "concurrent cold requests share one publication"
    );
    assert_eq!(
        get().await,
        first,
        "unchanged requests reuse the complete aggregate"
    );
    let pins: i64 =
        sqlx::query_scalar("SELECT count(*) FROM campaign_observable_sources WHERE task_id=$1")
            .bind(parent_task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pins, 2);
    let data = body(&pool, first).await;
    let sources = data["child_sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    for source in sources {
        assert_eq!(source.as_object().unwrap().len(), 3);
        assert_eq!(source["source"].as_object().unwrap().len(), 4);
        assert!(
            source["source"]["snapshot_id"]
                .as_str()
                .unwrap()
                .starts_with("output:")
        );
    }
    let histogram: IndependentHistogram = serde_json::from_value(
        data["observables"]["histograms"]["h_002"]["statistics_payload"]["value"].clone(),
    )
    .unwrap();
    let integral = histogram.rebin_at(&[0, 4]).unwrap().bin(0).unwrap();
    assert!((integral.mean.unwrap() - 1.).abs() < 1e-12);
    assert!((integral.error.unwrap() - 5.0_f64.sqrt()).abs() < 1e-12);
    // Inactive child replacement retains its represented source as a third slot.
    store
        .save_sampler_checkpoint(a, &checkpoint(ta, &[1., 3.]), None)
        .await
        .unwrap();
    publish(&store, a, ta, &[1., 3., 5.]).await;
    get().await;
    publish(&store, a, ta, &[2., 4., 6., 8.]).await;
    assert_eq!(
        publication_count(&pool, a).await,
        3,
        "checkpoint, campaign source, latest"
    );
    let retained: Vec<String> = sqlx::query_scalar("SELECT persisted_observable->>'id' FROM persisted_observable_snapshots WHERE run_id=$1 ORDER BY id")
        .bind(a).fetch_all(&pool).await.unwrap();
    assert_eq!(retained.len(), 3);
    // An invalidated old conversion must be gated before decoding its binary body.
    sqlx::query(
        "UPDATE campaign_observable_baselines SET valid=true,format_version=1,payload=$2 WHERE task_id=$1",
    )
    .bind(parent_task)
    .bind(&b"retired encoding"[..])
    .execute(&pool)
    .await
    .unwrap();
    get().await;
    let version: i32 = sqlx::query_scalar(
        "SELECT format_version FROM campaign_observable_baselines WHERE task_id=$1 AND valid",
    )
    .bind(parent_task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(version, 3);
    assert_eq!(
        publication_count(&pool, a).await,
        2,
        "parent replacement releases its old child source"
    );
    let previous_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_publications WHERE id=$1)")
            .bind(retained[1].parse::<i64>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!previous_exists);
    let derived: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_publications WHERE run_id=$1 AND purpose='derived'",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        derived, 1,
        "parent retains only its latest complete derived result"
    );
    let node = format!("observable-sampler-{a}");
    sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 hour',$2,'sampler_aggregator')")
        .bind(&node).bind(a).execute(&pool).await.unwrap();
    get().await;
    let pins: i64 =
        sqlx::query_scalar("SELECT count(*) FROM campaign_observable_sources WHERE task_id=$1")
            .bind(parent_task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pins, 1,
        "active child must not remain in the inactive baseline"
    );
    publish(&store, a, ta, &[2., 4., 6.]).await;
    let changed = get().await;
    assert_ne!(changed, first);
    let data = body(&pool, changed).await;
    let histogram: IndependentHistogram = serde_json::from_value(
        data["observables"]["histograms"]["h_002"]["statistics_payload"]["value"].clone(),
    )
    .unwrap();
    assert!((histogram.integral(0..4).unwrap().mean.unwrap() - 5.).abs() < 1e-12);
    sqlx::query("DELETE FROM nodes WHERE name=$1")
        .bind(node)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE run_tasks SET state='failed' WHERE id=$1")
        .bind(ta)
        .execute(&pool)
        .await
        .unwrap();
    get().await;
    let pins: i64 =
        sqlx::query_scalar("SELECT count(*) FROM campaign_observable_sources WHERE task_id=$1")
            .bind(parent_task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pins, 2, "failed child retains its last valid data");
    sqlx::query(
        "UPDATE campaign_resource_definitions SET coefficient=1 WHERE task_id=$1 AND label='a'",
    )
    .bind(parent_task)
    .execute(&pool)
    .await
    .unwrap();
    let data = body(&pool, get().await).await;
    let histogram: IndependentHistogram = serde_json::from_value(
        data["observables"]["histograms"]["h_002"]["statistics_payload"]["value"].clone(),
    )
    .unwrap();
    assert!((histogram.integral(0..4).unwrap().mean.unwrap() - 1.).abs() < 1e-12);
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
    let data = body(&pool, get().await).await;
    assert_eq!(data["observables"]["coverage"]["partial"], true);
    let scientific: i64 =
        sqlx::query_scalar("SELECT count(*) FROM persisted_observable_snapshots WHERE run_id=$1")
            .bind(parent)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        scientific, 0,
        "dashboard reductions are derived resources, not scientific snapshots"
    );
    for run in [a, parent] {
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(run)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn incompatible_campaign_catalog_keeps_the_explanation_visible() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (parent, task) = run(&pool, "incompatible-observables").await;
    sqlx::query("UPDATE run_tasks SET task='{\"kind\":\"integration_campaign\",\"stop_condition\":{\"max_total_samples\":100}}' WHERE id=$1").bind(task).execute(&pool).await.unwrap();
    sqlx::query("UPDATE campaign_resource_settings SET defined_children=2 WHERE task_id=$1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    for (index, bins) in [4, 8].into_iter().enumerate() {
        let label = format!("child-{index}");
        let (child, ct) = run(&pool, &label).await;
        sqlx::query("UPDATE runs SET parent_run_id=$1,parent_task_id=$2,spawn_kind='integration_campaign',spawn_label=$3 WHERE id=$4").bind(parent).bind(task).bind(&label).bind(child).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO campaign_resource_definitions(task_id,label,coefficient) VALUES($1,$2,1)",
        )
        .bind(task)
        .bind(label)
        .execute(&pool)
        .await
        .unwrap();
        store
            .publish_aggregation(
                child,
                ct,
                AggregationPublication {
                    current: observable_state(&[1., 3.], bins).to_json().unwrap(),
                    output: None,
                    publish_current: true,
                },
                0,
                0.,
            )
            .await
            .unwrap();
    }
    let panel = observables::task_panels(&pool, parent, task, &json!({}), "")
        .await
        .unwrap()
        .unwrap();
    let payload = &panel["updates"][0]["panel"]["payload"];
    assert!(payload["histogram_catalog"].as_object().unwrap().is_empty());
    assert_eq!(
        payload["omitted_incompatible_histograms"],
        json!(["h_002", "h_010"])
    );
    assert!(
        panel["available_sections"]
            .as_array()
            .unwrap()
            .contains(&json!("observables"))
    );
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

fn checkpoint(task: i64, values: &[f64]) -> crate::core::SamplerAggregatorCheckpoint {
    crate::core::SamplerAggregatorCheckpoint {
        performance_generation: 0,
        format_version: crate::compatibility::MODEL_VERSION,
        completed_samples: values.len() as i64,
        task_id: task,
        output_snapshot_id: None,
        batches_completed: 0,
        sampler_snapshot: crate::SavedSampler {
            version: crate::compatibility::MODEL_VERSION,
            config: crate::SamplingConfig {
                stratification: None,
                sampler: crate::SamplerConfig::NaiveMonteCarlo {
                    params: Default::default(),
                },
                materializer: None,
                transforms: None,
            },
            state: json!({"seed": 1}),
        },
        observable_state: samples(values),
        runtime_state: crate::core::checkpoint::SamplerProgress {
            produced_samples_total: values.len() as i64,
            ..Default::default()
        },
        queue: crate::core::SamplerQueueCheckpoint {
            last_produced_batch_id: Some(0),
            ..Default::default()
        },
    }
}

async fn publication_count(pool: &PgPool, run: i32) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE run_id=$1")
        .bind(run)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn retention_bounds_results_preserves_history_and_committed_recovery() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (run, task) = run(&pool, "bounded-publications").await;
    publish(&store, run, task, &[1., 3.]).await;
    store
        .save_sampler_checkpoint(run, &checkpoint(task, &[1., 3.]), None)
        .await
        .unwrap();
    assert_eq!(
        publication_count(&pool, run).await,
        1,
        "latest and checkpoint share exact data"
    );
    for n in 3..=18 {
        publish(&store, run, task, &vec![n as f64; n]).await;
        assert_eq!(
            publication_count(&pool, run).await,
            2,
            "only latest and checkpoint survive"
        );
    }
    let history = store.plot_history(run, task, None, 256).await.unwrap();
    assert_eq!(
        AccumulatorState::from_json(&history.snapshots.first().unwrap().persisted_output)
            .unwrap()
            .sample_count(),
        18,
        "latest actual cumulative estimate survives time coarsening"
    );
    let latest = store.load_current_accumulator(run).await.unwrap().unwrap();
    assert_eq!(
        AccumulatorState::from_json(&latest).unwrap().sample_count(),
        18
    );
    let saved = store.load_sampler_checkpoint(run).await.unwrap().unwrap();
    assert_eq!(saved.observable_state.sample_count(), 2);

    // A failed transaction cannot release the old checkpoint or advance latest.
    let mut tx = pool.begin().await.unwrap();
    let newer = crate::stores::publications::write(
        &mut tx,
        run,
        task,
        samples(&[8.; 20]).to_json().unwrap(),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE runs SET current_observable=$2 WHERE id=$1")
        .bind(run)
        .bind(newer)
        .execute(&mut *tx)
        .await
        .unwrap();
    crate::stores::publications::collect(&mut tx, run)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(publication_count(&pool, run).await, 2);
    assert_eq!(
        store.load_current_accumulator(run).await.unwrap().unwrap(),
        latest
    );

    store.restore_sampler_checkpoint(run, &saved).await.unwrap();
    assert_eq!(publication_count(&pool, run).await, 1);
    let history = store
        .plot_history(run, task, Some(history.head), 256)
        .await
        .unwrap();
    assert!(history.reset);
    assert_eq!(
        history.snapshots.len(),
        1,
        "rollback removes only speculative plot points"
    );
    assert_eq!(
        store.load_current_accumulator(run).await.unwrap().unwrap(),
        saved.observable_state.to_json().unwrap()
    );

    publish(&store, run, task, &[2., 4., 6.]).await;
    let mut next = checkpoint(task, &[2., 4., 6.]);
    next.performance_generation = 1;
    let stage = crate::core::RunStageSnapshot {
        id: None,
        run_id: run,
        task_id: Some(task),
        name: "sample".into(),
        sequence_nr: Some(0),
        queue_empty: true,
        sampler_snapshot: Some(next.sampler_snapshot.clone()),
        observable_state: Some(next.observable_state.clone()),
        evaluator: None,
        batch_transforms: vec![],
    };
    store
        .save_sampler_checkpoint(run, &next, Some(&stage))
        .await
        .unwrap();
    assert_eq!(
        publication_count(&pool, run).await,
        1,
        "handoff and checkpoint share latest"
    );
    publish(&store, run, task, &[3., 5., 7., 9.]).await;
    let mut periodic = checkpoint(task, &[3., 5., 7., 9.]);
    periodic.performance_generation = 1;
    store
        .save_sampler_checkpoint(run, &periodic, None)
        .await
        .unwrap();
    assert_eq!(
        publication_count(&pool, run).await,
        1,
        "resuming a paused task does not pin an obsolete handoff accumulator"
    );
    let stages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM run_stage_snapshots WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stages, 1);
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn reader_snapshot_survives_collection_and_child_refresh_does_not_retain_history() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (run, task) = run(&pool, "publication-reader").await;
    publish(&store, run, task, &[1., 3.]).await;
    let mut reader = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *reader)
        .await
        .unwrap();
    let old: i64 =
        sqlx::query_scalar("SELECT (current_observable->>'id')::bigint FROM runs WHERE id=$1")
            .bind(run)
            .fetch_one(&mut *reader)
            .await
            .unwrap();
    publish(&store, run, task, &[2., 4., 6.]).await;
    assert_eq!(publication_count(&pool, run).await, 1);
    let visible: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_publications WHERE id=$1)")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!visible, "unreferenced source is released immediately");
    let bundle = observables::selected_bundle(&mut reader, old, "h_002")
        .await
        .unwrap();
    assert_eq!(
        bundle["histograms"]["h_002"]["sample_count"], 2,
        "in-flight request has a consistent database snapshot"
    );
    reader.commit().await.unwrap();
    let next = observables::task_panels(&pool, run, task, &json!({}), "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next["updates"][0]["panel"]["payload"]["histograms"]["h_002"]["sample_count"],
        3
    );
    assert_eq!(
        publication_count(&pool, run).await,
        1,
        "refreshing the child creates no scientific publication"
    );
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn campaign_reads_race_with_child_publication_without_losing_pinned_sources() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (parent, task) = run(&pool, "retention-race-parent").await;
    sqlx::query("UPDATE run_tasks SET task='{\"kind\":\"integration_campaign\",\"stop_condition\":{\"max_total_samples\":1000}}' WHERE id=$1")
        .bind(task).execute(&pool).await.unwrap();
    let (child, ct) = run(&pool, "retention-race-child").await;
    sqlx::query(
        "INSERT INTO campaign_resource_definitions(task_id,label,coefficient) VALUES($1,'a',-2)",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label='a' WHERE id=$1")
        .bind(child).bind(parent).bind(task).execute(&pool).await.unwrap();
    sqlx::query("UPDATE campaign_resource_settings SET defined_children=1 WHERE task_id=$1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    publish(&store, child, ct, &[1., 3.]).await;
    let writer = async {
        for n in 3..=24 {
            publish(&store, child, ct, &vec![n as f64; n]).await;
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        }
    };
    let reader = async {
        for _ in 0..24 {
            let panels = observables::task_panels(&pool, parent, task, &json!({}), "")
                .await
                .unwrap()
                .unwrap();
            assert!(
                panels["updates"][0]["panel"]["payload"]["histograms"]["h_002"]["sample_count"]
                    .as_u64()
                    .unwrap()
                    >= 2
            );
        }
    };
    tokio::join!(writer, reader);
    let id = crate::stores::campaign_resources::observables::latest(&pool, parent, task)
        .await
        .unwrap()
        .unwrap();
    let result = body(&pool, id).await;
    let h: IndependentHistogram = serde_json::from_value(
        result["observables"]["histograms"]["h_002"]["statistics_payload"]["value"].clone(),
    )
    .unwrap();
    assert_eq!(h.integral(0..4).unwrap().mean.unwrap(), -48.);
    assert_eq!(publication_count(&pool, child).await, 1);
    assert_eq!(publication_count(&pool, parent).await, 1);
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires isolated fresh PostgreSQL schema"]
async fn selected_bin_preserves_centered_error_and_hides_scientific_storage() {
    let pool = pool().await;
    let store = PgStore::new(pool.clone());
    let (run, task) = run(&pool, "centered-display").await;
    let scientific = observable_state(&[1e8, 1e8 + 1.], 1).to_json().unwrap();
    store
        .publish_aggregation(
            run,
            task,
            AggregationPublication {
                current: scientific,
                output: None,
                publish_current: true,
            },
            0,
            1.,
        )
        .await
        .unwrap();
    let view = observables::task_panels(&pool, run, task, &json!({}), "")
        .await
        .unwrap()
        .unwrap();
    let histogram = &view["updates"][0]["panel"]["payload"]["histograms"]["h_002"];
    assert_eq!(histogram["bins"][0]["value"], 1e8 + 0.5);
    assert_eq!(histogram["bins"][0]["error"], 0.5);
    assert!(histogram["bins"][0].get("centered").is_none());
    assert!(histogram["underflow_bin"].get("centered").is_none());
    let restored = store.load_current_accumulator(run).await.unwrap().unwrap();
    let raw = AccumulatorState::from_json(&restored)
        .unwrap()
        .gammaloop()
        .unwrap()
        .snapshot_bundle()
        .unwrap();
    assert_eq!(raw.histograms["h_002"].variance(0).unwrap(), 0.25);
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
}
