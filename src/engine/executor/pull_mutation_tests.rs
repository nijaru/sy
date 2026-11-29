//! Pull source-completion checks and native mutation cutoff/drain contracts.
use super::*;
use crate::endpoint::transfer::MetadataIntent;
use crate::endpoint::{local::LocalEndpoint, Endpoint};
use crate::engine::domain::{EntryKind, Timestamp};
use crate::engine::namespace::NamespaceQualification;
use crate::engine::scheduler::ResourceBudget;
use crate::remote::router::{RouterConfig, RouterError};
use crate::remote::runtime::ClientRemoteSession;
use crate::rooted_fs::{PublicationPause, PublicationPausePoint, RootedFsError};
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

fn is_commit_cancelled(error: &ExecutionError) -> bool {
    use crate::endpoint::destination::DestinationError;
    use crate::engine::delete::DeleteError;
    use crate::engine::directory::DirectoryError;
    use crate::engine::file::FileError;
    use crate::engine::link::LinkError;
    use crate::engine::metadata::MetadataError;
    match error {
        ExecutionError::Rooted(RootedFsError::CommitCancelled)
        | ExecutionError::Directory(DirectoryError::Admission(RootedFsError::CommitCancelled))
        | ExecutionError::Directory(DirectoryError::Destination(DestinationError::Rooted(
            RootedFsError::CommitCancelled,
        )))
        | ExecutionError::Link(LinkError::Admission(RootedFsError::CommitCancelled))
        | ExecutionError::Link(LinkError::Destination(DestinationError::Rooted(
            RootedFsError::CommitCancelled,
        )))
        | ExecutionError::Metadata(MetadataError::Admission(RootedFsError::CommitCancelled))
        | ExecutionError::Metadata(MetadataError::Destination(DestinationError::Rooted(
            RootedFsError::CommitCancelled,
        )))
        | ExecutionError::File(FileError::Rooted(RootedFsError::CommitCancelled))
        | ExecutionError::Delete(DeleteError::Cancelled(RootedFsError::CommitCancelled))
        | ExecutionError::Delete(DeleteError::Destination(DestinationError::Rooted(
            RootedFsError::CommitCancelled,
        ))) => true,
        ExecutionError::Endpoint(crate::error::SyncError::Io(error))
        | ExecutionError::Directory(DirectoryError::Destination(DestinationError::Local(
            crate::error::SyncError::Io(error),
        )))
        | ExecutionError::Link(LinkError::Destination(DestinationError::Local(
            crate::error::SyncError::Io(error),
        )))
        | ExecutionError::Metadata(MetadataError::Destination(DestinationError::Local(
            crate::error::SyncError::Io(error),
        )))
        | ExecutionError::File(FileError::Local(crate::error::SyncError::Io(error)))
        | ExecutionError::Delete(DeleteError::Destination(DestinationError::Local(
            crate::error::SyncError::Io(error),
        ))) => {
            matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<RootedFsError>()),
                Some(RootedFsError::CommitCancelled)
            )
        }
        _ => false,
    }
}

