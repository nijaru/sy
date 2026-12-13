//! Async result ownership around a fixed, explicitly joined native thread pool.
use super::*;
use std::collections::VecDeque;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// Start eligible small-file runs below the normal admission ceiling.
/// Measure completed transfers, not queue occupancy or directory setup.
/// A slow sample restores the ordinary window for the rest of this run.
pub(super) struct LeafWindow {
    ceiling: usize,
    sample: Option<(u64, Instant)>,
}

impl LeafWindow {
    pub(super) fn new(ceiling: NonZeroUsize, compact: bool) -> Self {
        Self {
            ceiling: ceiling.get(),
            sample: compact.then(|| (0, Instant::now())),
        }
    }

    pub(super) fn limit(&mut self, completed: u64) -> usize {
        self.limit_at(completed, Instant::now)
    }

    fn limit_at(&mut self, completed: u64, now: impl FnOnce() -> Instant) -> usize {
        let Some((previous, start)) = self.sample else {
            return self.ceiling;
        };
        if completed - previous >= COMPACT_SAMPLE_FILES {
            let now = now();
            if now.duration_since(start) > Duration::from_millis(20) {
                self.sample = None;
                return self.ceiling;
            }
            self.sample = Some((completed, now));
        }
        self.ceiling.min(8)
    }
}

#[test]
fn compact_leaf_window_expands_once_after_a_slow_sample() {
    let ceiling = NonZeroUsize::new(64).unwrap();
    let mut window = LeafWindow::new(ceiling, true);
    let start = window.sample.unwrap().1;
    assert_eq!(window.limit(127), 8);
    assert_eq!(
        window.limit_at(128, || start + Duration::from_millis(20)),
        8
    );
    assert_eq!(
        window.limit_at(256, || start + Duration::from_millis(41)),
        64
    );
    assert_eq!(window.limit(384), 64);
    assert_eq!(LeafWindow::new(ceiling, false).limit(0), 64);
    assert_eq!(LeafWindow::new(NonZeroUsize::MIN, true).limit(0), 1);
}

pub(super) struct WorkerSet<T> {
    tasks: tokio::task::JoinSet<Result<Vec<T>>>,
    ready: VecDeque<T>,
}
impl<T: Send + 'static> WorkerSet<T> {
    pub(super) fn new() -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            ready: VecDeque::new(),
        }
    }
    pub(super) fn len(&self) -> usize {
        self.tasks.len() + usize::from(!self.ready.is_empty())
    }
    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.ready.is_empty()
    }
    pub(super) fn spawn(&mut self, task: impl Future<Output = T> + Send + 'static) {
        self.tasks.spawn(async move { Ok(vec![task.await]) });
    }
    pub(super) fn spawn_page(&mut self, task: impl Future<Output = Vec<T>> + Send + 'static) {
        self.tasks.spawn(async move { Ok(task.await) });
    }
    pub(super) async fn join_next(&mut self) -> Option<Result<T>> {
        loop {
            if let Some(result) = self.ready.pop_front() {
                return Some(Ok(result));
            }
            match self.tasks.join_next().await? {
                Ok(Ok(results)) => self.ready.extend(results),
                Ok(Err(error)) => return Some(Err(error)),
                Err(error) => return Some(Err(ControllerError::Worker(error.to_string()))),
            }
        }
    }
}

type BatchReply<E> =
    Vec<DirectoryBatchResult<<E as SyncPlanExecutor>::Action, <E as SyncPlanExecutor>::Error>>;
struct BatchJob<E: SyncPlanExecutor> {
    items: Vec<WorkItem<E::Action>>,
    reply: tokio::sync::oneshot::Sender<BatchReply<E>>,
}

pub(super) struct DirectoryPool<E: SyncPlanExecutor> {
    sender: Option<mpsc::SyncSender<BatchJob<E>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}
impl<E: SyncPlanExecutor> DirectoryPool<E> {
    async fn new(executor: Arc<E>, window: usize) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<BatchJob<E>>(window);
        let count = executor.directory_batch_workers(window);
        let receiver = Arc::new(Mutex::new(receiver));
        let runtime = tokio::runtime::Handle::current();
        let mut pool = Self {
            sender: Some(sender),
            threads: Vec::new(),
        };
        for _ in 0..count {
            let worker_executor = Arc::clone(&executor);
            let receiver = Arc::clone(&receiver);
            let runtime = runtime.clone();
            let thread = std::thread::Builder::new()
                .name("sy-local-copy".into())
                .spawn(move || {
                    loop {
                        // Release the queue lock before any filesystem or admission work.
                        let job = receiver
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recv();
                        let Ok(job) = job else { break };
                        let result =
                            worker_executor.execute_directory_batch_blocking(job.items, &runtime);
                        let _ = job.reply.send(result);
                    }
                });
            match thread {
                Ok(thread) => pool.threads.push(thread),
                Err(error) => {
                    executor.cancel_mutations();
                    let operation = Err(ControllerError::backend("local worker creation", error));
                    return combine_owned_result(operation, pool.join().await);
                }
            }
        }
        Ok(pool)
    }

    pub(super) async fn join(mut self) -> Result<()> {
        // No queued job can outlive this owner. Joining happens off the async
        // executor, once per run, and is awaited even after operation failure.
        self.sender.take();
        tokio::task::spawn_blocking(move || {
            let mut failure = None;
            for thread in self.threads {
                if thread.join().is_err() {
                    failure.get_or_insert_with(|| {
                        ControllerError::Worker("local OS worker panicked".into())
                    });
                }
            }
            failure.map_or(Ok(()), Err)
        })
        .await
        .map_err(|error| ControllerError::Worker(error.to_string()))?
    }
}

pub(super) async fn dispatch_batch<E: SyncPlanExecutor>(
    executor: &Arc<E>,
    max_in_flight: usize,
    workers: &mut WorkerSet<std::result::Result<WorkResult, E::Error>>,
    pool: &mut Option<DirectoryPool<E>>,
    pending: &mut Vec<WorkItem<E::Action>>,
    summary: &mut SyncSummary,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    while workers.len() >= max_in_flight {
        collect_one::<E>(workers, summary).await?;
    }
    if pool.is_none() {
        *pool = Some(DirectoryPool::new(Arc::clone(executor), max_in_flight).await?);
    }
    let (reply, receive) = tokio::sync::oneshot::channel();
    pool.as_ref()
        .and_then(|pool| pool.sender.as_ref())
        .ok_or_else(|| ControllerError::Worker("local pool closed".into()))?
        .try_send(BatchJob {
            items: std::mem::take(pending),
            reply,
        })
        .map_err(|_| ControllerError::Worker("local worker queue unavailable".into()))?;
    let executor = Arc::clone(executor);
    workers.tasks.spawn(async move {
        let completed = receive
            .await
            .map_err(|_| ControllerError::Worker("local OS worker lost its result".into()))?;
        let mut results = Vec::with_capacity(completed.len());
        for result in completed {
            results.push(match result {
                DirectoryBatchResult::Completed(result) => result,
                DirectoryBatchResult::Fallback(item) => executor.execute(item).await,
            });
            if results.last().is_some_and(|result| result.is_err()) {
                executor.cancel_mutations();
                // Results of already-published later batch members still belong
                // to the controller, even if an earlier fallback failed.
            }
        }
        Ok(results)
    });
    Ok(())
}
