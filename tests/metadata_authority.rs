#![cfg(unix)]

use futures::TryStreamExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use sy::endpoint::local_entry_scan::local_entry_stream;
use sy::engine::action::{Action, WorkLocation};
use sy::engine::controller::SyncPlanExecutor;
use sy::engine::domain::{Entry, SyncOp};
use sy::engine::executor::SyncExecutor;
use sy::engine::finalize_journal::FinalizeMetadata;
use sy::engine::planner::{
    plan_entry, ComparisonMode, ComparisonPolicy, ExecutionPolicy, PlanDecision,
};
use sy::engine::scan::ScanRequest;
use sy::engine::scheduler::{ResourceBudget, Scheduler};
use sy::protocol::Operation;
use sy::remote::router::RouterConfig;
use sy::remote::runtime::ClientRemoteSession;

#[derive(Clone, Copy, Debug)]
enum Direction {
    Local,
    Push,
    Pull,
}

#[derive(Clone, Copy, Debug)]
enum Substitution {
    None,
    File,
    LeafSymlink,
    AncestorSymlink,
    AncestorDirectory,
    SourceMetadata,
}

fn metadata(path: &Path) -> (u32, i64, i64) {
    let meta = std::fs::metadata(path).unwrap();
    (meta.mode() & 0o7777, meta.mtime(), meta.mtime_nsec())
}

fn seed(path: &Path, mode: u32, seconds: i64) {
    std::fs::write(path, b"unchanged bytes").unwrap();
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(seconds, 123)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn file_entry(stream: sy::engine::reconcile::EntryStream) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(Entry::is_file)
        .expect("fixture file missing")
}

fn substitute(root: &Path, outside: &Path, race: Substitution) {
    match race {
        Substitution::None | Substitution::SourceMetadata => {}
        Substitution::File => {
            // Keep the scanned inode alive to rule out inode-number reuse.
            std::fs::rename(root.join("dir/file"), root.join("held-file")).unwrap();
            seed(&root.join("dir/file"), 0o644, 1_650_000_000);
        }
        Substitution::LeafSymlink => {
            std::fs::rename(root.join("dir/file"), root.join("held-file")).unwrap();
            std::os::unix::fs::symlink(outside.join("file"), root.join("dir/file")).unwrap();
        }
        Substitution::AncestorSymlink => {
            std::fs::rename(root.join("dir"), root.join("held-dir")).unwrap();
            std::os::unix::fs::symlink(outside, root.join("dir")).unwrap();
        }
        Substitution::AncestorDirectory => {
            std::fs::rename(root.join("dir"), root.join("held-dir")).unwrap();
            std::fs::create_dir(root.join("dir")).unwrap();
            seed(&root.join("dir/file"), 0o644, 1_650_000_000);
        }
    }
}

/// Exercise actual lowerers/executors and the v3 server, not mocked chmod.
/// Same-kind substitutions catch dropped destination tokens; symlink ancestors
/// catch path-based setters even when the leaf itself is still a regular file.
#[test]
fn cross_platform_symlink_modes_are_ignored_without_losing_timestamp_preservation() {
    use sy::engine::domain::{EntryIdentity, RelativePath, Timestamp};

    let path = RelativePath::new("link").unwrap();
    let mut source = Entry::symlink(path.clone(), "target".into(), Timestamp::UNIX_EPOCH);
    let mut destination = source.clone();
    // The Mac source and Linux destination can report different link modes
    // even immediately after a successful creation. Neither mode is writable.
    source.unix_mode = Some(0o755);
    destination.unix_mode = Some(0o777);
    destination.identity = Some(EntryIdentity::from_bytes([1; 32]));
    let comparison = ComparisonPolicy {
        preserve_permissions: true,
        preserve_times: true,
        ..ComparisonPolicy::default()
    };
    assert!(matches!(
        plan_entry(
            source.clone(),
            Some(destination.clone()),
            path.clone(),
            comparison
        ),
        PlanDecision::Ready(SyncOp::Unchanged { .. })
    ));
    source.modified = Timestamp::new(2, 0).unwrap();
    let PlanDecision::Ready(operation @ SyncOp::Metadata { .. }) =
        plan_entry(source, Some(destination), path, comparison)
    else {
        panic!("timestamp drift must still request metadata preservation");
    };
    let policy = ExecutionPolicy {
        preserve_permissions: true,
        preserve_times: true,
    };
    assert!(matches!(
        WorkLocation::Native.lower(operation, policy, false).unwrap().unwrap().into_action(),
        Action::ApplyMetadata { source, policy: actual, .. } if source.is_symlink() && actual == policy
    ));
}

