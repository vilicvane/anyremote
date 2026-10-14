use crate::client::Wake;
use anyhow::{Result, anyhow};
use std::future::Future;
use tokio::{runtime::Handle, sync::oneshot, task::JoinHandle};

/// Exactly one connection attempt and one result. Dropping an attempt aborts
/// its future and drops any unclaimed result (Client::drop closes the link).
pub(super) struct Attempt<T> {
    task: JoinHandle<()>,
    result: oneshot::Receiver<Result<T>>,
}

struct Completion<T> {
    sender: Option<oneshot::Sender<Result<T>>>,
    wake: Wake,
}
impl<T> Drop for Completion<T> {
    fn drop(&mut self) {
        // Close before waking: the UI must observe a result or Closed, never
        // Empty followed by an unnoticed channel close if the future panics.
        drop(self.sender.take());
        (self.wake)();
    }
}

impl<T: Send + 'static> Attempt<T> {
    pub fn spawn(
        runtime: &Handle,
        future: impl Future<Output = Result<T>> + Send + 'static,
        wake: Wake,
    ) -> Self {
        let (sender, result) = oneshot::channel();
        let task = runtime.spawn(async move {
            // Also wake on panic/cancellation, so a closed result channel cannot
            // leave the window waiting indefinitely for a completion notification.
            let mut completion = Completion {
                sender: Some(sender),
                wake,
            };
            let result = future.await;
            // A cancelled receiver owns no late connection: failed send drops it.
            let _ = completion.sender.take().unwrap().send(result);
        });
        Self { task, result }
    }

    pub fn try_complete(&mut self) -> Option<Result<T>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => {
                Some(Err(anyhow!("connection attempt ended without a result")))
            }
        }
    }
}

impl<T> Drop for Attempt<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Resource(Option<oneshot::Sender<()>>);
    impl Drop for Resource {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    #[tokio::test]
    async fn cancelling_pending_connect_releases_its_resources() {
        let (entered, entry) = oneshot::channel();
        let (dropped, closed) = oneshot::channel();
        let attempt = Attempt::spawn(
            &Handle::current(),
            async move {
                let resource = Resource(Some(dropped));
                let _ = entered.send(());
                std::future::pending::<()>().await;
                Ok(resource)
            },
            Arc::new(|| {}),
        );
        entry.await.unwrap();
        drop(attempt);
        // No join on the UI thread is needed, but cancellation must drop the future.
        tokio::time::timeout(std::time::Duration::from_secs(1), closed)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn completed_but_unclaimed_connect_cannot_survive_replacement() {
        let (dropped, closed) = oneshot::channel();
        let (woke, mut wake) = tokio::sync::mpsc::channel(1);
        let attempt = Attempt::spawn(
            &Handle::current(),
            async move { Ok(Resource(Some(dropped))) },
            Arc::new(move || {
                let _ = woke.try_send(());
            }),
        );
        wake.recv().await.unwrap();
        drop(attempt);
        closed.await.unwrap();

        let (woke, mut wake) = tokio::sync::mpsc::channel(1);
        let mut replacement = Attempt::spawn(
            &Handle::current(),
            async { Ok(2u64) },
            Arc::new(move || {
                let _ = woke.try_send(());
            }),
        );
        wake.recv().await.unwrap();
        assert_eq!(replacement.try_complete().unwrap().unwrap(), 2);
    }

    #[tokio::test]
    async fn failed_attempt_wakes_and_leaves_no_automatic_retry() {
        let (woke, mut wake) = tokio::sync::mpsc::channel(1);
        let mut attempt = Attempt::<()>::spawn(
            &Handle::current(),
            async { Err(anyhow!("host unavailable")) },
            Arc::new(move || {
                let _ = woke.try_send(());
            }),
        );
        wake.recv().await.unwrap();
        assert_eq!(
            attempt.try_complete().unwrap().unwrap_err().to_string(),
            "host unavailable"
        );
        assert!(attempt.task.is_finished());
        assert!(wake.try_recv().is_err());
    }
}
