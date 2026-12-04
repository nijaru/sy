use super::*;
use crate::endpoint::connected::ConnectedDestination;
use crate::endpoint::connected::ConnectedSource;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::scan::ScanRequest;
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;

async fn file(stream: crate::engine::reconcile::EntryStream) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(Entry::is_file)
        .unwrap()
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn followed_prepared_input_survives_later_data_or_link_count_changes() {
    use crate::engine::domain::EntryKind;
    use crate::rooted_fs::operand::{BoundSource, SourceShape};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    for unlink_alias in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let input_dir = fixture.path().join("source");
        let output_dir = fixture.path().join("destination");
        std::fs::create_dir(&input_dir).unwrap();
        std::fs::create_dir(&output_dir).unwrap();
        let target = fixture.path().join("actual-input");
        let alias = fixture.path().join("input-alias");
        let selected = input_dir.join("selected");
        let output = output_dir.join("output");
        std::fs::write(&target, b"captured").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&target, &alias).unwrap();
        symlink(&target, &selected).unwrap();
        let bound = BoundSource::open_local_following(selected.clone(), false)
            .await
            .unwrap();
        let SourceShape::Leaf { name } = bound.shape else {
            panic!("not selected")
        };
        let source = SourceRoot::from_rooted(bound.rooted).unwrap();
        let candidate = file(source.selected_entries(
            name,
            ScanRequest {
                follow_symlinks: true,
                ..Default::default()
            },
            false,
        ))
        .await;
        let (endpoint, namespace) = LocalEndpoint::new(output_dir.clone())
            .with_namespace_qualification()
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let destination_path = RelativePath::new("output").unwrap();
        let prepared = prepare_file(
            Source::Native(&source),
            Destination::Native(&endpoint),
            FilePlan {
                source: &candidate,
                destination_path: &destination_path,
                old: None,
                metadata: MetadataIntent::default(),
            },
            FileOptions {
                run_admission: Arc::new(
                    crate::endpoint::publication::PublicationAdmission::default(),
                ),
                capture: Default::default(),
                verify: true,
                remove_source_files: false,
                follow_symlinks: true,
                hardlinks: false,
                delta_min_size: crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
                delta_limits: Default::default(),
                compression: None,
                rate_limiter: None,
            },
            None,
        )
        .await
        .unwrap();
        assert!(!output.exists());
        if unlink_alias {
            std::fs::remove_file(&alias).unwrap();
        } else {
            std::fs::write(&target, b"changed after capture").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let changed = std::fs::metadata(&target).unwrap();
        let changed_identity =
            crate::endpoint::local_identity::metadata_identity(&changed, EntryKind::File);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), prepared.publish())
            .await
            .unwrap();
        if let Err(error) = result {
            panic!("closed input was vetoed: {error:?}");
        }
        assert_eq!(std::fs::read(&output).unwrap(), b"captured");
        assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o7777, 0o640);
        assert_ne!(std::fs::metadata(&output).unwrap().ino(), changed.ino());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            if unlink_alias {
                b"captured".as_slice()
            } else {
                b"changed after capture".as_slice()
            }
        );
        assert_eq!(
            crate::endpoint::local_identity::metadata_identity(
                &std::fs::metadata(&target).unwrap(),
                EntryKind::File
            ),
            changed_identity
        );
        assert_eq!(std::fs::read_link(&selected).unwrap(), target);
        assert_eq!(std::fs::read_dir(output_dir).unwrap().count(), 1);
    }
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
    Abort,
    Cancel,
}

