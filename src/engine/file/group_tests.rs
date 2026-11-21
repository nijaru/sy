use super::*;
use crate::endpoint::connected::ConnectedSource;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::domain::EntryKind;
use crate::engine::namespace::NamespaceParent;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

async fn entry(stream: crate::engine::reconcile::EntryStream) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(Entry::is_file)
        .unwrap()
}

#[tokio::test]
async fn captured_push_adopts_original_group_after_source_edit_and_joins_abort() {
    use crate::endpoint::connected::ConnectedDestination;
    use crate::protocol::{WireEntryKind, WireGroupMember};
    for delta in [false, true] {
        for completion in 0..3 {
            let source_dir = tempfile::tempdir().unwrap();
            let destination_dir = tempfile::tempdir().unwrap();
            let size = if delta {
                crate::engine::file::DEFAULT_DELTA_MIN_SIZE as usize + 1
            } else {
                64
            };
            let bytes = vec![b'n'; size];
            let mut old_bytes = bytes.clone();
            old_bytes[0] = b'o';
            let input = source_dir.path().join("input");
            std::fs::write(&input, &bytes).unwrap();
            std::fs::write(destination_dir.path().join("a"), &old_bytes).unwrap();
            let config = RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            };
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
            let client = ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Destination {
                    path: destination_dir.path(),
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: false,
                    intent: Default::default(),
                },
                config,
            )
            .await
            .unwrap();
            let remote = client.request_handle();
            let old = entry(remote.scan(Default::default()).await.unwrap()).await;
            let namespace = remote.begin_namespace_qualification().await.unwrap();
            namespace.qualify(NamespaceParent::Root).await.unwrap();
            namespace.seal().await.unwrap();
            let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
            let candidate = entry(root.entries(Default::default())).await;
            let file = tokio::time::timeout(
                Duration::from_secs(5),
                prepare_file(
                    Source::Native(&root),
                    Destination::Connected(ConnectedDestination { remote: &remote }),
                    FilePlan {
                        source: &candidate,
                        destination_path: &old.path,
                        old: Some(&old),
                        metadata: MetadataIntent::default(),
                    },
                    FileOptions {
                        run_admission: Arc::new(Default::default()),
                        capture: Default::default(),
                        verify: true,
                        remove_source_files: false,
                        follow_symlinks: false,
                        hardlinks: false,
                        delta_min_size: crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
                        delta_limits: Default::default(),
                        compression: None,
                        rate_limiter: None,
                    },
                    None,
                ),
            )
            .await
            .unwrap();
            let file = match file {
                Ok(file) => file,
                Err(error) => {
                    drop(remote);
                    drop(client);
                    let server = tokio::time::timeout(Duration::from_secs(5), server).await;
                    panic!("{error:?}; server: {server:?}");
                }
            };
            std::fs::write(&input, b"changed after capture").unwrap();
            let after_edit = std::fs::metadata(&input).unwrap();
            let (mut group, summary, _) = file.into_connected_group().await.unwrap();
            assert_eq!(summary.file_size, size as u64);
            if delta {
                assert!(summary.reused_bytes > 0);
            }
            if completion == 2 {
                tokio::time::timeout(Duration::from_secs(5), group.abort())
                    .await
                    .unwrap()
                    .unwrap();
            } else {
                group
                    .declare(WireGroupMember {
                        ordinal: 0,
                        path: crate::remote::path::encode_relative_path(old.path.as_path())
                            .unwrap(),
                        observation: Some((WireEntryKind::File, *old.identity.unwrap().as_bytes())),
                    })
                    .await
                    .unwrap();
                group
                    .declare(WireGroupMember {
                        ordinal: 1,
                        path: crate::remote::path::encode_relative_path(std::path::Path::new("b"))
                            .unwrap(),
                        observation: None,
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), group.prepare_adopted())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    std::fs::read(destination_dir.path().join("a")).unwrap(),
                    old_bytes
                );
                if completion == 1 {
                    group.abort().await.unwrap();
                } else {
                    group.publish_next().await.unwrap();
                    group.publish_next().await.unwrap();
                    let proof = group.finish().await.unwrap();
                    for name in ["a", "b"] {
                        let output = destination_dir.path().join(name);
                        assert_eq!(std::fs::read(&output).unwrap(), bytes);
                        let stat = std::fs::metadata(output).unwrap();
                        assert_eq!(stat.nlink(), 2);
                        assert_eq!(
                            crate::endpoint::local_identity::metadata_identity(
                                &stat,
                                EntryKind::File
                            )
                            .unwrap(),
                            proof
                        );
                        assert_ne!(
                            (stat.dev(), stat.ino()),
                            (after_edit.dev(), after_edit.ino())
                        );
                    }
                }
            }
            if completion != 0 {
                assert_eq!(
                    std::fs::read(destination_dir.path().join("a")).unwrap(),
                    old_bytes
                );
                assert!(!destination_dir.path().join("b").exists());
            }
            assert_eq!(
                std::fs::read_dir(destination_dir.path()).unwrap().count(),
                if completion == 0 { 2 } else { 1 }
            );
            assert_eq!(std::fs::read(&input).unwrap(), b"changed after capture");
            let now = std::fs::metadata(&input).unwrap();
            assert_eq!(
                (
                    now.dev(),
                    now.ino(),
                    now.nlink(),
                    now.mode(),
                    now.len(),
                    now.mtime(),
                    now.mtime_nsec(),
                    now.ctime(),
                    now.ctime_nsec()
                ),
                (
                    after_edit.dev(),
                    after_edit.ino(),
                    after_edit.nlink(),
                    after_edit.mode(),
                    after_edit.len(),
                    after_edit.mtime(),
                    after_edit.mtime_nsec(),
                    after_edit.ctime(),
                    after_edit.ctime_nsec()
                )
            );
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

