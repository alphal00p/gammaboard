//! Request/storage soak on the real HTTP router and native unit evaluator.
//! Run alone against a fresh isolated database. No production database is touched.
use crate::core::{AggregationPublication, AggregationStore, SamplerAggregatorCheckpoint};
use crate::evaluation::{
    AccumulatorState, Batch, EvalBatchOptions, Evaluator, EvaluatorBatch, Point,
};
use crate::{AccumulatorConfig, PgStore};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

fn integration_params() -> Value {
    let value: toml::Value =
        toml::from_str(include_str!("../../config_defaults/run.toml")).unwrap();
    serde_json::to_value(value).unwrap()
}
fn sampler_metrics() -> Value {
    json!({"engine_diagnostics":{},"queue_config":integration_params()["sampler_aggregator_runner_params"]["queue"],
        "target_pending_batches":null,"buffered_generated_samples":0,"pending_accumulator_batches":0,"checkpoint_state":"Ready",
        "produced_batches_total":0,"produced_samples_total":0,"ingested_batches_total":0,"ingested_samples_total":0,
        "completed_samples_total":0,"sampler_uptime_ms":0.,"completed_samples_per_second":4.,"eta_seconds":null,"batch_size_current":8,
        "active_evaluator_count":1,"avg_evaluator_rss_bytes":1024,"total_evaluator_rss_bytes":1024,"sampler":{},
        "queue":{"active_insert_tasks":0,"local_inflight_insert_batches":0,"local_ready_processed_batches":0,"prefetched_completed_batches":0,"rolling":{}}})
}

