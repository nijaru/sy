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
    hold_unrelated: Option<tokio::sync::Notify>,
    fail_create: bool,
    cancelled: AtomicBool,
    created: Mutex<Vec<RelativePath>>,
    chains: bool,
    chain_sizes: Mutex<Vec<usize>>,
    finalize_sizes: Mutex<Vec<usize>>,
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
    fn uses_directory_chains(&self) -> bool {
        self.chains
    }
    async fn execute_directory_chain(
        &self,
        items: Vec<WorkItem<RelativePath>>,
    ) -> std::io::Result<Vec<EntryIdentity>> {
        self.chain_sizes.lock().unwrap().push(items.len());
        let mut identities = Vec::new();
        for item in items {
            let WorkResult::DirectoryPrepared(identity) = self.execute(item).await? else {
                unreachable!();
            };
            identities.push(identity);
        }
        Ok(identities)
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
        if let Some(release) = &self.hold_unrelated {
            if metadata.path.as_path().ends_with("hold") {
                release.notified().await;
            } else if metadata.path.as_path() == std::path::Path::new("root/a") {
                assert!(self
                    .finished
                    .lock()
                    .unwrap()
                    .contains(&RelativePath::new("root/a/child").unwrap()));
                release.notify_one();
            }
        }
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
    fn uses_finalize_chains(&self) -> bool {
        self.chains
    }
    async fn execute_finalize_chain(&self, items: Vec<FinalizeMetadata>) -> std::io::Result<()> {
        self.finalize_sizes.lock().unwrap().push(items.len());
        for item in items {
            self.execute_finalize(item).await?;
        }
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
async fn finalizer_chain_waits_for_siblings_of_its_deepest_item() {
    let executor = Arc::new(Finalizer {
        chains: true,
        ..Default::default()
    });
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let mut journal = FinalizeJournal::new().await.unwrap();
    for name in [
        "root",
        "root/branch",
        "root/branch/fast",
        "root/branch/slow",
    ] {
        let mut record = metadata(name);
        record.target = DirectoryTarget::Observed(EntryIdentity::from_bytes([1; 32]));
        record.unix_mode = None;
        record.modified = Some(crate::engine::finalize_journal::TimeIntent::Exact(
            crate::engine::domain::Timestamp::UNIX_EPOCH,
        ));
        journal.append(&record).await.unwrap();
    }
    let mut summary = SyncSummary::default();
    execution
        .finalize_directories(&mut journal.seal().await.unwrap(), &mut summary)
        .await
        .unwrap();
    assert_eq!(summary.finalized_metadata, 4);
    assert_eq!(*executor.finalize_sizes.lock().unwrap(), [3]);
    let finished = executor.finished.lock().unwrap();
    assert_eq!(
        *finished,
        [
            "root/branch/slow",
            "root/branch/fast",
            "root/branch",
            "root"
        ]
        .map(|p| RelativePath::new(p).unwrap())
    );
}

#[tokio::test]
async fn parent_finalization_does_not_join_an_unrelated_active_branch() {
    let execution = ControllerExecution {
        executor: Arc::new(Finalizer {
            hold_unrelated: Some(tokio::sync::Notify::new()),
            ..Default::default()
        }),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let mut journal = FinalizeJournal::new().await.unwrap();
    for name in ["root", "root/a", "root/a/child", "root/b/hold"] {
        journal.append(&metadata(name)).await.unwrap();
    }
    let mut journal = journal.seal().await.unwrap();
    let mut summary = SyncSummary::default();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execution.finalize_directories(&mut journal, &mut summary),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(summary.finalized_metadata, 4);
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
async fn chain_preparation_preserves_order_and_bounds_across_forks() {
    let mut first = String::from("root");
    let mut names = vec![first.clone()];
    for _ in 0..17 {
        first.push_str("/a");
        names.push(first.clone());
    }
    names.extend(
        ["root/b", "root/b/a", "root/c"]
            .into_iter()
            .map(String::from),
    );
    let borrowed: Vec<_> = names.iter().map(String::as_str).collect();
    let (mut plan, mut finalize) = directory_plan(&borrowed).await;
    let executor = Arc::new(Finalizer {
        chains: true,
        ..Default::default()
    });
    let execution = ControllerExecution {
        executor: executor.clone(),
        max_in_flight: NonZeroUsize::new(2).unwrap(),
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
    let mut reverse = Vec::new();
    runtime
        .validate_records(|record| {
            assert_eq!(
                record.target,
                DirectoryTarget::Observed(EntryIdentity::from_bytes([1; 32]))
            );
            reverse.push(record.path);
            futures::future::ready(Ok::<_, FinalizeJournalError>(()))
        })
        .await
        .unwrap();
    assert_eq!(
        reverse,
        names
            .into_iter()
            .rev()
            .map(|name| RelativePath::new(name).unwrap())
            .collect::<Vec<_>>()
    );
    let mut sizes = executor.chain_sizes.lock().unwrap().clone();
    sizes.sort_unstable();
    assert_eq!(sizes, [2, 2, 16]);
    assert_eq!(summary.main_operations, 21);
    assert_eq!(executor.active.load(Ordering::SeqCst), 0);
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

#[cfg(unix)]
#[test]
fn deep_directory_metadata_with_normal_and_constrained_descriptors() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    const CONSTRAINED: &str = "SY_TEST_DEEP_DIRECTORY_FD_LIMIT";
    let constrained = std::env::var_os(CONSTRAINED).is_some();
    if constrained {
        assert_eq!(
            crate::resource::ProcessProfile::current(),
            crate::resource::ProcessProfile::Constrained
        );
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for (branch, name) in ["a", "b", "c"].into_iter().enumerate() {
            let mut path = std::path::PathBuf::from(name);
            for depth in 0..14 {
                std::fs::create_dir(source.path().join(&path)).unwrap();
                let mode = if depth % 2 == 0 { 0o700 } else { 0o750 };
                let time = filetime::FileTime::from_unix_time(1_650_000_000 + depth, branch as u32);
                expected.push((path.clone(), mode, time));
                path.push("child");
            }
            std::fs::write(
                source.path().join(path.parent().unwrap()).join("file"),
                b"data",
            )
            .unwrap();
        }
        for (path, mode, time) in &expected {
            let path = source.path().join(path);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode)).unwrap();
            filetime::set_file_mtime(path, *time).unwrap();
        }

        let mut config = crate::sync::SyncConfig::test_default();
        config.preserve.permissions = true;
        config.preserve.times = true;
        crate::sync::session::SyncSession::for_local_paths(
            source.path(),
            destination.path(),
            true,
            config,
        )
        .await
        .unwrap()
        .sync()
        .await
        .unwrap();
        for (path, mode, time) in expected {
            let actual = std::fs::metadata(destination.path().join(&path)).unwrap();
            assert_eq!(actual.permissions().mode() & 0o7777, mode, "{path:?}");
            assert_eq!(
                filetime::FileTime::from_last_modification_time(&actual),
                time,
                "{path:?}"
            );
        }
    });
    drop(runtime);

    if !constrained {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "engine::controller::finalize_tests::deep_directory_metadata_with_normal_and_constrained_descriptors",
            ])
            .env(CONSTRAINED, "1");
        // SAFETY: The hook calls only resource-limit syscalls using a local
        // output buffer. It does not allocate or take locks before exec.
        unsafe {
            child.pre_exec(|| {
                let mut limits = std::mem::MaybeUninit::uninit();
                if libc::getrlimit(libc::RLIMIT_NOFILE, limits.as_mut_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut limits = limits.assume_init();
                limits.rlim_cur = limits.rlim_cur.min(32);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limits) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let result = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}
