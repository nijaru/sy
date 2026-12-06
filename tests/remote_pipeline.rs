//! Real agent pipes with propagation latency, bounded independently in each direction.
#![cfg(unix)]

use std::{
    num::NonZeroUsize,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use sy::endpoint::{execution::EndpointPair, source_root::SourceRoot};
use sy::engine::{
    controller::{preflight_sync, SyncController},
    executor::SyncExecutor,
    namespace::{NamespacePreflight, ScannedParents},
    planner::ComparisonPolicy,
    scan::{EntryMetadataRequest, ScanRequest},
    scheduler::{ResourceBudget, Scheduler},
};
use sy::remote::{router::RouterConfig, runtime::ClientRemoteSession};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[path = "remote_pipeline/parent_batch.rs"]
mod parent_batch;

// Two owned tasks model propagation, not bandwidth: read batches get arrival
// timestamps immediately and may be in flight together. Queue and RAM are fixed.
fn delayed_pipe<R, W>(mut read: R, mut write: W, delay: Duration) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let reader = tokio::spawn(async move {
            loop {
                let mut bytes = vec![0; 64 * 1024];
                let count = read.read(&mut bytes).await.unwrap();
                if count == 0 {
                    break;
                }
                bytes.truncate(count);
                if tx
                    .send((tokio::time::Instant::now() + delay, bytes))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        while let Some((arrives, bytes)) = rx.recv().await {
            tokio::time::sleep_until(arrives).await;
            write.write_all(&bytes).await.unwrap();
            write.flush().await.unwrap();
        }
        write.shutdown().await.unwrap();
        reader.await.unwrap();
    })
}

const FILES: u64 = 96;
const RTT: Duration = Duration::from_millis(20);

async fn copy_tree(source: &Path, destination: &Path, pull: bool, window: usize) -> Duration {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (client, proxy) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(client);
    let (proxy_read, proxy_write) = tokio::io::split(proxy);
    let outbound = delayed_pipe(proxy_read, child.stdin.take().unwrap(), RTT / 2);
    let inbound = delayed_pipe(child.stdout.take().unwrap(), proxy_write, RTT / 2);
    let query = if pull {
        sy::remote::operand::SessionQuery::Source {
            path: source,
            contents: true,
            intent: Default::default(),
        }
    } else {
        sy::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: destination,
            source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        }
    };
    let mut session = ClientRemoteSession::connect(reader, writer, query, RouterConfig::default())
        .await
        .unwrap();
    let remote = session.request_handle();
    let request = ScanRequest {
        metadata: EntryMetadataRequest {
            unix_mode: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let scheduler = Scheduler::new(ResourceBudget::remote(window as u32)).unwrap();
    let (executor, entries, namespace, old, parents) = if pull {
        let mut executor = SyncExecutor::new(
            EndpointPair::Pull {
                source: remote.clone(),
                destination: destination.to_path_buf().into(),
            },
            scheduler,
        );
        let (namespace, old) = executor.destination_entries(request).await.unwrap();
        (
            executor,
            remote.scan(request).await.unwrap(),
            namespace,
            old,
            ScannedParents::default(),
        )
    } else {
        let root = SourceRoot::open(source.to_path_buf()).await.unwrap();
        let entries = root.entries(request);
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        let mut parents = ScannedParents::new(namespace.as_ref());
        let old = remote
            .scan_observed(request, None, |entry| parents.observe(&entry.path))
            .await
            .unwrap();
        (
            SyncExecutor::new(
                EndpointPair::Push {
                    source: root,
                    destination: remote,
                },
                scheduler,
            ),
            entries,
            namespace,
            old,
            parents,
        )
    };
    let plan = preflight_sync(
        entries,
        old,
        ComparisonPolicy {
            preserve_permissions: true,
            preserve_times: true,
            ..Default::default()
        },
        None,
        NamespacePreflight::new(namespace.as_ref()).with_scanned_parents(parents),
        |_| true,
    )
    .await
    .unwrap();
    let start = Instant::now();
    let summary = SyncController::new(executor, NonZeroUsize::new(window).unwrap())
        .execute(plan)
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(summary.files_transferred, FILES);
    assert_eq!(summary.files_created, FILES);
    assert_eq!(summary.files_updated, 0);
    assert_eq!(summary.literal_bytes, FILES * 1024);
    assert_eq!(summary.reused_bytes, 0);
    assert_eq!(summary.dirs_created, 6);
    assert_eq!(summary.finalized_metadata, 6);
    session.finish().await.unwrap();
    assert!(child.wait().await.unwrap().success());
    outbound.await.unwrap();
    inbound.await.unwrap();
    elapsed
}

#[tokio::test]
async fn small_tree_push_and_pull_pipeline_over_delayed_process_pipes() {
    tokio::time::timeout(Duration::from_secs(30), async {
        for pull in [false, true] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            for dir in ["a", "a/child", "b", "b/child", "c", "c/child"] {
                std::fs::create_dir_all(source.path().join(dir)).unwrap();
                for file in 0..16 {
                    std::fs::write(source.path().join(dir).join(format!("f{file}")), vec![file as u8; 1024]).unwrap();
                }
            }
            let window = sy::engine::scheduler::remote_window(10, true);
            let baseline = tempfile::tempdir().unwrap();
            let narrow = copy_tree(source.path(), baseline.path(), pull, 2).await;
            let elapsed = copy_tree(source.path(), destination.path(), pull, window).await;
            assert!(elapsed < narrow / 2, "window {window} took {elapsed:?}; window 2 took {narrow:?}");
            let sequential = RTT * (2 * FILES as u32);
            eprintln!("{}: {FILES} files, 20 ms RTT, execution {elapsed:?}, window 2 {narrow:?}, sequential two-RTT floor {sequential:?}", if pull { "pull" } else { "push" });
            assert!(elapsed < sequential / 2, "small tree exceeded half the sequential two-RTT floor: {elapsed:?}");
            for dir in ["a", "a/child", "b", "b/child", "c", "c/child"] {
                assert_eq!(std::fs::metadata(source.path().join(dir)).unwrap().modified().unwrap(), std::fs::metadata(destination.path().join(dir)).unwrap().modified().unwrap());
                for file in 0..16 {
                    assert_eq!(std::fs::read(destination.path().join(dir).join(format!("f{file}"))).unwrap(), vec![file as u8; 1024]);
                }
            }
        }
    }).await.expect("delayed process-pipe synchronization stalled");
}

#[tokio::test]
async fn pipelined_invalid_digest_or_destination_never_publishes_over_process_pipes() {
    use bytes::Bytes;
    use futures::TryStreamExt;
    use sy::protocol::{Frame, FrameFlags, FrameKind, WireFileBasis, WireFileBegin, WireFileEnd};
    for changed_destination in [false, true] {
        let destination = tempfile::tempdir().unwrap();
        let target = destination.path().join("file");
        std::fs::write(&target, b"OLD").unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg("__serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let session = ClientRemoteSession::connect(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let old = session
            .scan(ScanRequest::default())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .pop()
            .unwrap();
        let begin = WireFileBegin::delta(
            sy::remote::path::encode_relative_path(Path::new("file")).unwrap(),
            3,
            WireFileBasis::new(old.size, *old.identity.unwrap().as_bytes()),
        );
        if changed_destination {
            std::fs::write(&target, b"FOREIGN").unwrap();
        }
        let sender = session.sender();
        let mut inbox = sender.open_stream().unwrap();
        let stream = inbox.stream_id();
        // Queue publish without waiting for any server response, including on
        // malformed input. A queued publication cannot bypass verification.
        for (kind, flags, payload) in [
            (
                FrameKind::FileBegin,
                FrameFlags::empty(),
                begin.encode().unwrap(),
            ),
            (
                FrameKind::Data,
                FrameFlags::empty(),
                Bytes::from_static(b"NEW"),
            ),
            (
                FrameKind::FileEnd,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                WireFileEnd::new(
                    3,
                    if changed_destination {
                        *blake3::hash(b"NEW").as_bytes()
                    } else {
                        [0; 32]
                    },
                )
                .encode()
                .unwrap(),
            ),
            (FrameKind::FilePublish, FrameFlags::empty(), Bytes::new()),
        ] {
            sender
                .send(Frame::new(kind, flags, stream, payload).unwrap())
                .await
                .unwrap();
        }
        let response = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
            .await
            .unwrap();
        assert!(
            !matches!(response, Ok(Some(ref frame)) if matches!(frame.frame().kind(), FrameKind::FileReady | FrameKind::Ack))
        );
        drop(inbox);
        drop(sender);
        drop(session);
        assert!(!tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            if changed_destination {
                b"FOREIGN".as_slice()
            } else {
                b"OLD".as_slice()
            }
        );
        assert_eq!(
            std::fs::read_dir(destination.path()).unwrap().count(),
            1,
            "failed stage leaked"
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pull_respelling_rechecks_the_source_before_rename_or_deletion() {
    use std::fs;
    use sy::engine::delete_plan::{DeleteLimit, DeletePolicy};

    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let input = source.path().join("file");
    let old = destination.path().join("FILE");
    let stale = destination.path().join("stale");
    fs::write(&input, b"original").unwrap();
    fs::write(&old, b"original").unwrap();
    if !destination.path().join("file").exists() {
        eprintln!("fixture volume is case-sensitive");
        return;
    }
    let time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    filetime::set_file_mtime(&input, time).unwrap();
    filetime::set_file_mtime(&old, time).unwrap();
    fs::write(&stale, b"not removed after source failure").unwrap();

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let session = ClientRemoteSession::connect(
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        sy::remote::operand::SessionQuery::Source {
            path: source.path(),
            contents: true,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let remote = session.request_handle();
    let mut executor = SyncExecutor::new(
        EndpointPair::Pull {
            source: remote.clone(),
            destination: destination.path().to_path_buf().into(),
        },
        Scheduler::new(ResourceBudget::remote(1)).unwrap(),
    );
    let (namespace, old_entries) = executor
        .destination_entries(ScanRequest::default())
        .await
        .unwrap();
    let plan = preflight_sync(
        remote.scan(ScanRequest::default()).await.unwrap(),
        old_entries,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Count(1),
            force: false,
        }),
        NamespacePreflight::new(namespace.as_ref()).with_tree_spelling(true),
        |_| true,
    )
    .await
    .unwrap();

    // Same size and restored mtime; the original scanned identity is required.
    let replacement = source.path().join("replacement");
    fs::write(&replacement, b"new data").unwrap();
    filetime::set_file_mtime(&replacement, time).unwrap();
    fs::rename(&replacement, &input).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
    )
    .await
    .expect("pull did not finish after SOURCE capture failed");
    let error = result.unwrap_err().to_string();
    assert!(error.contains("revalidate the source"), "{error}");
    drop(session);
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("failed agent did not exit")
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Source changed during transfer: file"),
        "{stderr}"
    );
    let names = fs::read_dir(destination.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names, ["FILE".into(), "stale".into()].into_iter().collect());
    assert_eq!(fs::read(old).unwrap(), b"original");
    assert_eq!(
        fs::read(stale).unwrap(),
        b"not removed after source failure"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn lost_push_respelling_ack_reports_uncertainty_and_defers_deletion() {
    use std::{fs, os::unix::fs::MetadataExt};
    use sy::engine::delete_plan::{DeleteLimit, DeletePolicy};
    use sy::protocol::{read_frame, write_frame, FrameKind};

    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let old = destination.path().join("FILE");
    let desired = destination.path().join("file");
    let stale = destination.path().join("stale");
    let time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    for path in [&source.path().join("file"), &old] {
        fs::write(path, b"same bytes").unwrap();
        filetime::set_file_mtime(path, time).unwrap();
    }
    if !desired.exists() {
        eprintln!("fixture volume is case-sensitive");
        return;
    }
    let inode = fs::metadata(&old).unwrap().ino();
    fs::write(&stale, b"delete only after confirmation").unwrap();

    for lose_ack in [true, false] {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg("__serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (mut proxy, reader) = tokio::io::duplex(64 * 1024);
        let relay = tokio::spawn(async move {
            if lose_ack {
                loop {
                    let frame = read_frame(&mut stdout).await.unwrap();
                    // WireMutationResult::Respelled is the only response we lose.
                    if frame.kind() == FrameKind::Ack && frame.payload().as_ref() == [5] {
                        proxy.shutdown().await.unwrap();
                        return;
                    }
                    write_frame(&mut proxy, &frame).await.unwrap();
                }
            }
            tokio::io::copy(&mut stdout, &mut proxy).await.unwrap();
        });
        let mut session = ClientRemoteSession::connect(
            reader,
            child.stdin.take().unwrap(),
            sy::remote::operand::SessionQuery::Destination {
                path: destination.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                assume_exclusive_destination: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let remote = session.request_handle();
        let root = SourceRoot::open(source.path().to_path_buf()).await.unwrap();
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        let request = ScanRequest::default();
        let plan = preflight_sync(
            root.entries(request),
            remote.scan(request).await.unwrap(),
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Count(1),
                force: false,
            }),
            NamespacePreflight::new(namespace.as_ref()).with_tree_spelling(true),
            |_| true,
        )
        .await
        .unwrap();
        let executor = SyncExecutor::new(
            EndpointPair::Push {
                source: root,
                destination: remote,
            },
            Scheduler::new(ResourceBudget::remote(1)).unwrap(),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .expect("push did not complete after spelling change");
        let shutdown = session.shutdown().await;
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        relay.await.unwrap();
        if lose_ack {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("spelling change 'FILE' -> 'file' may have committed"),
                "{error}"
            );
        } else {
            result.unwrap();
            shutdown.unwrap();
            assert!(status.success());
        }
        assert!(fs::read_dir(destination.path())
            .unwrap()
            .any(|entry| entry.unwrap().file_name() == "file"));
        assert_eq!(fs::metadata(&desired).unwrap().ino(), inode);
        assert_eq!(stale.exists(), lose_ack);
        assert_eq!(fs::read(source.path().join("file")).unwrap(), b"same bytes");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn push_respelling_rechecks_files_and_parent_spelling_before_rename_or_deletion() {
    use std::fs;
    use sy::engine::delete_plan::{DeleteLimit, DeletePolicy};

    enum Change {
        SourceFile,
        DestinationFile,
        ParentSpelling,
    }
    for change in [
        Change::SourceFile,
        Change::DestinationFile,
        Change::ParentSpelling,
    ] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let parent = destination.path().join("parent");
        fs::create_dir(&parent).unwrap();
        fs::create_dir(source.path().join("parent")).unwrap();
        let input = source.path().join("parent/file");
        let old = parent.join("FILE");
        let stale = destination.path().join("stale");
        let time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        for path in [&input, &old] {
            fs::write(path, b"original").unwrap();
            filetime::set_file_mtime(path, time).unwrap();
        }
        if !parent.join("file").exists() {
            eprintln!("fixture volume is case-sensitive");
            return;
        }
        fs::write(&stale, b"pending deletion").unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg("__serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut session = ClientRemoteSession::connect(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            sy::remote::operand::SessionQuery::Destination {
                path: destination.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                assume_exclusive_destination: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let remote = session.request_handle();
        let root = SourceRoot::open(source.path().to_path_buf()).await.unwrap();
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        assert!(namespace.checks_tree_spelling());
        let request = ScanRequest::default();
        let plan = preflight_sync(
            root.entries(request),
            remote.scan(request).await.unwrap(),
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Count(1),
                force: false,
            }),
            NamespacePreflight::new(namespace.as_ref()).with_tree_spelling(true),
            |_| true,
        )
        .await
        .unwrap();

        let literal_parent = match change {
            Change::SourceFile | Change::DestinationFile => {
                // Replace the observed inode without changing size or mtime.
                let changed = if matches!(change, Change::SourceFile) {
                    &input
                } else {
                    &old
                };
                let replacement = changed.with_file_name("replacement");
                fs::write(&replacement, b"new data").unwrap();
                filetime::set_file_mtime(&replacement, time).unwrap();
                fs::rename(&replacement, changed).unwrap();
                "parent"
            }
            Change::ParentSpelling => {
                fs::rename(&parent, destination.path().join("PARENT")).unwrap();
                "PARENT"
            }
        };
        let executor = SyncExecutor::new(
            EndpointPair::Push {
                source: root,
                destination: remote,
            },
            Scheduler::new(ResourceBudget::remote(1)).unwrap(),
        );
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .expect("push did not finish after a stale observation")
        .unwrap_err();
        let detail = error.to_string();
        assert!(
            detail.contains(if matches!(change, Change::SourceFile) {
                "original source binding changed"
            } else {
                "destination entry changed"
            }),
            "{detail}"
        );
        let _ = session.shutdown().await;
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("agent did not exit")
            .unwrap();
        if !matches!(change, Change::SourceFile) {
            assert!(
                !output.status.success(),
                "agent accepted a stale destination"
            );
        }
        let names = fs::read_dir(destination.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            names,
            [literal_parent.into(), "stale".into()]
                .into_iter()
                .collect()
        );
        let mut names = fs::read_dir(&parent).unwrap();
        assert_eq!(names.next().unwrap().unwrap().file_name(), "FILE");
        assert!(names.next().is_none());
        assert_eq!(
            fs::read(old).unwrap(),
            if matches!(change, Change::DestinationFile) {
                b"new data"
            } else {
                b"original"
            }
        );
        assert_eq!(fs::read(stale).unwrap(), b"pending deletion");
    }
}

#[tokio::test]
async fn changed_small_source_is_refused_before_publication_over_process_pipes() {
    use futures::TryStreamExt;
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("file"), b"NEW").unwrap();
    std::fs::write(destination.path().join("file"), b"OLD").unwrap();
    let root = SourceRoot::open(source.path().to_path_buf()).await.unwrap();
    let entry = root
        .entries(ScanRequest::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut session = ClientRemoteSession::connect(
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
        sy::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: destination.path(),
            source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let old = session
        .scan(ScanRequest::default())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .pop()
        .unwrap();
    std::fs::write(source.path().join("file"), b"CHANGED").unwrap();
    let result = session
        .transfer_file(
            root,
            entry,
            sy::remote::transfer::TransferDestination::whole(
                old.path,
                sy::protocol::WireFileBasis::new(old.size, *old.identity.unwrap().as_bytes()),
            ),
        )
        .await;
    assert!(result.is_err());
    session.finish().await.unwrap();
    assert!(child.wait().await.unwrap().success());
    assert_eq!(
        std::fs::read(destination.path().join("file")).unwrap(),
        b"OLD"
    );
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
}
