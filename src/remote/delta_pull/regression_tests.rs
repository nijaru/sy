use super::*;
use crate::engine::domain::{EntryKind, Timestamp};
use crate::protocol::{read_frame, write_frame, Platform, WireFileEnd};
use crate::remote::router::{FrameRouter, RouterRole};
use crate::rooted_fs::{PublicationPause, PublicationPausePoint, RootedFs};
use bytes::Bytes;
use futures::TryStreamExt;
use std::time::Duration;

fn frame(kind: FrameKind, id: crate::protocol::StreamId, payload: Bytes) -> Frame {
    Frame::new(kind, FrameFlags::empty(), id, payload).unwrap()
}

fn old_entry(root: &std::path::Path) -> Entry {
    let metadata = std::fs::metadata(root.join("file")).unwrap();
    let mut old = Entry::file(
        RelativePath::new("file").unwrap(),
        metadata.len(),
        Timestamp::UNIX_EPOCH,
    );
    old.identity = crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File);
    old
}

#[tokio::test]
async fn queued_delta_requests_do_not_starve_admitted_uploads_or_completion_acks() {
    // Four requests share two basis builders and one session-wide batch
    // reservation. Speculation must leave the opener and ACK lanes available.
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("source");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file"), vec![b's'; 4096]).unwrap();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (sr, sw) = tokio::io::split(server_io);
    let config = crate::remote::router::RouterConfig {
        max_inbound_frames: 1,
        max_outbound_frames: 1,
        ..Default::default()
    };
    let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
    let (cr, cw) = tokio::io::split(client_io);
    let client = crate::remote::runtime::ClientRemoteSession::connect(
        cr,
        cw,
        crate::remote::operand::SessionQuery::Source {
            path: &root,
            contents: true,
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();
    let entries: Vec<_> = client
        .scan(crate::engine::scan::ScanRequest {
            metadata: crate::engine::scan::EntryMetadataRequest {
                identity: true,
                ..Default::default()
            },
            respect_gitignore: false,
            ..Default::default()
        })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let source = entries.iter().find(|entry| entry.is_file()).unwrap();
    let request = WireDeltaFetchRequest {
        source: WireFileFetchRequest::new(
            crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
            source.size,
            *source.identity.unwrap().as_bytes(),
            WireFetchCompression::None,
        ),
        block_size: SignatureBlockSize::new(4096).unwrap(),
        basis_size: 512 * 4096,
        basis_identity: [9; 32],
    };
    // Remote roots retain held-FD authority even after losing their spelling.
    // Subsequent SOURCE capture must not adopt a replacement at that spelling.
    std::fs::rename(&root, parent.path().join("held")).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file"), b"foreign").unwrap();
    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel(4);
    let (release, gate) = tokio::sync::watch::channel(false);
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let sender = client.sender();
        let ready_tx = ready_tx.clone();
        let mut gate = gate.clone();
        let request = request.clone();
        workers.spawn(async move {
            let _builder = sender.reserve_signature_builder().await.unwrap();
            let mut inbox = sender.open_stream().unwrap();
            let id = inbox.stream_id();
            sender
                .send(frame(
                    FrameKind::DeltaFetchRequest,
                    id,
                    request.encode().unwrap(),
                ))
                .await
                .unwrap();
            ready_tx.send(id).await.unwrap();
            gate.wait_for(|released| *released).await.unwrap();
            for _ in 0..2 {
                sender
                    .send_signature_batch(
                        id,
                        SignatureBatch::decode(Bytes::from_static(&[0; 5120])).unwrap(),
                    )
                    .await
                    .unwrap();
            }
            sender
                .send(frame(
                    FrameKind::SignatureEnd,
                    id,
                    WireSignatureEnd::new(512 * 4096, 512, [9; 32])
                        .unwrap()
                        .encode()
                        .unwrap(),
                ))
                .await
                .unwrap();
            let (metadata, flags) = crate::remote::fetch::receive_metadata(&mut inbox, 4096, false)
                .await
                .unwrap();
            assert_eq!(metadata.size, 4096);
            assert_eq!(flags, None);
            let mut bytes = Vec::new();
            loop {
                let received = inbox.recv().await.unwrap().unwrap();
                match received.frame().kind() {
                    FrameKind::Data => bytes.extend_from_slice(received.frame().payload()),
                    FrameKind::FileEnd => {
                        let end = WireFileEnd::decode(received.frame().payload()).unwrap();
                        assert_eq!(end.digest(), *blake3::hash(&bytes).as_bytes());
                        assert_eq!(bytes, vec![b's'; 4096]);
                        drop(received);
                        crate::remote::fetch::acknowledge_fetch(&sender, id)
                            .await
                            .unwrap();
                        break;
                    }
                    kind => panic!("wrong phase: {kind:?}"),
                }
            }
        });
    }
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), ready_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let premature = tokio::time::timeout(Duration::from_millis(100), ready_rx.recv()).await;
    release.send(true).unwrap();
    assert!(
        premature.is_err(),
        "queued clients must respect the independent builder window"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(result) = workers.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("queued streams must not deadlock admitted uploads/ACKs");
    drop(client);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(root.join("file")).unwrap(), b"foreign");
    assert_eq!(
        std::fs::read(parent.path().join("held/file")).unwrap(),
        vec![b's'; 4096]
    );
}

