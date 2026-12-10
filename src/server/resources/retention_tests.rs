//! Retention checks against the real HTTP router and the native unit evaluator.
//! Each test makes and removes its own runs in an isolated database.
use crate::core::{AggregationPublication, AggregationStore, SamplerAggregatorCheckpoint};
use crate::evaluation::{
    AccumulatorState, Batch, EvalBatchOptions, Evaluator, EvaluatorBatch, Point,
};
use crate::{AccumulatorConfig, PgStore};
use serde_json::{Value, json};

async fn store() -> PgStore {
    let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    PgStore::new(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .unwrap(),
    )
}

/// The dashboard router on an ephemeral local port, stopped on drop.
struct Server {
    base: String,
    handle: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}
impl Server {
    async fn start(store: &PgStore) -> Self {
        let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("runtime.toml");
        std::fs::write(
            &cfg,
            format!(
                "[database]\nurl={url:?}\n[resources]\nroots=[{:?}]\n",
                dir.path().display().to_string()
            ),
        )
        .unwrap();
        let runtime =
            crate::runtime_context::RuntimeContext::load(&cfg, Default::default()).unwrap();
        let config: crate::server::ServerConfig = toml::from_str("").unwrap();
        let state = crate::server::AppState {
            instance: None,
            store: store.clone(),
            auth: None,
            server_name: "retention-tests".into(),
            origins: crate::server::origins::BrowserOrigins::new(&config).unwrap(),
            secure_cookie: false,
            allow_local_node_spawn: false,
            api_bind: "127.0.0.1:0".into(),
            server_config_path: cfg,
            run_templates_dir: dir.path().into(),
            task_templates_dir: dir.path().into(),
            node_templates_dir: dir.path().into(),
            runtime,
            run_removals: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            axum::serve(listener, crate::server::routes::build_app(state))
                .await
                .unwrap()
        });
        Self {
            base,
            handle,
            _dir: dir,
        }
    }
    async fn post(&self, path: &str, body: Value) -> (reqwest::StatusCode, String) {
        let response = reqwest::Client::new()
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status(), response.text().await.unwrap())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// One run with an active sample task, evaluated by the native unit evaluator.
struct Fixture {
    run: i32,
    task: i64,
    config: AccumulatorConfig,
    evaluator: Box<dyn Evaluator>,
    state: AccumulatorState,
    dimensions: usize,
}
impl Fixture {
    async fn new(store: &PgStore, name: &str, dimensions: usize, observables: bool) -> Self {
        let config = if observables {
            AccumulatorConfig::Gammaloop
        } else {
            AccumulatorConfig::scalar()
        };
        let eval: crate::EvaluatorConfig = serde_json::from_value(json!({"kind":"unit","continuous_dims":dimensions,"value_coordinate":0,
            "observables": observables.then(|| json!({"histograms":3,"bins":32,"filled_bins_per_sample":4,"vary_weights":true}))})).unwrap();
        let spec = json!({"kind":"sample","stop_condition":{"max_samples":1000000},"publish_result":true,"estimator":"pooled",
            "evaluator":{"config":eval},"accumulator":{"config":config},"sampler":{"config":{"kind":"naive_monte_carlo"}}});
        let mut params: Value = serde_json::to_value(
            toml::from_str::<toml::Value>(include_str!("../../config_defaults/run.toml")).unwrap(),
        )
        .unwrap();
        params["evaluator"] = json!(eval);
        let run: i32 = sqlx::query_scalar(
            "INSERT INTO runs(name,point_spec,integration_params) VALUES($1,$2,$3) RETURNING id",
        )
        .bind(format!("{name}-{}", uuid::Uuid::new_v4()))
        .bind(json!(crate::Domain::continuous(dimensions)))
        .bind(params)
        .fetch_one(store.pool())
        .await
        .unwrap();
        let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,$2,'','active') RETURNING id")
            .bind(run).bind(spec).fetch_one(store.pool()).await.unwrap();
        Self {
            run,
            task,
            state: AccumulatorState::from_config(&config),
            config,
            evaluator: eval.build().unwrap(),
            dimensions,
        }
    }
    /// Merge one native batch and publish it as the sampler would.
    async fn evaluate(&mut self, store: &PgStore, round: usize) {
        let batch = Batch::from_iter((0..64).map(|i| {
            Point::new(
                vec![((i + round) % 8) as f64 / 8. + 0.0625; self.dimensions],
                vec![],
                1.,
            )
        }));
        self.state
            .merge(
                self.evaluator
                    .eval_batch(&batch, &self.config, EvalBatchOptions::default())
                    .unwrap()
                    .accumulator,
            )
            .unwrap();
        store
            .publish_aggregation(
                self.run,
                self.task,
                AggregationPublication {
                    current: self.state.to_json().unwrap(),
                    output: None,
                    publish_current: true,
                },
                1,
                round as f64 * 2000.,
            )
            .await
            .unwrap();
    }
    /// Save a final checkpoint and complete the sample task.
    async fn finish(&self, store: &PgStore) {
        let cp = SamplerAggregatorCheckpoint {
            performance_generation: 0,
            format_version: crate::compatibility::MODEL_VERSION,
            completed_samples: self.state.sample_count(),
            task_id: self.task,
            output_snapshot_id: None,
            batches_completed: 0,
            sampler_snapshot: crate::SavedSampler {
                version: crate::compatibility::MODEL_VERSION,
                config: serde_json::from_value(json!({"kind":"naive_monte_carlo"})).unwrap(),
                state: json!({"seed":1}),
            },
            observable_state: self.state.clone(),
            runtime_state: crate::core::checkpoint::SamplerProgress {
                produced_samples_total: self.state.sample_count(),
                ..Default::default()
            },
            queue: crate::core::SamplerQueueCheckpoint {
                last_produced_batch_id: Some(0),
                ..Default::default()
            },
        };
        let stage = crate::core::RunStageSnapshot {
            id: None,
            run_id: self.run,
            task_id: Some(self.task),
            name: "sample".into(),
            sequence_nr: Some(0),
            queue_empty: true,
            sampler_snapshot: Some(cp.sampler_snapshot.clone()),
            observable_state: Some(self.state.clone()),
            evaluator: None,
            batch_transforms: vec![],
        };
        store
            .save_sampler_checkpoint(self.run, &cp, Some(&stage))
            .await
            .unwrap();
        sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
            .bind(self.task)
            .execute(store.pool())
            .await
            .unwrap();
    }
    async fn remove(&self, store: &PgStore) {
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(self.run)
            .execute(store.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL database"]
async fn raster_outputs_keep_no_history() {
    let store = store().await;
    let server = Server::start(&store).await;
    // Line and grid outputs are immutable snapshots: each new one replaces the
    // last, and none of them may enter scalar plot history.
    let mut visual = Fixture::new(&store, "retention-visual", 2, true).await;
    visual.evaluate(&store, 0).await;
    visual.finish(&store).await;
    sqlx::query("UPDATE runs SET current_observable=NULL WHERE id=$1")
        .bind(visual.run)
        .execute(store.pool())
        .await
        .unwrap();
    for (index, kind) in [
        "image",
        "plot_line",
        "pdf_adaptation_image",
        "pdf_adaptation_plot_line",
    ]
    .into_iter()
    .enumerate()
    {
        let geometry = if kind.contains("line") {
            json!({"offset":[0.,0.],"direction":[1.,0.],"linspace":{"start":0.,"stop":1.,"count":4}})
        } else {
            json!({"offset":[0.,0.],"u_vector":[1.,0.],"v_vector":[0.,1.],"u_linspace":{"start":0.,"stop":1.,"count":2},"v_linspace":{"start":0.,"stop":1.,"count":2}})
        };
        let mut spec = json!({"kind":kind,"geometry":geometry});
        if !kind.starts_with("pdf_") {
            spec["accumulator"] = json!("vector");
        }
        let _: crate::RunTaskSpec = serde_json::from_value(spec.clone()).unwrap();
        let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state,nr_completed_samples,nr_produced_samples) VALUES($1,$2,$3,$4,'','active',4,4) RETURNING id")
            .bind(visual.run).bind(kind).bind(index as i32+1).bind(spec).fetch_one(store.pool()).await.unwrap();
        for generation in 0..3 {
            let batch = Batch::from_iter(
                (0..4).map(|i| Point::new(vec![(i + generation) as f64 / 8., 0.5], vec![], 1.)),
            );
            let output = visual
                .evaluator
                .eval_batch(
                    &batch,
                    &AccumulatorConfig::FullVector {
                        components: vec!["real".into(), "imag".into()],
                    },
                    EvalBatchOptions::default(),
                )
                .unwrap()
                .accumulator;
            let output = if kind.starts_with("pdf_") {
                let AccumulatorState::FullVector(values) = output else {
                    unreachable!()
                };
                json!(crate::sampling::PdfAdaptationImagePersistedOutput {
                    processed: 4,
                    integrand_values: values
                        .values_row_major
                        .chunks(2)
                        .map(|v| Some(v[0]))
                        .collect(),
                    pdf_values: vec![Some(1.); 4],
                    strata: None,
                    target_label: None,
                    projection: None,
                    reference: None,
                    pdf_steps: None
                })
            } else {
                output.to_json().unwrap()
            };
            store
                .persist_task_result_snapshot(visual.run, task, &output)
                .await
                .unwrap();
            // Reads in every phase must not add copies either.
            for phase in ["current", "history", "full"] {
                let (status, body) = server
                    .post(
                        &format!("/runs/{}/tasks/{task}/output", visual.run),
                        json!({"phase":phase}),
                    )
                    .await;
                assert!(status.is_success(), "{kind} {phase}: {status}: {body}");
            }
            let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM task_publications WHERE task_id=$1),(SELECT count(*) FROM task_plot_history WHERE task_id=$1)")
                .bind(task).fetch_one(store.pool()).await.unwrap();
            assert_eq!(counts, (1, 0), "{kind}: no historical raster copies");
        }
        sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
            .bind(task)
            .execute(store.pool())
            .await
            .unwrap();
    }
    visual.remove(&store).await;
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL database"]
async fn over_limit_publication_transaction_is_rejected() {
    let store = store().await;
    let mut fixture = Fixture::new(&store, "retention-overflow", 1, false).await;
    fixture.evaluate(&store, 0).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE task_id=$1")
        .bind(fixture.task)
        .fetch_one(store.pool())
        .await
        .unwrap();
    // A writer that skips collection must not get past the commit-time budget.
    let mut tx = store.pool().begin().await.unwrap();
    for i in 0..3 {
        let mut value = fixture.state.to_json().unwrap();
        value["test_generation"] = json!(i);
        crate::stores::publications::write(&mut tx, fixture.run, fixture.task, value)
            .await
            .unwrap();
    }
    let error = tx
        .commit()
        .await
        .expect_err("the database must reject a writer that skips collection");
    assert!(
        error
            .to_string()
            .contains("publication retention limit exceeded"),
        "{error}"
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE task_id=$1")
        .bind(fixture.task)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "the rejected transaction left nothing behind"
    );
    fixture.remove(&store).await;
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL database"]
async fn expired_publication_export_and_rebin_ask_for_refresh() {
    let store = store().await;
    let server = Server::start(&store).await;
    let mut fixture = Fixture::new(&store, "retention-expiry", 1, true).await;
    let current = "SELECT current_observable FROM runs WHERE id=$1";
    fixture.evaluate(&store, 0).await;
    let expired: Value = sqlx::query_scalar(current)
        .bind(fixture.run)
        .fetch_one(store.pool())
        .await
        .unwrap();
    for round in 1..=3 {
        fixture.evaluate(&store, round).await;
    }
    let kept: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_publications WHERE id=($1->>'id')::bigint)",
    )
    .bind(&expired)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(!kept, "newer publications must collect the first one");
    let latest: Value = sqlx::query_scalar(current)
        .bind(fixture.run)
        .fetch_one(store.pool())
        .await
        .unwrap();
    let requests = |source: &Value| {
        [
            (
                "/histogram-bundle/publication-export",
                json!({"run_id":fixture.run,"task_id":fixture.task.to_string(),"publication_id":source["id"],"format":"json"}),
            ),
            (
                "/histogram-bundle/rebin",
                json!({"factor":2,"histogram":{"kind":"source","version":1,"run_id":fixture.run,"task_id":fixture.task.to_string(),"publication_id":source["id"],"name":"synthetic_000000"}}),
            ),
        ]
    };
    // The same requests against the live publication succeed, so the 404 below
    // is about expiry and not about the request shape.
    for (route, request) in requests(&latest) {
        let (status, body) = server.post(route, request).await;
        assert!(status.is_success(), "{route}: {status}: {body}");
    }
    for (route, request) in requests(&expired) {
        let (status, body) = server.post(route, request).await;
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{route}: {body}");
        assert!(body.contains("refresh"), "{route}: {body}");
    }
    fixture.remove(&store).await;
}
