//! Whole-group contracts through the shared controller and real transport.
use super::*;
use crate::engine::controller::{preflight_sync, SyncController, SyncPlan};
#[cfg(target_os = "macos")]
use crate::engine::domain::EntryKind;
use crate::engine::planner::ComparisonPolicy;
use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
use crate::engine::scheduler::ResourceBudget;
use crate::remote::runtime::ClientRemoteSession;
use crate::remote::runtime::RemoteSessionError;
use std::num::NonZeroUsize;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

async fn setup(
    source: &Path,
    destination: &Path,
    policy: ComparisonPolicy,
    xattrs: bool,
) -> (
    SyncExecutor,
    SyncPlan,
    ClientRemoteSession,
    tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    setup_exports(source, destination, policy, xattrs, false).await
}

async fn setup_exports(
    source: &Path,
    destination: &Path,
    policy: ComparisonPolicy,
    xattrs: bool,
    poison: bool,
) -> (
    SyncExecutor,
    SyncPlan,
    ClientRemoteSession,
    tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    let config = crate::remote::router::RouterConfig {
        max_active_streams: 1,
        ..Default::default()
    };
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        reader, writer, config,
    ));
    let (reader, writer) = tokio::io::split(client);
    let client = ClientRemoteSession::connect(
        reader,
        writer,
        crate::remote::operand::SessionQuery::Source {
            path: source,
            contents: true,
            intent: Default::default(),
        },
        config,
    )
    .await
    .unwrap();
    // Only one live file is available: group execution must not nest permits
    // or leave ordinary workers running ahead of its prepared directories.
    let mut executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Pull {
            source: client.request_handle(),
            destination: (destination.to_path_buf()).into(),
        },
        Scheduler::new(ResourceBudget {
            active_files: 1,
            ..Default::default()
        })
        .unwrap(),
    )
    .with_hardlinks(true)
    .with_xattrs(xattrs);
    let request = ScanRequest {
        respect_gitignore: false,
        include_git_dir: true,
        metadata: EntryMetadataRequest {
            identity: true,
            unix_mode: true,
            hardlink_group: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (namespace, destination) = executor.destination_entries(request).await.unwrap();
    let source = client.request_handle().scan(request).await.unwrap();
    let source = source.filter_map(move |entry| {
        futures::future::ready(Some(entry.map(|mut entry| {
            if poison && entry.is_file() {
                entry.unix_mode = Some(0o777);
                entry.modified = crate::engine::domain::Timestamp::new(1, 0).unwrap();
            }
            entry
        })))
    });
    let mut plan = preflight_sync(
        source,
        destination,
        policy,
        None,
        crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
        |_| false,
    )
    .await
    .unwrap();
    plan.seal_hardlink_membership().await.unwrap();
    (executor, plan, client, server)
}

async fn close(
    client: ClientRemoteSession,
    server: tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
) {
    drop(client);
    let result = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    if let Err(error) = result {
        assert!(
            matches!(&error, crate::remote::serve::ServeError::Session(
            RemoteSessionError::Router(error)) if matches!(error.as_ref(), crate::remote::router::RouterError::TransportEof)),
            "{error:?}"
        );
    }
}

fn stamp(path: &Path, mode: u32) {
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1_600_000_000, 123)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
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
async fn retained_group_uses_actual_source_metadata_without_copying_source_payload() {
    for backup in [false, true] {
        retained_capture_case(false, backup).await;
    }
}

#[tokio::test]
async fn retained_group_actual_metadata_noop_needs_no_source_or_old_data() {
    for backup in [false, true] {
        retained_capture_case(true, backup).await;
    }
}

async fn retained_capture_case(no_op: bool, backup: bool) {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    for (root, payload) in [(source.path(), b"source"), (destination.path(), b"target")] {
        std::fs::write(root.join("a"), payload).unwrap();
        std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
    }
    std::fs::hard_link(destination.path().join("a"), outside.path().join("alias")).unwrap();
    xattr::set(
        destination.path().join("a"),
        "user.sy-retained",
        b"OLD metadata",
    )
    .unwrap();
    stamp(&source.path().join("a"), if no_op { 0o000 } else { 0o750 });
    stamp(
        &destination.path().join("a"),
        if no_op { 0o000 } else { 0o600 },
    );
    let source_before = observation(&source.path().join("a"));
    let old_before = observation(&destination.path().join("a"));
    if no_op {
        for root in [source.path(), destination.path()] {
            assert_eq!(
                std::fs::File::open(root.join("a")).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }
    let (executor, plan, client, server) = setup_exports(
        source.path(),
        destination.path(),
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::SizeOnly,
            preserve_permissions: true,
            preserve_times: true,
            ..Default::default()
        },
        false,
        true,
    )
    .await;
    let executor = executor.with_backup(
        backup.then(|| FileBackup::local(destination.path(), None, "~".into(), None).unwrap()),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        SyncController::new(executor, NonZeroUsize::new(1).unwrap()).execute(plan),
    )
    .await
    .unwrap();
    let summary = result.unwrap();
    close(client, server).await;
    assert_eq!(summary.files_transferred, 0);
    assert_eq!(summary.literal_bytes, 0);
    assert_eq!(summary.reused_bytes, 0);
    assert_eq!(observation(&source.path().join("a")), source_before);
    assert_eq!(observation(&source.path().join("b")), source_before);
    assert_eq!(
        std::fs::read_dir(destination.path()).unwrap().count(),
        if backup && !no_op { 4 } else { 2 }
    );
    if backup && !no_op {
        for name in ["a~", "b~"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"target"
            );
            assert_eq!(
                std::fs::metadata(destination.path().join(name))
                    .unwrap()
                    .mode()
                    & 0o7777,
                0o600
            );
        }
    }
    if no_op {
        assert_eq!(summary.main_operations, 0);
        // Poisoned discovery scheduled Metadata, not Unchanged; no setter ran.
        for path in [
            destination.path().join("a"),
            destination.path().join("b"),
            outside.path().join("alias"),
        ] {
            assert_eq!(
                observation(&path),
                old_before,
                "satisfied capture must not touch OLD"
            );
        }
    } else {
        for name in ["a", "b"] {
            let path = destination.path().join(name);
            let stat = std::fs::metadata(&path).unwrap();
            assert_eq!(
                stat.mode() & 0o7777,
                0o750,
                "SOURCE capture, not poisoned scan mode"
            );
            assert_eq!((stat.mtime(), stat.mtime_nsec()), (1_600_000_000, 123));
            assert_eq!(stat.nlink(), 2);
            assert_ne!(stat.ino(), old_before.1);
            assert_ne!(stat.ino(), source_before.1);
            assert_eq!(std::fs::read(&path).unwrap(), b"target");
            assert_eq!(
                xattr::get(&path, "user.sy-retained").unwrap(),
                Some(b"OLD metadata".to_vec())
            );
        }
        assert_eq!(
            std::fs::metadata(destination.path().join("a"))
                .unwrap()
                .ino(),
            std::fs::metadata(destination.path().join("b"))
                .unwrap()
                .ino()
        );
        let alias = std::fs::metadata(outside.path().join("alias")).unwrap();
        assert_eq!(alias.ino(), old_before.1);
        assert_eq!(alias.mode() & 0o7777, 0o600);
        assert_eq!(alias.nlink(), 1);
        assert_eq!(
            std::fs::read(outside.path().join("alias")).unwrap(),
            b"target"
        );
    }
}

#[tokio::test]
async fn rebuilt_group_captures_actual_metadata_and_keeps_real_pull_delta() {
    rebuilt_capture_case(false).await;
}

#[tokio::test]
async fn rebuilt_group_uses_real_pull_delta_at_the_controller_entry_point() {
    rebuilt_capture_case(true).await;
}

async fn rebuilt_capture_case(delta: bool) {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let size = if delta {
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE as usize + 1
    } else {
        64
    };
    let bytes = vec![b'n'; size];
    let mut old = bytes.clone();
    old[0] = b'o';
    std::fs::write(source.path().join("a"), &bytes).unwrap();
    std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
    stamp(&source.path().join("a"), 0o750);
    for name in ["a", "b"] {
        std::fs::write(destination.path().join(name), &old).unwrap();
        stamp(&destination.path().join(name), 0o600);
    }
    let before = observation(&source.path().join("a"));
    let (executor, plan, client, server) = setup_exports(
        source.path(),
        destination.path(),
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Always,
            preserve_times: true,
            ..Default::default()
        },
        false,
        true,
    )
    .await;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        SyncController::new(executor, NonZeroUsize::new(1).unwrap()).execute(plan),
    )
    .await
    .unwrap();
    close(client, server).await;
    let summary = result.unwrap();
    if delta {
        assert!(
            summary.reused_bytes > 0,
            "real group entry point must retain PULL delta"
        );
    }
    for name in ["a", "b"] {
        let path = destination.path().join(name);
        let stat = std::fs::metadata(&path).unwrap();
        assert_eq!(
            stat.mode() & 0o7777,
            0o750,
            "actual input, not exported scan mode"
        );
        assert_eq!((stat.mtime(), stat.mtime_nsec()), (1_600_000_000, 123));
        assert_eq!(stat.nlink(), 2);
        assert_ne!(stat.ino(), before.1);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    assert_eq!(
        std::fs::metadata(destination.path().join("a"))
            .unwrap()
            .ino(),
        std::fs::metadata(destination.path().join("b"))
            .unwrap()
            .ino()
    );
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(observation(&source.path().join("a")), before);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn group_backups_finish_before_unreadable_main_source_capture() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("a"), b"SOURCE").unwrap();
    std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
    stamp(&source.path().join("a"), 0);
    assert_eq!(
        std::fs::File::open(source.path().join("a"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    for (name, bytes) in [("a", b"OLD a"), ("b", b"OLD b")] {
        std::fs::write(destination.path().join(name), bytes).unwrap();
    }
    let before = observation(&source.path().join("a"));
    let (executor, plan, client, server) = setup(
        source.path(),
        destination.path(),
        ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Always,
            ..Default::default()
        },
        false,
    )
    .await;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        SyncController::new(
            executor.with_backup(Some(
                FileBackup::local(destination.path(), None, "~".into(), None).unwrap(),
            )),
            NonZeroUsize::new(1).unwrap(),
        )
        .execute(plan),
    )
    .await
    .unwrap();
    assert!(
        result.is_err(),
        "unreadable SOURCE must not be chmodded or silently replaced"
    );
    drop(client);
    assert!(tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    for (name, bytes) in [("a", b"OLD a"), ("b", b"OLD b")] {
        assert_eq!(std::fs::read(destination.path().join(name)).unwrap(), bytes);
        assert_eq!(
            std::fs::read(destination.path().join(format!("{name}~"))).unwrap(),
            bytes
        );
    }
    assert_eq!(observation(&source.path().join("a")), before);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 4);
}

