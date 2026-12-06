//! Real shared direction entrypoints with a deliberately less capable peer.
//! Only negotiated capability advertisement is changed; all data-plane and
//! filesystem handlers remain real. No SSH process or network is involved.
use super::{scanner::ScanOptions, SyncConfig};
use crate::protocol::{
    read_frame, write_frame, CapabilitySet, ClientHello, Frame, FrameKind, ProtocolError,
    SessionReady,
};
use crate::remote::operand::SessionQuery;
use crate::remote::runtime::{ClientRemoteSession, RemoteSessionError};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use tokio::io::AsyncWriteExt;

fn observation(path: &Path) -> (u64, u32, i64, i64, i64, i64) {
    let metadata = std::fs::metadata(path).unwrap();
    (
        metadata.ino(),
        metadata.mode(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

async fn limited_peer(
    query: SessionQuery<'_>,
    unavailable: CapabilitySet,
    omitted_from_offer: CapabilitySet,
) -> (
    crate::remote::runtime::Result<ClientRemoteSession>,
    tokio::task::JoinHandle<crate::remote::serve::Result<()>>,
    tokio::task::JoinHandle<()>,
) {
    let (client_io, relay_client) = tokio::io::duplex(64 * 1024);
    let (relay_server, server_io) = tokio::io::duplex(64 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        crate::remote::serve::serve_transport(server_reader, server_writer, Default::default())
            .await
    });
    let relay = tokio::spawn(async move {
        let (mut client_reader, mut client_writer) = tokio::io::split(relay_client);
        let (mut server_reader, mut server_writer) = tokio::io::split(relay_server);
        let requests = async {
            if !omitted_from_offer.is_empty() {
                let frame = read_frame(&mut client_reader).await.unwrap();
                assert_eq!(frame.kind(), FrameKind::ClientHello);
                let mut hello = ClientHello::decode(frame.payload()).unwrap();
                assert!(hello.capabilities.contains(omitted_from_offer));
                hello.capabilities.remove(omitted_from_offer);
                let frame =
                    Frame::control(FrameKind::ClientHello, hello.encode().unwrap()).unwrap();
                write_frame(&mut server_writer, &frame).await.unwrap();
            }
            tokio::io::copy(&mut client_reader, &mut server_writer)
                .await
                .unwrap();
            server_writer.shutdown().await.unwrap();
        };
        let responses = async {
            let hello = match read_frame(&mut server_reader).await {
                Ok(hello) => hello,
                // A locally unsupported requirement can fail before startup.
                Err(ProtocolError::CleanEof) => {
                    client_writer.shutdown().await.unwrap();
                    return;
                }
                Err(error) => panic!("unexpected relay failure: {error}"),
            };
            assert_eq!(hello.kind(), FrameKind::ServerHello);
            write_frame(&mut client_writer, &hello).await.unwrap();
            match read_frame(&mut server_reader).await {
                Ok(frame) => {
                    assert_eq!(frame.kind(), FrameKind::SessionReady);
                    let mut ready = SessionReady::decode(frame.payload()).unwrap();
                    ready.capabilities.remove(unavailable);
                    let frame =
                        Frame::control(FrameKind::SessionReady, ready.encode().unwrap()).unwrap();
                    write_frame(&mut client_writer, &frame).await.unwrap();
                }
                Err(ProtocolError::CleanEof) => {}
                Err(error) => panic!("unexpected relay failure: {error}"),
            }
            tokio::io::copy(&mut server_reader, &mut client_writer)
                .await
                .unwrap();
            client_writer.shutdown().await.unwrap();
        };
        tokio::join!(requests, responses);
    });
    let (reader, writer) = tokio::io::split(client_io);
    let client = ClientRemoteSession::connect(reader, writer, query, Default::default()).await;
    (client, server, relay)
}

#[tokio::test]
async fn pending_push_namespace_preflight_preserves_preview_and_admits_creation() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        for dry_run in [true, false] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("source");
            let missing = fixture.path().join("missing");
            let destination = missing.join("parents/destination");
            std::fs::create_dir_all(source.join("directory")).unwrap();
            std::fs::write(source.join("directory/file"), b"SOURCE payload").unwrap();
            let mut config = SyncConfig::test_default();
            config.dry_run = dry_run;
            let (client, server, relay) = limited_peer(
                SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &destination,
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: dry_run,
                    intent: super::policy::session_intent(&config),
                },
                CapabilitySet::empty(),
                CapabilitySet::empty(),
            )
            .await;
            let mut client = client.unwrap();
            super::push::execute_with_handle(
                &source,
                &destination,
                client.request_handle(),
                &config,
                ScanOptions::default(),
            )
            .await
            .unwrap();
            client.finish().await.unwrap();
            server.await.unwrap().unwrap();
            relay.await.unwrap();
            if dry_run {
                assert!(!missing.exists());
            } else {
                assert_eq!(
                    std::fs::read(destination.join("directory/file")).unwrap(),
                    b"SOURCE payload"
                );
            }
            assert_eq!(
                std::fs::read(source.join("directory/file")).unwrap(),
                b"SOURCE payload"
            );
        }
    })
    .await
    .expect("namespace preflight and admitted acquisition must finish");
}

