use super::*;
use crate::engine::rolling::WeakChecksum;
use crate::remote::data::DataChunk;
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
use crate::remote::{client_handshake, server_handshake};
use crate::transfer::delta::{BasisBlock, BasisIndexLimits};
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn file_entry(root: &Path, relative: &str) -> Entry {
    let path = root.join(relative);
    let metadata = std::fs::metadata(&path).unwrap();
    let identity =
        crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File).unwrap();
    let mut entry = Entry::file(
        RelativePath::new(PathBuf::from(relative)).unwrap(),
        metadata.len(),
        Timestamp::UNIX_EPOCH,
    );
    entry.identity = Some(identity);
    entry
}

fn basis_index(data: &[u8], block_size: usize) -> BasisIndex {
    let blocks = data
        .chunks(block_size)
        .enumerate()
        .map(|(index, bytes)| {
            let digest = blake3::hash(bytes);
            let mut strong = [0_u8; 16];
            strong.copy_from_slice(&digest.as_bytes()[..16]);
            BasisBlock {
                index: index as u64,
                size: bytes.len() as u32,
                weak: WeakChecksum::hash(bytes),
                strong,
            }
        })
        .collect::<Vec<_>>();
    BasisIndex::new(block_size as u32, blocks, BasisIndexLimits::default()).unwrap()
}

#[test]
fn auto_compression_reconsiders_raw_and_compressed_windows() {
    use crate::engine::compression::CompressionPolicy;

    let tiny = Bytes::from_static(b"raw");
    let repeat = Bytes::from(vec![b'x'; MAX_TRANSFER_DATA_SIZE]);
    let raw = Bytes::from(
        (0..(MAX_TRANSFER_DATA_SIZE / 32) as u64)
            .flat_map(|i| *blake3::hash(&i.to_le_bytes()).as_bytes())
            .collect::<Vec<_>>(),
    );
    let mut encoder = LiteralEncoder::new(Some(&CompressionPolicy::Auto), u64::MAX);

    assert!(matches!(
        encoder.encode(tiny.clone()).unwrap(),
        ProducerItem::Data(_)
    ));
    assert!(encoder.compressor.is_none());
    assert!(matches!(
        encoder.encode(raw.clone()).unwrap(),
        ProducerItem::Data(_)
    ));
    for _ in 1..AUTO_SAMPLE_LITERALS {
        assert!(matches!(
            encoder.encode(repeat.clone()).unwrap(),
            ProducerItem::Data(_)
        ));
    }
    let ProducerItem::CompressedData(encoded) = encoder.encode(repeat.clone()).unwrap() else {
        panic!("next probe must re-enable compression");
    };
    assert_eq!(
        zstd::bulk::decompress(&encoded, MAX_TRANSFER_DATA_SIZE).unwrap(),
        repeat
    );
    for _ in 1..AUTO_SAMPLE_LITERALS {
        assert!(matches!(
            encoder.encode(tiny.clone()).unwrap(),
            ProducerItem::Data(_)
        ));
        assert!(matches!(
            encoder.encode(raw.clone()).unwrap(),
            ProducerItem::Data(_)
        ));
    }
    assert!(matches!(
        encoder.encode(raw).unwrap(),
        ProducerItem::Data(_)
    ));
    assert!(matches!(
        encoder.encode(repeat).unwrap(),
        ProducerItem::Data(_)
    ));
}

#[test]
fn compression_keeps_every_encoded_and_decoded_chunk_within_the_wire_limit() {
    use crate::engine::compression::CompressionPolicy;

    let mut data = vec![b'x'; MAX_TRANSFER_DATA_SIZE];
    // Deterministic high-entropy input, not a repeating byte ramp which
    // would compress well and fail to exercise zstd header expansion.
    let mut state = 0x8d12_e3a5_6b7c_90f1_u64;
    for _ in 0..MAX_TRANSFER_DATA_SIZE {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.push(state as u8);
    }
    for policy in [
        None,
        Some(CompressionPolicy::Auto),
        Some(CompressionPolicy::Always),
    ] {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        file.rewind().unwrap();
        // The fixture has only two chunks; it fits the production queue.
        let (tx, mut rx) = mpsc::channel(PRODUCER_QUEUE_DEPTH);
        let summary = produce_whole(&mut file, data.len() as u64, tx, policy.as_ref()).unwrap();
        let mut received = Vec::new();
        let mut compressed_chunks = 0;
        while let Ok(item) = rx.try_recv() {
            let chunk = match item {
                ProducerItem::Data(bytes) => {
                    assert!(bytes.len() <= MAX_TRANSFER_DATA_SIZE);
                    DataChunk::Plain(bytes)
                }
                ProducerItem::CompressedData(bytes) => {
                    assert!(bytes.len() < MAX_TRANSFER_DATA_SIZE);
                    compressed_chunks += 1;
                    DataChunk::Zstd(bytes)
                }
                ProducerItem::Copy(_) => panic!("whole transfer emitted a basis copy"),
            };
            let decoded = chunk.decode_blocking().unwrap();
            assert!(decoded.len() <= MAX_TRANSFER_DATA_SIZE);
            received.extend_from_slice(&decoded);
        }
        assert_eq!(received, data);
        assert_eq!(summary.digest, *blake3::hash(&data).as_bytes());
        assert_eq!(compressed_chunks, usize::from(policy.is_some()));
    }
}

