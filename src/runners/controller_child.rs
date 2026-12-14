use crate::core::StoreResultExt;
use crate::core::{
    AggregationStore, AssignmentTarget, ControlPlaneStore, RegisteredNode, ResultSourceRef,
    RunReadStore, RunTaskState, RunTaskStore, StoreError, TaskMeasurementOutput, WorkerRole,
};
use crate::evaluation::AccumulatorState;
use crate::services::measurement::load_task_measurement_output;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct ChildTaskResult {
    pub task_state: RunTaskState,
    pub failure_reason: Option<String>,
    pub output: Option<TaskMeasurementOutput>,
    pub source: ResultSourceRef,
    pub accumulator: Option<AccumulatorState>,
    pub source_task: crate::core::RunTask,
}

impl ChildTaskResult {
    /// A published measurement can coexist with an active campaign child.
    pub fn controller_output(&self) -> crate::core::ControllerChildOutput {
        let failure_reason = self.task_failure_reason().or_else(|| match &self.output {
            Some(TaskMeasurementOutput::Failed { reason }) => Some(reason.clone()),
            _ => None,
        });
        crate::core::ControllerChildOutput {
            child_run_id: Some(self.source.run_id),
            status: if failure_reason.is_some() {
                crate::core::ControllerChildState::Failed
            } else {
                self.task_state.into()
            },
            result_source: Some(self.source.clone()),
            completed_samples_per_second: None,
            measurement: self.output.clone(),
            failure_reason,
        }
    }

    pub fn task_failure_reason(&self) -> Option<String> {
        self.failure_reason.clone().or_else(|| {
            task_failure_reason(
                self.task_state,
                &self.source_task.name,
                self.source_task.failure_reason.as_deref(),
                self.output.as_ref(),
            )
        })
    }
}

fn task_failure_reason(
    state: RunTaskState,
    task_name: &str,
    failure_reason: Option<&str>,
    output: Option<&TaskMeasurementOutput>,
) -> Option<String> {
    (state == RunTaskState::Failed).then(|| {
        // A campaign may still publish a completed training stage while a later
        // sampling task has failed. Its output carries that actual failure.
        if let Some(TaskMeasurementOutput::Failed { reason }) = output {
            return reason.clone();
        }
        failure_reason
            .map(str::to_string)
            .unwrap_or_else(|| format!("child task '{task_name}' failed"))
    })
}

/// Release placements before publishing a terminal state. Pool ownership survives.
pub async fn finish_controller(
    store: &(impl ControlPlaneStore + RunTaskStore),
    run_id: i32,
    task_id: i64,
    outcome: Result<(), &str>,
) -> Result<bool, StoreError> {
    if !apply_controller_assignment_plan(store, ControllerAssignmentPlan::new(run_id, Vec::new()))
        .await?
    {
        return Ok(false);
    }
    match outcome {
        Ok(()) => store.complete_run_task(task_id).await?,
        Err(reason) => store.fail_run_task(task_id, reason).await?,
    }
    Ok(true)
}

/// Every controller observes children by their durable spawn label.
pub async fn load_controller_children(
    store: &impl RunReadStore,
    run_id: i32,
    task: &crate::core::RunTask,
) -> Result<BTreeMap<String, i32>, StoreError> {
    Ok(store
        .get_child_run_ids_for_task(run_id, task.id, task.task.kind_str())
        .await?
        .into_iter()
        .collect())
}

#[derive(Debug, Clone)]
pub struct ControllerAssignmentPlan {
    pub parent_run_id: i32,
    pub selected_child_run_ids: Vec<i32>,
    branches: BTreeMap<i32, i32>,
    controllers: BTreeSet<i32>,
}

impl ControllerAssignmentPlan {
    pub fn new(parent_run_id: i32, selected_child_run_ids: Vec<i32>) -> Self {
        Self {
            parent_run_id,
            controllers: BTreeSet::new(),
            branches: selected_child_run_ids.iter().map(|id| (*id, *id)).collect(),
            selected_child_run_ids,
        }
    }
}

