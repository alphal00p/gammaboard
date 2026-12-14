//! Validated campaign edits. All commits serialize with task activation/controller ticks.
use super::{
    PgStore,
    campaign::{campaign_task, lock_controller, save_task},
};
use crate::evaluation::evaluator::validation_cache::ValidationResources;
use crate::{
    api::{
        ApiError,
        runs::{self, task_definition},
    },
    core::{
        IntegrationCampaignChildSpec, RunReadStore, RunTask, RunTaskInput, RunTaskSpec,
        RunTaskState, RunTaskStore, traits::TaskQueueChange,
    },
    stores::RunProgress,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChildEdit {
    pub action: String,
    #[serde(default)]
    pub toml: String,
    #[serde(default)]
    pub task_name: String,
    #[serde(default)]
    pub children: Vec<i32>,
    pub run_id: Option<i32>,
    #[serde(default)]
    pub label: String,
    #[serde(default = "unit")]
    pub coefficient: f64,
    pub expected: Option<Value>,
    pub request_id: Option<String>,
}
fn unit() -> f64 {
    1.0
}
fn bad(message: impl Into<String>) -> ApiError {
    ApiError::BadRequest(message.into())
}
fn definitions(tasks: &[RunTask]) -> Vec<RunTaskInput> {
    tasks.iter().map(task_definition).collect()
}
fn revision(tasks: &[RunTask]) -> Value {
    json!(
        tasks
            .iter()
            .map(|t| json!({"id":t.id.to_string(),"name":t.name,"state":t.state,"task":t.task}))
            .collect::<Vec<_>>()
    )
}
fn queue_revision(run: &RunProgress, tasks: &[RunTask]) -> Value {
    json!({"tasks":revision(tasks),"archived":run.archived,"parent_run_id":run.parent_run_id,
        "parent_task_id":run.parent_task_id,"spawn_kind":run.spawn_kind,"spawn_label":run.spawn_label,
        "integration_params":run.integration_params,"domain":run.domain})
}

fn stale_preview() -> ApiError {
    bad("children or task definitions changed; review a fresh preview before applying")
}
fn publishing(tasks: &[RunTaskInput]) -> bool {
    tasks.iter().any(|t| {
        matches!(
            t.task,
            RunTaskSpec::Sample {
                publish_result: true,
                ..
            }
        )
    })
}
fn changed_queue(
    run: &RunProgress,
    tasks: &[RunTask],
    edit: &ChildEdit,
) -> Result<Vec<RunTaskInput>, ApiError> {
    if run.archived {
        return Err(bad("archived result runs are read-only"));
    }
    let mut next = definitions(tasks);
    if edit.action == "add_task" {
        if tasks.iter().any(|t| t.state == RunTaskState::Failed) {
            return Err(bad("child run has failed"));
        }
        let addition = runs::parse_task_queue_toml(&edit.toml)?.into_tasks();
        if addition.len() != 1 {
            return Err(bad("provide exactly one task"));
        }
        if addition.iter().any(|task| task.task.is_controller()) {
            return Err(bad("controllers must be defined as run kinds"));
        }
        next.extend(addition);
    } else {
        let target = tasks
            .iter()
            .find(|t| t.name == edit.task_name)
            .ok_or_else(|| bad("task is absent"))?;
        if target.state != RunTaskState::Pending {
            return Err(bad("only pending tasks can be removed"));
        }
        next.retain(|t| t.name.as_deref() != Some(edit.task_name.as_str()));
    }
    if !publishing(&next) {
        return Err(bad("a child must retain a publishing sample task"));
    }
    Ok(next)
}

fn stable_preview(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("revision");
    }
    if let Some(source) = value.get_mut("source").and_then(Value::as_object_mut) {
        source.remove("produced_samples");
        source.remove("unused_grant");
        source.remove("cpu_seconds");
        source.remove("workers");
    }
    // Progress may change between preview and confirmation. Definitions and
    // applicability remain part of the comparison.
    if let Some(children) = value.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            if let Some(child) = child.as_object_mut() {
                child.remove("status");
            }
        }
    }
    value
}

