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
    fail_create: bool,
    cancelled: AtomicBool,
    created: Mutex<Vec<RelativePath>>,
}

impl SyncPlanExecutor for Finalizer {
    type Action = RelativePath;
    type Error = std::io::Error;
    fn lower(
        &self,
        op: SyncOp,
        _: ExecutionPolicy,
    ) -> std::io::Result<Option<WorkItem<RelativePath>>> {
        Ok(Some(WorkItem::new(op.path().clone(), Default::default())))
    }
    fn is_directory_action(&self, _: &RelativePath) -> bool {
        true
    }
    fn cancel_mutations(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
    async fn prepare_existing_directory(
        &self,
        _: &Entry,
        _: &RelativePath,
        _: EntryIdentity,
        _: bool,
    ) -> std::io::Result<EntryIdentity> {
        unreachable!("fixture never prepares an existing directory with permission preservation")
    }
    async fn execute(&self, item: WorkItem<RelativePath>) -> std::io::Result<WorkResult> {
        let path = item.into_action();
        if let Some(parent) = path.parent() {
            assert!(
                self.created.lock().unwrap().contains(&parent),
                "{path} admitted before {parent} completed"
            );
        }
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let slow = path.as_path().ends_with("slow");
        tokio::time::sleep(std::time::Duration::from_millis(if slow { 40 } else { 2 })).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail_create && path.as_path().ends_with("fail") {
            return Err(std::io::Error::other(
                "injected directory preparation failure",
            ));
        }
        self.created.lock().unwrap().push(path);
        Ok(WorkResult::DirectoryPrepared(EntryIdentity::from_bytes(
            [1; 32],
        )))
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

async fn directory_plan(names: &[&str]) -> (PlanJournalReader, FinalizeJournalReader) {
    let mut plan = PlanJournal::buffered();
    let mut finalize = FinalizeJournal::new().await.unwrap();
    for name in names {
        let record = metadata(name);
        let mut source = Entry::directory(
            record.path.clone(),
            crate::engine::domain::Timestamp::UNIX_EPOCH,
        );
        source.identity = Some(record.source_identity);
        plan.append(&SyncOp::Create {
            destination_path: record.path.clone(),
            source,
        })
        .await
        .unwrap();
        finalize.append(&record).await.unwrap();
    }
    (plan.seal().await.unwrap(), finalize.seal().await.unwrap())
}

#[tokio::test]
async fn sibling_creates_overlap_parents_complete_first_and_receipts_remain_preorder() {
    let names = ["root", "root/slow", "root/z", "root/z/child", "root/zz"];
    let (mut plan, mut finalize) = directory_plan(&names).await;
    let executor = Arc::new(Finalizer::default());
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(3).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let mut summary = SyncSummary::default();
    let mut runtime = execution
        .prepare_directories(
            &mut plan,
            &mut finalize,
            ExecutionPolicy::default(),
            &mut summary,
        )
        .await
        .unwrap();
    assert_eq!(executor.active.load(Ordering::SeqCst), 0);
    assert!(executor.peak.load(Ordering::SeqCst) >= 2);
    assert!(executor.peak.load(Ordering::SeqCst) <= 3);
    assert_eq!(summary.main_operations, names.len() as u64);
    let mut reverse = Vec::new();
    runtime
        .validate_records(|record| {
            reverse.push(record.path);
            futures::future::ready(Ok::<_, FinalizeJournalError>(()))
        })
        .await
        .unwrap();
    assert_eq!(
        reverse,
        names
            .iter()
            .rev()
            .map(|p| RelativePath::new(*p).unwrap())
            .collect::<Vec<_>>()
    );
    execution
        .finalize_directories(&mut runtime, &mut summary)
        .await
        .unwrap();
    let finished = executor.finished.lock().unwrap();
    for (index, path) in finished.iter().enumerate() {
        for child in &finished[index + 1..] {
            assert!(
                !child.as_path().starts_with(path.as_path()),
                "{child} finalized after {path}"
            );
        }
    }
}

#[tokio::test]
async fn create_failure_closes_admission_and_joins_admitted_slow_sibling() {
    let (mut plan, mut finalize) =
        directory_plan(&["root", "root/fail", "root/slow", "root/z"]).await;
    let executor = Arc::new(Finalizer {
        fail_create: true,
        ..Default::default()
    });
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let error = execution
        .prepare_directories(
            &mut plan,
            &mut finalize,
            ExecutionPolicy::default(),
            &mut SyncSummary::default(),
        )
        .await
        .err()
        .expect("directory preparation must fail");
    assert!(error
        .to_string()
        .contains("injected directory preparation failure"));
    assert!(executor.cancelled.load(Ordering::SeqCst));
    assert_eq!(executor.active.load(Ordering::SeqCst), 0);
    assert!(executor
        .created
        .lock()
        .unwrap()
        .contains(&RelativePath::new("root/slow").unwrap()));
    assert!(!executor
        .created
        .lock()
        .unwrap()
        .contains(&RelativePath::new("root/z").unwrap()));
}