#[test]
fn delta_producer_coalesces_only_contiguous_copies_within_the_wire_limit() {
    const BLOCK: usize = 4096;
    let max = MAX_DELTA_COPY_SIZE as usize;
    let mut basis = vec![0; max + 2 * BLOCK];
    for (index, block) in basis.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
        // No basis match can start inside the following 0xff literal.
        block[0] = b'R';
        block[1..5].copy_from_slice(&(index as u32).to_le_bytes());
    }
    let mut source = basis.clone();
    let literal = vec![0xff; BLOCK];
    source.extend_from_slice(&literal);
    source.extend_from_slice(&basis[..BLOCK]);
    source.extend_from_slice(&basis[2 * BLOCK..3 * BLOCK]);

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&source).unwrap();
    file.rewind().unwrap();
    // Room for the uncoalesced blocks too, so regressions fail instead of hanging.
    let (tx, mut rx) = mpsc::channel(source.len() / BLOCK + 1);
    let summary = produce_file(
        &file,
        source.len() as u64,
        Some(basis_index(&basis, BLOCK)),
        tx,
        None,
    )
    .unwrap();
    let take_copy = |rx: &mut mpsc::Receiver<ProducerItem>, offset, len| {
        let ProducerItem::Copy(copy) = rx.try_recv().unwrap() else {
            panic!("expected copy at {offset}");
        };
        assert_eq!(copy, WireDeltaCopy::new(offset, len).unwrap());
    };
    take_copy(&mut rx, 0, MAX_DELTA_COPY_SIZE);
    take_copy(&mut rx, max as u64, (2 * BLOCK) as u32);
    assert!(matches!(rx.try_recv().unwrap(), ProducerItem::Data(bytes) if bytes == literal));
    take_copy(&mut rx, 0, BLOCK as u32);
    take_copy(&mut rx, (2 * BLOCK) as u64, BLOCK as u32);
    assert!(rx.try_recv().is_err());
    assert_eq!(summary.digest, *blake3::hash(&source).as_bytes());
    assert_eq!(summary.literal_bytes, BLOCK as u64);
    assert_eq!(summary.reused_bytes, (source.len() - BLOCK) as u64);
}

