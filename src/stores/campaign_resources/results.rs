//! Independent estimates and histogram contributions compose without rereading
//! inactive accumulators. Provenance stays in small per-child publication rows.
use super::*;
use crate::core::{
    CampaignPublication, CampaignResultView, MeasurementResult, TaskMeasurementSpec,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Results {
    #[serde(default)]
    pub sampling_statistics: crate::evaluation::accumulator::SamplingStatistics,
    pub publication: Option<CampaignPublication>,
    pub metrics: Option<Vec<MeasurementResult>>,
    incompatible_metrics: bool,
    pub children: usize,
    pub contributing: usize,
}
fn metrics(a: &[MeasurementResult], b: &[MeasurementResult]) -> Option<Vec<MeasurementResult>> {
    a.iter()
        .map(|left| {
            let right = b
                .iter()
                .find(|r| r.name == left.name && r.component == left.component)?;
            let mut out = left.clone();
            out.value += right.value;
            out.uncertainty = left
                .uncertainty
                .zip(right.uncertainty)
                .map(|(a, b)| a.hypot(b));
            out.sample_count = left.sample_count.saturating_add(right.sample_count);
            if left.pooled.is_some() || right.pooled.is_some() {
                let a = left.pooled.clone().unwrap_or(crate::core::MeanEstimate {
                    mean: left.value,
                    error: left.uncertainty,
                });
                let b = right.pooled.clone().unwrap_or(crate::core::MeanEstimate {
                    mean: right.value,
                    error: right.uncertainty,
                });
                out.pooled = Some(crate::core::MeanEstimate {
                    mean: a.mean + b.mean,
                    error: a.error.zip(b.error).map(|(a, b)| a.hypot(b)),
                });
            }
            Some(out)
        })
        .collect()
}
impl Combine for Results {
    fn combine(&mut self, b: &Self) {
        self.sampling_statistics.add(&b.sampling_statistics);
        self.publication = None;
        self.children += b.children;
        self.contributing += b.contributing;
        self.incompatible_metrics |= b.incompatible_metrics;
        self.metrics = match (&self.metrics, &b.metrics) {
            (Some(a), Some(b)) => {
                let value = metrics(a, b);
                self.incompatible_metrics |= value.is_none();
                value
            }
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        if self.incompatible_metrics {
            self.metrics = None;
        }
    }
}

impl Resource for Results {
    const KIND: &'static str = "result";
    async fn leaf(
        conn: &mut PgConnection,
        settings: &Settings,
        child: i32,
    ) -> Result<Option<Self>, sqlx::Error> {
        let Some(source) =
            super::source::load(conn, settings, child, super::source::Kind::Estimates).await?
        else {
            return Ok(None);
        };
        let measurement: TaskMeasurementSpec = decode(settings.measurement.clone())?;
        let sampling_statistics = source
            .accumulator
            .as_ref()
            .and_then(crate::evaluation::accumulator::SamplingStatistics::from_accumulator)
            .map(|s| s.scaled(source.coefficient))
            .unwrap_or_default();
        let raw = source
            .accumulator
            .as_ref()
            .zip(source.task.as_ref())
            .and_then(|(a, t)| {
                crate::services::measurement::project_measurement_results(
                    a,
                    &measurement,
                    source.rate,
                    t,
                )
                .ok()
            });
        let absolute = source
            .accumulator
            .as_ref()
            .zip(raw.as_ref())
            .map(|(a, r)| crate::services::measurement::absolute_component_results(a, r));
        let mut weighted = raw.clone();
        for r in weighted.iter_mut().flatten() {
            r.value *= source.coefficient;
            r.uncertainty = r.uncertainty.map(|v| v * source.coefficient.abs());
            r.estimator = crate::core::EstimateKind::IndependentSum;
            if let Some(pooled) = &mut r.pooled {
                pooled.mean *= source.coefficient;
                pooled.error = pooled.error.map(|v| v * source.coefficient.abs());
            }
        }
        let publication = CampaignPublication {
            run_id: child,
            name: source.label,
            coefficient: source.coefficient,
            state: source.state,
            failure_reason: source.failure,
            final_stage_ready: source.final_ready,
            work_samples: source.work_samples,
            result_source: source.source,
            results: raw,
            absolute_results: absolute,
            completed_samples_per_second: source.rate,
            observable_names: Vec::new(),
        };
        Ok(Some(Self {
            sampling_statistics,
            children: 1,
            contributing: usize::from(weighted.is_some()),
            metrics: weighted,
            publication: Some(publication),
            ..Default::default()
        }))
    }
}

pub(crate) async fn view(
    pool: &PgPool,
    run: i32,
    task: i64,
) -> Result<CampaignResultView, sqlx::Error> {
    let settings = super::settings(pool, run, task)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    // Keep the publication catalog and aggregate from the same source snapshot.
    for attempt in 0..4 {
        let result=async {
            let mut tx=pool.begin().await?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
            let reduced=super::load_in::<Results>(&mut tx,&settings).await?;
            let rows:Vec<Value>=sqlx::query_scalar("SELECT payload->'publication' FROM campaign_resource_nodes WHERE task_id=$1 AND kind='result' AND level=0 ORDER BY bucket")
                .bind(task).fetch_all(&mut *tx).await?;
            let children:Vec<CampaignPublication>=rows.into_iter().map(decode).collect::<Result<_,_>>()?;
            let observables=None;
            // Telemetry and task state invalidate scheduling metadata too. Only
            // scientific content/provenance should create a new result snapshot.
            let provenance:Vec<_>=children.iter().map(|p|(&p.name,p.run_id,p.coefficient,&p.result_source)).collect();
            let content=serde_json::to_vec(&(&reduced.settings.measurement,&reduced.value.metrics,&reduced.value.sampling_statistics,&observables,provenance))
                .map_err(|e|sqlx::Error::Protocol(e.to_string()))?;
            let revision=format!("{:x}",Sha256::digest(content));
            tx.commit().await?;
            super::acknowledge(pool,task,"result",&reduced).await;
            Ok::<_,sqlx::Error>(CampaignResultView {measurement:decode(reduced.settings.measurement.clone())?,children,results:reduced.value.metrics,observables,revision,sampling_statistics:reduced.value.sampling_statistics})
        }.await;
        match result {
            Err(ref e)
                if attempt < 3
                    && matches!(
                        e.as_database_error().and_then(|e| e.code()).as_deref(),
                        Some("40001" | "40P01")
                    ) => {}
            value => return value,
        }
    }
    unreachable!()
}