pub async fn apply_controller_assignment_plan(
    store: &impl ControlPlaneStore,
    mut plan: ControllerAssignmentPlan,
) -> Result<bool, StoreError> {
    // Plan from one snapshot, then publish only actual changes in one transaction.
    // A stale snapshot is harmless: the next controller tick retries it.
    for (id, branch, controller) in store.worker_pool_branches(plan.parent_run_id).await? {
        plan.branches.insert(id, branch);
        if controller {
            plan.controllers.insert(branch);
        }
    }
    let nodes = store.list_nodes(None).await?;
    let updates = controller_assignment_updates(&nodes, plan);
    store.update_desired_assignments(&updates).await
}

fn controller_assignment_updates(
    nodes: &[RegisteredNode],
    plan: ControllerAssignmentPlan,
) -> Vec<crate::core::NodeAssignmentUpdate> {
    let mut selected_seen = BTreeSet::new();
    // Compare placements at this controller's level. Preserve deeper placements
    // when their direct branch remains selected; only that branch schedules them.
    let selected = plan
        .selected_child_run_ids
        .into_iter()
        .filter(|id| plan.branches.contains_key(id) && selected_seen.insert(*id))
        .collect::<Vec<_>>();
    let mut desired = nodes
        .iter()
        .filter_map(|node| {
            node.desired_assignment.map(|mut target| {
                target.run_id = plan
                    .branches
                    .get(&target.run_id)
                    .copied()
                    .unwrap_or(target.run_id);
                (node.name.as_str(), target)
            })
        })
        .collect::<BTreeMap<_, _>>();
    let reusable_assignments = desired
        .iter()
        .filter(|(_, target)| {
            target.run_id == plan.parent_run_id || plan.branches.contains_key(&target.run_id)
        })
        .map(|(&name, &target)| (name, target))
        .collect::<BTreeMap<_, _>>();
    for name in reusable_assignments.keys() {
        desired.remove(name);
    }
    if !selected.is_empty() {
        let selected_set = selected.iter().copied().collect::<BTreeSet<_>>();
        let mut activated = BTreeSet::new();
        // Keep samplers on children that are still selected, even when
        // priority order changes or another child leaves the selected set.
        // A restarted node keeps its placement while the slot may already be
        // reassigned; of two claimants keep the one running it, so the idle
        // one moves on instead of the live sampler handing over.
        let running = nodes
            .iter()
            .filter(|node| {
                node.current_assignment
                    .is_some_and(|current| current.role == WorkerRole::SamplerAggregator)
                    && node.current_assignment == node.desired_assignment
            })
            .map(|node| node.name.as_str())
            .collect::<BTreeSet<_>>();
        let mut kept = reusable_assignments.iter().collect::<Vec<_>>();
        kept.sort_by_key(|(name, _)| !running.contains(**name));
        for (&node_name, assignment) in kept {
            if assignment.role == WorkerRole::SamplerAggregator
                && selected_set.contains(&assignment.run_id)
                && (activated.insert(assignment.run_id)
                    || plan.controllers.contains(&assignment.run_id))
            {
                desired.insert(node_name, *assignment);
            }
        }
        let mut sampler_nodes = reusable_assignments
            .iter()
            .filter(|(name, a)| {
                a.role == WorkerRole::SamplerAggregator && !desired.contains_key(*name)
            })
            .map(|(&name, _)| name)
            .collect::<Vec<_>>();
        let mut evaluator_nodes = reusable_assignments
            .iter()
            .filter(|(_, a)| a.role == WorkerRole::Evaluator)
            .map(|(&name, _)| name)
            .collect::<Vec<_>>();
        sampler_nodes.sort_unstable();
        evaluator_nodes.sort_unstable();
        let children_needing_sampler = selected
            .iter()
            .copied()
            .filter(|run_id| !activated.contains(run_id))
            .collect::<Vec<_>>();
        let mut sampler_nodes = sampler_nodes.into_iter();
        for (run_id, node_name) in children_needing_sampler
            .into_iter()
            .zip(sampler_nodes.by_ref())
        {
            desired.insert(
                node_name,
                AssignmentTarget {
                    role: WorkerRole::SamplerAggregator,
                    run_id,
                },
            );
            activated.insert(run_id);
        }
        // A nested controller can schedule several samplers below its branch.
        // Fill each selected branch first, then distribute surplus to controllers.
        let nested = selected
            .iter()
            .copied()
            .filter(|id| plan.controllers.contains(id))
            .collect::<Vec<_>>();
        if !nested.is_empty() {
            for (index, node_name) in sampler_nodes.enumerate() {
                let run_id = nested[index % nested.len()];
                desired.insert(
                    node_name,
                    AssignmentTarget {
                        role: WorkerRole::SamplerAggregator,
                        run_id,
                    },
                );
                activated.insert(run_id);
            }
        }
        // Stable evaluator distribution depends on membership, not priority.
        let activated = activated.into_iter().collect::<Vec<_>>();
        if !activated.is_empty() {
            let count = evaluator_nodes.len();
            let mut needed = activated
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    (
                        *id,
                        count / activated.len() + usize::from(i < count % activated.len()),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let mut remaining = Vec::new();
            for node_name in evaluator_nodes {
                let target = reusable_assignments[node_name];
                if let Some(n) = needed.get_mut(&target.run_id)
                    && *n > 0
                {
                    desired.insert(node_name, target);
                    *n -= 1;
                } else {
                    remaining.push(node_name);
                }
            }
            let targets = activated
                .iter()
                .flat_map(|id| std::iter::repeat_n(*id, needed[id]));
            for (node_name, run_id) in remaining.into_iter().zip(targets) {
                desired.insert(
                    node_name,
                    AssignmentTarget {
                        role: WorkerRole::Evaluator,
                        run_id,
                    },
                );
            }
        }
    }
    // Retain pool ownership while waiting for a sampler or for capacity in
    // another child. Freeing these nodes would lose them on the next tick.
    for (&node_name, assignment) in &reusable_assignments {
        desired
            .entry(node_name)
            .or_insert_with(|| AssignmentTarget {
                run_id: plan.parent_run_id,
                ..*assignment
            });
    }
    nodes
        .iter()
        .filter_map(|node| {
            let mut next = desired.remove(node.name.as_str());
            if let (Some(before), Some(after)) = (&node.desired_assignment, &mut next)
                && plan.branches.get(&before.run_id) == Some(&after.run_id)
            {
                after.run_id = before.run_id;
            }
            (node.desired_assignment != next).then(|| crate::core::NodeAssignmentUpdate {
                node_uuid: node.uuid.clone(),
                expected: node.desired_assignment,
                desired: next,
            })
        })
        .collect()
}

pub async fn load_child_task_result(
    store: &(impl AggregationStore + RunReadStore + RunTaskStore),
    child_run_id: i32,
    source_task: &str,
) -> Result<ChildTaskResult, StoreError> {
    load_child_task_result_inner(store, child_run_id, source_task, true).await
}

pub async fn load_child_task_result_reference(
    store: &(impl AggregationStore + RunReadStore + RunTaskStore),
    child_run_id: i32,
    source_task: &str,
) -> Result<ChildTaskResult, StoreError> {
    load_child_task_result_inner(store, child_run_id, source_task, false).await
}

async fn load_child_task_result_inner(
    store: &(impl AggregationStore + RunReadStore + RunTaskStore),
    child_run_id: i32,
    source_task: &str,
    include_accumulator: bool,
) -> Result<ChildTaskResult, StoreError> {
    let output = load_task_measurement_output(store, child_run_id, source_task)
        .await
        .store_err()?;
    let (accumulator, snapshot_id) = if !include_accumulator {
        let snapshot_id = if output.task_state == RunTaskState::Active {
            None
        } else {
            store
                .get_latest_task_stage_snapshot_id(child_run_id, output.task_id)
                .await?
        };
        (None, snapshot_id)
    } else if output.task_state == RunTaskState::Active {
        let accumulator = store
            .load_current_accumulator(child_run_id)
            .await?
            .map(|value| AccumulatorState::from_json(&value))
            .transpose()
            .map_err(|err| StoreError::store(err.to_string()))?;
        (accumulator, None)
    } else {
        // A failed task may have published valid output without reaching a stage checkpoint.
        let saved = store
            .get_task_output_snapshots(child_run_id, output.task_id, None, 1)
            .await?;
        let published = saved.iter().find_map(|saved| {
            AccumulatorState::from_json(&saved.persisted_output)
                .ok()
                .filter(|a| a.sample_count() > 0)
                .map(|a| (saved.id.clone(), a))
        });
        let snapshot = store
            .get_latest_task_stage_snapshot(child_run_id, output.task_id)
            .await?;
        let snapshot_id = snapshot.as_ref().map(|snapshot| snapshot.id.clone());
        match (published, snapshot) {
            (Some((id, published)), stage)
                if stage.as_ref().is_none_or(|s| {
                    s.observable_state.sample_count() <= published.sample_count()
                }) =>
            {
                (Some(published), Some(format!("output:{id}")))
            }
            (_, Some(stage)) => (Some(stage.observable_state), snapshot_id),
            _ => (None, None),
        }
    };
    let sample_count = accumulator
        .as_ref()
        .map(AccumulatorState::sample_count)
        .or_else(|| {
            output
                .output
                .as_ref()
                .and_then(|measurement| match measurement {
                    TaskMeasurementOutput::Completed { results } => {
                        results.iter().map(|result| result.sample_count).max()
                    }
                    TaskMeasurementOutput::Failed { .. } => None,
                })
        })
        .unwrap_or(output.source_task.nr_completed_samples);
    Ok(ChildTaskResult {
        failure_reason: None,
        task_state: output.task_state,
        output: output.output,
        source: ResultSourceRef {
            run_id: child_run_id,
            task_id: output.task_id,
            snapshot_id,
            sample_count,
        },
        accumulator,
        source_task: output.source_task,
    })
}

/// Resolve the newest usable publishing stage, retaining a previous result
/// while the next stage initializes. Lifecycle follows the entire child queue.
pub async fn load_published_child_result(
    store: &(impl AggregationStore + RunReadStore + RunTaskStore),
    run_id: i32,
) -> Result<(ChildTaskResult, bool, i64), StoreError> {
    let tasks = store.list_run_tasks(run_id).await?;
    let publishing = tasks
        .iter()
        .filter(|task| {
            matches!(
                task.task,
                crate::core::RunTaskSpec::Sample {
                    publish_result: true,
                    ..
                }
            )
        })
        .collect::<Vec<_>>();
    let final_task = publishing.last().ok_or_else(|| {
        StoreError::store(format!(
            "campaign child {run_id} has no publishing sample task"
        ))
    })?;
    let work_samples = tasks.iter().map(|task| task.nr_completed_samples).sum();
    let mut selected = None;
    for task in publishing.iter().rev().filter(|task| {
        matches!(
            task.state,
            RunTaskState::Active | RunTaskState::Completed | RunTaskState::Failed
        )
    }) {
        let result = load_child_task_result(store, run_id, &task.name).await?;
        if (task.state != RunTaskState::Active || task.nr_completed_samples > 0)
            && result
                .accumulator
                .as_ref()
                .is_some_and(|a| a.sample_count() > 0)
        {
            selected = Some(result);
            break;
        }
    }
    let mut result = match selected {
        Some(result) => result,
        None => load_child_task_result(store, run_id, &final_task.name).await?,
    };
    let ready = result.source.task_id == final_task.id
        // Live accumulator publication can precede its progress sync. Do not
        // finish a campaign while that final stage still appears to have done
        // no work in the task snapshot used for budget accounting.
        && final_task.nr_completed_samples > 1
        && matches!(
            final_task.state,
            RunTaskState::Active | RunTaskState::Completed
        )
        && result
            .accumulator
            .as_ref()
            .is_some_and(|a| a.sample_count() > 1);
    // Earlier failures must not leave a pending result stage scheduled forever.
    if let Some(failed) = tasks.iter().find(|task| task.state == RunTaskState::Failed) {
        result.task_state = RunTaskState::Failed;
        result.failure_reason = Some(match &failed.failure_reason {
            Some(reason) => format!("child task '{}' failed: {reason}", failed.name),
            None => format!("child task '{}' failed", failed.name),
        });
    } else {
        result.task_state = if tasks
            .iter()
            .all(|task| task.state == RunTaskState::Completed)
        {
            RunTaskState::Completed
        } else {
            RunTaskState::Active
        };
    }
    Ok((result, ready, work_samples))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_measurement_does_not_finish_an_active_child_or_hide_failure() {
        let task = serde_json::from_value(serde_json::json!({
            "id": 7, "run_id": 2, "name": "training", "sequence_nr": 1,
            "state": "completed", "nr_produced_samples": 100, "nr_completed_samples": 100,
            "created_at": "2026-10-09T00:00:00Z", "task_toml": "",
            "task": {"kind": "sample", "stop_condition": {"max_samples": 100}}
        }))
        .unwrap();
        let mut result = ChildTaskResult {
            failure_reason: None,
            task_state: RunTaskState::Active,
            source: ResultSourceRef {
                run_id: 2,
                task_id: 7,
                snapshot_id: None,
                sample_count: 100,
            },
            source_task: task,
            output: Some(TaskMeasurementOutput::Completed { results: vec![] }),
            accumulator: None,
        };
        assert_eq!(
            result.controller_output().status,
            crate::core::ControllerChildState::Active
        );
        result.task_state = RunTaskState::Failed;
        result.output = Some(TaskMeasurementOutput::Failed {
            reason: "later sampling task failed".into(),
        });
        let observed = result.controller_output();
        assert_eq!(observed.status, crate::core::ControllerChildState::Failed);
        assert_eq!(
            observed.failure_reason.as_deref(),
            Some("later sampling task failed")
        );
    }

    fn plan(parent: i32, managed: Vec<i32>, selected: Vec<i32>) -> ControllerAssignmentPlan {
        let mut plan = ControllerAssignmentPlan::new(parent, selected);
        plan.branches = managed.into_iter().map(|id| (id, id)).collect();
        plan
    }

    fn node(name: &str, role: WorkerRole, run_id: i32) -> RegisteredNode {
        RegisteredNode {
            name: name.into(),
            uuid: name.into(),
            capabilities: Default::default(),
            pool_assignment: None,
            desired_assignment: Some(AssignmentTarget { role, run_id }),
            current_assignment: None,
            last_seen: None,
        }
    }

    #[test]
    fn unchanged_campaign_selection_does_not_reassign_workers() {
        let nodes = vec![
            node("s", WorkerRole::SamplerAggregator, 2),
            node("e1", WorkerRole::Evaluator, 2),
            node("e2", WorkerRole::Evaluator, 2),
        ];
        assert!(controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![2])).is_empty());
    }

    #[tokio::test]
    async fn stale_placements_defer_controller_completion_and_failure() {
        let store = crate::test_support::RecordingStore {
            nodes: Some(vec![node("sampler", WorkerRole::SamplerAggregator, 1)]),
            assignment_update_result: Some(false),
            ..Default::default()
        };
        // The recording store rejects any terminal task write. A stale plan
        // must leave the controller active so its next tick can retry cleanup.
        assert!(!finish_controller(&store, 1, 7, Ok(())).await.unwrap());
        assert!(
            !finish_controller(&store, 1, 7, Err("child failed"))
                .await
                .unwrap()
        );
    }

    #[test]
    fn selection_priority_changes_do_not_swap_worker_pools() {
        let nodes = vec![
            node("s1", WorkerRole::SamplerAggregator, 2),
            node("s2", WorkerRole::SamplerAggregator, 3),
            node("e1", WorkerRole::Evaluator, 2),
            node("e2", WorkerRole::Evaluator, 3),
        ];
        assert!(
            controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![3, 2, 3])).is_empty()
        );
    }

    #[test]
    fn campaign_respects_unassigned_and_unrelated_idle_workers() {
        let mut idle = node("idle", WorkerRole::Evaluator, 2);
        idle.desired_assignment = None;
        let nodes = vec![node("sampler", WorkerRole::SamplerAggregator, 2), idle];
        assert!(controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![2])).is_empty());
    }

    #[test]
    fn retained_child_keeps_its_sampler_when_another_child_leaves() {
        let nodes = vec![
            node("s1", WorkerRole::SamplerAggregator, 2),
            node("s2", WorkerRole::SamplerAggregator, 3),
        ];
        let updates = controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![3]));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].node_uuid, "s1");
        assert_eq!(updates[0].desired.as_ref().unwrap().run_id, 1);
    }

    #[test]
    fn switching_one_slot_keeps_the_other_childs_evaluators() {
        let nodes = vec![
            node("s1", WorkerRole::SamplerAggregator, 2),
            node("s2", WorkerRole::SamplerAggregator, 3),
            node("e1", WorkerRole::Evaluator, 2),
            node("e2", WorkerRole::Evaluator, 3),
            node("e3", WorkerRole::Evaluator, 2),
            node("e4", WorkerRole::Evaluator, 3),
        ];
        let updates = controller_assignment_updates(&nodes, plan(1, vec![2, 3, 4], vec![3, 4]));
        assert_eq!(updates.len(), 3);
        assert!(
            updates
                .iter()
                .all(|u| u.expected.unwrap().run_id == 2 && u.desired.unwrap().run_id == 4)
        );
    }

    #[test]
    fn duplicate_sampler_claim_keeps_the_running_sampler() {
        // "a" was reassigned to the child while "b" restarted with its
        // retained placement and won the runtime slot.
        let mut running = node("b", WorkerRole::SamplerAggregator, 2);
        running.current_assignment = running.desired_assignment;
        let nodes = vec![node("a", WorkerRole::SamplerAggregator, 2), running];
        let updates = controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![2]));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].node_uuid, "a");
        assert_eq!(updates[0].desired.as_ref().unwrap().run_id, 1);
    }

    #[test]
    fn new_samplers_follow_selection_priority() {
        let nodes = vec![node("s", WorkerRole::SamplerAggregator, 1)];
        let updates = controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![3, 2]));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].desired.as_ref().unwrap().run_id, 3);
    }

    #[test]
    fn campaign_moves_only_its_pool_and_releases_it_on_completion() {
        let nodes = vec![
            node("s", WorkerRole::SamplerAggregator, 2),
            node("e", WorkerRole::Evaluator, 2),
            node("other", WorkerRole::Evaluator, 9),
        ];
        let moved = controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![3]));
        assert_eq!(moved.len(), 2);
        assert!(
            moved
                .iter()
                .all(|u| u.expected.as_ref().unwrap().run_id == 2
                    && u.desired.as_ref().unwrap().run_id == 3)
        );
        let stopped = controller_assignment_updates(&nodes, plan(1, vec![2, 3], vec![]));
        assert_eq!(stopped.len(), 2);
        assert!(
            stopped
                .iter()
                .all(|u| u.desired.as_ref().unwrap().run_id == 1)
        );
    }

    #[test]
    fn preserving_controller_keeps_children_and_assigns_new_parent_workers() {
        let nodes = vec![
            node("s1", WorkerRole::SamplerAggregator, 2),
            node("e1", WorkerRole::Evaluator, 2),
            node("s2", WorkerRole::SamplerAggregator, 1),
            node("e2", WorkerRole::Evaluator, 1),
        ];
        let updates =
            controller_assignment_updates(&nodes, ControllerAssignmentPlan::new(1, vec![2, 3]));
        assert_eq!(updates.len(), 2);
        assert!(
            updates
                .iter()
                .all(|u| u.expected.as_ref().unwrap().run_id == 1)
        );
        assert_eq!(
            updates
                .iter()
                .find(|u| u.node_uuid == "s2")
                .unwrap()
                .desired
                .as_ref()
                .unwrap()
                .run_id,
            3
        );
    }

    #[test]
    fn failed_child_task_overrides_cached_measurement_state() {
        assert_eq!(
            task_failure_reason(
                RunTaskState::Failed,
                "integrate",
                Some("engine stopped"),
                None
            ),
            Some("engine stopped".to_string())
        );
        assert_eq!(
            task_failure_reason(RunTaskState::Active, "integrate", Some("stale"), None),
            None
        );
    }

    #[test]
    fn campaign_failure_uses_failed_stage_even_when_training_result_is_retained() {
        let output = TaskMeasurementOutput::Failed {
            reason: "child task 'sample' failed: inconsistent checkpoint".into(),
        };
        assert_eq!(
            task_failure_reason(RunTaskState::Failed, "madnis-train", None, Some(&output)),
            Some("child task 'sample' failed: inconsistent checkpoint".into())
        );
    }
}
