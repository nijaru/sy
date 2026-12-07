use super::*;
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};

struct CapturedTransfer {
    destination: tempfile::TempDir,
    client: FrameRouter,
    inbox: StreamInbox,
    server: tokio::task::JoinHandle<Result<TransferSummary>>,
}

async fn capture() -> CapturedTransfer {
    capture_scoped(None).await
}

async fn capture_scoped(scope: Option<crate::protocol::ResolvedOperand>) -> CapturedTransfer {
    capture_with_digest(scope, *blake3::hash(b"NEW").as_bytes()).await
}

async fn capture_with_digest(
    scope: Option<crate::protocol::ResolvedOperand>,
    digest: [u8; 32],
) -> CapturedTransfer {
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("file");
    std::fs::write(&target, b"OLD").unwrap();
    let old_identity = opened_identity(&std::fs::metadata(&target).unwrap()).unwrap();
    let rooted = RootedFs::open(destination.path().to_path_buf())
        .await
        .unwrap();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let config = RouterConfig {
        max_active_streams: 1,
        ..Default::default()
    };
    let mut server =
        FrameRouter::start(server_read, server_write, RouterRole::Server, config).unwrap();
    let server = tokio::spawn(async move {
        let incoming = server.incoming().recv().await.unwrap().unwrap();
        let scoped = scope.is_some();
        let result = serve_incoming_file_rooted(
            rooted,
            incoming,
            &server.sender(),
            crate::protocol::Platform::current().os,
            scope,
            cfg!(feature = "acl"),
        )
        .await;
        if scoped {
            if result.is_ok() {
                server.finish().await.unwrap();
            } else {
                server.shutdown().await.unwrap();
            }
        }
        result
    });
    let client = FrameRouter::start(client_read, client_write, RouterRole::Client, config).unwrap();
    let sender = client.sender();
    let mut inbox = sender.open_stream().unwrap();
    let id = inbox.stream_id();
    for frame in [
        Frame::new(
            FrameKind::FileBegin,
            FrameFlags::empty(),
            id,
            WireFileBegin::delta(
                encode_relative_path(std::path::Path::new("file")).unwrap(),
                3,
                WireFileBasis::new(3, *old_identity.as_bytes()),
            )
            .encode()
            .unwrap(),
        )
        .unwrap(),
        Frame::new(
            FrameKind::Data,
            FrameFlags::empty(),
            id,
            Bytes::from_static(b"NEW"),
        )
        .unwrap(),
        Frame::new(
            FrameKind::FileEnd,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            id,
            WireFileEnd::new(3, digest).encode().unwrap(),
        )
        .unwrap(),
    ] {
        sender.send(frame).await.unwrap();
    }
    if digest == *blake3::hash(b"NEW").as_bytes() {
        let captured = inbox.recv().await.unwrap().unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"OLD",
            "capture published before permission"
        );
        assert_eq!(
            opened_identity(&std::fs::metadata(&target).unwrap()).unwrap(),
            old_identity
        );
        assert_eq!(captured.frame().kind(), FrameKind::FileReady);
        assert_eq!(captured.frame().stream_id(), id);
        assert!(captured.frame().flags().is_empty());
        assert!(captured.frame().payload().is_empty());
    }
    CapturedTransfer {
        destination,
        client,
        inbox,
        server,
    }
}