#[tokio::test]
async fn unreadable_source_group_is_observation_only_unless_data_is_required() {
    for requirement in ["basic", "xattrs", "bytes", "setter"] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for (root, bytes) in [(source.path(), b"source"), (destination.path(), b"target")] {
            std::fs::write(root.join("a"), bytes).unwrap();
            std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
            stamp(&root.join("a"), 0);
        }
        if requirement == "setter" {
            std::fs::set_permissions(
                destination.path().join("a"),
                std::fs::Permissions::from_mode(0o200),
            )
            .unwrap();
        }
        if requirement == "bytes" {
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
        let (executor, plan, client, server) = setup(
            source.path(),
            destination.path(),
            ComparisonPolicy {
                preserve_permissions: true,
                preserve_times: true,
                ..Default::default()
            },
            requirement == "xattrs",
        )
        .await;
        let result = SyncController::new(executor, NonZeroUsize::new(1).unwrap())
            .execute(plan)
            .await;
        if requirement == "basic" || requirement == "setter" {
            // Closed SOURCE metadata remains completed when later native OLD
            // preparation fails; it no longer owns a group-completion lease.
            close(client, server).await;
        } else {
            assert!(result.is_err(), "{requirement} must retain mandatory reads");
            drop(client);
            let served = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            assert!(
                served.is_err(),
                "failed stream must not report session completion"
            );
        }
        if requirement == "basic" {
            let summary = result.unwrap();
            assert_eq!(summary.main_operations, 0);
            assert_eq!(summary.files_skipped, 2);
            assert_eq!(summary.literal_bytes, 0);
            assert_eq!(observation(&destination.path().join("b")), before[2]);
        } else {
            assert!(result.is_err(), "{requirement} must retain mandatory reads");
        }
        assert_eq!(paths.each_ref().map(|path| observation(path)), before);
    }
}

