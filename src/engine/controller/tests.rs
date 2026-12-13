use crate::engine::executor::SyncExecutor;

use super::*;
use crate::engine::delete_plan::DeleteLimit;
use crate::engine::domain::{Entry, EntryKind, SyncOp, Timestamp};
use crate::engine::finalize_journal::TimeIntent;
use crate::engine::namespace::{
    FixedNamespaceQualification, NamespacePreflightError, NamespaceSemantics,
};
use crate::engine::reconcile::BoxError;
use futures::{stream, StreamExt};
use std::path::PathBuf;

fn path(value: &str) -> RelativePath {
    RelativePath::new(PathBuf::from(value)).unwrap()
}

fn file(value: &str, size: u64, modified: i64) -> Entry {
    let mut entry = Entry::file(path(value), size, Timestamp::new(modified, 0).unwrap());
    entry.unix_mode = Some(0o644);
    entry
}

fn directory(value: &str, mode: u32) -> Entry {
    let mut entry = Entry::directory(path(value), Timestamp::UNIX_EPOCH);
    entry.unix_mode = Some(mode);
    entry.identity = Some(crate::engine::domain::EntryIdentity::from_bytes([7; 32]));
    entry
}

fn entries(values: Vec<Entry>) -> EntryStream {
    EntryStream::new(stream::iter(values.into_iter().map(Ok::<Entry, BoxError>)))
}

#[tokio::test]
async fn cancelled_push_source_capture_joins_the_native_worker() {
    let (cancel, stop) = PreflightStop::channel();
    let (queued, ready) = tokio::sync::oneshot::channel();
    let source = EntryStream::spawn_blocking(1, move |sender| {
        sender.blocking_send(Ok(file("a", 8, 1))).unwrap();
        queued.send(()).unwrap();
        futures::executor::block_on(sender.closed());
        Err(std::io::Error::other("native scan cleanup failed").into())
    });
    ready.await.unwrap();
    cancel.send_replace(true);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        capture_push_source(stop.watch(source), false, |_| {}),
    )
    .await
    .unwrap();
    let Err(ControllerError::PreflightDrain { drain, .. }) = result else {
        panic!("cancelled capture must surface the worker's cleanup failure");
    };
    assert!(matches!(drain, EngineError::Endpoint { source, .. }
        if source.to_string() == "native scan cleanup failed"));
}

#[tokio::test]
async fn captured_push_source_keeps_parent_hints_with_the_original_entries() {
    let mut discoveries = 0;
    let captured = capture_push_source(
        entries(vec![
            directory("a", 0o755),
            file("a/b", 8, 1),
            Entry::protected(path("pruned"), EntryKind::Directory),
        ]),
        true,
        |_| discoveries += 1,
    )
    .await
    .unwrap();
    let mut merged =
        captured.with_destination(entries(Vec::new()), crate::engine::domain::SyncScope::Tree);
    assert_eq!(discoveries, 3);
    let parents = merged.capture_inputs(false, true).await.unwrap().unwrap();
    assert_eq!(parents.into_paths().unwrap(), [path("a")].into());
    assert!(
        matches!(merged.next().await.unwrap(), Some(ReconcileItem::SourceOnly { source, .. }) if source.path == path("a"))
    );
}

#[tokio::test]
async fn native_destination_observation_disables_initial_copy_predictions() {
    let mut parents = crate::engine::namespace::ScannedParents::collecting();
    parents.observe_source_directory(&directory("a", 0o755));
    let mut merged = OrderedReconciler::new(
        entries(vec![directory("a", 0o755)]),
        entries(vec![file("arrived", 1, 0)]),
    )
    .with_source_parents(parents);
    assert!(merged.capture_inputs(false, true).await.unwrap().is_none());
    assert!(matches!(
        merged.next().await.unwrap(),
        Some(ReconcileItem::SourceOnly { .. })
    ));
    assert!(matches!(
        merged.next().await.unwrap(),
        Some(ReconcileItem::DestinationOnly(_))
    ));
}