#[tokio::test]
async fn producer_join_preserves_transport_and_native_source_failures() {
    use std::time::Duration;
    for transport_failed in [false, true] {
        for failure in ["none", "source", "panic"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("file");
            std::fs::write(&path, b"").unwrap();
            let source =
                crate::endpoint::source_root::SourceRoot::open(directory.path().to_path_buf())
                    .await
                    .unwrap();
            let candidate = source
                .entries(Default::default())
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .pop()
                .unwrap();
            let input = crate::endpoint::source_capture::SourceCapture::open_candidate(
                source,
                candidate,
                Default::default(),
            )
            .await
            .unwrap()
            .into_native_parts()
            .0;
            let (io, _peer) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(io);
            let mut router =
                FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                    .unwrap();
            let sender = router.sender();
            let inbox = sender.open_stream().unwrap();
            let (tx, rx) = mpsc::channel(PRODUCER_QUEUE_DEPTH);
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let producer = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(5)).unwrap();
                if failure == "panic" {
                    panic!("injected SOURCE producer panic");
                }
                produce_captured_source(input, 0, None, tx, None)
            });
            waiting.await.unwrap();
            if failure == "source" {
                std::fs::write(&path, b"foreign").unwrap();
            }
            if transport_failed {
                sender.fail(std::sync::Arc::new(
                    crate::remote::router::RouterError::SessionFailed(
                        "injected transport stop".into(),
                    ),
                ));
            }
            let mut sending =
                Box::pin(send_produced_file(&sender, inbox.stream_id(), rx, producer));
            let early = tokio::time::timeout(Duration::from_millis(20), &mut sending).await;
            let returned_early = early.is_ok();
            release.send(()).unwrap();
            let result = match early {
                Ok(result) => result,
                Err(_) => tokio::time::timeout(Duration::from_secs(5), sending)
                    .await
                    .unwrap(),
            };
            let _ = router.shutdown().await;
            assert!(
                !returned_early,
                "sender returned without joining its native producer"
            );
            if !transport_failed && failure == "none" {
                let (summary, closed) = result.unwrap();
                assert_eq!(summary.digest, *blake3::hash(b"").as_bytes());
                assert!(closed.version.is_some());
            } else {
                let error = result.unwrap_err();
                if transport_failed && failure != "none" {
                    assert!(matches!(
                        error,
                        RemoteTransferError::SendAndProducerFailed { .. }
                    ));
                }
                let error = error.to_string();
                if transport_failed {
                    assert!(
                        error.contains("injected transport stop"),
                        "lost transport failure: {error}"
                    );
                }
                let native_error = match failure {
                    "source" => Some("Source changed during transfer"),
                    "panic" => Some("injected SOURCE producer panic"),
                    _ => None,
                };
                if let Some(native_error) = native_error {
                    assert!(
                        error.contains(native_error),
                        "lost native producer failure: {error}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn file_ack_rejects_malformed_proofs_and_flags_on_the_router_path() {
    for (flags, payload) in [
        (FrameFlags::empty(), Bytes::new()),
        (FrameFlags::empty(), Bytes::from_static(&[1; 31])),
        (FrameFlags::empty(), Bytes::from_static(&[1; 33])),
        (FrameFlags::FINAL, Bytes::from_static(&[1; 32])),
    ] {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let client =
            FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
        let mut server =
            FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
        let mut inbox = client.sender().open_stream().unwrap();
        let id = inbox.stream_id();
        client
            .sender()
            .send(
                Frame::new(
                    FrameKind::FileBegin,
                    FrameFlags::empty(),
                    id,
                    WireFileBegin::whole(encode_relative_path(Path::new("file")).unwrap(), 0)
                        .encode()
                        .unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let _incoming = server.incoming().recv().await.unwrap().unwrap();
        server
            .sender()
            .send(Frame::new(FrameKind::Ack, flags, id, payload).unwrap())
            .await
            .unwrap();
        assert!(
            receive_ack(&mut inbox, id, &RelativePath::new("file").unwrap())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn rejected_receive_drains_staging_without_waiting_for_another_frame() {
    let compressed = zstd::bulk::compress(&vec![b'x'; MAX_TRANSFER_DATA_SIZE * 32], -5).unwrap();
    for (flags, payload) in [
        (FrameFlags::COMPRESSED, Bytes::from(compressed)),
        (FrameFlags::COMPRESSED, Bytes::from_static(b"invalid zstd")),
    ] {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let destination = file_entry(root.path(), "file");
        let basis = WireFileBasis::new(destination.size, *destination.identity.unwrap().as_bytes());
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let client = FrameRouter::start(
            client_reader,
            client_writer,
            RouterRole::Client,
            RouterConfig::default(),
        )
        .unwrap();
        let mut server_router = FrameRouter::start(
            server_reader,
            server_writer,
            RouterRole::Server,
            RouterConfig::default(),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            let incoming = server_router.incoming().recv().await.unwrap().unwrap();
            serve_incoming_file_rooted(
                rooted,
                incoming,
                &server_router.sender(),
                crate::protocol::Platform::current().os,
                None,
                cfg!(feature = "acl"),
            )
            .await
        });
        let sender = client.sender();
        let inbox = sender.open_stream().unwrap();
        let id = inbox.stream_id();
        let path = encode_relative_path(Path::new("file")).unwrap();
        sender
            .send(
                Frame::new(
                    FrameKind::FileBegin,
                    FrameFlags::empty(),
                    id,
                    WireFileBegin::delta(path, (MAX_TRANSFER_DATA_SIZE * 32) as u64, basis)
                        .encode()
                        .unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        sender
            .send(Frame::new(FrameKind::Data, flags, id, payload).unwrap())
            .await
            .unwrap();
        // Keep the transport open but send no FileEnd. Neither malformed
        // input nor worker failure may wait for the peer to send more data.
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("failed transfer waited for more peer input")
            .unwrap();
        assert!(matches!(
            result,
            Err(RemoteTransferError::Decompression(_))
                | Err(RemoteTransferError::FrameFlags { .. })
        ));
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "receive returned before private staging was removed"
        );
    }
}

#[tokio::test]
async fn selected_followed_source_capture_is_independent_of_later_publication() {
    use crate::endpoint::source_root::SourceRoot;
    use crate::rooted_fs::operand::{BoundSource, SourceShape};
    for late_change in [false, true] {
        let source_root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        let selected = source_root.path().join("selected");
        std::fs::write(&target, b"original DATA").unwrap();
        xattr::set(&target, "user.sy-push-owner", b"original").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        let stamp = |path: &Path| {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            (
                metadata.dev(),
                metadata.ino(),
                metadata.nlink(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        };
        let originals = [stamp(&selected), stamp(&target)];
        let bound = BoundSource::open_local_following(selected.clone(), false)
            .await
            .unwrap();
        let SourceShape::Leaf { name } = bound.shape else {
            panic!("not selected")
        };
        let authority = SourceRoot::from_rooted(bound.rooted).unwrap();
        let source = authority
            .selected_entries(
                name,
                crate::engine::scan::ScanRequest {
                    follow_symlinks: true,
                    ..Default::default()
                },
                false,
            )
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
        let raced_target = target.clone();
        let server = tokio::spawn(async move {
            let opened = server_handshake(&mut server_reader, &mut server_writer)
                .await
                .unwrap();
            let mut router = FrameRouter::start(
                server_reader,
                server_writer,
                RouterRole::Server,
                RouterConfig::default(),
            )
            .unwrap();
            let IncomingStream { first, mut inbox } =
                router.incoming().recv().await.unwrap().unwrap();
            let sender = router.sender();
            let stream_id = inbox.stream_id();
            let (begin, relative) =
                decode_reconstruction_begin(first.frame(), stream_id, opened.client.platform.os)
                    .unwrap();
            drop(first);
            let rooted = RootedFs::open(opened.root).await.unwrap();
            let basis = begin.basis();
            let prepared = tokio::task::spawn_blocking(move || {
                prepare_reconstruction(rooted, &relative, basis)
            })
            .await
            .unwrap()
            .unwrap();
            let mut receiver =
                ReconstructionReceiver::start(prepared, begin, cfg!(feature = "acl"));
            let ready = receiver
                .receive(&mut inbox, require_file_end_flags)
                .await
                .unwrap();
            if late_change {
                // SOURCE changes after verified capture, before publication.
                std::fs::write(raced_target, b"changed DATA").unwrap();
            }
            let (summary, publication) = publish_ready_reconstruction(
                ready,
                &mut inbox,
                &sender,
                opened.client.platform.os,
                None,
                None,
            )
            .await
            .unwrap();
            let publication = publication.unwrap();
            sender
                .send(
                    Frame::new(
                        FrameKind::Ack,
                        FrameFlags::empty(),
                        stream_id,
                        crate::protocol::WireFileAck::new(*publication.identity.as_bytes())
                            .encode()
                            .unwrap(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            summary
        });
        let session = client_handshake(
            &mut client_reader,
            &mut client_writer,
            &crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
        )
        .await
        .unwrap();
        let router = FrameRouter::start(
            client_reader,
            client_writer,
            RouterRole::Client,
            RouterConfig::default(),
        )
        .unwrap();
        let result = request_file_transfer_with_stream_policy(
            &router.sender(),
            authority,
            source,
            TransferDestination::create(RelativePath::new("copied").unwrap()),
            TransferMetadata::default(),
            session.server.platform.os,
            TransferStreamPolicy {
                preservation: TransferPreservationRequest {
                    xattrs: true,
                    acls: false,
                },
                ..Default::default()
            },
        )
        .await;
        let (summary, publication) = result.unwrap();
        assert_eq!(summary, server.await.unwrap());
        assert_eq!(publication.path, RelativePath::new("copied").unwrap());
        if late_change {
            assert_eq!(std::fs::read(&target).unwrap(), b"changed DATA");
        } else {
            assert_eq!([stamp(&selected), stamp(&target)], originals);
        }
        assert_eq!(std::fs::read_link(&selected).unwrap(), target);
        assert_eq!(
            std::fs::read(destination.path().join("copied")).unwrap(),
            b"original DATA"
        );
        assert_eq!(
            xattr::get(destination.path().join("copied"), "user.sy-push-owner").unwrap(),
            Some(b"original".to_vec())
        );
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn whole_file_stream_commits_only_after_verified_file_end() {
    let source_root = tempfile::TempDir::new().unwrap();
    let destination_root = tempfile::TempDir::new().unwrap();
    let data = vec![0x5a_u8; MAX_TRANSFER_DATA_SIZE * 2 + 17];
    std::fs::write(source_root.path().join("file.bin"), &data).unwrap();
    std::fs::write(destination_root.path().join("file.bin"), b"old").unwrap();
    let modified = Timestamp::new(1_600_000_030, 0).unwrap();
    filetime::set_file_mtime(
        source_root.path().join("file.bin"),
        filetime::FileTime::from_unix_time(modified.seconds(), modified.nanoseconds()),
    )
    .unwrap();
    let authority =
        crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
            .await
            .unwrap();
    let source = authority
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
    let (mut server_reader, mut server_writer) = tokio::io::split(server_io);

    let server = tokio::spawn(async move {
        let opened = server_handshake(&mut server_reader, &mut server_writer)
            .await
            .unwrap();
        let mut router = FrameRouter::start(
            server_reader,
            server_writer,
            RouterRole::Server,
            RouterConfig::default(),
        )
        .unwrap();
        let incoming = router.incoming().recv().await.unwrap().unwrap();
        let sender = router.sender();
        serve_incoming_file(opened.root, incoming, &sender, opened.client.platform.os)
            .await
            .unwrap()
    });

    let session = client_handshake(
        &mut client_reader,
        &mut client_writer,
        &crate::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: destination_root.path(),
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
    )
    .await
    .unwrap();
    let router = FrameRouter::start(
        client_reader,
        client_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    let destination = file_entry(destination_root.path(), "file.bin");
    let destination_expectation =
        WireFileBasis::new(destination.size, *destination.identity.unwrap().as_bytes());
    let summary = request_file_transfer_with_metadata(
        &router.sender(),
        authority,
        source,
        TransferDestination::whole(destination.path, destination_expectation),
        TransferMetadata {
            intent: crate::endpoint::transfer::MetadataIntent {
                mode: crate::endpoint::transfer::ModeIntent::Exact(0o640),
                preserve_times: true,
            },
            xattrs: None,
            acls: None,
        },
        session.server.platform.os,
    )
    .await
    .unwrap();
    let received = server.await.unwrap();

    assert_eq!(summary, received);
    assert_eq!(summary.file_size, data.len() as u64);
    assert_eq!(summary.literal_bytes, data.len() as u64);
    assert_eq!(summary.reused_bytes, 0);
    assert_eq!(
        std::fs::read(destination_root.path().join("file.bin")).unwrap(),
        data
    );
    let metadata = std::fs::metadata(destination_root.path().join("file.bin")).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o640);
    assert_eq!(metadata.mtime(), modified.seconds());
}

#[tokio::test]
async fn delta_stream_reuses_pinned_destination_basis() {
    let source_root = tempfile::TempDir::new().unwrap();
    let destination_root = tempfile::TempDir::new().unwrap();
    let destination = b"abcdefghijkl";
    let source_data = b"Xabcdefghijkl";
    std::fs::write(source_root.path().join("file.bin"), source_data).unwrap();
    std::fs::write(destination_root.path().join("file.bin"), destination).unwrap();
    let authority =
        crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
            .await
            .unwrap();
    let source = authority
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let basis_entry = file_entry(destination_root.path(), "file.bin");
    let expectation =
        WireFileBasis::new(basis_entry.size, *basis_entry.identity.unwrap().as_bytes());
    let delta_index = basis_index(destination, 4);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
    let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        let opened = server_handshake(&mut server_reader, &mut server_writer)
            .await
            .unwrap();
        let mut router = FrameRouter::start(
            server_reader,
            server_writer,
            RouterRole::Server,
            RouterConfig::default(),
        )
        .unwrap();
        let incoming = router.incoming().recv().await.unwrap().unwrap();
        let sender = router.sender();
        serve_incoming_file(opened.root, incoming, &sender, opened.client.platform.os)
            .await
            .unwrap()
    });

    let session = client_handshake(
        &mut client_reader,
        &mut client_writer,
        &crate::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: destination_root.path(),
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
    )
    .await
    .unwrap();
    let router = FrameRouter::start(
        client_reader,
        client_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    let summary = request_file_transfer(
        &router.sender(),
        authority,
        source,
        TransferDestination::delta(
            RelativePath::new("file.bin").unwrap(),
            expectation,
            delta_index,
        ),
        session.server.platform.os,
    )
    .await
    .unwrap();
    let received = server.await.unwrap();

    assert_eq!(summary, received);
    assert_eq!(summary.literal_bytes, 1);
    assert_eq!(summary.reused_bytes, destination.len() as u64);
    assert_eq!(
        std::fs::read(destination_root.path().join("file.bin")).unwrap(),
        source_data
    );
}

#[tokio::test]
async fn terminal_state_fences_file_end_unless_publication_was_admitted() {
    use crate::remote::router::{FrameRouter, RouterConfig, RouterError, RouterRole};
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use tokio::io::AsyncWriteExt;

    for (eof, already_admitted) in [(true, false), (false, false), (false, true)] {
        let root = tempfile::TempDir::new().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"old").unwrap();
        let original = std::fs::metadata(&path).unwrap();
        let original_inode = original.ino();
        let identity =
            crate::endpoint::local_identity::metadata_identity(&original, EntryKind::File).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let relative = RelativePath::new(PathBuf::from("file")).unwrap();
        let mut prepared = tokio::task::spawn_blocking({
            let relative = relative.clone();
            move || {
                prepare_reconstruction(
                    rooted,
                    &relative,
                    Some(WireFileBasis::new(original.len(), *identity.as_bytes())),
                )
            }
        })
        .await
        .unwrap()
        .unwrap();

        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        prepared.staged.pause_publication(PublicationPause {
            point: if already_admitted {
                PublicationPausePoint::AfterAdmission
            } else {
                PublicationPausePoint::BeforeAdmission
            },
            reached: reached_tx,
            resume: resume_rx,
        });
        let (router_io, mut peer) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(router_io);
        let mut router =
            FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default())
                .unwrap();
        let sender = router.sender();
        let admission = sender.publication_admission();
        let begin = WireFileBegin::whole(encode_relative_path(relative.as_path()).unwrap(), 3);
        let (tx, rx) = mpsc::channel(2);
        let worker =
            tokio::task::spawn_blocking(move || reconstruct_file(prepared, begin, rx, &admission));
        tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
            .await
            .unwrap();
        tx.send(
            ReconstructionOp::End(WireFileEnd::new(3, *blake3::hash(b"new").as_bytes())).into(),
        )
        .await
        .unwrap();
        drop(tx);

        let paused = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            if eof {
                peer.shutdown().await.unwrap();
            } else {
                sender.fail(std::sync::Arc::new(RouterError::WriterClosed));
            }
            sender.closed().await
        })
        .await;
        let remained_private = std::fs::read(&path).unwrap() == b"old";
        let worker_still_owned = !worker.is_finished();
        // Release before asserting so regressions cannot strand blocking work.
        let _ = resume_tx.send(());
        let result = worker.await.unwrap();
        router.shutdown().await.unwrap();

        assert!(matches!(paused, Ok(Ok(()))));
        assert!(
            terminal.is_ok(),
            "terminal actor blocked behind native publication"
        );
        assert!(remained_private);
        assert!(worker_still_owned);
        if already_admitted {
            assert!(
                result.is_ok(),
                "admitted native work may complete after closure"
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
        } else {
            assert!(matches!(
                result,
                Err(RemoteTransferError::RootedFs(
                    RootedFsError::CommitCancelled
                ))
            ));
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), original_inode);
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn reconstruction_opens_basis_only_for_copy_and_keeps_original_expectation() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no pointer arguments or side effects.
    assert_ne!(unsafe { libc::geteuid() }, 0);
    for case in [
        "unreadable-literal",
        "unreadable-copy",
        "raced-copy",
        "readable-copy",
    ] {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("file");
        std::fs::write(&target, b"old").unwrap();
        let unreadable = case.starts_with("unreadable");
        if unreadable {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o0)).unwrap();
            assert_eq!(
                File::open(&target).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        let original = std::fs::metadata(&target).unwrap();
        let identity = opened_identity(&original).unwrap();
        let expectation = WireFileBasis::new(original.len(), *identity.as_bytes());
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let relative = RelativePath::new("file").unwrap();
        let prepared = tokio::task::spawn_blocking({
            let relative = relative.clone();
            move || prepare_reconstruction(rooted, &relative, Some(expectation))
        })
        .await
        .unwrap()
        .unwrap();
        if case == "raced-copy" {
            let foreign = root.path().join("foreign");
            std::fs::write(&foreign, b"foreign").unwrap();
            std::fs::rename(foreign, &target).unwrap();
        }
        let before = opened_identity(&std::fs::metadata(&target).unwrap()).unwrap();
        let literal = case == "unreadable-literal";
        let bytes = if literal { b"new" } else { b"old" };
        // HAS_BASIS still carries the overwrite expectation even when the
        // actual stream contains only Data. No wire-format change is needed.
        let begin = WireFileBegin::delta(
            encode_relative_path(relative.as_path()).unwrap(),
            3,
            expectation,
        )
        .with_metadata(Some(0o600), None)
        .unwrap();
        let (tx, rx) = mpsc::channel(2);
        tx.send(
            if literal {
                ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(bytes)))
            } else {
                ReconstructionOp::Copy(WireDeltaCopy::new(0, 3).unwrap())
            }
            .into(),
        )
        .await
        .unwrap();
        tx.send(ReconstructionOp::End(WireFileEnd::new(3, *blake3::hash(bytes).as_bytes())).into())
            .await
            .unwrap();
        drop(tx);
        let result = tokio::task::spawn_blocking(move || {
            reconstruct_file(
                prepared,
                begin,
                rx,
                &std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
            )
        })
        .await
        .unwrap();
        match case {
            "unreadable-copy" => {
                assert!(
                    matches!(result, Err(RemoteTransferError::RootedFs(RootedFsError::Io(error))) if error.kind() == io::ErrorKind::PermissionDenied)
                );
                assert_eq!(
                    opened_identity(&std::fs::metadata(&target).unwrap()).unwrap(),
                    before
                );
            }
            "raced-copy" => {
                assert!(matches!(
                    result,
                    Err(RemoteTransferError::RootedFs(
                        RootedFsError::DestinationChanged(_)
                    ))
                ));
                assert_eq!(std::fs::read(&target).unwrap(), b"foreign");
                assert_eq!(
                    opened_identity(&std::fs::metadata(&target).unwrap()).unwrap(),
                    before
                );
            }
            _ => {
                let (summary, _) = result.unwrap();
                assert_eq!(summary.reused_bytes, if literal { 0 } else { 3 });
                assert_eq!(std::fs::read(&target).unwrap(), bytes);
            }
        }
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "stage must be drained"
        );
    }
}

#[tokio::test]
async fn bad_digest_drops_stage_and_preserves_destination() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let original = std::fs::metadata(root.path().join("file")).unwrap();
    let original_mode = original.mode();
    let original_mtime = original.mtime();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let destination_identity =
        crate::endpoint::local_identity::metadata_identity(&original, EntryKind::File).unwrap();
    let expectation = WireFileBasis::new(original.len(), *destination_identity.as_bytes());
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, Some(expectation))
    })
    .await
    .unwrap()
    .unwrap();
    let wire_path = encode_relative_path(relative.as_path()).unwrap();
    let begin = WireFileBegin::whole(wire_path, 3)
        .with_metadata(Some(0o600), Some((1_600_000_040, 0)))
        .unwrap();
    let (tx, rx) = mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || {
        population::populate_reconstruction(prepared, begin, rx)
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, [0; 32])).into())
        .await
        .unwrap();
    drop(tx);

    assert!(matches!(
        worker.await.unwrap(),
        Err(RemoteTransferError::DigestMismatch)
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
    let preserved = std::fs::metadata(root.path().join("file")).unwrap();
    assert_eq!(preserved.mode(), original_mode);
    assert_eq!(preserved.mtime(), original_mtime);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

/// A create declares no destination expectation: the server must refuse a
/// destination that appeared instead of silently replacing it.
#[tokio::test]
async fn whole_create_refuses_existing_destination() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"keep").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();

    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, None)
    })
    .await
    .unwrap();

    assert!(matches!(
        prepared,
        Err(RemoteTransferError::UnexpectedDestination { .. })
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"keep");
}