#[tokio::test]
async fn file_preparation_resolves_source_metadata_from_capture_not_scan_values() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for update in [false, true] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            // Updates exercise both connected delta directions, not just whole fetch.
            let size = if update {
                sy::engine::file::DEFAULT_DELTA_MIN_SIZE as usize + 1
            } else {
                64
            };
            let bytes = vec![b's'; size];
            let source_file = source.path().join("file");
            std::fs::write(&source_file, &bytes).unwrap();
            std::fs::set_permissions(&source_file, std::fs::Permissions::from_mode(0o640)).unwrap();
            filetime::set_file_mtime(
                &source_file,
                filetime::FileTime::from_unix_time(1_600_000_000, 123),
            )
            .unwrap();
            let original = metadata(&source_file);
            let mut request = ScanRequest::default();
            request.metadata.unix_mode = true;
            let old = if update {
                let mut old_bytes = bytes.clone();
                old_bytes[0] = b'o';
                std::fs::write(destination.path().join("file"), old_bytes).unwrap();
                Some(
                    file_entry(local_entry_stream(
                        destination.path().to_path_buf(),
                        request,
                    ))
                    .await,
                )
            } else {
                None
            };
            let authority =
                sy::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
                    .await
                    .unwrap();
            let observed = file_entry(authority.entries(request)).await;
            let work = |mut entry: Entry, location: WorkLocation| {
                // Keep the genuine candidate identity and size, but poison the
                // exported discovery scalars. They must not become setter values.
                entry.unix_mode = Some(0o777);
                entry.modified = sy::engine::domain::Timestamp::new(1, 0).unwrap();
                let op = match &old {
                    Some(destination) => SyncOp::Update {
                        source: entry,
                        destination: destination.clone(),
                    },
                    None => SyncOp::Create {
                        destination_path: entry.path.clone(),
                        source: entry,
                    },
                };
                location
                    .lower(
                        op,
                        ExecutionPolicy {
                            preserve_permissions: true,
                            preserve_times: true,
                        },
                        false,
                    )
                    .unwrap()
                    .unwrap()
            };
            let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
            let result = match direction {
                Direction::Local => SyncExecutor::new(
                    sy::endpoint::execution::EndpointPair::Local {
                        source: authority,
                        destination: (sy::endpoint::local::LocalEndpoint::new(
                            destination.path().to_path_buf(),
                        ))
                        .into(),
                    },
                    scheduler,
                )
                .execute(work(observed, WorkLocation::Native))
                .await
                .unwrap(),
                Direction::Push | Direction::Pull => {
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client_io);
                    let (sr, sw) = tokio::io::split(server_io);
                    let server = tokio::spawn(sy::remote::serve::serve_transport(
                        sr,
                        sw,
                        RouterConfig::default(),
                    ));
                    let (operation, root) = match direction {
                        Direction::Push => (Operation::Push, destination.path()),
                        Direction::Pull => (Operation::Pull, source.path()),
                        _ => unreachable!(),
                    };
                    let client = ClientRemoteSession::connect(
                        cr,
                        cw,
                        match operation {
                            sy::protocol::Operation::Pull => {
                                sy::remote::operand::SessionQuery::Source {
                                    path: root,
                                    contents: true,
                                    intent: Default::default(),
                                }
                            }
                            operation => sy::remote::operand::SessionQuery::Destination {
                                assume_exclusive_destination: false,
                                path: root,
                                source: sy::rooted_fs::operand::SourceShape::Directory {
                                    basename: None,
                                },
                                preview: operation == sy::protocol::Operation::PreviewPush,
                                intent: Default::default(),
                            },
                        },
                        RouterConfig::default(),
                    )
                    .await
                    .unwrap();
                    let result = match direction {
                        Direction::Push => {
                            let remote = client.request_handle();
                            let namespace = remote.begin_namespace_qualification().await.unwrap();
                            namespace
                                .qualify(sy::engine::namespace::NamespaceParent::Root)
                                .await
                                .unwrap();
                            namespace.seal().await.unwrap();
                            SyncExecutor::new(
                                sy::endpoint::execution::EndpointPair::Push {
                                    source: authority,
                                    destination: remote,
                                },
                                scheduler,
                            )
                            .execute(work(observed, WorkLocation::Connected))
                            .await
                            .unwrap()
                        }
                        Direction::Pull => {
                            let observed =
                                file_entry(client.request_handle().scan(request).await.unwrap())
                                    .await;
                            SyncExecutor::new(
                                sy::endpoint::execution::EndpointPair::Pull {
                                    source: client.request_handle(),
                                    destination: (destination.path().to_path_buf()).into(),
                                },
                                scheduler,
                            )
                            .execute(work(observed, WorkLocation::Connected))
                            .await
                            .unwrap()
                        }
                        _ => unreachable!(),
                    };
                    // The operation is complete; explicitly close this test transport
                    // and join the serving task without exposing a test-only session API.
                    drop(client);
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                        .await
                        .unwrap()
                        .unwrap();
                    result
                }
            };
            let sy::engine::work::WorkResult::Transfer(summary) = result else {
                panic!("expected file transfer")
            };
            if update && !matches!(direction, Direction::Local) {
                assert!(
                    summary.reused_bytes > 0,
                    "metadata capture must retain genuine delta: {direction:?}"
                );
            }
            assert_eq!(
                metadata(&destination.path().join("file")),
                original,
                "{direction:?}, update={update}"
            );
            assert_eq!(metadata(&source_file), original);
            assert_eq!(
                std::fs::read(destination.path().join("file")).unwrap(),
                bytes
            );
        }
    }
}