#[tokio::test]
async fn common_preparation_is_private_readless_and_abortable_with_real_delta() {
    // This matrix checks preparation, not the production delta cutoff. Use
    // multiple real signature blocks without transferring 10 MiB per case.
    const DELTA_MIN: u64 = 128 * 1024;
    for placement in [
        Placement::Native,
        Placement::ConnectedSource,
        Placement::ConnectedDestination,
    ] {
        for delta in [false, true] {
            for completion in [Completion::Publish, Completion::Abort, Completion::Cancel] {
                let source_directory = tempfile::tempdir().unwrap();
                let destination_directory = tempfile::tempdir().unwrap();
                let size = if delta { DELTA_MIN as usize + 1 } else { 64 };
                let bytes = vec![b'n'; size];
                let mut old_bytes = bytes.clone();
                old_bytes[0] = b'o';
                let source_path = source_directory.path().join("file");
                let destination_path = destination_directory.path().join("file");
                std::fs::write(&source_path, &bytes).unwrap();
                std::fs::write(&destination_path, &old_bytes).unwrap();
                let old = file(crate::endpoint::local_entry_scan::local_entry_stream(
                    destination_directory.path().to_path_buf(),
                    ScanRequest::default(),
                ))
                .await;
                let root = SourceRoot::open(source_directory.path().to_path_buf())
                    .await
                    .unwrap();
                let native_destination =
                    LocalEndpoint::new(destination_directory.path().to_path_buf());
                let mut observed = file(root.entries(ScanRequest::default())).await;
                let connected = if !matches!(placement, Placement::Native) {
                    let config = RouterConfig {
                        max_active_streams: 1,
                        ..Default::default()
                    };
                    let (client, server) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client);
                    let (sr, sw) = tokio::io::split(server);
                    let server =
                        tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                    let (operation, path) = match placement {
                        Placement::ConnectedSource => (Operation::Pull, source_directory.path()),
                        Placement::ConnectedDestination => {
                            (Operation::Push, destination_directory.path())
                        }
                        _ => unreachable!(),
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
                    if matches!(placement, Placement::ConnectedDestination) {
                        let namespace = remote.begin_namespace_qualification().await.unwrap();
                        namespace
                            .qualify(crate::engine::namespace::NamespaceParent::Root)
                            .await
                            .unwrap();
                        namespace.seal().await.unwrap();
                    } else {
                        observed = file(remote.scan(ScanRequest::default()).await.unwrap()).await;
                    }
                    Some((client, remote, server))
                } else {
                    None
                };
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
                let admission =
                    Arc::new(crate::endpoint::publication::PublicationAdmission::default());
                let prepared = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    prepare_file(
                        source,
                        destination,
                        FilePlan {
                            source: &observed,
                            destination_path: &observed.path,
                            old: Some(&old),
                            metadata: MetadataIntent {
                                preserve_times: true,
                                ..Default::default()
                            },
                        },
                        FileOptions {
                            run_admission: Arc::clone(&admission),
                            capture: Default::default(),
                            verify: true,
                            remove_source_files: false,
                            follow_symlinks: false,
                            hardlinks: false,
                            delta_min_size: DELTA_MIN,
                            delta_limits: Default::default(),
                            compression: None,
                            rate_limiter: None,
                        },
                        None,
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    panic!("preparation stalled: {placement:?}/{delta}/{completion:?}")
                })
                .unwrap();
                assert_eq!(
                    std::fs::read(&destination_path).unwrap(),
                    old_bytes,
                    "preparation published {placement:?}/{delta}"
                );
                // Every byte producer is gone. Changing SOURCE now must neither
                // change captured bytes nor veto destination-only publication.
                std::fs::write(&source_path, b"changed after capture").unwrap();
                match completion {
                    Completion::Publish => {
                        let completed = prepared.publish().await.unwrap();
                        assert_eq!(completed.summary.file_size, size as u64);
                        if delta && !matches!(placement, Placement::Native) {
                            assert!(
                                completed.summary.reused_bytes > 0,
                                "delta was flattened for {placement:?}"
                            );
                        }
                        assert_eq!(std::fs::read(&destination_path).unwrap(), bytes);
                    }
                    Completion::Abort => {
                        tokio::time::timeout(std::time::Duration::from_secs(5), prepared.abort())
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(std::fs::read(&destination_path).unwrap(), old_bytes);
                    }
                    Completion::Cancel => {
                        admission.close();
                        let result = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            prepared.publish(),
                        )
                        .await
                        .unwrap();
                        assert!(
                            matches!(
                                result,
                                Err(FileError::Rooted(
                                    crate::rooted_fs::RootedFsError::CommitCancelled
                                ))
                            ),
                            "{placement:?}/{delta}: wrong cancellation result"
                        );
                        assert_eq!(std::fs::read(&destination_path).unwrap(), old_bytes);
                    }
                }
                assert_eq!(
                    std::fs::read_dir(destination_directory.path())
                        .unwrap()
                        .count(),
                    1,
                    "cleanup was not joined for {placement:?}/{delta}/{completion:?}"
                );
                assert_eq!(
                    std::fs::read(&source_path).unwrap(),
                    b"changed after capture"
                );
                if let Some((client, _, server)) = connected {
                    drop(client);
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                        .await
                        .unwrap()
                        .unwrap();
                }
            }
        }
    }
}
