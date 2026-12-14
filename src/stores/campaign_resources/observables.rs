//! One inactive numerical baseline, never a tree of per-child histogram copies.
//! Old source references belong to GammaBoard; crate updates own only arithmetic.
use super::*;
use crate::core::{CampaignPublication, ResultSourceRef};

#[cfg(feature = "symbolica")]
mod enabled {
    use super::*;
    use crate::evaluation::{observable_estimates as estimates, observables::*};
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};

    /// Application cache discriminator, separate from the crate's independent-aggregate
    /// protocol. 3: baselines built on FeynKit independent protocol 3 (upper-edge layouts).
    const VERSION: i32 = 3;
    #[derive(Clone, Serialize, Deserialize, PartialEq)]
    struct Member {
        source: ResultSourceRef,
        coefficient: f64,
        names: Vec<String>,
        counts: BTreeMap<String, usize>,
    }
    #[derive(Clone, Serialize, Deserialize)]
    struct Baseline {
        version: i32,
        schemas: BTreeSet<String>,
        histograms: BTreeMap<String, IndependentEstimateAccumulator>,
        omitted: BTreeSet<String>,
        display: BTreeMap<String, Value>,
        members: BTreeMap<i32, Member>,
        updates_since_rebuild: usize,
    }
    struct Input {
        schema: ObservableSnapshotBundle,
        key: String,
        primary: IndependentEstimateAccumulator,
        member: Member,
    }
    fn protocol(error: impl std::fmt::Display) -> sqlx::Error {
        sqlx::Error::Protocol(error.to_string())
    }
    /// A child's source and coefficient when it has data worth representing.
    fn usable(child: &CampaignPublication) -> Option<(&ResultSourceRef, f64)> {
        child
            .result_source
            .as_ref()
            .filter(|source| source.sample_count > 0 && source.snapshot_id.is_some())
            .map(|source| (source, child.coefficient))
    }
    async fn input(
        conn: &mut PgConnection,
        source: &ResultSourceRef,
        coefficient: f64,
    ) -> Result<Option<Input>, sqlx::Error> {
        let Some(state) = super::source::load_exact(conn, source).await? else {
            return Err(sqlx::Error::RowNotFound);
        };
        prepare(&state, source, coefficient)
    }
    fn prepare(
        state: &crate::AccumulatorState,
        source: &ResultSourceRef,
        coefficient: f64,
    ) -> Result<Option<Input>, sqlx::Error> {
        let Some(primary) = estimates::primary(state).map_err(protocol)? else {
            return Ok(None);
        };
        let raw = state
            .gammaloop()
            .unwrap()
            .snapshot_bundle()
            .map_err(protocol)?;
        let key = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(primary.layout()).map_err(protocol)?)
        );
        let mut names = Vec::new();
        for (name, histogram) in primary.histograms() {
            if histogram.present_contributors() == 0 {
                continue;
            }
            let mut available = true;
            for i in 0..histogram.layout().bins().len() {
                available &= histogram.mean(i).map_err(protocol)?.value.is_some();
            }
            if available {
                names.push(name.clone());
            }
        }
        let counts = raw
            .histograms
            .iter()
            .map(|(name, h)| (name.clone(), h.sample_count))
            .collect();
        let schema = raw;
        Ok(Some(Input {
            schema,
            key,
            primary,
            member: Member {
                source: source.clone(),
                coefficient,
                names,
                counts,
            },
        }))
    }
    /// Moves one child's represented contribution from `old` to `new` in every
    /// histogram accumulator as a single transaction: an add, an exact removal,
    /// or a replacement checked end to end rather than through a removed-only
    /// intermediate. Every accumulator preflights with `prepare_update` before
    /// any commits, so `Ok(false)` (rebuild) and errors leave `baseline` unchanged.
    fn transition(
        baseline: &mut Baseline,
        old: Option<&Input>,
        new: Option<&Input>,
    ) -> Result<bool, sqlx::Error> {
        let mut parts = BTreeMap::new();
        for (name, histogram) in &baseline.histograms {
            let part = |input: Option<&Input>| {
                input
                    .filter(|input| input.member.names.contains(name))
                    .map(|input| {
                        estimates::contribution(
                            histogram.layout(),
                            &input.primary,
                            input.member.coefficient,
                            true,
                        )
                        .map_err(protocol)
                    })
                    .transpose()
            };
            let (remove, add) = (part(old)?, part(new)?);
            if remove.is_some() || add.is_some() {
                parts.insert(name.clone(), (remove, add));
            }
        }
        let mut prepared = Vec::with_capacity(parts.len());
        for (name, histogram) in &mut baseline.histograms {
            let Some((remove, add)) = parts.get(name) else {
                continue;
            };
            match histogram.prepare_update(remove.as_ref(), add.as_ref()) {
                Ok(update) => prepared.push(update),
                Err(ObservableError::RebuildRequired) => return Ok(false),
                Err(error) => return Err(protocol(error)),
            }
        }
        prepared
            .into_iter()
            .for_each(PreparedEstimateUpdate::commit);
        Ok(true)
    }
    /// Brings child `id` from its represented member, if any, to `next`, or
    /// removes it when `next` is `None`. `Ok(false)` asks for a rebuild.
    async fn reconcile(
        conn: &mut PgConnection,
        state: &mut Baseline,
        id: i32,
        next: Option<(&ResultSourceRef, f64)>,
    ) -> Result<bool, sqlx::Error> {
        let previous = state.members.get(&id).cloned();
        // Without this member a mixed layout might become compatible again.
        if previous.is_some() && !state.omitted.is_empty() {
            return Ok(false);
        }
        let old = match previous {
            Some(member) if !member.names.is_empty() => {
                match input(conn, &member.source, member.coefficient).await {
                    // Remove exactly the histograms this member was added to.
                    Ok(Some(old)) => Some(Input { member, ..old }),
                    Ok(None) | Err(sqlx::Error::RowNotFound) => return Ok(false),
                    Err(error) => return Err(error),
                }
            }
            _ => None,
        };
        let new = match next {
            Some((source, coefficient)) => input(conn, source, coefficient).await?,
            None => None,
        };
        if new
            .as_ref()
            .is_some_and(|new| !state.schemas.contains(&new.key))
            || !transition(state, old.as_ref(), new.as_ref())?
        {
            return Ok(false);
        }
        state.updates_since_rebuild += usize::from(old.is_some()) + usize::from(new.is_some());
        match (new, next) {
            (Some(new), _) => {
                state.members.insert(id, new.member);
            }
            (None, Some((source, coefficient))) => {
                state.members.insert(
                    id,
                    Member {
                        source: source.clone(),
                        coefficient,
                        names: Vec::new(),
                        counts: BTreeMap::new(),
                    },
                );
            }
            (None, None) => {
                state.members.remove(&id);
            }
        }
        Ok(true)
    }
    fn roundoff_exceeds_budget(state: &Baseline) -> bool {
        state
            .histograms
            .values()
            .flat_map(|a| a.histograms().values())
            .any(|histogram| {
                (0..histogram.layout().bins().len() + 2).any(|i| {
                    let Ok(mean) = histogram.mean(i) else {
                        return true;
                    };
                    let Some(value) = mean.value else {
                        return false;
                    };
                    let error = histogram.bin(i).ok().and_then(|v| v.error).unwrap_or(0.);
                    // Relative arithmetic budget, separate from Monte Carlo error.
                    let variance = histogram.covariance(i, i).ok();
                    mean.absolute_roundoff > (1e-12 * value.abs()).max(1e-6 * error)
                        || variance.is_some_and(|v| {
                            v.value
                                .is_some_and(|value| v.absolute_roundoff > 1e-12 * value.abs())
                        })
                })
            })
    }
    async fn rebuild(
        conn: &mut PgConnection,
        children: &[CampaignPublication],
    ) -> Result<Baseline, sqlx::Error> {
        // Retain one validated representative per distinct schema, not each
        // child's data. Contributions themselves are loaded sequentially below.
        let mut schemas = BTreeMap::new();
        let mut display = BTreeMap::new();
        for child in children {
            if let Some((source, coefficient)) = usable(child)
                && let Some(input) = input(conn, source, coefficient).await?
            {
                for (name, histogram) in &input.schema.histograms {
                    display
                        .entry(name.clone())
                        .or_insert_with(|| estimates::presentation(histogram));
                }
                schemas.entry(input.key).or_insert(input.schema);
            }
        }
        empty(schemas, display)
    }
    /// One accumulator per histogram name over all schemas' layouts, so a child
    /// lacking a histogram (or with unknown bins) leaves it partial, not unknown.
    fn empty(
        schemas: BTreeMap<String, ObservableSnapshotBundle>,
        display: BTreeMap<String, Value>,
    ) -> Result<Baseline, sqlx::Error> {
        let names = schemas
            .values()
            .flat_map(|s| s.histograms.keys().cloned())
            .collect::<BTreeSet<_>>();
        let mut histograms = BTreeMap::new();
        let mut omitted = BTreeSet::new();
        for name in names {
            let parts = schemas
                .values()
                .filter_map(|s| {
                    s.histograms.get(&name).map(|h| ObservableSnapshotBundle {
                        definition: s.definition.clone(),
                        histograms: [(name.clone(), h.clone())].into(),
                    })
                })
                .collect::<Vec<_>>();
            match IndependentEstimateLayout::from_snapshots(&parts)
                .and_then(IndependentEstimateLayout::into_accumulator)
            {
                Ok(histogram) => {
                    histograms.insert(name, histogram);
                }
                Err(
                    ObservableError::IncompatibleState(_) | ObservableError::IncompatibleDefinition,
                ) => {
                    omitted.insert(name);
                }
                Err(error) => return Err(protocol(error)),
            }
        }
        Ok(Baseline {
            version: VERSION,
            schemas: schemas.into_keys().collect(),
            histograms,
            omitted,
            display,
            members: BTreeMap::new(),
            updates_since_rebuild: 0,
        })
    }

    pub(super) async fn detach(
        conn: &mut PgConnection,
        task: i64,
        child: i32,
    ) -> Result<(), sqlx::Error> {
        let saved: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT payload FROM campaign_observable_baselines WHERE task_id=$1 AND valid AND format_version=$2",
        ).bind(task).bind(VERSION).fetch_optional(&mut *conn).await?;
        if let Some(bytes) = saved {
            let mut state: Baseline =
                crate::evaluation::accumulator_payload::unpack(&bytes).map_err(protocol)?;
            // Dropping a distinct layout can change the common binning even
            // for a child that only contributed to the temporary active view.
            let mut valid = state.schemas.len() <= 1;
            if valid && state.members.contains_key(&child) {
                valid = reconcile(conn, &mut state, child, None).await?
                    && !roundoff_exceeds_budget(&state);
                if valid {
                    let bytes =
                        crate::evaluation::accumulator_payload::pack(&state).map_err(protocol)?;
                    sqlx::query(
                        "UPDATE campaign_observable_baselines SET payload=$2 WHERE task_id=$1",
                    )
                    .bind(task)
                    .bind(bytes)
                    .execute(&mut *conn)
                    .await?;
                }
            }
            if !valid {
                sqlx::query(
                    "UPDATE campaign_observable_baselines SET valid=false WHERE task_id=$1",
                )
                .bind(task)
                .execute(&mut *conn)
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn view(
        conn: &mut PgConnection,
        settings: &Settings,
        children: &[CampaignPublication],
    ) -> Result<Option<Value>, sqlx::Error> {
        let active: BTreeSet<i32> = sqlx::query_scalar(
            "SELECT child_run_id FROM campaign_observable_manifest($1) WHERE active",
        )
        .bind(settings.task_id)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        let saved: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT payload FROM campaign_observable_baselines WHERE task_id=$1 AND valid AND format_version=$2",
        )
        .bind(settings.task_id).bind(VERSION)
        .fetch_optional(&mut *conn)
        .await?;
        let mut baseline = saved
            .as_deref()
            .map(crate::evaluation::accumulator_payload::unpack::<Baseline>)
            .transpose()
            .map_err(protocol)?;
        let mut rebuilt = false;
        loop {
            if baseline.as_ref().is_none_or(|b| b.version != VERSION) {
                baseline = Some(rebuild(conn, children).await?);
                rebuilt = true;
            }
            let state = baseline.as_mut().unwrap();
            let original_members = state.members.clone();
            let mut retry = false;
            let inactive = children
                .iter()
                .filter(|c| !active.contains(&c.run_id))
                .map(|c| (c.run_id, usable(c)))
                .collect::<BTreeMap<_, _>>();
            // The persistent baseline represents exactly the usable inactive
            // children: one atomic add, removal or replacement per changed child.
            let mut ids = state.members.keys().copied().collect::<BTreeSet<_>>();
            ids.extend(inactive.keys());
            for id in ids {
                let next = inactive.get(&id).copied().flatten();
                if state.members.get(&id).map(|m| (&m.source, m.coefficient)) == next {
                    continue;
                }
                if !reconcile(conn, state, id, next).await? {
                    retry = true;
                    break;
                }
            }
            // Active children enter only this temporary view.
            let mut complete = state.clone();
            if !retry {
                for child in children.iter().filter(|c| active.contains(&c.run_id)) {
                    if let Some(next) = usable(child)
                        && !reconcile(conn, &mut complete, child.run_id, Some(next)).await?
                    {
                        retry = true;
                        break;
                    }
                }
            }
            if !rebuilt
                && (state.updates_since_rebuild >= 256 || roundoff_exceeds_budget(&complete))
            {
                retry = true;
            }
            if retry {
                if rebuilt {
                    return Err(protocol("observable layout/source changed during rebuild"));
                }
                baseline = None;
                continue;
            }
            if rebuilt {
                state.updates_since_rebuild = 0;
            }
            if settings.state != "completed" && (rebuilt || original_members != state.members) {
                let payload =
                    crate::evaluation::accumulator_payload::pack(state).map_err(protocol)?;
                sqlx::query("INSERT INTO campaign_observable_baselines(task_id,payload,valid,format_version) VALUES($1,$2,true,$3) ON CONFLICT(task_id) DO UPDATE SET payload=EXCLUDED.payload,valid=true,format_version=EXCLUDED.format_version")
                    .bind(settings.task_id).bind(payload).bind(VERSION).execute(&mut *conn).await?;
                if rebuilt {
                    sqlx::query("DELETE FROM campaign_observable_sources WHERE task_id=$1")
                        .bind(settings.task_id)
                        .execute(&mut *conn)
                        .await?;
                } else {
                    for run in original_members
                        .keys()
                        .filter(|id| !state.members.contains_key(id))
                    {
                        sqlx::query("DELETE FROM campaign_observable_sources WHERE task_id=$1 AND child_run_id=$2")
                            .bind(settings.task_id).bind(run).execute(&mut *conn).await?;
                    }
                }
                for (run, member) in &state.members {
                    if !rebuilt && original_members.get(run) == Some(member) {
                        continue;
                    }
                    sqlx::query("INSERT INTO campaign_observable_sources(task_id,child_run_id,source_task_id,source_id,coefficient) VALUES($1,$2,$3,$4,$5) ON CONFLICT(task_id,child_run_id) DO UPDATE SET source_task_id=EXCLUDED.source_task_id,source_id=EXCLUDED.source_id,coefficient=EXCLUDED.coefficient")
                        .bind(settings.task_id).bind(run).bind(member.source.task_id).bind(&member.source.snapshot_id).bind(member.coefficient).execute(&mut *conn).await?;
                }
            }
            let defined: Vec<String> = sqlx::query_scalar(
                "SELECT label FROM campaign_resource_definitions WHERE task_id=$1 ORDER BY label",
            )
            .bind(settings.task_id)
            .fetch_all(&mut *conn)
            .await?;
            let total = settings.defined_children as usize;
            let coverage = |included: &BTreeSet<i32>| {
                json!({"contributing_count":included.len(),"total_children":total,"partial":included.len()<total,
                "contributing":children.iter().filter(|c|included.contains(&c.run_id)).map(|c|&c.name).collect::<Vec<_>>(),
                "missing":defined.iter().filter(|name| !children.iter().any(|c| &c.name==*name && included.contains(&c.run_id))).collect::<Vec<_>>()})
            };
            let mut histograms = serde_json::Map::new();
            let mut all = BTreeSet::new();
            for (name, aggregate) in &complete.histograms {
                if aggregate.contributor_count() == 0 {
                    continue;
                }
                let included = complete
                    .members
                    .iter()
                    .filter(|(_, m)| m.names.contains(name))
                    .map(|(id, _)| *id)
                    .collect::<BTreeSet<_>>();
                let mut value = estimates::histogram_payload(&aggregate.histograms()[name])
                    .map_err(protocol)?;
                if let Some(display) = complete.display.get(name).and_then(Value::as_object) {
                    value.as_object_mut().unwrap().extend(display.clone());
                }
                value["coverage"] = coverage(&included);
                // Diagnostic count over the children in the estimate only.
                value["sample_count"] = json!(
                    complete
                        .members
                        .iter()
                        .filter(|(id, _)| included.contains(id))
                        .filter_map(|(_, m)| m.counts.get(name))
                        .sum::<usize>()
                );
                histograms.insert(name.clone(), value);
                all.extend(included);
            }
            if histograms.is_empty() && complete.omitted.is_empty() {
                return Ok(None);
            }
            let primary = histograms.keys().next().cloned();
            return Ok(Some(
                json!({"estimator":"independent_sum","statistics_kind":"independent_estimates",
                "estimator_note":"Available child estimates are independently normalized and summed with campaign coefficients. Partial errors cover included contributions only; missing children are not measured zeros.",
                "histograms":histograms,"primary_histogram_name":primary,"coverage":coverage(&all),"omitted_incompatible_histograms":complete.omitted}),
            ));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::test_support::observable_state;

        fn child(run_id: i32, values: &[f64], coefficient: f64) -> Input {
            let source = ResultSourceRef {
                run_id,
                task_id: 1,
                snapshot_id: Some(format!("snapshot-{run_id}")),
                sample_count: values.len() as i64,
            };
            prepare(&observable_state(values, 4), &source, coefficient)
                .unwrap()
                .unwrap()
        }
        fn baseline(children: &[&Input]) -> Baseline {
            let schema = &children[0];
            let mut state = empty(
                [(schema.key.clone(), schema.schema.clone())].into(),
                BTreeMap::new(),
            )
            .unwrap();
            for child in children {
                assert_eq!(child.key, schema.key);
                assert!(transition(&mut state, None, Some(child)).unwrap());
            }
            state
        }
        fn estimates(state: &Baseline) -> Vec<(usize, Option<f64>, Option<f64>)> {
            let mut values = Vec::new();
            for accumulator in state.histograms.values() {
                for histogram in accumulator.histograms().values() {
                    for i in 0..histogram.layout().bins().len() + 2 {
                        let bin = histogram.bin(i).unwrap();
                        values.push((accumulator.contributor_count(), bin.mean, bin.error));
                    }
                }
            }
            values
        }
        fn close(left: &Baseline, right: &Baseline) -> bool {
            let near = |a: Option<f64>, b: Option<f64>| match (a, b) {
                (Some(a), Some(b)) => (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.),
                (a, b) => a == b,
            };
            let (left, right) = (estimates(left), estimates(right));
            left.iter().any(|l| l.1.is_some() && l.2.is_some())
                && left.len() == right.len()
                && left
                    .iter()
                    .zip(&right)
                    .all(|(l, r)| l.0 == r.0 && near(l.1, r.1) && near(l.2, r.2))
        }

        #[test]
        fn replacing_a_child_matches_a_fresh_sum_across_histograms() {
            let kept = child(1, &[2., 7., 1.], 0.5);
            let old = child(2, &[1., 3.], 1.);
            let new = child(2, &[4., 3., 5.], -2.);
            let mut replaced = baseline(&[&kept, &old]);
            assert!(transition(&mut replaced, Some(&old), Some(&new)).unwrap());
            assert!(close(&replaced, &baseline(&[&kept, &new])));

            // The sole contributor's coefficient changes in one step, no
            // empty intermediate; dropping it afterwards empties the baseline.
            let recoefficient = child(2, &[1., 3.], 3.);
            let mut sole = baseline(&[&old]);
            assert!(transition(&mut sole, Some(&old), Some(&recoefficient)).unwrap());
            assert!(close(&sole, &baseline(&[&recoefficient])));
            assert!(transition(&mut sole, Some(&recoefficient), None).unwrap());
            assert!(sole.histograms.values().all(|h| h.contributor_count() == 0));
        }

        #[test]
        fn a_refused_histogram_leaves_every_histogram_unchanged() {
            let full = child(1, &[1., 3.], 1.);
            // Represented in h_002 only, so removing it from h_010 is refused
            // after h_002 (iterated first) has already been preflighted.
            let partial = Input {
                member: Member {
                    names: vec!["h_002".into()],
                    ..full.member.clone()
                },
                ..child(1, &[1., 3.], 1.)
            };
            let mut state = baseline(&[&partial]);
            let before = state.histograms.clone();
            assert!(transition(&mut state, Some(&full), None).is_err());
            assert_eq!(state.histograms, before);
            assert_eq!(state.histograms["h_002"].contributor_count(), 1);
            assert_eq!(state.histograms["h_010"].contributor_count(), 0);
        }
    }
}

/// Called with the observable-view fence and both publication locks held.
pub(crate) async fn detach_child(
    conn: &mut PgConnection,
    task: i64,
    child: i32,
) -> Result<(), sqlx::Error> {
    #[cfg(feature = "symbolica")]
    enabled::detach(conn, task, child).await?;
    #[cfg(not(feature = "symbolica"))]
    sqlx::query("UPDATE campaign_observable_baselines SET valid=false WHERE task_id=$1 AND valid")
        .bind(task)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM campaign_observable_sources WHERE task_id=$1 AND child_run_id=$2")
        .bind(task)
        .bind(child)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM campaign_observable_outputs WHERE task_id=$1")
        .bind(task)
        .execute(&mut *conn)
        .await?;
    crate::stores::publications::collect(conn, child).await
}

pub(crate) async fn view_in(
    conn: &mut PgConnection,
    settings: &Settings,
    children: &[CampaignPublication],
) -> Result<Option<Value>, sqlx::Error> {
    #[cfg(feature = "symbolica")]
    {
        enabled::view(conn, settings, children).await
    }
    #[cfg(not(feature = "symbolica"))]
    {
        let _ = (conn, settings, children);
        Ok(None)
    }
}

const RETRY_SCOPE: &str = "observable source scope changed while acquiring locks";

async fn affected_runs(
    conn: &mut PgConnection,
    run: i32,
    task: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(r#"
        WITH previous AS (SELECT child_run_id,source_id FROM campaign_observable_sources WHERE task_id=$2),
        next AS (SELECT child_run_id,'output:'||source_id::text AS source_id FROM campaign_observable_manifest($2) WHERE NOT active AND source_id IS NOT NULL AND (SELECT state FROM run_tasks WHERE id=$2)<>'completed')
        SELECT $1::integer UNION SELECT COALESCE(p.child_run_id,n.child_run_id)
        FROM previous p FULL JOIN next n USING(child_run_id) WHERE p.source_id IS DISTINCT FROM n.source_id ORDER BY 1
    "#).bind(run).bind(task).fetch_all(conn).await
}

// Acquire cross-process fences before opening the repeatable-read snapshot.
// Dropping/cancelling this guard closes its connection rather than returning a
// session with advisory locks to the pool. Success explicitly unlocks and reuses it.
struct PublicationFence {
    connection: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    task: i64,
    runs: Vec<i32>,
}
impl PublicationFence {
    async fn new(pool: &PgPool, task: i64) -> Result<Self, sqlx::Error> {
        let mut fence = Self {
            connection: Some(pool.acquire().await?),
            task,
            runs: Vec::new(),
        };
        sqlx::query("SELECT pg_advisory_lock(hashtextextended('observable-view',$1))")
            .bind(task)
            .execute(fence.conn())
            .await?;
        Ok(fence)
    }
    fn conn(&mut self) -> &mut PgConnection {
        self.connection.as_deref_mut().unwrap()
    }
    async fn lock_runs(&mut self, runs: &[i32]) -> Result<(), sqlx::Error> {
        for &run in runs {
            sqlx::query("SELECT pg_advisory_lock(hashtextextended('publication-retention',$1))")
                .bind(i64::from(run))
                .execute(self.conn())
                .await?;
            self.runs.push(run);
        }
        Ok(())
    }
    async fn release(mut self) -> Result<(), sqlx::Error> {
        for run in std::mem::take(&mut self.runs) {
            sqlx::query("SELECT pg_advisory_unlock(hashtextextended('publication-retention',$1))")
                .bind(i64::from(run))
                .execute(self.conn())
                .await?;
        }
        let task = self.task;
        sqlx::query("SELECT pg_advisory_unlock(hashtextextended('observable-view',$1))")
            .bind(task)
            .execute(self.conn())
            .await?;
        drop(self.connection.take());
        Ok(())
    }
}
impl Drop for PublicationFence {
    fn drop(&mut self) {
        if let Some(mut connection) = self.connection.take() {
            connection.close_on_drop();
        }
    }
}

async fn publication_once(
    pool: &PgPool,
    run: i32,
    task: i64,
    expected_revision: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let saved: Option<i64> = sqlx::query_scalar(
        "SELECT publication_id FROM campaign_observable_outputs WHERE task_id=$1 AND revision=$2",
    )
    .bind(task)
    .bind(expected_revision)
    .fetch_optional(pool)
    .await?;
    if saved.is_some() {
        return Ok(saved);
    }
    let mut fence = PublicationFence::new(pool, task).await?;
    let affected = affected_runs(fence.conn(), run, task).await?;
    fence.lock_runs(&affected).await?;
    let result = publication_fenced(fence.conn(), run, task, &affected).await;
    if result.is_ok() {
        fence.release().await?;
    }
    result
}

/// On-demand derived publication. The controller's scheduling/scalar loop never
/// reduces histograms or waits on this resource lock.
async fn publication_fenced(
    conn: &mut PgConnection,
    run: i32,
    task: i64,
    locked: &[i32],
) -> Result<Option<i64>, sqlx::Error> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let affected = affected_runs(&mut tx, run, task).await?;
    if affected.iter().any(|run| !locked.contains(run)) {
        return Err(sqlx::Error::Protocol(RETRY_SCOPE.into()));
    }
    let Some(revision) = scientific_revision(&mut tx, run, task).await? else {
        return Ok(None);
    };
    let saved: Option<i64> = sqlx::query_scalar(
        "SELECT publication_id FROM campaign_observable_outputs WHERE task_id=$1 AND revision=$2",
    )
    .bind(task)
    .bind(&revision)
    .fetch_optional(&mut *tx)
    .await?;
    if saved.is_some() {
        tx.commit().await?;
        return Ok(saved);
    }
    let settings:Settings=sqlx::query_as("SELECT s.*,t.state FROM campaign_resource_settings s JOIN run_tasks t ON t.id=s.task_id WHERE s.task_id=$1 AND s.run_id=$2")
        .bind(task).bind(run).fetch_one(&mut *tx).await?;
    type ChildRow = (i32, String, f64, Option<i64>, Option<i64>, Option<i64>);
    let rows:Vec<ChildRow>=sqlx::query_as("SELECT child_run_id,label,coefficient,source_task_id,source_id,sample_count FROM campaign_observable_manifest($1)")
        .bind(task).fetch_all(&mut *tx).await?;
    let children = rows
        .into_iter()
        .map(
            |(run_id, name, coefficient, task, id, count)| CampaignPublication {
                run_id,
                name,
                coefficient,
                state: crate::core::RunTaskState::Active,
                failure_reason: None,
                final_stage_ready: false,
                work_samples: count.unwrap_or(0),
                result_source: task.zip(id).map(|(task_id, id)| ResultSourceRef {
                    run_id,
                    task_id,
                    snapshot_id: Some(format!("output:{id}")),
                    sample_count: count.unwrap_or(0),
                }),
                results: None,
                absolute_results: None,
                completed_samples_per_second: None,
                observable_names: Vec::new(),
            },
        )
        .collect::<Vec<_>>();
    let Some(observables) = view_in(&mut tx, &settings, &children).await? else {
        sqlx::query("DELETE FROM campaign_observable_outputs WHERE task_id=$1")
            .bind(task)
            .execute(&mut *tx)
            .await?;
        for child in affected {
            crate::stores::publications::collect(&mut tx, child).await?;
        }
        tx.commit().await?;
        return Ok(None);
    };
    let source = json!({"observables":observables,"child_sources":children.iter().filter_map(|c|c.result_source.as_ref().map(|source|json!({"name":c.name,"coefficient":c.coefficient,"source":source}))).collect::<Vec<_>>()});
    let reference = crate::stores::publications::write(&mut tx, run, task, source).await?;
    let id = reference["id"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    sqlx::query("UPDATE task_publications SET purpose='derived' WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO campaign_observable_outputs(task_id,revision,publication_id) VALUES($1,$2,$3) ON CONFLICT(task_id) DO UPDATE SET revision=EXCLUDED.revision,publication_id=EXCLUDED.publication_id")
        .bind(task).bind(&revision).bind(id).execute(&mut *tx).await?;
    if settings.state == "completed" {
        // The final complete publication is sufficient. If children are edited
        // later, rebuild from their latest sources rather than pinning a second
        // full numerical copy for a closed campaign indefinitely.
        sqlx::query("DELETE FROM campaign_observable_baselines WHERE task_id=$1")
            .bind(task)
            .execute(&mut *tx)
            .await?;
    }
    // Replacing the derived head releases its predecessor and the child sources
    // that the old inactive baseline represented. All changes commit together.
    for child in affected {
        crate::stores::publications::collect(&mut tx, child).await?;
    }
    tx.commit().await?;
    Ok(Some(id))
}

// Serialize before opening the repeatable-read snapshot: concurrent readers can
// reuse the publication produced by the first reader instead of rebuilding it.
type ViewLocks =
    std::sync::Mutex<BTreeMap<(String, u16, String, i64), std::sync::Weak<tokio::sync::Mutex<()>>>>;
static VIEW_LOCKS: std::sync::LazyLock<ViewLocks> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));
pub(crate) async fn publication(
    pool: &PgPool,
    run: i32,
    task: i64,
    revision: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let options = pool.connect_options();
    let key = (
        options.get_host().to_owned(),
        options.get_port(),
        options.get_database().unwrap_or_default().to_owned(),
        task,
    );
    let lock = {
        let mut locks = VIEW_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, v| v.strong_count() > 0);
        if let Some(lock) = locks.get(&key).and_then(std::sync::Weak::upgrade) {
            lock
        } else {
            let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(key, std::sync::Arc::downgrade(&lock));
            lock
        }
    };
    let _guard = lock.lock().await;
    for attempt in 0..4 {
        match publication_once(pool, run, task, revision).await {
            Err(ref error)
                if attempt < 3
                    && (matches!(error, sqlx::Error::Protocol(reason) if reason == RETRY_SCOPE)
                        || matches!(
                            error.as_database_error().and_then(|e| e.code()).as_deref(),
                            Some("40001" | "40P01")
                        )) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(10 * (attempt + 1))).await;
            }
            result => return result,
        }
    }
    unreachable!()
}

