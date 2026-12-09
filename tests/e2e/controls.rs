use super::*;

#[cfg(feature = "symbolica")]
#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn campaign_observable_exports_load_children_on_demand() -> anyhow::Result<()> {
    use gammaboard::api::runs::{ChildRunRequest, create_child_run};
    use gammaboard::core::{
        AggregationPublication, AggregationStore, RunReadStore, RunTaskSpec, RunTaskStore,
    };
    use gammaboard::evaluation::observables::{
        HistogramAccumulatorState, ObservablePhase, ObservableSnapshotBundle,
        ObservableValueTransform,
    };
    use gammaboard::evaluation::{AccumulatorState, Point, accumulator::GammaLoopAccumulatorState};
    let mut harness = FullStackHarness::new().await?;
    let result: anyhow::Result<()> = async {
        let child = r#"
name = "observable-child"
[evaluator]
kind = "unit"
continuous_dims = 1
[[task_queue]]
name = "sample"
kind = "sample"
stop_condition = { max_samples = 10 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }
"#;
        let card = format!(r#"
kind = "integration_campaign"
name = "observable-export"
stop_condition = {{ max_total_samples = 20 }}
allocation = {{ min_samples_per_child = 2 }}
[[children]]
name = "left"
coefficient = 2.0
run = '''{child}'''
[[children]]
name = "right"
coefficient = -0.5
run = '''{child}'''
"#);
        harness.add_run(&temp_config(&card));
        let parent = harness.run_id("observable-export").await?;
        let store = gammaboard::PgStore::new(harness.pool.clone());
        let task = store.list_run_tasks(parent).await?.remove(0);
        let RunTaskSpec::IntegrationCampaign { children, .. } = &task.task else { unreachable!() };
        let mut originals = Vec::new();
        for (index, spec) in children.iter().enumerate() {
            let run = create_child_run(&store, ChildRunRequest { parent_run_id: parent,
                parent_task_id: Some(task.id), spawn_kind: "integration_campaign".into(),
                spawn_label: Some(spec.name.clone()), run: spec.run.clone(), replacements: spec.replacements.clone(),
            }).await?;
            let sample = store.list_run_tasks(run.run_id).await?.remove(0);
            let values = if index == 0 { vec![1.0, 3.0] } else { vec![2.0, 4.0, 6.0] };
            let mut state = GammaLoopAccumulatorState::default();
            let mut histogram = HistogramAccumulatorState::continuous(feynkit_observables::ContinuousHistogramConfig { title: "Energy".into(), type_description: "LO".into(), phase: ObservablePhase::Real, value_transform: ObservableValueTransform::Identity, x_min: 0.0, x_max: 1.0, include_upper_edge: false, log_x_axis: false, log_y_axis: false, n_bins: 1 }).unwrap();
            for weight in &values {
                histogram.fill_continuous_sample(&[(0.5, *weight)]).map_err(|err| anyhow::anyhow!(err.to_string()))?;
                state.estimate.ingest_vector(&[*weight, 0.0], &Point::new(vec![0.5], vec![], 1.0))?;
            }
            histogram.update_results();
            state.bundle.histograms.insert("energy".into(), histogram.snapshot());
            originals.push(serde_json::to_value(&state.bundle)?);
            let accumulator = serde_json::to_value(AccumulatorState::Gammaloop(Box::new(state)))?;
            sqlx::query("UPDATE run_tasks SET state='completed',nr_produced_samples=$2,nr_completed_samples=$2 WHERE id=$1")
                .bind(sample.id).bind(values.len() as i64).execute(&harness.pool).await?;
            store.publish_aggregation(run.run_id,sample.id,AggregationPublication {current:accumulator,output:None,publish_current:true},0,100.).await?;
        }
        let server = harness.start_server().await?;
        let cookie = login_cookie(&server).await?;
        let client = reqwest::Client::new();
        let url = format!("{server}/api/histogram-bundle/campaign-export");
        let base = json!({"run_id": parent, "task_id": task.id.to_string(), "format": "json"});
        assert_eq!(client.post(&url).header("Content-Type", "application/json").body(base.to_string()).send().await?.status(), reqwest::StatusCode::UNAUTHORIZED);
        // No persisted campaign output is needed: the request reduces published child sources.
        for include in [false, true] {
            let mut request = base.clone(); request["include_children"] = json!(include);
            let response = client.post(&url).header("Cookie", &cookie).header("Content-Type", "application/json")
                .body(request.to_string()).send().await?;
            let status = response.status(); let body = response.text().await?;
            anyhow::ensure!(status.is_success(), "export failed: {body}");
            let response: JsonValue = serde_json::from_str(&body)?;
            let exported: JsonValue = serde_json::from_str(response["contents"].as_str().unwrap())?;
            assert_eq!(exported.get("children").is_some(), include);
            assert_eq!(exported["statistics_kind"],"independent_estimates");
            assert!(serde_json::from_value::<ObservableSnapshotBundle>(exported.clone()).is_err());
            let histogram = &exported["histograms"]["energy"];
            assert_eq!(histogram["sample_count"],5);
            assert!((histogram["bins"][0]["value"].as_f64().unwrap()-2.0).abs() < 1e-12);
            assert!((histogram["bins"][0]["error"].as_f64().unwrap().powi(2)-(4.0+1.0/3.0)).abs() < 1e-12);
            if include {
                for (child, original) in exported["children"].as_array().unwrap().iter().zip(&originals) {
                    for (name,histogram) in original["histograms"].as_object().unwrap() {
                        for (actual,expected) in child["bundle"]["histograms"][name]["bins"].as_array().unwrap().iter().zip(histogram["bins"].as_array().unwrap()) {
                            for field in ["sum_weights","sum_weights_squared","entry_count"] { assert_eq!(actual[field],expected[field]); }
                        }
                        assert_eq!(child["bundle"]["histograms"][name]["correlations"], histogram["correlations"]);
                    }
                }
            }
            request["format"] = json!("hwu");
            let response = client.post(&url).header("Cookie", &cookie).header("Content-Type", "application/json")
                .body(request.to_string()).send().await?.error_for_status()?.text().await?;
            let response: JsonValue = serde_json::from_str(&response)?;
            assert_eq!(response["contents"].as_str().unwrap().matches("<histogram>").count(), if include { 3 } else { 1 });
        }
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM persisted_observable_snapshots WHERE run_id=$1")
            .bind(parent).fetch_one(&harness.pool).await?, 0);
        let panels = client.post(format!("{server}/api/runs/{parent}/tasks/{}/output", task.id))
            .header("Cookie", &cookie).header("Content-Type", "application/json").body(r#"{"section":"observables","phase":"current"}"#)
            .send().await?.error_for_status()?.text().await?;
        let panels: JsonValue = serde_json::from_str(&panels)?;
        let panel = panels["updates"].as_array().unwrap().iter().find(|update| update["panel"]["panel_id"] == "campaign_histograms").unwrap();
        assert_eq!(panel["panel"]["payload"]["export_source"]["run_id"],parent);
        assert!(panel["panel"]["payload"]["export_source"]["publication_id"].is_string());
        assert!(panel["panel"]["payload"].get("children").is_none());
        // Publish a replacement after the inactive baseline pins the negative
        // contribution. Release must subtract the exact old source, and collect
        // its pin even before the parent is viewed again.
        let members = store.get_child_runs_for_task(parent,task.id,"integration_campaign").await?;
        let left = members.iter().find(|r| r.spawn_label.as_deref()==Some("left")).unwrap().run_id;
        let right = members.iter().find(|r| r.spawn_label.as_deref()==Some("right")).unwrap().run_id;
        let right_task=store.list_run_tasks(right).await?.remove(0);
        let old_pin:i64=sqlx::query_scalar("SELECT output_id FROM campaign_observable_sources WHERE task_id=$1 AND child_run_id=$2")
            .bind(task.id).bind(right).fetch_one(&harness.pool).await?;
        let replacement=store.load_current_accumulator(left).await?.unwrap();
        store.publish_aggregation(right,right_task.id,AggregationPublication {current:replacement,output:None,publish_current:true},0,100.).await?;
        let edit=json!({"action":"release","run_id":right});
        let preview=store.preview_campaign_edit(parent,task.id,&serde_json::from_value(edit.clone())?).await?;
        let mut edit=edit;
        edit["expected"]=preview;
        edit["request_id"]=json!("release-negative-source");
        store.apply_campaign_edit(parent,task.id,serde_json::from_value(edit)?).await?;
        store.maintain_campaign_controls().await?;
        assert!(!sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM persisted_observable_snapshots WHERE id=$1)")
            .bind(old_pin).fetch_one(&harness.pool).await?);
        assert!(store.get_run_progress(right).await?.unwrap().parent_run_id.is_none());
        let export = || client.post(&url).header("Cookie",&cookie).json(&base);
        let parse = |body:JsonValue| serde_json::from_str::<JsonValue>(body["contents"].as_str().unwrap());
        let warm=parse(export().send().await?.error_for_status()?.json().await?)?;
        assert_eq!(warm["histograms"]["energy"]["sample_count"],2);
        assert_eq!(warm["histograms"]["energy"]["bins"][0]["value"],4.0);
        sqlx::query("DELETE FROM campaign_observable_baselines WHERE task_id=$1").bind(task.id).execute(&harness.pool).await?;
        sqlx::query("DELETE FROM campaign_observable_outputs WHERE task_id=$1").bind(task.id).execute(&harness.pool).await?;
        let cold=parse(export().send().await?.error_for_status()?.json().await?)?;
        assert_eq!(warm["histograms"]["energy"]["bins"][0]["value"],cold["histograms"]["energy"]["bins"][0]["value"]);
        let error=|doc:&JsonValue|doc["histograms"]["energy"]["bins"][0]["error"].as_f64().unwrap();
        assert!((error(&warm)-error(&cold)).abs()<1e-12);
        sqlx::query("UPDATE run_tasks SET state='completed' WHERE id=$1").bind(task.id).execute(&harness.pool).await?;
        let portable=gammaboard::api::results::run_results(&store,parent,None).await?;
        let archived=gammaboard::api::results::import_results(&store,portable,Some("observable-archive".into())).await?;
        let archive=archived["run_id"].as_i64().unwrap() as i32;
        let archived_task=store.list_run_tasks(archive).await?.remove(0);
        let result=client.post(format!("{server}/api/runs/{archive}/tasks/{}/output",archived_task.id))
            .header("Cookie",&cookie).json(&json!({"section":"observables","phase":"current"})).send().await?.error_for_status()?.text().await?;
        let result:JsonValue=serde_json::from_str(&result)?;
        assert_eq!(result["updates"][0]["panel"]["payload"]["histograms"]["energy"]["bins"][0]["value"],4.0);

        Ok(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn histogram_bundle_hwu_import_uses_authenticated_bounded_requests() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let result: anyhow::Result<()> = async {
        let server = harness.start_server().await?;
        let cookie = login_cookie(&server).await?;
        let client = reqwest::Client::new();
        let endpoint = format!("{server}/api/histogram-bundle/import");
        let hwu = "##& xmin & xmax & central value & dy &\n<histogram> 2 \"Energy |TYPE@LO\"\n0 1 -2 0.1\n1 2 4 0.2\n<\\histogram>\n";
        let request = || client.post(&endpoint).header("Content-Type", "text/plain");
        assert_eq!(request().body(hwu).send().await?.status(), reqwest::StatusCode::UNAUTHORIZED);
        // The import route allows more than the usual 2 MiB JSON request limit.
        let payload = format!("#{}\n{hwu}", " ".repeat(2 * 1024 * 1024));
        let response = request().header("Cookie", &cookie).body(payload).send().await?.error_for_status()?;
        let bundle: JsonValue = serde_json::from_str(&response.text().await?)?;
        assert_eq!(bundle["histograms"]["Energy"]["bins"][0]["value"], -2.0);
        assert_eq!(bundle["histograms"]["Energy"]["bins"][1]["error"], 0.2);
        let exported = client.post(format!("{server}/api/histogram-bundle/export"))
            .header("Cookie", &cookie).header("Content-Type", "application/json")
            .body(json!({"format":"json","payload":bundle}).to_string())
            .send().await?.error_for_status()?.text().await?;
        let exported: JsonValue = serde_json::from_str(&exported)?;
        let roundtrip: JsonValue = serde_json::from_str(exported["contents"].as_str().unwrap())?;
        assert_eq!(roundtrip["histograms"], bundle["histograms"]);
        let malformed = request().header("Cookie", &cookie)
            .body("<histogram> 1 \"broken\"\n0 1 NaN 0.1\n</histogram>").send().await?;
        assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);
        assert!(malformed.text().await?.contains("line 2"));
        let oversized = request().header("Cookie", &cookie).body(" ".repeat(16 * 1024 * 1024 + 1)).send().await?;
        assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }.await;
    harness.cleanup().await?;
    result
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn local_launch_survives_removing_the_running_executable_path() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let original = harness.bin_path.clone();
    let executable = harness.artifacts.join(".replaceable-gammaboard");
    if std::fs::hard_link(&original, &executable).is_err() {
        std::fs::copy(&original, &executable)?;
    }
    harness.bin_path = executable.clone();
    let server = harness.start_server().await?;
    harness.bin_path = original;
    let cookie = login_cookie(&server).await?;
    std::fs::remove_file(&executable)?;
    let response = http_post_json(
        &server,
        "/api/v1/manage",
        json!({"operation":"worker_launch","source":{"kind":"new","count":1,"name_prefix":"replaced"}}),
        Some(&cookie),
    )
    .await?;
    let status = response.status();
    let body = response.text().await?;
    anyhow::ensure!(status.is_success(), "launch after unlink failed: {body}");
    let response: JsonValue = serde_json::from_str(&body)?;
    let node = response["node_names"][0].as_str().unwrap().to_owned();
    harness
        .wait_for(
            "worker registered after executable replacement",
            Duration::from_secs(15),
            || async {
                Ok(sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM nodes WHERE name=$1 AND lease_expires_at>now())",
                )
                .bind(&node)
                .fetch_one(&harness.pool)
                .await?)
            },
        )
        .await?;
    http_post_json(
        &server,
        "/api/v1/manage",
        json!({"operation":"worker_stop","names":[node],"all":false,"idle":false}),
        Some(&cookie),
    )
    .await?
    .error_for_status()?;
    harness
        .wait_for(
            "replacement worker stopped",
            Duration::from_secs(15),
            || async {
                Ok(!sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM nodes WHERE name=$1 AND lease_expires_at>now())",
                )
                .bind(&node)
                .fetch_one(&harness.pool)
                .await?)
            },
        )
        .await?;
    harness.cleanup().await
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_server_queue_tuning_update_applies_to_active_sample_task() -> anyhow::Result<()>
{
    let mut harness = FullStackHarness::new().await?;

    let config = temp_config(
        r#"
name = "queue-tuning-live-update-e2e"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0
timing = { per_sample_seconds = 0.005 }

[[task_queue]]
name = "sample-a"
kind = "sample"
stop_condition = { max_samples = 8192 }
accumulator = { config = "scalar" }
sampler = { config = { kind = "naive_monte_carlo" } }

[sampler_aggregator_runner_params]
performance_snapshot_interval_ms = 100
min_tick_time_ms = 10
frontend_sync_interval_ms = 100

[sampler_aggregator_runner_params.queue]

target_batch_eval_ms = 50.0
max_batch_size = 32

max_batches_per_tick = 8
max_insert_bundle_size = 8
max_concurrent_insert_tasks = 2
completed_batch_fetch_limit = 64
"#,
    );

    harness.add_run(&config);
    let run_id = harness.run_id("queue-tuning-live-update-e2e").await?;
    let task_id: i64 = sqlx::query_scalar(
        "SELECT id FROM run_tasks WHERE run_id = $1 AND name = 'sample-a' LIMIT 1",
    )
    .bind(run_id)
    .fetch_one(&harness.pool)
    .await?;

    let password = "operator-secret";
    let password_hash = hash_password_for_tests(password);
    let server_url = harness
        .start_server_with_auth((&password_hash, "test-session-secret"))
        .await?;

    let login = http_post_json(
        &server_url,
        "/api/auth/login",
        json!({ "password": password }),
        None,
    )
    .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or("").to_string())
        .ok_or_else(|| anyhow::anyhow!("missing session cookie"))?;

    harness.start_nodes(&["w-1", "w-2"]).await?;

    let assign_sampler = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_assign","name":"w-1","run":run_id.to_string(),"role":"sampler_aggregator"}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(assign_sampler.status(), reqwest::StatusCode::OK);

    let assign_eval = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_assign","name":"w-2","run":run_id.to_string(),"role":"evaluator"}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(assign_eval.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "sample task becomes active",
            Duration::from_secs(20),
            || {
                let pool = harness.pool.clone();
                async move {
                    let state: Option<String> = sqlx::query_scalar(
                        "SELECT state FROM run_tasks WHERE run_id = $1 AND name = 'sample-a'",
                    )
                    .bind(run_id)
                    .fetch_optional(&pool)
                    .await?;
                    Ok(state.as_deref() == Some("active"))
                }
            },
        )
        .await?;

    harness
        .wait_for(
            "initial sampler diagnostics persisted",
            Duration::from_secs(20),
            || {
                let pool = harness.pool.clone();
                async move {
                    let diag: Option<JsonValue> = sqlx::query_scalar(
                        r#"
                    SELECT metrics
                    FROM sampler_aggregator_performance_latest
                    WHERE run_id = $1 AND worker_id = 'w-1'
                    "#,
                    )
                    .bind(run_id)
                    .fetch_optional(&pool)
                    .await?;
                    let Some(diag) = diag else {
                        return Ok(false);
                    };
                    Ok(diag["queue_config"]["target_batch_eval_ms"].as_f64() == Some(50.0))
                }
            },
        )
        .await?;

    let update = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"task","run":run_id.to_string(),"action":{"action":"tune","id":task_id,
            "queue_tuning": {

                "target_batch_eval_ms": 500.0,
                "fixed_batch_size": 24,
                "max_batch_size": 256,
                "max_generation_size": 256
            }
        }}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(update.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "updated queue tuning reflected in active task payload",
            Duration::from_secs(20),
            || {
                let pool = harness.pool.clone();
                async move {
                    let task: JsonValue = sqlx::query_scalar(
                        "SELECT task FROM run_tasks WHERE run_id = $1 AND id = $2",
                    )
                    .bind(run_id)
                    .bind(task_id)
                    .fetch_one(&pool)
                    .await?;
                    Ok(
                        task["queue_tuning"]["fixed_batch_size"].as_u64() == Some(24)
                            && task["queue_tuning"]["target_batch_eval_ms"].as_f64() == Some(500.0)
                            && task["queue_tuning"]["max_generation_size"].as_u64() == Some(256),
                    )
                }
            },
        )
        .await?;

    harness
        .wait_for(
            "updated queue tuning reflected in live runner diagnostics",
            Duration::from_secs(20),
            || {
                let pool = harness.pool.clone();
                async move {
                    let diag: Option<JsonValue> = sqlx::query_scalar(
                        r#"
                        SELECT metrics
                        FROM sampler_aggregator_performance_latest
                        WHERE run_id = $1 AND worker_id = 'w-1'
                        "#,
                    )
                    .bind(run_id)
                    .fetch_optional(&pool)
                    .await?;
                    let Some(diag) = diag else {
                        return Ok(false);
                    };
                    Ok(
                        diag["queue_config"]["target_batch_eval_ms"].as_f64() == Some(500.0)
                            && diag["queue_config"]["fixed_batch_size"].as_u64() == Some(24)
                            && diag["queue_config"]["max_generation_size"].as_u64() == Some(256),
                    )
                }
            },
        )
        .await?;

    harness.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_cli_removes_child_runs_with_parent() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    harness
        .start_nodes(&["delete-family-s", "delete-family-e"])
        .await?;

    let config = temp_config(
        r#"
kind = "parameter_scan"
name = "delete-parent-run-e2e"
max_concurrent_runs = 1

[[parameters]]
name = "scale"
values = [
    1,
]

[measurement]
source_task = "sample"

[child]
run = '''
name = "delete-child-run-$(scale:1)"

[evaluator]
kind = "unit"
continuous_dims = 1
discrete_dims = 0

[evaluator.timing]
per_sample_seconds = 0.02

[[task_queue]]
name = "sample"
kind = "sample"

[task_queue.stop_condition]
max_samples = 1000000

[task_queue.measurement]
selection = { kind = 'all_component_means' }

[task_queue.accumulator]
config = "scalar"

[task_queue.sampler.config]
kind = "naive_monte_carlo"
'''
"#,
    );

    harness.add_run(&config);
    let parent_run_id = harness.run_id("delete-parent-run-e2e").await?;

    harness
        .cli()
        .args(["run", "start", &parent_run_id.to_string()])
        .assert()
        .success();

    harness
        .wait_for(
            "scan child run exists before parent delete",
            Duration::from_secs(30),
            || async {
                let child_count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE parent_run_id = $1")
                        .bind(parent_run_id)
                        .fetch_one(&harness.pool)
                        .await?;
                let active: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes n JOIN runs r ON r.id=n.active_run_id WHERE r.parent_run_id=$1")
                    .bind(parent_run_id).fetch_one(&harness.pool).await?;
                Ok(child_count == 1 && active == 2)
            },
        )
        .await?;

    let child_run_id: i32 = sqlx::query_scalar(
        r#"
        SELECT id
        FROM runs
        WHERE parent_run_id = $1
          AND spawn_kind = 'parameter_scan'
        "#,
    )
    .bind(parent_run_id)
    .fetch_one(&harness.pool)
    .await?;

    harness
        .cli()
        .args(["run", "remove", "--yes", &parent_run_id.to_string()])
        .assert()
        .success();

    harness
        .wait_for(
            "parent delete removes child runs and assignments",
            Duration::from_secs(15),
            || async {
                let remaining_runs: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*)
                    FROM runs
                    WHERE id = $1 OR id = $2 OR parent_run_id = $1
                    "#,
                )
                .bind(parent_run_id)
                .bind(child_run_id)
                .fetch_one(&harness.pool)
                .await?;
                let remaining_assignments: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*)
                    FROM nodes
                    WHERE desired_run_id IN ($1, $2)
                       OR active_run_id IN ($1, $2)
                    "#,
                )
                .bind(parent_run_id)
                .bind(child_run_id)
                .fetch_one(&harness.pool)
                .await?;
                Ok(remaining_runs == 0 && remaining_assignments == 0)
            },
        )
        .await?;

    harness.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_server_run_removal_handles_long_deletes_and_rolls_back_failures()
-> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    let result: anyhow::Result<()> = async {
        for name in ["large-parent", "large-child", "large-grandchild", "keep-run"] {
            harness.add_run(&temp_config(&format!("name = \"{name}\"\n")));
        }
        let parent = harness.run_id("large-parent").await?;
        let child = harness.run_id("large-child").await?;
        let grandchild = harness.run_id("large-grandchild").await?;
        let keep = harness.run_id("keep-run").await?;
        sqlx::query("UPDATE runs SET parent_run_id=$1 WHERE id=$2").bind(parent).bind(child).execute(&harness.pool).await?;
        sqlx::query("UPDATE runs SET parent_run_id=$1 WHERE id=$2").bind(child).bind(grandchild).execute(&harness.pool).await?;
        for (run, count) in [(child, 2048), (grandchild, 2048), (keep, 1)] {
            let task: i64 = sqlx::query_scalar("INSERT INTO run_tasks (run_id,name,sequence_nr,task,task_toml,state) VALUES ($1,'training',1,'{\"kind\":\"sample\",\"publish_result\":false,\"stop_condition\":{\"max_samples\":4096}}','', 'failed') RETURNING id")
                .bind(run).fetch_one(&harness.pool).await?;
            sqlx::query("INSERT INTO batches (run_id,task_id,batch_size,status) SELECT $1,$2,1,'completed' FROM generate_series(1,$3)")
                .bind(run).bind(task).bind(count).execute(&harness.pool).await?;
            sqlx::query("INSERT INTO batch_inputs (batch_id,latent_batch) SELECT id,decode(repeat('ab',1024),'hex') FROM batches WHERE run_id=$1")
                .bind(run).execute(&harness.pool).await?;
            sqlx::query("INSERT INTO batch_results (batch_id,accumulator_payload,completed_at) SELECT id,convert_to(repeat('x',4096),'UTF8'),now() FROM batches WHERE run_id=$1")
                .bind(run).execute(&harness.pool).await?;
            sqlx::query("INSERT INTO run_sampler_checkpoints (run_id,task_id,sampler_checkpoint) VALUES ($1,$2,'{}')")
                .bind(run).bind(task).execute(&harness.pool).await?;
        }
        sqlx::raw_sql(&format!(r#"
            CREATE TABLE removal_fault (fail boolean NOT NULL);
            INSERT INTO removal_fault VALUES (true);
            CREATE FUNCTION exercise_run_removal() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF OLD.id = {parent} THEN
                    IF (SELECT fail FROM removal_fault) THEN
                        RAISE EXCEPTION 'injected run removal failure';
                    END IF;
                    -- Exceed both normal 30-second deadlines while HTTP polling
                    -- must stay responsive and the controller lock must survive.
                    PERFORM pg_sleep(31);
                END IF;
                RETURN OLD;
            END;
            $$;
            CREATE TRIGGER exercise_run_removal BEFORE DELETE ON runs
            FOR EACH ROW EXECUTE FUNCTION exercise_run_removal();
        "#)).execute(&harness.pool).await?;
        let server_url = harness.start_server().await?;
        let cookie = login_cookie(&server_url).await?;
        let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
        let delete_url = format!("{server_url}/api/v1/manage");
        let remove = json!({"operation":"run_remove","runs":[parent.to_string()],"all":false,"dry_run":false});
        let response = client.post(&delete_url).header("content-type","application/json").body(remove.to_string()).header("Cookie", &cookie).send().await?;
        anyhow::ensure!(response.status() == reqwest::StatusCode::OK);
        let failed: JsonValue = serde_json::from_str(&response.text().await?)?;
        let failed = failed["operations"][0].clone();
        let failed_url = json!({"operation":"run_removal_status","operation_id":failed["operation_id"]});
        harness.wait_for("failed removal reported to dashboard", Duration::from_secs(10), || async {
            let status: JsonValue = serde_json::from_str(&client.post(&delete_url).header("content-type","application/json").body(failed_url.to_string()).header("Cookie", &cookie).send().await?.error_for_status()?.text().await?)?;
            if status["status"] == "running" { return Ok(false); }
            anyhow::ensure!(status["status"] == "failed" && status["error"].as_str().unwrap().contains("injected run removal failure"), "unexpected result: {status}");
            Ok(true)
        }).await?;
        let counts: (i64,i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM runs),(SELECT count(*) FROM batches),(SELECT count(*) FROM batch_inputs),(SELECT count(*) FROM batch_results),(SELECT count(*) FROM run_sampler_checkpoints)")
            .fetch_one(&harness.pool).await?;
        anyhow::ensure!(counts == (4,4097,4097,4097,3), "failed deletion lost data: {counts:?}");
        sqlx::query("UPDATE removal_fault SET fail=false").execute(&harness.pool).await?;
        let response = client.post(&delete_url).header("content-type","application/json").body(remove.to_string()).header("Cookie", &cookie).send().await?;
        anyhow::ensure!(response.status() == reqwest::StatusCode::OK);
        let operation: JsonValue = serde_json::from_str(&response.text().await?)?;
        let operation = operation["operations"][0].clone();
        anyhow::ensure!(operation["operation_id"] != failed["operation_id"]);
        let status_url = json!({"operation":"run_removal_status","operation_id":operation["operation_id"]});
        harness.wait_for("slow database deletion started", Duration::from_secs(10), || async {
            Ok(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='PgSleep')")
                .fetch_one(&harness.pool).await?)
        }).await?;
        let lock_owned: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid WHERE a.datname=current_database() AND a.wait_event='PgSleep' AND l.locktype='advisory' AND l.classid=1196245588 AND l.objid=1 AND l.granted)")
            .fetch_one(&harness.pool).await?;
        anyhow::ensure!(lock_owned, "deletion must use the transaction that owns the controller lock");
        let duplicate: JsonValue = serde_json::from_str(&client.post(&delete_url).header("content-type","application/json").body(remove.to_string()).header("Cookie", &cookie).send().await?.error_for_status()?.text().await?)?;
        let duplicate = duplicate["operations"][0].clone();
        anyhow::ensure!(duplicate["operation_id"] == operation["operation_id"]);
        harness.wait_for("long dashboard deletion completed", Duration::from_secs(45), || async {
            let status: JsonValue = serde_json::from_str(&client.post(&delete_url).header("content-type","application/json").body(status_url.to_string()).header("Cookie", &cookie).send().await?.error_for_status()?.text().await?)?;
            anyhow::ensure!(status["status"] != "failed", "deletion failed: {status}");
            Ok(status["status"] == "completed")
        }).await?;
        let remaining: Vec<i32> = sqlx::query_scalar("SELECT id FROM runs ORDER BY id").fetch_all(&harness.pool).await?;
        anyhow::ensure!(remaining == vec![keep], "unrelated run was removed: {remaining:?}");
        let counts: (i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM batches),(SELECT count(*) FROM batch_inputs),(SELECT count(*) FROM batch_results),(SELECT count(*) FROM run_sampler_checkpoints)")
            .fetch_one(&harness.pool).await?;
        anyhow::ensure!(counts == (1,1,1,1), "unexpected remaining payloads: {counts:?}");
        Ok(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_server_run_removal_outlives_http_requests() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;
    for name in ["delete-parent", "delete-child", "keep-run"] {
        harness.add_run(&temp_config(&format!("name = \"{name}\"\n")));
    }
    let parent_id = harness.run_id("delete-parent").await?;
    let child_id = harness.run_id("delete-child").await?;
    let keep_id = harness.run_id("keep-run").await?;
    sqlx::query("UPDATE runs SET parent_run_id = $1 WHERE id = $2")
        .bind(parent_id)
        .bind(child_id)
        .execute(&harness.pool)
        .await?;
    sqlx::query(
        "INSERT INTO nodes (name, uuid, lease_expires_at) VALUES ('history-worker', 'history-worker', now() - interval '1 second')",
    )
    .execute(&harness.pool)
    .await?;
    sqlx::query(
        "INSERT INTO run_telemetry_workers (run_id, worker_id) VALUES ($1, 'history-worker')",
    )
    .bind(child_id)
    .execute(&harness.pool)
    .await?;
    sqlx::query(
        "INSERT INTO evaluator_performance_latest (id, run_id, worker_id) VALUES (0, $1, 'history-worker')",
    )
    .bind(child_id)
    .execute(&harness.pool)
    .await?;

    let server_url = harness.start_server().await?;
    let cookie = login_cookie(&server_url).await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let delete_url = format!("{server_url}/api/v1/manage");
    let remove = json!({"operation":"run_remove","runs":[parent_id.to_string()],"all":false,"dry_run":false});
    assert_eq!(
        client
            .post(&delete_url)
            .header("content-type", "application/json")
            .body(remove.to_string())
            .send()
            .await?
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // Hold the history cascade indefinitely: submission and status requests must
    // still finish before the HTTP client's short timeout.
    let mut blocker = harness.pool.begin().await?;
    sqlx::query("LOCK TABLE evaluator_performance_latest IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let response = client
        .post(&delete_url)
        .header("content-type", "application/json")
        .body(remove.to_string())
        .header("Cookie", &cookie)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let operation: JsonValue = serde_json::from_str(&response.text().await?)?;
    let operation = operation["operations"][0].clone();
    assert_eq!(operation["status"], "running");
    let operation_id = operation["operation_id"].as_str().unwrap();
    let status_url = json!({"operation":"run_removal_status","operation_id":operation_id});

    let duplicate = client
        .post(&delete_url)
        .header("content-type", "application/json")
        .body(remove.to_string())
        .header("Cookie", &cookie)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let duplicate: JsonValue = serde_json::from_str(&duplicate)?;
    let duplicate = duplicate["operations"][0].clone();
    assert_eq!(duplicate["operation_id"], operation["operation_id"]);
    assert_eq!(
        client
            .post(&delete_url)
            .header("content-type", "application/json")
            .body(status_url.to_string())
            .send()
            .await?
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let pending = client
        .post(&delete_url)
        .header("content-type", "application/json")
        .body(status_url.to_string())
        .header("Cookie", &cookie)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let pending: JsonValue = serde_json::from_str(&pending)?;
    assert_eq!(pending["status"], "running");
    assert_eq!(harness.run_id("delete-parent").await?, parent_id);
    blocker.rollback().await?;

    harness
        .wait_for("background deletion", Duration::from_secs(10), || async {
            let status = client
                .post(&delete_url)
                .header("content-type", "application/json")
                .body(status_url.to_string())
                .header("Cookie", &cookie)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let status: JsonValue = serde_json::from_str(&status)?;
            anyhow::ensure!(status["status"] != "failed", "deletion failed: {status}");
            Ok(status["status"] == "completed")
        })
        .await?;
    let remaining: Vec<i32> = sqlx::query_scalar("SELECT id FROM runs ORDER BY id")
        .fetch_all(&harness.pool)
        .await?;
    assert_eq!(remaining, vec![keep_id]);
    let history_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM evaluator_performance_latest")
            .fetch_one(&harness.pool)
            .await?;
    assert_eq!(history_count, 0);

    // Operations are local to the server; after a restart, instruct the client
    // to refresh rather than falsely reporting success or waiting forever.
    harness.kill_child("control").await?;
    let restarted_url = harness.start_server().await?;
    let restarted_cookie = login_cookie(&restarted_url).await?;
    let response = client
        .post(format!("{restarted_url}/api/v1/manage"))
        .header("content-type", "application/json")
        .body(json!({"operation":"run_removal_status","operation_id":operation_id}).to_string())
        .header("Cookie", restarted_cookie)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response.text().await?.contains("inspect the run list"));
    harness.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_server_auth_protects_pause_endpoint() -> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;

    let config = temp_config("name = \"auth-e2e\"\n");
    harness.add_run(&config);
    let run_id = harness.run_id("auth-e2e").await?;

    harness.start_node("w-1").await?;
    harness.assign_node("w-1", "evaluator", "auth-e2e");

    harness
        .wait_for(
            "node assigned for auth test",
            Duration::from_secs(10),
            || async {
                let state = harness.node_state("w-1").await?;
                Ok(state.0 == Some(run_id) && state.1.as_deref() == Some("evaluator"))
            },
        )
        .await?;

    let password = "operator-secret";
    let password_hash = hash_password_for_tests(password);
    let server_url = harness
        .start_server_with_auth((&password_hash, "test-session-secret"))
        .await?;

    let unauthenticated_read = reqwest::get(format!("{server_url}/api/runs")).await?;
    assert_eq!(
        unauthenticated_read.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    let unauthorized = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"run_pause","runs":[run_id.to_string()],"all":false}),
        None,
    )
    .await?;
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    let login = http_post_json(
        &server_url,
        "/api/auth/login",
        json!({ "password": password }),
        None,
    )
    .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or("").to_string())
        .ok_or_else(|| anyhow::anyhow!("missing session cookie"))?;

    let authenticated_read = http_get_with_cookie(&server_url, "/api/runs", &cookie).await?;
    assert!(authenticated_read.contains("\"run_name\":\"auth-e2e\""));
    assert!(authenticated_read.contains("\"queue_tuning_defaults\":"));
    for omitted_field in [
        "run_toml",
        "provenance",
        "integration_params",
        "domain",
        "target",
    ] {
        assert!(!authenticated_read.contains(&format!("\"{omitted_field}\":")));
    }

    // Server state is reconstructed from PostgreSQL; existing signed sessions
    // and independently running nodes remain usable after the server is killed.
    harness.kill_child("control").await?;
    let server_url = harness
        .start_server_with_auth((&password_hash, "test-session-secret"))
        .await?;
    let nodes = http_get_with_cookie(&server_url, "/api/workers?state=live", &cookie).await?;
    assert!(nodes.contains("\"node_name\":\"w-1\""));
    assert!(
        http_get_with_cookie(&server_url, "/api/runs", &cookie)
            .await?
            .contains("auth-e2e")
    );

    let pause = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"run_pause","runs":[run_id.to_string()],"all":false}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(pause.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "authenticated pause clears desired assignment",
            Duration::from_secs(10),
            || async {
                let state = harness.node_state("w-1").await?;
                Ok(state.0.is_none() && state.1.is_none())
            },
        )
        .await?;

    let assign = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_assign","name":"w-1","run":run_id.to_string(),"role":"evaluator"}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(assign.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "authenticated assign restores desired assignment",
            Duration::from_secs(10),
            || async {
                let state = harness.node_state("w-1").await?;
                Ok(state.0 == Some(run_id) && state.1.as_deref() == Some("evaluator"))
            },
        )
        .await?;

    harness.start_node("w-2").await?;
    let auto_assign = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"run_start","run":run_id.to_string(), "max_evaluators": 1 }),
        Some(&cookie),
    )
    .await?;
    assert_eq!(auto_assign.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "authenticated auto-assign sets desired assignments",
            Duration::from_secs(10),
            || async {
                let w1 = harness.node_state("w-1").await?;
                let w2 = harness.node_state("w-2").await?;
                Ok(
                    (w1.0 == Some(run_id) && w1.1.as_deref() == Some("sampler_aggregator"))
                        || (w2.0 == Some(run_id) && w2.1.as_deref() == Some("sampler_aggregator")),
                )
            },
        )
        .await?;

    let unassign = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_unassign","name":"w-1"}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(unassign.status(), reqwest::StatusCode::OK);

    harness
        .wait_for(
            "authenticated unassign clears desired assignment",
            Duration::from_secs(10),
            || async {
                let state = harness.node_state("w-1").await?;
                Ok(state.0.is_none() && state.1.is_none())
            },
        )
        .await?;

    let stop = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_stop","names":["w-1"],"all":false,"idle":false}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(stop.status(), reqwest::StatusCode::OK);
    let stop_body: JsonValue = serde_json::from_str(&stop.text().await?)?;
    assert_eq!(stop_body[0]["node_name"].as_str(), Some("w-1"));
    assert_eq!(stop_body[0]["rows_updated"].as_u64(), Some(1));

    harness
        .wait_for(
            "authenticated stop expires node lease",
            Duration::from_secs(10),
            || async {
                let live: bool = sqlx::query_scalar(
                    "SELECT lease_expires_at > now() FROM nodes WHERE name = 'w-1'",
                )
                .fetch_one(&harness.pool)
                .await?;
                Ok(!live)
            },
        )
        .await?;

    harness.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local postgres with CREATE DATABASE privilege"]