/// Once metadata capture is closed, a later SOURCE edit cannot veto its
/// already admitted destination update or refresh the captured values.
#[tokio::test]
async fn metadata_publication_uses_closed_capture_despite_later_source_edit() {
    use std::os::unix::fs::PermissionsExt;
    let source_root = tempfile::tempdir().unwrap();
    let destination_root = tempfile::tempdir().unwrap();
    let source_path = source_root.path().join("file");
    let destination_path = destination_root.path().join("file");
    std::fs::write(&source_path, b"new").unwrap();
    std::fs::write(&destination_path, b"old").unwrap();
    std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut request = crate::engine::scan::ScanRequest::default();
    request.metadata.unix_mode = true;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        reader,
        writer,
        RouterConfig::default(),
    ));
    let (reader, writer) = tokio::io::split(client_io);
    let client = ClientRemoteSession::connect(
        reader,
        writer,
        crate::remote::operand::SessionQuery::Source {
            path: source_root.path(),
            contents: true,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let source = client
        .scan(request)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Pull {
            source: client.request_handle(),
            destination: destination_root.path().to_path_buf().into(),
        },
        Scheduler::new(ResourceBudget {
            metadata_ops: 1,
            cpu_tasks: 1,
            ..ResourceBudget::default()
        })
        .unwrap(),
    );
    let rooted = executor
        .endpoints
        .native_destination()
        .unwrap()
        .rooted()
        .await
        .unwrap()
        .clone();
    let expected = rooted
        .path_identity_blocking(&source.path)
        .unwrap()
        .unwrap()
        .1;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterAdmission,
            reached: reached_tx,
            resume: resume_rx,
        },
    );
    let mut destination = source.clone();
    destination.identity = Some(expected);
    let action = Action::ApplyMetadata {
        source,
        destination,
        policy: crate::engine::planner::ExecutionPolicy {
            preserve_permissions: true,
            preserve_times: false,
        },
    };
    let resources = WorkLocation::Connected.resources(&action);
    let worker =
        tokio::spawn(async move { executor.execute(WorkItem::new(action, resources)).await });
    let reached = tokio::time::timeout(Duration::from_secs(5), reached_rx).await;
    // Release and join before assertions, including when reaching the native
    // boundary failed. No admitted worker is left behind by a test assertion.
    let changed = std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o620));
    let resumed = resume_tx.send(());
    let result = tokio::time::timeout(Duration::from_secs(5), worker).await;
    drop(client);
    let closed = server.await.unwrap();
    assert!(matches!(reached, Ok(Ok(()))));
    changed.unwrap();
    resumed.unwrap();
    closed.unwrap();
    assert!(matches!(
        result.unwrap().unwrap().unwrap(),
        crate::engine::work::WorkResult::Metadata
    ));
    assert_eq!(std::fs::read(&source_path).unwrap(), b"new");
    assert_eq!(
        std::fs::metadata(&source_path).unwrap().mode() & 0o777,
        0o620
    );
    assert_eq!(std::fs::read(&destination_path).unwrap(), b"old");
    // The captured mode, not the later SOURCE mode, is published.
    assert_eq!(
        std::fs::metadata(&destination_path).unwrap().mode() & 0o777,
        0o600
    );
}

// Closing a completed run rejects its native effects but leaves SOURCE RPCs
// and the next controller usable. Transport cutoff independently rejects even
// native work belonging to a still-open run, including inherited endpoints.
#[tokio::test]
async fn run_and_session_native_cutoffs_are_independent() {
    use crate::engine::controller::SyncPlanExecutor;
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("file"), b"source").unwrap();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        reader,
        writer,
        Default::default(),
    ));
    let (reader, writer) = tokio::io::split(client);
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
    let make_executor = || {
        SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Pull {
                source: client.request_handle(),
                destination: (destination.path().to_path_buf()).into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
    };
    let first = make_executor();
    let endpoint = LocalEndpoint::new(destination.path().to_path_buf()).with_rooted_authority(
        first
            .endpoints
            .native_destination()
            .unwrap()
            .rooted()
            .await
            .unwrap()
            .clone(),
    );
    first.close_mutation_admission();
    assert!(!client.sender().publication_admission().is_closed());
    assert!(endpoint
        .create_dir_all(Path::new("closed-run"))
        .await
        .is_err());
    let entries: Vec<_> = client
        .scan(Default::default())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    let second = make_executor();
    let endpoint = LocalEndpoint::new(destination.path().to_path_buf()).with_rooted_authority(
        second
            .endpoints
            .native_destination()
            .unwrap()
            .rooted()
            .await
            .unwrap()
            .clone(),
    );
    endpoint
        .create_dir_all(Path::new("open-run"))
        .await
        .unwrap();
    client.sender().publication_admission().close();
    assert!(!second.run_admission.is_closed());
    assert!(endpoint
        .create_dir_all(Path::new("closed-session"))
        .await
        .is_err());
    assert!(destination.path().join("open-run").is_dir());
    assert!(!destination.path().join("closed-run").exists());
    assert!(!destination.path().join("closed-session").exists());
    drop(client);
    server.await.unwrap().unwrap();
}

#[derive(Debug, Clone, Copy)]
enum Mutation {
    Directory,
    Symlink,
    Delete,
    Metadata,
    Finalize,
    Backup,
    ExternalBackup,
    Fetch,
}