#[tokio::test]
async fn captured_create_refuses_to_publish_under_a_moved_parent() {
    let fixture = tempfile::tempdir().unwrap();
    let parent = fixture.path().join("parent");
    let moved = fixture.path().join("moved");
    std::fs::create_dir(&parent).unwrap();
    let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
    let (rooted, qualification) = rooted.with_namespace_qualification().await.unwrap();
    use crate::engine::namespace::{NamespaceParent, NamespaceQualification};
    qualification
        .qualify(NamespaceParent::Directory(
            RelativePath::new("parent").unwrap(),
        ))
        .await
        .unwrap();
    qualification.seal().await.unwrap();
    let relative = RelativePath::new("parent/file").unwrap();
    let begin = WireFileBegin::whole(encode_relative_path(relative.as_path()).unwrap(), 3);
    let (tx, rx) = mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || {
        population::populate_reconstruction(
            prepare_reconstruction(rooted, &relative, None)?,
            begin,
            rx,
        )
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, *blake3::hash(b"new").as_bytes())).into())
        .await
        .unwrap();
    drop(tx);
    let ready = worker.await.unwrap().unwrap();
    std::fs::rename(&parent, &moved).unwrap();
    std::fs::create_dir(&parent).unwrap();
    std::fs::write(parent.join("file"), b"keep").unwrap();
    let result = tokio::task::spawn_blocking(move || {
        ready.commit_blocking(&std::sync::Arc::new(
            crate::endpoint::publication::PublicationAdmission::default(),
        ))
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(std::fs::read(parent.join("file")).unwrap(), b"keep");
    assert!(!moved.join("file").exists());
}

/// The expectation must describe the scanned destination exactly.
#[tokio::test]
async fn update_with_wrong_destination_expectation_refuses() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let decoy = root.path().join("decoy");
    std::fs::write(&decoy, b"decoy content").unwrap();
    let decoy_meta = std::fs::metadata(&decoy).unwrap();
    let decoy_identity =
        crate::endpoint::local_identity::metadata_identity(&decoy_meta, EntryKind::File).unwrap();
    let wrong = WireFileBasis::new(decoy_meta.len(), *decoy_identity.as_bytes());

    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, Some(wrong))
    })
    .await
    .unwrap();

    assert!(matches!(
        prepared,
        Err(RemoteTransferError::DestinationChanged { .. })
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
}

/// A destination replaced after staging but before FileEnd aborts the
/// commit; the concurrent replacement survives untouched.
#[tokio::test]
async fn destination_replaced_before_commit_refuses() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let original = std::fs::metadata(root.path().join("file")).unwrap();
    let identity =
        crate::endpoint::local_identity::metadata_identity(&original, EntryKind::File).unwrap();
    let expectation = WireFileBasis::new(original.len(), *identity.as_bytes());
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, Some(expectation))
    })
    .await
    .unwrap()
    .unwrap();

    let wire_path = encode_relative_path(relative.as_path()).unwrap();
    let begin = WireFileBegin::whole(wire_path, 3);
    let (tx, rx) = mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || {
        reconstruct_file(
            prepared,
            begin,
            rx,
            &std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
        )
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();

    // A concurrent writer replaces the destination while bytes are staged.
    std::fs::write(root.path().join("file"), b"RACED").unwrap();

    let digest = blake3::hash(b"new");
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, *digest.as_bytes())).into())
        .await
        .unwrap();
    drop(tx);

    assert!(matches!(
        worker.await.unwrap(),
        Err(RemoteTransferError::DestinationChanged { .. })
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"RACED");
    // Only the preserved destination remains: staging is gone.
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

/// Preservation frames land on the staged inode before commit, so the
/// committed file already carries the source's attributes.
#[tokio::test]
async fn staged_preservation_applies_before_commit() {
    let root = tempfile::TempDir::new().unwrap();
    let source_path = root.path().join("source");
    std::fs::write(&source_path, b"new").unwrap();
    xattr::set(&source_path, "user.sy_test", b"v").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let source_relative = RelativePath::new(PathBuf::from("source")).unwrap();
    let source = rooted.open_regular_blocking(&source_relative).unwrap();
    let source_xattrs = rooted
        .read_open_file_xattrs_blocking(&source, &source_relative)
        .unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, None)
    })
    .await
    .unwrap()
    .unwrap();

    let wire_path = encode_relative_path(relative.as_path()).unwrap();
    let begin = WireFileBegin::whole(wire_path, 3)
        .with_metadata(Some(0o640), None)
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::task::spawn_blocking(move || {
        reconstruct_file(
            prepared,
            begin,
            rx,
            &std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
        )
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();
    tx.send(ReconstructionOp::Xattrs(source_xattrs).into())
        .await
        .unwrap();
    let digest = blake3::hash(b"new");
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, *digest.as_bytes())).into())
        .await
        .unwrap();
    drop(tx);

    worker.await.unwrap().unwrap();
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
    let value = xattr::get(root.path().join("file"), "user.sy_test").unwrap();
    assert_eq!(value.as_deref(), Some(&b"v"[..]));
}

