use crate::api::ApiError;
use crate::core::{
    CapabilityRequirements, ControlPlaneStore, NodeCapabilities, NodeLaunchRequest, RegisteredNode,
    RunReadStore, RunSpecStore, RunTaskSpec, RunTaskState, RunTaskStore, WorkerRole,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct AssignedNode {
    pub node_name: String,
    pub run_id: i32,
    pub run_name: String,
    pub role: WorkerRole,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoAssignResult {
    pub run_id: i32,
    pub run_name: String,
    pub sampler_already_assigned: bool,
    pub resumed_nodes: u64,
    pub assigned_samplers: Vec<String>,
    pub assigned_evaluators: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StoppedNode {
    pub node_name: String,
    pub rows_updated: u64,
}

#[derive(Debug, Clone)]
pub struct StoppedAllNodes {
    pub rows_updated: u64,
}

/// Shared settings for deploy, dashboard shutdown and direct API callers.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GracefulNodeShutdownParams {
    pub sampler_drain_timeout_seconds: u64,
    pub node_stop_timeout_seconds: u64,
    pub poll_interval_ms: u64,
}

impl Default for GracefulNodeShutdownParams {
    fn default() -> Self {
        Self {
            sampler_drain_timeout_seconds: 60,
            node_stop_timeout_seconds: 15,
            poll_interval_ms: 250,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GracefulNodeShutdownResult {
    pub assignments_cleared: u64,
    pub rows_updated: u64,
    pub sampler_drain_timed_out: bool,
    pub node_stop_timed_out: bool,
    pub active_samplers_remaining: usize,
    pub live_nodes_remaining: usize,
    /// Workers still holding a live lease when the wait gave up; empty otherwise.
    pub remaining_nodes: Vec<RemainingNode>,
}

/// A worker that kept its lease through the shutdown deadlines.
#[derive(Debug, Clone, Serialize)]
pub struct RemainingNode {
    pub name: String,
    pub uuid: String,
    pub role: Option<WorkerRole>,
    pub run_id: Option<i32>,
    pub last_seen: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<&RegisteredNode> for RemainingNode {
    fn from(node: &RegisteredNode) -> Self {
        Self {
            name: node.name.clone(),
            uuid: node.uuid.clone(),
            role: node.current_assignment.as_ref().map(|a| a.role),
            run_id: node.current_assignment.as_ref().map(|a| a.run_id),
            last_seen: node.last_seen,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AutoRunNodesPlan {
    pub requested_count: usize,
    pub node_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CreatedNodeLaunchRequest {
    pub request: NodeLaunchRequest,
    pub should_resolve_locally: bool,
}

pub async fn create_node_launch_request(
    store: &impl ControlPlaneStore,
    count: usize,
    backend: &str,
    name_prefix: Option<&str>,
    args: &JsonValue,
    resolve_locally: bool,
) -> Result<CreatedNodeLaunchRequest, ApiError> {
    if count == 0 {
        return Err(ApiError::BadRequest(
            "requested node count must be greater than zero".to_string(),
        ));
    }
    let requested_count = i32::try_from(count)
        .map_err(|_| ApiError::BadRequest("requested node count is too large".to_string()))?;
    let request = store
        .create_node_launch_request(backend, requested_count, name_prefix, args)
        .await?;
    Ok(CreatedNodeLaunchRequest {
        request,
        should_resolve_locally: resolve_locally,
    })
}

pub async fn list_node_launch_requests(
    store: &impl ControlPlaneStore,
) -> Result<Vec<NodeLaunchRequest>, ApiError> {
    Ok(store.list_node_launch_requests().await?)
}

pub async fn mark_node_launch_request_starting(
    store: &impl ControlPlaneStore,
    id: i64,
    started_count: usize,
    result: &JsonValue,
) -> Result<NodeLaunchRequest, ApiError> {
    update_node_launch_request_state(store, id, "starting", started_count, result, None).await
}

pub async fn mark_node_launch_request_fulfilled(
    store: &impl ControlPlaneStore,
    id: i64,
    started_count: usize,
    result: &JsonValue,
) -> Result<NodeLaunchRequest, ApiError> {
    update_node_launch_request_state(store, id, "fulfilled", started_count, result, None).await
}

pub async fn mark_node_launch_request_failed(
    store: &impl ControlPlaneStore,
    id: i64,
    started_count: usize,
    result: &JsonValue,
    error: &str,
) -> Result<NodeLaunchRequest, ApiError> {
    update_node_launch_request_state(store, id, "failed", started_count, result, Some(error)).await
}

pub async fn mark_node_launch_request_canceled(
    store: &impl ControlPlaneStore,
    id: i64,
    started_count: usize,
    result: &JsonValue,
) -> Result<NodeLaunchRequest, ApiError> {
    update_node_launch_request_state(store, id, "canceled", started_count, result, None).await
}

async fn update_node_launch_request_state(
    store: &impl ControlPlaneStore,
    id: i64,
    state: &str,
    started_count: usize,
    result: &JsonValue,
    error: Option<&str>,
) -> Result<NodeLaunchRequest, ApiError> {
    let started_count = i32::try_from(started_count)
        .map_err(|_| ApiError::Internal("started node count is too large".to_string()))?;
    Ok(store
        .update_node_launch_request_state(id, state, started_count, result, error)
        .await?)
}

/// External worker operations always address the root pool, never a placement.
pub async fn worker_pool_run(
    store: &impl RunReadStore,
    mut run_id: i32,
) -> Result<crate::stores::RunProgress, ApiError> {
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(run_id) {
            return Err(ApiError::Internal("cycle in run parent hierarchy".into()));
        }
        let run = store
            .get_run_progress(run_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("run {run_id} not found")))?;
        match run.parent_run_id {
            Some(parent) => run_id = parent,
            None => return Ok(run),
        }
    }
}

/// Assigns a node to a run/role in desired control-plane state.
pub async fn assign_node(
    store: &(impl ControlPlaneStore + RunReadStore),
    node_name: &str,
    run_id: i32,
    role: WorkerRole,
) -> Result<AssignedNode, ApiError> {
    let run = worker_pool_run(store, run_id).await?;
    let run_id = run.run_id;
    store.assign_worker_pool(node_name, role, run_id).await?;
    Ok(AssignedNode {
        node_name: node_name.to_string(),
        run_id,
        run_name: run.run_name,
        role,
    })
}

/// Clears a node's desired assignment.
pub async fn unassign_node(
    store: &impl ControlPlaneStore,
    node_name: &str,
) -> Result<(), ApiError> {
    store.clear_desired_assignment(node_name).await?;
    Ok(())
}

pub async fn unassign_all_nodes(store: &impl ControlPlaneStore) -> Result<u64, ApiError> {
    store
        .clear_all_desired_assignments()
        .await
        .map_err(Into::into)
}

/// Requests shutdown for a specific node name.
pub async fn stop_node(
    store: &impl ControlPlaneStore,
    node_name: &str,
) -> Result<StoppedNode, ApiError> {
    let rows_updated = store.request_node_shutdown(node_name).await?;
    Ok(StoppedNode {
        node_name: node_name.to_string(),
        rows_updated,
    })
}

/// Requests shutdown for all currently registered nodes.
pub async fn stop_all_nodes(store: &impl ControlPlaneStore) -> Result<StoppedAllNodes, ApiError> {
    let rows_updated = store.request_all_nodes_shutdown().await?;
    Ok(StoppedAllNodes { rows_updated })
}

/// Stop live, unassigned nodes, preserving active and pending assignments.
pub async fn stop_idle_nodes(store: &impl ControlPlaneStore) -> Result<StoppedAllNodes, ApiError> {
    let rows_updated = store.request_idle_nodes_shutdown().await?;
    Ok(StoppedAllNodes { rows_updated })
}

pub async fn stop_all_nodes_gracefully(
    store: &impl ControlPlaneStore,
    params: GracefulNodeShutdownParams,
) -> Result<GracefulNodeShutdownResult, ApiError> {
    bounded_shutdown(params.clone(), async {
        let assignments_cleared = store.clear_all_desired_assignments().await?;
        let rows_updated = store.request_all_nodes_shutdown().await?;
        wait_for_graceful_node_shutdown(store, params, assignments_cleared, rows_updated).await
    })
    .await
}

/// Deployment shutdown saves launch intent and assignments for explicit restoration.
pub async fn stop_workers_for_restart(
    store: &crate::stores::PgStore,
    params: GracefulNodeShutdownParams,
) -> Result<GracefulNodeShutdownResult, ApiError> {
    bounded_shutdown(params.clone(), async {
        let rows_updated = store
            .save_workers_for_restart()
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        wait_for_graceful_node_shutdown(store, params, 0, rows_updated).await
    })
    .await
}

/// The wait loop owns the drain and stop deadlines and reports a timeout itself.
/// The outer bound only catches SQL that never returns, so it gives the loop's
/// last poll room to finish; otherwise a sampler that never drains turns the
/// loop's own timeout result into this error.
const SHUTDOWN_GRACE_SECONDS: u64 = 5;

async fn bounded_shutdown(
    params: GracefulNodeShutdownParams,
    shutdown: impl std::future::Future<Output = Result<GracefulNodeShutdownResult, ApiError>>,
) -> Result<GracefulNodeShutdownResult, ApiError> {
    let seconds = params
        .sampler_drain_timeout_seconds
        .saturating_add(params.node_stop_timeout_seconds)
        .saturating_add(SHUTDOWN_GRACE_SECONDS);
    tokio::time::timeout(Duration::from_secs(seconds), shutdown)
        .await
        .map_err(|_| {
            ApiError::Internal(format!(
                "worker shutdown exceeded {seconds}s while requesting or draining workers"
            ))
        })?
}

async fn wait_for_graceful_node_shutdown(
    store: &impl ControlPlaneStore,
    params: GracefulNodeShutdownParams,
    assignments_cleared: u64,
    rows_updated: u64,
) -> Result<GracefulNodeShutdownResult, ApiError> {
    let sampler_deadline =
        Instant::now() + Duration::from_secs(params.sampler_drain_timeout_seconds);
    let mut node_deadline = None;
    let mut sampler_drain_timed_out = false;
    loop {
        let nodes = store.list_nodes(None).await?;
        let live_nodes_remaining = nodes.len();
        let active_samplers_remaining = nodes
            .iter()
            .filter(|node| {
                node.current_assignment
                    .as_ref()
                    .is_some_and(|assignment| assignment.role == WorkerRole::SamplerAggregator)
            })
            .count();
        let now = Instant::now();

        if active_samplers_remaining == 0 || now >= sampler_deadline {
            sampler_drain_timed_out = active_samplers_remaining > 0;
            node_deadline
                .get_or_insert(now + Duration::from_secs(params.node_stop_timeout_seconds));
        }

        if live_nodes_remaining == 0 {
            return Ok(GracefulNodeShutdownResult {
                assignments_cleared,
                rows_updated,
                sampler_drain_timed_out,
                node_stop_timed_out: false,
                active_samplers_remaining,
                live_nodes_remaining,
                remaining_nodes: Vec::new(),
            });
        }

        if node_deadline.is_some_and(|deadline| now >= deadline) {
            return Ok(GracefulNodeShutdownResult {
                assignments_cleared,
                rows_updated,
                sampler_drain_timed_out,
                node_stop_timed_out: true,
                active_samplers_remaining,
                live_nodes_remaining,
                remaining_nodes: nodes.iter().map(RemainingNode::from).collect(),
            });
        }

        tokio::time::sleep(Duration::from_millis(params.poll_interval_ms.max(1))).await;
    }
}

/// Auto-assigns currently free nodes to sampler/evaluator roles for a run.
pub async fn auto_assign_run(
    store: &(impl ControlPlaneStore + RunReadStore + RunSpecStore + RunTaskStore),
    run_id: i32,
    max_evaluators: Option<usize>,
) -> Result<AutoAssignResult, ApiError> {
    let run = worker_pool_run(store, run_id).await?;
    let run_id = run.run_id;
    let run_spec = store
        .load_run_spec(run_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("run {run_id} spec not found")))?;
    let nodes = store.list_nodes(None).await?;
    let starting = store.starting_pool_assignments(run_id).await?;
    let existing = nodes
        .iter()
        .filter_map(|node| node.pool_assignment)
        .chain(starting)
        .filter(|a| a.run_id == run_id)
        .fold((0usize, 0usize), |(s, e), a| match a.role {
            WorkerRole::SamplerAggregator => (s + 1, e),
            WorkerRole::Evaluator => (s, e + 1),
        });
    if max_evaluators.is_some_and(|limit| existing.1 > limit) {
        return Err(ApiError::BadRequest(format!(
            "run already has {} evaluators; unassign workers before lowering its cap",
            existing.1
        )));
    }
    let (max_samplers, min_evaluators) = store
        .list_run_tasks(run_id)
        .await?
        .into_iter()
        .find(|task| task.state != RunTaskState::Completed)
        .and_then(|task| match task.task {
            RunTaskSpec::IntegrationCampaign {
                allocation,
                children,
                ..
            } => Some((
                allocation.max_active_runs.min(children.len()),
                allocation.min_evaluators_per_run,
            )),
            _ => None,
        })
        .unwrap_or((1, 0));
    let free = nodes
        .into_iter()
        .filter(|node| node.pool_assignment.is_none() && node.desired_assignment.is_none())
        .collect::<Vec<_>>();
    let (samplers, evaluators) = plan_auto_roles(
        &free,
        &run_spec.integration_params.sampler_requirements,
        &run_spec.integration_params.evaluator_requirements,
        existing,
        (max_samplers, min_evaluators),
        max_evaluators.unwrap_or(usize::MAX),
    );
    let resumed_nodes = store.resume_worker_pool(run_id).await?;
    let mut assigned_samplers = Vec::new();
    let mut assigned_evaluators = Vec::new();
    for (selected, role, assigned) in [
        (
            samplers,
            WorkerRole::SamplerAggregator,
            &mut assigned_samplers,
        ),
        (evaluators, WorkerRole::Evaluator, &mut assigned_evaluators),
    ] {
        for node in selected {
            store.assign_worker_pool(&node.name, role, run_id).await?;
            assigned.push(node.name);
        }
    }

    Ok(AutoAssignResult {
        run_id,
        run_name: run.run_name,
        sampler_already_assigned: existing.0 > 0,
        resumed_nodes,
        assigned_samplers,
        assigned_evaluators,
    })
}

/// Reserve complete sampler/evaluator bundles before consuming flexible workers.
/// Existing operator-assigned roles are preserved; only free nodes get new roles.
pub(crate) fn plan_auto_roles(
    free: &[RegisteredNode],
    sampler_requirements: &CapabilityRequirements,
    evaluator_requirements: &CapabilityRequirements,
    existing: (usize, usize),
    policy: (usize, usize),
    evaluator_limit: usize,
) -> (Vec<RegisteredNode>, Vec<RegisteredNode>) {
    let (max_samplers, minimum_evaluators) = policy;
    for active in (0..=max_samplers.min(existing.0 + free.len())).rev() {
        let mut available = free.to_vec();
        let mut samplers = Vec::new();
        for _ in 0..active.saturating_sub(existing.0) {
            let index = available
                .iter()
                .enumerate()
                .filter(|(_, n)| capabilities_satisfy(&n.capabilities, sampler_requirements))
                .min_by_key(|(_, n)| {
                    (
                        capabilities_satisfy(&n.capabilities, evaluator_requirements),
                        capability_score(&n.capabilities, sampler_requirements),
                        n.name.clone(),
                    )
                })
                .map(|(i, _)| i);
            let Some(index) = index else {
                break;
            };
            samplers.push(available.remove(index));
        }
        if existing.0 + samplers.len() < active {
            continue;
        }
        let evaluators = take_best_nodes(
            &mut available,
            evaluator_requirements,
            evaluator_limit.saturating_sub(existing.1),
        );
        if existing.1.saturating_add(evaluators.len()) >= active.saturating_mul(minimum_evaluators)
        {
            return (samplers, evaluators);
        }
    }
    unreachable!("zero active runs always fit")
}

pub fn capabilities_satisfy(
    capabilities: &NodeCapabilities,
    requirements: &CapabilityRequirements,
) -> bool {
    requirements.iter().all(|(key, required)| {
        capabilities
            .get(key)
            .is_some_and(|available| available >= required)
    })
}

fn capability_score(
    capabilities: &NodeCapabilities,
    requirements: &CapabilityRequirements,
) -> (u64, u64, usize, String) {
    let extra_required = requirements
        .iter()
        .map(|(key, required)| capabilities.get(key).copied().unwrap_or(0) - required)
        .sum::<u64>();
    let extra_unrequired = capabilities
        .iter()
        .filter(|(key, _)| !requirements.contains_key(*key))
        .map(|(key, value)| capability_weight(key, *value))
        .sum::<u64>();
    (
        extra_required,
        extra_unrequired,
        capabilities.len(),
        String::new(),
    )
}

fn capability_weight(key: &str, value: u64) -> u64 {
    if key.contains("gpu") || key.contains("cuda") || key.contains("madnis") {
        value.saturating_mul(1_000)
    } else {
        value
    }
}

fn best_node_index(
    nodes: &[RegisteredNode],
    requirements: &CapabilityRequirements,
) -> Option<usize> {
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| capabilities_satisfy(&node.capabilities, requirements))
        .min_by_key(|(_, node)| {
            let mut score = capability_score(&node.capabilities, requirements);
            score.3 = node.name.clone();
            score
        })
        .map(|(index, _)| index)
}

fn take_best_node(
    nodes: &mut Vec<RegisteredNode>,
    requirements: &CapabilityRequirements,
) -> Option<RegisteredNode> {
    let index = best_node_index(nodes, requirements)?;
    Some(nodes.remove(index))
}

fn take_best_nodes(
    nodes: &mut Vec<RegisteredNode>,
    requirements: &CapabilityRequirements,
    limit: usize,
) -> Vec<RegisteredNode> {
    let mut selected = Vec::new();
    while selected.len() < limit {
        let Some(node) = take_best_node(nodes, requirements) else {
            break;
        };
        selected.push(node);
    }
    selected
}

/// Plans `w-N` node names for launching local node processes, skipping existing names.
pub async fn plan_auto_run_nodes(
    store: &impl ControlPlaneStore,
    requested_count: usize,
) -> Result<AutoRunNodesPlan, ApiError> {
    if requested_count == 0 {
        return Err(ApiError::BadRequest(
            "requested node count must be greater than zero".to_string(),
        ));
    }

    let existing = store
        .list_nodes(None)
        .await?
        .into_iter()
        .map(|node| node.name)
        .collect::<HashSet<_>>();

    let mut planned = Vec::with_capacity(requested_count);
    let mut index = 1usize;
    while planned.len() < requested_count {
        let candidate = format!("w-{index}");
        if !existing.contains(&candidate) && !planned.iter().any(|name| name == &candidate) {
            planned.push(candidate);
        }
        index = index.saturating_add(1);
    }

    Ok(AutoRunNodesPlan {
        requested_count,
        node_names: planned,
    })
}

/// Builds CLI arguments for launching one node process.
pub fn node_run_cli_args(
    node_name: &str,
    max_start_failures: u32,
    capabilities: &NodeCapabilities,
) -> Vec<String> {
    let mut args = vec![
        "node".to_string(),
        "run".to_string(),
        "--name".to_string(),
        node_name.to_string(),
        "--max-start-failures".to_string(),
        max_start_failures.to_string(),
    ];
    for (key, value) in capabilities {
        args.push("--capability".to_string());
        args.push(format!("{key}={value}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    fn worker(name: &str, capabilities: NodeCapabilities) -> RegisteredNode {
        RegisteredNode {
            name: name.into(),
            uuid: name.into(),
            capabilities,
            pool_assignment: None,
            desired_assignment: None,
            current_assignment: None,
            last_seen: None,
        }
    }
    #[tokio::test(start_paused = true)]
    async fn a_sampler_that_never_drains_ends_in_a_named_timeout() {
        let mut stuck = worker("stuck-sampler", Default::default());
        stuck.current_assignment = Some(crate::core::AssignmentTarget {
            role: WorkerRole::SamplerAggregator,
            run_id: 7,
        });
        let store = crate::test_support::RecordingStore {
            nodes: Some(vec![stuck]),
            ..Default::default()
        };
        // 700 ms polls land past both deadlines, which used to let the outer
        // bound fire first and turn the timeout into an error.
        let params = GracefulNodeShutdownParams {
            sampler_drain_timeout_seconds: 60,
            node_stop_timeout_seconds: 15,
            poll_interval_ms: 700,
        };
        let result = bounded_shutdown(
            params.clone(),
            wait_for_graceful_node_shutdown(&store, params, 0, 0),
        )
        .await
        .expect("the wait loop reports its own timeout");
        assert!(result.sampler_drain_timed_out && result.node_stop_timed_out);
        assert_eq!(result.remaining_nodes.len(), 1);
        let remaining = &result.remaining_nodes[0];
        assert_eq!(remaining.name, "stuck-sampler");
        assert_eq!(remaining.role, Some(WorkerRole::SamplerAggregator));
        assert_eq!(remaining.run_id, Some(7));
    }

    #[test]
    fn campaign_auto_assignment_reserves_complete_bundles() {
        let requirements = CapabilityRequirements::new();
        for (count, expected) in [
            (2, (0, 2)),
            (3, (1, 2)),
            (5, (1, 4)),
            (6, (2, 4)),
            (8, (2, 6)),
            (12, (4, 8)),
        ] {
            let free = (0..count)
                .map(|i| worker(&format!("w-{i}"), Default::default()))
                .collect::<Vec<_>>();
            let (s, e) = plan_auto_roles(
                &free,
                &requirements,
                &requirements,
                (0, 0),
                (4, 2),
                usize::MAX,
            );
            assert_eq!((s.len(), e.len()), expected, "{count} workers");
        }
        let free = (0..6)
            .map(|i| worker(&format!("w-{i}"), Default::default()))
            .collect::<Vec<_>>();
        let (s, e) = plan_auto_roles(&free, &requirements, &requirements, (1, 2), (4, 2), 2);
        assert_eq!(
            (s.len(), e.len()),
            (0, 0),
            "the evaluator limit includes existing assignments"
        );
        let (s, e) = plan_auto_roles(&free, &requirements, &requirements, (0, 0), (1, 0), 0);
        assert_eq!(
            (s.len(), e.len()),
            (1, 0),
            "ordinary run assignment remains independent of evaluator count"
        );
    }
    #[test]
    fn campaign_auto_assignment_keeps_scarce_evaluator_capabilities() {
        let free = vec![
            worker("a-flexible", [("gpu".into(), 1)].into()),
            worker("z-sampler-only", Default::default()),
        ];
        let (s, e) = plan_auto_roles(
            &free,
            &Default::default(),
            &[("gpu".into(), 1)].into(),
            (0, 0),
            (2, 1),
            usize::MAX,
        );
        assert_eq!(s[0].name, "z-sampler-only");
        assert_eq!(e[0].name, "a-flexible");
        assert_eq!((s.len(), e.len()), (1, 1));
    }
}