struct Fixture {
    run: i32,
    task: i64,
    name: String,
    config: AccumulatorConfig,
    evaluator: Box<dyn Evaluator>,
    state: AccumulatorState,
    child: bool,
    dimensions: usize,
    plan: Option<crate::core::StratificationPlan>,
}
impl Fixture {
    async fn new(pool: &sqlx::PgPool, name: &str, observables: bool) -> Self {
        let dimensions = if name.contains("visual") { 2 } else { 1 };
        let config = if observables {
            AccumulatorConfig::Gammaloop
        } else {
            AccumulatorConfig::scalar()
        };
        let eval: crate::EvaluatorConfig = serde_json::from_value(json!({"kind":"unit","continuous_dims":dimensions,"value_coordinate":0,
            "observables": observables.then(|| json!({"histograms":3,"bins":32,"filled_bins_per_sample":4,"vary_weights":true}))})).unwrap();
        let plan = name
            .contains("stratified")
            .then(|| crate::core::StratificationPlan {
                proposal_id: "retention-strata".into(),
                partition: crate::core::StratificationConfig::Voronoi {
                    domain: crate::Domain::strata(vec![2]),
                    centers: [(vec![0], vec![0.25, 0.]), (vec![1], vec![0.75, 0.])].into(),
                    scales: None,
                },
                probabilities: Some(vec![0.5, 0.5]),
                components: vec!["real".into(), "imag".into()],
            });
        let spec = json!({"kind":"sample","stop_condition":{"max_samples":1000000},"publish_result":true,"estimator":if plan.is_some(){"stratified"}else{"pooled"},
            "evaluator":{"config":eval},"accumulator":{"config":config},"sampler":{"config":{"kind":"naive_monte_carlo"}}});
        let run: i32 = sqlx::query_scalar(
            "INSERT INTO runs(name,point_spec,integration_params) VALUES($1,$2,$3) RETURNING id",
        )
        .bind(name)
        .bind(json!(crate::Domain::continuous(dimensions)))
        .bind({
            let mut params = integration_params();
            params["evaluator"] = json!(eval);
            params
        })
        .fetch_one(pool)
        .await
        .unwrap();
        let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'sample',0,$2,'','active') RETURNING id")
            .bind(run).bind(spec).fetch_one(pool).await.unwrap();
        for role in ["evaluator", "sampler_aggregator"] {
            if role == "sampler_aggregator" && name.starts_with("campaign") {
                continue;
            }
            let worker = format!("retention-{run}-{role}");
            sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 day',$2,$3)")
                .bind(&worker).bind(run).bind(role).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO run_telemetry_workers(run_id,worker_id) VALUES($1,$2)")
                .bind(run)
                .bind(worker)
                .execute(pool)
                .await
                .unwrap();
        }
        Self {
            run,
            task,
            name: name.into(),
            config: config.clone(),
            evaluator: eval.build().unwrap(),
            state: if let Some(plan) = &plan {
                AccumulatorState::Stratified(Box::new(
                    crate::evaluation::accumulator::StratifiedAccumulatorState::new(
                        plan.clone(),
                        config.clone(),
                    )
                    .unwrap(),
                ))
            } else {
                AccumulatorState::from_config(&config)
            },
            child: false,
            dimensions,
            plan,
        }
    }
    async fn evaluate(&mut self, store: &PgStore, round: usize) {
        let batch = Batch::from_iter((0..64).map(|i| {
            Point::new(
                vec![((i + round) % 8) as f64 / 8. + 0.0625; self.dimensions],
                vec![],
                1.,
            )
        }));
        let labels: Vec<usize> = batch
            .points()
            .iter()
            .map(|p| usize::from(p.continuous[0] >= 0.5))
            .collect();
        self.state
            .merge(
                self.evaluator
                    .eval_batch(
                        &batch,
                        &self.config,
                        EvalBatchOptions {
                            require_training_values: false,
                            stratification: self.plan.as_ref().map(|p| (p, labels.as_slice())),
                        },
                    )
                    .unwrap()
                    .accumulator,
            )
            .unwrap();
        sqlx::query("UPDATE retention_test_clock SET at=to_timestamp(1000+$2::double precision*2) WHERE run_id=$1")
            .bind(self.run)
            .bind(round as f64)
            .execute(store.pool())
            .await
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
        sqlx::query(
            "UPDATE run_tasks SET nr_completed_samples=$2,nr_produced_samples=$2 WHERE id=$1",
        )
        .bind(self.task)
        .bind(self.state.sample_count())
        .execute(store.pool())
        .await
        .unwrap();
    }
    async fn telemetry(&self, store: &PgStore, round: usize) {
        for role in ["evaluator", "sampler_aggregator"] {
            if self.child && role == "sampler_aggregator" {
                continue;
            }
            let worker = format!("retention-{}-{role}", self.run);
            let n = round as f64;
            let delta = json!({"epoch":self.task.to_string(),"node_uuid":worker,"task_id":self.task.to_string(),"task_generation":0,"report_sequence":round+1,
                "epoch_started_at":chrono::DateTime::from_timestamp(1000,0),"progress_baseline":0,
                "samples_evaluated":self.state.sample_count(),"completed_samples_total":self.state.sample_count(),"sampler_uptime_ms":n*2000.,
                "busy":{"elapsed_seconds":n*2.,"compute_seconds":n,"io_seconds":n*0.4},
                "cumulative":{"evaluate_seconds":n*0.8,"materialize_seconds":n*0.04,"fetch_wait_seconds":n*0.04,"submit_seconds":n*0.04,"submit_wait_seconds":n*0.04},
                "sampler":{"generate":{"count":round,"total":n*0.1}}});
            let mut metrics = if role == "evaluator" {
                json!(crate::core::EvaluatorPerformanceMetrics::default())
            } else {
                sampler_metrics()
            };
            metrics
                .as_object_mut()
                .unwrap()
                .extend(delta.as_object().unwrap().clone());
            if role == "evaluator" {
                let _: crate::core::EvaluatorPerformanceMetrics =
                    serde_json::from_value(metrics.clone()).unwrap();
            } else {
                let _: crate::core::SamplerPerformanceMetrics =
                    serde_json::from_value(metrics.clone()).unwrap();
            }
            crate::stores::performance::record_at(
                store.pool(),
                role,
                &crate::core::WorkerPerformanceSnapshot {
                    run_id: self.run,
                    node_name: worker,
                    metrics,
                    rss_bytes: Some(1024),
                },
                Some(chrono::DateTime::from_timestamp(1000 + round as i64 * 2, 0).unwrap()),
            )
            .await
            .unwrap();
        }
    }
    async fn checkpoint(&self, store: &PgStore, finished: bool) {
        let cp = SamplerAggregatorCheckpoint {
            performance_generation: sqlx::query_scalar(
                "SELECT performance_generation FROM run_tasks WHERE id=$1",
            )
            .bind(self.task)
            .fetch_one(store.pool())
            .await
            .unwrap(),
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
        let stage = finished.then(|| crate::core::RunStageSnapshot {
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
        });
        store
            .save_sampler_checkpoint(self.run, &cp, stage.as_ref())
            .await
            .unwrap();
        if finished {
            sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
                .bind(self.task)
                .execute(store.pool())
                .await
                .unwrap();
        }
    }
}

