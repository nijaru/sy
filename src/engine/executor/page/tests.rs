use super::*;
use crate::engine::controller::{preflight_sync, SyncController};
use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
use crate::remote::runtime::ClientRemoteSession;
use std::num::NonZeroUsize;
use std::time::Duration;

async fn setup(
    reader: impl tokio::io::AsyncRead + Send + Unpin + 'static,
    writer: impl tokio::io::AsyncWrite + Send + Unpin + 'static,
    source: &tempfile::TempDir,
    destination: &tempfile::TempDir,
    directory_pages: bool,
) -> (
    ClientRemoteSession,
    SyncExecutor,
    crate::engine::controller::SyncPlan,
) {
    let client = ClientRemoteSession::connect(
        reader,
        writer,
        crate::remote::operand::SessionQuery::Source {
            path: source.path(),
            contents: true,
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();
    let mut executor = SyncExecutor::new(
        EndpointPair::Pull {
            source: client.request_handle(),
            destination: destination.path().to_owned().into(),
        },
        Scheduler::new(Default::default()).unwrap(),
    );
    let request = ScanRequest {
        metadata: EntryMetadataRequest {
            identity: true,
            unix_mode: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (namespace, old) = executor.destination_entries(request).await.unwrap();
    let entries = client.request_handle().scan(request).await.unwrap();
    let plan = preflight_sync(
        entries,
        old,
        crate::engine::planner::ComparisonPolicy {
            preserve_times: true,
            preserve_permissions: true,
            ..Default::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
        |_| false,
    )
    .await
    .unwrap();

    (
        client,
        executor.with_fetch_pages(plan.planned_file_updates() > 0, directory_pages),
        plan,
    )
}

#[tokio::test]
async fn directory_pages_recapture_after_children_and_stop_at_late_arrivals() {
    use crate::protocol::{read_frame_or_eof, write_frame, FrameKind, ReadFrame};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    for race in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for n in 0..35 {
            let path = source.path().join(format!("d{n:02}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("child"), [n]).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        let (reader, tx) = tokio::io::duplex(4096);
        let (mut rx, writer) = tokio::io::duplex(4096);
        let (mut forward, input) = tokio::io::duplex(4096);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            input,
            tx,
            Default::default(),
        ));
        let original = source.path().join("d01");
        let published = destination.path().join("d01/child");
        let relay = tokio::spawn(async move {
            let mut phases = Vec::new();
            while let ReadFrame::Frame(frame) = read_frame_or_eof(&mut rx).await.unwrap() {
                match frame.kind() {
                    FrameKind::FetchDirectoryPage => {
                        if phases.contains(&FrameKind::FetchPage) {
                            assert!(published.exists());
                        }
                        phases.push(frame.kind());
                    }
                    FrameKind::FetchPage => {
                        // Preparation has finished. A timestamp copied from either
                        // scan or the first directory page would now be stale.
                        filetime::set_file_mtime(
                            &original,
                            filetime::FileTime::from_unix_time(123456, 0),
                        )
                        .unwrap();
                        phases.push(frame.kind());
                    }
                    _ => (),
                }
                if write_frame(&mut forward, &frame).await.is_err() {
                    break;
                }
            }
            phases
        });
        let (mut client, executor, plan) = setup(reader, writer, &source, &destination, true).await;
        assert!(!plan.supports_file_pages(false));
        assert!(plan.supports_file_pages(true));
        let late = destination.path().join("d03");
        if race {
            std::fs::write(&late, b"late").unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .unwrap();
        if race {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("d03") && error.contains("3 confirmed"),
                "{error}"
            );
            assert_eq!(std::fs::read(late).unwrap(), b"late");
            assert!(!destination.path().join("d04").exists());
            assert!(!destination.path().join("d01/child").exists());
            let _ = client.shutdown().await;
        } else {
            let summary = result.unwrap();
            assert_eq!(
                (
                    summary.dirs_created,
                    summary.files_transferred,
                    summary.finalized_metadata
                ),
                (35, 35, 35)
            );
            let metadata = std::fs::metadata(destination.path().join("d01")).unwrap();
            assert_eq!(metadata.mtime(), 123456);
            assert_eq!(metadata.mode() & 0o777, 0o750);
            client.finish().await.unwrap();
        }
        drop(client);
        let phases = relay.await.unwrap();
        let joined = server.await.unwrap();
        if !race {
            joined.unwrap();
            use FrameKind::{FetchDirectoryPage as D, FetchPage as F};
            assert_eq!(phases, [D, D, F, F, D, D]);
        }
    }
}

#[tokio::test]
async fn nested_finalize_pages_recapture_siblings_before_their_parent() {
    use crate::protocol::{read_frame_or_eof, write_frame, FrameKind, ReadFrame};
    use std::os::unix::fs::MetadataExt;
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    for race in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for n in 0..35 {
            let path = format!("parent/d{n:02}");
            for (root, bytes) in [(&source, "updated"), (&destination, "old")] {
                let dir = root.path().join(&path);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("file"), bytes).unwrap();
            }
        }
        let (reader, tx) = tokio::io::duplex(4096);
        let (mut rx, writer) = tokio::io::duplex(4096);
        let (mut forward, input) = tokio::io::duplex(4096);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            input,
            tx,
            Default::default(),
        ));
        let original = source.path().join("parent/d34");
        let parent = destination.path().join("parent");
        let relay = tokio::spawn(async move {
            let mut files = false;
            let mut phases = Vec::new();
            while let ReadFrame::Frame(frame) = read_frame_or_eof(&mut rx).await.unwrap() {
                match frame.kind() {
                    FrameKind::FetchPage => {
                        files = true;
                        filetime::set_file_mtime(
                            &original,
                            filetime::FileTime::from_unix_time(123456, 0),
                        )
                        .unwrap();
                    }
                    FrameKind::FetchDirectoryPage => {
                        assert!(files);
                        assert_eq!(std::fs::read(parent.join("d34/file")).unwrap(), b"updated");
                        if race && phases.is_empty() {
                            std::fs::rename(parent.join("d32"), parent.join("moved")).unwrap();
                            std::fs::create_dir(parent.join("d32")).unwrap();
                        }
                        phases.push(frame.kind());
                    }
                    FrameKind::Metadata if files => {
                        assert_eq!(
                            std::fs::metadata(parent.join("d34")).unwrap().mtime(),
                            123456
                        );
                        phases.push(frame.kind());
                    }
                    _ => (),
                }
                if write_frame(&mut forward, &frame).await.is_err() {
                    break;
                }
            }
            phases
        });
        let (mut client, executor, plan) =
            setup(reader, writer, &source, &destination, false).await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .unwrap();
        if race {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("d32") && error.contains("2 confirmed"),
                "{error}"
            );
            let _ = client.shutdown().await;
        } else {
            assert_eq!(result.unwrap().finalized_metadata, 36);
            client.finish().await.unwrap();
        }
        drop(client);
        let phases = relay.await.unwrap();
        let joined = server.await.unwrap();
        use FrameKind::{FetchDirectoryPage as D, Metadata as M};
        if race {
            assert_eq!(phases, [D]);
        } else {
            joined.unwrap();
            assert_eq!(phases, [D, D, M]);
        }
    }
}

