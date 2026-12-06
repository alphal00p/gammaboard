//! Independent estimates and histogram contributions compose without rereading
//! inactive accumulators. Provenance stays in small per-child publication rows.
use super::*;
use crate::core::{
    CampaignPublication, CampaignResultView, MeasurementResult, TaskMeasurementSpec,
};
use crate::services::results::{combine_histogram, combine_independent_observables};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Histogram {
    value: Value,
    contributors: usize,
    incompatible: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Results {
    pub publication: Option<CampaignPublication>,
    pub metrics: Option<Vec<MeasurementResult>>,
    incompatible_metrics: bool,
    histograms: BTreeMap<String, Histogram>,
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
        for (name, histogram) in &b.histograms {
            match self.histograms.entry(name.clone()) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(histogram.clone());
                }
                std::collections::btree_map::Entry::Occupied(mut e) => {
                    let a = e.get_mut();
                    a.contributors += histogram.contributors;
                    a.incompatible |= histogram.incompatible;
                    if !a.incompatible {
                        if let Some(value) =
                            combine_histogram(&[(1., &a.value), (1., &histogram.value)])
                        {
                            a.value = value;
                        } else {
                            a.incompatible = true;
                        }
                    }
                }
            }
        }
    }
}
impl Results {
    fn bundle(&self, publications: &[CampaignPublication], total: usize) -> Option<Value> {
        if self.histograms.is_empty() {
            return None;
        }
        let included: BTreeSet<_> = self
            .histograms
            .iter()
            .filter(|(_, h)| !h.incompatible)
            .map(|(n, _)| n.clone())
            .collect();
        let contributors: BTreeSet<_> = publications
            .iter()
            .filter(|p| p.observable_names.iter().any(|n| included.contains(n)))
            .map(|p| p.name.clone())
            .collect();
        let missing: Vec<_> = publications
            .iter()
            .filter(|p| !contributors.contains(&p.name))
            .map(|p| p.name.clone())
            .collect();
        let coverage = |names: Vec<String>| {
            let absent: Vec<_> = {
                let included: BTreeSet<&str> = names.iter().map(String::as_str).collect();
                publications
                    .iter()
                    .filter(|p| !included.contains(p.name.as_str()))
                    .map(|p| p.name.clone())
                    .collect()
            };
            json!({"contributing_count":names.len(),"partial":names.len()<total,"total_children":total,"missing":absent,"contributing":names})
        };
        let histograms: BTreeMap<_, _> = self
            .histograms
            .iter()
            .filter(|(_, h)| !h.incompatible)
            .map(|(name, h)| {
                let mut value = h.value.clone();
                value["coverage"] = coverage(
                    publications
                        .iter()
                        .filter(|p| p.observable_names.contains(name))
                        .map(|p| p.name.clone())
                        .collect(),
                );
                (name.clone(), value)
            })
            .collect();
        let primary = ["higgs_pt", "integral"]
            .into_iter()
            .find(|n| histograms.contains_key(*n))
            .map(str::to_owned)
            .or_else(|| histograms.keys().next().cloned());
        let mut global = coverage(contributors.into_iter().collect());
        global["missing"] = json!(missing);
        Some(
            json!({"estimator":"independent_sum","statistics_kind":"independent_child_estimates",
            "estimator_note":"Available child observable estimates are summed with the campaign coefficients; errors are combined in quadrature. Partial errors cover included contributions only. Missing children are not measured zeros.",
            "primary_histogram_name":primary,"histograms":histograms,"coverage":global,
            "omitted_incompatible_histograms":self.histograms.iter().filter(|(_,h)|h.incompatible).map(|(n,_)|n).collect::<Vec<_>>()}),
        )
    }
}
impl Resource for Results {
    const KIND: &'static str = "result";
    async fn leaf(
        conn: &mut PgConnection,
        settings: &Settings,
        child: i32,
    ) -> Result<Option<Self>, sqlx::Error> {
        let Some(source) = super::source::load(conn, settings, child, false).await? else {
            return Ok(None);
        };
        let measurement: TaskMeasurementSpec = decode(settings.measurement.clone())?;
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
        let bundle = combine_independent_observables(&[(
            &source.label,
            source.coefficient,
            source.accumulator.as_ref(),
        )]);
        let histograms: BTreeMap<String, Histogram> = bundle
            .as_ref()
            .and_then(|v| v["histograms"].as_object())
            .into_iter()
            .flatten()
            .map(|(n, h)| {
                let mut h = h.clone();
                h.as_object_mut().unwrap().remove("coverage");
                (
                    n.clone(),
                    Histogram {
                        value: h,
                        contributors: 1,
                        incompatible: false,
                    },
                )
            })
            .collect();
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
            observable_names: histograms.keys().cloned().collect(),
        };
        Ok(Some(Self {
            children: 1,
            contributing: usize::from(weighted.is_some()),
            metrics: weighted,
            histograms,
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
            let observables=reduced.value.bundle(&children,reduced.settings.defined_children as usize);
            // Telemetry and task state invalidate scheduling metadata too. Only
            // scientific content/provenance should create a new result snapshot.
            let provenance:Vec<_>=children.iter().map(|p|(&p.name,p.run_id,p.coefficient,&p.result_source)).collect();
            let content=serde_json::to_vec(&(&reduced.settings.measurement,&reduced.value.metrics,&observables,provenance))
                .map_err(|e|sqlx::Error::Protocol(e.to_string()))?;
            let revision=format!("{:x}",Sha256::digest(content));
            tx.commit().await?;
            super::acknowledge(pool,task,"result",&reduced).await;
            Ok::<_,sqlx::Error>(CampaignResultView {measurement:decode(reduced.settings.measurement.clone())?,children,results:reduced.value.metrics,observables,revision})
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

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(sum: f64, variance: f64) -> Value {
        json!({"kind":"continuous","title":"same title","sample_count":4,"bins":[{"start":0.,"stop":1.,"sum_weights":sum,"sum_weights_squared":sum*sum/4.+variance*12.}]})
    }
    #[test]
    fn histogram_tree_matches_flat_independent_sums_and_preserves_distinct_names() {
        let raw_inputs: Vec<_> = (0..40)
            .map(|i| (if i % 3 == 0 { -0.5 } else { 2. }, raw(i as f64 + 4., 0.25)))
            .collect();
        let mut leaves = Vec::new();
        for (coefficient, histogram) in &raw_inputs {
            let value = combine_histogram(&[(*coefficient, histogram)]).unwrap();
            leaves.push(Results {
                children: 1,
                histograms: [
                    (
                        "jet_002".into(),
                        Histogram {
                            value: value.clone(),
                            contributors: 1,
                            incompatible: false,
                        },
                    ),
                    (
                        "jet_010".into(),
                        Histogram {
                            value,
                            contributors: 1,
                            incompatible: false,
                        },
                    ),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            });
        }
        let mut tree = Results::default();
        for chunk in leaves.chunks(8) {
            let mut partial = Results::default();
            for leaf in chunk {
                partial.combine(leaf);
            }
            tree.combine(&partial);
        }
        let flat = combine_histogram(&raw_inputs.iter().map(|(c, h)| (*c, h)).collect::<Vec<_>>())
            .unwrap();
        assert_eq!(tree.histograms.len(), 2);
        for name in ["jet_002", "jet_010"] {
            let value = &tree.histograms[name].value;
            assert_eq!(value["sample_count"], flat["sample_count"]);
            for key in ["value", "error"] {
                assert!(
                    (value["bins"][0][key].as_f64().unwrap()
                        - flat["bins"][0][key].as_f64().unwrap())
                    .abs()
                        < 1e-12
                );
            }
        }
        let mut mismatched = leaves[0].clone();
        mismatched.histograms.get_mut("jet_002").unwrap().value["bins"][0]["stop"] = json!(2.);
        tree.combine(&mismatched);
        assert!(tree.histograms["jet_002"].incompatible);
        assert!(!tree.histograms["jet_010"].incompatible);
    }
}