async fn publish_campaign(store: &PgStore, run: i32, task: i64) {
    let view = crate::stores::campaign_resources::results::view(store.pool(), run, task)
        .await
        .unwrap();
    let results = view
        .results
        .clone()
        .expect("native child estimates must combine");
    assert!(!results.is_empty());
    let snapshot = crate::core::DerivedResultSnapshot {
        sources: view
            .children
            .iter()
            .filter_map(|c| c.result_source.clone())
            .collect(),
        metrics: results.clone(),
        observables: None,
    };
    let mut snapshot = json!(snapshot);
    snapshot["sampling_statistics"] = json!(view.sampling_statistics);
    let id = store
        .persist_task_result_snapshot(run, task, &snapshot)
        .await
        .unwrap();
    let output = crate::core::IntegrationCampaignOutput {
        result_resource_revision: Some(view.revision),
        contributing_children: view.children.len(),
        applied_scheduling: Value::Null,
        completed_children: view
            .children
            .iter()
            .filter(|c| c.state == crate::core::RunTaskState::Completed)
            .count(),
        running_children: 0,
        total_children: view.children.len(),
        total_samples: view.children.iter().map(|c| c.work_samples).sum(),
        selected_child_run_ids: vec![],
        max_active_runs: 2,
        sampler_workers: 0,
        evaluator_workers: 2,
        worker_capacity: 2,
        draining: false,
        combined_measurement: Some(crate::core::TaskMeasurementOutput::Completed { results }),
        result_snapshot_id: Some(id.to_string()),
        children: view
            .children
            .iter()
            .map(|c| crate::core::IntegrationCampaignChildOutput {
                name: c.name.clone(),
                coefficient: c.coefficient,
                selected: false,
                score: None,
                absolute_results: c.absolute_results.clone(),
                child: crate::core::ControllerChildOutput {
                    child_run_id: Some(c.run_id),
                    status: c.state.into(),
                    result_source: c.result_source.clone(),
                    completed_samples_per_second: c.completed_samples_per_second,
                    measurement: c
                        .results
                        .clone()
                        .map(|results| crate::core::TaskMeasurementOutput::Completed { results }),
                    failure_reason: c.failure_reason.clone(),
                },
            })
            .collect(),
    };
    sqlx::query("UPDATE run_tasks SET controller_output=$2 WHERE id=$1")
        .bind(task)
        .bind(json!(output))
        .execute(store.pool())
        .await
        .unwrap();
}