#[tokio::test]
async fn preflight_finishes_both_discovery_streams_before_comparison() {
    let source_done = Arc::new(AtomicBool::new(false));
    let destination_done = Arc::new(AtomicBool::new(false));
    let discovery = |entry, done: Arc<AtomicBool>| {
        EntryStream::new(
            stream::iter([Ok::<_, BoxError>(entry)]).chain(stream::poll_fn(move |_| {
                done.store(true, Ordering::SeqCst);
                std::task::Poll::Ready(None)
            })),
        )
    };
    let reconciler = OrderedReconciler::new(
        discovery(file("a", 8, 1), source_done.clone()),
        discovery(file("a", 8, 2), destination_done.clone()),
    )
    .with_local_metadata_streaming(true);
    preflight_sync_scoped_with_content(
        reconciler,
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Checksum,
            ..ComparisonPolicy::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| futures::future::ready(Ok(false)),
        move |_, _| {
            assert!(source_done.load(Ordering::SeqCst));
            assert!(destination_done.load(Ordering::SeqCst));
            futures::future::ready(Ok(true))
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn checksum_window_skips_ineligible_names_and_drains_after_failure() {
    let source = entries(vec![
        file("a", 1, 1),
        file("b", 1, 1),
        file("c", 1, 1),
        file("d", 1, 1),
        file("e", 1, 1),
    ]);
    let destination = entries(vec![
        file("a", 1, 1),
        file("b", 1, 1),
        file("c", 2, 1),
        file("d", 1, 2),
        file("e", 1, 1),
    ]);
    let drained = AtomicBool::new(false);
    let result = preflight_sync_scoped_with_content(
        OrderedReconciler::new(source, destination)
            .with_preflight_window(NonZeroUsize::new(8).unwrap()),
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Checksum,
            update_only: true,
            ..Default::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |entry| entry.path != path("b"),
        |_| std::future::ready(Ok(false)),
        |source, _| {
            let drained = &drained;
            async move {
                if source.path == path("a") {
                    tokio::task::yield_now().await;
                    return Err(ControllerError::Worker("hash failed".into()));
                }
                assert_eq!(source.path, path("e"));
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                drained.store(true, Ordering::SeqCst);
                Ok(true)
            }
        },
    )
    .await;
    assert!(matches!(result, Err(ControllerError::Worker(_))));
    assert!(drained.load(Ordering::SeqCst));
}

#[tokio::test]
async fn local_metadata_planning_merges_early_but_requires_terminal_discovery() {
    let compared = std::cell::Cell::new(false);
    let ended = std::sync::Arc::new(AtomicBool::new(false));
    let end = Arc::clone(&ended);
    let source = EntryStream::new(stream::iter([Ok(file("a", 8, 1))]).chain(stream::once(
        async move {
            end.store(true, Ordering::SeqCst);
            Err(Box::new(std::io::Error::other("late discovery failure")) as BoxError)
        },
    )));
    let result = preflight_sync_scoped_with_content(
        OrderedReconciler::new(source, entries(vec![file("a", 8, 2)]))
            .with_local_metadata_streaming(true),
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| {
            assert!(!ended.load(Ordering::SeqCst));
            compared.set(true);
            true
        },
        |_| futures::future::ready(Ok(false)),
        |_, _| async { panic!("metadata planning must not request content") },
    )
    .await;
    assert!(result.is_err());
    assert!(compared.get());
    assert!(ended.load(Ordering::SeqCst));
}

#[tokio::test]
async fn preflight_discovery_failure_prevents_comparison_requests() {
    let compared = Arc::new(AtomicBool::new(false));
    let observed = compared.clone();
    let source = EntryStream::new(stream::iter([
        Ok(file("a", 8, 1)),
        Err(Box::new(std::io::Error::other("late discovery failure")) as BoxError),
    ]));
    let result = preflight_sync_scoped_with_content(
        OrderedReconciler::new(source, entries(vec![file("a", 8, 2)])),
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Checksum,
            ..ComparisonPolicy::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| futures::future::ready(Ok(false)),
        move |_, _| {
            observed.store(true, Ordering::SeqCst);
            futures::future::ready(Ok(true))
        },
    )
    .await;
    assert!(result.is_err());
    assert!(!compared.load(Ordering::SeqCst));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn native_source_race_joins_cutoff_sibling_before_fresh_retry() {
    use crate::endpoint::source_root::SourceRoot;
    use crate::endpoint::transfer::{
        transfer_file, transfer_file_with_hook, SourceExpectation, TransferIdentity,
        TransferOptions,
    };
    use crate::engine::executor::ExecutionError;
    use crate::error::SyncError;
    use crate::rooted_fs::RootedFsError;
    use futures::TryStreamExt;
    use std::os::unix::fs::MetadataExt;

    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    for name in ["a", "b"] {
        std::fs::write(source_dir.path().join(name), b"SOURCE").unwrap();
        std::fs::write(destination_dir.path().join(name), b"OLD").unwrap();
    }
    let source = SourceRoot::open(source_dir.path().to_path_buf())
        .await
        .unwrap();
    let original = source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let (destination, namespace) =
        crate::endpoint::local::LocalEndpoint::new(destination_dir.path().to_path_buf())
            .with_namespace_qualification()
            .await
            .unwrap();
    namespace.seal().await.unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (release, held) = std::sync::mpsc::channel();
    let held = Arc::new(std::sync::Mutex::new(held));
    let mut workers = JoinSet::new();
    for entry in &original {
        let entry = entry.clone();
        let endpoint = source.endpoint();
        let destination = destination.clone();
        let barrier = barrier.clone();
        let held = held.clone();
        let source_path = source_dir.path().join("a");
        let old =
            std::fs::symlink_metadata(destination_dir.path().join(entry.path.as_path())).unwrap();
        let old =
            crate::endpoint::local_identity::metadata_identity(&old, EntryKind::File).unwrap();
        workers.spawn(async move {
            let name = entry.path.as_path().to_path_buf();
            let origin = name == std::path::Path::new("a");
            transfer_file_with_hook(
                &endpoint,
                &name,
                &destination,
                &name,
                TransferOptions {
                    update: true,
                    verify: true,
                    follow_symlinks: false,
                    rate_limiter: None,
                    preservation: Default::default(),
                    preservation_request: Default::default(),
                    preserve_flags: false,
                    metadata: crate::endpoint::transfer::MetadataIntent {
                        preserve_times: true,
                        ..Default::default()
                    },
                    identity: TransferIdentity {
                        source: SourceExpectation::Scanned(entry.identity.unwrap()),
                        destination: crate::endpoint::ExpectedDestination::Unchanged(old),
                    },
                },
                Arc::new(move || {
                    // Both real COPY workers own populated private staging.
                    barrier.wait();
                    if origin {
                        std::fs::write(&source_path, b"changed SOURCE").unwrap();
                    } else {
                        held.lock().unwrap().recv().unwrap();
                    }
                }),
            )
            .await
            .map(|_| WorkResult::Metadata)
            .map_err(ExecutionError::Endpoint)
        });
    }
    let first = collect_one::<crate::engine::executor::SyncExecutor>(
        &mut workers,
        &mut SyncSummary::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&first, ControllerError::Backend { source, .. }
        if matches!(source.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Endpoint(SyncError::SourceChanged { .. })))),
        "{first:?}"
    );
    let snapshot = || {
        ["a", "b"].map(|name| {
            let m = std::fs::symlink_metadata(source_dir.path().join(name)).unwrap();
            (
                m.dev(),
                m.ino(),
                m.mode(),
                m.nlink(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        })
    };
    let before = snapshot();
    let joined = join_failed_workers(&mut workers, first);
    tokio::pin!(joined);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        joined.as_mut().poll(&mut context).is_pending(),
        "retry boundary detached native sibling"
    );
    release.send(()).unwrap();
    let result = joined.await;
    let ControllerError::JoinedOperations {
        operation,
        siblings,
    } = result
    else {
        panic!("expected joined operations: {result:?}")
    };
    assert!(matches!(*operation, ControllerError::Backend { .. }));
    let [JoinedWorkerFailure::Operation(sibling)] = siblings.as_slice() else {
        panic!("expected one joined operation failure: {siblings:?}")
    };
    assert!(matches!(sibling, ControllerError::Backend { source, .. }
        if matches!(source.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Endpoint(SyncError::Io(io)))
                if matches!(io.get_ref().and_then(|e| e.downcast_ref::<RootedFsError>()),
                    Some(RootedFsError::SourceRaceCutoff)))));
    assert_eq!(
        std::fs::read_dir(destination_dir.path()).unwrap().count(),
        2,
        "both private aborts must complete"
    );
    for name in ["a", "b"] {
        assert_eq!(
            std::fs::read(destination_dir.path().join(name)).unwrap(),
            b"OLD"
        );
    }
    source.retire_failed_run(true).await.unwrap();
    assert!(matches!(
        source
            .rooted()
            .validate_source_path_blocking(&original[1].path),
        Err(RootedFsError::SourceRaceCutoff)
    ));
    std::fs::write(source_dir.path().join("arrival"), b"fresh child").unwrap();
    let next = source.retry_after_source_change().await.unwrap();
    let fresh = next
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(fresh.len(), 3);
    // A fresh destination run must not retain the old SOURCE-effects proof.
    let (destination, namespace) =
        crate::endpoint::local::LocalEndpoint::new(destination_dir.path().to_path_buf())
            .with_namespace_qualification()
            .await
            .unwrap();
    namespace.seal().await.unwrap();
    for entry in fresh {
        transfer_file(
            &next.endpoint(),
            entry.path.as_path(),
            &destination,
            entry.path.as_path(),
            TransferOptions {
                update: entry.path.as_path() != std::path::Path::new("arrival"),
                verify: true,
                follow_symlinks: false,
                rate_limiter: None,
                preservation: Default::default(),
                preservation_request: Default::default(),
                preserve_flags: false,
                metadata: crate::endpoint::transfer::MetadataIntent {
                    preserve_times: true,
                    ..Default::default()
                },
                identity: TransferIdentity {
                    source: SourceExpectation::Scanned(entry.identity.unwrap()),
                    destination: if entry.path.as_path() == std::path::Path::new("arrival") {
                        crate::endpoint::ExpectedDestination::Absent
                    } else {
                        let old = std::fs::symlink_metadata(
                            destination_dir.path().join(entry.path.as_path()),
                        )
                        .unwrap();
                        crate::endpoint::ExpectedDestination::Unchanged(
                            crate::endpoint::local_identity::metadata_identity(
                                &old,
                                EntryKind::File,
                            )
                            .unwrap(),
                        )
                    },
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(source_dir.path().join(entry.path.as_path())).unwrap(),
            std::fs::read(destination_dir.path().join(entry.path.as_path())).unwrap()
        );
    }
    assert_eq!(
        snapshot(),
        before,
        "copy/retry must not mutate SOURCE metadata"
    );
    assert!(matches!(
        source
            .rooted()
            .validate_source_path_blocking(&original[1].path),
        Err(RootedFsError::SourceRaceCutoff)
    ));
    assert!(
        source.begin_run().await.is_err(),
        "failed owner cannot be revived"
    );
}

#[tokio::test]
async fn failed_preflight_stops_both_scans_and_waits_for_native_cleanup() {
    let mut scans = Vec::new();
    let mut gates = Vec::new();
    let mut scratch_paths = Vec::new();
    for source in [true, false] {
        let scratch = tempfile::tempdir().unwrap();
        scratch_paths.push(scratch.path().to_path_buf());
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let scan = EntryStream::spawn_blocking(1, move |sender| {
            let _scratch = scratch;
            if source {
                let _ = sender.blocking_send(Err(Box::new(std::io::Error::other(
                    "injected source failure",
                ))));
            }
            let entry = Entry::file(
                RelativePath::new("queued").unwrap(),
                1,
                Timestamp::UNIX_EPOCH,
            );
            while sender.blocking_send(Ok(entry.clone())).is_ok() {}
            closed_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        });
        // Source filters must retain, rather than erase, worker ownership.
        scans.push(scan.filter_map(|entry| std::future::ready(Some(entry))));
        gates.push((closed_rx, release_tx));
    }
    let destination = scans.pop().unwrap();
    let source = scans.pop().unwrap();
    let task = tokio::spawn(preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    ));
    let ((source_closed, source_release), (dest_closed, dest_release)) =
        (gates.remove(0), gates.remove(0));
    let queues_closed = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Duration::from_secs(10);
        source_closed.recv_timeout(deadline).is_ok() && dest_closed.recv_timeout(deadline).is_ok()
    })
    .await
    .unwrap();
    let returned_early = task.is_finished();
    let scratch_retained = scratch_paths.iter().all(|path| path.exists());
    // Release native work even when testing a broken drain implementation.
    let _ = source_release.send(());
    let _ = dest_release.send(());
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        queues_closed,
        "both queues must close before joining either worker"
    );
    assert!(!returned_early, "preflight detached admitted native work");
    assert!(scratch_retained);
    assert!(matches!(
        outcome,
        Err(ControllerError::Reconcile(EngineError::Endpoint {
            side: crate::engine::reconcile::Side::Source,
            ..
        }))
    ));
    assert!(
        scratch_paths.iter().all(|path| !path.exists()),
        "worker scratch survived preflight return"
    );
}