async fn full_stack_server_queues_node_launch_requests_when_local_spawn_disabled()
-> anyhow::Result<()> {
    let mut harness = FullStackHarness::new().await?;

    let password = "operator-secret";
    let password_hash = hash_password_for_tests(password);
    let server_url = harness
        .start_server_with_auth_and_local_spawn((&password_hash, "test-session-secret"), false)
        .await?;

    let login = http_post_json(
        &server_url,
        "/api/auth/login",
        json!({ "password": password }),
        None,
    )
    .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or("").to_string())
        .ok_or_else(|| anyhow::anyhow!("missing session cookie"))?;

    let response = http_post_json(
        &server_url,
        "/api/v1/manage",
        json!({"operation":"worker_launch","source":{"kind":"new",
            "count": 2,
            "name_prefix": "queued-w",
            "args": {
                "partition": "epyc2"
            }
        }}),
        Some(&cookie),
    )
    .await
    .map_err(|err| anyhow::anyhow!("node launch request failed: {err}"))?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: JsonValue = serde_json::from_str(&response.text().await?)?;
    let request_id = body["request_ids"][0].as_str().unwrap().to_owned();
    let request: JsonValue = serde_json::from_str(
        &http_post_json(
            &server_url,
            "/api/v1/manage",
            json!({"operation":"worker_requests","id":request_id.parse::<i64>()?}),
            Some(&cookie),
        )
        .await?
        .error_for_status()?
        .text()
        .await?,
    )?;
    assert_eq!(request["state"].as_str(), Some("pending"));
    assert_eq!(request["backend"].as_str(), Some("external"));
    assert_eq!(request["requested_count"].as_u64(), Some(2));
    assert_eq!(request["name_prefix"].as_str(), None);
    assert_eq!(
        request["args"]["groups"][0]["name_prefix"].as_str(),
        Some("queued-w")
    );
    assert_eq!(request["args"]["partition"].as_str(), Some("epyc2"));

    let node_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE lease_expires_at > now()")
            .fetch_one(&harness.pool)
            .await
            .map_err(|err| anyhow::anyhow!("node count query failed: {err}"))?;
    assert_eq!(node_count, 0);

    let request_id_i64 = request_id
        .parse::<i64>()
        .map_err(|err| anyhow::anyhow!("invalid launch request id: {err}"))?;
    let (state, backend): (String, String) =
        sqlx::query_as("SELECT state, backend FROM node_launch_requests WHERE id = $1")
            .bind(request_id_i64)
            .fetch_one(&harness.pool)
            .await
            .map_err(|err| anyhow::anyhow!("launch request query failed: {err}"))?;
    assert_eq!(state, "pending");
    assert_eq!(backend, "external");

    let claim_response = http_post_json(
        &server_url,
        "/api/node-launch-requests/claim-external",
        json!({"launcher_id":"e2e-launcher"}),
        Some(&cookie),
    )
    .await?;
    assert_eq!(claim_response.status(), reqwest::StatusCode::OK);
    let claim_body: JsonValue = serde_json::from_str(&claim_response.text().await?)?;
    assert_eq!(
        claim_body["request"]["id"].as_str(),
        Some(request_id.as_str())
    );
    assert_eq!(claim_body["request"]["state"].as_str(), Some("starting"));

    let token = claim_body["request"]["lease_token"].as_str().unwrap();
    for (name, job_id) in [("queued-w-1", "101"), ("queued-w-2", "102")] {
        for state in ["submitting", "submitted"] {
            let response = http_post_json(
                &server_url,
                &format!("/api/node-launch-requests/{request_id}/progress"),
                json!({"lease_token":token,"node_name":name,"state":state,
                    "job_id":(state=="submitted").then_some(job_id)}),
                Some(&cookie),
            )
            .await?;
            assert_eq!(response.status(), reqwest::StatusCode::OK);
        }
    }

    harness.start_nodes(&["queued-w-1", "queued-w-2"]).await?;
    harness
        .wait_for(
            "launch request is fulfilled after workers connect",
            Duration::from_secs(10),
            || async {
                let body = http_post_json(
                    &server_url,
                    "/api/v1/manage",
                    json!({"operation":"worker_requests"}),
                    Some(&cookie),
                )
                .await?
                .error_for_status()?
                .text()
                .await?;
                let body: JsonValue = serde_json::from_str(&body)?;
                let state = body
                    .as_array()
                    .and_then(|items| {
                        items
                            .iter()
                            .find(|item| item["id"].as_str() == Some(request_id.as_str()))
                    })
                    .and_then(|item| item["state"].as_str());
                Ok(state == Some("fulfilled"))
            },
        )
        .await?;

    harness.cleanup().await?;
    Ok(())
}