#[tokio::test]
async fn rebuilt_group_uses_new_file_metadata_and_canonical_bytes_across_parents() {
    for (first_exists, preserve_permissions) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("z")).unwrap();
        std::fs::write(source.path().join("a"), b"source").unwrap();
        std::fs::hard_link(source.path().join("a"), source.path().join("z/b")).unwrap();
        stamp(&source.path().join("a"), 0o640);
        std::fs::create_dir(destination.path().join("z")).unwrap();
        std::fs::write(destination.path().join("z/b"), b"target").unwrap();
        stamp(&destination.path().join("z/b"), 0o700);
        if first_exists {
            std::fs::write(destination.path().join("a"), b"target").unwrap();
            stamp(&destination.path().join("a"), 0o600);
            filetime::set_file_mtime(
                destination.path().join("a"),
                filetime::FileTime::from_unix_time(1_700_000_000, 456),
            )
            .unwrap();
        }
        // C/E and M/E topology repair both use canonical bytes and one
        // new-file metadata policy, not the first OLD member's defaults.
        let (executor, plan, client, server) = setup(
            source.path(),
            destination.path(),
            ComparisonPolicy {
                mode: crate::engine::planner::ComparisonMode::SizeOnly,
                preserve_permissions,
                ..Default::default()
            },
            false,
        )
        .await;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            SyncController::new(executor, NonZeroUsize::new(2).unwrap()).execute(plan),
        )
        .await
        .unwrap();
        close(client, server).await;
        let summary = result.unwrap();
        assert_eq!(summary.literal_bytes, 6);
        assert_eq!(summary.files_created, u64::from(!first_exists));
        assert_eq!(summary.files_updated, if first_exists { 2 } else { 1 });
        // The unchanged directory is still a semantic skip; repaired file
        // members are updates rather than quick-equal skips.
        assert_eq!(summary.files_skipped, 1);
        // Two namespace results, but only one populated creator and no delta
        // reconstruction: aliases must not invent transferred/reused bytes.
        assert_eq!(summary.files_transferred, 1);
        assert_eq!(summary.reused_bytes, 0);
        assert_eq!(summary.delta_files, 0);
        let a = std::fs::metadata(destination.path().join("a")).unwrap();
        let b = std::fs::metadata(destination.path().join("z/b")).unwrap();
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.mode() & 0o7777, 0o640);
        if first_exists {
            assert_ne!((a.mtime(), a.mtime_nsec()), (1_700_000_000, 456));
        }
        assert_eq!(a.nlink(), 2);
        for name in ["a", "z/b"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"source"
            );
        }
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
        assert_eq!(
            std::fs::read_dir(destination.path().join("z"))
                .unwrap()
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn retained_bytes_isolate_outside_alias_then_matching_group_is_effect_free() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("a"), b"source").unwrap();
    std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
    stamp(&source.path().join("a"), 0o640);
    std::fs::write(destination.path().join("a"), b"target").unwrap();
    std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
    std::fs::hard_link(destination.path().join("a"), outside.path().join("alias")).unwrap();
    stamp(&destination.path().join("a"), 0o600);
    xattr::set(destination.path().join("a"), "user.sy-retained", b"old-md").unwrap();
    let old_inode = std::fs::metadata(outside.path().join("alias"))
        .unwrap()
        .ino();
    for repeat in [false, true] {
        let before = observation(&destination.path().join("a"));
        let (executor, plan, client, server) = setup(
            source.path(),
            destination.path(),
            ComparisonPolicy {
                preserve_permissions: true,
                ..Default::default()
            },
            false,
        )
        .await;
        let result = SyncController::new(executor, NonZeroUsize::new(2).unwrap())
            .execute(plan)
            .await;
        close(client, server).await;
        let summary = result.unwrap();
        assert_eq!(summary.literal_bytes, 0);
        assert_eq!(summary.files_transferred, 0);
        let a = std::fs::metadata(destination.path().join("a")).unwrap();
        assert_eq!(
            a.ino(),
            std::fs::metadata(destination.path().join("b"))
                .unwrap()
                .ino()
        );
        assert_ne!(a.ino(), old_inode);
        assert_eq!(a.mode() & 0o7777, 0o640);
        assert_eq!(a.mtime(), 1_600_000_000);
        assert_eq!(a.mtime_nsec(), 123);
        assert_eq!(a.nlink(), 2);
        assert_eq!(
            xattr::get(destination.path().join("a"), "user.sy-retained").unwrap(),
            Some(b"old-md".to_vec())
        );
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"target"
            );
        }
        let alias = std::fs::metadata(outside.path().join("alias")).unwrap();
        assert_eq!(alias.ino(), old_inode);
        assert_eq!(alias.mode() & 0o7777, 0o600);
        assert_eq!(
            std::fs::read(outside.path().join("alias")).unwrap(),
            b"target"
        );
        if repeat {
            assert_eq!(
                observation(&destination.path().join("a")),
                before,
                "no-op changed ctime/inode/link count"
            );
            assert_eq!(summary.main_operations, 0);
            assert_eq!(summary.files_skipped, 2);
        }
    }

    // Default policy retains OLD mode/time. Matching basic preservation needs
    // only original SOURCE/TARGET observations, not readable data descriptors.
    stamp(&source.path().join("a"), 0o600);
    stamp(&destination.path().join("a"), 0o000);
    assert_eq!(
        std::fs::File::open(destination.path().join("a"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied,
        "fixture must expose the early OLD data open"
    );
    let paths = [
        source.path().join("a"),
        source.path().join("b"),
        destination.path().join("a"),
        destination.path().join("b"),
        outside.path().join("alias"),
    ];
    let before = paths.each_ref().map(|path| observation(path));
    let (executor, plan, client, server) =
        setup(source.path(), destination.path(), Default::default(), false).await;
    let result = SyncController::new(executor, NonZeroUsize::new(1).unwrap())
        .execute(plan)
        .await;
    let summary = result.unwrap();
    close(client, server).await;
    assert_eq!(summary.main_operations, 0);
    assert_eq!(summary.files_skipped, 2);
    assert_eq!(summary.files_transferred, 0);
    assert_eq!(summary.literal_bytes, 0);
    assert_eq!(summary.reused_bytes, 0);
    assert_eq!(paths.each_ref().map(|path| observation(path)), before);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn requested_xattrs_override_retained_metadata_without_refetching_bytes() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    for (root, payload) in [(source.path(), b"source"), (destination.path(), b"target")] {
        std::fs::write(root.join("a"), payload).unwrap();
        std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
        stamp(&root.join("a"), 0o640);
    }
    xattr::set(source.path().join("a"), "user.sy-pull", b"source-md").unwrap();
    // Native oversized defaults must not enter the bounded SOURCE metadata
    // path when the captured SOURCE set will replace them completely.
    let old_metadata = if cfg!(target_os = "macos") {
        vec![b'x'; crate::protocol::MAX_XATTR_TOTAL_BYTES + 1]
    } else {
        b"old-md".to_vec()
    };
    xattr::set(destination.path().join("a"), "user.sy-pull", &old_metadata).unwrap();
    for repeat in [false, true] {
        let before = observation(&destination.path().join("a"));
        let (executor, plan, client, server) =
            setup(source.path(), destination.path(), Default::default(), true).await;
        let result = SyncController::new(executor, NonZeroUsize::new(1).unwrap())
            .execute(plan)
            .await;
        close(client, server).await;
        let summary = result.unwrap();
        assert_eq!(summary.literal_bytes, 0);
        assert_eq!(
            std::fs::read(destination.path().join("a")).unwrap(),
            b"target"
        );
        assert_eq!(
            xattr::get(destination.path().join("b"), "user.sy-pull").unwrap(),
            Some(b"source-md".to_vec())
        );
        if repeat {
            assert_eq!(observation(&destination.path().join("a")), before);
        }
    }
}

#[tokio::test]
async fn source_edit_after_closed_capture_does_not_veto_group_publication() {
    for (retained, late) in [(false, false), (false, true), (true, false), (true, true)] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("a"), b"source").unwrap();
        std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
        stamp(&source.path().join("a"), 0o640);
        let expected: &[u8] = if retained { b"target" } else { b"source" };
        if retained {
            std::fs::write(destination.path().join("a"), b"target").unwrap();
            std::fs::hard_link(destination.path().join("a"), destination.path().join("b")).unwrap();
            stamp(&destination.path().join("a"), 0o600);
        } else {
            std::fs::write(destination.path().join("b"), b"old").unwrap();
        }
        let (executor, plan, client, server) = setup(
            source.path(),
            destination.path(),
            ComparisonPolicy {
                preserve_permissions: true,
                ..Default::default()
            },
            false,
        )
        .await;
        let rooted = executor
            .endpoints
            .native_destination()
            .unwrap()
            .rooted()
            .await
            .unwrap()
            .clone();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        // Both gates are after the ordinary input has closed. A later edit
        // belongs to a subsequent run, not to this creator's publication.
        rooted.pause_mutation_at(
            if late { 3 } else { 0 },
            crate::rooted_fs::PublicationPause {
                point: crate::rooted_fs::PublicationPausePoint::AfterAdmission,
                reached: reached_tx,
                resume: resume_rx,
            },
        );
        let worker = tokio::spawn(async move {
            SyncController::new(executor, NonZeroUsize::new(1).unwrap())
                .execute(plan)
                .await
        });
        let reached = tokio::time::timeout(Duration::from_secs(5), reached_rx).await;
        let changed = std::fs::write(source.path().join("b"), b"changed");
        let source_after = observation(&source.path().join("a"));
        let _ = resume_tx.send(());
        let result = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        close(client, server).await;
        assert!(matches!(reached, Ok(Ok(()))));
        changed.unwrap();
        let summary = result.unwrap();
        assert_eq!(summary.files_transferred, u64::from(!retained));
        assert_eq!(summary.literal_bytes, if retained { 0 } else { 6 });
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                expected
            );
            assert_eq!(
                std::fs::metadata(destination.path().join(name))
                    .unwrap()
                    .mode()
                    & 0o7777,
                0o640
            );
        }
        let a = std::fs::metadata(destination.path().join("a")).unwrap();
        let b = std::fs::metadata(destination.path().join("b")).unwrap();
        assert_eq!((a.ino(), a.nlink()), (b.ino(), 2));
        assert_eq!(std::fs::read(source.path().join("a")).unwrap(), b"changed");
        assert_eq!(observation(&source.path().join("a")), source_after);
    }
}

