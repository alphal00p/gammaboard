//! Cheap source validators and bounded, disposable serialized task responses.
use super::{ApiError, VERSION, revision};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;

pub(crate) struct CachedTask {
    run: i32,
    task: i64,
    section: String,
    variant: String,
    pub revision: String,
    pub source_revision: String,
    pub poll_after_ms: Option<u64>,
    recorded: Option<i64>,
    sources: i64,
}

async fn head(pool: &PgPool, run: i32, task: i64, runtime: bool) -> Result<Value, ApiError> {
    let value: Option<Value> = sqlx::query_scalar(r#"
        SELECT jsonb_build_object(
            'generation',t.performance_generation,'definition',t.definition_revision,'target',r.target,'target_error',r.target_error,
            'output',CASE WHEN NOT $3 AND (t.kind='integration_campaign' AND NOT r.archived) THEN NULL ELSE (SELECT max(id) FROM persisted_observable_snapshots WHERE run_id=$1 AND task_id=$2) END,
            'stage',(SELECT max(id) FROM run_stage_snapshots WHERE run_id=$1 AND task_id=$2),
            'current',CASE WHEN t.state='active' AND ($3 OR t.kind<>'integration_campaign') THEN r.resource_revision ELSE NULL END, 'children',CASE WHEN (t.kind='integration_campaign' AND NOT r.archived) THEN (SELECT jsonb_agg(jsonb_build_array(m.child_run_id,m.source_task_id,m.source_id,m.coefficient,m.active) ORDER BY m.child_run_id) FROM campaign_observable_manifest(t.id) m) ELSE NULL END,
             'recorded',CASE WHEN NOT $3 AND (t.kind='integration_campaign' AND NOT r.archived) THEN (SELECT (extract(epoch FROM max(m.recorded_at))*1000)::bigint FROM campaign_observable_manifest(t.id) m) ELSE (SELECT (extract(epoch FROM created_at)*1000)::bigint FROM persisted_observable_snapshots WHERE task_id=t.id ORDER BY id DESC LIMIT 1) END,'sources',CASE WHEN (t.kind='integration_campaign' AND NOT r.archived) THEN (SELECT count(*) FROM runs c WHERE c.parent_task_id=t.id) ELSE 1 END,'state',t.state,'campaign',(t.kind='integration_campaign' AND NOT r.archived),
            'live',t.state IN ('pending','active') OR EXISTS(SELECT 1 FROM runs c JOIN nodes n ON n.active_run_id=c.id WHERE c.parent_task_id=t.id AND n.active_role='sampler_aggregator' AND n.lease_expires_at>now()),
            'runtime',CASE WHEN $3 THEN jsonb_build_array(t.resource_revision,t.nr_produced_samples,t.nr_completed_samples,t.cpu_seconds,
                (SELECT max(last_at) FROM task_performance_workers WHERE task_id=t.id),
                (SELECT jsonb_agg(jsonb_build_array(n.uuid,n.active_run_id,n.desired_run_id) ORDER BY n.name) FROM nodes n WHERE n.lease_expires_at>now() AND (n.active_run_id=r.id OR n.desired_run_id=r.id OR n.active_run_id IN(SELECT id FROM runs WHERE parent_task_id=t.id)))) ELSE NULL END)
        FROM run_tasks t JOIN runs r ON r.id=t.run_id WHERE r.id=$1 AND t.id=$2
    "#).bind(run).bind(task).bind(runtime).fetch_optional(pool).await.map_err(|e|ApiError::Internal(e.to_string()))?;
    value.ok_or_else(|| ApiError::NotFound(format!("task {task} not found for run {run}")))
}

impl CachedTask {
    pub(crate) async fn new(
        pool: &PgPool,
        run: i32,
        task: i64,
        section: &str,
        parameters: &Value,
    ) -> Result<Self, ApiError> {
        let variant = revision(&(task, parameters));
        let head = head(pool, run, task, section != "observables").await?;
        let poll_after_ms =
            head["live"]
                .as_bool()
                .unwrap_or(false)
                .then_some(super::polling::task_ms(
                    section,
                    head["campaign"] == true,
                    false,
                ));
        let source_revision = revision(&(VERSION, &head));
        let revision = revision(&(VERSION, &variant, &source_revision));
        Ok(Self {
            run,
            task,
            section: section.into(),
            variant,
            revision,
            source_revision,
            poll_after_ms,
            recorded: head["recorded"].as_i64(),
            sources: head["sources"].as_i64().unwrap_or(0),
        })
    }
    pub(crate) fn metadata(&self) -> Value {
        json!({"kind":self.section,"version":VERSION,"scope":{"kind":"task","task_id":self.task.to_string(),"run_id":self.run},"revision":self.revision,"source_revision":self.source_revision,"recorded_until_ms":self.recorded,"sources":self.sources})
    }
    pub(crate) fn unchanged(&self) -> Result<Response, ApiError> {
        encode_response(
            &json!({"not_modified":true,"resource":self.metadata(),"poll_after_ms":self.poll_after_ms}),
        )
    }
    pub(crate) async fn read(&self, pool: &PgPool) -> Result<Option<Response>, ApiError> {
        let bytes: Option<Vec<u8>> = sqlx::query_scalar("SELECT payload FROM dashboard_resources WHERE task_id=$1 AND kind=$2 AND variant=$3 AND version=$4 AND revision=$5 AND computed_at>now()-interval '30 minutes'")
            .bind(self.task).bind(&self.section).bind(&self.variant).bind(VERSION).bind(&self.revision).fetch_optional(pool).await.map_err(|e|ApiError::Internal(e.to_string()))?;
        Ok(bytes.map(bytes_response))
    }
    pub(crate) async fn finish(
        &self,
        pool: &PgPool,
        mut value: Value,
    ) -> Result<Response, ApiError> {
        let now = head(pool, self.run, self.task, self.section != "observables").await?;
        // A concurrent publication must never be cached under an earlier head.
        let stable =
            revision(&(VERSION, &self.variant, revision(&(VERSION, &now)))) == self.revision;
        value["poll_after_ms"] = json!(self.poll_after_ms);
        value["resource"] = self.metadata();
        if !stable {
            value["resource"]["revision"] = Value::Null;
        }
        let bytes = serde_json::to_vec(&value).map_err(|e| ApiError::Internal(e.to_string()))?;
        if stable
            && bytes.len() <= 32 * 1024 * 1024
            && value["panels"]
                .as_array()
                .is_some_and(|panels| !panels.is_empty())
        {
            sqlx::query("INSERT INTO dashboard_resources(run_id,kind,variant,version,revision,payload,task_id) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(task_id,kind) DO UPDATE SET variant=EXCLUDED.variant,version=EXCLUDED.version,revision=EXCLUDED.revision,payload=EXCLUDED.payload,computed_at=now()")
                .bind(self.run).bind(&self.section).bind(&self.variant).bind(VERSION).bind(&self.revision).bind(&bytes).bind(self.task).execute(pool).await.map_err(|e|ApiError::Internal(e.to_string()))?;
        }
        Ok(bytes_response(bytes))
    }
}

pub(crate) fn bytes_response(bytes: Vec<u8>) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}
pub(crate) fn encode_response(value: &Value) -> Result<Response, ApiError> {
    Ok(bytes_response(
        serde_json::to_vec(value).map_err(|e| ApiError::Internal(e.to_string()))?,
    ))
}
