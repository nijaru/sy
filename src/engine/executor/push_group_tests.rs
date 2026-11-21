use super::*;
use crate::endpoint::{destination::Destination, source::Source};
use crate::engine::controller::{preflight_sync, SyncController, SyncPlan};
use crate::engine::domain::Timestamp;
use crate::engine::planner::ComparisonPolicy;
use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
use crate::engine::scheduler::ResourceBudget;
use crate::remote::runtime::ClientRemoteSession;
use crate::remote::runtime::{ClientRemoteHandle, RemoteSessionError};
use std::num::NonZeroUsize;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

async fn session(
    root: &Path,
) -> (
    ClientRemoteSession,
    tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    session_config(root, Default::default()).await
}

async fn session_config(
    root: &Path,
    config: crate::remote::router::RouterConfig,
) -> (
    ClientRemoteSession,
    tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
    let (cr, cw) = tokio::io::split(client);
    let client = ClientRemoteSession::connect(
        cr,
        cw,
        crate::remote::operand::SessionQuery::Destination {
            path: root,
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        config,
    )
    .await
    .unwrap();
    (client, server)
}

async fn plan(
    root: &crate::endpoint::source_root::SourceRoot,
    remote: &ClientRemoteHandle,
    permissions: bool,
) -> SyncPlan {
    let request = ScanRequest {
        metadata: EntryMetadataRequest {
            unix_mode: true,
            hardlink_group: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let namespace = remote.begin_namespace_qualification().await.unwrap();
    let mut plan = preflight_sync(
        root.entries(request),
        remote.scan(request).await.unwrap(),
        ComparisonPolicy {
            preserve_permissions: permissions,
            ..Default::default()
        },
        None,
        crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
        |_| true,
    )
    .await
    .unwrap();
    plan.seal_hardlink_membership().await.unwrap();
    plan
}

fn executor(
    root: crate::endpoint::source_root::SourceRoot,
    remote: ClientRemoteHandle,
    remove: bool,
    xattrs: bool,
) -> SyncExecutor {
    SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Push {
            source: root,
            destination: remote,
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    )
    .with_hardlinks(true)
    .with_remove_source_files(remove)
    .unwrap()
    .with_xattrs(xattrs)
}

async fn close(
    client: ClientRemoteSession,
    server: tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    drop(client);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    if let Err(error) = result {
        assert!(
            matches!(&error, crate::remote::serve::ServeError::Session(RemoteSessionError::Router(error)) if matches!(error.as_ref(), crate::remote::router::RouterError::TransportEof)),
            "{error:?}"
        );
    }
}

fn source_group(root: &Path) {
    std::fs::write(root.join("a"), b"SOURCE").unwrap();
    std::fs::set_permissions(root.join("a"), std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
}
fn quick_old(source: &Path, destination: &Path) {
    std::fs::write(destination, b"OLDOLD").unwrap();
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o600)).unwrap();
    let time = filetime::FileTime::from_last_modification_time(&std::fs::metadata(source).unwrap());
    filetime::set_file_mtime(destination, time).unwrap();
}

fn observation(path: &Path) -> (u64, u64, u32, i64, i64, u64, u64, i64, i64) {
    let stat = std::fs::metadata(path).unwrap();
    (
        stat.dev(),
        stat.ino(),
        stat.mode(),
        stat.ctime(),
        stat.ctime_nsec(),
        stat.nlink(),
        stat.len(),
        stat.mtime(),
        stat.mtime_nsec(),
    )
}

#[tokio::test]
async fn rebuilt_group_captures_actual_source_metadata_and_preserves_delta_with_one_stream() {
    use crate::engine::domain::Timestamp;
    for (large, backup) in [(false, false), (false, true), (true, false), (true, true)] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let mut bytes = vec![b'x'; if large { 11 * 1024 * 1024 } else { 6 }];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::try_from(i % 251).unwrap();
        }
        std::fs::write(source.path().join("a"), &bytes).unwrap();
        std::fs::set_permissions(
            source.path().join("a"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        filetime::set_file_mtime(
            source.path().join("a"),
            filetime::FileTime::from_unix_time(1_600_000_000, 123),
        )
        .unwrap();
        std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
        let mut old = bytes.clone();
        old[0] ^= 1;
        std::fs::write(destination.path().join("a"), &old).unwrap();
        std::fs::set_permissions(
            destination.path().join("a"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let before = observation(&source.path().join("a"));
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session_config(
            destination.path(),
            crate::remote::router::RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            },
        )
        .await;
        let remote = client.request_handle();
        let request = ScanRequest {
            metadata: EntryMetadataRequest {
                unix_mode: true,
                hardlink_group: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let entries = root.entries(request).filter_map(|entry| {
            futures::future::ready(Some(entry.map(|mut entry| {
                if entry.is_file() {
                    entry.unix_mode = Some(0o777);
                    entry.modified = Timestamp::new(1, 0).unwrap();
                }
                entry
            })))
        });
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        let mut plan = preflight_sync(
            entries,
            remote.scan(request).await.unwrap(),
            ComparisonPolicy {
                preserve_permissions: true,
                preserve_times: true,
                ..Default::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
            |_| true,
        )
        .await
        .unwrap();
        plan.seal_hardlink_membership().await.unwrap();
        let executor = executor(root, remote, false, false).with_backup(backup.then(|| {
            crate::engine::backup::FileBackup::connected(
                crate::engine::backup::BackupPolicy::in_root(None, "~".into()),
            )
        }));
        let summary = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            SyncController::new(executor, NonZeroUsize::new(1).unwrap()).execute(plan),
        )
        .await
        .unwrap()
        .unwrap();
        for name in ["a", "b"] {
            let path = destination.path().join(name);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let observed = observation(&path);
            assert_eq!(observed.2 & 0o7777, 0o750);
            assert_eq!((observed.7, observed.8), (1_600_000_000, 123));
        }
        let a = observation(&destination.path().join("a"));
        let b = observation(&destination.path().join("b"));
        assert_eq!((a.0, a.1, a.5), (b.0, b.1, 2));
        assert_ne!((a.0, a.1), (before.0, before.1));
        assert_eq!(summary.files_transferred, 1);
        if large {
            assert!(summary.reused_bytes > 0, "real PUSH group delta was lost");
        }
        if backup {
            assert_eq!(std::fs::read(destination.path().join("a~")).unwrap(), old);
        }
        assert_eq!(
            std::fs::read_dir(destination.path()).unwrap().count(),
            if backup { 3 } else { 2 }
        );
        assert_eq!(observation(&source.path().join("a")), before);
        assert_eq!(std::fs::read(source.path().join("a")).unwrap(), bytes);
        close(client, server).await;
    }
}

#[tokio::test]
async fn rebuilt_group_can_replace_a_symlink_representative_without_touching_its_referent() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    source_group(source.path());
    let referent = outside.path().join("referent");
    std::fs::write(&referent, b"KEEP REFERENT").unwrap();
    let before = observation(&referent);
    std::os::unix::fs::symlink(&referent, destination.path().join("a")).unwrap();
    let source_before = observation(&source.path().join("a"));
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session_config(
        destination.path(),
        crate::remote::router::RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        },
    )
    .await;
    let remote = client.request_handle();
    let plan = plan(&root, &remote, true).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        SyncController::new(
            executor(root, remote, false, false),
            NonZeroUsize::new(1).unwrap(),
        )
        .execute(plan),
    )
    .await
    .unwrap();
    // Join the genuine handler before asserting, including a refused adoption.
    drop(client);
    let served = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok(), "{result:?}; server: {served:?}");
    served.unwrap();
    let a = observation(&destination.path().join("a"));
    let b = observation(&destination.path().join("b"));
    assert_eq!((a.0, a.1, a.5), (b.0, b.1, 2));
    for name in ["a", "b"] {
        assert!(std::fs::symlink_metadata(destination.path().join(name))
            .unwrap()
            .is_file());
        assert_eq!(
            std::fs::read(destination.path().join(name)).unwrap(),
            b"SOURCE"
        );
    }
    assert_eq!(observation(&source.path().join("a")), source_before);
    assert_eq!(std::fs::read(&referent).unwrap(), b"KEEP REFERENT");
    assert_eq!(observation(&referent), before);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn all_group_backups_finish_before_unreadable_main_source_capture() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    source_group(source.path());
    std::fs::set_permissions(
        source.path().join("a"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    for (name, bytes) in [("a", b"OLD-a"), ("b", b"OLD-b")] {
        std::fs::write(destination.path().join(name), bytes).unwrap();
    }
    let before = observation(&source.path().join("a"));
    assert_eq!(
        std::fs::File::open(source.path().join("a"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session_config(
        destination.path(),
        crate::remote::router::RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        },
    )
    .await;
    let remote = client.request_handle();
    let plan = plan(&root, &remote, false).await;
    let executor = executor(root, remote, false, false).with_backup(Some(
        crate::engine::backup::FileBackup::connected(crate::engine::backup::BackupPolicy::in_root(
            None,
            "~".into(),
        )),
    ));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        SyncController::new(executor, NonZeroUsize::new(1).unwrap()).execute(plan),
    )
    .await
    .unwrap()
    .unwrap_err();
    let mut cause: &(dyn std::error::Error + 'static) = &error;
    let mut permission = false;
    loop {
        permission |= cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        permission |= matches!(cause.downcast_ref::<crate::remote::transfer::RemoteTransferError>(),
            Some(crate::remote::transfer::RemoteTransferError::RootedFs(crate::rooted_fs::RootedFsError::Io(error)))
                if error.kind() == std::io::ErrorKind::PermissionDenied);
        match cause.source() {
            Some(next) => cause = next,
            None => break,
        }
    }
    assert!(permission, "{error:?}");
    for (name, bytes) in [("a", b"OLD-a"), ("b", b"OLD-b")] {
        assert_eq!(std::fs::read(destination.path().join(name)).unwrap(), bytes);
        assert_eq!(
            std::fs::read(destination.path().join(format!("{name}~"))).unwrap(),
            bytes
        );
    }
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 4);
    assert_eq!(observation(&source.path().join("a")), before);
    close(client, server).await;
}

#[tokio::test]
async fn unreadable_source_group_is_observation_only_unless_data_is_required() {
    for requirement in ["basic", "xattrs", "removal", "bytes", "setter"] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for (root, bytes) in [(source.path(), b"SOURCE"), (destination.path(), b"OLDOLD")] {
            std::fs::write(root.join("a"), bytes).unwrap();
            std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
            filetime::set_file_mtime(
                root.join("a"),
                filetime::FileTime::from_unix_time(1_600_000_000, 123),
            )
            .unwrap();
            std::fs::set_permissions(root.join("a"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
        }
        if requirement == "setter" {
            std::fs::set_permissions(
                destination.path().join("a"),
                std::fs::Permissions::from_mode(0o200),
            )
            .unwrap();
        }
        if requirement == "bytes" {
            // Topology repair must consume SOURCE even for quick-equal files.
            std::fs::remove_file(destination.path().join("b")).unwrap();
        }
        assert_eq!(
            std::fs::File::open(source.path().join("a"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let paths = [
            source.path().join("a"),
            source.path().join("b"),
            destination.path().join("a"),
        ];
        let before = paths.each_ref().map(|path| observation(path));
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session(destination.path()).await;
        let selected = plan(&root, &client.request_handle(), true).await;
        let result = SyncController::new(
            executor(
                root,
                client.request_handle(),
                requirement == "removal",
                requirement == "xattrs",
            ),
            NonZeroUsize::new(1).unwrap(),
        )
        .execute(selected)
        .await;
        if requirement == "basic" {
            close(client, server).await;
        } else {
            assert!(result.is_err(), "{requirement} must retain mandatory reads");
            drop(client);
            let served = tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap();
            // A local SOURCE-open failure may precede every remote request.
            // The peer then has no failed handler and can close successfully.
            if requirement == "setter" {
                assert!(
                    matches!(&served, Err(crate::remote::serve::ServeError::Request(message)) if message.contains("Permission denied")),
                    "{served:?}"
                );
            }
            if let Err(error) = served {
                assert!(
                    matches!(
                        error,
                        crate::remote::serve::ServeError::Request(_)
                            | crate::remote::serve::ServeError::Session(_)
                    ),
                    "{error:?}"
                );
            }
        }
        if requirement == "basic" {
            let summary = result.unwrap();
            assert_eq!(summary.main_operations, 0);
            assert_eq!(summary.files_skipped, 2);
            assert_eq!(summary.literal_bytes, 0);
            assert_eq!(observation(&destination.path().join("b")), before[2]);
        } else {
            let error = result.unwrap_err();
            if requirement != "setter" {
                assert!(
                    error.to_string().contains("Permission denied"),
                    "{requirement}: {error:?}"
                );
            }
        }
        assert_eq!(paths.each_ref().map(|path| observation(path)), before);
    }
}

#[tokio::test]
async fn rebuilt_group_uses_new_file_metadata_independent_of_scheduled_member() {
    for (missing, preserve) in [("a", false), ("b", false), ("b", true)] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        source_group(source.path());
        let existing = if missing == "a" { "b" } else { "a" };
        quick_old(
            &source.path().join(existing),
            &destination.path().join(existing),
        );
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session(destination.path()).await;
        let selected = plan(&root, &client.request_handle(), preserve).await;
        let result = SyncController::new(
            executor(root, client.request_handle(), false, false),
            NonZeroUsize::new(2).unwrap(),
        )
        .execute(selected)
        .await;
        close(client, server).await;
        let summary = result.unwrap();
        assert_eq!(summary.literal_bytes, 6);
        assert_eq!(summary.files_transferred, 1);
        assert_eq!(summary.delta_files, 0);
        assert_eq!(summary.reused_bytes, 0);
        let a = std::fs::metadata(destination.path().join("a")).unwrap();
        let b = std::fs::metadata(destination.path().join("b")).unwrap();
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.mode() & 0o777, 0o640);
        assert_eq!(
            std::fs::read(destination.path().join("a")).unwrap(),
            b"SOURCE"
        );
        assert_eq!(std::fs::read(source.path().join("a")).unwrap(), b"SOURCE");
    }
}

#[tokio::test]
async fn grouped_delta_uses_observed_old_basis_and_reports_only_physical_population() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let old = vec![b'x'; 128 * 1024];
    let mut wanted = old.clone();
    wanted.extend_from_slice(b"changed tail");
    std::fs::write(source.path().join("a"), &wanted).unwrap();
    std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
    std::fs::write(destination.path().join("a"), &old).unwrap();
    std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session(destination.path()).await;
    let selected = plan(&root, &client.request_handle(), false).await;
    let result = SyncController::new(
        executor(root, client.request_handle(), true, false).with_delta_min_size(1),
        NonZeroUsize::new(2).unwrap(),
    )
    .execute(selected)
    .await;
    close(client, server).await;
    let summary = result.unwrap();
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(summary.delta_files, 1);
    assert_eq!(
        summary.literal_bytes + summary.reused_bytes,
        wanted.len() as u64
    );
    assert!(summary.reused_bytes > 0);
    for name in ["a", "b"] {
        assert_eq!(
            std::fs::read(destination.path().join(name)).unwrap(),
            wanted
        );
        assert!(!source.path().join(name).exists());
    }
}

#[tokio::test]
async fn retained_group_uses_closed_actual_metadata_and_finishes_all_backups_with_one_stream() {
    for backup in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        source_group(source.path());
        std::fs::set_permissions(
            source.path().join("a"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        let wanted_time = filetime::FileTime::from_unix_time(1_600_000_000, 123);
        filetime::set_file_mtime(source.path().join("a"), wanted_time).unwrap();
        quick_old(&source.path().join("a"), &destination.path().join("a"));
        filetime::set_file_mtime(
            destination.path().join("a"),
            filetime::FileTime::from_unix_time(99, 456),
        )
        .unwrap();
        std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
        std::fs::hard_link(destination.path().join("a"), outside.path().join("alias")).unwrap();
        xattr::set(
            destination.path().join("a"),
            "user.sy-retained",
            b"OLD-only",
        )
        .unwrap();
        let before = observation(&source.path().join("a"));
        let old = observation(&outside.path().join("alias"));
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session_config(
            destination.path(),
            crate::remote::router::RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            },
        )
        .await;
        let remote = client.request_handle();
        let request = ScanRequest {
            metadata: EntryMetadataRequest {
                unix_mode: true,
                hardlink_group: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let entries = root.entries(request).filter_map(|entry| {
            std::future::ready(Some(entry.map(|mut entry| {
                if entry.is_file() {
                    entry.unix_mode = Some(0o777);
                    entry.modified = Timestamp::new(1, 0).unwrap();
                }
                entry
            })))
        });
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        let mut selected = preflight_sync(
            entries,
            remote.scan(request).await.unwrap(),
            ComparisonPolicy {
                mode: crate::engine::planner::ComparisonMode::SizeOnly,
                preserve_permissions: true,
                preserve_times: true,
                ..Default::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
            |_| true,
        )
        .await
        .unwrap();
        selected.seal_hardlink_membership().await.unwrap();
        let mut executor = executor(root, remote, false, false);
        if backup {
            executor = executor.with_backup(Some(crate::engine::backup::FileBackup::connected(
                crate::engine::backup::BackupPolicy::in_root(None, "~".into()),
            )));
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            SyncController::new(executor, NonZeroUsize::new(2).unwrap()).execute(selected),
        )
        .await
        .unwrap();
        close(client, server).await;
        let summary = result.unwrap();
        assert_eq!((summary.literal_bytes, summary.reused_bytes), (0, 0));
        let a = std::fs::metadata(destination.path().join("a")).unwrap();
        assert_eq!(a.mode() & 0o7777, 0o750);
        assert_eq!((a.mtime(), a.mtime_nsec()), (1_600_000_000, 123));
        assert_eq!(
            a.ino(),
            std::fs::metadata(destination.path().join("b"))
                .unwrap()
                .ino()
        );
        assert_ne!(a.ino(), old.1);
        assert_eq!(a.nlink(), 2);
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"OLDOLD"
            );
            assert_eq!(
                xattr::get(destination.path().join(name), "user.sy-retained").unwrap(),
                Some(b"OLD-only".to_vec())
            );
            if backup {
                assert_eq!(
                    std::fs::read(destination.path().join(format!("{name}~"))).unwrap(),
                    b"OLDOLD"
                );
            }
        }
        assert_eq!(observation(&source.path().join("a")), before);
        assert_eq!(std::fs::read(source.path().join("a")).unwrap(), b"SOURCE");
        let alias = std::fs::metadata(outside.path().join("alias")).unwrap();
        assert_eq!(
            (alias.mode() & 0o7777, alias.mtime(), alias.mtime_nsec()),
            (0o600, 99, 456)
        );
        assert_eq!(
            std::fs::read(outside.path().join("alias")).unwrap(),
            b"OLDOLD"
        );
        assert_eq!(
            std::fs::read_dir(destination.path()).unwrap().count(),
            if backup { 4 } else { 2 }
        );
    }
}

#[tokio::test]
async fn prepared_retained_push_does_not_reopen_source_and_joins_abort_or_cancellation() {
    use crate::engine::hardlink_preflight::HardlinkCommitments;
    use crate::engine::hardlink_runtime::HardlinkGroupPlan;
    use crate::engine::plan_journal::PlanJournal;
    use futures::TryStreamExt;
    for completion in ["publish", "abort", "cancel"] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        source_group(source.path());
        quick_old(&source.path().join("a"), &destination.path().join("a"));
        std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
        xattr::set(source.path().join("a"), "user.sy-captured", b"captured").unwrap();
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session_config(
            destination.path(),
            crate::remote::router::RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            },
        )
        .await;
        let remote = client.request_handle();
        let namespace = remote.begin_namespace_qualification().await.unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let request = ScanRequest {
            metadata: EntryMetadataRequest {
                unix_mode: true,
                hardlink_group: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let entries = root.entries(request).try_collect::<Vec<_>>().await.unwrap();
        let old = remote
            .scan(request)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let mut journal = PlanJournal::new().await.unwrap();
        for entry in &entries {
            if entry.is_file() {
                journal
                    .append(&crate::engine::domain::SyncOp::Metadata {
                        source: entry.clone(),
                        destination: old
                            .iter()
                            .find(|old| old.path == entry.path)
                            .unwrap()
                            .clone(),
                    })
                    .await
                    .unwrap();
            }
        }
        let mut reader = journal.seal().await.unwrap();
        let mut builder = HardlinkCommitments::default();
        while let Some(record) = reader.next_record().await.unwrap() {
            builder.collect(record).await.unwrap();
        }
        let mut catalogue = builder.seal().await.unwrap();
        catalogue.revalidate(&reader).await.unwrap();
        let mut group = HardlinkGroupPlan::new(
            &catalogue,
            &reader,
            *entries
                .iter()
                .find(|entry| entry.is_file())
                .unwrap()
                .hardlink_group
                .unwrap()
                .as_bytes(),
        )
        .await
        .unwrap();
        let admission = Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        let prepared = crate::engine::group::prepare(
            Source::Native(&root),
            Destination::Connected(crate::endpoint::connected::ConnectedDestination {
                remote: &remote,
            }),
            &group,
            ExecutionPolicy {
                preserve_permissions: true,
                preserve_times: false,
            },
            FileOptions {
                run_admission: Arc::clone(&admission),
                capture: crate::endpoint::source_capture::CaptureRequest {
                    preservation: crate::endpoint::io::PreservationRequest {
                        xattrs: true,
                        acl: false,
                    },
                    flags: false,
                },
                verify: true,
                remove_source_files: false,
                follow_symlinks: false,
                hardlinks: true,
                delta_min_size: crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
                delta_limits: Default::default(),
                compression: None,
                rate_limiter: None,
            },
            None,
        )
        .await
        .unwrap();
        // Preparation has closed actual SOURCE metadata input; the owner is DEST-only.
        std::fs::write(
            source.path().join("b"),
            b"changed after the closed metadata capture",
        )
        .unwrap();
        std::fs::set_permissions(
            source.path().join("a"),
            std::fs::Permissions::from_mode(0o710),
        )
        .unwrap();
        xattr::set(source.path().join("a"), "user.sy-captured", b"later").unwrap();
        let source_after = observation(&source.path().join("a"));
        match completion {
            "publish" => {
                prepared.publish(&mut group, None).await.unwrap();
            }
            "abort" => prepared.abort().await.unwrap(),
            "cancel" => {
                admission.close();
                let error = prepared
                    .publish(&mut group, None)
                    .await
                    .err()
                    .expect("cancelled publication");
                assert!(!error.is_source_change());
                assert_eq!(
                    error.to_string(),
                    crate::rooted_fs::RootedFsError::CommitCancelled.to_string()
                );
            }
            _ => unreachable!(),
        }
        drop(remote);
        close(client, server).await;
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"OLDOLD"
            );
            assert_eq!(
                std::fs::metadata(destination.path().join(name))
                    .unwrap()
                    .mode()
                    & 0o7777,
                if completion == "publish" {
                    0o640
                } else {
                    0o600
                }
            );
            assert_eq!(
                xattr::get(destination.path().join(name), "user.sy-captured").unwrap(),
                (completion == "publish").then(|| b"captured".to_vec())
            );
        }
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
        assert_eq!(observation(&source.path().join("a")), source_after);
        assert_eq!(
            std::fs::read(source.path().join("b")).unwrap(),
            b"changed after the closed metadata capture"
        );
        assert_eq!(
            xattr::get(source.path().join("a"), "user.sy-captured").unwrap(),
            Some(b"later".to_vec())
        );
    }
}

#[tokio::test]
async fn fulfilled_unreadable_push_group_has_no_backups_stage_setters_or_payload_reads() {
    for backup in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        source_group(source.path());
        quick_old(&source.path().join("a"), &destination.path().join("a"));
        std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
        for path in [source.path().join("a"), destination.path().join("a")] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                std::fs::File::open(&path).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        let before = observation(&source.path().join("a"));
        let old = observation(&destination.path().join("a"));
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let (client, server) = session_config(
            destination.path(),
            crate::remote::router::RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            },
        )
        .await;
        let remote = client.request_handle();
        let selected = plan(&root, &remote, true).await;
        let executor = executor(root, remote, false, false).with_backup(backup.then(|| {
            crate::engine::backup::FileBackup::connected(
                crate::engine::backup::BackupPolicy::in_root(None, "~".into()),
            )
        }));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            SyncController::new(executor, NonZeroUsize::new(1).unwrap()).execute(selected),
        )
        .await
        .unwrap();
        close(client, server).await;
        assert_eq!(result.unwrap().main_operations, 0);
        assert_eq!(observation(&source.path().join("a")), before);
        assert_eq!(observation(&destination.path().join("a")), old);
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
    }
}

#[tokio::test]
async fn retained_unequal_old_bytes_isolate_metadata_from_outside_alias_and_keep_sources() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    source_group(source.path());
    quick_old(&source.path().join("a"), &destination.path().join("a"));
    std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
    // Outside the scanned root, but sharing the retained inode.
    let outside = tempfile::tempdir().unwrap();
    std::fs::hard_link(destination.path().join("a"), outside.path().join("alias")).unwrap();
    xattr::set(source.path().join("a"), "user.sy-push-group", b"wanted").unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let before = std::fs::metadata(source.path().join("a")).unwrap();
    let (client, server) = session(destination.path()).await;
    let selected = plan(&root, &client.request_handle(), false).await;
    let result = SyncController::new(
        executor(root, client.request_handle(), true, true),
        NonZeroUsize::new(2).unwrap(),
    )
    .execute(selected)
    .await;
    close(client, server).await;
    assert_eq!(result.unwrap().literal_bytes, 0);
    let a = std::fs::metadata(destination.path().join("a")).unwrap();
    assert_eq!(
        a.ino(),
        std::fs::metadata(destination.path().join("b"))
            .unwrap()
            .ino()
    );
    assert_ne!(
        a.ino(),
        std::fs::metadata(outside.path().join("alias"))
            .unwrap()
            .ino()
    );
    assert_eq!(
        std::fs::read(destination.path().join("a")).unwrap(),
        b"OLDOLD"
    );
    assert_eq!(
        xattr::get(destination.path().join("a"), "user.sy-push-group").unwrap(),
        Some(b"wanted".to_vec())
    );
    assert_eq!(
        xattr::get(outside.path().join("alias"), "user.sy-push-group").unwrap(),
        None
    );
    assert!(source.path().join("a").exists() && source.path().join("b").exists());
    let after = std::fs::metadata(source.path().join("a")).unwrap();
    assert_eq!(
        (before.ctime(), before.ctime_nsec()),
        (after.ctime(), after.ctime_nsec())
    );
}

