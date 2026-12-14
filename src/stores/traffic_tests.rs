//! Focused real PostgreSQL transport and recovery tests. No physics state needed.
#![cfg(feature = "symbolica")]
use crate::evaluation::EvaluatorBatch;
use crate::{PgStore, core::*, database_traffic::*, evaluation::accumulator_payload};
use serde_json::{Value, json};
use std::sync::Arc;

#[tokio::test]
#[cfg(feature = "symbolica")]
#[ignore = "requires isolated migrated PostgreSQL database"]
async fn encoded_traffic_retries_caches_and_recovery_are_accounted() {
    let pool = sqlx::PgPool::connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let name = format!("traffic-{}", uuid::Uuid::new_v4());
    let run: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,point_spec,integration_params) VALUES($1,$2,'{}') RETURNING id",
    )
    .bind(&name)
    .bind(json!(crate::Domain::continuous(1)))
    .fetch_one(&pool)
    .await
    .unwrap();
    let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,'{\"kind\":\"sample\",\"stop_condition\":{\"max_samples\":100}}','name=\"sample\"','active') RETURNING id").bind(run).fetch_one(&pool).await.unwrap();
    let ids = vec![task * 1000, task * 1000 + 1];
    let claim_a = format!("traffic-claim-a-{task}");
    let claim_b = format!("traffic-claim-b-{task}");
    sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 hour',$2,'evaluator')").bind(&name).bind(run).execute(&pool).await.unwrap();
    let am = Meter::default();
    let em = Meter::default();
    let a = PgStore::new(pool.clone()).with_traffic(am.clone());
    let e = PgStore::new(pool.clone()).with_traffic(em.clone());

    let fixture = json!({"unicode":"α β","nested":[1,2,{"v":"escaped\nvalue"}]});
    let expected: String = sqlx::query_scalar("SELECT $1::jsonb::text")
        .bind(&fixture)
        .fetch_one(&pool)
        .await
        .unwrap();
    let before = am.snapshot(task).categories[DEFINITIONS];
    am.scope(Some(task), DEFINITIONS, async {
        let echoed: JsonPayload<Value> = sqlx::query_scalar("SELECT $1::jsonb")
            .bind(config(&fixture))
            .fetch_one(read(&pool))
            .await
            .unwrap();
        assert_eq!(echoed.0, fixture);
    })
    .await;
    let after = am.snapshot(task).categories[DEFINITIONS];
    assert_eq!(
        after.sent - before.sent,
        serde_json::to_vec(&fixture).unwrap().len() as u64
    );
    assert_eq!(after.received - before.received, expected.len() as u64);
    let config_received = after.received;
    let batch = crate::Batch::new(vec![
        crate::Point::new(vec![0.2], vec![], 2.),
        crate::Point::new(vec![0.7], vec![], 3.),
    ]);
    let input =
        crate::LatentBatch::from_batch(&batch).for_evaluation(crate::AccumulatorConfig::Gammaloop);
    let input_size = input.to_bytes().unwrap().len() as u64;
    a.insert_batches(run, task, true, &ids, &[input.clone(), input])
        .await
        .unwrap();
    assert_eq!(am.snapshot(task).categories[INPUTS].sent, 2 * input_size);
    assert_eq!(em.snapshot(task).categories[INPUTS].sent, 0);
    e.claim_batch(run, &name, &claim_a).await.unwrap().unwrap();
    e.claim_batch(run, &name, &claim_a).await.unwrap().unwrap();
    assert_eq!(
        em.snapshot(task).categories[INPUTS].received,
        2 * input_size
    );
    let cfg:crate::EvaluatorConfig=serde_json::from_value(json!({"kind":"unit","continuous_dims":1,"observables":{"histograms":2,"bins":8,"filled_bins_per_sample":2}})).unwrap();
    let mut evaluator = cfg.build().unwrap();
    let result = Arc::new(
        evaluator
            .eval_batch(
                &batch,
                &crate::AccumulatorConfig::Gammaloop,
                crate::EvalBatchOptions {
                    require_training_values: true,
                    stratification: None,
                },
            )
            .unwrap(),
    );
    let encoded = accumulator_payload::encode_for_queue(&result.accumulator).unwrap();
    let result_size =
        (encoded.bytes.len() + result.feedback_to_bytes().unwrap().unwrap().len()) as u64;
    let definition_size = encoded.schema.as_ref().unwrap().bytes.len() as u64;
    // Fail after binding/sending the scientific payload; transaction rollback must
    // neither erase resource usage nor register an uncommitted definition cache hit.
    sqlx::query(&format!("CREATE FUNCTION traffic_fail_{task}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.batch_id={} THEN RAISE EXCEPTION 'traffic retry'; END IF; RETURN NEW; END $$",ids[0])).execute(&pool).await.unwrap();
    sqlx::query(&format!("CREATE TRIGGER traffic_fail_{task} BEFORE INSERT ON batch_results FOR EACH ROW EXECUTE FUNCTION traffic_fail_{task}()" )).execute(&pool).await.unwrap();
    let first = SubmitAttempt {
        task_id: Some(task),
        retry: false,
    };
    let retry = SubmitAttempt {
        task_id: Some(task),
        retry: true,
    };
    assert!(
        e.submit_shared_batch_results(ids[0], &name, &claim_a, result.clone(), 1., first)
            .await
            .is_err()
    );
    sqlx::raw_sql(&format!(
        "DROP TRIGGER traffic_fail_{task} ON batch_results; DROP FUNCTION traffic_fail_{task}()"
    ))
    .execute(&pool)
    .await
    .unwrap();
    // The retry finds the claim still open and sends the result again.
    e.submit_shared_batch_results(ids[0], &name, &claim_a, result.clone(), 1., retry)
        .await
        .unwrap();
    let sent = em.snapshot(task);
    assert_eq!(sent.categories[RESULTS].sent, 2 * result_size);
    assert_eq!(sent.categories[DEFINITIONS].sent, 2 * definition_size);
    // One statement per attempt: the definition rides with the result.
    assert_eq!(sent.categories[RESULTS].writes, 2);
    assert_eq!(sent.categories[DEFINITIONS].writes, 0);
    e.submit_shared_batch_results(ids[0], &name, &claim_a, result.clone(), 1., retry)
        .await
        .unwrap();
    // An acknowledgement retry only reads, and keeps the first accepted result.
    let retried = em.snapshot(task);
    assert_eq!(
        retried.categories[RESULTS].sent,
        sent.categories[RESULTS].sent
    );
    assert_eq!(retried.categories[RESULTS].writes, 2);
    assert!(retried.categories[RESULTS].reads > sent.categories[RESULTS].reads);
    assert_eq!(
        retried.categories[DEFINITIONS].sent,
        sent.categories[DEFINITIONS].sent
    );
    e.claim_batch(run, &name, &claim_b).await.unwrap().unwrap();
    e.submit_shared_batch_results(ids[1], &name, &claim_b, result.clone(), 1., first)
        .await
        .unwrap();
    assert_eq!(
        em.snapshot(task).categories[DEFINITIONS].sent,
        2 * definition_size
    );
    a.fetch_completed_batches(run, task, 10, true, None)
        .await
        .unwrap();
    let first = am.snapshot(task);
    assert_eq!(first.categories[RESULTS].received, 2 * result_size);
    assert_eq!(
        first.categories[DEFINITIONS].received,
        definition_size + config_received
    );
    a.fetch_completed_window(run, task, 10, None, ids[1] + 1, &[])
        .await
        .unwrap();
    let second = am.snapshot(task);
    assert_eq!(second.categories[RESULTS].received, 4 * result_size);
    assert_eq!(
        second.categories[DEFINITIONS].received,
        definition_size + config_received
    );
    assert_eq!(
        second.categories[DEFINITIONS].reads,
        first.categories[DEFINITIONS].reads
    );
    a.fetch_completed_window(run, task, 10, None, ids[1] + 1, &ids)
        .await
        .unwrap();
    assert_eq!(
        am.snapshot(task).categories[RESULTS].received,
        4 * result_size
    );
    assert_eq!(
        am.snapshot(task).categories[RESULTS].reads,
        second.categories[RESULTS].reads + 1,
        "cached payloads still require one queue status query"
    );
    let checkpoint = SamplerAggregatorCheckpoint {
        format_version: crate::compatibility::MODEL_VERSION,
        performance_generation: 0,
        completed_samples: 2,
        task_id: task,
        output_snapshot_id: None,
        batches_completed: 0,
        sampler_snapshot: crate::sampling::SavedSampler {
            version: crate::compatibility::MODEL_VERSION,
            config: crate::SamplingConfig {
                sampler: crate::SamplerConfig::NaiveMonteCarlo {
                    params: Default::default(),
                },
                stratification: None,
                materializer: None,
                transforms: None,
            },
            state: json!({"seed":1}),
        },
        observable_state: result.accumulator.clone(),
        runtime_state: Default::default(),
        queue: Default::default(),
    };
    a.save_sampler_checkpoint(run, &checkpoint, None)
        .await
        .unwrap();
    assert!(am.snapshot(task).categories[PUBLICATIONS].sent > 0);
    a.load_sampler_checkpoint(run).await.unwrap().unwrap();
    let received = am.snapshot(task).categories[PUBLICATIONS].received;
    a.load_sampler_checkpoint(run).await.unwrap().unwrap();
    assert!(am.snapshot(task).categories[PUBLICATIONS].received > received);
    e.load_run_task(task).await.unwrap().unwrap();
    assert!(em.snapshot(task).categories[DEFINITIONS].received > 0);
    // Same pool, a different worker/assignment: independent counters and epoch.
    let restarted = Meter::default();
    let other = PgStore::new(pool.clone()).with_traffic(restarted.clone());
    other
        .fetch_completed_batches(run, task, 10, true, None)
        .await
        .unwrap();
    assert_ne!(restarted.snapshot(task).epoch, am.snapshot(task).epoch);
    assert_eq!(
        restarted.snapshot(task).categories[RESULTS].received,
        2 * result_size
    );
    // Persist accepted reports and duplicate them; recovery keeps usage.
    let at = chrono::Utc::now() + chrono::Duration::seconds(1);
    let report = |sequence, traffic: Report| WorkerPerformanceSnapshot {
        run_id: run,
        node_name: name.clone(),
        rss_bytes: None,
        metrics: json!({"epoch":"worker-a","node_uuid":name,"task_id":task.to_string(),"task_generation":0,"report_sequence":sequence,"epoch_started_at":traffic.started_at,"progress_baseline":0,"samples_evaluated":2,"busy":{"elapsed_seconds":1.,"compute_seconds":0.,"io_seconds":0.},"database_traffic":traffic}),
    };
    let before = report(1, em.snapshot(task));
    super::performance::record_at(&pool, "evaluator", &before, Some(at))
        .await
        .unwrap();
    em.scope(Some(task), INPUTS, async { bytes(false, INPUTS, 99) })
        .await;
    let after = report(2, em.snapshot(task));
    // A worker's own report publication is metered as telemetry: one statement.
    let telemetry = crate::database_traffic::Meter::default();
    telemetry
        .scope(
            Some(task),
            crate::database_traffic::TELEMETRY,
            super::performance::record_at(
                &pool,
                "evaluator",
                &after,
                Some(at + chrono::Duration::seconds(2)),
            ),
        )
        .await
        .unwrap();
    let published = telemetry.snapshot(task).categories[crate::database_traffic::TELEMETRY];
    assert!(
        published.sent > 1000 && published.received > 10,
        "{published:?}"
    );
    assert_eq!((published.writes, published.reads), (1, 0), "{published:?}");
    super::performance::record_at(
        &pool,
        "evaluator",
        &after,
        Some(at + chrono::Duration::seconds(3)),
    )
    .await
    .unwrap();
    let load = || async {
        let v: Vec<f64> = sqlx::query_scalar(
            "SELECT total FROM task_performance_workers WHERE task_id=$1 AND role='evaluator'",
        )
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
        crate::performance::series::traffic(&v).categories
    };
    let usage = load().await;
    assert_eq!(
        usage[INPUTS][0],
        em.snapshot(task).categories[INPUTS].sent as f64
    );
    let mut tx = pool.begin().await.unwrap();
    for _ in 0..2 {
        super::performance::restore(&mut tx, task).await.unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(load().await, usage, "recovery keeps recorded usage");
    // The next generation starts a new interval, but the same meter epoch
    // continues from the stored report: usage is never counted twice.
    let mut resumed = report(1, em.snapshot(task));
    resumed.metrics["epoch"] = json!("worker-resumed");
    resumed.metrics["task_generation"] = json!(2);
    resumed.metrics["epoch_started_at"] = json!(at + chrono::Duration::seconds(3));
    resumed.metrics["samples_evaluated"] = json!(0);
    super::performance::record_at(
        &pool,
        "evaluator",
        &resumed,
        Some(at + chrono::Duration::seconds(4)),
    )
    .await
    .unwrap();
    assert_eq!(load().await, usage);
    let generation: i64 =
        sqlx::query_scalar("SELECT generation FROM task_performance_workers WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(generation, 2);

    let other_run: i32 =
        sqlx::query_scalar("INSERT INTO runs(name,point_spec) VALUES($1,'{}') RETURNING id")
            .bind(format!("{name}-other"))
            .fetch_one(&pool)
            .await
            .unwrap();

    let other_task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'consumer',0,'{\"kind\":\"sample\",\"stop_condition\":{\"max_samples\":10}}','','pending') RETURNING id").bind(other_run).fetch_one(&pool).await.unwrap();
    let consumer_meter = Meter::default();
    let consumer = PgStore::new(pool.clone()).with_traffic(consumer_meter.clone());
    consumer.select_database_task(other_task);
    consumer.load_run_task(task).await.unwrap();
    assert!(consumer_meter.snapshot(other_task).categories[DEFINITIONS].received > 0);
    assert_eq!(
        consumer_meter.snapshot(task).categories[DEFINITIONS].received,
        0,
        "source configuration bytes belong to the consuming task"
    );
    sqlx::query("UPDATE nodes SET active_run_id=$1 WHERE name=$2")
        .bind(other_run)
        .bind(&name)
        .execute(&pool)
        .await
        .unwrap();
    let mut late = resumed.clone();
    late.metrics["report_sequence"] = json!(2);
    late.metrics["database_traffic"]["categories"][INPUTS]["sent"] = json!(1_000_000);
    super::performance::record_at(
        &pool,
        "evaluator",
        &late,
        Some(at + chrono::Duration::seconds(5)),
    )
    .await
    .unwrap();
    assert_eq!(
        load().await,
        usage,
        "reassigned worker must not update the old task"
    );
    let new_uuid = format!("{name}-restarted");
    sqlx::query("UPDATE nodes SET active_run_id=$1,uuid=$2 WHERE name=$3")
        .bind(run)
        .bind(&new_uuid)
        .bind(&name)
        .execute(&pool)
        .await
        .unwrap();
    let mut fresh = restarted.snapshot(task);
    fresh.started_at = at + chrono::Duration::seconds(6);
    let mut restarted_report = resumed.clone();
    restarted_report.metrics["epoch"] = json!("worker-restarted");
    restarted_report.metrics["node_uuid"] = json!(new_uuid);
    restarted_report.metrics["epoch_started_at"] = json!(fresh.started_at);
    restarted_report.metrics["database_traffic"] = json!(fresh);
    super::performance::record_at(
        &pool,
        "evaluator",
        &restarted_report,
        Some(at + chrono::Duration::seconds(7)),
    )
    .await
    .unwrap();
    let stable = load().await;
    assert_eq!(
        stable[RESULTS][1] - usage[RESULTS][1],
        (2 * result_size) as f64
    );
    for (metrics, seconds) in [(&resumed, 8), (&restarted_report, 9)] {
        super::performance::record_at(
            &pool,
            "evaluator",
            metrics,
            Some(at + chrono::Duration::seconds(seconds)),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        load().await,
        stable,
        "retired identity and duplicate report must not change resource usage"
    );

    // Long gaps keep this short: ~1500 s of history crosses the 600-bin cap of
    // 2 s bins once, so the totals must survive one pairwise merge.
    for i in 2..=61 {
        let mut sample = restarted_report.clone();
        sample.metrics["report_sequence"] = json!(i);
        sample.metrics["database_traffic"]["categories"][INPUTS]["received"] = json!(i * 100);
        super::performance::record_at(
            &pool,
            "evaluator",
            &sample,
            Some(at + chrono::Duration::seconds(7 + i * 25)),
        )
        .await
        .unwrap();
    }
    let total = load().await[INPUTS][1];
    let counts: Vec<(String, i64, Vec<f64>)> = sqlx::query_as(
        "SELECT tier,count(*),perf_sum(v) FROM (SELECT 'bins' AS tier,v FROM task_performance_bins WHERE task_id=$1 UNION ALL SELECT 'recent',v FROM task_performance_recent WHERE task_id=$1) x GROUP BY tier ORDER BY tier",
    )
    .bind(task)
    .fetch_all(&pool)
    .await
    .unwrap();
    let binned = crate::performance::series::traffic(&counts[0].2).categories[INPUTS][1];
    assert!(
        (binned - total).abs() <= 1e-6 * total,
        "history bins must carry all database usage: {binned} vs {total}"
    );
    let publications: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    let level: i32 =
        sqlx::query_scalar("SELECT level FROM task_performance_series WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        level >= 1 && counts[0].1 <= 600 && counts[1].1 <= 152 && publications <= 2,
        "level={level}, bins={counts:?}, publications={publications}"
    );
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(other_run)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM nodes WHERE name=$1")
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
}