fn preview_revision(value: &Value) -> Result<String, ApiError> {
    // Hash the server's representation, before the browser rewrites JSON
    // numbers (1.0 -> 1, or large integers rounded to JavaScript precision).
    // The opaque string survives that roundtrip without relaxing comparisons
    // of definitions, eligibility, or the requested edit.
    let bytes = serde_json::to_vec(&stable_preview(value))
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

async fn check_adoption_budget<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    campaign: i64,
    candidate: i32,
    cap: Option<i64>,
) -> Result<(), crate::core::StoreError> {
    let Some(cap) = cap else { return Ok(()) };
    let fits: bool = sqlx::query_scalar(
        "SELECT (SELECT COALESCE(sum(nr_produced_samples),0) FROM run_tasks WHERE run_id=$2)
          + COALESCE(sum(greatest(b.granted_samples,
              (SELECT COALESCE(sum(t.nr_produced_samples),0) FROM run_tasks t WHERE t.run_id=r.id))),0) <= $3::bigint
         FROM runs r LEFT JOIN campaign_sample_budgets b ON b.child_run_id=r.id
         WHERE r.parent_task_id=$1 AND r.spawn_kind='integration_campaign'",
    ).bind(campaign).bind(candidate).bind(cap).fetch_one(db).await?;
    if !fits {
        return Err(crate::core::StoreError::invalid_input(
            "existing samples and current child reservations exceed the campaign cap; revise the cap before adoption",
        ));
    }
    Ok(())
}

async fn reset_campaign_plots(
    tx: &mut sqlx::PgConnection,
    task: i64,
) -> Result<(), crate::core::StoreError> {
    sqlx::query("DELETE FROM task_plot_history WHERE task_id=$1")
        .bind(task)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE run_tasks SET plot_history_revision=plot_history_revision+1 WHERE id=$1")
        .bind(task)
        .execute(tx)
        .await?;
    Ok(())
}

impl PgStore {
    pub async fn campaign_children_editor(&self, run: i32, task: i64) -> Result<Value, ApiError> {
        let children = self
            .get_child_runs_for_task(run, task, "integration_campaign")
            .await?;
        let mut rows = Vec::new();
        let mut names = BTreeSet::new();
        let mut queues = Vec::new();
        for child in children {
            let tasks = self.list_run_tasks(child.run_id).await?;
            names.extend(tasks.iter().map(|t| t.name.clone()));
            rows.push(json!({"run_id":child.run_id,"label":child.spawn_label,"name":child.run_name,"status":child.lifecycle_state,"failed":tasks.iter().any(|t|t.state==RunTaskState::Failed)}));
            queues.push((child, tasks));
        }
        let task_names = runs::blocking_validation(move || {
            let mut task_names = Vec::new();
            for name in names {
                let edit = ChildEdit {
                    action: "remove_task".into(),
                    task_name: name.clone(),
                    toml: String::new(),
                    children: vec![],
                    run_id: None,
                    label: String::new(),
                    coefficient: 1.,
                    expected: None,
                    request_id: None,
                };
                let count = queues
                    .iter()
                    .filter(|(run, tasks)| {
                        changed_queue(run, tasks, &edit)
                            .and_then(|next| runs::validate_queue_using_accepted(run, &next, tasks))
                            .is_ok()
                    })
                    .count();
                if count > 0 {
                    task_names.push(json!({"name":name,"count":count}));
                }
            }
            Ok(task_names)
        })
        .await?;
        let (operations, older) = self.campaign_edit_history(task, None).await?;
        Ok(
            json!({"children":rows,"task_names":task_names,"operations":operations,"older_edits":older}),
        )
    }

    pub(crate) async fn campaign_edit_history(
        &self,
        task: i64,
        before: Option<i64>,
    ) -> Result<(Vec<Value>, bool), ApiError> {
        let mut operations: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('id',e.id::text, 'run_id',e.run_id, 'operation',e.operation,
                 'state',e.state, 'error',e.error, 'label',COALESCE(e.payload#>>'{source,label}', e.payload#>>'{child,name}'),
                 'removed_work',e.removed_work, 'standalone',r.id IS NOT NULL AND r.parent_run_id IS NULL,
                 'needs_workers',e.state='pending' AND NOT d.acknowledged AND NOT EXISTS (
                     SELECT 1 FROM nodes WHERE (desired_run_id=e.run_id OR active_run_id=e.run_id)
                         AND lease_expires_at>now()))
             FROM campaign_child_edits e LEFT JOIN runs r ON r.id=e.run_id
             LEFT JOIN run_drain_requests d ON d.run_id=e.run_id
             WHERE e.campaign_task_id=$1 AND ($2::bigint IS NULL OR e.id<$2) ORDER BY e.id DESC LIMIT 21",
        ).bind(task).bind(before).fetch_all(self.pool()).await.map_err(crate::core::StoreError::from)?;
        let older = operations.len() > 20;
        operations.truncate(20);
        Ok((operations, older))
    }