#[test]
fn failed_or_cancelled_hardlink_membership_cannot_retry_or_reach_execution() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(hardlink_membership_failure_cases());
}

async fn hardlink_membership_failure_cases() {
    use crate::engine::domain::EntryIdentity;
    for (cancel, preview) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut a = file("a", 6, 0);
        a.identity = Some(EntryIdentity::from_bytes([1; 32]));
        a.hardlink_group = Some(EntryIdentity::from_bytes([1; 32]));
        let mut b = a.clone();
        b.path = path("b");
        b.identity = Some(EntryIdentity::from_bytes([2; 32]));
        let mut old_a = a.clone();
        old_a.identity = Some(EntryIdentity::from_bytes([9; 32]));
        old_a.hardlink_group = None;
        let mut old_b = old_a.clone();
        old_b.path = path("b");
        old_b.size = 1;
        let mut plan = preflight_sync(
            entries(vec![a, b]),
            entries(vec![old_a, old_b]),
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();
        if cancel {
            // Stall actual journal I/O in this runtime's single blocking
            // slot. Cancellation must poison plan authority before any
            // asynchronous read can complete, not just a hash callback.
            let (entered, receiving) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                released.recv().unwrap();
            });
            receiving.await.unwrap();
            let pending = {
                let sealing = plan.seal_hardlink_membership();
                tokio::pin!(sealing);
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                sealing.as_mut().poll(&mut context).is_pending()
            };
            release.send(()).unwrap();
            worker.await.unwrap();
            assert!(pending, "collection completed despite blocked journal I/O");
        } else {
            assert!(matches!(
                plan.seal_hardlink_membership().await,
                Err(ControllerError::HardlinkPreflight(
                    crate::engine::hardlink_preflight::HardlinkPreflightError::SourceChanged { .. }
                ))
            ));
        }
        // Fresh validation must not certify the remaining suffix after
        // cancellation or inconsistent original source observations.
        assert!(plan.seal_hardlink_membership().await.is_err());
        let result = if preview {
            preview_sync(plan, |_| panic!("failed preflight reached preview output"))
                .await
                .map(|_| ())
        } else {
            let executor = FailingExecutor {
                started: Arc::new(tokio::sync::Notify::new()),
                failed: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                completed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                tail_mutations: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            };
            SyncController::new(executor, NonZeroUsize::new(1).unwrap())
                .execute(plan)
                .await
                .map(|_| ())
        };
        assert!(matches!(result, Err(ControllerError::HardlinkPreflight(_))));
    }
}