/// Shared scientific identity for dashboard reads and explicit result exports.
async fn scientific_revision(
    conn: &mut PgConnection,
    run: i32,
    task: i64,
) -> Result<Option<String>, sqlx::Error> {
    use sha2::{Digest, Sha256};
    let head:Option<Value>=sqlx::query_scalar("SELECT jsonb_build_object('state',t.state,'definitions',(SELECT jsonb_agg(jsonb_build_array(label,coefficient) ORDER BY label) FROM campaign_resource_definitions WHERE task_id=t.id),'sources',(SELECT jsonb_agg(to_jsonb(m) ORDER BY m.child_run_id) FROM campaign_observable_manifest(t.id) m)) FROM run_tasks t WHERE t.id=$1 AND t.run_id=$2 AND t.kind='integration_campaign'")
        .bind(task).bind(run).fetch_optional(conn).await?;
    let Some(head) = head else {
        return Ok(None);
    };
    // The prefix fences response and browser caches across publication formats;
    // v2 carries independent statistics payload version 2.
    let revision = format!(
        "observable-v2:{:x}",
        Sha256::digest(
            serde_json::to_vec(&head).map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        )
    );
    Ok(Some(revision))
}

pub(crate) async fn latest(pool: &PgPool, run: i32, task: i64) -> Result<Option<i64>, sqlx::Error> {
    let revision = {
        let mut conn = pool.acquire().await?;
        scientific_revision(&mut conn, run, task).await?
    };
    let Some(revision) = revision else {
        return Ok(None);
    };
    publication(pool, run, task, &revision).await
}