/// A preservation payload that cannot be applied aborts the
/// reconstruction before commit.
#[cfg(all(unix, feature = "acl"))]
#[tokio::test]
async fn preservation_failure_aborts_reconstruction() {
    let root = tempfile::TempDir::new().unwrap();
    let target = root.path().join("file");
    std::fs::write(&target, b"old").unwrap();
    let original = std::fs::metadata(&target).unwrap();
    let expectation = WireFileBasis::new(
        original.len(),
        *opened_identity(&original).unwrap().as_bytes(),
    );
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, Some(expectation))
    })
    .await
    .unwrap()
    .unwrap();

    let wire_path = encode_relative_path(relative.as_path()).unwrap();
    let begin = WireFileBegin::whole(wire_path, 3);
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::task::spawn_blocking(move || {
        population::populate_reconstruction(prepared, begin, rx)
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();
    tx.send(ReconstructionOp::Acls("not an acl entry".to_string()).into())
        .await
        .unwrap();
    let digest = blake3::hash(b"new");
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, *digest.as_bytes())).into())
        .await
        .unwrap();
    drop(tx);

    assert!(matches!(
        worker.await.unwrap(),
        Err(RemoteTransferError::RootedFs(_))
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    let preserved = std::fs::metadata(&target).unwrap();
    assert_eq!(preserved.ino(), original.ino());
    assert_eq!(preserved.mode(), original.mode());
    assert_eq!(preserved.mtime(), original.mtime());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

/// Whole-file replacement of a scanned symlink is a legal type transition:
/// the identity expectation is kind-tagged, and non-regular destinations
/// receive whole bytes without a copy basis.
#[cfg(unix)]
#[tokio::test]
async fn type_transition_with_matching_expectation_commits() {
    let root = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink("elsewhere", root.path().join("file")).unwrap();
    let link_meta = std::fs::symlink_metadata(root.path().join("file")).unwrap();
    let identity =
        crate::endpoint::local_identity::metadata_identity(&link_meta, EntryKind::Symlink).unwrap();
    let expectation = WireFileBasis::new(link_meta.len(), *identity.as_bytes());
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let relative = RelativePath::new(PathBuf::from("file")).unwrap();
    let prepared = tokio::task::spawn_blocking({
        let relative = relative.clone();
        move || prepare_reconstruction(rooted, &relative, Some(expectation))
    })
    .await
    .unwrap()
    .unwrap();

    let wire_path = encode_relative_path(relative.as_path()).unwrap();
    let begin = WireFileBegin::whole(wire_path, 3);
    let (tx, rx) = mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || {
        reconstruct_file(
            prepared,
            begin,
            rx,
            &std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
        )
    });
    tx.send(ReconstructionOp::Data(DataChunk::Plain(Bytes::from_static(b"new"))).into())
        .await
        .unwrap();
    let digest = blake3::hash(b"new");
    tx.send(ReconstructionOp::End(WireFileEnd::new(3, *digest.as_bytes())).into())
        .await
        .unwrap();
    drop(tx);

    worker.await.unwrap().unwrap();
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
}