struct FailingExecutor {
    started: Arc<tokio::sync::Notify>,
    failed: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    completed: Arc<std::sync::atomic::AtomicBool>,
    tail_mutations: Arc<std::sync::atomic::AtomicUsize>,
}

impl SyncPlanExecutor for FailingExecutor {
    type Action = Entry;
    type Error = std::io::Error;

    fn lower(
        &self,
        op: SyncOp,
        _policy: ExecutionPolicy,
    ) -> std::io::Result<Option<WorkItem<Entry>>> {
        match op {
            SyncOp::Create { source, .. } => Ok(Some(WorkItem::new(source, Default::default()))),
            _ => Ok(None),
        }
    }

    fn is_directory_action(&self, action: &Entry) -> bool {
        action.is_directory()
    }

    fn cancel_mutations(&self) {
        self.failed.notify_one();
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
    async fn execute(&self, item: WorkItem<Entry>) -> std::io::Result<WorkResult> {
        if item.action().path == path("a") {
            self.started.notify_one();
            self.release.notified().await;
            self.completed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(WorkResult::Transfer(TransferSummary {
                file_size: 1,
                digest: [0; 32],
                literal_bytes: 1,
                reused_bytes: 0,
            }))
        } else {
            self.started.notified().await;
            Err(std::io::Error::other("injected main-work failure"))
        }
    }

    async fn execute_delete(&self, _action: DeleteAction) -> std::io::Result<RemovalOutcome> {
        self.tail_mutations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(RemovalOutcome::Removed)
    }

    async fn execute_finalize(&self, _metadata: FinalizeMetadata) -> std::io::Result<()> {
        self.tail_mutations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
        _source: &Entry,
        _destination: &Entry,
        _policy: ExecutionPolicy,
    ) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn main_failure_drains_admitted_work_without_delete_or_finalize() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let plan = preflight_sync(
        entries(vec![
            directory("0dir", 0o755),
            file("a", 1, 1),
            file("b", 1, 1),
        ]),
        entries(vec![directory("0dir", 0o755), file("obsolete", 1, 1)]),
        ComparisonPolicy {
            preserve_times: true,
            ..Default::default()
        },
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();
    let failed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(AtomicBool::new(false));
    let tail_mutations = Arc::new(AtomicUsize::new(0));
    let controller = SyncController::new(
        FailingExecutor {
            started: Arc::new(tokio::sync::Notify::new()),
            failed: Arc::clone(&failed),
            release: Arc::clone(&release),
            completed: Arc::clone(&completed),
            tail_mutations: Arc::clone(&tail_mutations),
        },
        NonZeroUsize::new(2).unwrap(),
    );
    let execution = tokio::spawn(async move { controller.execute(plan).await });
    // The controller has observed the primary error and closed admission;
    // the earlier admitted transfer is still waiting to finish.
    failed.notified().await;
    assert!(
        !execution.is_finished(),
        "session returned while a transaction was still active"
    );
    release.notify_one();
    let error = execution.await.unwrap().unwrap_err();
    assert!(matches!(error, ControllerError::CompletedDuringDrain {
        operation, transfers: 1,
    } if matches!(*operation, ControllerError::Backend { .. })));
    assert!(completed.load(Ordering::SeqCst));
    assert_eq!(tail_mutations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn preflight_spools_source_backed_operations_in_order() {
    let source = entries(vec![file("a", 1, 1), file("c", 3, 1)]);
    let destination = entries(vec![file("b", 2, 1), file("c", 3, 1)]);
    let mut plan = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();

    assert_eq!(plan.operations(), 2);
    assert!(matches!(
        plan.reader.next().await.unwrap(),
        Some(SyncOp::Create { source, .. }) if source.path == path("a")
    ));
    assert!(matches!(
        plan.reader.next().await.unwrap(),
        Some(SyncOp::Unchanged { source, .. }) if source.path == path("c")
    ));
    assert!(plan.reader.next().await.unwrap().is_none());
}

#[tokio::test]
async fn metadata_only_leaf_counts_as_an_update_but_disables_file_pages() {
    let mut old = file("mode", 1, 1);
    old.unix_mode = Some(0o600);
    let plan = preflight_sync(
        entries(vec![file("mode", 1, 1)]),
        entries(vec![old]),
        ComparisonPolicy {
            preserve_permissions: true,
            ..Default::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();
    assert_eq!(plan.semantic_summary.files_updated, 1);
    assert!(!plan.file_page_compatible);
}

#[tokio::test]
async fn execution_only_plan_counts_unchanged_leaves_without_journaling_them() {
    let source = entries(vec![file("a", 1, 1), file("c", 3, 1)]);
    let destination = entries(vec![file("c", 3, 1)]);
    let mut plan = preflight_with_options(
        OrderedReconciler::with_scope(source, destination, crate::engine::domain::SyncScope::Tree),
        PlanOptions {
            comparison: ComparisonPolicy::default(),
            delete: None,
            retain_unchanged_leaves: false,
            stop: PreflightStop::default(),
        },
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| std::future::ready(Ok(true)),
        |_, _| std::future::ready(Ok(false)),
    )
    .await
    .unwrap();
    assert_eq!(plan.operations(), 2);
    assert_eq!(plan.semantic_summary.files_skipped, 1);
    assert!(plan.file_page_compatible);
    assert!(
        matches!(plan.reader.next().await.unwrap(), Some(SyncOp::Create { source, .. }) if source.path == path("a"))
    );
    assert!(plan.reader.next().await.unwrap().is_none());
}

#[tokio::test]
async fn execution_only_plan_finalizes_clean_directories_only_after_descendant_work() {
    let shared = vec![
        directory("clean", 0o755),
        file("clean/keep", 1, 1),
        directory("create", 0o755),
        directory("create/nested", 0o755),
        directory("delete", 0o755),
    ];
    let mut source = shared.clone();
    source.insert(4, file("create/nested/new", 1, 1));
    let mut destination = shared;
    destination.push(file("delete/old", 1, 1));
    let mut plan = preflight_with_options(
        OrderedReconciler::new(entries(source), entries(destination)),
        PlanOptions {
            comparison: ComparisonPolicy {
                preserve_times: true,
                ..Default::default()
            },
            delete: Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: true,
            }),
            retain_unchanged_leaves: false,
            stop: PreflightStop::default(),
        },
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| std::future::ready(Ok(true)),
        |_, _| std::future::ready(Ok(false)),
    )
    .await
    .unwrap();

    assert_eq!(plan.semantic_summary.files_skipped, 5);
    assert_eq!(plan.delete_candidates(), 1);
    for expected in ["delete", "create/nested", "create"] {
        let metadata = plan.finalize.next().await.unwrap().unwrap();
        assert_eq!(metadata.path, path(expected));
        assert_eq!(metadata.modified, Some(TimeIntent::Source));
    }
    assert!(plan.finalize.next().await.unwrap().is_none());
}

#[tokio::test]
async fn semantic_scope_skips_work_without_hiding_source_from_delete_preflight() {
    let source = entries(vec![file("parent/keep", 1, 1)]);
    let destination = entries(vec![directory("parent", 0o755), file("remove", 1, 1)]);
    let mut plan = preflight_sync_scoped(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| false,
        |_| true,
    )
    .await
    .unwrap();

    assert_eq!(plan.operations(), 0);
    assert_eq!(plan.eligible_destination_entries(), 2);
    assert_eq!(plan.delete_candidates(), 1);
    assert!(plan.reader.next().await.unwrap().is_none());

    let mut replay = plan.delete.take().unwrap().into_replay();
    assert_eq!(
        replay.next_action().await.unwrap(),
        Some(crate::engine::delete_plan::DeleteAction {
            path: path("remove"),
            kind: EntryKind::File,
            identity: None,
        })
    );
    assert_eq!(replay.next_action().await.unwrap(), None);
}

#[tokio::test]
async fn existing_only_source_directory_does_not_queue_finalize_metadata() {
    let mut plan = preflight_sync(
        entries(vec![directory("missing", 0o755)]),
        entries(vec![]),
        ComparisonPolicy {
            existing_only: true,
            preserve_times: true,
            ..ComparisonPolicy::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();

    assert!(matches!(
        plan.reader.next().await.unwrap(),
        Some(SyncOp::Skip {
            source,
            reason: crate::engine::domain::SkipReason::MissingDestination,
        }) if source.path == path("missing")
    ));
    assert!(plan.reader.next().await.unwrap().is_none());
    assert!(plan.finalize.next().await.unwrap().is_none());
}

#[tokio::test]
async fn preview_counts_semantic_work_and_exact_deletes_without_execution() {
    let source = entries(vec![
        file("create", 4, 1),
        file("skip", 1, 1),
        file("update", 5, 2),
    ]);
    let destination = entries(vec![
        file("remove", 3, 1),
        file("skip", 1, 1),
        file("update", 3, 1),
    ]);
    let plan = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();

    let preview = preview_sync(plan, |_| {}).await.unwrap();
    assert_eq!(preview.planned_operations, 3);
    assert_eq!(preview.files_created, 1);
    assert_eq!(preview.files_updated, 1);
    assert_eq!(preview.files_skipped, 1);
    assert_eq!(preview.delete_candidates, 1);
    assert_eq!(preview.bytes_to_create, 4);
    assert_eq!(preview.bytes_to_update, 5);
}

#[tokio::test]
async fn checksum_preflight_fails_before_execution() {
    let source = entries(vec![file("a", 4, 1)]);
    let destination = entries(vec![file("a", 4, 2)]);
    let policy = ComparisonPolicy {
        mode: crate::engine::planner::ComparisonMode::Checksum,
        ..ComparisonPolicy::default()
    };

    assert!(matches!(
        preflight_sync(source, destination, policy, None, crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE), |_| true).await,
        Err(ControllerError::UnsupportedContentComparison(value))
            if value == path("a")
    ));
}

#[tokio::test]
async fn checksum_preflight_finishes_async_content_decisions_before_plan_return() {
    let policy = ComparisonPolicy {
        mode: crate::engine::planner::ComparisonMode::Checksum,
        ..ComparisonPolicy::default()
    };
    let mut equal = preflight_sync_scoped_with_content(
        OrderedReconciler::new(
            entries(vec![file("a", 4, 1)]),
            entries(vec![file("a", 4, 2)]),
        ),
        policy,
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| futures::future::ready(Ok(true)),
        |_source, _destination| async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(matches!(
        equal.reader.next().await.unwrap(),
        Some(SyncOp::Unchanged { source, .. }) if source.path == path("a")
    ));

    let mut changed = preflight_sync_scoped_with_content(
        OrderedReconciler::new(
            entries(vec![file("b", 4, 1)]),
            entries(vec![file("b", 4, 2)]),
        ),
        policy,
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |_| futures::future::ready(Ok(true)),
        |_source, _destination| async { Ok(false) },
    )
    .await
    .unwrap();
    assert!(matches!(
        changed.reader.next().await.unwrap(),
        Some(SyncOp::Update { source, .. }) if source.path == path("b")
    ));
}

#[tokio::test]
async fn preflight_integrates_exact_delete_plan_from_same_merge() {
    let source = entries(vec![file("parent/keep", 1, 1)]);
    let destination = entries(vec![
        directory("parent", 0o755),
        file("parent/keep", 1, 1),
        file("remove", 1, 1),
    ]);
    let mut plan = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();

    assert_eq!(plan.operations(), 1);
    assert_eq!(plan.eligible_destination_entries(), 3);
    assert_eq!(plan.delete_candidates(), 1);
    let mut replay = plan.delete.take().unwrap().into_replay();
    assert_eq!(
        replay.next_action().await.unwrap(),
        Some(crate::engine::delete_plan::DeleteAction {
            path: path("remove"),
            kind: EntryKind::File,
            identity: None,
        })
    );
    assert_eq!(replay.next_action().await.unwrap(), None);
}

#[tokio::test]
async fn integrated_delete_threshold_fails_before_plan_is_returned() {
    let source = entries(vec![file("keep", 1, 1)]);
    let destination = entries(vec![file("keep", 1, 1), file("remove", 1, 1)]);

    assert!(matches!(
        preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(49),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await,
        Err(ControllerError::DeletePlan(
            DeletePlanError::ThresholdExceeded {
                eligible_destination_entries: 2,
                delete_candidates: 1,
                threshold: 49,
            }
        ))
    ));
}

#[tokio::test]
async fn preflight_journals_source_time_intent_for_post_namespace_finalization() {
    let modified = Timestamp::new(123, 456).unwrap();
    let mut source_directory = directory("parent", 0o755);
    source_directory.modified = modified;
    let destination_directory = source_directory.clone();
    let mut plan = preflight_sync(
        entries(vec![source_directory]),
        entries(vec![destination_directory]),
        ComparisonPolicy {
            preserve_times: true,
            ..ComparisonPolicy::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();

    assert!(matches!(
        plan.reader.next().await.unwrap(),
        Some(SyncOp::Unchanged { source, .. }) if source.path == path("parent")
    ));
    assert_eq!(
        plan.finalize.next().await.unwrap(),
        Some(FinalizeMetadata {
            path: path("parent"),
            source_path: path("parent"),
            source_identity: crate::engine::domain::EntryIdentity::from_bytes([7; 32]),
            target: DirectoryTarget::Observed(crate::engine::domain::EntryIdentity::from_bytes(
                [7; 32]
            )),
            preserve_source: true,
            unix_mode: None,
            modified: Some(crate::engine::finalize_journal::TimeIntent::Source),
        })
    );
    assert!(plan.finalize.next().await.unwrap().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_push_commits_delete_before_restoring_parent_metadata() {
    use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
    use crate::engine::scheduler::{ResourceBudget, Scheduler};
    use crate::remote::router::RouterConfig;
    use crate::remote::runtime::{ClientRemoteSession, IncomingRequest, ServerRemoteSession};
    use std::fs::{File, FileTimes, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{Duration, SystemTime};

    let source_root = tempfile::TempDir::new().unwrap();
    let destination_root = tempfile::TempDir::new().unwrap();
    let source_parent = source_root.path().join("parent");
    let destination_parent = destination_root.path().join("parent");
    std::fs::create_dir(&source_parent).unwrap();
    std::fs::create_dir(&destination_parent).unwrap();
    std::fs::write(source_parent.join("new"), b"new").unwrap();
    std::fs::write(destination_parent.join("remove"), b"old").unwrap();
    std::fs::set_permissions(&source_parent, Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&destination_parent, Permissions::from_mode(0o755)).unwrap();

    let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    File::open(&source_parent)
        .unwrap()
        .set_times(FileTimes::new().set_modified(fixed_time))
        .unwrap();
    File::open(&destination_parent)
        .unwrap()
        .set_times(FileTimes::new().set_modified(fixed_time))
        .unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client_io);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let held_parent = destination_parent.clone();
    let server = tokio::spawn(async move {
        let mut session =
            ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                .await
                .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        let mut order = Vec::new();

        while let Some(request) = session.next_fixture_request(&mut tasks).await {
            match request {
                IncomingRequest::Scan(incoming) => {
                    order.push("scan");
                    let scan = session.scan_handler();
                    tasks.spawn(async move {
                        scan.serve(incoming)
                            .await
                            .map_err(|error| error.to_string())
                    });
                }
                IncomingRequest::File(incoming) => {
                    assert_eq!(
                        std::fs::metadata(&held_parent).unwrap().mode() & 0o777,
                        0o700
                    );
                    assert!(held_parent.join("remove").exists());
                    order.push("file");
                    session
                        .file_handler()
                        .unwrap()
                        .serve(incoming)
                        .await
                        .unwrap();
                }
                IncomingRequest::Mutation(incoming) => {
                    order.push("mutation");
                    session
                        .mutation_handler()
                        .unwrap()
                        .serve(incoming)
                        .await
                        .unwrap();
                }
                IncomingRequest::Metadata(incoming) => {
                    assert!(!held_parent.join("remove").exists());
                    order.push("metadata");
                    session
                        .metadata_handler()
                        .unwrap()
                        .serve(incoming)
                        .await
                        .unwrap();
                }
                IncomingRequest::SourceIgnore(_) => panic!("unexpected source ignore request"),
                IncomingRequest::Hash(_) => panic!("unexpected hash request"),
                #[cfg(unix)]
                IncomingRequest::PublishPage(_) => panic!("unexpected publication page"),
                IncomingRequest::FileFetch(_) | IncomingRequest::FetchPage(_) => {
                    panic!("unexpected fetch request")
                }
                IncomingRequest::Group(_) => panic!("unexpected group request"),
                IncomingRequest::Signatures(_) => panic!("unexpected signature request"),
                IncomingRequest::Xattr(_) => panic!("unexpected xattr request"),
                IncomingRequest::Acl(_) => panic!("unexpected acl request"),
                IncomingRequest::BsdFlags(_) => panic!("unexpected bsd flags request"),
                IncomingRequest::AcquireRoot(_) | IncomingRequest::CopiedRoot(_) => {
                    panic!("unexpected operand root operation")
                }
                IncomingRequest::NamespaceBegin(_) | IncomingRequest::Namespace(_) => {
                    panic!("unexpected namespace request")
                }
            }
        }
        order
    });

    let session = ClientRemoteSession::connect(
        client_reader,
        client_writer,
        crate::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: destination_root.path(),
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let handle = session.request_handle();
    let scan_request = ScanRequest {
        respect_gitignore: false,
        include_git_dir: true,
        follow_symlinks: false,
        max_depth: None,
        metadata: EntryMetadataRequest {
            unix_mode: true,
            symlink_target: true,
            identity: true,
            hardlink_group: false,
        },
    };
    let namespace = handle.begin_namespace_qualification().await.unwrap();
    let destination = handle.scan(scan_request).await.unwrap();
    let authority =
        crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
            .await
            .unwrap();
    let source = authority.entries(scan_request);
    let comparison = ComparisonPolicy {
        preserve_permissions: true,
        preserve_times: true,
        ..ComparisonPolicy::default()
    };
    let plan = preflight_sync(
        source,
        destination,
        comparison,
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
        |_| true,
    )
    .await
    .unwrap();
    drop(namespace);

    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Push {
            source: authority,
            destination: handle,
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    );
    let controller = SyncController::new(executor, NonZeroUsize::new(4).unwrap());
    let summary = controller.execute(plan).await.unwrap();
    controller.close().await.unwrap();
    drop(controller);
    drop(session);
    let order = server.await.unwrap();

    assert_eq!(
        order,
        vec!["scan", "mutation", "file", "mutation", "metadata"]
    );
    assert_eq!(summary.planned_operations, 2);
    assert_eq!(summary.main_operations, 1);
    assert_eq!(summary.delete_candidates, 1);
    assert_eq!(summary.deleted_entries, 1);
    assert_eq!(summary.finalized_metadata, 1);
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(
        std::fs::read(destination_parent.join("new")).unwrap(),
        b"new"
    );
    assert!(!destination_parent.join("remove").exists());

    let source_metadata = std::fs::metadata(&source_parent).unwrap();
    let destination_metadata = std::fs::metadata(&destination_parent).unwrap();
    assert_eq!(destination_metadata.mode() & 0o7777, 0o700);
    assert_eq!(destination_metadata.mtime(), source_metadata.mtime());
    assert_eq!(
        destination_metadata.mtime_nsec(),
        source_metadata.mtime_nsec()
    );
}

#[tokio::test]
async fn preflight_detects_source_case_collision_on_case_insensitive_target() {
    let source = entries(vec![
        file("dir/File.txt", 10, 1),
        file("dir/file.txt", 10, 1),
    ]);
    let destination = entries(vec![]);
    let qualification =
        FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&qualification),
        |_| true,
    )
    .await
    .unwrap_err();

    match err {
        ControllerError::Namespace(NamespacePreflightError::Collision(collision)) => {
            assert_eq!(collision.existing, path("dir/File.txt"));
            assert_eq!(collision.colliding, path("dir/file.txt"));
        }
        other => panic!("expected Namespace collision error, got {:?}", other),
    }
}

#[tokio::test]
async fn preflight_detects_source_destination_case_collision_on_case_insensitive_target() {
    let source = entries(vec![file("foo.txt", 10, 1)]);
    let destination = entries(vec![file("FOO.txt", 10, 1)]);
    let qualification =
        FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&qualification),
        |_| true,
    )
    .await
    .unwrap_err();

    match err {
        ControllerError::Namespace(NamespacePreflightError::Collision(collision)) => {
            assert_eq!(collision.existing, path("FOO.txt"));
            assert_eq!(collision.colliding, path("foo.txt"));
        }
        other => panic!("expected Namespace collision error, got {:?}", other),
    }
}

#[tokio::test]
async fn preflight_rejects_unqualified_unicode_normalization_alias() {
    let nfc = "caf\u{e9}.txt";
    let nfd = "cafe\u{301}.txt";
    let source = entries(vec![file(nfd, 10, 1), file(nfc, 10, 1)]);
    let destination = entries(vec![]);
    let qualification =
        FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&qualification),
        |_| true,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        ControllerError::Namespace(NamespacePreflightError::Ambiguity(_))
    ));
}

#[tokio::test]
async fn preflight_permits_case_differences_on_case_sensitive_target() {
    let source = entries(vec![file("FILE.txt", 10, 1), file("file.txt", 10, 1)]);
    let destination = entries(vec![]);
    let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);

    let plan = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&qualification),
        |_| true,
    )
    .await
    .unwrap();

    assert_eq!(plan.operations, 2);
}

#[tokio::test]
async fn preflight_rejects_source_directory_replacement_before_subtree_staging() {
    let source = entries(vec![directory("swap", 0o755)]);
    let destination = entries(vec![file("swap", 3, 1)]);
    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ControllerError::UnsupportedTypeTransition { .. }
    ));
}