#[tokio::test]
async fn fulfilled_coalesced_group_is_effect_free_despite_quick_unequal_source() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    source_group(source.path());
    quick_old(&source.path().join("a"), &destination.path().join("a"));
    std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
    let before = std::fs::metadata(destination.path().join("a")).unwrap();
    let source_before = std::fs::metadata(source.path().join("a")).unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session(destination.path()).await;
    let selected = plan(&root, &client.request_handle(), false).await;
    let result = SyncController::new(
        executor(root, client.request_handle(), true, false),
        NonZeroUsize::new(2).unwrap(),
    )
    .execute(selected)
    .await;
    close(client, server).await;
    let summary = result.unwrap();
    assert_eq!(summary.main_operations, 0);
    let after = std::fs::metadata(destination.path().join("a")).unwrap();
    assert_eq!(
        (before.ino(), before.ctime(), before.ctime_nsec()),
        (after.ino(), after.ctime(), after.ctime_nsec())
    );
    let source_after = std::fs::metadata(source.path().join("a")).unwrap();
    assert_eq!(
        (source_before.ctime(), source_before.ctime_nsec()),
        (source_after.ctime(), source_after.ctime_nsec())
    );
    assert!(source.path().join("b").exists());
}

#[tokio::test]
async fn exact_final_group_proof_authorizes_all_selected_source_unlinks() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    source_group(source.path());
    std::fs::hard_link(source.path().join("a"), outside.path().join("alias")).unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session(destination.path()).await;
    let selected = plan(&root, &client.request_handle(), false).await;
    let result = SyncController::new(
        executor(root, client.request_handle(), true, false),
        NonZeroUsize::new(2).unwrap(),
    )
    .execute(selected)
    .await;
    close(client, server).await;
    assert_eq!(result.unwrap().literal_bytes, 6);
    assert!(!source.path().join("a").exists() && !source.path().join("b").exists());
    assert_eq!(
        std::fs::read(outside.path().join("alias")).unwrap(),
        b"SOURCE"
    );
    assert_eq!(
        std::fs::metadata(outside.path().join("alias"))
            .unwrap()
            .nlink(),
        1
    );
    assert_eq!(
        std::fs::metadata(destination.path().join("a"))
            .unwrap()
            .ino(),
        std::fs::metadata(destination.path().join("b"))
            .unwrap()
            .ino()
    );
}

