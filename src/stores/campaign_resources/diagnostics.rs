use super::*;
use crate::evaluation::{AccumulatorState, GammaLoopDiagnostics, batch::DiagnosticSample};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Extreme {
    pub child: String,
    pub task: String,
    pub run: i32,
    pub component: String,
    pub stratum: Value,
    pub raw: f64,
    pub contribution: f64,
    pub point: Option<DiagnosticSample>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Group {
    pub count: usize,
    pub examples: Vec<String>,
    pub diagnostics: GammaLoopDiagnostics,
    pub diagnostics_count: usize,
    pub means: BTreeMap<String, f64>,
    pub valid: bool,
    pub points: Vec<Extreme>,
    pub maxima: BTreeMap<String, Extreme>,
}
impl Default for Group {
    fn default() -> Self {
        Self {
            count: 0,
            examples: vec![],
            diagnostics: Default::default(),
            diagnostics_count: 0,
            means: Default::default(),
            valid: true,
            points: vec![],
            maxima: Default::default(),
        }
    }
}
fn order(a: &Extreme, b: &Extreme) -> std::cmp::Ordering {
    b.contribution
        .abs()
        .total_cmp(&a.contribution.abs())
        .then_with(|| a.run.cmp(&b.run))
        .then_with(|| a.component.cmp(&b.component))
        .then_with(|| a.raw.total_cmp(&b.raw))
}
impl Group {
    fn trim(&mut self) {
        self.points.sort_by(order);
        self.points.truncate(100);
        self.examples.sort();
        self.examples.dedup();
        self.examples.truncate(5);
    }
    fn point(&mut self, p: Extreme) {
        if !p.contribution.is_finite() {
            self.valid = false;
            return;
        }
        self.maxima
            .entry(p.component.clone())
            .and_modify(|old| {
                if order(&p, old).is_lt() {
                    *old = p.clone();
                }
            })
            .or_insert_with(|| p.clone());
        self.points.push(p);
    }
}
impl Combine for Group {
    fn combine(&mut self, b: &Self) {
        self.count += b.count;
        self.examples.extend(b.examples.clone());
        self.valid &= b.valid;
        self.diagnostics.merge_in_place(b.diagnostics.clone());
        self.diagnostics_count += b.diagnostics_count;
        for (name, value) in &b.means {
            let sum = self.means.entry(name.clone()).or_default();
            *sum += value;
            if !sum.is_finite() {
                self.valid = false;
                *sum = 0.;
            }
        }
        for (name, p) in &b.maxima {
            self.maxima
                .entry(name.clone())
                .and_modify(|old| {
                    if order(p, old).is_lt() {
                        *old = p.clone();
                    }
                })
                .or_insert_with(|| p.clone());
        }
        self.points.extend(b.points.clone());
        self.trim();
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Diagnostics {
    pub groups: BTreeMap<String, Group>,
    pub children: usize,
    pub missing: usize,
    pub missing_examples: Vec<String>,
}
impl Combine for Diagnostics {
    fn combine(&mut self, b: &Self) {
        self.children += b.children;
        self.missing += b.missing;
        self.missing_examples.extend(b.missing_examples.clone());
        self.missing_examples.sort();
        self.missing_examples.dedup();
        self.missing_examples.truncate(5);
        for (key, group) in &b.groups {
            self.groups.entry(key.clone()).or_default().combine(group);
        }
    }
}
impl Resource for Diagnostics {
    const KIND: &'static str = "diagnostics";
    async fn leaf(
        conn: &mut PgConnection,
        settings: &Settings,
        child: i32,
    ) -> Result<Option<Self>, sqlx::Error> {
        let Some(source) =
            super::source::load(conn, settings, child, super::source::Kind::Diagnostics).await?
        else {
            return Ok(None);
        };
        let mut out = Self {
            children: 1,
            ..Default::default()
        };
        let Some(accumulator) = source.accumulator.as_ref() else {
            out.missing = 1;
            out.missing_examples.push(source.label);
            return Ok(Some(out));
        };
        let components: Vec<String> = if let AccumulatorState::Stratified(s) = accumulator {
            s.plan.components.clone()
        } else {
            accumulator
                .pooled_vector()
                .map(|v| v.components.iter().map(|c| c.name.clone()).collect())
                .unwrap_or_default()
        };
        if components.is_empty() {
            out.missing = 1;
            out.missing_examples.push(source.label);
            return Ok(Some(out));
        }
        let evaluator = if accumulator.gammaloop().is_some() {
            json!({"kind":"gammaloop"})
        } else {
            source.evaluator
        };
        let key = serde_json::to_string(&json!([components, source.domain, evaluator])).unwrap();
        let mut group = Group {
            count: 1,
            examples: vec![source.label.clone()],
            ..Default::default()
        };
        if let Some(g) = accumulator.gammaloop()
            && source.has_diagnostics
        {
            group.diagnostics = g.diagnostics.clone();
            group.diagnostics_count = 1;
        }
        let task = source.task.as_ref().map(|t| t.name.as_str()).unwrap_or("");
        let point = |component: String,
                     stratum: Value,
                     raw: f64,
                     contribution: f64,
                     p: Option<DiagnosticSample>| Extreme {
            child: source.label.clone(),
            task: task.into(),
            run: source.run,
            component,
            stratum,
            raw,
            contribution,
            point: p,
        };
        if let AccumulatorState::Stratified(s) = accumulator {
            for (k, stratum) in s.strata.iter().enumerate() {
                if stratum.attempts == 0 {
                    group.valid = false;
                    continue;
                }
                for (j, name) in s.plan.components.iter().enumerate() {
                    *group.means.entry(name.clone()).or_default() +=
                        source.coefficient * stratum.mean[j];
                    for (raw, p) in [&stratum.extrema[j].positive, &stratum.extrema[j].negative]
                        .into_iter()
                        .flatten()
                    {
                        group.point(point(
                            name.clone(),
                            json!(s.plan.partition.prefix(k)),
                            *raw,
                            source.coefficient * raw / stratum.attempts as f64,
                            Some(p.clone()),
                        ));
                    }
                }
            }
        } else if let Some(v) = accumulator.pooled_vector() {
            for c in &v.components {
                if c.state.count <= 0 {
                    group.valid = false;
                    continue;
                }
                *group.means.entry(c.name.clone()).or_default() +=
                    source.coefficient * c.state.mean();
                for (raw, p) in [
                    (
                        c.state.max_weighted_positive,
                        &c.state.max_weighted_positive_sample,
                    ),
                    (
                        c.state.max_weighted_negative,
                        &c.state.max_weighted_negative_sample,
                    ),
                ] {
                    if p.is_none() && raw == 0. {
                        continue;
                    }
                    group.point(point(
                        c.name.clone(),
                        Value::Null,
                        raw,
                        source.coefficient * raw / c.state.count as f64,
                        p.clone(),
                    ));
                }
            }
        }
        for mean in group.means.values_mut() {
            if !mean.is_finite() {
                group.valid = false;
                *mean = 0.;
            }
        }
        group.trim();
        out.groups.insert(key, group);
        Ok(Some(out))
    }
}
