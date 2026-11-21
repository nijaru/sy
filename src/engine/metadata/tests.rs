use super::*;
use crate::endpoint::connected::{ConnectedDestination, ConnectedSource};
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::scan::ScanRequest;
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::{Duration, SystemTime};

async fn file(stream: crate::engine::reconcile::EntryStream, name: &str) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.path.as_path() == std::path::Path::new(name))
        .unwrap()
}

#[derive(Clone, Copy, Debug)]
enum Placement {
    Native,
    ConnectedSource,
    ConnectedDestination,
}
#[derive(Clone, Copy, Debug)]
enum Completion {
    Publish,
    Discard,
    Cancel,
}

#[tokio::test]
async fn common_metadata_capture_is_private_closed_and_destination_only() {
    for placement in [
        Placement::Native,
        Placement::ConnectedSource,
        Placement::ConnectedDestination,
    ] {
        for shared in [false, true] {
            for mode in [0o000, 0o600] {
                for completion in [Completion::Publish, Completion::Discard, Completion::Cancel] {
                    let source_directory = tempfile::tempdir().unwrap();
                    let destination_directory = tempfile::tempdir().unwrap();
                    let source_path = source_directory.path().join("file");
                    let destination_path = destination_directory.path().join("target");
                    let alias = source_directory.path().join("alias");
                    std::fs::write(&source_path, b"SOURCE!").unwrap();
                    std::fs::write(&destination_path, b"OLDOLD!").unwrap();
                    std::fs::set_permissions(
                        &destination_path,
                        std::fs::Permissions::from_mode(0o644),
                    )
                    .unwrap();
                    let time = SystemTime::UNIX_EPOCH + Duration::new(12, 123);
                    filetime::set_file_mtime(
                        &source_path,
                        filetime::FileTime::from_system_time(time),
                    )
                    .unwrap();
                    std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(mode))
                        .unwrap();
                    let old_time = SystemTime::UNIX_EPOCH + Duration::new(99, 456);
                    filetime::set_file_mtime(
                        &destination_path,
                        filetime::FileTime::from_system_time(old_time),
                    )
                    .unwrap();
                    xattr::set(&destination_path, "user.sy-old-only", b"retained").unwrap();
                    if shared {
                        std::fs::hard_link(&destination_path, &alias).unwrap();
                    }
                    let old = file(
                        crate::endpoint::local_entry_scan::local_entry_stream(
                            destination_directory.path().into(),
                            ScanRequest::default(),
                        ),
                        "target",
                    )
                    .await;
                    let old_stat = std::fs::metadata(&destination_path).unwrap();
                    let bound = crate::rooted_fs::operand::BoundSource::open_local(
                        source_path.clone(),
                        false,
                    )
                    .await
                    .unwrap();
                    let root = SourceRoot::from_rooted(bound.rooted).unwrap();
                    let mut observed = file(
                        root.selected_entries(
                            RelativePath::new("file").unwrap(),
                            ScanRequest::default(),
                            false,
                        ),
                        "file",
                    )
                    .await;
                    let mut native_destination =
                        LocalEndpoint::new(destination_directory.path().into());
                    if matches!(placement, Placement::Native) {
                        let effects =
                            crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(&root)
                                .await
                                .unwrap();
                        let (qualified, namespace) = native_destination
                            .with_namespace_qualification()
                            .await
                            .unwrap();
                        namespace.seal().await.unwrap();
                        native_destination =
                            qualified.with_local_source_effects(effects).await.unwrap();
                    }
                    let connected = if !matches!(placement, Placement::Native) {
                        let config = RouterConfig {
                            max_active_streams: 1,
                            ..Default::default()
                        };
                        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                        let (cr, cw) = tokio::io::split(client_io);
                        let (sr, sw) = tokio::io::split(server_io);
                        let server =
                            tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                        let (operation, path) = if matches!(placement, Placement::ConnectedSource) {
                            (Operation::Pull, source_directory.path())
                        } else {
                            (Operation::Push, destination_directory.path())
                        };
                        let client = ClientRemoteSession::connect(
                            cr,
                            cw,
                            match operation {
                                crate::protocol::Operation::Pull => {
                                    crate::remote::operand::SessionQuery::Source {
                                        path,
                                        contents: true,
                                        intent: Default::default(),
                                    }
                                }
                                operation => crate::remote::operand::SessionQuery::Destination {
                                    path,
                                    source: crate::rooted_fs::operand::SourceShape::Directory {
                                        basename: None,
                                    },
                                    preview: operation == crate::protocol::Operation::PreviewPush,
                                    intent: Default::default(),
                                },
                            },
                            config,
                        )
                        .await
                        .unwrap();
                        let remote = client.request_handle();
                        if matches!(placement, Placement::ConnectedDestination) {
                            let namespace = remote.begin_namespace_qualification().await.unwrap();
                            namespace
                                .qualify(crate::engine::namespace::NamespaceParent::Root)
                                .await
                                .unwrap();
                            namespace.seal().await.unwrap();
                        } else {
                            observed =
                                file(remote.scan(ScanRequest::default()).await.unwrap(), "file")
                                    .await;
                        }
                        Some((client, remote, server))
                    } else {
                        None
                    };
                    observed.unix_mode = Some(0o777);
                    observed.modified = Timestamp::new(999, 0).unwrap();
                    let source = match &connected {
                        Some((_, remote, _)) if matches!(placement, Placement::ConnectedSource) => {
                            Source::Connected(ConnectedSource { remote })
                        }
                        _ => Source::Native(&root),
                    };
                    let destination = match &connected {
                        Some((_, remote, _))
                            if matches!(placement, Placement::ConnectedDestination) =>
                        {
                            Destination::Connected(ConnectedDestination { remote })
                        }
                        _ => Destination::Native(&native_destination),
                    };
                    let admission = Arc::new(PublicationAdmission::default());
                    let prepared = tokio::time::timeout(
                        Duration::from_secs(5),
                        prepare(
                            source,
                            destination,
                            &observed,
                            &old,
                            MetadataOptions {
                                admission: Arc::clone(&admission),
                                capture: Default::default(),
                                policy: ExecutionPolicy {
                                    preserve_permissions: true,
                                    preserve_times: true,
                                },
                            },
                        ),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    assert_eq!(
                        crate::endpoint::local_identity::metadata_identity(
                            &std::fs::metadata(&destination_path).unwrap(),
                            EntryKind::File
                        ),
                        old.identity,
                        "preparation changed DEST: {placement:?}/{shared}/{mode:o}"
                    );
                    assert_eq!(
                        std::fs::read_dir(destination_directory.path())
                            .unwrap()
                            .count(),
                        1
                    );
                    // The SOURCE input is closed. Mutating it must neither veto
                    // publication nor refresh the captured mode/time.
                    std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o777))
                        .unwrap();
                    let edited_time = SystemTime::UNIX_EPOCH + Duration::new(42, 789);
                    filetime::set_file_mtime(
                        &source_path,
                        filetime::FileTime::from_system_time(edited_time),
                    )
                    .unwrap();
                    match completion {
                        Completion::Publish => {
                            let completed =
                                tokio::time::timeout(Duration::from_secs(5), prepared.publish())
                                    .await
                                    .unwrap()
                                    .unwrap();
                            let actual = std::fs::metadata(&destination_path).unwrap();
                            assert_eq!(
                                Some(completed.identity),
                                crate::endpoint::local_identity::metadata_identity(
                                    &actual,
                                    EntryKind::File
                                )
                            );
                            assert_eq!(actual.mode() & 0o7777, mode);
                            assert_eq!(actual.modified().unwrap(), time);
                            assert_eq!(actual.nlink(), 1);
                            if shared {
                                assert_ne!(actual.ino(), old_stat.ino());
                            }
                            if shared {
                                let retained = std::fs::metadata(&alias).unwrap();
                                assert_eq!(retained.ino(), old_stat.ino());
                                assert_eq!(retained.mode() & 0o7777, 0o644);
                                assert_eq!(retained.modified().unwrap(), old_time);
                                assert_eq!(std::fs::read(&alias).unwrap(), b"OLDOLD!");
                                assert_eq!(
                                    xattr::get(&alias, "user.sy-old-only").unwrap().unwrap(),
                                    b"retained"
                                );
                            }
                            std::fs::set_permissions(
                                &destination_path,
                                std::fs::Permissions::from_mode(0o600),
                            )
                            .unwrap();
                        }
                        Completion::Discard => drop(prepared),
                        Completion::Cancel => {
                            admission.close();
                            assert!(matches!(
                                prepared.publish().await,
                                Err(MetadataError::Admission(
                                    crate::rooted_fs::RootedFsError::CommitCancelled
                                ))
                            ));
                        }
                    }
                    if !matches!(completion, Completion::Publish) {
                        assert_eq!(
                            crate::endpoint::local_identity::metadata_identity(
                                &std::fs::metadata(&destination_path).unwrap(),
                                EntryKind::File
                            ),
                            old.identity
                        );
                    }
                    assert_eq!(std::fs::read(&destination_path).unwrap(), b"OLDOLD!");
                    assert_eq!(
                        xattr::get(&destination_path, "user.sy-old-only")
                            .unwrap()
                            .unwrap(),
                        b"retained"
                    );
                    assert_eq!(
                        std::fs::read_dir(destination_directory.path())
                            .unwrap()
                            .count(),
                        1
                    );
                    assert_eq!(
                        std::fs::metadata(&source_path).unwrap().mode() & 0o7777,
                        0o777
                    );
                    assert_eq!(
                        std::fs::metadata(&source_path).unwrap().modified().unwrap(),
                        edited_time
                    );
                    assert_eq!(std::fs::read(&source_path).unwrap(), b"SOURCE!");
                    if let Some((client, _, server)) = connected {
                        drop(client);
                        tokio::time::timeout(Duration::from_secs(5), server)
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    }
                }
            }
        }
    }
}