#[tokio::test]
async fn inode_only_noop_ack_cannot_authorize_unlinking_the_destination_binding() {
    let source = tempfile::tempdir().unwrap();
    source_group(source.path());
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let (client, server) = session(source.path()).await;
    let selected = plan(&root, &client.request_handle(), false).await;
    let result = SyncController::new(
        executor(root, client.request_handle(), true, false),
        NonZeroUsize::new(2).unwrap(),
    )
    .execute(selected)
    .await;
    close(client, server).await;
    assert_eq!(result.unwrap().main_operations, 0);
    for name in ["a", "b"] {
        assert_eq!(std::fs::read(source.path().join(name)).unwrap(), b"SOURCE");
    }
}

#[tokio::test]
async fn original_local_source_root_and_ancestor_names_cannot_be_adopted_after_scan() {
    for swap_root in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let source = parent.path().join("source");
        let destination = tempfile::tempdir().unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(source.join("dir")).unwrap();
        source_group(&source.join("dir"));
        let root = crate::endpoint::source_root::SourceRoot::open(source.clone())
            .await
            .unwrap();
        let (client, server) = session(destination.path()).await;
        let selected = plan(&root, &client.request_handle(), false).await;
        let original = if swap_root {
            source.clone()
        } else {
            source.join("dir")
        };
        let moved = parent.path().join("moved");
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        if swap_root {
            std::fs::create_dir(original.join("dir")).unwrap();
        }
        let replacement = if swap_root {
            original.join("dir")
        } else {
            original.clone()
        };
        source_group(&replacement);
        let result = SyncController::new(
            executor(root, client.request_handle(), true, false),
            NonZeroUsize::new(2).unwrap(),
        )
        .execute(selected)
        .await;
        close(client, server).await;
        assert!(
            result.is_err(),
            "replacement must not become original authority"
        );
        let old = if swap_root { moved.join("dir") } else { moved };
        assert_eq!(std::fs::read(old.join("a")).unwrap(), b"SOURCE");
        assert_eq!(std::fs::read(replacement.join("b")).unwrap(), b"SOURCE");
        assert!(!destination.path().join("dir/a").exists());
    }
}
