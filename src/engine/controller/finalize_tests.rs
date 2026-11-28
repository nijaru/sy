use super::*;
use crate::engine::domain::EntryIdentity;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

#[derive(Default)]
struct Finalizer {
    active: AtomicUsize,
    peak: AtomicUsize,
    finished: Mutex<Vec<RelativePath>>,
    fail: bool,
}

impl SyncPlanExecutor for Finalizer {
    type Action = ();
    type Error = std::io::Error;
    fn lower(&self, _: SyncOp, _: ExecutionPolicy) -> std::io::Result<Option<WorkItem<()>>> {
        unreachable!()
    }
    fn is_directory_action(&self, _: &()) -> bool {
        false
    }
    async fn execute(&self, _: WorkItem<()>) -> std::io::Result<WorkResult> {
        unreachable!()
    }
    async fn execute_delete(&self, _: DeleteAction) -> std::io::Result<RemovalOutcome> {
        unreachable!()
    }
    async fn execute_finalize(&self, metadata: FinalizeMetadata) -> std::io::Result<()> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let slow = metadata.path.as_path().ends_with("slow");
        tokio::time::sleep(std::time::Duration::from_millis(if slow { 40 } else { 2 })).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail && !slow {
            return Err(std::io::Error::other("injected finalization failure"));
        }
        self.finished.lock().unwrap().push(metadata.path);
        Ok(())
    }
    async fn finish_deferred_source_removals(&self) -> std::io::Result<()> {
        Ok(())
    }
    async fn close_source_removals(&self) -> std::io::Result<u64> {
        Ok(0)
    }
    async fn remove_unchanged_source(
        &self,
        _: &Entry,
        _: &Entry,
        _: ExecutionPolicy,
    ) -> std::io::Result<()> {
        Ok(())
    }
}

fn metadata(name: &str) -> FinalizeMetadata {
    let path = RelativePath::new(name).unwrap();
    FinalizeMetadata {
        source_path: path.clone(),
        path,
        source_identity: EntryIdentity::from_bytes([1; 32]),
        target: crate::engine::finalize_journal::DirectoryTarget::Create,
        preserve_source: false,
        unix_mode: Some(crate::endpoint::transfer::ModeIntent::Exact(0o755)),
        modified: None,
    }
}

#[tokio::test]
async fn independent_finalizers_overlap_but_ancestors_wait_for_slow_children() {
    let executor = Arc::new(Finalizer::default());
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let mut journal = FinalizeJournal::new().await.unwrap();
    for name in [
        "root",
        "root/a",
        "root/a/slow",
        "root/a/fast",
        "root/b",
        "root/b/slow",
        "root/b/fast",
    ] {
        journal.append(&metadata(name)).await.unwrap();
    }
    let mut summary = SyncSummary::default();
    execution
        .finalize_directories(&mut journal.seal().await.unwrap(), &mut summary)
        .await
        .unwrap();
    assert_eq!(summary.finalized_metadata, 7);
    assert_eq!(executor.peak.load(Ordering::SeqCst), 2);
    let finished = executor.finished.lock().unwrap();
    for (index, path) in finished.iter().enumerate() {
        for child in &finished[index + 1..] {
            assert!(
                !child.as_path().starts_with(path.as_path()),
                "{child} finalized after ancestor {path}"
            );
        }
    }
}

#[tokio::test]
async fn finalization_error_joins_slow_sibling_and_never_admits_parent() {
    let executor = Arc::new(Finalizer {
        fail: true,
        ..Default::default()
    });
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let mut journal = FinalizeJournal::new().await.unwrap();
    for name in ["root", "root/slow", "root/fast"] {
        journal.append(&metadata(name)).await.unwrap();
    }
    let mut summary = SyncSummary::default();
    let error = execution
        .finalize_directories(&mut journal.seal().await.unwrap(), &mut summary)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ControllerError::CommittedDirectoryFinalization { .. }
    ));
    assert_eq!(executor.active.load(Ordering::SeqCst), 0);
    assert_eq!(summary.finalized_metadata, 1);
    assert_eq!(
        *executor.finished.lock().unwrap(),
        [RelativePath::new("root/slow").unwrap()]
    );
}

#[tokio::test]
async fn cancellation_stops_parent_admission_and_joins_admitted_finalizers() {
    let executor = Arc::new(Finalizer::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: cancelled.clone(),
    };
    let mut journal = FinalizeJournal::new().await.unwrap();
    for name in ["root", "root/slow", "root/fast"] {
        journal.append(&metadata(name)).await.unwrap();
    }
    let task = tokio::spawn(async move {
        let mut summary = SyncSummary::default();
        let result = execution
            .finalize_directories(&mut journal.seal().await.unwrap(), &mut summary)
            .await;
        (result, summary)
    });
    while executor.active.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    cancelled.store(true, Ordering::Release);
    let (result, summary) = task.await.unwrap();
    assert!(matches!(result, Err(ControllerError::Cancelled { .. })));
    assert_eq!(summary.finalized_metadata, 2);
    assert_eq!(executor.active.load(Ordering::SeqCst), 0);
    assert!(!executor
        .finished
        .lock()
        .unwrap()
        .contains(&RelativePath::new("root").unwrap()));
}
