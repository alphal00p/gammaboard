//! On-demand campaign views. Numerical reduction happens here, never in the browser.
mod diagnostics;
mod overview;
use super::*;
use crate::core::{IntegrationCampaignAllocationSpec, IntegrationCampaignStopCondition};
use serde_json::{Value, json};
#[derive(Default, Deserialize, Serialize)]
pub(super) struct CampaignQuery {
    #[serde(default = "settings_section")]
    section: String,
    group: Option<String>,
    // URL values need typed deserialization at this level. Serde flatten
    // buffers them as strings, bypassing serde_urlencoded's numeric parsing.
    window_seconds: Option<f64>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    node_name: Option<String>,
    if_revision: Option<String>,
    before_edit: Option<i64>,
}
impl CampaignQuery {
    fn range(&self) -> performance_panels::history::RangeQuery {
        performance_panels::history::RangeQuery {
            window_seconds: self.window_seconds,
            task_id: None,
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            node_name: self.node_name.clone(),
            if_revision: self.if_revision.clone(),
            context: false,
            view: None,
        }
    }
}
fn settings_section() -> String {
    "settings".into()
}

pub(super) async fn get(
    State(state): State<AppState>,
    AxumPath((run, task)): AxumPath<(i32, i64)>,
    Query(query): Query<CampaignQuery>,
) -> Result<Json<Value>, ApiError> {
    if ![
        "settings",
        "activity",
        "children",
        "edit_history",
        "overview",
        "diagnostics",
    ]
    .contains(&query.section.as_str())
    {
        return Err(ApiError::BadRequest("Unknown campaign section".into()));
    }
    let range = query.range();
    range.validate()?;
    if query.section == "activity" {
        return json_response(activity(&state.store, run, task).await?);
    }
    if query.section == "overview" {
        return json_response(overview::load(&state.store, run, task, &range).await?);
    }
    if query.section == "diagnostics" {
        return json_response(
            diagnostics::load_resource(
                &state.store,
                run,
                task,
                query.group.as_deref(),
                query.if_revision.as_deref(),
            )
            .await?,
        );
    }
    let task = load_run_task(&state.store, run, task).await?;
    if !matches!(task.task, RunTaskSpec::IntegrationCampaign { .. }) {
        return Err(ApiError::BadRequest(
            "Task is not an integration campaign".into(),
        ));
    }
    if query.section == "edit_history" {
        let (operations, older) = state
            .store
            .campaign_edit_history(task.id, query.before_edit)
            .await?;
        return json_response(json!({"operations":operations,"older_edits":older}));
    }
    if query.section == "children" {
        let mut result = state.store.campaign_children_editor(run, task.id).await?;
        result["state"] = json!(task.state);
        return json_response(result);
    }
    if query.section == "settings" {
        let mut value = metadata(&state.store, run, &task).await?;
        value["configuration_revision"] =
            activity(&state.store, run, task.id).await?["configuration_revision"].clone();
        value["poll_after_ms"] = Value::Null;
        return json_response(value);
    }
    unreachable!("all campaign sections handled")
}