#[tokio::test]
async fn local_root_loss_at_publication_is_committed_failure_without_ack() {
    for replace in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("destination");
        let held = parent.path().join("held");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), vec![b'o'; 4096]).unwrap();
        let old = old_entry(&root);
        let rooted = RootedFs::open(root.clone()).await.unwrap();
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
        let endpoint = LocalEndpoint::new(root.clone()).with_rooted_authority(rooted);
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let client = FrameRouter::start(cr, cw, RouterRole::Client, Default::default()).unwrap();
        let (mut sr, mut sw) = tokio::io::split(server_io);
        let peer = tokio::spawn(async move {
            let opener = read_frame(&mut sr).await.unwrap();
            let id = opener.stream_id();
            loop {
                if read_frame(&mut sr).await.unwrap().kind() == FrameKind::SignatureEnd {
                    break;
                }
            }
            write_frame(
                &mut sw,
                &frame(
                    FrameKind::FileMetadata,
                    id,
                    crate::protocol::WireFileMetadata::new(
                        4096,
                        Some(0o640),
                        Timestamp::UNIX_EPOCH,
                        None,
                    )
                    .unwrap()
                    .encode()
                    .unwrap(),
                ),
            )
            .await
            .unwrap();
            let bytes = vec![b'n'; 4096];
            write_frame(&mut sw, &frame(FrameKind::Data, id, bytes.clone().into()))
                .await
                .unwrap();
            write_frame(
                &mut sw,
                &Frame::new(
                    FrameKind::FileEnd,
                    FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                    id,
                    WireFileEnd::new(4096, *blake3::hash(&bytes).as_bytes())
                        .encode()
                        .unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(
                read_frame(&mut sr).await.unwrap().kind(),
                FrameKind::Cancel,
                "committed failure cannot ACK SOURCE"
            );
        });
        let sender = client.sender();
        let fetch = tokio::spawn(async move {
            let caps = crate::endpoint::Capabilities::local();
            fetch_delta(
                &sender,
                &old,
                Platform::current().os,
                PullTarget {
                    endpoint,
                    path: old.path.clone(),
                    old: old.clone(),
                    metadata: crate::endpoint::transfer::MetadataIntent {
                        mode: crate::endpoint::transfer::ModeIntent::Exact(0o640),
                        preserve_times: false,
                    },
                },
                FetchPolicy {
                    compression: None,
                    rate_limiter: None,
                    preservation: Default::default(),
                    capabilities: &caps,
                },
            )
            .await
        });
        let reached = tokio::time::timeout(Duration::from_secs(5), reached_rx).await;
        if matches!(reached, Ok(Ok(()))) {
            std::fs::rename(&root, &held).unwrap();
            if replace {
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("file"), b"foreign").unwrap();
            }
        }
        let _ = resume_tx.send(());
        assert!(
            matches!(reached, Ok(Ok(()))),
            "must pause actual native admission"
        );
        let result = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                result,
                Err(RemoteTransferError::Local(
                    crate::error::SyncError::CommittedRootChanged { .. }
                ))
            ),
            "{result:?}"
        );
        peer.await.unwrap();
        assert_eq!(
            std::fs::read(held.join("file")).unwrap(),
            vec![b'n'; 4096],
            "publication really committed"
        );
        assert_eq!(std::fs::read_dir(&held).unwrap().count(), 1);
        if replace {
            assert_eq!(std::fs::read(root.join("file")).unwrap(), b"foreign");
        }
    }
}