#[cfg(feature = "acl")]
#[tokio::test]
async fn closed_source_acl_is_applied_to_the_common_staged_inode() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let source_file = source.path().join("a");
    std::fs::write(&source_file, b"source").unwrap();
    // SAFETY: getuid has no pointer arguments or caller preconditions.
    let uid = unsafe { libc::getuid() };
    let mut acl = exacl::getfacl(&source_file, None).unwrap();
    acl.push(exacl::AclEntry::allow_user(
        &uid.to_string(),
        exacl::Perm::READ,
        exacl::Flag::empty(),
    ));
    exacl::setfacl(&[&source_file], &acl, None).unwrap();
    std::fs::hard_link(&source_file, source.path().join("b")).unwrap();
    let expected = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
    let (executor, plan, client, server) =
        setup(source.path(), destination.path(), Default::default(), false).await;
    let result = SyncController::new(executor.with_acls(true), NonZeroUsize::new(1).unwrap())
        .execute(plan)
        .await;
    close(client, server).await;
    result.unwrap();
    let first = std::fs::metadata(destination.path().join("a")).unwrap();
    let second = std::fs::metadata(destination.path().join("b")).unwrap();
    assert_eq!(first.ino(), second.ino());
    assert_eq!(first.nlink(), 2);
    let actual =
        exacl::to_string(&exacl::getfacl(destination.path().join("b"), None).unwrap()).unwrap();
    assert_eq!(actual, expected);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn requested_native_flags_finish_on_the_common_inode_after_anchor_retirement() {
    use std::os::macos::fs::MetadataExt;
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("a"), b"source").unwrap();
    stamp(&source.path().join("a"), 0o640);
    let rooted = crate::rooted_fs::RootedFs::open(source.path().to_path_buf())
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || {
        rooted.write_bsd_flags_blocking(
            &RelativePath::new("a").unwrap(),
            EntryKind::File,
            libc::UF_NODUMP,
        )
    })
    .await
    .unwrap()
    .unwrap();
    std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
    let (executor, plan, client, server) =
        setup(source.path(), destination.path(), Default::default(), false).await;
    let result = SyncController::new(executor.with_bsd_flags(true), NonZeroUsize::new(1).unwrap())
        .execute(plan)
        .await;
    close(client, server).await;
    result.unwrap();
    let a = std::fs::metadata(destination.path().join("a")).unwrap();
    let b = std::fs::metadata(destination.path().join("b")).unwrap();
    assert_eq!(a.ino(), b.ino());
    assert_eq!(a.nlink(), 2);
    assert_eq!(a.st_flags(), libc::UF_NODUMP);
    assert_eq!(b.st_flags(), libc::UF_NODUMP);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 2);
}