#[derive(Default, serde::Serialize)]
struct Audit {
    requests: usize,
    timings_us: BTreeMap<String, Vec<u128>>,
    samples: Vec<Value>,
    errors: Vec<String>,
    history_cursors: BTreeMap<String, String>,
    history_resets: usize,
    expected_expirations: usize,
    maximum_history_points: i64,
}
impl Audit {
    async fn call(
        &mut self,
        client: &reqwest::Client,
        base: &str,
        path: &str,
        body: Option<Value>,
        label: &str,
    ) -> Value {
        let t = Instant::now();
        let req = if let Some(body) = body {
            client.post(format!("{base}/api{path}")).json(&body)
        } else {
            client.get(format!("{base}/api{path}"))
        };
        let response = req.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        self.requests += 1;
        self.timings_us
            .entry(label.into())
            .or_default()
            .push(t.elapsed().as_micros());
        if !status.is_success() {
            self.errors.push(format!("{path}: {status}: {text}"));
        }
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }
    async fn inspect(
        &mut self,
        pool: &sqlx::PgPool,
        fixtures: &[Fixture],
        parent: i32,
        phase: &str,
    ) {
        let mut rows = vec![];
        for f in fixtures {
            let versions:Vec<(String,String,i64)>=sqlx::query_as("SELECT purpose,result_type,count(*) FROM task_publications WHERE task_id=$1 GROUP BY purpose,result_type")
                .bind(f.task).fetch_all(pool).await.unwrap();
            let cache: Vec<(String, i64)> = sqlx::query_as(
                "SELECT kind,count(*) FROM dashboard_resources WHERE task_id=$1 GROUP BY kind",
            )
            .bind(f.task)
            .fetch_all(pool)
            .await
            .unwrap();
            let history: i64 =
                sqlx::query_scalar("SELECT count(*) FROM task_plot_history WHERE task_id=$1")
                    .bind(f.task)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            let finished: bool =
                sqlx::query_scalar("SELECT state='completed' FROM run_tasks WHERE id=$1")
                    .bind(f.task)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            for (_, _, n) in &versions {
                assert!(
                    *n <= if f.child { 3 } else { 2 },
                    "{phase}: {} scientific {n}",
                    f.name
                );
            }
            if finished {
                assert!(
                    versions
                        .iter()
                        .all(|(_, _, n)| *n <= if f.child { 2 } else { 1 }),
                    "finished aligned slots must collapse"
                );
            }
            assert!(
                cache.iter().all(|(_, n)| *n <= 1),
                "{phase}: dashboard prebuilts {cache:?}"
            );
            assert!(history <= 601, "unbounded plot history: {history}");
            let bins:Vec<i64>=sqlx::query_scalar("SELECT count(*) FROM task_performance_bins WHERE task_id=$1 GROUP BY role,worker_id").bind(f.task).fetch_all(pool).await.unwrap();
            let reports:Vec<i64>=sqlx::query_scalar("SELECT count(*) FROM task_performance_reports WHERE task_id=$1 GROUP BY role,worker_id").bind(f.task).fetch_all(pool).await.unwrap();
            assert!(bins.iter().all(|n| *n <= 600));
            assert!(reports.iter().all(|n| *n <= 152));
            let checkpoint_copy:Option<i32>=sqlx::query_scalar("SELECT CASE WHEN plot_snapshot_shared THEN NULL ELSE (SELECT count(*)::integer FROM task_plot_checkpoints WHERE task_id=$1) END FROM run_sampler_checkpoints WHERE task_id=$1")
                .bind(f.task).fetch_optional(pool).await.unwrap().flatten();
            assert!(checkpoint_copy.is_none_or(|n| n <= 601));
            let performance_copy:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_sampler_checkpoints WHERE task_id=$1 AND performance_snapshot IS NOT NULL)").bind(f.task).fetch_one(pool).await.unwrap();
            if finished {
                assert!(
                    !performance_copy,
                    "completed tasks do not need a telemetry recovery copy"
                );
                assert!(
                    checkpoint_copy.is_none(),
                    "aligned finished histories share their data"
                );
            }
            let ids: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM task_publications WHERE task_id=$1 ORDER BY id")
                    .bind(f.task)
                    .fetch_all(pool)
                    .await
                    .unwrap();
            if phase.ends_with("-read-1") {
                let previous = self.samples.last().unwrap()["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|v| v["name"] == f.name)
                    .unwrap();
                assert_eq!(
                    previous["publication_ids"],
                    json!(ids),
                    "unchanged reads must not republish results"
                );
            }
            let stored:(i64,i64)=sqlx::query_as("SELECT count(*),COALESCE(sum(pg_column_size(h.payload)),0)::bigint FROM publication_histograms h JOIN task_publications p ON p.id=h.publication_id WHERE p.task_id=$1")
                .bind(f.task).fetch_one(pool).await.unwrap();
            rows.push(json!({"name":f.name,"publications":versions,"prebuilts":cache,"history_points":history,"performance_bins":bins,"performance_reports":reports,"checkpoint_history_points":checkpoint_copy,"performance_checkpoint":performance_copy,"publication_ids":ids,"histogram_rows":stored.0,"histogram_bytes":stored.1}));
        }
        let derived: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM task_publications WHERE run_id=$1 AND purpose='derived'",
        )
        .bind(parent)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(derived <= 1);
        let scientific: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM task_publications WHERE run_id=$1 AND purpose='scientific'",
        )
        .bind(parent)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(
            scientific <= 1,
            "campaign scalar results retain only their latest output"
        );
        let baselines:i64=sqlx::query_scalar("SELECT count(*) FROM campaign_observable_baselines b JOIN run_tasks t ON t.id=b.task_id WHERE t.run_id=$1").bind(parent).fetch_one(pool).await.unwrap();
        let nodes:Vec<(String,i64)>=sqlx::query_as("SELECT n.kind,count(*) FROM campaign_resource_nodes n JOIN run_tasks t ON t.id=n.task_id WHERE t.run_id=$1 GROUP BY n.kind ORDER BY n.kind")
            .bind(parent).fetch_all(pool).await.unwrap();
        assert!(
            nodes.iter().all(|(_, n)| *n <= 18),
            "fixed child set must not accumulate reduction tree nodes: {nodes:?}"
        );
        let parent_history: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task_plot_history WHERE run_id=$1")
                .bind(parent)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!((1..=601).contains(&parent_history));
        if phase.ends_with("-read-1") {
            assert_eq!(
                self.samples.last().unwrap()["parent_history"],
                json!(parent_history),
                "unchanged reads must not append campaign history"
            );
        }
        self.samples.push(json!({"phase":phase,"tasks":rows,"parent_derived":derived,"parent_scalar":scientific,"parent_baselines":baselines,"reduction_nodes":nodes,"parent_history":parent_history}));
    }
    async fn matrix(
        &mut self,
        client: &reqwest::Client,
        base: &str,
        run: i32,
        task: i64,
        campaign: bool,
    ) {
        let path = format!("/runs/{run}/tasks/{task}/output");
        for section in [
            None,
            Some("result"),
            Some("observables"),
            Some("strata"),
            Some("diagnostics"),
            Some("summary"),
        ] {
            for phase in ["current", "history", "full"] {
                let history_key = format!("{task}:{section:?}");
                let old_cursor = self.history_cursors.get(&history_key).cloned();
                let mut request = json!({"section":section,"phase":phase});
                if phase == "history" {
                    request["cursor"] = json!(old_cursor);
                }
                let first = self
                    .call(client, base, &path, Some(request.clone()), "task-output")
                    .await;
                if campaign && section == Some("result") && phase == "current" {
                    for id in [
                        "campaign_mean_history",
                        "campaign_rsd_history",
                        "campaign_ess_history",
                    ] {
                        let panel = first["updates"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|u| &u["panel"])
                            .find(|p| p["panel_id"] == id)
                            .expect("campaign progression panel");
                        assert_eq!(panel["x_axis"], "completed_samples");
                        assert!(panel["series"][0]["points"][0]["y"].is_number());
                        assert!(
                            panel["series"][0]["points"][0]["error"].is_number(),
                            "fourth-order campaign error band: {id}"
                        );
                    }
                }
                if phase == "history"
                    && let Some(next) = first["cursor"].as_str()
                {
                    if let Some(previous) = &old_cursor
                        && previous.split(':').nth(2) != next.split(':').nth(2)
                    {
                        assert_eq!(
                            first["reset_required"], true,
                            "coarsening must reset browser history"
                        );
                        self.history_resets += 1;
                    }
                    self.history_cursors.insert(history_key, next.into());
                }
                let mut conditional = request;
                conditional["revision"] = first["resource"]["revision"].clone();
                conditional["cursor"] = first["cursor"].clone();
                self.call(
                    client,
                    base,
                    &path,
                    Some(conditional),
                    "unchanged-or-cursor",
                )
                .await;
            }
        }
        for suffix in [
            "",
            "/panels?section=summary",
            "/panels?section=settings",
            "/metrics",
        ] {
            self.call(
                client,
                base,
                &format!("/runs/{run}{suffix}"),
                None,
                "run-read",
            )
            .await;
        }
        for scope in [format!("/runs/{run}"), format!("/runs/{run}/tasks/{task}")] {
            for range in [
                "",
                "&window_seconds=30.0",
                "&window_seconds=300.0",
                "&start_ms=1000000&end_ms=1100000",
            ] {
                for view in ["overview", "diagnostics"] {
                    self.call(
                        client,
                        base,
                        &format!("{scope}/performance?view={view}{range}"),
                        None,
                        "performance",
                    )
                    .await;
                }
                self.call(
                    client,
                    base,
                    &format!("{scope}/performance/graphs?context=true{range}"),
                    None,
                    "graphs",
                )
                .await;
            }
        }
        self.call(
            client,
            base,
            &format!(
                "/runs/{run}/performance?view=diagnostics&node_name=retention-{run}-evaluator"
            ),
            None,
            "worker-selection",
        )
        .await;
        self.call(
            client,
            base,
            &format!("/runs/{run}/performance/graphs?node_name=retention-{run}-evaluator"),
            None,
            "worker-selection",
        )
        .await;
        self.call(
            client,
            base,
            "/v1/manage",
            Some(json!({"operation":"run_inspect","run":run.to_string(),"log_limit":0})),
            "run-inspect",
        )
        .await;
        self.call(
            client,
            base,
            "/v1/manage",
            Some(json!({"operation":"run_results","run":run.to_string(),"task":task})),
            "result-export",
        )
        .await;
        let bundle = self
            .call(
                client,
                base,
                &path,
                Some(json!({"section":"observables","phase":"current"})),
                "observable-current",
            )
            .await;
        if let Some(payload) = bundle["updates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("panel"))
            .filter_map(|v| v.get("payload"))
            .find(|v| v.get("histogram_catalog").is_some())
        {
            if let Some(&time) = self
                .timings_us
                .get("observable-current")
                .and_then(|v| v.last())
            {
                self.timings_us
                    .entry("observable-current-populated".into())
                    .or_default()
                    .push(time);
            }
            let id = if campaign {
                "campaign_histograms"
            } else {
                "gammaloop_histogram_bundle"
            };
            let names: Vec<_> = payload["histogram_catalog"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            for i in 0..20 {
                if names.is_empty() {
                    break;
                }
                let name = &names[i % names.len()];
                let switched = self
                    .call(
                        client,
                        base,
                        &path,
                        Some(
                            json!({"section":"observables","phase":"current","limit":64+i,
                    "panel_state":{id:{"selected_histogram":name}}}),
                        ),
                        "observable-switch",
                    )
                    .await;
                assert_eq!(
                    switched["updates"][0]["panel"]["payload"]["primary_histogram_name"],
                    *name
                );
            }
            for format in ["json", "hwu"] {
                let mut source = payload["export_source"].clone();
                source["format"] = json!(format);
                source.as_object_mut().unwrap().remove("kind");
                self.call(
                    client,
                    base,
                    "/histogram-bundle/publication-export",
                    Some(source.clone()),
                    "publication-export",
                )
                .await;
                self.call(
                    client,
                    base,
                    "/histogram-bundle/export",
                    Some(json!({"payload":payload,"format":format})),
                    "bundle-export",
                )
                .await;
                if campaign {
                    source["include_children"] = json!(true);
                    self.call(
                        client,
                        base,
                        "/histogram-bundle/publication-export",
                        Some(source),
                        "child-export",
                    )
                    .await;
                    self.call(client,base,"/histogram-bundle/campaign-export",Some(json!({"run_id":run,"task_id":task.to_string(),"format":format,"include_children":true})),"campaign-export").await;
                }
            }
            for histogram in payload["histograms"]
                .as_object()
                .into_iter()
                .flat_map(|v| v.values())
            {
                for factor in [1, 2] {
                    self.call(
                        client,
                        base,
                        "/histogram-bundle/rebin",
                        Some(json!({"histogram":histogram["statistics_payload"],"factor":factor})),
                        "rebin",
                    )
                    .await;
                }
            }
        }
        if campaign {
            for section in ["settings", "children", "overview", "diagnostics"] {
                for range in ["", "&window_seconds=30.0", "&window_seconds=300.0"] {
                    self.call(
                        client,
                        base,
                        &format!("/runs/{run}/tasks/{task}/campaign?section={section}{range}"),
                        None,
                        "campaign-read",
                    )
                    .await;
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires a fresh isolated PostgreSQL database; writes retention audit JSON"]
async fn all_result_requests_and_evaluations_have_bounded_retention() {
    let url = std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let store = PgStore::new(pool.clone());
    let temp = tempfile::tempdir().unwrap();
    let cfg = temp.path().join("runtime.toml");
    std::fs::write(
        &cfg,
        format!(
            "[database]\nurl={url:?}\n[resources]\nroots=[{:?}]\n",
            temp.path().display().to_string()
        ),
    )
    .unwrap();
    let runtime = crate::runtime_context::RuntimeContext::load(&cfg, Default::default()).unwrap();
    let config: crate::server::ServerConfig = toml::from_str("").unwrap();
    let state = crate::server::AppState {
        instance: None,
        store: store.clone(),
        auth: None,
        server_name: "retention-audit".into(),
        origins: crate::server::origins::BrowserOrigins::new(&config).unwrap(),
        secure_cookie: false,
        allow_local_node_spawn: false,
        api_bind: "127.0.0.1:0".into(),
        server_config_path: cfg,
        run_templates_dir: temp.path().into(),
        task_templates_dir: temp.path().into(),
        node_templates_dir: temp.path().into(),
        runtime,
        run_removals: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::server::routes::build_app(state))
            .await
            .unwrap()
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap();
    // A deterministic database clock exercises hours of history without sleeping.
    sqlx::raw_sql("DROP TRIGGER IF EXISTS retention_test_time ON persisted_observable_snapshots; DROP FUNCTION IF EXISTS retention_test_time(); DROP TABLE IF EXISTS retention_test_clock; CREATE TABLE retention_test_clock(run_id integer PRIMARY KEY,at timestamptz); CREATE FUNCTION retention_test_time() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.created_at:=COALESCE((SELECT at FROM retention_test_clock WHERE run_id=NEW.run_id),NEW.created_at);RETURN NEW;END $$; CREATE TRIGGER retention_test_time BEFORE INSERT ON persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION retention_test_time();")
        .execute(&pool).await.unwrap();
    let mut fixtures = vec![
        Fixture::new(&pool, "standalone-observables", true).await,
        Fixture::new(&pool, "standalone-vector", false).await,
        Fixture::new(&pool, "standalone-stratified", true).await,
        Fixture::new(&pool, "campaign-child-a", true).await,
        Fixture::new(&pool, "campaign-child-b", true).await,
    ];
    let parent: i32 = sqlx::query_scalar(
        "INSERT INTO runs(name,point_spec) VALUES('retention-campaign',$1) RETURNING id",
    )
    .bind(json!(crate::Domain::continuous(1)))
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE runs SET integration_params=$2 WHERE id=$1")
        .bind(parent)
        .bind(integration_params())
        .execute(&pool)
        .await
        .unwrap();
    let parent_task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'campaign',0,'{\"kind\":\"integration_campaign\",\"children\":[],\"stop_condition\":{\"max_total_samples\":1000000}}','','active') RETURNING id").bind(parent).fetch_one(&pool).await.unwrap();
    for f in &mut fixtures {
        sqlx::query("INSERT INTO retention_test_clock VALUES($1,to_timestamp(1000))")
            .bind(f.run)
            .execute(&pool)
            .await
            .unwrap();
        if f.name.starts_with("campaign") {
            f.child = true;
            sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label=$4 WHERE id=$1")
                .bind(f.run).bind(parent).bind(parent_task).bind(&f.name).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO campaign_resource_definitions(task_id,label,coefficient) VALUES($1,$2,$3)")
                .bind(parent_task).bind(&f.name).bind(if f.name.ends_with("-a") {2.}else{-1.}).execute(&pool).await.unwrap();
        }
        f.evaluate(&store, 0).await;
        f.telemetry(&store, 0).await;
        f.checkpoint(&store, false).await;
    }
    sqlx::query("UPDATE campaign_resource_settings SET defined_children=2 WHERE task_id=$1")
        .bind(parent_task)
        .execute(&pool)
        .await
        .unwrap();
    let mut audit = Audit::default();
    for round in 0..4 {
        if round > 0 {
            for f in &mut fixtures {
                f.evaluate(&store, round).await;
                f.telemetry(&store, round).await;
            }
        }
        publish_campaign(&store, parent, parent_task).await;
        for repeat in 0..2 {
            for f in &fixtures {
                audit.matrix(&client, &base, f.run, f.task, false).await;
            }
            audit
                .matrix(&client, &base, parent, parent_task, true)
                .await;
            if !audit.errors.is_empty() {
                std::fs::write(
                    "target/retention-audit-failed.json",
                    serde_json::to_vec_pretty(&audit).unwrap(),
                )
                .unwrap();
                panic!(
                    "request failures: {:?}",
                    audit
                        .errors
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                );
            }
            audit
                .inspect(
                    &pool,
                    &fixtures,
                    parent,
                    &format!("generation-{round}-read-{repeat}"),
                )
                .await;
        }
    }
    // Leave the parent behind so child latest/checkpoint/represented sources differ.
    for f in &mut fixtures {
        f.evaluate(&store, 4).await;
    }
    audit
        .inspect(&pool, &fixtures, parent, "lagging-parent")
        .await;
    // Active children are added temporarily, without a third inactive-source pin.
    let active = fixtures
        .iter_mut()
        .find(|f| f.name.ends_with("-a"))
        .unwrap();
    let active_node = format!("retention-{}-active-sampler", active.run);
    sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES($1,$1,now()+interval '1 day',$2,'sampler_aggregator')")
        .bind(&active_node).bind(active.run).execute(&pool).await.unwrap();
    active.evaluate(&store, 5).await;
    publish_campaign(&store, parent, parent_task).await;
    audit
        .matrix(&client, &base, parent, parent_task, true)
        .await;
    audit
        .inspect(&pool, &fixtures, parent, "active-child")
        .await;
    sqlx::query("DELETE FROM nodes WHERE name=$1")
        .bind(active_node)
        .execute(&pool)
        .await
        .unwrap();
    fixtures
        .iter_mut()
        .find(|f| f.name.ends_with("-b"))
        .unwrap()
        .evaluate(&store, 5)
        .await;
    // Cross several history-coarsening boundaries with real new evaluator results.
    let mut checkpoint_history = Value::Null;
    for round in 5..=2400 {
        fixtures[0].evaluate(&store, round).await;
        fixtures[0].telemetry(&store, round).await;
        let points: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task_plot_history WHERE task_id=$1")
                .bind(fixtures[0].task)
                .fetch_one(&pool)
                .await
                .unwrap();
        audit.maximum_history_points = audit.maximum_history_points.max(points);
        assert!(
            points <= 601,
            "history exceeded its bound between compaction thresholds"
        );
        if round == 600 {
            fixtures[0].checkpoint(&store, false).await;
            checkpoint_history = sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(h) ORDER BY id) FROM task_plot_history h WHERE task_id=$1")
                .bind(fixtures[0].task).fetch_one(&pool).await.unwrap();
        }
        if [600, 1200, 2400].contains(&round) {
            audit
                .matrix(&client, &base, fixtures[0].run, fixtures[0].task, false)
                .await;
            audit
                .inspect(&pool, &fixtures, parent, &format!("history-{round}"))
                .await;
        }
    }
    // Exercise collection while HTTP readers hold consistent snapshots.
    let (live_run, live_task) = (fixtures[0].run, fixtures[0].task);
    let expired: Value = sqlx::query_scalar("SELECT current_observable FROM runs WHERE id=$1")
        .bind(live_run)
        .fetch_one(&pool)
        .await
        .unwrap();
    let writer = async {
        for round in 2401..=2432 {
            fixtures[0].evaluate(&store, round).await;
            fixtures[0].telemetry(&store, round).await;
        }
    };
    let readers = async {
        let mut timings = Vec::new();
        for _ in 0..16 {
            let mut jobs = Vec::new();
            for lane in 0..4 {
                let request=client.post(format!("{base}/api/runs/{live_run}/tasks/{live_task}/output"))
                    .json(&json!({"section":if lane<2 {"observables"}else if lane==2 {"diagnostics"}else{"result"},"phase":if lane==3 {"history"}else{"current"},
                        "panel_state":{"gammaloop_histogram_bundle":{"selected_histogram":format!("synthetic_{:06}",lane%3)}}}));
                jobs.push(async move {
                    let t = Instant::now();
                    let response = request.send().await.unwrap();
                    let status = response.status();
                    let body = response.text().await.unwrap();
                    assert!(status.is_success(), "concurrent read: {body}");
                    if lane < 2 {
                        let data: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(
                            data["updates"][0]["panel"]["payload"]["primary_histogram_name"],
                            format!("synthetic_{:06}", lane % 3)
                        );
                    }
                    t.elapsed().as_micros()
                });
            }
            timings.extend(futures_util::future::join_all(jobs).await);
        }
        timings
    };
    let (_, timings) = tokio::join!(writer, readers);
    audit.requests += timings.len();
    audit.timings_us.insert("concurrent-read".into(), timings);
    audit
        .inspect(&pool, &fixtures, parent, "concurrent-publication-reads")
        .await;
    for (route, request) in [
        (
            "/histogram-bundle/publication-export",
            json!({"run_id":live_run,"task_id":live_task.to_string(),"publication_id":expired["id"],"format":"json"}),
        ),
        (
            "/histogram-bundle/rebin",
            json!({"factor":2,"histogram":{"kind":"source","version":1,"run_id":live_run,"task_id":live_task.to_string(),"publication_id":expired["id"],"name":"synthetic_000000"}}),
        ),
    ] {
        let response = client
            .post(format!("{base}/api{route}"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        assert!(response.text().await.unwrap().contains("refresh"));
        audit.requests += 1;
        audit.expected_expirations += 1;
    }
    let checkpoint = store
        .load_sampler_checkpoint(fixtures[0].run)
        .await
        .unwrap()
        .unwrap();
    store
        .restore_sampler_checkpoint(fixtures[0].run, &checkpoint)
        .await
        .unwrap();
    fixtures[0].state = checkpoint.observable_state;
    let restored: Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(h) ORDER BY id) FROM task_plot_history h WHERE task_id=$1",
    )
    .bind(fixtures[0].task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        restored, checkpoint_history,
        "coarsening must not change the recovery history copy"
    );
    for f in &fixtures {
        f.checkpoint(&store, true).await;
    }
    audit
        .inspect(&pool, &fixtures, parent, "finished-before-parent-refresh")
        .await;
    for f in &fixtures {
        audit.matrix(&client, &base, f.run, f.task, false).await;
    }
    audit
        .matrix(&client, &base, parent, parent_task, true)
        .await;
    audit
        .inspect(&pool, &fixtures, parent, "finished-aligned")
        .await;
    publish_campaign(&store, parent, parent_task).await;
    sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
        .bind(parent_task)
        .execute(&pool)
        .await
        .unwrap();
    audit
        .matrix(&client, &base, parent, parent_task, true)
        .await;
    audit
        .inspect(&pool, &fixtures, parent, "completed-parent")
        .await;
    let baselines: i64 =
        sqlx::query_scalar("SELECT count(*) FROM campaign_observable_baselines WHERE task_id=$1")
            .bind(parent_task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        baselines, 0,
        "completed campaigns retain only the complete result"
    );
    // Non-sampling result types: actual native evaluations, immutable line/grid
    // outputs, and every request phase. Grids must never enter scalar history.
    let mut visual = Fixture::new(&pool, "standalone-visual", true).await;
    visual.evaluate(&store, 0).await;
    visual.checkpoint(&store, true).await;
    sqlx::query("UPDATE runs SET current_observable=NULL WHERE id=$1")
        .bind(visual.run)
        .execute(&pool)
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
        let line = kind.contains("line");
        let geometry = if line {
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
            .bind(visual.run).bind(kind).bind(index as i32+1).bind(spec).fetch_one(&pool).await.unwrap();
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
            audit.matrix(&client, &base, visual.run, task, false).await;
            let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM task_publications WHERE task_id=$1),(SELECT count(*) FROM task_plot_history WHERE task_id=$1)")
                .bind(task).fetch_one(&pool).await.unwrap();
            assert_eq!(counts, (1, 0), "{kind}: no historical raster copies");
        }
        sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1")
            .bind(task)
            .execute(&pool)
            .await
            .unwrap();
        audit.samples.push(
            json!({"phase":"visual-result","kind":kind,"scientific_versions":1,"history_points":0}),
        );
    }
    sqlx::query("DELETE FROM nodes WHERE active_run_id=$1")
        .bind(visual.run)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(visual.run)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        audit.history_resets > 0,
        "suite must exercise browser history reset after coarsening"
    );
    let mut tx = pool.begin().await.unwrap();
    for i in 0..3 {
        let mut value = fixtures[1].state.to_json().unwrap();
        value["test_generation"] = json!(i);
        crate::stores::publications::write(&mut tx, fixtures[1].run, fixtures[1].task, value)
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
            .contains("publication retention limit exceeded")
    );
    audit
        .inspect(&pool, &fixtures, parent, "rejected-overflow-transaction")
        .await;
    let output = std::env::var("GAMMABOARD_RETENTION_REPORT")
        .unwrap_or_else(|_| "target/retention-audit.json".into());
    std::fs::write(&output, serde_json::to_vec_pretty(&audit).unwrap()).unwrap();
    server.abort();
    for f in &fixtures {
        sqlx::query("DELETE FROM nodes WHERE active_run_id=$1")
            .bind(f.run)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(f.run)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql("DROP TRIGGER retention_test_time ON persisted_observable_snapshots; DROP FUNCTION retention_test_time(); DROP TABLE retention_test_clock;").execute(&pool).await.unwrap();
    assert!(
        audit.errors.is_empty(),
        "HTTP failures (full report {output}): {:?}",
        audit.errors
    );
    println!("{} requests; retention report {output}", audit.requests);
}