#[tokio::test]
async fn symlink_preparation_uses_actual_link_text_and_time_not_scan_scalars() {
    symlink_capture_case(false).await;
}

#[tokio::test]
async fn symlink_metadata_only_captures_actual_time_without_copying_source_link_text() {
    symlink_capture_case(true).await;
}

async fn symlink_capture_case(metadata_only: bool) {
    use std::os::unix::ffi::OsStrExt;
    use sy::engine::domain::Timestamp;
    let actual = Path::new(std::ffi::OsStr::from_bytes(b"../outside/dangling\xff"));
    let old_target = Path::new(std::ffi::OsStr::from_bytes(b"OLD/dangling\xfe"));
    let time = filetime::FileTime::from_unix_time(1_600_000_000, 123);
    let mut outputs = Vec::new();
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let link = source.path().join("link");
        std::os::unix::fs::symlink(actual, &link).unwrap();
        filetime::set_symlink_file_times(&link, time, time).unwrap();
        let authority = sy::endpoint::source_root::SourceRoot::open(source.path().into())
            .await
            .unwrap();
        let source_entry = |stream: sy::engine::reconcile::EntryStream| async {
            stream
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.kind == sy::engine::domain::EntryKind::Symlink)
                .unwrap()
        };
        let candidate = source_entry(authority.entries(ScanRequest::default())).await;
        let old = if metadata_only {
            let output = destination.path().join("link");
            std::os::unix::fs::symlink(old_target, &output).unwrap();
            let old_time = filetime::FileTime::from_unix_time(456, 789);
            filetime::set_symlink_file_times(output, old_time, old_time).unwrap();
            Some(
                source_entry(local_entry_stream(
                    destination.path().into(),
                    ScanRequest::default(),
                ))
                .await,
            )
        } else {
            None
        };
        let work = |mut candidate: Entry, location: WorkLocation| {
            candidate.symlink_target = Some("SCAN-TEXT-NOT-INPUT".into());
            candidate.modified = Timestamp::new(1, 0).unwrap();
            let operation = match &old {
                Some(destination) => SyncOp::Metadata {
                    source: candidate,
                    destination: destination.clone(),
                },
                None => SyncOp::Create {
                    destination_path: candidate.path.clone(),
                    source: candidate,
                },
            };
            location
                .lower(
                    operation,
                    ExecutionPolicy {
                        preserve_permissions: false,
                        preserve_times: true,
                    },
                    false,
                )
                .unwrap()
                .unwrap()
        };
        let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
        match direction {
            Direction::Local => {
                SyncExecutor::new(
                    sy::endpoint::execution::EndpointPair::Local {
                        source: authority,
                        destination: (sy::endpoint::local::LocalEndpoint::new(
                            destination.path().into(),
                        ))
                        .into(),
                    },
                    scheduler,
                )
                .execute(work(candidate, WorkLocation::Native))
                .await
                .unwrap();
            }
            Direction::Push | Direction::Pull => {
                let config = RouterConfig {
                    max_active_streams: 1,
                    ..Default::default()
                };
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let (cr, cw) = tokio::io::split(client_io);
                let (sr, sw) = tokio::io::split(server_io);
                let server = tokio::spawn(sy::remote::serve::serve_transport(sr, sw, config));
                let (operation, root) = match direction {
                    Direction::Push => (Operation::Push, destination.path()),
                    _ => (Operation::Pull, source.path()),
                };
                let client = ClientRemoteSession::connect(
                    cr,
                    cw,
                    match operation {
                        sy::protocol::Operation::Pull => {
                            sy::remote::operand::SessionQuery::Source {
                                path: root,
                                contents: true,
                                intent: Default::default(),
                            }
                        }
                        operation => sy::remote::operand::SessionQuery::Destination {
                            assume_exclusive_destination: false,
                            path: root,
                            source: sy::rooted_fs::operand::SourceShape::Directory {
                                basename: None,
                            },
                            preview: operation == sy::protocol::Operation::PreviewPush,
                            intent: Default::default(),
                        },
                    },
                    config,
                )
                .await
                .unwrap();
                match direction {
                    Direction::Push => {
                        let remote = client.request_handle();
                        let namespace = remote.begin_namespace_qualification().await.unwrap();
                        namespace
                            .qualify(sy::engine::namespace::NamespaceParent::Root)
                            .await
                            .unwrap();
                        namespace.seal().await.unwrap();
                        SyncExecutor::new(
                            sy::endpoint::execution::EndpointPair::Push {
                                source: authority,
                                destination: remote,
                            },
                            scheduler,
                        )
                        .execute(work(candidate, WorkLocation::Connected))
                        .await
                        .unwrap();
                    }
                    Direction::Pull => {
                        let candidate = source_entry(
                            client
                                .request_handle()
                                .scan(ScanRequest::default())
                                .await
                                .unwrap(),
                        )
                        .await;
                        SyncExecutor::new(
                            sy::endpoint::execution::EndpointPair::Pull {
                                source: client.request_handle(),
                                destination: destination.path().to_path_buf().into(),
                            },
                            scheduler,
                        )
                        .execute(work(candidate, WorkLocation::Connected))
                        .await
                        .unwrap();
                    }
                    _ => unreachable!(),
                }
                drop(client);
                tokio::time::timeout(std::time::Duration::from_secs(5), server)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
        }
        let output = destination.path().join("link");
        let metadata = std::fs::symlink_metadata(&output).unwrap();
        outputs.push((
            std::fs::read_link(output).unwrap(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        ));
        assert_eq!(std::fs::read_link(&link).unwrap(), actual);
        let source_metadata = std::fs::symlink_metadata(link).unwrap();
        assert_eq!(
            (source_metadata.mtime(), source_metadata.mtime_nsec()),
            (time.unix_seconds(), i64::from(time.nanoseconds()))
        );
    }
    assert_eq!(
        outputs,
        vec![
            (
                if metadata_only {
                    old_target.to_path_buf()
                } else {
                    actual.to_path_buf()
                },
                time.unix_seconds(),
                i64::from(time.nanoseconds())
            );
            3
        ]
    );
}

