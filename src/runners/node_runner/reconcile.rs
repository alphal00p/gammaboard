use super::{
    ActiveRoleRunner, ActiveWorker, AssignmentTarget, NodeRunner, NodeRunnerStore,
    StartErrorDisposition, role_runner::RoleRunner,
};
use crate::core::StoreResultExt;

use crate::core::{
    AggregationStore, BatchTransformConfig, ControlPlaneStore, RunSpec, RunStageSnapshot, RunTask,
    RunTaskStore, StoreError, WorkQueueStore,
};
use crate::runners::{
    EvaluatorRunner, SamplerAggregatorRunner,
    stage_context::{HAVANA_HANDOFF_REQUIRED_ERROR, resolve_stage_context},
};
use crate::services::stage::resolve_task_source_snapshot;
use crate::stores::SamplerFence;
use tracing::{Instrument, debug, error, info, warn};

impl<S: NodeRunnerStore> NodeRunner<S> {
    async fn fail_task_activation_and_pause_run(
        &self,
        run_id: i32,
        task_id: i64,
        reason: &str,
        failure_log: &str,
    ) {
        if let Err(err) = self.store.fail_run_task(task_id, reason).await {
            warn!(
                run_id,
                task_id,
                error = %err,
                "{failure_log}: failed to persist task failure"
            );
        }
        match self.store.clear_desired_assignments_for_run(run_id).await {
            Ok(cleared) => warn!(
                run_id,
                task_id,
                reason,
                assignments_cleared = cleared,
                "{failure_log}: desired assignments cleared"
            ),
            Err(err) => warn!(
                run_id,
                task_id,
                reason,
                error = %err,
                "{failure_log}: failed to clear desired assignments"
            ),
        }
    }

    fn missing_accumulator_configuration_error(run_id: i32, task_id: i64) -> StoreError {
        StoreError::store(format!(
            "run {} task {} has no accumulator configuration",
            run_id, task_id
        ))
    }

    fn resolve_observable_state_for_sampler_task(
        run_id: i32,
        task_id: i64,
        restored_snapshot: Option<&crate::core::SamplerAggregatorCheckpoint>,
        accumulator_source_snapshot: Option<&RunStageSnapshot>,
        base_stage_snapshot: Option<&RunStageSnapshot>,
        new_accumulator_config: Option<crate::core::AccumulatorConfig>,
    ) -> Result<crate::evaluation::AccumulatorState, StoreError> {
        if let Some(snapshot) = restored_snapshot {
            return Ok(snapshot.observable_state.clone());
        }
        if let Some(source_snapshot) = accumulator_source_snapshot {
            return source_snapshot.observable_state.clone().ok_or_else(|| {
                StoreError::store(format!(
                    "run {} task {} source snapshot has no accumulator state",
                    run_id, task_id
                ))
            });
        }
        if let Some(config) = new_accumulator_config {
            return Ok(crate::evaluation::AccumulatorState::from_config(&config));
        }
        if let Some(base_snapshot) = base_stage_snapshot {
            return base_snapshot
                .observable_state
                .clone()
                .ok_or_else(|| Self::missing_accumulator_configuration_error(run_id, task_id));
        }
        Err(Self::missing_accumulator_configuration_error(
            run_id, task_id,
        ))
    }

