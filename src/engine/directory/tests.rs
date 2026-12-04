use super::*;
use crate::endpoint::connected::{ConnectedDestination, ConnectedSource};
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::namespace::{NamespaceParent, NamespaceQualification};
use crate::engine::scan::ScanRequest;
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

fn observation(path: &Path) -> (u64, u32, i64, i64) {
    let stat = std::fs::metadata(path).unwrap();
    (
        stat.ino(),
        stat.mode() & 0o7777,
        stat.mtime(),
        stat.mtime_nsec(),
    )
}
fn edit_source(path: &Path, name: &str) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    xattr::set(path, name, b"later").unwrap();
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(99, 0)).unwrap();
}
async fn qualify(namespace: &dyn NamespaceQualification, target: &RelativePath) {
    namespace.qualify(NamespaceParent::Root).await.unwrap();
    namespace
        .qualify(NamespaceParent::Directory(target.clone()))
        .await
        .unwrap();
    namespace.seal().await.unwrap();
}

#[tokio::test]
async fn directory_setup_and_finalization_are_mapped_readless_and_cancellable_in_all_placements() {
    for placement in 0..3 {
        for finalize in [false, true] {
            for completion in 0..3 {
                let source_dir = tempfile::tempdir().unwrap();
                let destination_dir = tempfile::tempdir().unwrap();
                let input = source_dir.path().join("source");
                let output = destination_dir.path().join("target");
                let target = RelativePath::new("target").unwrap();
                let name = if cfg!(target_os = "linux") {
                    "user.sy-directory"
                } else {
                    "sy-directory"
                };
                std::fs::create_dir(&input).unwrap();
                xattr::set(&input, name, b"captured").unwrap();
                std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o500)).unwrap();
                filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(12, 123))
                    .unwrap();
                let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
                let mut candidate = root
                    .entries(ScanRequest::default())
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap()
                    .pop()
                    .unwrap();
                let mut endpoint = LocalEndpoint::new(destination_dir.path().into());
                if placement == 0 {
                    let (qualified, namespace) =
                        endpoint.with_namespace_qualification().await.unwrap();
                    qualify(namespace.as_ref(), &target).await;
                    endpoint = qualified;
                }
                let connected = if placement != 0 {
                    let config = RouterConfig {
                        max_active_streams: 1,
                        ..Default::default()
                    };
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client_io);
                    let (sr, sw) = tokio::io::split(server_io);
                    let server =
                        tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                    let (operation, path) = if placement == 1 {
                        (Operation::Pull, source_dir.path())
                    } else {
                        (Operation::Push, destination_dir.path())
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
                                assume_exclusive_destination: false,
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
                    if placement == 1 {
                        candidate = remote
                            .scan(ScanRequest::default())
                            .await
                            .unwrap()
                            .try_collect::<Vec<_>>()
                            .await
                            .unwrap()
                            .pop()
                            .unwrap();
                    } else {
                        let namespace = remote.begin_namespace_qualification().await.unwrap();
                        qualify(namespace.as_ref(), &target).await;
                    }
                    Some((client, remote, server))
                } else {
                    None
                };
                candidate.unix_mode = Some(0o777);
                candidate.modified = Timestamp::UNIX_EPOCH;
                let source = || match &connected {
                    Some((_, remote, _)) if placement == 1 => {
                        Source::Connected(ConnectedSource { remote })
                    }
                    _ => Source::Native(&root),
                };
                let destination = || match &connected {
                    Some((_, remote, _)) if placement == 2 => {
                        Destination::Connected(ConnectedDestination { remote })
                    }
                    _ => Destination::Native(&endpoint),
                };
                let admission = Arc::new(PublicationAdmission::default());
                let options = || DirectoryOptions {
                    admission: Arc::clone(&admission),
                    capture: CaptureRequest {
                        preservation: crate::endpoint::io::PreservationRequest {
                            xattrs: true,
                            acl: cfg!(feature = "acl"),
                        },
                        flags: false,
                    },
                };
                let create = tokio::time::timeout(
                    Duration::from_secs(5),
                    prepare_create(
                        source(),
                        destination(),
                        &candidate,
                        &target,
                        false,
                        options(),
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(
                    !output.exists(),
                    "directory creation preceded explicit publication"
                );
                let before = if finalize {
                    let identity = create.publish().await.unwrap();
                    let before = observation(&output);
                    assert_eq!(
                        before.1 & 0o700,
                        0o700,
                        "new directory lacks working permissions"
                    );
                    let metadata = FinalizeMetadata {
                        path: target.clone(),
                        source_path: candidate.path.clone(),
                        source_identity: candidate.identity.unwrap(),
                        target: DirectoryTarget::Observed(identity),
                        preserve_source: true,
                        unix_mode: Some(ModeIntent::Source),
                        modified: Some(TimeIntent::Source),
                    };
                    let prepared = tokio::time::timeout(
                        Duration::from_secs(5),
                        prepare_finalize(source(), destination(), metadata, options()),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    assert_eq!(observation(&output), before);
                    assert!(xattr::get(&output, name).unwrap().is_none());
                    edit_source(&input, name);
                    match completion {
                        0 => {
                            tokio::time::timeout(Duration::from_secs(5), prepared.publish())
                                .await
                                .unwrap()
                                .unwrap();
                        }
                        1 => drop(prepared),
                        _ => {
                            admission.close();
                            assert!(matches!(
                                prepared.publish().await,
                                Err(DirectoryError::Admission(
                                    crate::rooted_fs::RootedFsError::CommitCancelled
                                ))
                            ));
                        }
                    }
                    Some(before)
                } else {
                    edit_source(&input, name);
                    match completion {
                        0 => {
                            tokio::time::timeout(Duration::from_secs(5), create.publish())
                                .await
                                .unwrap()
                                .unwrap();
                        }
                        1 => drop(create),
                        _ => {
                            admission.close();
                            assert!(matches!(
                                create.publish().await,
                                Err(DirectoryError::Admission(
                                    crate::rooted_fs::RootedFsError::CommitCancelled
                                ))
                            ));
                        }
                    }
                    None
                };
                if finalize && completion == 0 {
                    let (_, mode, seconds, nanos) = observation(&output);
                    assert_eq!((mode, seconds, nanos), (0o500, 12, 123));
                    assert_eq!(xattr::get(&output, name).unwrap().unwrap(), b"captured");
                } else if let Some(before) = before {
                    assert_eq!(observation(&output), before);
                    assert!(xattr::get(&output, name).unwrap().is_none());
                } else if completion == 0 {
                    assert_eq!(observation(&output).1 & 0o700, 0o700);
                } else {
                    assert!(!output.exists());
                }
                assert_eq!(
                    std::fs::read_dir(destination_dir.path()).unwrap().count(),
                    usize::from(finalize || completion == 0)
                );
                assert_eq!(observation(&input).1, 0o700);
                assert_eq!(observation(&input).2, 99);
                assert_eq!(xattr::get(&input, name).unwrap().unwrap(), b"later");
                // Leave the disposable fixture removable after a successful
                // final mode that deliberately removed its owner-write bit.
                if output.exists() {
                    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                if let Some((client, remote, server)) = connected {
                    drop(remote);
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

#[tokio::test]
async fn fused_native_directories_verify_source_and_observe_run_cancellation() {
    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(source_dir.path().join("source")).unwrap();
    let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
    let mut candidate = root
        .entries(ScanRequest::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let target = RelativePath::new("target").unwrap();
    let (endpoint, namespace) = LocalEndpoint::new(destination_dir.path().into())
        .with_namespace_qualification()
        .await
        .unwrap();
    qualify(namespace.as_ref(), &target).await;
    let admission = Arc::new(PublicationAdmission::default());
    let options = || DirectoryOptions {
        admission: admission.clone(),
        capture: CaptureRequest::default(),
    };
    std::fs::rename(
        source_dir.path().join("source"),
        source_dir.path().join("old"),
    )
    .unwrap();
    std::fs::create_dir(source_dir.path().join("source")).unwrap();
    assert!(create(
        Source::Native(&root),
        Destination::Native(&endpoint),
        &candidate,
        &target,
        false,
        options()
    )
    .await
    .is_err());
    assert!(!destination_dir.path().join("target").exists());
    candidate = root
        .entries(ScanRequest::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.path == RelativePath::new("source").unwrap())
        .unwrap();
    let expected = create(
        Source::Native(&root),
        Destination::Native(&endpoint),
        &candidate,
        &target,
        false,
        options(),
    )
    .await
    .unwrap();
    let record = FinalizeMetadata {
        path: target.clone(),
        source_path: candidate.path.clone(),
        source_identity: candidate.identity.unwrap(),
        target: DirectoryTarget::Observed(expected),
        preserve_source: true,
        unix_mode: Some(ModeIntent::Source),
        modified: Some(TimeIntent::Source),
    };
    finalize(
        Source::Native(&root),
        Destination::Native(&endpoint),
        record.clone(),
        options(),
    )
    .await
    .unwrap();
    assert_eq!(
        observation(&source_dir.path().join("source")).1,
        observation(&destination_dir.path().join("target")).1
    );
    let before = observation(&destination_dir.path().join("target"));
    std::fs::rename(
        source_dir.path().join("source"),
        source_dir.path().join("later"),
    )
    .unwrap();
    std::fs::create_dir(source_dir.path().join("source")).unwrap();
    assert!(finalize(
        Source::Native(&root),
        Destination::Native(&endpoint),
        record.clone(),
        options()
    )
    .await
    .is_err());
    assert_eq!(observation(&destination_dir.path().join("target")), before);
    admission.close();
    assert!(finalize(
        Source::Native(&root),
        Destination::Native(&endpoint),
        record,
        options()
    )
    .await
    .is_err());
    assert_eq!(observation(&destination_dir.path().join("target")), before);
}