#[tokio::test]
async fn metadata_only_mutations_require_both_scanned_observations_in_all_directions() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for race in [
            Substitution::None,
            Substitution::File,
            Substitution::LeafSymlink,
            Substitution::AncestorSymlink,
            Substitution::AncestorDirectory,
            Substitution::SourceMetadata,
        ] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir(source.path().join("dir")).unwrap();
            std::fs::create_dir(destination.path().join("dir")).unwrap();
            // Scalar preservation must not open/hash source payloads. A
            // metadata-readable but content-unreadable file is sufficient.
            seed(&source.path().join("dir/file"), 0o000, 1_600_000_000);
            seed(&destination.path().join("dir/file"), 0o644, 1_650_000_000);
            seed(&outside.path().join("file"), 0o640, 1_700_000_000);
            let outside_before = metadata(&outside.path().join("file"));
            let authority =
                sy::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
                    .await
                    .unwrap();
            let mut request = ScanRequest::default();
            request.metadata.unix_mode = true;
            let source_entry = file_entry(authority.entries(request)).await;
            let destination_entry = file_entry(local_entry_stream(
                destination.path().to_path_buf(),
                request,
            ))
            .await;
            if matches!(race, Substitution::SourceMetadata) {
                std::fs::set_permissions(
                    source.path().join("dir/file"),
                    std::fs::Permissions::from_mode(0o620),
                )
                .unwrap();
            }
            let source_before = metadata(&source.path().join("dir/file"));
            let decision = plan_entry(
                source_entry,
                Some(destination_entry),
                sy::engine::domain::RelativePath::new("dir/file").unwrap(),
                ComparisonPolicy {
                    mode: ComparisonMode::SizeOnly,
                    preserve_permissions: true,
                    preserve_times: true,
                    ..ComparisonPolicy::default()
                },
            );
            let PlanDecision::Ready(op @ SyncOp::Metadata { .. }) = decision else {
                panic!("fixture must reconcile to metadata-only work");
            };
            let policy = ExecutionPolicy {
                preserve_permissions: true,
                preserve_times: true,
            };
            let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
            let result = match direction {
                Direction::Local => {
                    let executor = SyncExecutor::new(
                        sy::endpoint::execution::EndpointPair::Local {
                            source: authority,
                            destination: (sy::endpoint::local::LocalEndpoint::new(
                                destination.path().to_path_buf(),
                            ))
                            .into(),
                        },
                        scheduler,
                    );
                    let work = WorkLocation::Native
                        .lower(op, policy, false)
                        .unwrap()
                        .unwrap();
                    substitute(destination.path(), outside.path(), race);
                    executor
                        .execute(work)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                }
                Direction::Push | Direction::Pull => {
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (client_reader, client_writer) = tokio::io::split(client_io);
                    let (server_reader, server_writer) = tokio::io::split(server_io);
                    let server = tokio::spawn(sy::remote::serve::serve_transport(
                        server_reader,
                        server_writer,
                        RouterConfig::default(),
                    ));
                    let (operation, root) = match direction {
                        Direction::Push => (Operation::Push, destination.path()),
                        Direction::Pull => (Operation::Pull, source.path()),
                        Direction::Local => unreachable!(),
                    };
                    let client = ClientRemoteSession::connect(
                        client_reader,
                        client_writer,
                        match operation {
                            sy::protocol::Operation::Pull => {
                                sy::remote::operand::SessionQuery::Source {
                                    path: root,
                                    contents: true,
                                    intent: Default::default(),
                                }
                            }
                            operation => sy::remote::operand::SessionQuery::Destination {
                                assume_exclusive_destination: false,
                                path: root,
                                source: sy::rooted_fs::operand::SourceShape::Directory {
                                    basename: None,
                                },
                                preview: operation == sy::protocol::Operation::PreviewPush,
                                intent: Default::default(),
                            },
                        },
                        RouterConfig::default(),
                    )
                    .await
                    .unwrap();
                    if matches!(direction, Direction::Push) {
                        let namespace = client
                            .request_handle()
                            .begin_namespace_qualification()
                            .await
                            .unwrap();
                        namespace
                            .qualify(sy::engine::namespace::NamespaceParent::Root)
                            .await
                            .unwrap();
                        namespace
                            .qualify(sy::engine::namespace::NamespaceParent::Directory(
                                sy::engine::domain::RelativePath::new("dir").unwrap(),
                            ))
                            .await
                            .unwrap();
                        namespace.seal().await.unwrap();
                    }
                    if matches!(direction, Direction::Pull) {
                        client
                            .request_handle()
                            .scan(request)
                            .await
                            .unwrap()
                            .try_collect::<Vec<_>>()
                            .await
                            .unwrap();
                    }
                    let result = match direction {
                        Direction::Push => {
                            let executor = SyncExecutor::new(
                                sy::endpoint::execution::EndpointPair::Push {
                                    source: authority,
                                    destination: client.request_handle(),
                                },
                                scheduler,
                            );
                            let work = WorkLocation::Connected
                                .lower(op, policy, false)
                                .unwrap()
                                .unwrap();
                            substitute(destination.path(), outside.path(), race);
                            executor
                                .execute(work)
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        }
                        Direction::Pull => {
                            let executor = SyncExecutor::new(
                                sy::endpoint::execution::EndpointPair::Pull {
                                    source: client.request_handle(),
                                    destination: (destination.path().to_path_buf()).into(),
                                },
                                scheduler,
                            );
                            let work = WorkLocation::Connected
                                .lower(op, policy, false)
                                .unwrap()
                                .unwrap();
                            substitute(destination.path(), outside.path(), race);
                            executor
                                .execute(work)
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        }
                        Direction::Local => unreachable!(),
                    };
                    server.abort();
                    let _ = server.await;
                    result
                }
            };
            assert_eq!(
                result.is_ok(),
                matches!(race, Substitution::None),
                "{direction:?}/{race:?}: {result:?}"
            );
            assert_eq!(
                metadata(&outside.path().join("file")),
                outside_before,
                "{direction:?}/{race:?}"
            );
            assert_eq!(metadata(&source.path().join("dir/file")), source_before);
            if matches!(race, Substitution::None) {
                assert_eq!(
                    metadata(&destination.path().join("dir/file")),
                    source_before
                );
            } else if matches!(
                race,
                Substitution::File | Substitution::AncestorDirectory | Substitution::SourceMetadata
            ) {
                assert_eq!(
                    metadata(&destination.path().join("dir/file")),
                    (0o644, 1_650_000_000, 123)
                );
            }
        }
    }
}

