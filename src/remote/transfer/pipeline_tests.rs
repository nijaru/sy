use super::*;
use crate::protocol::Platform;
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
use futures::TryStreamExt;
use std::time::Duration;

#[tokio::test]
async fn immediate_push_sends_publish_before_readiness_and_checks_both_responses() {
    for (size, failure) in [
        (0, None),
        (1024, None),
        (MAX_TRANSFER_DATA_SIZE, None),
        (MAX_TRANSFER_DATA_SIZE + 1, None),
        (1024, Some(FrameKind::FileReady)),
        (1024, Some(FrameKind::Ack)),
    ] {
        let source = tempfile::tempdir().unwrap();
        let bytes = vec![b'x'; size];
        std::fs::write(source.path().join("file"), &bytes).unwrap();
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
            .await
            .unwrap();
        let entry = root
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .pop()
            .unwrap();
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let mut client =
            FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
        let mut server =
            FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
        let peer = tokio::spawn(async move {
            let IncomingStream { first, mut inbox } =
                server.incoming().recv().await.unwrap().unwrap();
            assert_eq!(first.frame().kind(), FrameKind::FileBegin);
            drop(first);
            let mut received = Vec::new();
            loop {
                let routed = inbox.recv().await.unwrap().unwrap();
                match routed.frame().kind() {
                    FrameKind::Data => received.extend_from_slice(
                        &crate::remote::data::DataChunk::from_frame(routed.frame())
                            .unwrap()
                            .decode_blocking()
                            .unwrap(),
                    ),
                    FrameKind::FileEnd => {
                        let end = WireFileEnd::decode(routed.frame().payload()).unwrap();
                        assert_eq!(end.file_size(), size as u64);
                        assert_eq!(end.digest(), *blake3::hash(&received).as_bytes());
                        break;
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
            // A two-phase client deadlocks here: no FileReady has been sent.
            let publish = tokio::time::timeout(Duration::from_secs(2), inbox.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(publish.frame().kind(), FrameKind::FilePublish);
            assert_eq!(received.len(), size);
            for kind in [FrameKind::FileReady, FrameKind::Ack] {
                let payload = if kind == FrameKind::Ack {
                    crate::protocol::WireFileAck::new([7; 32]).encode().unwrap()
                } else {
                    Bytes::new()
                };
                server
                    .sender()
                    .send(
                        Frame::new(
                            if failure == Some(kind) {
                                FrameKind::Error
                            } else {
                                kind
                            },
                            FrameFlags::empty(),
                            inbox.stream_id(),
                            payload,
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                if failure == Some(kind) {
                    break;
                }
            }
            server
        });
        let sent = send_file_transfer(
            &client.sender(),
            root,
            entry,
            TransferDestination::create(RelativePath::new("file").unwrap()),
            TransferMetadata::default(),
            Platform::current().os,
            TransferStreamPolicy {
                compression: Some(crate::engine::compression::CompressionPolicy::Always),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // No SOURCE owner remains; edits after capture cannot change the digest.
        std::fs::write(source.path().join("file"), b"later source version").unwrap();
        let result = sent.publish().await;
        if failure.is_some() {
            assert!(result.is_err());
        } else {
            let (summary, proof, input) = result.unwrap();
            assert_eq!(summary.file_size, size as u64);
            assert_eq!(summary.literal_bytes, size as u64);
            assert_eq!(summary.reused_bytes, 0);
            assert_eq!(summary.digest, *blake3::hash(&bytes).as_bytes());
            assert_eq!(proof.identity, EntryIdentity::from_bytes([7; 32]));
            assert_eq!(input.digest, summary.digest);
            assert!(input.input.version.is_some());
        }
        let mut server = peer.await.unwrap();
        client.shutdown().await.unwrap();
        server.shutdown().await.unwrap();
    }
}