#[tokio::test]
async fn nested_updates_page_files_between_ordered_directory_phases() {
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join("a/b/c")).unwrap();
    std::fs::create_dir_all(destination.path().join("a/b")).unwrap();
    for path in ["a/b/update", "a/b/sibling"] {
        std::fs::write(destination.path().join(path), b"old").unwrap();
        std::fs::write(source.path().join(path), path.as_bytes()).unwrap();
    }
    std::fs::write(source.path().join("a/b/c/create"), b"created").unwrap();
    let (client, server) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        reader,
        writer,
        Default::default(),
    ));
    let (reader, writer) = tokio::io::split(client);
    let (mut client, executor, plan) = setup(reader, writer, &source, &destination, false).await;
    assert!(executor.directory_page_size().is_none());
    assert!(executor.file_page_size().is_some());
    let summary = SyncController::new(executor, NonZeroUsize::new(4).unwrap())
        .execute(plan)
        .await
        .unwrap();
    assert_eq!(summary.files_updated, 2);
    assert_eq!(summary.files_transferred, 3);
    client.finish().await.unwrap();
    server.await.unwrap().unwrap();
    for path in ["a/b/update", "a/b/sibling", "a/b/c/create"] {
        assert_eq!(
            std::fs::read(destination.path().join(path)).unwrap(),
            std::fs::read(source.path().join(path)).unwrap()
        );
    }
    for path in ["a", "a/b", "a/b/c"] {
        let modified = |root: &tempfile::TempDir| {
            std::fs::metadata(root.path().join(path))
                .unwrap()
                .modified()
                .unwrap()
        };
        assert_eq!(modified(&destination), modified(&source));
    }
}

#[tokio::test]
async fn fetch_page_checks_both_creates_and_updates_in_a_short_tail() {
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    for (update, race) in [(false, false), (false, true), (true, false), (true, true)] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for n in 0..35 {
            std::fs::write(source.path().join(format!("f{n:02}")), vec![n; 16384]).unwrap();
        }
        let late = destination.path().join("f33");
        if update {
            std::fs::write(&late, b"old").unwrap();
        }
        // A response is much larger than this pipe. Neither a short final page
        // nor a blocked writer may require another request to make progress.
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            reader,
            writer,
            Default::default(),
        ));
        let (reader, writer) = tokio::io::split(client);
        let (mut client, executor, plan) = setup(reader, writer, &source, &destination, true).await;
        assert!(plan.supports_file_pages(false));
        if race {
            let replacement = destination.path().join("replacement");
            std::fs::write(&replacement, b"late").unwrap();
            std::fs::rename(replacement, &late).unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .unwrap();
        if race {
            assert!(result.is_err());
            assert_eq!(std::fs::read(&late).unwrap(), b"late");
            assert!(!destination.path().join("f34").exists());
            let _ = client.shutdown().await;
        } else {
            let summary = result.unwrap();
            assert_eq!(summary.files_updated, u64::from(update));
            assert_eq!(summary.files_transferred, 35);
            assert_eq!(summary.literal_bytes, 35 * 16384);
            client.finish().await.unwrap();
        }
        drop(client);
        let joined = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        if !race {
            joined.unwrap();
        }
        assert_eq!(
            std::fs::read_dir(destination.path()).unwrap().count(),
            if race { 34 } else { 35 }
        );
        for n in 0..if race { 33 } else { 35 } {
            assert_eq!(
                std::fs::read(destination.path().join(format!("f{n:02}"))).unwrap(),
                vec![n; 16384]
            );
        }
    }
}