    async fn resolve_effective_sampler_context_with_store(
        &self,
        store: &crate::PgStore,
        run_id: i32,
        task: &RunTask,
    ) -> Result<
        (
            crate::core::EvaluatorConfig,
            crate::runners::stage_context::SamplerInitialization,
            Vec<BatchTransformConfig>,
        ),
        StoreError,
    > {
        let latest_snapshot = store.load_sampler_checkpoint(run_id).await?;
        let restored_snapshot = latest_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.task_id == task.id)
            .cloned();
        match resolve_stage_context(store, run_id, task, task.sequence_nr, restored_snapshot).await
        {
            Ok(resolved) => Ok((
                resolved.evaluator_config,
                resolved.sampler,
                resolved.batch_transforms,
            )),
            Err(err) if err.to_string() == HAVANA_HANDOFF_REQUIRED_ERROR => {
                let reason = err.to_string();
                self.fail_task_activation_and_pause_run(
                    run_id,
                    task.id,
                    &reason,
                    "task activation failed (missing havana snapshot)",
                )
                .await;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    pub(super) async fn reconcile(
        &mut self,
        desired_target: Option<AssignmentTarget>,
    ) -> Result<(), StoreError> {
        self.retry_state
            .reset_for_desired_target_change(desired_target);

        if self.current_target() == desired_target {
            return Ok(());
        }

        self.reset_reconcile_backoff();

        self.stop_current().await;
        if self.stale_current_record {
            // Do not activate another role until the prior release is confirmed.
            return Ok(());
        }

        let Some((target, runner)) = self.build_reconciled_runner(desired_target).await? else {
            return Ok(());
        };
        self.start(target, runner).await?;

        Ok(())
    }

    async fn build_reconciled_runner(
        &mut self,
        desired_target: Option<AssignmentTarget>,
    ) -> Result<Option<(AssignmentTarget, Box<dyn RoleRunner>)>, StoreError> {
        let Some(target) = desired_target else {
            return Ok(None);
        };
        if self.retry_state.is_blocked(target) {
            return Ok(None);
        }

        // Build under a run/node context span so process workers spawned during
        // construction (e.g. their stderr log threads) carry run_id/node fields.
        let build_span = tracing::span!(
            tracing::Level::TRACE,
            "role_runner_context",
            run_id = target.run_id,
            node_name = %self.node_name,
            node_uuid = %self.node_uuid,
            role = %target.role
        );
        match self
            .build_runner_for_target(target)
            .instrument(build_span)
            .await
        {
            Ok(Some(runner)) => Ok(Some((target, runner))),
            Ok(None) => Ok(None),
            Err(err) => {
                let disposition = self.retry_state.note_start_error(
                    target,
                    &err,
                    self.config.max_consecutive_start_failures,
                );
                if disposition == StartErrorDisposition::Propagate {
                    return Err(err);
                }
                if disposition == StartErrorDisposition::Retry {
                    warn!(
                        role = %target.role,
                        run_id = target.run_id,
                        error = %err,
                        "runtime state changed during role activation; retrying"
                    );
                    return Ok(None);
                }
                let StartErrorDisposition::Counted {
                    blocked: now_blocked,
                } = disposition
                else {
                    unreachable!("handled non-counted start errors above")
                };
                if now_blocked {
                    warn!(
                        role = %target.role,
                        run_id = target.run_id,
                        consecutive_failures = self.retry_state.consecutive_failures,
                        max_consecutive_start_failures = self.config.max_consecutive_start_failures,
                        "aborting role runner restarts after repeated failures; waiting for desired assignment change"
                    );
                }
                error!(
                    role = %target.role,
                    run_id = target.run_id,
                    error = %err,
                    "failed to start role runner"
                );
                if now_blocked {
                    let reason = format!("{} role permanently failed to start: {err}", target.role);
                    let task_to_fail =
                        if let Some(task) = self.store.load_active_run_task(target.run_id).await? {
                            Some(task)
                        } else {
                            self.store
                                .list_run_tasks(target.run_id)
                                .await?
                                .into_iter()
                                .find(|task| {
                                    matches!(task.state, crate::core::RunTaskState::Pending)
                                        && task.task.runs_on_sampler_worker()
                                })
                        };
                    if let Some(task) = task_to_fail {
                        self.fail_task_activation_and_pause_run(
                            target.run_id,
                            task.id,
                            &reason,
                            "role runner permanently failed to start",
                        )
                        .await;
                    } else {
                        match self
                            .store
                            .clear_desired_assignments_for_run(target.run_id)
                            .await
                        {
                            Ok(cleared) => warn!(
                                run_id = target.run_id,
                                assignments_cleared = cleared,
                                "role runner permanently failed to start (no active task); desired assignments cleared"
                            ),
                            Err(clear_err) => warn!(
                                run_id = target.run_id,
                                error = %clear_err,
                                "role runner permanently failed to start: failed to clear desired assignments"
                            ),
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    async fn start(
        &mut self,
        target: AssignmentTarget,
        runner: Box<dyn RoleRunner>,
    ) -> Result<(), StoreError> {
        let context_span = tracing::span!(
            tracing::Level::TRACE,
            "role_runner_context",
            run_id = target.run_id,
            node_name = %self.node_name,
            node_uuid = %self.node_uuid,
            role = %target.role
        );
        let role_scope_span = context_span.clone();
        let _role_scope = role_scope_span.enter();
        info!(run_id = target.run_id, node_name = %self.node_name, role = %target.role, "starting role runner");

        let worker = ActiveWorker::new(
            self.store.clone(),
            self.node_name.clone(),
            self.node_uuid.clone(),
            target.role,
            target.run_id,
        );
        // Losing the reply does not tell us whether the claim committed.
        self.stale_current_record = true;
        if let Err(err) = worker.mark_active_with_log().await {
            if matches!(target.role, crate::core::WorkerRole::SamplerAggregator) {
                // `build_sampler_runner` activated the role before reading
                // durable state; the assignment changed since, so release it.
                self.stale_current_record = !worker.mark_inactive_with_log().await;
            }
            return Err(err);
        }
        self.active_runner = Some(ActiveRoleRunner {
            target,
            worker,
            context_span,
            runner,
        });
        self.stale_current_record = false;
        self.note_role_started();
        Ok(())
    }

    async fn build_runner_for_target(
        &mut self,
        target: AssignmentTarget,
    ) -> Result<Option<Box<dyn RoleRunner>>, StoreError> {
        match target.role {
            crate::core::WorkerRole::Evaluator => self.build_evaluator_runner(target).await,
            crate::core::WorkerRole::SamplerAggregator => self.build_sampler_runner(target).await,
        }
    }

    async fn build_evaluator_runner(
        &self,
        target: AssignmentTarget,
    ) -> Result<Option<Box<dyn RoleRunner>>, StoreError> {
        let traffic = crate::database_traffic::Meter::default();
        let Some(spec) = traffic
            .scope(
                None,
                crate::database_traffic::DEFINITIONS,
                self.store.load_run_spec(target.run_id),
            )
            .await?
        else {
            warn!("run has no RunSpec; evaluator not started");
            return Ok(None);
        };
        let Some(root_config) = spec.integration_params.evaluator.clone() else {
            debug!(
                "run has no root evaluator config; evaluator assignment remains idle until reassigned"
            );
            return Ok(None);
        };
        // Build what the current task evaluates. Its own evaluator may load another
        // GammaLoop state, and a process restarted for that state must not load
        // the root's first.
        let evaluator_config = traffic
            .scope(None, crate::database_traffic::DEFINITIONS, async {
                let Some(task) = self.store.load_active_run_task(target.run_id).await? else {
                    return Ok(root_config);
                };
                match resolve_stage_context(
                    &self.store,
                    target.run_id,
                    &task,
                    task.sequence_nr,
                    None,
                )
                .await
                {
                    Ok(resolved) => Ok(resolved.evaluator_config),
                    Err(err) if err.is_database_error() => Err(err),
                    // The runner reports a task without evaluator context per batch.
                    Err(_) => Ok(root_config),
                }
            })
            .await?;
        if let Some(reason) = evaluator_config
            .process_restart_reason()
            .map_err(|err| StoreError::store(format!("failed to build evaluator: {err}")))?
        {
            return Err(StoreError::restart_process(reason));
        }
        let role_store = self
            .init_role_store(target.role, crate::runners::MAX_EVALUATOR_DB_CONNECTIONS)
            .await?
            .with_traffic(traffic)
            .listen_for_batches(target.run_id)
            .await?;
        let evaluator = evaluator_config
            .build()
            .map_err(|err| StoreError::store(format!("failed to build evaluator: {err}")))?;
        info!("evaluator worker started");

        let runner = EvaluatorRunner::new(
            role_store,
            target.run_id,
            self.node_name.clone(),
            self.node_uuid.clone(),
            evaluator_config,
            evaluator,
            spec.domain.clone(),
            spec.integration_params.evaluator_runner_params.clone(),
            spec.integration_params
                .sampler_aggregator_runner_params
                .queue
                .max_batch_retries,
        )
        .with_max_batch_reclaims(
            spec.integration_params
                .sampler_aggregator_runner_params
                .queue
                .max_batch_reclaims,
        );

        Ok(Some(Box::new(runner)))
    }

    async fn load_active_sampler_task(
        &self,
        store: &crate::PgStore,
        run_id: i32,
    ) -> Result<Option<RunTask>, StoreError> {
        let Some(task) = store.load_active_run_task(run_id).await? else {
            return Ok(None);
        };
        if task.task.runs_on_sampler_worker() {
            Ok(Some(task))
        } else {
            Ok(None)
        }
    }

    async fn build_sampler_runner(
        &mut self,
        target: AssignmentTarget,
    ) -> Result<Option<Box<dyn RoleRunner>>, StoreError> {
        // Two nodes can briefly want one run's sampler: a restarted node keeps
        // its campaign placement while the scheduler reassigns the slot. Own the
        // run's unique sampler slot before recovery or activation writes
        // anything, so the loser cannot roll back, re-checkpoint or fail the
        // run of the winner. It waits for the slot instead of exiting. `start`
        // claims again, which fails if the slot was lost during the build.
        // Claim only once the run has sampler work: until its task activates,
        // each retry would show this node as the run's live sampler.
        if !self
            .store
            .load_active_run_task(target.run_id)
            .await?
            .is_some_and(|task| task.task.runs_on_sampler_worker())
        {
            return Ok(None);
        }
        let worker = ActiveWorker::new(
            self.store.clone(),
            self.node_name.clone(),
            self.node_uuid.clone(),
            target.role,
            target.run_id,
        );
        // Take the run's sampler slot before reading checkpoints or snapshots.
        // A previous owner then fails its sampler fence; checkpoint recovery
        // waits for its in-flight writes and rejects a checkpoint they changed.
        self.stale_current_record = true;
        worker.mark_active_with_log().await?;
        let built = self.build_claimed_sampler_runner(target).await;
        if !matches!(built, Ok(Some(_))) {
            self.stale_current_record = !worker.mark_inactive_with_log().await;
        }
        built
    }

    async fn build_claimed_sampler_runner(
        &self,
        target: AssignmentTarget,
    ) -> Result<Option<Box<dyn RoleRunner>>, StoreError> {
        let traffic = crate::database_traffic::Meter::default();
        let Some(spec) = traffic
            .scope(
                None,
                crate::database_traffic::DEFINITIONS,
                self.store.load_run_spec(target.run_id),
            )
            .await?
        else {
            warn!("run has no RunSpec; sampler-aggregator not started");
            return Ok(None);
        };
        let role_store = self
            .init_role_store(
                target.role,
                spec.integration_params
                    .sampler_aggregator_runner_params
                    .db_pool_size,
            )
            .await?
            .with_traffic(traffic)
            .listen_for_results(target.run_id)
            .await?;
        let run_id = target.run_id;

        let Some(task) = self.load_active_sampler_task(&role_store, run_id).await? else {
            return Ok(None);
        };

        let fence = SamplerFence {
            node_name: self.node_name.clone(),
            node_uuid: self.node_uuid.clone(),
            run_id,
            task_id: task.id,
            generation: task.performance_generation,
        };
        self.prepare_sampler_runner(
            spec,
            role_store.with_sampler_fence(fence.clone()),
            task,
            fence,
        )
        .await
    }

    /// Build the sampler of an active role whose store is fenced by `fence`.
    async fn prepare_sampler_runner(
        &self,
        spec: RunSpec,
        mut role_store: crate::PgStore,
        mut task: RunTask,
        mut fence: SamplerFence,
    ) -> Result<Option<Box<dyn RoleRunner>>, StoreError> {
        let run_id = fence.run_id;
        role_store.select_database_task(task.id);
        crate::runners::activity::context(run_id, task.id);
        crate::runners::activity::set("initializing runtime");
        let latest_snapshot = role_store.load_sampler_checkpoint(run_id).await?;
        let initial_batch_size_hint = latest_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.task_id != task.id)
            .map(|snapshot| {
                snapshot.reduced_carryover_batch_size(
                    spec.integration_params
                        .sampler_aggregator_runner_params
                        .queue
                        .max_batch_size,
                )
            });
        let restored_snapshot = latest_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.task_id == task.id)
            .cloned();

        let (evaluator_config, sampler_initialization, batch_transforms) = self
            .resolve_effective_sampler_context_with_store(&role_store, run_id, &task)
            .await?;
        let evaluator_domain = evaluator_config.resolve_domain().map_err(|err| {
            StoreError::store(format!("failed to resolve evaluator domain: {err}"))
        })?;
        if evaluator_domain != spec.domain {
            self.fail_task_activation_and_pause_run(
                run_id,
                task.id,
                &format!(
                    "task evaluator domain {:?} does not match run domain {:?}",
                    evaluator_domain, spec.domain
                ),
                "task activation failed during evaluator resolution",
            )
            .await;
            return Ok(None);
        }
        let base_stage_snapshot = role_store
            .load_latest_stage_snapshot_before_sequence(run_id, task.sequence_nr)
            .await?;
        let accumulator_source_snapshot = resolve_task_source_snapshot(
            &role_store,
            run_id,
            &task,
            task.task.sample_accumulator_source(),
        )
        .await?;

        let sample_budget = task
            .task
            .nr_expected_samples()
            .and_then(|value| usize::try_from(value).ok());

        let evaluator_metadata = match evaluator_config.resolve_metadata() {
            Ok(evaluator) => evaluator,
            Err(err) => {
                let reason = format!("failed to resolve evaluator metadata: {err}");
                self.fail_task_activation_and_pause_run(
                    run_id,
                    task.id,
                    &reason,
                    "task activation failed during evaluator metadata resolution",
                )
                .await;
                return Ok(None);
            }
        };
        role_store
            .record_evaluator_metadata(run_id, &evaluator_metadata)
            .await?;

        let sampler_config = sampler_initialization.config().clone();
        let diagnostic_accumulator_config = sampler_initialization.diagnostic_accumulator_config();
        let sampler = match sampler_initialization.initialize(
            spec.domain.clone(),
            sample_budget,
            evaluator_metadata,
        ) {
            Ok(s) => s,
            Err(err) => {
                let reason = format!("failed to build sampler: {err}");
                self.fail_task_activation_and_pause_run(
                    run_id,
                    task.id,
                    &reason,
                    "task activation failed during sampler build",
                )
                .await;
                return Ok(None);
            }
        };

        let new_accumulator_config =
            diagnostic_accumulator_config.or(task.task.new_accumulator_config().store_err()?);

        let observable_state = Self::resolve_observable_state_for_sampler_task(
            run_id,
            task.id,
            restored_snapshot.as_ref(),
            accumulator_source_snapshot.as_ref(),
            base_stage_snapshot.as_ref(),
            new_accumulator_config,
        )?;

        let initial_batch_size = initial_batch_size_hint.unwrap_or(
            spec.integration_params
                .sampler_aggregator_runner_params
                .queue
                .max_batch_size,
        );
        if let Some(checkpoint) = &restored_snapshot {
            role_store
                .restore_sampler_checkpoint(run_id, checkpoint)
                .await?;
            task = role_store
                .load_run_task(task.id)
                .await?
                .ok_or_else(|| StoreError::store("task disappeared during recovery"))?;
            // Recovery advanced the generation: it fences the previous instance.
            fence.generation = task.performance_generation;
            role_store = role_store.with_sampler_fence(fence);
        }
        let run_progress = role_store
            .load_run_sample_progress(run_id)
            .await?
            .unwrap_or_default();

        let base_queue_config = spec
            .integration_params
            .sampler_aggregator_runner_params
            .queue
            .clone();
        let mut effective_sampler_runner_params = spec
            .integration_params
            .sampler_aggregator_runner_params
            .clone();
        if let Some(queue_tuning) = task.task.sample_queue_tuning() {
            effective_sampler_runner_params
                .queue
                .apply_tuning(queue_tuning);
        }

        if task.nr_completed_samples > 0 && restored_snapshot.is_none() && latest_snapshot.is_none()
        {
            return Err(StoreError::store(format!(
                "task {} has {} completed samples but no resume checkpoint; refusing to restart from fresh state",
                task.id, task.nr_completed_samples
            )));
        }
        if let Some(checkpoint) = &restored_snapshot {
            role_store
                .record_checkpoint_status(
                    run_id,
                    &serde_json::json!({
                        "state":"restored", "restored_at":chrono::Utc::now(),
                        "restored_task_id":task.id, "restored_samples":checkpoint.completed_samples,
                        "restored_by":self.node_name, "error":null
                    }),
                )
                .await?;
        }
        let needs_initial_checkpoint = restored_snapshot.is_none();

        let mut runner = SamplerAggregatorRunner::new(
            role_store,
            run_id,
            self.node_name.clone(),
            self.node_uuid.clone(),
            task,
            sampler,
            observable_state,
            evaluator_config,
            &spec.domain,
            sampler_config,
            batch_transforms,
            effective_sampler_runner_params,
            base_queue_config,
            initial_batch_size,
            run_progress,
            restored_snapshot,
        )?;

        if needs_initial_checkpoint {
            // Keep the database and ownership error classes. Transient
            // checkpoint failures must not consume the role's failure budget.
            runner.save_initial_checkpoint().await?;
        }
        info!("sampler-aggregator worker started");
        Ok(Some(Box::new(runner)))
    }

    pub(super) fn note_role_started(&mut self) {
        self.retry_state.clear();
        self.reset_reconcile_backoff();
    }

    pub(super) fn note_start_failure(&mut self, target: AssignmentTarget) -> bool {
        let now_blocked = self
            .retry_state
            .note_failure(target, self.config.max_consecutive_start_failures);
        if now_blocked {
            warn!(
                role = %target.role,
                run_id = target.run_id,
                consecutive_failures = self.retry_state.consecutive_failures,
                max_consecutive_start_failures = self.config.max_consecutive_start_failures,
                "aborting role runner restarts after repeated failures; waiting for desired assignment change"
            );
        }
        now_blocked
    }

    pub(super) async fn finish_current_assignment(&mut self) -> Result<(), StoreError> {
        self.retry_state.clear();
        self.reset_reconcile_backoff();
        self.stop_current().await;
        Ok(())
    }

    pub(super) async fn fail_current_assignment(
        &mut self,
        target: AssignmentTarget,
        err: &StoreError,
    ) -> Result<(), StoreError> {
        let now_blocked = self.note_start_failure(target);
        self.reset_reconcile_backoff();
        self.stop_current().await;
        let role = target.role;
        if !now_blocked && matches!(role, crate::core::WorkerRole::Evaluator) {
            warn!(
                run_id = target.run_id,
                role = %role,
                error = %err,
                "evaluator role failed; worker will retry without failing the run"
            );
            return Ok(());
        }

        if let Some(task) = self.store.load_active_run_task(target.run_id).await? {
            let reason = format!("{role} role failed: {err}");
            if let Err(fail_err) = self.store.fail_run_task(task.id, &reason).await {
                warn!(
                    run_id = target.run_id,
                    task_id = task.id,
                    error = %fail_err,
                    "failed to persist task failure after role error"
                );
            }
        }

        let cleared = self
            .store
            .clear_desired_assignments_for_run(target.run_id)
            .await?;
        warn!(
            run_id = target.run_id,
            role = %role,
            assignments_cleared = cleared,
            error = %err,
            "role failed; desired assignments cleared"
        );
        Ok(())
    }

    pub(super) async fn stop_current(&mut self) {
        let Some(mut active_runner) = self.active_runner.take() else {
            return;
        };
        let _role_scope = active_runner.context_span.enter();
        info!(run_id = active_runner.target.run_id, node_name = %self.node_name, role = %active_runner.target.role, "stopping role runner");
        if let Err(err) = active_runner.runner.stop().await {
            warn!("failed to stop role runner cleanly: {err}");
        }
        self.stale_current_record = !active_runner.worker.mark_inactive_with_log().await;
    }
}
