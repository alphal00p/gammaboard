use crate::core::StoreError;
use crate::core::StoreResultExt;
use crate::runners::{EvaluatorRunner, EvaluatorRunnerError, RunnerError, SamplerAggregatorRunner};
use async_trait::async_trait;
use std::time::Duration;

#[async_trait(?Send)]
pub(super) trait RoleRunner {
    async fn tick(&mut self) -> Result<bool, StoreError>;
    async fn stop(&mut self) -> Result<(), StoreError>;
    fn min_tick_time(&self) -> Duration;
    fn wake_notification(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        None
    }
}

#[async_trait(?Send)]
impl<S: crate::core::EvaluatorWorkerStore + Clone + Send + Sync + 'static> RoleRunner
    for EvaluatorRunner<S>
{
    async fn tick(&mut self) -> Result<bool, StoreError> {
        match EvaluatorRunner::tick(self).await {
            Ok(()) => Ok(false),
            Err(EvaluatorRunnerError::Store(err)) => Err(err),
            Err(err) => Err(StoreError::store(err.to_string())),
        }
    }

    async fn stop(&mut self) -> Result<(), StoreError> {
        match EvaluatorRunner::stop(self).await {
            Ok(()) => Ok(()),
            Err(EvaluatorRunnerError::Store(err)) => Err(err),
            Err(err) => Err(StoreError::store(err.to_string())),
        }
    }

    fn min_tick_time(&self) -> Duration {
        Duration::ZERO
    }
}

#[async_trait(?Send)]
impl<S: crate::core::SamplerWorkerStore + Clone + Send + Sync + 'static> RoleRunner
    for SamplerAggregatorRunner<S>
{
    async fn tick(&mut self) -> Result<bool, StoreError> {
        match SamplerAggregatorRunner::tick(self).await {
            Ok(done) => {
                if done {
                    // Completion performs database I/O too. Preserve store errors
                    // so the supervisor applies the same retry policy as sampling.
                    self.complete_task().await.map_err(|err| match err {
                        RunnerError::Store(err) => err,
                        err => StoreError::store(err.to_string()),
                    })?;
                    return Ok(true);
                }
                Ok(false)
            }
            Err(RunnerError::Store(err))
                if err.is_database_error() || err.is_retry_activation() =>
            {
                Err(err)
            }
            Err(err) => {
                self.fail_task(&err.to_string()).await.store_err()?;
                match err {
                    RunnerError::Store(err) => Err(err),
                    err => Err(StoreError::store(err.to_string())),
                }
            }
        }
    }

    async fn stop(&mut self) -> Result<(), StoreError> {
        match SamplerAggregatorRunner::persist_state(self).await {
            Ok(()) => Ok(()),
            Err(RunnerError::Store(err)) => Err(err),
            Err(err) => Err(StoreError::store(err.to_string())),
        }
    }

    fn min_tick_time(&self) -> Duration {
        Duration::from_millis(self.params().min_tick_time_ms)
    }

    fn wake_notification(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        Some(SamplerAggregatorRunner::wake_notification(self))
    }
}