#[tokio::test]
async fn ready_file_adoption_uses_one_registered_stream_and_preserves_scope_and_cleanup() {
    use crate::protocol::{ResolvedOperand, WireEntryKind, WireGroupMember, WirePath};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    for case in ["publish", "abort", "partial-abort", "scope", "changed-old"] {
        let scope = if case == "scope" {
            ResolvedOperand::Entry {
                name: WirePath::new(Bytes::from_static(b"file")).unwrap(),
            }
        } else {
            ResolvedOperand::Tree
        };
        let mut captured = capture_scoped(Some(scope)).await;
        let old =
            opened_identity(&std::fs::metadata(captured.destination.path().join("file")).unwrap())
                .unwrap();
        let file = PreparedRemoteFile {
            sender: captured.client.sender(),
            inbox: captured.inbox,
            path: RelativePath::new("file").unwrap(),
            summary: TransferSummary {
                file_size: 3,
                digest: *blake3::hash(b"NEW").as_bytes(),
                literal_bytes: 3,
                reused_bytes: 0,
            },
            // This test injects wire DATA, not a native SOURCE producer. Its
            // missing native evidence cannot authorize SOURCE retirement.
            copied_input: crate::endpoint::source_input::CopiedInput {
                input: crate::endpoint::source_input::ClosedInput {
                    version: None,
                    preservation: None,
                },
                digest: *blake3::hash(b"NEW").as_bytes(),
            },
        };
        let (mut group, _, _) = file.into_group().await.unwrap();
        assert!(
            captured.client.sender().open_stream().is_err(),
            "adoption lost its single stream reservation"
        );
        group
            .declare(WireGroupMember {
                ordinal: 0,
                path: encode_relative_path(Path::new("file")).unwrap(),
                observation: Some((WireEntryKind::File, *old.as_bytes())),
            })
            .await
            .unwrap();
        group
            .declare(WireGroupMember {
                ordinal: 1,
                path: encode_relative_path(Path::new("alias")).unwrap(),
                observation: None,
            })
            .await
            .unwrap();
        if case == "changed-old" {
            std::fs::write(captured.destination.path().join("foreign"), b"FOREIGN").unwrap();
            std::fs::rename(
                captured.destination.path().join("foreign"),
                captured.destination.path().join("file"),
            )
            .unwrap();
        }
        let prepared =
            tokio::time::timeout(std::time::Duration::from_secs(5), group.prepare_adopted())
                .await
                .unwrap();
        if matches!(case, "scope" | "changed-old") {
            assert!(prepared.is_err());
            drop(group);
            captured.client.shutdown().await.unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), captured.server)
                .await
                .unwrap()
                .unwrap();
            let Err(RemoteTransferError::Group(error)) = result else {
                panic!("missing typed adoption failure");
            };
            let error = error
                .downcast_ref::<crate::remote::group::GroupError>()
                .unwrap();
            if case == "scope" {
                assert!(
                    matches!(error, crate::remote::group::GroupError::Scope(_)),
                    "{error:?}"
                );
            } else {
                assert!(
                    matches!(
                        error,
                        crate::remote::group::GroupError::Transfer(RemoteTransferError::RootedFs(
                            _
                        )) | crate::remote::group::GroupError::Rooted(_)
                    ),
                    "{error:?}"
                );
            }
            assert_eq!(
                std::fs::read(captured.destination.path().join("file")).unwrap(),
                if case == "scope" {
                    b"OLD" as &[u8]
                } else {
                    b"FOREIGN"
                }
            );
        } else {
            prepared.unwrap();
            assert_eq!(
                std::fs::read(captured.destination.path().join("file")).unwrap(),
                b"OLD"
            );
            assert!(!captured.destination.path().join("alias").exists());
            if case == "abort" {
                group.abort().await.unwrap();
                assert_eq!(
                    std::fs::read(captured.destination.path().join("file")).unwrap(),
                    b"OLD"
                );
            } else if case == "partial-abort" {
                group.publish_next().await.unwrap();
                group.abort().await.unwrap();
                assert_eq!(
                    std::fs::read(captured.destination.path().join("file")).unwrap(),
                    b"NEW"
                );
                assert!(!captured.destination.path().join("alias").exists());
            } else {
                group.publish_next().await.unwrap();
                assert_eq!(
                    std::fs::read(captured.destination.path().join("file")).unwrap(),
                    b"NEW"
                );
                assert!(!captured.destination.path().join("alias").exists());
                group.publish_next().await.unwrap();
                let identity = group.finish().await.unwrap();
                for name in ["file", "alias"] {
                    let stat = std::fs::metadata(captured.destination.path().join(name)).unwrap();
                    assert_eq!(stat.nlink(), 2);
                    assert_eq!(opened_identity(&stat).unwrap(), identity);
                    assert_ne!(identity, old);
                    assert_eq!(
                        std::fs::read(captured.destination.path().join(name)).unwrap(),
                        b"NEW"
                    );
                }
            }
            captured.client.finish().await.unwrap();
            let served = tokio::time::timeout(std::time::Duration::from_secs(5), captured.server)
                .await
                .unwrap()
                .unwrap();
            if case == "partial-abort" {
                let Err(RemoteTransferError::Group(error)) = served else {
                    panic!("missing partial-publication failure");
                };
                assert!(matches!(
                    error.downcast_ref::<crate::remote::group::GroupError>(),
                    Some(crate::remote::group::GroupError::PartialPublication { published: 1, .. })
                ));
            } else {
                served.unwrap();
            }
        }
        assert!(!captured.destination.path().join("alias").exists() || case == "publish");
        assert_eq!(
            std::fs::read_dir(captured.destination.path())
                .unwrap()
                .count(),
            if case == "publish" { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn verified_capture_does_not_publish_without_a_publish_request() {
    let captured = capture().await;
    captured
        .client
        .sender()
        .send(
            Frame::new(
                FrameKind::Cancel,
                FrameFlags::empty(),
                captured.inbox.stream_id(),
                Bytes::new(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(captured.server.await.unwrap().is_err());
    assert_eq!(
        std::fs::read(captured.destination.path().join("file")).unwrap(),
        b"OLD"
    );
    assert_eq!(
        std::fs::read_dir(captured.destination.path())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn explicit_publication_completes_on_the_existing_saturated_stream() {
    let mut captured = capture().await;
    let sender = captured.client.sender();
    assert!(matches!(
        sender.open_stream(),
        Err(error) if matches!(error.as_ref(), crate::remote::router::RouterError::TooManyStreams(1))
    ));
    let id = captured.inbox.stream_id();
    sender
        .send(
            Frame::new(
                FrameKind::FilePublish,
                FrameFlags::empty(),
                id,
                Bytes::new(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let ack = receive_ack(&mut captured.inbox, id, &RelativePath::new("file").unwrap())
        .await
        .unwrap();
    let summary = captured.server.await.unwrap().unwrap();
    assert_eq!(summary.digest, *blake3::hash(b"NEW").as_bytes());
    let target = captured.destination.path().join("file");
    assert_eq!(std::fs::read(&target).unwrap(), b"NEW");
    assert_eq!(
        ack.identity(),
        *opened_identity(&std::fs::metadata(&target).unwrap())
            .unwrap()
            .as_bytes()
    );
    assert_eq!(
        std::fs::read_dir(captured.destination.path())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn late_destination_replacement_survives_a_publish_request() {
    let captured = capture().await;
    let target = captured.destination.path().join("file");
    let late = captured.destination.path().join("late");
    std::fs::write(&late, b"LATE").unwrap();
    std::fs::rename(late, &target).unwrap();
    let late_identity = opened_identity(&std::fs::metadata(&target).unwrap()).unwrap();
    captured
        .client
        .sender()
        .send(
            Frame::new(
                FrameKind::FilePublish,
                FrameFlags::empty(),
                captured.inbox.stream_id(),
                Bytes::new(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(captured.server.await.unwrap().is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"LATE");
    assert_eq!(
        opened_identity(&std::fs::metadata(&target).unwrap()).unwrap(),
        late_identity
    );
    assert_eq!(
        std::fs::read_dir(captured.destination.path())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn invalid_publication_controls_abort_private_capture() {
    for (kind, flags, payload) in [
        (
            FrameKind::FilePublish,
            FrameFlags::ACK_REQUIRED,
            Bytes::new(),
        ),
        (
            FrameKind::FilePublish,
            FrameFlags::empty(),
            Bytes::from_static(b"trailing"),
        ),
        (FrameKind::FileEnd, FrameFlags::empty(), Bytes::new()),
        (FrameKind::FileGroup, FrameFlags::ACK_REQUIRED, Bytes::new()),
        (
            FrameKind::FileGroup,
            FrameFlags::empty(),
            Bytes::from_static(b"trailing"),
        ),
        (FrameKind::FileGroup, FrameFlags::empty(), Bytes::new()),
    ] {
        let nonempty_payload = !payload.is_empty();
        let captured = capture().await;
        captured
            .client
            .sender()
            .send(Frame::new(kind, flags, captured.inbox.stream_id(), payload).unwrap())
            .await
            .unwrap();
        let error = captured.server.await.unwrap().unwrap_err();
        if kind == FrameKind::FileGroup {
            if !flags.is_empty() || nonempty_payload {
                assert!(matches!(error, RemoteTransferError::Router(_)), "{error:?}");
            } else {
                assert!(matches!(
                    error,
                    RemoteTransferError::PreservationUnavailable {
                        feature: "hardlinks"
                    }
                ));
            }
        }
        assert_eq!(
            std::fs::read(captured.destination.path().join("file")).unwrap(),
            b"OLD"
        );
        assert_eq!(
            std::fs::read_dir(captured.destination.path())
                .unwrap()
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn staged_digest_failure_reports_definite_refusal_with_native_cause() {
    let mut captured = capture_with_digest(None, [0; 32]).await;
    let path = RelativePath::new("file").unwrap();
    let stream = captured.inbox.stream_id();
    let refusal = receive_file_control(
        &mut captured.inbox,
        stream,
        FrameKind::FileReady,
        &[],
        Some(&path),
    )
    .await
    .unwrap_err();
    let cause = captured.server.await.unwrap().unwrap_err();
    assert!(matches!(cause, RemoteTransferError::DigestMismatch));
    assert!(matches!(refusal, RemoteTransferError::Peer(detail) if detail == cause.to_string()));
    assert_eq!(
        std::fs::read(captured.destination.path().join("file")).unwrap(),
        b"OLD"
    );
    assert_eq!(
        std::fs::read_dir(captured.destination.path())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn push_reports_post_publication_cleanup_failure_as_committed() {
    let captured = capture().await;
    let stage = std::fs::read_dir(captured.destination.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .expect("private stage is present during FileReady");
    // The namespace owner can publish the file but cannot remove this entry.
    let foreign = stage.join("foreign");
    std::fs::write(&foreign, b"keep").unwrap();
    let path = RelativePath::new("file").unwrap();
    let prepared = PreparedRemoteFile {
        sender: captured.client.sender(),
        inbox: captured.inbox,
        path: path.clone(),
        summary: TransferSummary {
            file_size: 3,
            digest: *blake3::hash(b"NEW").as_bytes(),
            literal_bytes: 3,
            reused_bytes: 0,
        },
        copied_input: crate::endpoint::source_input::CopiedInput {
            input: crate::endpoint::source_input::ClosedInput {
                version: None,
                preservation: None,
            },
            digest: *blake3::hash(b"NEW").as_bytes(),
        },
    };
    let reply = tokio::time::timeout(std::time::Duration::from_secs(3), prepared.publish())
        .await
        .unwrap()
        .unwrap_err();
    let worker = captured.server.await.unwrap().unwrap_err();
    assert!(matches!(
        (reply, worker),
        (
            RemoteTransferError::PublishedButFinalizationFailed { path: remote, detail },
            RemoteTransferError::PublishedButFinalizationFailed { path: local, detail: cause },
        ) if remote == path && local == path && detail == cause && cause.contains("private staging cleanup failed")
    ));
    assert_eq!(
        std::fs::read(captured.destination.path().join("file")).unwrap(),
        b"NEW"
    );
    assert_eq!(std::fs::read(foreign).unwrap(), b"keep");
}

#[tokio::test]
async fn publication_without_a_definite_result_is_unconfirmed() {
    // An empty-flag error can report uncertainty explicitly. Older peers
    // could use an unmarked Error|FINAL even after changing the destination.
    for flags in [None, Some(FrameFlags::empty()), Some(FrameFlags::FINAL)] {
        let (client_io, mut peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client_io);
        let router =
            FrameRouter::start(read, write, RouterRole::Client, RouterConfig::default()).unwrap();
        let sender = router.sender();
        let inbox = sender.open_stream().unwrap();
        let id = inbox.stream_id();
        let path = RelativePath::new("report").unwrap();
        let prepared = PreparedRemoteFile {
            sender,
            inbox,
            path: path.clone(),
            summary: TransferSummary {
                file_size: 0,
                digest: *blake3::hash(b"").as_bytes(),
                literal_bytes: 0,
                reused_bytes: 0,
            },
            copied_input: crate::endpoint::source_input::CopiedInput {
                input: crate::endpoint::source_input::ClosedInput {
                    version: None,
                    preservation: None,
                },
                digest: [0; 32],
            },
        };
        let (result, ()) = tokio::join!(prepared.publish(), async {
            let request = crate::protocol::read_frame(&mut peer).await.unwrap();
            assert_eq!(request.kind(), FrameKind::FilePublish);
            assert_eq!(request.stream_id(), id);
            if let Some(flags) = flags {
                crate::protocol::write_frame(
                    &mut peer,
                    &Frame::new(FrameKind::Error, flags, id, "rename outcome uncertain").unwrap(),
                )
                .await
                .unwrap();
            }
            drop(peer);
        });
        let Err(RemoteTransferError::PublicationUnconfirmed {
            path: actual,
            source,
        }) = result
        else {
            panic!("publication result was definite");
        };
        assert_eq!(actual, path);
        if flags.is_some() {
            assert!(
                matches!(*source, RemoteTransferError::PeerPublication(ref detail) if detail == "rename outcome uncertain")
            );
        }
    }
}

#[tokio::test]
async fn transport_loss_after_capture_joins_cleanup_without_publication() {
    let captured = capture().await;
    drop((captured.inbox, captured.client));
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), captured.server)
            .await
            .expect("capture cleanup waited on a disconnected peer")
            .unwrap()
            .is_err()
    );
    assert_eq!(
        std::fs::read(captured.destination.path().join("file")).unwrap(),
        b"OLD"
    );
    assert_eq!(
        std::fs::read_dir(captured.destination.path())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn commit_slots_abort_waiting_stage_and_join_admitted_publication() {
    use crate::remote::data::DataChunk;
    use crate::remote::router::RouterError;
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use std::sync::Arc;
    use std::time::Duration;

    fn capture_ready(
        root: RootedFs,
        leaf: &str,
        pause: Option<PublicationPause>,
    ) -> population::ReadyReconstruction {
        let relative = RelativePath::new(leaf).unwrap();
        let mut prepared = prepare_reconstruction(root, &relative, None).unwrap();
        if let Some(pause) = pause {
            prepared.staged.pause_publication(pause);
        }
        let (tx, rx) = mpsc::channel(2);
        tx.try_send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
            .ok()
            .unwrap();
        tx.try_send(
            ReconstructionOp::End(WireFileEnd::new(3, *blake3::hash(b"new").as_bytes())).into(),
        )
        .ok()
        .unwrap();
        let begin = WireFileBegin::whole(encode_relative_path(relative.as_path()).unwrap(), 3);
        population::populate_reconstruction(prepared, begin, rx).unwrap()
    }

    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let (reached, admitted) = tokio::sync::oneshot::channel();
    let (resume, pause) = std::sync::mpsc::channel();
    let (active, waiting) = tokio::task::spawn_blocking(move || {
        let active = capture_ready(
            rooted.clone(),
            "active",
            Some(PublicationPause {
                point: PublicationPausePoint::AfterAdmission,
                reached,
                resume: pause,
            }),
        );
        let waiting = capture_ready(rooted, "waiting", None);
        (active, waiting)
    })
    .await
    .unwrap();

    let (io, _peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(io);
    let mut router =
        FrameRouter::start(read, write, RouterRole::Server, RouterConfig::default()).unwrap();
    let sender = router.sender();
    let slots = Arc::new(Semaphore::new(1));
    let worker = tokio::spawn({
        let sender = sender.clone();
        let slots = Arc::clone(&slots);
        async move { run_ready_commit(active, &sender, Some(&slots)).await }
    });
    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, admitted)
        .await
        .unwrap()
        .unwrap();
    let waiting = run_ready_commit(waiting, &sender, Some(&slots));
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    sender.fail(Arc::new(RouterError::WriterClosed));
    let result = tokio::time::timeout(deadline, &mut waiting).await;
    let slot_held = slots.available_permits() == 0;
    let worker_join_pending = !worker.is_finished();
    let still_private = std::fs::read_dir(root.path()).unwrap().count() == 1
        && !root.path().join("active").exists()
        && !root.path().join("waiting").exists();
    resume.send(()).unwrap();
    let (summary, proof) = tokio::time::timeout(deadline, worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = router.shutdown().await;
    assert!(
        matches!(result, Ok(Err(RemoteTransferError::Router(error))) if matches!(*error, RouterError::WriterClosed))
    );
    assert!(slot_held && worker_join_pending && still_private);
    assert_eq!(summary.file_size, 3);
    assert_eq!(proof.path, RelativePath::new("active").unwrap());
    assert_eq!(std::fs::read(root.path().join("active")).unwrap(), b"new");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn staged_create_refusal_reaches_pipelined_publish() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("file"), b"new").unwrap();
    std::fs::write(destination.path().join("file"), b"old").unwrap();
    let source_root = crate::endpoint::source_root::SourceRoot::open(source.path().into())
        .await
        .unwrap();
    let entry =
        futures::TryStreamExt::try_collect::<Vec<_>>(source_root.entries(Default::default()))
            .await
            .unwrap()
            .pop()
            .unwrap();
    let rooted = RootedFs::open(destination.path().into()).await.unwrap();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, sw) = tokio::io::split(server_io);
    let client = FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
    let mut server =
        FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
    let peer = crate::protocol::Platform::current().os;
    let server_task = tokio::spawn(async move {
        let incoming = server.incoming().recv().await.unwrap().unwrap();
        let error =
            serve_incoming_file_rooted(rooted, incoming, &server.sender(), peer, None, false)
                .await
                .unwrap_err();
        let _ = server.shutdown().await;
        error
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        send_file_transfer(
            &client.sender(),
            source_root,
            entry,
            TransferDestination::create(RelativePath::new("file").unwrap()),
            TransferMetadata::default(),
            peer,
            TransferStreamPolicy::default(),
        )
        .await?
        .publish()
        .await
    })
    .await
    .unwrap();
    let server_error = server_task.await.unwrap();
    assert!(matches!(
        server_error,
        RemoteTransferError::UnexpectedDestination { .. }
    ));
    assert!(
        matches!(result, Err(RemoteTransferError::Peer(ref detail)) if *detail == server_error.to_string()),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read(destination.path().join("file")).unwrap(),
        b"old"
    );
}