    pub async fn preview_campaign_edit(
        &self,
        run: i32,
        task: i64,
        edit: &ChildEdit,
    ) -> Result<Value, ApiError> {
        self.campaign_edit_preview(run, task, edit, None).await
    }

    /// A checked preview is server-owned. Under the controller lock only recheck
    /// current definitions/eligibility and resource identities, never discover evaluators.
    async fn campaign_edit_preview(
        &self,
        run: i32,
        task: i64,
        edit: &ChildEdit,
        checked: Option<&Value>,
    ) -> Result<Value, ApiError> {
        if self
            .get_run_progress(run)
            .await?
            .ok_or_else(|| bad("campaign run not found"))?
            .archived
        {
            return Err(bad("archived result runs are read-only"));
        }
        let parent = self
            .list_run_tasks(run)
            .await?
            .into_iter()
            .find(|t| t.id == task)
            .ok_or_else(|| bad("campaign task not found"))?;
        if !matches!(parent.state, RunTaskState::Pending | RunTaskState::Active) {
            return Err(bad("campaign is no longer editable"));
        }
        let RunTaskSpec::IntegrationCampaign {
            children,
            measurement,
            stop_condition,
            ..
        } = &parent.task
        else {
            return Err(bad("not an integration campaign"));
        };
        if checked.is_some_and(|checked| checked["campaign"] != json!(parent.task)) {
            return Err(stale_preview());
        }
        let mut resources = ValidationResources::default();
        let mut result = json!({"campaign":parent.task,"children":[],"action":edit.action,"toml":edit.toml,"task_name":edit.task_name});
        if ["add_task", "remove_task"].contains(&edit.action.as_str()) {
            let mut rows = Vec::new();
            for child in self
                .get_child_runs_for_task(run, task, "integration_campaign")
                .await?
            {
                let tasks = self.list_run_tasks(child.run_id).await?;
                let revision = queue_revision(&child, &tasks);
                if let Some(checked) = checked {
                    let old = checked["children"]
                        .as_array()
                        .and_then(|rows| rows.iter().find(|row| row["run_id"] == child.run_id))
                        .ok_or_else(stale_preview)?;
                    if old["revision"] != revision {
                        return Err(stale_preview());
                    }
                    rows.push(old.clone());
                    continue;
                }
                let (validation_child, validation_edit) = (child.clone(), edit.clone());
                let validation = runs::blocking_validation(move || {
                    let next = changed_queue(&validation_child, &tasks, &validation_edit)?;
                    let params = serde_json::from_value(
                        validation_child
                            .integration_params
                            .clone()
                            .ok_or_else(|| bad("missing integration parameters"))?,
                    )
                    .map_err(|e| bad(e.to_string()))?;
                    let resources = runs::validation_resources(&params, &next)?;
                    runs::validate_queue_definition(&validation_child, &next)?;
                    resources.verify()?;
                    Ok(resources)
                })
                .await;
                let error = match validation {
                    Ok(saved) => {
                        resources.extend(saved)?;
                        None
                    }
                    Err(error) => Some(error.to_string()),
                };
                rows.push(json!({"run_id":child.run_id,"label":child.spawn_label,"status":child.lifecycle_state,"applicable":error.is_none(),"reason":error,"revision":revision}));
            }
            if checked.is_some_and(|checked| {
                checked["children"]
                    .as_array()
                    .is_none_or(|old| old.len() != rows.len())
            }) {
                return Err(stale_preview());
            }
            result["children"] = json!(rows);
        } else if edit.action == "create" || edit.action == "adopt" {
            if children.iter().any(|c| c.name == edit.label) {
                return Err(bad("child label already exists"));
            }
            let text = if edit.action == "adopt" {
                let id = edit.run_id.ok_or_else(|| bad("select a run"))?;
                let source = self
                    .get_run_progress(id)
                    .await?
                    .ok_or_else(|| bad("run not found"))?;
                if source.archived {
                    return Err(bad("archived result runs cannot be adopted"));
                }
                if id == run || source.parent_run_id.is_some() || source.kind() != "integration" {
                    return Err(bad("select a standalone integration run"));
                }
                let pending_launch:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE pool_run_id=$1 AND worker_launch_pending(name,launch_request_id,last_seen))").bind(id).fetch_one(self.pool()).await.map_err(crate::core::StoreError::from)?;
                if pending_launch {
                    return Err(bad(
                        "run has a pending worker launch; wait for it before adoption",
                    ));
                }
                let tasks = self.list_run_tasks(id).await?;
                if source.active_worker_count == 0
                    && source.desired_assignment_count == 0
                    && !sqlx::query_scalar::<_, bool>("SELECT campaign_edit_can_drain_offline($1)")
                        .bind(id)
                        .fetch_one(self.pool())
                        .await
                        .map_err(crate::core::StoreError::from)?
                {
                    return Err(bad(
                        "paused run still has outstanding work; resume it so it can drain before adoption",
                    ));
                }

                let spent: i64 = tasks.iter().map(|t| t.nr_produced_samples).sum();
                check_adoption_budget(self.pool(), task, id, stop_condition.max_total_samples)
                    .await?;
                let overlap:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM run_tasks a JOIN run_tasks b ON a.spawned_from_snapshot_id=b.spawned_from_snapshot_id WHERE a.run_id=$1 AND b.run_id IN(SELECT id FROM runs WHERE parent_task_id=$2) AND a.spawned_from_snapshot_id IS NOT NULL AND NOT COALESCE(a.task->'accumulator' ? 'config',false) AND NOT COALESCE(b.task->'accumulator' ? 'config',false))").bind(id).bind(task).fetch_one(self.pool()).await.map_err(crate::core::StoreError::from)?;
                if overlap {
                    return Err(bad(
                        "run shares checkpoint ancestry with a campaign child; independent contributions cannot be established",
                    ));
                }
                result["source"] = json!({"run_id":id,"name":source.run_name,"revision":queue_revision(&source, &tasks),"produced_samples":spent,"cpu_seconds":source.cpu_seconds,"workers":source.desired_assignment_count.max(source.active_worker_count)});
                runs::export_run_definition(self, id).await?
            } else {
                edit.toml.clone()
            };
            if checked.is_none() {
                let (text, reference) = (text.clone(), children.first().cloned());
                resources = runs::blocking_validation(move || {
                    let config = runs::parse_run_add_config_toml(&text)?;
                    let definition = config
                        .integration()
                        .ok_or_else(|| bad("child must be an integration run"))?;
                    let mut resources =
                        runs::validation_resources(&definition.params, &definition.task_queue)?;
                    let prepared = crate::preprocess::prepare_run(config)?;
                    let schema = runs::prepared_campaign_schema(&prepared)?;
                    if let Some(reference) = reference {
                        let config = crate::api::run_definition::instantiate_child(
                            reference.run,
                            reference.replacements,
                            None,
                        )?;
                        let definition = config
                            .integration()
                            .ok_or_else(|| bad("campaign reference must be an integration run"))?;
                        resources.extend(runs::validation_resources(
                            &definition.params,
                            &definition.task_queue,
                        )?)?;
                        let prepared = crate::preprocess::prepare_run(config)?;
                        let expected = runs::prepared_campaign_schema(&prepared)?;
                        if schema != expected {
                            return Err(bad(format!(
                                "components {:?} do not match campaign components {:?}",
                                schema, expected
                            )));
                        }
                    }
                    resources.verify()?;
                    Ok(resources)
                })
                .await?;
            }
            // Resolve each publishing stage's configured projection before adoption.
            // Prepared validation checks stage sources/domains; actual component projections
            // are checked below when published data exists.
            if let Some(id) = edit
                .run_id
                .filter(|_| edit.action == "adopt" && checked.is_none())
            {
                let (saved, _, _) =
                    crate::runners::controller_child::load_published_child_result(self, id).await?;
                if let Some(accumulator) = saved.accumulator {
                    crate::services::measurement::project_measurement_results(
                        &accumulator,
                        measurement,
                        None,
                        &saved.source_task,
                    )?;
                }
            }
            let child = IntegrationCampaignChildSpec {
                name: edit.label.clone(),
                coefficient: edit.coefficient,
                run: crate::core::tasks::ChildRunSource::Inline(text),
                replacements: BTreeMap::new(),
            };
            child.validate().map_err(bad)?;
            result["child"] = json!(child);
        } else if matches!(edit.action.as_str(), "delete" | "release") {
            let id = edit.run_id.ok_or_else(|| bad("select a child"))?;
            let child = self
                .get_run_progress(id)
                .await?
                .filter(|r| {
                    r.spawn_kind.as_deref() == Some("integration_campaign")
                        && r.parent_run_id == Some(run)
                        && r.parent_task_id.as_deref() == Some(&task.to_string())
                })
                .ok_or_else(|| bad("run is not a child of this campaign task"))?;
            if children.len() <= 1 {
                return Err(bad("cannot remove the last campaign child"));
            }
            if child.archived {
                return Err(bad("archived result runs are read-only"));
            }
            let (produced, grant): (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(sum(nr_produced_samples),0)::bigint,
                    COALESCE((SELECT granted_samples FROM campaign_sample_budgets
                              WHERE campaign_task_id=$1 AND child_run_id=$2),0)
                 FROM run_tasks WHERE run_id=$2",
            )
            .bind(task)
            .bind(id)
            .fetch_one(self.pool())
            .await
            .map_err(crate::core::StoreError::from)?;
            result["source"] = json!({"run_id":id,"label":child.spawn_label,"name":child.run_name,
                "produced_samples":produced,"unused_grant":(grant-produced).max(0)});
        } else {
            return Err(bad("unknown edit action"));
        }
        if let Some(checked) = checked {
            resources = serde_json::from_value(checked["resources"].clone())
                .map_err(|e| bad(e.to_string()))?;
            resources = runs::blocking_validation(move || {
                resources.verify()?;
                Ok(resources)
            })
            .await?;
        }
        result["resources"] = json!(resources);
        result["revision"] = json!(preview_revision(&result)?);
        Ok(result)
    }

    pub async fn apply_campaign_edit(
        &self,
        run: i32,
        task: i64,
        edit: ChildEdit,
    ) -> Result<Value, ApiError> {
        let request_id = edit
            .request_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or_else(|| bad("request_id is required"))?;
        let request = json!(edit);
        let receipt:Option<(Value,Value)>=sqlx::query_as("SELECT request,response FROM campaign_edit_receipts WHERE campaign_task_id=$1 AND request_id=$2").bind(task).bind(request_id).fetch_optional(self.pool()).await.map_err(crate::core::StoreError::from)?;
        if let Some((previous, response)) = receipt {
            if previous != request {
                return Err(bad("request_id already used"));
            }
            return Ok(response);
        }
        // Discovery and queue validation must never hold the controller transaction.
        // Keep errors until after the receipt recheck: another identical request may
        // have committed while this one was preparing its preview.
        let prepared = self.preview_campaign_edit(run, task, &edit).await;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(crate::core::StoreError::from)?;
        lock_controller(&mut tx).await?;
        let receipt:Option<(Value,Value)>=sqlx::query_as("SELECT request,response FROM campaign_edit_receipts WHERE campaign_task_id=$1 AND request_id=$2").bind(task).bind(request_id).fetch_optional(&mut *tx).await.map_err(crate::core::StoreError::from)?;
        if let Some((previous, response)) = receipt {
            if previous != request {
                return Err(bad("request_id already used"));
            }
            return Ok(response);
        }
        let preview = prepared?;
        if edit
            .expected
            .as_ref()
            .and_then(|expected| expected.get("revision"))
            != preview.get("revision")
        {
            return Err(bad(
                "children or task definitions changed; review a fresh preview before applying",
            ));
        }
        let (name, mut spec) = campaign_task(&mut tx, run, task).await?;
        let mut affected = edit.children.clone();
        affected.extend(edit.run_id);
        sqlx::query("SELECT id FROM runs WHERE id=ANY($1) ORDER BY id FOR NO KEY UPDATE")
            .bind(&affected)
            .fetch_all(&mut *tx)
            .await
            .map_err(crate::core::StoreError::from)?;
        let rechecked = self
            .campaign_edit_preview(run, task, &edit, Some(&preview))
            .await?;
        if rechecked["revision"] != preview["revision"] {
            return Err(stale_preview());
        }
        let response = if ["add_task", "remove_task"].contains(&edit.action.as_str()) {
            let selected = edit.children.iter().copied().collect::<BTreeSet<_>>();
            if selected.is_empty() {
                return Err(bad("select at least one applicable child"));
            }
            let mut changed = Vec::new();
            for id in selected {
                if !preview["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["run_id"] == id && r["applicable"] == true)
                {
                    return Err(bad("selected child is no longer applicable"));
                }
                let tasks = self.list_run_tasks(id).await?;
                if preview["children"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|r| r["run_id"] == id))
                    .and_then(|r| r.get("revision"))
                    .and_then(|r| r.get("tasks"))
                    != Some(&revision(&tasks))
                {
                    return Err(bad("child task state changed; review a fresh preview"));
                }
                let change = if edit.action == "add_task" {
                    TaskQueueChange::Append(runs::parse_task_queue_toml(&edit.toml)?.into_tasks())
                } else {
                    TaskQueueChange::Remove {
                        task_id: tasks.iter().find(|t| t.name == edit.task_name).unwrap().id,
                    }
                };
                super::queries::apply_task_queue_change_in_transaction(&mut tx, id, &tasks, change)
                    .await?;
                changed.push(id);
            }
            json!({"updated":changed})
        } else if edit.action == "create" {
            let RunTaskSpec::IntegrationCampaign { children, .. } = &mut spec else {
                unreachable!()
            };
            children.push(
                serde_json::from_value(preview["child"].clone()).map_err(|e| bad(e.to_string()))?,
            );
            save_task(&mut tx, task, name, spec).await?;
            reset_campaign_plots(&mut tx, task).await?;
            json!({"created":edit.label})
        } else {
            let id = edit.run_id.unwrap();
            let operation = edit.action.as_str();
            let operation_id: i64 = sqlx::query_scalar(
                "INSERT INTO campaign_child_edits(campaign_task_id,run_id,operation,payload)
                 VALUES($1,$2,$3,$4) RETURNING id",
            )
            .bind(task)
            .bind(id)
            .bind(operation)
            .bind(&preview)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::core::StoreError::from)?;
            // A disconnected child may still have issued work or buffered feedback.
            // An active task can skip a live acknowledgement only at a clean recovery point.
            sqlx::query(
                "INSERT INTO run_drain_requests(run_id,acknowledged)
                 SELECT $1, NOT EXISTS(SELECT 1 FROM nodes
                     WHERE (active_run_id=$1 OR desired_run_id=$1) AND lease_expires_at>now())
                   AND campaign_edit_can_drain_offline($1)
                 ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(crate::core::StoreError::from)?;
            json!({"queued":operation,"run_id":id,"operation_id":operation_id.to_string()})
        };
        sqlx::query("UPDATE run_tasks SET controller_output=NULL WHERE id=$1")
            .bind(task)
            .execute(&mut *tx)
            .await
            .map_err(crate::core::StoreError::from)?;
        sqlx::query("INSERT INTO campaign_edit_receipts(campaign_task_id,request_id,request,response) VALUES($1,$2,$3,$4)").bind(task).bind(request_id).bind(request).bind(&response).execute(&mut *tx).await.map_err(crate::core::StoreError::from)?;
        super::queries::insert_task_output_snapshot(&mut *tx,run,task,&json!({"sources":[],"metrics":[],"observables":null,"coverage":{"partial":true,"editing":true}})).await.map_err(crate::core::StoreError::from)?;
        tx.commit().await.map_err(crate::core::StoreError::from)?;
        Ok(response)
    }

    /// Called under the controller lock. Waiting never holds a transaction open.
    pub(crate) async fn reconcile_campaign_controls(&self) -> Result<(), crate::core::StoreError> {
        sqlx::query("UPDATE run_drain_requests d SET acknowledged=true WHERE NOT EXISTS(SELECT 1 FROM run_tasks WHERE run_id=d.run_id AND state='active') AND NOT EXISTS(SELECT 1 FROM batches WHERE run_id=d.run_id AND status IN ('pending','claimed'))").execute(self.pool()).await?;
        // Failed tasks cannot acknowledge a drain. Their workers first release
        // placements; retain the last published data rather than restarting them.
        sqlx::query("UPDATE run_drain_requests d SET acknowledged=true WHERE EXISTS(SELECT 1 FROM run_tasks WHERE run_id=d.run_id AND state='failed') AND NOT EXISTS(SELECT 1 FROM nodes WHERE active_run_id=d.run_id AND lease_expires_at>now())").execute(self.pool()).await?;
        // Park live campaign workers on their parent so the scheduler can
        // immediately assign them to a sibling. An adoption still owns its
        // original pool until the standalone runtime has actually exited.
        sqlx::query(
            "UPDATE nodes n SET desired_run_id=CASE WHEN e.operation<>'adopt'
                    AND n.pool_run_id=t.run_id AND n.lease_expires_at>now() THEN t.run_id END,
                desired_role=CASE WHEN e.operation<>'adopt'
                    AND n.pool_run_id=t.run_id AND n.lease_expires_at>now() THEN n.pool_role END
             FROM campaign_child_edits e JOIN run_tasks t ON t.id=e.campaign_task_id
             JOIN run_drain_requests d ON d.run_id=e.run_id
             WHERE e.state='pending' AND d.acknowledged AND n.desired_run_id=e.run_id",
        )
        .execute(self.pool())
        .await?;
        let edits:Vec<(i64,i64,i32,String,Value)>=sqlx::query_as("SELECT e.id,e.campaign_task_id,e.run_id,e.operation,e.payload FROM campaign_child_edits e JOIN run_drain_requests d ON d.run_id=e.run_id WHERE e.state='pending' AND d.acknowledged AND NOT EXISTS(SELECT 1 FROM nodes WHERE active_run_id=e.run_id AND lease_expires_at>now()) ORDER BY e.id").fetch_all(self.pool()).await?;
        for (id, task, child, operation, payload) in edits {
            if let Err(error) = self
                .finish_campaign_child_edit(id, task, child, &operation, payload)
                .await
            {
                if error.is_database_error() {
                    return Err(error);
                }
                sqlx::query("UPDATE campaign_child_edits SET state='failed',error=$2 WHERE id=$1")
                    .bind(id)
                    .bind(error.to_string())
                    .execute(self.pool())
                    .await?;
                sqlx::query("DELETE FROM run_drain_requests WHERE run_id=$1")
                    .bind(child)
                    .execute(self.pool())
                    .await?;
            }
        }
        // Reclaim ungenerated allowance only after every affected child has
        // acknowledged. This prevents old reservations receiving new work early.
        let ready:Vec<i64>=sqlx::query_scalar("SELECT DISTINCT r.parent_task_id FROM runs r JOIN run_drain_requests d ON d.run_id=r.id WHERE r.spawn_kind='integration_campaign' AND d.acknowledged AND NOT EXISTS(SELECT 1 FROM run_drain_requests other JOIN runs c ON c.id=other.run_id WHERE c.parent_task_id=r.parent_task_id AND NOT other.acknowledged) AND NOT EXISTS(SELECT 1 FROM campaign_child_edits e WHERE e.campaign_task_id=r.parent_task_id AND e.state='pending')").fetch_all(self.pool()).await?;
        for task in ready {
            let mut tx = self.pool().begin().await?;
            sqlx::query("UPDATE campaign_sample_budgets b SET granted_samples=(SELECT COALESCE(sum(nr_produced_samples),0)::bigint FROM run_tasks WHERE run_id=b.child_run_id) WHERE b.campaign_task_id=$1 AND EXISTS(SELECT 1 FROM run_drain_requests WHERE run_id=b.child_run_id AND acknowledged)").bind(task).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM run_drain_requests WHERE run_id IN(SELECT id FROM runs WHERE parent_task_id=$1) AND acknowledged").bind(task).execute(&mut *tx).await?;
            sqlx::query("UPDATE run_tasks SET controller_output=NULL WHERE id=$1")
                .bind(task)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    async fn finish_campaign_child_edit(
        &self,
        id: i64,
        task: i64,
        child: i32,
        operation: &str,
        payload: Value,
    ) -> Result<(), crate::core::StoreError> {
        let mut tx = self.pool().begin().await?;
        let parent: i32 = sqlx::query_scalar("SELECT run_id FROM run_tasks WHERE id=$1")
            .bind(task)
            .fetch_one(&mut *tx)
            .await?;
        let removing = matches!(operation, "delete" | "release");
        if removing {
            // Same fence order as observable publication, before locking run rows.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('observable-view',$1))")
                .bind(task)
                .execute(&mut *tx)
                .await?;
            let mut runs = [parent, child];
            runs.sort_unstable();
            for run in runs {
                crate::stores::publications::lock(&mut tx, run).await?;
            }
        }
        let (name, mut spec) = campaign_task(&mut tx, parent, task).await?;
        sqlx::query("SELECT name FROM nodes WHERE pool_run_id=$1 OR active_run_id=$1 OR desired_run_id=$1 FOR UPDATE").bind(child).fetch_all(&mut *tx).await?;
        let busy:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE desired_run_id=$1 OR (active_run_id=$1 AND lease_expires_at>now()))").bind(child).fetch_one(&mut *tx).await?;
        if busy {
            return Ok(());
        }

        let RunTaskSpec::IntegrationCampaign {
            children,
            stop_condition,
            ..
        } = &mut spec
        else {
            unreachable!()
        };
        sqlx::query("SELECT id FROM runs WHERE id=$1 FOR UPDATE")
            .bind(child)
            .fetch_one(&mut *tx)
            .await?;
        if removing {
            let label: String = sqlx::query_scalar(
                "SELECT spawn_label FROM runs WHERE id=$1 AND parent_task_id=$2
                 AND parent_run_id=$3 AND spawn_kind='integration_campaign' AND NOT archived",
            )
            .bind(child)
            .bind(task)
            .bind(parent)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                crate::core::StoreError::invalid_input(
                    "run is no longer an editable child of this campaign",
                )
            })?;
            children.retain(|c| c.name != label);
            if children.is_empty() {
                return Err(crate::core::StoreError::invalid_input(
                    "cannot remove the last child",
                ));
            }
            // Closing expired assignments posts their final CPU interval. Live
            // workers have already drained and released their assignments.
            sqlx::query(
                "UPDATE nodes SET active_run_id=NULL,active_role=NULL WHERE active_run_id=$1",
            )
            .bind(child)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE campaign_child_edits SET removed_work=(
                    SELECT jsonb_build_object('produced_samples',COALESCE(sum(nr_produced_samples),0),
                        'completed_samples',COALESCE(sum(nr_completed_samples),0),
                        'cpu_seconds',COALESCE(sum(task_cpu_seconds(id,cpu_seconds)),0))
                    FROM run_tasks WHERE run_id=$2) WHERE id=$1",
            ).bind(id).bind(child).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM campaign_queue_tuning_rules WHERE campaign_task_id=$1 AND child_label=$2")
                .bind(task).bind(label).execute(&mut *tx).await?;
            crate::stores::campaign_resources::observables::detach_child(&mut tx, task, child)
                .await?;
            sqlx::query("UPDATE nodes SET pool_run_id=$2,
                desired_run_id=CASE WHEN lease_expires_at>now() THEN $2 END,
                desired_role=CASE WHEN lease_expires_at>now() THEN pool_role END WHERE pool_run_id=$1")
                .bind(child)
                .bind(parent)
                .execute(&mut *tx)
                .await?;
            if operation == "release" {
                sqlx::query("DELETE FROM campaign_sample_budgets WHERE campaign_task_id=$1 AND child_run_id=$2")
                    .bind(task).bind(child).execute(&mut *tx).await?;
                sqlx::query("UPDATE runs SET parent_run_id=NULL,parent_task_id=NULL,spawn_kind=NULL,spawn_label=NULL WHERE id=$1")
                    .bind(child).execute(&mut *tx).await?;
            } else {
                sqlx::query("DELETE FROM runs WHERE id=$1")
                    .bind(child)
                    .execute(&mut *tx)
                    .await?;
            }
        } else {
            check_adoption_budget(&mut *tx, task, child, stop_condition.max_total_samples).await?;
            let member: IntegrationCampaignChildSpec =
                serde_json::from_value(payload["child"].clone())?;
            if children.iter().any(|c| c.name == member.name) {
                return Err(crate::core::StoreError::invalid_input(
                    "child label is already in use",
                ));
            }
            let updated=sqlx::query("UPDATE runs SET parent_run_id=$2,parent_task_id=$3,spawn_kind='integration_campaign',spawn_label=$4 WHERE id=$1 AND parent_run_id IS NULL").bind(child).bind(parent).bind(task).bind(&member.name).execute(&mut *tx).await?;
            if updated.rows_affected() != 1 {
                return Err(crate::core::StoreError::invalid_input(
                    "run is already managed by another parent",
                ));
            }
            sqlx::query("UPDATE nodes SET pool_run_id=$2,desired_run_id=CASE WHEN lease_expires_at>now() THEN $2 ELSE NULL END,desired_role=CASE WHEN lease_expires_at>now() THEN pool_role ELSE NULL END WHERE pool_run_id=$1").bind(child).bind(parent).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO campaign_sample_budgets(child_run_id,campaign_task_id,granted_samples) SELECT $1,$2,COALESCE(sum(nr_produced_samples),0)::bigint FROM run_tasks WHERE run_id=$1").bind(child).bind(task).execute(&mut *tx).await?;
            children.push(member);
        }
        reset_campaign_plots(&mut tx, task).await?;
        save_task(&mut tx, task, name, spec).await?;
        sqlx::query("DELETE FROM run_drain_requests WHERE run_id=$1")
            .bind(child)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE campaign_child_edits SET state='completed' WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE run_tasks SET controller_output=NULL WHERE id=$1")
            .bind(task)
            .execute(&mut *tx)
            .await?;
        super::queries::insert_task_output_snapshot(&mut *tx,parent,task,&json!({"sources":[],"metrics":[],"observables":null,"coverage":{"partial":true,"editing":true}})).await?;
        if removing {
            crate::stores::publications::collect(&mut tx, parent).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
