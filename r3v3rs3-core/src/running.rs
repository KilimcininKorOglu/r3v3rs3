//! Counts the work that runs in other tasks, so a stop can wait for its end.

use std::sync::Arc;
use tokio::sync::watch;

/// The number of the running jobs of one kind. Every clone counts the same jobs.
#[derive(Clone, Default)]
pub struct RunningWork(Arc<watch::Sender<usize>>);

impl RunningWork {
    /// Counts one job until the returned guard drops.
    pub fn start(&self) -> WorkGuard {
        self.0.send_modify(|count| *count += 1);
        WorkGuard(self.0.clone())
    }

    /// Ends when no job runs.
    pub fn ended(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut count = self.0.subscribe();
        async move {
            // An error means that the counter and all its guards are gone.
            let _ = count.wait_for(|count| *count == 0).await;
        }
    }
}

/// One job of a `RunningWork`.
#[must_use = "the job ends when the guard drops"]
pub struct WorkGuard(Arc<watch::Sender<usize>>);

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}