#[tokio::test]
async fn preflight_rejects_non_empty_directory_replacement_without_delete() {
    let source = entries(vec![file("swap", 3, 1)]);
    let destination = entries(vec![directory("swap", 0o755), file("swap/child", 10, 1)]);
    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap_err();
    match err {
        ControllerError::NonEmptyDirectoryReplacementRequiresDelete {
            path,
            discarded_entries,
        } => {
            assert_eq!(path, RelativePath::new("swap").unwrap());
            assert_eq!(discarded_entries, 1);
        }
        other => panic!(
            "expected NonEmptyDirectoryReplacementRequiresDelete, got {:?}",
            other
        ),
    }
}

#[tokio::test]
async fn preflight_allows_empty_directory_replacement_without_delete() {
    let source = entries(vec![file("swap", 3, 1)]);
    let destination = entries(vec![directory("swap", 0o755)]);
    let plan = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap();
    assert_eq!(plan.operations, 1);
    assert!(!plan.file_page_compatible);
    assert!(plan.delete.is_none());
}

#[tokio::test]
async fn preflight_refuses_nonempty_replacement_even_with_delete() {
    let source = entries(vec![file("swap", 3, 1)]);
    let destination = entries(vec![
        directory("swap", 0o755),
        file("swap/first", 10, 1),
        file("swap/second", 20, 1),
    ]);
    let policy = DeletePolicy {
        limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
        force: false,
    };
    let error = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(policy),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ControllerError::NonEmptyDirectoryReplacementUnsupported {
            discarded_entries: 2,
            ..
        }
    ));
}

