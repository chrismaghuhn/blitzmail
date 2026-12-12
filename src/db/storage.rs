//! Runs database work on the background Tokio runtime, never on the GPUI main
//! thread. Jobs run one at a time in the order they were queued, so the UI
//! always reads its own writes: an archived mail cannot reappear because a
//! list query overtook the write.

use std::future::Future;
use std::pin::Pin;

use anyhow::{Result, anyhow};
use tokio::sync::{mpsc, oneshot};

use super::Database;

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone)]
pub struct Storage {
    db: Database,
    executor: Executor,
}

#[derive(Clone)]
enum Executor {
    /// A job loop on the background runtime (whose blocking threads also
    /// do the computing).
    Queue(mpsc::UnboundedSender<Job>, tokio::runtime::Handle),
    /// Runs every job to completion right away, so GPUI's deterministic test
    /// executor sees the result on its next tick.
    #[cfg(test)]
    Inline(std::sync::Arc<tokio::runtime::Runtime>),
}

impl Storage {
    /// Starts the job loop on `runtime`.
    pub fn start(db: Database, runtime: &tokio::runtime::Handle) -> Self {
        let (queue, mut jobs) = mpsc::unbounded_channel::<Job>();
        runtime.spawn(async move {
            while let Some(job) = jobs.recv().await {
                job.await;
            }
        });
        Self {
            db,
            executor: Executor::Queue(queue, runtime.clone()),
        }
    }

    #[cfg(test)]
    pub fn inline(db: Database, runtime: std::sync::Arc<tokio::runtime::Runtime>) -> Self {
        Self {
            db,
            executor: Executor::Inline(runtime),
        }
    }

    /// Queues `job` and returns a handle to its result, which can be awaited
    /// from any executor (GPUI's included).
    pub fn run<T, F>(&self, job: impl FnOnce(Database) -> F) -> Pending<T>
    where
        F: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let future = job(self.db.clone());
        match &self.executor {
            Executor::Queue(queue, _) => {
                // If the loop is gone, the sender is dropped and `Pending`
                // reports that.
                let _ = queue.send(Box::pin(async move {
                    let _ = sender.send(future.await);
                }));
            }
            #[cfg(test)]
            Executor::Inline(runtime) => {
                let _ = sender.send(runtime.block_on(future));
            }
        }
        Pending(receiver)
    }

    /// Runs CPU-bound work (parsing a big HTML mail) on a thread of its own,
    /// beside the queue: queued database work doesn't wait for it.
    pub fn compute<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Pending<T> {
        let (sender, receiver) = oneshot::channel();
        match &self.executor {
            Executor::Queue(_, runtime) => {
                runtime.spawn_blocking(move || {
                    let _ = sender.send(Ok(work()));
                });
            }
            #[cfg(test)]
            Executor::Inline(_) => {
                let _ = sender.send(Ok(work()));
            }
        }
        Pending(receiver)
    }

    /// Resolves once every job queued before it has finished.
    pub fn flush(&self) -> Pending<()> {
        self.run(|_| async { Ok(()) })
    }
}

/// The result of a queued job.
#[must_use = "a queued job's result should be awaited"]
pub struct Pending<T>(oneshot::Receiver<Result<T>>);

impl<T> Pending<T> {
    pub async fn result(self) -> Result<T> {
        self.0
            .await
            .unwrap_or_else(|_| Err(anyhow!("the storage worker has stopped")))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::db::tests::{database_with, mail};
    use crate::models::Folder;

    #[test]
    fn queued_jobs_run_in_order() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let db = runtime.block_on(database_with(&[mail(Folder::Inbox, "a", 1)]));
        let storage = Storage::start(db, runtime.handle());

        // A slow write queued first must finish before the read queued second.
        let write = storage.run(|db| async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let id = db.list(Folder::Inbox, "").await?[0].id;
            db.move_to(id, Folder::Archive).await
        });
        let read = storage.run(|db| async move { db.list(Folder::Inbox, "").await });

        assert!(runtime.block_on(write.result()).unwrap());
        assert!(runtime.block_on(read.result()).unwrap().is_empty());
        runtime.block_on(storage.flush().result()).unwrap();
    }
}