#[test]
fn metadata_lowering_requires_the_observed_destination() {
    let mut source = Entry::file(
        sy::engine::domain::RelativePath::new("file").unwrap(),
        1,
        sy::engine::domain::Timestamp::new(1, 0).unwrap(),
    );
    source.unix_mode = Some(0o600);
    let mut destination = source.clone();
    destination.unix_mode = Some(0o644);
    let op = SyncOp::Metadata {
        source,
        destination,
    };
    let policy = ExecutionPolicy {
        preserve_permissions: true,
        preserve_times: true,
    };
    assert!(WorkLocation::Native.lower(op, policy, false).is_err());
}

#[tokio::test]
async fn local_directory_creation_and_finalize_refuse_swapped_ancestors() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(source.path().join("dir")).unwrap();
    std::fs::create_dir(destination.path().join("dir")).unwrap();
    std::fs::create_dir(outside.path().join("child")).unwrap();
    let before = metadata(&outside.path().join("child"));
    let authority = sy::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let executor = SyncExecutor::new(
        sy::endpoint::execution::EndpointPair::Local {
            source: authority.clone(),
            destination: (sy::endpoint::local::LocalEndpoint::new(
                destination.path().to_path_buf(),
            ))
            .into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    );
    std::fs::rename(
        destination.path().join("dir"),
        destination.path().join("held-dir"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), destination.path().join("dir")).unwrap();
    std::fs::create_dir(source.path().join("dir/new")).unwrap();
    let entries = authority
        .entries(ScanRequest::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let observed = entries
        .into_iter()
        .find(|entry| entry.path.as_path() == Path::new("dir/new"))
        .unwrap();
    let work = WorkLocation::Native
        .lower(
            SyncOp::Create {
                destination_path: observed.path.clone(),
                source: observed,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap()
        .unwrap();
    assert!(executor.execute(work).await.is_err());
    assert!(!outside.path().join("new").exists());
    assert!(SyncPlanExecutor::execute_finalize(
        &executor,
        FinalizeMetadata {
            path: sy::engine::domain::RelativePath::new("dir/child").unwrap(),
            source_path: sy::engine::domain::RelativePath::new("dir/child").unwrap(),
            source_identity: sy::engine::domain::EntryIdentity::from_bytes([1; 32]),
            target: sy::engine::finalize_journal::DirectoryTarget::Observed(
                sy::engine::domain::EntryIdentity::from_bytes([2; 32])
            ),
            preserve_source: false,
            unix_mode: Some(sy::endpoint::transfer::ModeIntent::Exact(0o600)),
            modified: Some(sy::engine::finalize_journal::TimeIntent::Exact(
                sy::engine::domain::Timestamp::new(1, 0).unwrap()
            )),
        }
    )
    .await
    .is_err());
    assert_eq!(metadata(&outside.path().join("child")), before);
}
