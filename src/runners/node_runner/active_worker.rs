use crate::core::{AssignmentTarget, ControlPlaneStore, StoreError, WorkerRole};
use tracing::warn;

#[derive(Clone)]
pub(super) struct ActiveWorker<S: ControlPlaneStore + Clone + Send + Sync + 'static> {
    pub(super) store: S,
    pub(super) _node_name: String,
    pub(super) node_uuid: String,
    pub(super) role: WorkerRole,
    pub(super) run_id: i32,
}

impl<S: ControlPlaneStore + Clone + Send + Sync + 'static> ActiveWorker<S> {
    pub(super) fn new(
        store: S,
        node_name: impl Into<String>,
        node_uuid: impl Into<String>,
        role: WorkerRole,
        run_id: i32,
    ) -> Self {
        Self {
            store,
            _node_name: node_name.into(),
            node_uuid: node_uuid.into(),
            role,
            run_id,
        }
    }

    pub(super) async fn mark_active_with_log(&self) -> Result<(), StoreError> {
        self.store
            .activate_desired_assignment(
                &self.node_uuid,
                AssignmentTarget {
                    role: self.role,
                    run_id: self.run_id,
                },
            )
            .await
    }

    /// A failed clear is retried by the supervisor before it reconciles again.
    #[must_use]
    pub(super) async fn mark_inactive_with_log(&self) -> bool {
        if let Err(err) = self.store.clear_current_assignment(&self.node_uuid).await {
            warn!("failed to clear current node assignment: {err}");
            return false;
        }
        true
    }
}
