use super::*;
use crate::server::panels::{key_value, key_value_panel, table_panel_with_payload};
use crate::server::task_panels::sample::{
    gammaloop_diagnostics_entries, gammaloop_timing_panel, point_value,
};
use std::collections::BTreeMap;

#[cfg(test)]
struct Child {
    label: String,
    run: i32,
    task: String,
    coefficient: f64,
    accumulator: AccumulatorState,
}

#[cfg(test)]
pub(super) async fn load(
    store: &PgStore,
    run: i32,
    task: &RunTask,
    group: Option<&str>,
) -> Result<Value, ApiError> {
    load_resource(store, run, task.id, group, None).await
}

pub(super) async fn load_resource(
    store: &PgStore,
    run: i32,
    task: i64,
    group: Option<&str>,
    if_revision: Option<&str>,
) -> Result<Value, ApiError> {
    use crate::stores::campaign_resources::{self, diagnostics::Diagnostics};
    super::super::resources::Kind::Diagnostics.require_merge()?;
    let settings = campaign_resources::settings(store.pool(), run, task)
        .await
        .map_err(crate::core::StoreError::from)?
        .ok_or_else(|| ApiError::NotFound("campaign task not found".into()))?;
    let reduced = campaign_resources::load::<Diagnostics>(store.pool(), &settings)
        .await
        .map_err(crate::core::StoreError::from)?;
    let data = &reduced.value;
    let total = (settings.defined_children as usize).max(data.children);
    let missing = data.missing + total.saturating_sub(data.children);
    fn group_id(key: &str) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        format!("{:016x}", h.finish())
    }
    let choices=data.groups.iter().map(|(key,g)|json!({"id":group_id(key),"label":if g.count<=5 {g.examples.join(", ")}else{format!("{} … ({} children)",g.examples.join(", "),g.count)}})).collect::<Vec<_>>();
    let chosen = data
        .groups
        .iter()
        .find(|(key, _)| Some(group_id(key)).as_deref() == group)
        .or_else(|| data.groups.iter().next());
    let selected_group = chosen.map(|(key, _)| group_id(key)).unwrap_or_default();
    let count = chosen.map_or(0, |(_, g)| g.count);
    let resource = json!({"kind":"diagnostics","version":super::super::resources::VERSION,
        "scope":{"kind":"task","run_id":settings.run_id,"task_id":task.to_string()},
        "revision":super::super::resources::revision(&(&reduced.revision,&selected_group,settings.defined_children,&settings.state)),
        "sources":total,"published_sources":count,"refreshed_children":reduced.refreshed});
    let poll_after_ms = ["active", "pending"]
        .contains(&settings.state.as_str())
        .then_some(super::super::resources::polling::task_ms(
            "diagnostics",
            true,
            false,
        ));
    if if_revision == resource["revision"].as_str() {
        return Ok(json!({"not_modified":true,"resource":resource,"poll_after_ms":poll_after_ms}));
    }
    let mut panels = vec![(
        "Diagnostic coverage",
        key_value_panel(
            "campaign_diagnostic_coverage",
            vec![
                key_value(
                    "scope",
                    "Source",
                    "Latest usable publishing stage per child",
                ),
                key_value(
                    "coverage",
                    "Children in this group / campaign",
                    format!("{count} / {total}"),
                ),
                key_value(
                    "missing",
                    "Unavailable children",
                    if missing == 0 {
                        "None".into()
                    } else {
                        format!(
                            "{missing}{}",
                            if data.missing_examples.is_empty() {
                                String::new()
                            } else {
                                format!(" (including {})", data.missing_examples.join(", "))
                            }
                        )
                    },
                ),
            ],
        ),
    )];
    if let Some((_, g)) = chosen {
        if g.diagnostics_count > 0 {
            let mut entries = gammaloop_diagnostics_entries(&g.diagnostics);
            entries.insert(
                0,
                key_value(
                    "coverage",
                    "Children with evaluation diagnostics",
                    format!("{} / {}", g.diagnostics_count, g.count),
                ),
            );
            panels.push((
                "Evaluation Diagnostics",
                key_value_panel("gammaloop_evaluation_diagnostics", entries),
            ));
            if let Some(panel) = gammaloop_timing_panel(&g.diagnostics) {
                panels.push(("Evaluation Timing Breakdown", panel));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        let points = g
            .points
            .iter()
            .chain(g.maxima.values())
            .filter(|p| {
                seen.insert((
                    p.run,
                    p.component.clone(),
                    p.stratum.to_string(),
                    p.raw.to_bits(),
                    p.contribution.to_bits(),
                ))
            })
            .map(|p| Extreme {
                child: p.child.clone(),
                task: p.task.clone(),
                run: p.run,
                component: p.component.clone(),
                stratum: p.stratum.clone(),
                raw: p.raw,
                contribution: p.contribution,
                point: point_value(p.point.as_ref()),
            })
            .collect();
        let (impact, points) = render_weights(&g.means, points, g.valid && missing == 0);
        panels.push(("Max Weight Impact", impact));
        panels.push(("Max Weight Points", points));
    }
    let mut result = response(
        format!("campaign:{run}:{task}:diagnostics:{selected_group}"),
        panels,
    );
    result["groups"] = json!(choices);
    result["selected_group"] = json!(selected_group);
    result["resource"] = resource;
    result["poll_after_ms"] = json!(poll_after_ms);
    result["run_id"] = json!(run);
    result["task_id"] = json!(task.to_string());
    result["state"] = json!(settings.state);
    Ok(result)
}

struct Extreme {
    child: String,
    task: String,
    run: i32,
    component: String,
    stratum: Value,
    raw: f64,
    contribution: f64,
    point: Value,
}
#[cfg(test)]
fn weight_panels(children: &[Child], complete: bool) -> (panels::PanelState, panels::PanelState) {
    let mut means: BTreeMap<String, f64> = BTreeMap::new();
    let mut points = vec![];
    let mut valid = complete;
    for child in children {
        if let AccumulatorState::Stratified(s) = &child.accumulator {
            for (k, stratum) in s.strata.iter().enumerate() {
                if stratum.attempts == 0 {
                    valid = false;
                    continue;
                }
                for (j, name) in s.plan.components.iter().enumerate() {
                    *means.entry(name.clone()).or_default() += child.coefficient * stratum.mean[j];
                    for (raw, point) in [&stratum.extrema[j].positive, &stratum.extrema[j].negative]
                        .into_iter()
                        .flatten()
                    {
                        points.push(Extreme {
                            child: child.label.clone(),
                            task: child.task.clone(),
                            run: child.run,
                            component: name.clone(),
                            stratum: json!(s.plan.partition.prefix(k)),
                            raw: *raw,
                            contribution: child.coefficient * raw / stratum.attempts as f64,
                            point: point_value(Some(point)),
                        });
                    }
                }
            }
        } else if let Some(v) = child.accumulator.pooled_vector() {
            for c in &v.components {
                if c.state.count <= 0 {
                    valid = false;
                    continue;
                }
                *means.entry(c.name.clone()).or_default() += child.coefficient * c.state.mean();
                for (raw, point) in [
                    (
                        c.state.max_weighted_positive,
                        &c.state.max_weighted_positive_sample,
                    ),
                    (
                        c.state.max_weighted_negative,
                        &c.state.max_weighted_negative_sample,
                    ),
                ] {
                    if point.is_none() && raw == 0.0 {
                        continue;
                    }
                    points.push(Extreme {
                        child: child.label.clone(),
                        task: child.task.clone(),
                        run: child.run,
                        component: c.name.clone(),
                        stratum: Value::Null,
                        raw,
                        contribution: child.coefficient * raw / c.state.count as f64,
                        point: point_value(point.as_ref()),
                    });
                }
            }
        }
    }
    render_weights(&means, points, valid)
}

fn render_weights(
    means: &BTreeMap<String, f64>,
    mut points: Vec<Extreme>,
    valid: bool,
) -> (panels::PanelState, panels::PanelState) {
    let impact = |p: &Extreme| {
        means
            .get(&p.component)
            .filter(|m| valid && **m != 0.0)
            .map(|m| p.contribution.abs() / m.abs())
    };
    points.sort_by(|a, b| b.contribution.abs().total_cmp(&a.contribution.abs()));
    let rows = means
        .iter()
        .map(|(component, mean)| {
            let p = points.iter().find(|p| p.component == *component);
            vec![
                json!(component),
                json!(valid.then_some(mean)),
                json!(p.and_then(impact)),
                json!(p.map(|p| p.child.as_str())),
            ]
        })
        .collect();
    let summary = table_panel_with_payload(
        "max_weight_summary",
        [
            "Component",
            "Group estimate",
            "Largest point impact",
            "Child",
        ]
        .map(String::from)
        .to_vec(),
        rows,
        Some(
            json!({"column_help":{"Largest point impact":"Absolute contribution to this group's estimate divided by its magnitude. Child coefficients and per-stratum attempt counts are included. Unavailable when child data is missing or the estimate is zero."}}),
        ),
    );
    let rows = points
        .iter()
        .take(100)
        .map(|p| {
            vec![
                json!(p.child),
                json!(p.run),
                json!(p.task),
                p.stratum.clone(),
                json!(p.component),
                json!(if p.contribution < 0.0 { "−" } else { "+" }),
                json!(p.raw),
                json!(p.contribution),
                json!(impact(p)),
                p.point.clone(),
            ]
        })
        .collect();
    let table = table_panel_with_payload(
        "max_weight_points",
        [
            "Child",
            "Run",
            "Task",
            "Stratum",
            "Component",
            "Sign",
            "Max Weighted Value",
            "Campaign contribution",
            "Impact",
            "Point",
        ]
        .map(String::from)
        .to_vec(),
        rows,
        Some(
            json!({"description":"Largest retained extrema (up to 100), ranked by absolute contribution to the selected group's estimate. These are retained diagnostic points, not every sample.",
            "column_formats":{"Max Weighted Value":"scientific","Campaign contribution":"scientific","Impact":"scientific"},
            "column_help":{"Impact":"Absolute contribution to the selected group estimate divided by its magnitude, including the child coefficient and stratum attempt count. Missing child data or a zero estimate leaves this unavailable.","Campaign contribution":"Coefficient × weighted value / sample count. Stratified values use the conditional contribution and that stratum's attempt count."}}),
        ),
    );
    (summary, table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{AccumulatorMomentConfig, TrainingProjection};
    use crate::evaluation::{Point, VectorAccumulatorState};
    fn child(label: &str, coefficient: f64, values: &[f64]) -> Child {
        let mut state = VectorAccumulatorState::from_config(
            vec!["real".into()],
            TrainingProjection::component("real"),
            None,
            AccumulatorMomentConfig::MaxOrder2,
        );
        for value in values {
            state
                .ingest_vector(&[*value], &Point::new(vec![0.5], vec![], 1.0))
                .unwrap();
        }
        Child {
            label: label.into(),
            run: 1,
            task: "infer".into(),
            coefficient,
            accumulator: AccumulatorState::Vector(state),
        }
    }
    #[test]
    fn extrema_use_child_coefficients_sample_counts_and_signed_campaign_mean() {
        let (summary, table) = weight_panels(
            &[
                child("A", 2.0, &[2., 4.]),
                child("B", -1.0, &[1., 1., 1., 5.]),
            ],
            true,
        );
        let summary = serde_json::to_value(summary).unwrap();
        let table = serde_json::to_value(table).unwrap();
        assert_eq!(summary["rows"][0][1], 4.0); // 2*3 - 2
        assert_eq!(table["rows"][0][0], "A");
        assert_eq!(table["rows"][0][7], 4.0); // 2*4 / 2
        assert_eq!(table["rows"][0][8], 1.0);
        let b = table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r[0] == "B" && r[6] == 5.0)
            .unwrap();
        assert_eq!(b[7], -1.25);
        assert_eq!(b[5], "−");
    }
    #[test]
    fn missing_children_or_zero_estimate_leave_impact_unavailable() {
        for (children, complete) in [
            (vec![child("A", 1.0, &[1., 3.])], false),
            (vec![child("A", 1.0, &[-1., 1.])], true),
        ] {
            let (_, points) = weight_panels(&children, complete);
            let value = serde_json::to_value(points).unwrap();
            assert!(
                value["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|r| r[8].is_null())
            );
        }
    }
}

#[cfg(test)]
mod stratified_tests {
    use super::*;
    use crate::Point;
    use crate::core::{
        AccumulatorConfig, StratificationConfig, StratificationPlan, TrainingProjection,
    };
    use crate::evaluation::accumulator::StratifiedAccumulatorState;
    #[test]
    fn campaign_extrema_respect_each_stratum_attempt_count() {
        let plan = StratificationPlan {
            proposal_id: "test".into(),
            partition: StratificationConfig::Voronoi {
                domain: crate::Domain::strata(vec![2]),
                centers: [(vec![0], vec![0., 0.]), (vec![1], vec![1., 1.])]
                    .into_iter()
                    .collect(),
                scales: None,
            },
            probabilities: Some(vec![0.25, 0.75]),
            components: vec!["x".into(), "y".into()],
        };
        let mut state = StratifiedAccumulatorState::new(
            plan,
            AccumulatorConfig::vector(
                vec!["x".into(), "y".into()],
                TrainingProjection::component("x"),
            ),
        )
        .unwrap();
        for (k, values, weight) in [(0, vec![2., 4.], 4.), (1, vec![1., 1., 1., 5.], 4. / 3.)] {
            let label = [k as i64];
            let point = Point::new(vec![0.5, 0.5], vec![k as i64], weight);
            for value in values {
                state
                    .push_with_diagnostics(
                        k,
                        &[value, 0.0],
                        weight,
                        true,
                        Some((&point, (&label, &label))),
                    )
                    .unwrap();
            }
        }
        let child = Child {
            label: "stratified".into(),
            run: 1,
            task: "infer".into(),
            coefficient: 2.,
            accumulator: AccumulatorState::Stratified(Box::new(state)),
        };
        let (summary, points) = weight_panels(&[child], true);
        let summary = serde_json::to_value(summary).unwrap();
        let points = serde_json::to_value(points).unwrap();
        assert_eq!(summary["rows"][0][1], 10.);
        assert_eq!(points["rows"][0][3], json!([0]));
        assert_eq!(points["rows"][0][6], 4.);
        assert_eq!(points["rows"][0][7], 4.);
        assert_eq!(points["rows"][0][8], 0.4);
    }
}