/// Status and eligibility without loading child definitions/configurations.
async fn activity(store: &PgStore, run: i32, task: i64) -> Result<Value, ApiError> {
    let parent: Option<(String,i64,Value)> = sqlx::query_as("SELECT state,definition_revision,jsonb_build_object('selected_child_run_ids',COALESCE(controller_output->'selected_child_run_ids','[]'::jsonb)) FROM run_tasks WHERE id=$1 AND run_id=$2 AND kind='integration_campaign'")
        .bind(task).bind(run).fetch_optional(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let Some((state, definition, controller)) = parent else {
        return Err(ApiError::NotFound("Campaign task not found".into()));
    };
    let children:Vec<Value>=sqlx::query_scalar(r#"SELECT jsonb_build_object('run_id',r.id,'run_name',r.name,'label',r.spawn_label,
        'tasks',COALESCE((SELECT jsonb_agg(jsonb_build_object('id',t.id::text,'name',t.name,'state',t.state,
            'definition_revision',t.definition_revision,'publish_result',COALESCE((t.task->>'publish_result')::bool,true)) ORDER BY t.sequence_nr)
            FROM run_tasks t WHERE t.run_id=r.id AND t.kind='sample'),'[]'))
        FROM runs r WHERE r.parent_task_id=$1 AND r.parent_run_id=$2 AND r.spawn_kind='integration_campaign' ORDER BY r.id"#)
        .bind(task).bind(run).fetch_all(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let definitions = children
        .iter()
        .map(|c| {
            json!([
                c["run_id"],
                c["run_name"],
                c["label"],
                c["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| json!([t["id"], t["definition_revision"]]))
                    .collect::<Vec<_>>()
            ])
        })
        .collect::<Vec<_>>();
    let counts:(i64,i64)=sqlx::query_as("SELECT count(*) FILTER(WHERE desired_role='sampler_aggregator'),count(*) FILTER(WHERE desired_role='evaluator') FROM nodes WHERE lease_expires_at>now() AND (desired_run_id=$1 OR desired_run_id IN(SELECT id FROM runs WHERE parent_task_id=$2))")
        .bind(run).bind(task).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let reserved:i64=sqlx::query_scalar("SELECT COALESCE(sum(granted_samples),0)::bigint FROM campaign_sample_budgets WHERE campaign_task_id=$1")
        .bind(task).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    Ok(
        json!({"state":state,"children":children,"samplers":counts.0,"evaluators":counts.1,"reserved_samples":reserved,
        "controller_output":controller,"configuration_revision":super::resources::revision(&(definition,definitions)),
        "poll_after_ms":super::resources::polling::CHILD_ACTIVITY_MS}),
    )
}

async fn metadata(store: &PgStore, run: i32, task: &RunTask) -> Result<Value, ApiError> {
    let rows: Vec<Value> = sqlx::query_scalar(r#"
        SELECT jsonb_build_object('run_id',r.id,'run_name',r.name,'label',r.spawn_label,
            'defaults',r.integration_params#>'{sampler_aggregator_runner_params,queue}',
            'tasks',COALESCE((SELECT jsonb_agg(jsonb_build_object('id',t.id::text,'name',t.name,'state',t.state,
                'publish_result',COALESCE((t.task->>'publish_result')::bool,true),'queue_tuning',t.task->'queue_tuning') ORDER BY t.sequence_nr)
                FROM run_tasks t WHERE t.run_id=r.id AND t.task->>'kind'='sample'),'[]'))
        FROM runs r WHERE r.parent_run_id=$1 AND r.parent_task_id=$2 AND r.spawn_kind='integration_campaign' ORDER BY r.id
    "#).bind(run).bind(task.id).fetch_all(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let RunTaskSpec::IntegrationCampaign {
        children,
        allocation,
        ..
    } = &task.task
    else {
        unreachable!()
    };
    let children = children
        .iter()
        .map(|child| {
            let mut row = rows
                .iter()
                .find(|r| r["label"] == child.name)
                .cloned()
                .unwrap_or(json!({"label":child.name,"run_id":null,"tasks":[]}));
            row["coefficient"] = json!(child.coefficient);
            row
        })
        .collect::<Vec<_>>();
    let counts: (i64,i64)=sqlx::query_as(r#"SELECT count(*) FILTER(WHERE desired_role='sampler_aggregator'),count(*) FILTER(WHERE desired_role='evaluator')
        FROM nodes WHERE lease_expires_at>now() AND (desired_run_id=$1 OR desired_run_id IN (SELECT id FROM runs WHERE parent_run_id=$1 AND parent_task_id=$2))"#)
        .bind(run).bind(task.id).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let reserved: i64=sqlx::query_scalar("SELECT COALESCE(sum(granted_samples),0)::bigint FROM campaign_sample_budgets WHERE campaign_task_id=$1")
        .bind(task.id).fetch_one(store.pool()).await.map_err(crate::core::StoreError::from)?;
    let rules: Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('child',child_label,'scope',task_scope,'patch',patch) FROM campaign_queue_tuning_rules WHERE campaign_task_id=$1 ORDER BY updated_at,id")
        .bind(task.id).fetch_all(store.pool()).await.map_err(crate::core::StoreError::from)?;
    Ok(
        json!({"run_id":run,"task_id":task.id.to_string(),"state":task.state,"settings":crate::stores::pg_store::campaign::settings(&task.task),
        "children":children,"rules":rules,"reserved_samples":reserved,"samplers":counts.0,"evaluators":counts.1,
        "capacity":allocation.max_active_runs.min(counts.0 as usize).min(counts.1 as usize/allocation.min_evaluators_per_run),
        "controller_output":task.controller_output,"poll_after_ms":null}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SchedulingEdit {
    expected: Value,
    allocation: IntegrationCampaignAllocationSpec,
    stop_condition: IntegrationCampaignStopCondition,
}
pub(super) async fn scheduling(
    state: &AppState,
    run: i32,
    task: i64,
    edit: SchedulingEdit,
) -> Result<Value, ApiError> {
    state
        .store
        .update_campaign_scheduling(
            run,
            task,
            edit.expected,
            edit.allocation,
            edit.stop_condition,
        )
        .await?;
    tracing::info!(
        source = "control",
        action = "campaign_scheduling",
        run_id = run,
        task_id = task,
        "campaign scheduling updated"
    );
    Ok(json!({"updated":true}))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TuningEdit {
    children: Vec<String>,
    scope: String,
    patch: Value,
}
pub(super) async fn tuning(
    state: &AppState,
    run: i32,
    task: i64,
    edit: TuningEdit,
) -> Result<Value, ApiError> {
    let result = state
        .store
        .update_campaign_queue_tuning(run, task, &edit.children, &edit.scope, edit.patch)
        .await?;
    tracing::info!(
        source = "control",
        action = "campaign_queue_tuning",
        run_id = run,
        task_id = task,
        "campaign queue tuning updated"
    );
    Ok(result)
}

pub(super) async fn preview_edit(
    state: &AppState,
    run: i32,
    task: i64,
    edit: crate::stores::pg_store::campaign_edits::ChildEdit,
) -> Result<Value, ApiError> {
    state.store.preview_campaign_edit(run, task, &edit).await
}
pub(super) async fn apply_edit(
    state: &AppState,
    run: i32,
    task: i64,
    edit: crate::stores::pg_store::campaign_edits::ChildEdit,
) -> Result<Value, ApiError> {
    let result = state.store.apply_campaign_edit(run, task, edit).await?;
    Ok(result)
}

fn response(source: String, panels: Vec<(&str, panels::PanelState)>) -> Value {
    let mut specs = vec![];
    let mut updates = vec![];
    for (label, panel) in panels {
        let value = serde_json::to_value(panel).unwrap();
        specs.push(json!({"panel_id":value["panel_id"],"label":label,"kind":value["kind"],"history":"none","width":"full"}));
        updates.push(json!({"mode":"replace","panel":value}));
    }
    json!({"source_id":source,"panels":specs,"updates":updates,"poll_after_ms":null})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn campaign_query_parses_numeric_time_windows_from_urls() {
        for (encoded, seconds) in [("30", 30.0), ("300", 300.0), ("30.0", 30.0), ("0.25", 0.25)] {
            let uri = format!("/campaign?section=overview&window_seconds={encoded}")
                .parse()
                .unwrap();
            let Query(query) = Query::<CampaignQuery>::try_from_uri(&uri).unwrap();
            assert_eq!(query.range().window_seconds, Some(seconds));
            query.range().validate().unwrap();
        }
        let uri = "/campaign?section=overview&start_ms=1000&end_ms=2000"
            .parse()
            .unwrap();
        let Query(query) = Query::<CampaignQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(
            (query.range().start_ms, query.range().end_ms),
            (Some(1000), Some(2000))
        );
        query.range().validate().unwrap();

        let uri = "/campaign?section=overview".parse().unwrap();
        let Query(query) = Query::<CampaignQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(query.range().window_seconds, None);
        query.range().validate().unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an isolated migrated postgres database"]
    async fn campaign_views_read_existing_live_and_saved_children_without_new_snapshots() {
        use crate::core::{
            AggregationPublication, AggregationStore, ControlPlaneStore, RunTaskInput, RunTaskStore,
        };
        use crate::evaluation::{GammaLoopAccumulatorState, Point};
        let pool = sqlx::PgPool::connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let store = PgStore::new(pool);
        let parent:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,integration_params) VALUES('campaign-view-test','{}','{\"run_kind\":\"integration_campaign\"}') RETURNING id").fetch_one(store.pool()).await.unwrap();
        let spec:RunTaskSpec=serde_json::from_value(json!({"kind":"integration_campaign","children":[{"name":"A","coefficient":2,"run":"name='a'"},{"name":"B","coefficient":-1,"run":"name='b'"}],"stop_condition":{"max_total_samples":1000}})).unwrap();
        let task = store
            .append_run_tasks(
                parent,
                &[RunTaskInput {
                    name: Some("campaign".into()),
                    task: spec,
                }],
            )
            .await
            .unwrap()
            .remove(0);
        sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at) VALUES('reused-worker','node',now()-interval '1 hour') ON CONFLICT(name) DO NOTHING").execute(store.pool()).await.unwrap();
        for (label, values, active) in [
            ("A", vec![2., 4.], true),
            ("B", vec![1., 1., 1., 5.], false),
        ] {
            let run:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,integration_params,parent_run_id,parent_task_id,spawn_kind,spawn_label) VALUES($1,'{}','{}',$2,$3,'integration_campaign',$1) RETURNING id").bind(label).bind(parent).bind(task.id).fetch_one(store.pool()).await.unwrap();
            let sample:RunTaskSpec=serde_json::from_value(json!({"kind":"sample","publish_result":true,"stop_condition":{"max_samples":100},"evaluator":{"config":{"kind":"unit"}},"sampler":{"config":{"kind":"naive_monte_carlo"}}})).unwrap();
            let child_task = store
                .append_run_tasks(
                    run,
                    &[RunTaskInput {
                        name: Some("infer".into()),
                        task: sample,
                    }],
                )
                .await
                .unwrap()
                .remove(0);
            let mut acc = GammaLoopAccumulatorState::default();
            for value in &values {
                acc.estimate
                    .ingest_vector(&[*value, 0.0], &Point::new(vec![0.5], vec![], 1.0))
                    .unwrap();
            }
            acc.diagnostics.count_total = values.len() as i64;
            acc.diagnostics.total_eval_time_ms = values.len() as f64 * 10.;
            acc.diagnostics.total_integrand_eval_time_ms = values.len() as f64 * 8.;
            let mut raw = serde_json::to_value(AccumulatorState::Gammaloop(Box::new(acc))).unwrap();
            // Invalid histogram payload proves this diagnostic request excludes it before decoding.
            raw["bundle"]["histograms"] =
                json!({"large-unused-histogram":{"intentionally":"not a histogram"}});
            sqlx::query("UPDATE run_tasks SET state=$2,nr_produced_samples=$3,nr_completed_samples=$3 WHERE id=$1").bind(child_task.id).bind(if active {"active"}else{"completed"}).bind(values.len() as i64).execute(store.pool()).await.unwrap();
            sqlx::query(
                "UPDATE runs SET nr_produced_samples=$2,nr_completed_samples=$2 WHERE id=$1",
            )
            .bind(run)
            .bind(values.len() as i64)
            .execute(store.pool())
            .await
            .unwrap();
            if active {
                store
                    .publish_aggregation(
                        run,
                        child_task.id,
                        AggregationPublication {
                            current: raw.clone(),
                            output: None,
                            publish_current: true,
                        },
                        0,
                        100.,
                    )
                    .await
                    .unwrap();
            } else {
                sqlx::query("INSERT INTO run_stage_snapshots(run_id,task_id,name,sequence_nr,queue_empty,observable_state,batch_transforms) VALUES($1,$2,'infer',0,true,$3,'[]')").bind(run).bind(child_task.id).bind(&raw).execute(store.pool()).await.unwrap();
            }
            sqlx::query(
                "INSERT INTO run_telemetry_workers(run_id,worker_id) VALUES($1,'reused-worker')",
            )
            .bind(run)
            .execute(store.pool())
            .await
            .unwrap();
            sqlx::query("INSERT INTO nodes(name,uuid,lease_expires_at,active_run_id,active_role) VALUES('reused-worker','node',now()+interval '1 day',$1,'sampler_aggregator') ON CONFLICT(name) DO UPDATE SET active_run_id=excluded.active_run_id,active_role=excluded.active_role,lease_expires_at=excluded.lease_expires_at").bind(run).execute(store.pool()).await.unwrap();
            for (time, n) in [(100, 0), (110, if active { 20 } else { 40 })] {
                let mut metrics = json!({"epoch":label,"node_uuid":"node","task_id":child_task.id.to_string(),"task_generation":0,"report_sequence":time-99,"epoch_started_at":chrono::DateTime::from_timestamp(100,0),"progress_baseline":0,"completed_samples_total":n,"busy":{"elapsed_seconds":time-100,"compute_seconds":(time-100) as f64*0.2,"io_seconds":0}});
                if n > 0 {
                    metrics["database_traffic"] = json!(crate::database_traffic::Report {
                        epoch: label.into(),
                        started_at: chrono::DateTime::from_timestamp(100, 0).unwrap(),
                        categories: [
                            crate::database_traffic::Counts {
                                sent: n as u64 * 10,
                                ..Default::default()
                            },
                            Default::default(),
                            Default::default(),
                            Default::default()
                        ]
                    });
                }
                crate::stores::performance::record_at(
                    store.pool(),
                    "sampler_aggregator",
                    &crate::core::WorkerPerformanceSnapshot {
                        run_id: run,
                        node_name: "reused-worker".into(),
                        metrics,
                        rss_bytes: None,
                    },
                    chrono::DateTime::from_timestamp(time, 0),
                )
                .await
                .unwrap();
            }
        }
        sqlx::query("UPDATE nodes SET active_run_id=NULL,active_role=NULL,lease_expires_at=now()-interval '1 hour' WHERE name='reused-worker'").execute(store.pool()).await.unwrap();
        let activity_before = activity(&store, parent, task.id).await.unwrap();
        assert_eq!(activity_before["poll_after_ms"], 10000);
        assert_eq!(activity_before["children"].as_array().unwrap().len(), 2);
        assert!(activity_before["children"][0].get("defaults").is_none());
        assert!(
            activity_before["children"][0]["tasks"][0]
                .get("queue_tuning")
                .is_none()
        );
        let child_task: i64 = activity_before["children"][0]["tasks"][0]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        sqlx::query("UPDATE run_tasks SET state='active' WHERE id=$1")
            .bind(child_task)
            .execute(store.pool())
            .await
            .unwrap();
        let activity_after = activity(&store, parent, task.id).await.unwrap();
        assert_eq!(
            activity_before["configuration_revision"],
            activity_after["configuration_revision"]
        );
        sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{stop_condition,max_samples}','101') WHERE id=$1").bind(child_task).execute(store.pool()).await.unwrap();
        let changed = activity(&store, parent, task.id).await.unwrap();
        assert_ne!(
            activity_before["configuration_revision"],
            changed["configuration_revision"]
        );
        assert!(metadata(&store, parent, &task).await.unwrap()["poll_after_ms"].is_null());
        let data = diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        assert_eq!(data["groups"].as_array().unwrap().len(), 1);
        let panels = data["updates"].as_array().unwrap();
        let points = &panels
            .iter()
            .find(|p| p["panel"]["panel_id"] == "max_weight_points")
            .unwrap()["panel"];
        assert_eq!(points["rows"][0][7], 4.0);
        let evaluation = &panels
            .iter()
            .find(|p| p["panel"]["panel_id"] == "gammaloop_evaluation_diagnostics")
            .unwrap()["panel"];
        assert_eq!(
            evaluation["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["key"] == "count_total")
                .unwrap()["value"],
            6
        );
        assert_eq!(data["resource"]["refreshed_children"], 2);
        let cached = diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        assert_eq!(cached["updates"], data["updates"]);
        assert_eq!(cached["resource"]["revision"], data["resource"]["revision"]);
        assert_eq!(cached["resource"]["refreshed_children"], 0);
        // Default publish_result and saved outputs remain usable when a stage
        // is removed; dashboard reads must not manufacture scientific snapshots.
        sqlx::query("UPDATE run_tasks SET task=task-'publish_result' WHERE state='completed' AND run_id IN (SELECT id FROM runs WHERE parent_run_id=$1)").bind(parent).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO persisted_observable_snapshots(run_id,task_id,persisted_observable) SELECT s.run_id,s.task_id,s.observable_state FROM run_stage_snapshots s JOIN runs r ON r.id=s.run_id WHERE r.parent_run_id=$1").bind(parent).execute(store.pool()).await.unwrap();
        sqlx::query("DELETE FROM run_stage_snapshots WHERE run_id IN (SELECT id FROM runs WHERE parent_run_id=$1)").bind(parent).execute(store.pool()).await.unwrap();
        let legacy = diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        assert_eq!(legacy["updates"], data["updates"]);
        let snapshots:i64=sqlx::query_scalar("SELECT count(*) FROM persisted_observable_snapshots WHERE run_id IN (SELECT id FROM runs WHERE parent_run_id=$1)").bind(parent).fetch_one(store.pool()).await.unwrap();
        assert_eq!(snapshots, 2, "dashboard reads do not create snapshots");
        let data = overview::load(&store, parent, task.id, &Default::default())
            .await
            .unwrap();
        let overview = data["updates"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["panel"]["entries"].as_array().into_iter().flatten())
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            overview
                .iter()
                .find(|e| e["key"] == "accepted_rate")
                .unwrap()["value"],
            6.0
        );
        assert_eq!(
            overview.iter().find(|e| e["key"] == "samples").unwrap()["value"],
            6
        );
        assert!(overview.iter().any(|e| e["key"] == "memory_coverage"
            && e["value"].as_str().is_some_and(|v| v.starts_with("0 / "))));
        let meta = metadata(&store, parent, &task).await.unwrap();
        assert_eq!(meta["children"].as_array().unwrap().len(), 2);
        assert_eq!(meta["children"][0]["tasks"][0]["name"], "infer");
        // A failed publishing task keeps its last valid stored diagnostics.
        sqlx::query("UPDATE run_tasks SET state='failed' WHERE state='completed' AND run_id IN(SELECT id FROM runs WHERE parent_run_id=$1)").bind(parent).execute(store.pool()).await.unwrap();
        let failed = diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        assert_eq!(failed["updates"], legacy["updates"]);
        // The scientific cache shares normalized inactive contributions while
        // preserving coefficients, failed children, and exact sample counts.
        sqlx::query("UPDATE runs SET current_observable=jsonb_set(current_observable,'{bundle,histograms}','{}') WHERE parent_run_id=$1 AND current_observable IS NOT NULL").bind(parent).execute(store.pool()).await.unwrap();
        assert!(sqlx::query("UPDATE persisted_observable_snapshots s SET persisted_observable=jsonb_set(persisted_observable || '{\"kind\":\"gammaloop\"}','{bundle,histograms}','{}') FROM runs r WHERE r.id=s.run_id AND r.parent_run_id=$1").bind(parent).execute(store.pool()).await.is_err(), "scientific sources cannot be rewritten behind an aggregate");
        let view = crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
            .await
            .unwrap();
        assert_eq!(view.results.as_ref().unwrap()[0].value, 4.);
        // A telemetry/state-only invalidation can update scheduling metadata,
        // but must not manufacture another scientific result publication.
        sqlx::query("UPDATE run_tasks SET state=state WHERE run_id IN (SELECT id FROM runs WHERE parent_run_id=$1)")
            .bind(parent).execute(store.pool()).await.unwrap();
        let same_science =
            crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
                .await
                .unwrap();
        assert_eq!(view.revision, same_science.revision);
        assert_eq!(
            view.children
                .iter()
                .filter(|c| c.state == crate::core::RunTaskState::Failed)
                .count(),
            1
        );
        let warm = crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
            .await
            .unwrap();
        assert_eq!(view.revision, warm.revision);
        diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE run_tasks SET task=jsonb_set(task,'{children,0,coefficient}','3') WHERE id=$1",
        )
        .bind(task.id)
        .execute(store.pool())
        .await
        .unwrap();
        let changed = diagnostics::load(&store, parent, &task, None)
            .await
            .unwrap();
        assert_eq!(
            changed["resource"]["refreshed_children"], 1,
            "a coefficient edit must not rebuild other children"
        );
        let view = crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
            .await
            .unwrap();
        assert_eq!(view.results.as_ref().unwrap()[0].value, 7.);
        let a: i32 =
            sqlx::query_scalar("SELECT id FROM runs WHERE parent_run_id=$1 AND spawn_label='A'")
                .bind(parent)
                .fetch_one(store.pool())
                .await
                .unwrap();
        let a_task: i64 = sqlx::query_scalar("SELECT id FROM run_tasks WHERE run_id=$1")
            .bind(a)
            .fetch_one(store.pool())
            .await
            .unwrap();
        let settings = crate::stores::campaign_resources::settings(store.pool(), parent, task.id)
            .await
            .unwrap()
            .unwrap();
        let initial = super::super::resources::performance::campaign_mirror(
            &store,
            &settings,
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(initial.selected["rate"], 6.);
        assert_eq!(
            initial.selected["database_traffic"]["roles"][0]["total"]["categories"][0][0],
            600.
        );
        let mut tx = store.pool().begin().await.unwrap();
        let saved = crate::stores::performance::checkpoint(&mut tx, a_task)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let mut metrics: Value = sqlx::query_scalar(
            "SELECT state->'previous'->'metrics' FROM task_performance_workers WHERE task_id=$1",
        )
        .bind(a_task)
        .fetch_one(store.pool())
        .await
        .unwrap();
        sqlx::query("UPDATE nodes SET active_run_id=$1,active_role='sampler_aggregator',lease_expires_at=now()+interval '1 day' WHERE name='reused-worker'")
            .bind(a)
            .execute(store.pool())
            .await
            .unwrap();
        metrics["report_sequence"] = json!(21);
        metrics["completed_samples_total"] = json!(40);
        metrics["database_traffic"]["categories"][0]["sent"] = json!(400);
        metrics["busy"] = json!({"elapsed_seconds":20.,"compute_seconds":4.,"io_seconds":0.});
        let report = crate::core::WorkerPerformanceSnapshot {
            run_id: a,
            node_name: "reused-worker".into(),
            metrics: metrics.clone(),
            rss_bytes: None,
        };
        crate::stores::performance::record_at(
            store.pool(),
            "sampler_aggregator",
            &report,
            chrono::DateTime::from_timestamp(120, 0),
        )
        .await
        .unwrap();
        let advanced = super::super::resources::performance::campaign_mirror(
            &store,
            &settings,
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(advanced.refreshed, 1);
        assert_eq!(advanced.selected["rate"], 4.);
        sqlx::query("INSERT INTO task_worker_cpu_time VALUES($1,'independent-cost',100)")
            .bind(a_task)
            .execute(store.pool())
            .await
            .unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        crate::stores::performance::lock(&mut tx, a_task, true)
            .await
            .unwrap();
        crate::stores::performance::restore(&mut tx, a_task, Some(saved))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let restored = super::super::resources::performance::campaign_mirror(
            &store,
            &settings,
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(restored.selected["rate"], 6.);
        assert_eq!(
            restored.selected["database_traffic"]["roles"][0]["total"]["categories"][0][0], 800.,
            "campaign retains resource usage beyond rollback while scientific throughput restores"
        );
        // Registering/reassigning the fixture worker also accrues its real CPU time.
        assert!((restored.totals.cpu_seconds - advanced.totals.cpu_seconds - 100.).abs() < 1e-8);
        crate::stores::performance::record_at(
            store.pool(),
            "sampler_aggregator",
            &report,
            chrono::DateTime::from_timestamp(130, 0),
        )
        .await
        .unwrap();
        let stale = super::super::resources::performance::campaign_mirror(
            &store,
            &settings,
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(stale.refreshed, 0);
        assert_eq!(stale.revision, restored.revision);
        // A newly reporting child moves the common window; the stopped child's
        // frozen tail must disappear from recent activity but remain in All.
        metrics["task_generation"] = json!(1);
        metrics["epoch"] = json!("resumed");
        metrics["epoch_started_at"] = json!(chrono::DateTime::from_timestamp(990, 0));
        metrics["progress_baseline"] = json!(40);
        metrics["report_sequence"] = json!(1);
        metrics["busy"] = json!({"elapsed_seconds":0.,"compute_seconds":0.,"io_seconds":0.});
        let mut resumed = crate::core::WorkerPerformanceSnapshot {
            run_id: a,
            node_name: "reused-worker".into(),
            metrics,
            rss_bytes: None,
        };
        crate::stores::performance::record_at(
            store.pool(),
            "sampler_aggregator",
            &resumed,
            chrono::DateTime::from_timestamp(990, 0),
        )
        .await
        .unwrap();
        resumed.metrics["report_sequence"] = json!(2);
        resumed.metrics["completed_samples_total"] = json!(80);
        resumed.metrics["busy"] =
            json!({"elapsed_seconds":10.,"compute_seconds":2.,"io_seconds":0.});
        crate::stores::performance::record_at(
            store.pool(),
            "sampler_aggregator",
            &resumed,
            chrono::DateTime::from_timestamp(1000, 0),
        )
        .await
        .unwrap();
        let range = performance_panels::history::RangeQuery {
            window_seconds: Some(30.),
            ..Default::default()
        };
        let recent =
            super::super::resources::performance::campaign_mirror(&store, &settings, &range)
                .await
                .unwrap();
        assert_eq!(recent.selected["reporting_children"], 1);
        let ids: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM runs WHERE parent_run_id=$1 ORDER BY id")
                .bind(parent)
                .fetch_all(store.pool())
                .await
                .unwrap();
        let mut reference =
            super::super::resources::performance::campaign_view(&store, &ids, &range)
                .await
                .unwrap()
                .0
                .campaign_measurements();
        reference["database_traffic"]["workers"] = json!([]); // parent mirror keeps role totals, not child worker copies
        assert_eq!(recent.selected, reference);
        let past_range = performance_panels::history::RangeQuery {
            start_ms: Some(990_000),
            end_ms: Some(995_000),
            ..Default::default()
        };
        let past =
            super::super::resources::performance::campaign_mirror(&store, &settings, &past_range)
                .await
                .unwrap();
        let mut reference =
            super::super::resources::performance::campaign_view(&store, &ids, &past_range)
                .await
                .unwrap()
                .0
                .campaign_measurements();
        let mut actual = past.selected.clone();
        actual["database_traffic"]["workers"] = json!([]);
        reference["database_traffic"]["workers"] = json!([]);
        assert_eq!(actual, reference);
        // Membership edits replace one leaf without leaving a duplicate behind.
        sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{children}',task->'children' || '[{\"name\":\"C\",\"coefficient\":0.5,\"run\":\"name=\\\"c\\\"\"}]') WHERE id=$1").bind(task.id).execute(store.pool()).await.unwrap();
        let c:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,integration_params,parent_run_id,parent_task_id,spawn_kind,spawn_label,nr_produced_samples,nr_completed_samples) VALUES('C','{}','{}',$1,$2,'integration_campaign','C',2,2) RETURNING id").bind(parent).bind(task.id).fetch_one(store.pool()).await.unwrap();
        let sample = store.load_run_task(a_task).await.unwrap().unwrap().task;
        let c_task = store
            .append_run_tasks(
                c,
                &[RunTaskInput {
                    name: Some("infer".into()),
                    task: sample,
                }],
            )
            .await
            .unwrap()[0]
            .id;
        sqlx::query("UPDATE run_tasks SET state='completed',nr_produced_samples=2,nr_completed_samples=2 WHERE id=$1")
            .bind(c_task)
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO run_stage_snapshots(run_id,task_id,name,sequence_nr,queue_empty,observable_state,batch_transforms) SELECT $1,$2,'infer',0,true,read_publication(current_observable),'[]' FROM runs WHERE id=$3").bind(c).bind(c_task).bind(a).execute(store.pool()).await.unwrap();
        let view = crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
            .await
            .unwrap();
        assert_eq!(view.results.as_ref().unwrap()[0].value, 8.5);
        sqlx::query("UPDATE run_tasks SET task=jsonb_set(task,'{children}',(task->'children')-2) WHERE id=$1").bind(task.id).execute(store.pool()).await.unwrap();
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(c)
            .execute(store.pool())
            .await
            .unwrap();
        let view = crate::stores::campaign_resources::results::view(store.pool(), parent, task.id)
            .await
            .unwrap();
        assert_eq!(view.results.as_ref().unwrap()[0].value, 7.);
        assert_eq!(view.children.len(), 2);
        // The fixture has no worker process to acknowledge a drain request.
        sqlx::query("UPDATE nodes SET active_run_id=NULL,active_role=NULL,lease_expires_at=now()-interval '1 hour' WHERE name='reused-worker'").execute(store.pool()).await.unwrap();
        store.remove_run(parent).await.unwrap();
        sqlx::query("DELETE FROM nodes WHERE name='reused-worker'")
            .execute(store.pool())
            .await
            .unwrap();
    }
}