#[tokio::test]
async fn captured_file_adopts_original_group_anchor_without_reopening_source_or_losing_delta() {
    for connected_source in [false, true] {
        for delta in [false, true] {
            for completion in 0..3 {
                let source_dir = tempfile::tempdir().unwrap();
                let destination_dir = tempfile::tempdir().unwrap();
                let size = if delta {
                    crate::engine::file::DEFAULT_DELTA_MIN_SIZE as usize + 1
                } else {
                    64
                };
                let bytes = vec![b'n'; size];
                let mut old_bytes = bytes.clone();
                old_bytes[0] = b'o';
                let input = source_dir.path().join("input");
                let output = destination_dir.path().join("a");
                std::fs::write(&input, &bytes).unwrap();
                std::fs::write(&output, &old_bytes).unwrap();
                let old = entry(crate::endpoint::local_entry_scan::local_entry_stream(
                    destination_dir.path().into(),
                    Default::default(),
                ))
                .await;
                let source_root = SourceRoot::open(source_dir.path().into()).await.unwrap();
                let mut candidate = entry(source_root.entries(Default::default())).await;
                let mut endpoint = LocalEndpoint::new(destination_dir.path().into());
                if !connected_source {
                    let effects = crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(
                        &source_root,
                    )
                    .await
                    .unwrap();
                    let (qualified, namespace) =
                        endpoint.with_namespace_qualification().await.unwrap();
                    namespace.qualify(NamespaceParent::Root).await.unwrap();
                    namespace.seal().await.unwrap();
                    endpoint = qualified.with_local_source_effects(effects).await.unwrap();
                }
                let connected = if connected_source {
                    let config = RouterConfig {
                        max_active_streams: 1,
                        ..Default::default()
                    };
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client_io);
                    let (sr, sw) = tokio::io::split(server_io);
                    let server =
                        tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                    let client = ClientRemoteSession::connect(
                        cr,
                        cw,
                        crate::remote::operand::SessionQuery::Source {
                            path: source_dir.path(),
                            contents: true,
                            intent: Default::default(),
                        },
                        config,
                    )
                    .await
                    .unwrap();
                    let remote = client.request_handle();
                    candidate = entry(remote.scan(Default::default()).await.unwrap()).await;
                    Some((client, remote, server))
                } else {
                    None
                };
                let source = match &connected {
                    Some((_, remote, _)) => Source::Connected(ConnectedSource { remote }),
                    None => Source::Native(&source_root),
                };
                let admission =
                    Arc::new(crate::endpoint::publication::PublicationAdmission::default());
                let prepared = tokio::time::timeout(
                    Duration::from_secs(5),
                    prepare_file(
                        source,
                        Destination::Native(&endpoint),
                        FilePlan {
                            source: &candidate,
                            destination_path: &old.path,
                            old: Some(&old),
                            metadata: MetadataIntent::default(),
                        },
                        FileOptions {
                            run_admission: Arc::clone(&admission),
                            capture: Default::default(),
                            verify: true,
                            remove_source_files: false,
                            follow_symlinks: false,
                            hardlinks: false,
                            delta_min_size: crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
                            delta_limits: Default::default(),
                            compression: None,
                            rate_limiter: None,
                        },
                        None,
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                let DestinationStage::Native { file, summary, .. } = prepared.stage else {
                    unreachable!()
                };
                assert_eq!(summary.file_size, size as u64);
                if connected_source && delta {
                    assert!(
                        summary.reused_bytes > 0,
                        "group adoption flattened real PULL delta"
                    );
                }
                assert_eq!(std::fs::read(&output).unwrap(), old_bytes);
                // This invalidates both a byte owner and any late SOURCE-name
                // validation. Only captured DEST state may survive adoption.
                std::fs::write(&input, b"changed after capture").unwrap();
                let source_after = std::fs::metadata(&input).unwrap();
                let (owner, flags) =
                    tokio::time::timeout(Duration::from_secs(5), file.into_native_group())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), old_bytes);
                let rooted = endpoint.rooted_fs(false).await.unwrap();
                let expected = old.identity.unwrap();
                if completion == 2 {
                    admission.close();
                }
                tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || {
                        let mut owner = owner;
                        let a = RelativePath::new("a").unwrap();
                        let b = RelativePath::new("b").unwrap();
                        if completion == 1 {
                            owner.abort_blocking().unwrap();
                            return;
                        }
                        let result = owner.publish_member_blocking(
                            &a,
                            ExpectedDestination::Unchanged(expected),
                            &admission,
                            || rooted.verify_root_path_blocking(),
                        );
                        if completion == 2 {
                            assert!(
                                matches!(
                                    result,
                                    Err(crate::rooted_fs::RootedFsError::CommitCancelled)
                                ),
                                "{result:?}"
                            );
                            owner.abort_blocking().unwrap();
                            return;
                        }
                        result.unwrap();
                        owner
                            .publish_member_blocking(
                                &b,
                                ExpectedDestination::Absent,
                                &admission,
                                || rooted.verify_root_path_blocking(),
                            )
                            .unwrap();
                        let finalized = owner.finish_blocking(a.clone(), flags, admission).unwrap();
                        assert_eq!(finalized.member_count(), 2);
                        assert_eq!(
                            finalized.proof_for_member_blocking(&a).unwrap().identity,
                            finalized.proof_for_member_blocking(&b).unwrap().identity
                        );
                    }),
                )
                .await
                .unwrap()
                .unwrap();
                if completion == 0 {
                    assert_eq!(std::fs::read(&output).unwrap(), bytes);
                    assert_eq!(
                        std::fs::read(destination_dir.path().join("b")).unwrap(),
                        bytes
                    );
                    let a = std::fs::metadata(&output).unwrap();
                    let b = std::fs::metadata(destination_dir.path().join("b")).unwrap();
                    assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()));
                    assert_ne!((a.dev(), a.ino()), (source_after.dev(), source_after.ino()));
                    assert_eq!(a.nlink(), 2);
                } else {
                    assert_eq!(std::fs::read(&output).unwrap(), old_bytes);
                    assert!(!destination_dir.path().join("b").exists());
                    assert_eq!(
                        crate::endpoint::local_identity::metadata_identity(
                            &std::fs::metadata(&output).unwrap(),
                            EntryKind::File
                        ),
                        Some(expected)
                    );
                }
                assert_eq!(
                    std::fs::read_dir(destination_dir.path()).unwrap().count(),
                    if completion == 0 { 2 } else { 1 }
                );
                assert_eq!(std::fs::read(&input).unwrap(), b"changed after capture");
                let source_now = std::fs::metadata(&input).unwrap();
                assert_eq!(
                    (
                        source_now.ino(),
                        source_now.nlink(),
                        source_now.mtime(),
                        source_now.mtime_nsec(),
                        source_now.ctime(),
                        source_now.ctime_nsec()
                    ),
                    (
                        source_after.ino(),
                        source_after.nlink(),
                        source_after.mtime(),
                        source_after.mtime_nsec(),
                        source_after.ctime(),
                        source_after.ctime_nsec()
                    )
                );
                if let Some(receipt) = prepared.source_receipt {
                    if completion == 0 {
                        receipt.acknowledge().await.unwrap();
                    } else {
                        receipt.cancel().await;
                    }
                }
                if let Some((client, remote, server)) = connected {
                    if completion == 0 {
                        drop(remote);
                        drop(client);
                        tokio::time::timeout(Duration::from_secs(5), server)
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    } else {
                        let error = tokio::time::timeout(Duration::from_secs(5), server)
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap_err();
                        assert!(
                            matches!(error, crate::remote::serve::ServeError::Request(ref message) if message.contains("peer cancelled file fetch stream")),
                            "{error:?}"
                        );
                        drop(remote);
                        drop(client);
                    }
                }
            }
        }
    }
}