#[tokio::test]
async fn preflight_enforces_delete_threshold_for_directory_replacement_descendants() {
    let source = entries(vec![file("swap", 3, 1)]);
    let destination = entries(vec![
        directory("swap", 0o755),
        file("swap/first", 10, 1),
        file("swap/second", 20, 1),
    ]);
    let policy = DeletePolicy {
        limit: crate::engine::delete_plan::DeleteLimit::Count(1),
        force: false,
    };
    let err = preflight_sync(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(policy),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ControllerError::DeletePlan(DeletePlanError::CountExceeded {
            delete_candidates: 2,
            limit: 1,
        })
    ));
}

#[tokio::test]
async fn preflight_rejects_directory_replacement_with_protected_descendant() {
    let source = entries(vec![file("swap", 3, 1)]);
    let destination = entries(vec![
        directory("swap", 0o755),
        file("swap/protected", 10, 1),
    ]);
    let err = preflight_sync_scoped(
        source,
        destination,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
            force: false,
        }),
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
        |dest| dest.path.as_path() != std::path::Path::new("swap/protected"),
    )
    .await
    .unwrap_err();
    match err {
        ControllerError::CannotReplaceDirectoryWithProtectedDescendant { path, descendant } => {
            assert_eq!(path, RelativePath::new("swap").unwrap());
            assert_eq!(descendant, RelativePath::new("swap/protected").unwrap());
        }
        other => panic!(
            "expected CannotReplaceDirectoryWithProtectedDescendant, got {:?}",
            other
        ),
    }
}

#[tokio::test]
async fn preflight_reports_ambiguity_without_qualified_semantics() {
    let source = entries(vec![file("FILE.txt", 10, 1), file("file.txt", 10, 1)]);
    let destination = entries(vec![]);
    let policy = ComparisonPolicy::default();

    let err = preflight_sync(
        source,
        destination,
        policy,
        None,
        crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
        |_| true,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        ControllerError::Namespace(NamespacePreflightError::Ambiguity(_))
    ));
}