#[tokio::test]
async fn queued_pull_mutations_obey_client_cutoff_without_blocking_router() {
    for mutation in [
        Mutation::Directory,
        Mutation::Symlink,
        Mutation::Delete,
        Mutation::Metadata,
        Mutation::Finalize,
        Mutation::Backup,
        Mutation::ExternalBackup,
        Mutation::Fetch,
    ] {
        for admitted in [false, true] {
            let source_root = tempfile::tempdir().unwrap();
            let destination_root = tempfile::tempdir().unwrap();
            let external_backup = tempfile::tempdir().unwrap();
            std::fs::write(source_root.path().join("file"), b"new bytes").unwrap();
            std::fs::create_dir(source_root.path().join("directory")).unwrap();
            std::os::unix::fs::symlink("target", source_root.path().join("source-link")).unwrap();
            if matches!(mutation, Mutation::Metadata) {
                use std::os::unix::fs::PermissionsExt;
                let input = source_root.path().join("file");
                filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(0, 0)).unwrap();
                std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            std::fs::write(destination_root.path().join("file"), b"old bytes").unwrap();
            std::fs::create_dir(destination_root.path().join("directory")).unwrap();
            let mut request = crate::engine::scan::ScanRequest::default();
            request.metadata.unix_mode = true;
            let source_authority =
                crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                    .await
                    .unwrap();
            let source_entries: Vec<Entry> = source_authority
                .entries(request)
                .try_collect()
                .await
                .unwrap();
            let source = source_entries
                .iter()
                .find(|entry| entry.is_file())
                .unwrap()
                .clone();
            let link = source_entries
                .iter()
                .find(|entry| entry.kind == EntryKind::Symlink)
                .unwrap()
                .clone();
            let directory = source_entries
                .iter()
                .find(|entry| entry.is_directory())
                .unwrap()
                .clone();
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (client_reader, client_writer) = tokio::io::split(client_io);
            let (server_reader, server_writer) = tokio::io::split(server_io);
            let server = tokio::spawn(crate::remote::serve::serve_transport(
                server_reader,
                server_writer,
                RouterConfig::default(),
            ));
            let client = ClientRemoteSession::connect(
                client_reader,
                client_writer,
                crate::remote::operand::SessionQuery::Source {
                    path: source_root.path(),
                    contents: true,
                    intent: Default::default(),
                },
                RouterConfig::default(),
            )
            .await
            .unwrap();
            client
                .scan(request)
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let sender = client.sender();
            let mut executor = SyncExecutor::new(
                crate::endpoint::execution::EndpointPair::Pull {
                    source: client.request_handle(),
                    destination: (destination_root.path().to_path_buf()).into(),
                },
                Scheduler::new(ResourceBudget::default()).unwrap(),
            );
            let backup_directory = matches!(mutation, Mutation::ExternalBackup)
                .then(|| external_backup.path().join("new-directory"));
            if matches!(mutation, Mutation::Backup | Mutation::ExternalBackup) {
                executor = executor.with_backup(Some(
                    FileBackup::local(
                        destination_root.path(),
                        backup_directory.as_deref(),
                        "~".into(),
                        None,
                    )
                    .unwrap(),
                ));
            }
            let rooted = executor
                .endpoints
                .native_destination()
                .unwrap()
                .rooted()
                .await
                .unwrap()
                .clone();
            let file = RelativePath::new("file").unwrap();
            let before = rooted.path_identity_blocking(&file).unwrap().unwrap().1;
            let directory_id = rooted
                .path_identity_blocking(&directory.path)
                .unwrap()
                .unwrap()
                .1;
            // Existing-directory creation is a no-op, so use a genuinely new leaf.
            if matches!(mutation, Mutation::Directory) {
                std::fs::remove_dir(destination_root.path().join("directory")).unwrap();
            }
            let (namespace, entries) = executor
                .destination_entries(Default::default())
                .await
                .unwrap();
            entries.try_collect::<Vec<_>>().await.unwrap();
            namespace
                .qualify(crate::engine::namespace::NamespaceParent::Root)
                .await
                .unwrap();
            namespace
                .qualify(crate::engine::namespace::NamespaceParent::Directory(
                    directory.path.clone(),
                ))
                .await
                .unwrap();
            if matches!(mutation, Mutation::ExternalBackup) {
                let backup = crate::rooted_fs::backup::BackupRoot::capture(
                    external_backup.path().join("new-directory"),
                )
                .await;
                let (qualification, entries) = backup.prepare().await.unwrap();
                entries.try_collect::<Vec<_>>().await.unwrap();
                qualification
                    .qualify(crate::engine::namespace::NamespaceParent::Root)
                    .await
                    .unwrap();
                qualification.seal().await.unwrap();
                executor = executor.with_backup(Some(
                    FileBackup::local(
                        destination_root.path(),
                        backup_directory.as_deref(),
                        "~".into(),
                        Some(backup),
                    )
                    .unwrap(),
                ));
            }
            namespace.seal().await.unwrap();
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
            rooted.pause_mutation_at(
                0,
                PublicationPause {
                    point: if admitted {
                        PublicationPausePoint::AfterAdmission
                    } else {
                        PublicationPausePoint::BeforeAdmission
                    },
                    reached: reached_tx,
                    resume: resume_rx,
                },
            );
            let worker = tokio::spawn(async move {
                match mutation {
                    Mutation::Delete | Mutation::Backup | Mutation::ExternalBackup => executor
                        .execute_delete(crate::engine::delete_plan::DeleteAction {
                            path: file,
                            kind: EntryKind::File,
                            identity: Some(before),
                        })
                        .await
                        .map(|outcome| {
                            assert_eq!(outcome, crate::engine::domain::RemovalOutcome::Removed);
                        }),
                    Mutation::Finalize => {
                        executor
                            .execute_finalize(crate::engine::finalize_journal::FinalizeMetadata {
                                path: directory.path.clone(),
                                source_path: directory.path,
                                source_identity: directory.identity.unwrap(),
                                target: crate::engine::finalize_journal::DirectoryTarget::Observed(
                                    directory_id,
                                ),
                                preserve_source: false,
                                unix_mode: Some(crate::endpoint::transfer::ModeIntent::Exact(
                                    0o700,
                                )),
                                modified: Some(crate::engine::finalize_journal::TimeIntent::Exact(
                                    Timestamp::UNIX_EPOCH,
                                )),
                            })
                            .await
                    }
                    _ => {
                        let action = match mutation {
                            Mutation::Directory => Action::CreateDirectory {
                                destination_path: directory.path.clone(),
                                source: directory,
                                private: false,
                            },
                            Mutation::Symlink => {
                                let mut destination = source.clone();
                                destination.identity = Some(before);
                                Action::ReplaceSymlink {
                                    destination_path: file.clone(),
                                    source: link,
                                    destination: Some(destination),
                                    modified: None,
                                }
                            }
                            Mutation::Metadata => {
                                let mut destination = source.clone();
                                destination.identity = Some(before);
                                Action::ApplyMetadata {
                                    source,
                                    destination,
                                    policy: crate::engine::planner::ExecutionPolicy {
                                        preserve_permissions: true,
                                        preserve_times: true,
                                    },
                                }
                            }
                            Mutation::Fetch => {
                                let mut destination = source.clone();
                                destination.identity = Some(before);
                                Action::TransferFile {
                                    destination_path: source.path.clone(),
                                    source,
                                    destination: Some(destination),
                                    metadata: MetadataIntent {
                                        mode: crate::endpoint::transfer::ModeIntent::Exact(0o600),
                                        preserve_times: false,
                                    },
                                }
                            }
                            _ => unreachable!(),
                        };
                        executor
                            .execute(WorkItem::new(
                                action,
                                ResourceRequest {
                                    metadata_ops: 1,
                                    ..Default::default()
                                },
                            ))
                            .await
                            .map(|_| ())
                    }
                }
            });
            let reached = tokio::time::timeout(Duration::from_secs(5), reached_rx).await;
            sender.fail(Arc::new(RouterError::WriterClosed));
            let closed = tokio::time::timeout(Duration::from_secs(5), sender.closed()).await;
            let private = std::fs::read(destination_root.path().join("file"))
                .is_ok_and(|bytes| bytes == b"old bytes");
            let owned = !worker.is_finished();
            let _ = resume_tx.send(());
            let result = tokio::time::timeout(Duration::from_secs(5), worker)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(reached, Ok(Ok(()))),
                "{mutation:?}/{admitted}: gate not reached; result: {result:?}"
            );
            assert!(
                closed.is_ok(),
                "{mutation:?}: router blocked behind native work"
            );
            assert!(
                private && owned,
                "{mutation:?}: premature native effect or worker loss"
            );
            if !admitted {
                assert!(
                    result.as_ref().is_err_and(is_commit_cancelled),
                    "{mutation:?}: {result:?}"
                );
                assert_eq!(
                    rooted
                        .path_identity_blocking(&RelativePath::new("file").unwrap())
                        .unwrap()
                        .unwrap()
                        .1,
                    before
                );
                assert_eq!(
                    std::fs::read(destination_root.path().join("file")).unwrap(),
                    b"old bytes"
                );
                assert!(!destination_root.path().join("file~").exists());
                assert!(!external_backup.path().join("new-directory").exists());
                if matches!(mutation, Mutation::Directory) {
                    // Initial root creation is authority too, not just mkdir
                    // beneath an already pinned root.
                    let absent_root = destination_root.path().join("absent/nested");
                    let mut fresh = SyncExecutor::new(
                        crate::endpoint::execution::EndpointPair::Pull {
                            source: client.request_handle(),
                            destination: (absent_root.clone()).into(),
                        },
                        Scheduler::new(ResourceBudget::default()).unwrap(),
                    );
                    // Discovery is now read-only even for a real run. The
                    // separate post-preflight acquisition owns mkdir admission.
                    let (namespace, entries) =
                        fresh.destination_entries(Default::default()).await.unwrap();
                    assert!(entries.try_collect::<Vec<_>>().await.unwrap().is_empty());
                    namespace
                        .qualify(crate::engine::namespace::NamespaceParent::Root)
                        .await
                        .unwrap();
                    namespace.seal().await.unwrap();
                    assert!(matches!(
                        fresh
                            .acquire_destination_for_create(&RelativePath::new("file").unwrap())
                            .await,
                        Err(ExecutionError::Rooted(RootedFsError::CommitCancelled))
                    ));
                    assert!(!destination_root.path().join("absent").exists());
                }
                assert_eq!(
                    destination_root.path().join("directory").exists(),
                    !matches!(mutation, Mutation::Directory)
                );
            } else {
                match mutation {
                    Mutation::Directory => {
                        assert!(result.is_ok(), "{result:?}");
                        assert!(destination_root.path().join("directory").is_dir());
                    }
                    Mutation::Symlink => {
                        assert!(result.is_ok(), "{result:?}");
                        assert_eq!(
                            std::fs::read_link(destination_root.path().join("file")).unwrap(),
                            Path::new("target")
                        );
                    }
                    Mutation::Delete => {
                        assert!(result.is_ok(), "{result:?}");
                        assert!(!destination_root.path().join("file").exists());
                    }
                    Mutation::Metadata | Mutation::Finalize => {
                        // Closed SOURCE capture needs no RPC after native
                        // admission. Session finish still reports transport failure.
                        assert!(result.is_ok(), "{result:?}");
                        let (path, mode) = if matches!(mutation, Mutation::Metadata) {
                            ("file", 0o600)
                        } else {
                            ("directory", 0o700)
                        };
                        let stat = std::fs::metadata(destination_root.path().join(path)).unwrap();
                        assert_eq!(stat.mode() & 0o7777, mode);
                        assert_eq!(stat.mtime(), 0);
                    }
                    Mutation::Backup => {
                        assert!(
                            result.as_ref().is_err_and(is_commit_cancelled),
                            "{result:?}"
                        );
                        assert_eq!(
                            std::fs::read(destination_root.path().join("file~")).unwrap(),
                            b"old bytes"
                        );
                        assert_eq!(
                            std::fs::read(destination_root.path().join("file")).unwrap(),
                            b"old bytes"
                        );
                    }
                    Mutation::ExternalBackup => {
                        assert!(result.is_err());
                        assert!(external_backup.path().join("new-directory").is_dir());
                        assert_eq!(
                            std::fs::read_dir(external_backup.path().join("new-directory"))
                                .unwrap()
                                .count(),
                            0
                        );
                    }
                    Mutation::Fetch => {
                        assert!(matches!(
                            result,
                            Err(ExecutionError::File(
                                crate::engine::file::FileError::CommittedAckFailed { .. }
                            ))
                        ));
                        assert_eq!(
                            std::fs::read(destination_root.path().join("file")).unwrap(),
                            b"new bytes"
                        );
                    }
                }
            }
            assert!(
                std::fs::read_dir(destination_root.path())
                    .unwrap()
                    .all(|entry| {
                        let name = entry.unwrap().file_name();
                        name == "file" || name == "directory" || name == "file~"
                    }),
                "{mutation:?}: private staging leaked"
            );
            assert_eq!(
                std::fs::read(source_root.path().join("file")).unwrap(),
                b"new bytes"
            );
            drop(client);
            server.abort();
            let _ = server.await;
        }
    }
}
