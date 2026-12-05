//! Publish a result before notifying its consumer. A notification sent inside
//! a spawned future can otherwise beat JoinHandle::is_finished and lose a wake.
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::{
    runtime::Handle,
    sync::Notify,
    task::{JoinError, JoinHandle},
};

#[derive(Debug)]
pub struct ReadyTask<T> {
    output: Arc<Mutex<Option<T>>>,
    handle: JoinHandle<()>,
}
impl<T: Send + 'static> ReadyTask<T> {
    pub(crate) fn spawn(
        io: &Handle,
        wake: Arc<Notify>,
        job: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        let output = Arc::new(Mutex::new(None));
        let ready = output.clone();
        let handle = io.spawn(async move {
            let result = job.await;
            *ready.lock().unwrap() = Some(result);
            wake.notify_one();
        });
        Self { output, handle }
    }
}
impl<T> ReadyTask<T> {
    pub fn is_finished(&self) -> bool {
        self.output.lock().unwrap().is_some() || self.handle.is_finished()
    }
    pub fn abort(&self) {
        self.handle.abort();
    }
}
impl<T> Future for ReadyTask<T> {
    type Output = Result<T, JoinError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(value) = this.output.lock().unwrap().take() {
            return Poll::Ready(Ok(value));
        }
        match Pin::new(&mut this.handle).poll(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(this
                .output
                .lock()
                .unwrap()
                .take()
                .expect("result published before completion"))),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
pub(crate) fn spawn_test<T: Send + 'static>(
    job: impl Future<Output = T> + Send + 'static,
) -> ReadyTask<T> {
    ReadyTask::spawn(&Handle::current(), Arc::new(Notify::new()), job)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn published_result_does_not_wait_for_the_task_completion_flag() {
        let task = ReadyTask {
            output: Arc::new(Mutex::new(Some(42))),
            handle: tokio::spawn(std::future::pending()),
        };
        assert!(!task.handle.is_finished());
        assert!(task.is_finished());
        task.abort();
        assert_eq!(task.await.unwrap(), 42);
    }
    #[tokio::test]
    async fn wake_always_has_a_readable_result_and_panics_remain_errors() {
        let wake = Arc::new(Notify::new());
        let task = ReadyTask::spawn(&Handle::current(), wake.clone(), async { 17 });
        wake.notified().await;
        assert!(task.is_finished());
        assert_eq!(task.await.unwrap(), 17);
        let task = ReadyTask::spawn(&Handle::current(), wake, async { panic!("test failure") });
        assert!(task.await.unwrap_err().is_panic());
    }
}