#[tokio::test]
async fn older_peer_without_parent_batch_still_preflights_present_push_and_preview() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        for dry_run in [true, false] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("source");
            let destination = fixture.path().join("destination");
            for (root, contents) in [
                (&source, b"SOURCE payload".as_slice()),
                (&destination, b"OLD"),
            ] {
                std::fs::create_dir_all(root.join("directory")).unwrap();
                std::fs::write(root.join("directory/file"), contents).unwrap();
            }
            let mut config = SyncConfig::test_default();
            config.dry_run = dry_run;
            let (client, server, relay) = limited_peer(
                SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &destination,
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: dry_run,
                    intent: super::policy::session_intent(&config),
                },
                CapabilitySet::empty(),
                CapabilitySet::NAMESPACE_PARENT_BATCH | CapabilitySet::TREE_SPELLING,
            )
            .await;
            let mut client = client.unwrap();
            let remote = client.request_handle();
            assert!(!remote
                .begin_namespace_qualification()
                .await
                .unwrap()
                .wants_scanned_parents());
            super::push::execute_with_handle(
                &source,
                &destination,
                remote,
                &config,
                ScanOptions::default(),
            )
            .await
            .unwrap();
            client.finish().await.unwrap();
            server.await.unwrap().unwrap();
            relay.await.unwrap();
            assert_eq!(
                std::fs::read(destination.join("directory/file")).unwrap(),
                if dry_run {
                    b"OLD".as_slice()
                } else {
                    b"SOURCE payload"
                }
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn remote_preservation_admission_precedes_directory_root_and_backup_effects() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        for pull in [false, true] {
            for pending in [false, true] {
                for (unavailable, feature) in [
                    (CapabilitySet::ACL, "ACLs"),
                    (CapabilitySet::XATTR, "xattrs"),
                    (CapabilitySet::HARDLINK, "hardlinks"),
                    (CapabilitySet::BSD_FLAGS, "BSD flags"),
                ] {
                    let fixture = tempfile::tempdir().unwrap();
                    let source = fixture.path().join("source");
                    let missing = fixture.path().join("missing");
                    let destination = if pending {
                        missing.join("parents/destination")
                    } else {
                        fixture.path().join("destination")
                    };
                    std::fs::create_dir(&source).unwrap();
                    // Directory preparation precedes leaf work in the actual
                    // controller; the update also exercises PUSH backup risk.
                    std::fs::create_dir(source.join("a-directory")).unwrap();
                    std::fs::write(source.join("z-file"), b"replacement content").unwrap();
                    if !pending {
                        std::fs::create_dir(&destination).unwrap();
                        std::fs::write(destination.join("z-file"), b"OLD").unwrap();
                    }
                    let before = (!pending).then(|| {
                        (
                            observation(&destination),
                            observation(&destination.join("z-file")),
                        )
                    });
                    let mut config = SyncConfig::test_default();
                    config.backup = Some(sy::engine::backup::BackupMode::Simple);
                    // ACL refusal includes an independently supported request:
                    // support for xattrs must not waive unsupported ACLs.
                    config.preserve.xattrs =
                        unavailable == CapabilitySet::XATTR || unavailable == CapabilitySet::ACL;
                    config.preserve.acls = unavailable == CapabilitySet::ACL;
                    config.preserve.hardlinks = unavailable == CapabilitySet::HARDLINK;
                    config.preserve.flags = unavailable == CapabilitySet::BSD_FLAGS;
                    let (client, server, relay) = limited_peer(
                        if pull {
                            SessionQuery::Source {
                                path: &source,
                                contents: true,
                                intent: super::policy::session_intent(&config),
                            }
                        } else {
                            SessionQuery::Destination {
                                assume_exclusive_destination: false,
                                path: &destination,
                                source: crate::rooted_fs::operand::SourceShape::Directory {
                                    basename: None,
                                },
                                preview: false,
                                intent: super::policy::session_intent(&config),
                            }
                        },
                        unavailable,
                        CapabilitySet::empty(),
                    )
                    .await;
                    let error = match client {
                        Ok(mut client) => {
                            let _ = client.shutdown().await;
                            None
                        }
                        Err(error) => Some(error),
                    };
                    let server_result = server.await.unwrap();
                    relay.await.unwrap();
                    let known_missing = super::policy::session_intent(&config)
                        .preservation
                        .missing_feature(&crate::endpoint::Capabilities::local())
                        .is_some();
                    if known_missing {
                        assert!(matches!(
                            server_result,
                            Err(crate::remote::serve::ServeError::Session(
                                RemoteSessionError::Control(crate::remote::RemoteError::Protocol(
                                    ProtocolError::CleanEof
                                ))
                            ))
                        ));
                    } else {
                        server_result.unwrap();
                    }
                    assert!(
                        matches!(error, Some(RemoteSessionError::Control(
                            crate::remote::RemoteError::PreservationUnavailable { feature: missing }
                        )) if missing == feature),
                        "pull={pull} pending={pending}: {error:?}"
                    );
                    if pending {
                        assert!(
                            !missing.exists(),
                            "{feature}: acquired missing destination parents"
                        );
                    } else {
                        assert_eq!(
                            Some((
                                observation(&destination),
                                observation(&destination.join("z-file")),
                            )),
                            before,
                            "{feature}: destination metadata changed"
                        );
                        assert_eq!(std::fs::read(destination.join("z-file")).unwrap(), b"OLD");
                        assert_eq!(
                            std::fs::read_dir(&destination).unwrap().count(),
                            1,
                            "{feature}: directory or backup published before refusal"
                        );
                    }
                    assert_eq!(
                        std::fs::read(source.join("z-file")).unwrap(),
                        b"replacement content"
                    );
                }
            }
        }
    })
    .await
    .expect("preservation admission did not drain");
}
