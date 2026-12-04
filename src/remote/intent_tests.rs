use super::*;
use crate::protocol::{OperandRequest, PreservationRequest, SourceShape};
use crate::remote::operand::SessionQuery;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::{ClientRemoteSession, RemoteSessionError};
use bytes::Bytes;
use futures::TryStreamExt;
use tokio::io::AsyncReadExt;

fn requirements() -> [(CapabilitySet, PreservationRequest, &'static str); 4] {
    [
        (
            CapabilitySet::XATTR,
            PreservationRequest {
                xattrs: true,
                ..Default::default()
            },
            "xattrs",
        ),
        (
            CapabilitySet::ACL,
            PreservationRequest {
                acls: true,
                ..Default::default()
            },
            "ACLs",
        ),
        (
            CapabilitySet::HARDLINK,
            PreservationRequest {
                hardlinks: true,
                ..Default::default()
            },
            "hardlinks",
        ),
        (
            CapabilitySet::BSD_FLAGS,
            PreservationRequest {
                flags: true,
                ..Default::default()
            },
            "BSD flags",
        ),
    ]
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), kind: FrameKind, payload: Bytes) {
    write_frame(writer, &Frame::control(kind, payload).unwrap())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

async fn refused_open(
    operation: Operation,
    intent: SessionIntent,
    capabilities: CapabilitySet,
    platform: Platform,
    existing: bool,
) -> RemoteError {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("empty");
    if existing {
        std::fs::create_dir(&root).unwrap();
    }
    let (mut peer, server_io) = tokio::io::duplex(4096);
    let (mut reader, mut writer) = tokio::io::split(server_io);
    let server = tokio::spawn(async move { server_handshake(&mut reader, &mut writer).await });
    let hello =
        ClientHello::new(SUPPORTED_VERSIONS, capabilities, platform, "intent-peer").unwrap();
    send(&mut peer, FrameKind::ClientHello, hello.encode().unwrap()).await;
    let open = SessionOpen {
        assume_exclusive_destination: false,
        operation,
        path: encode_target_root(&root, platform.os).unwrap(),
        operand: match operation {
            Operation::Pull => OperandRequest::Source { contents: true },
            Operation::Push | Operation::PreviewPush => OperandRequest::Destination {
                source: SourceShape::Directory { basename: None },
            },
        },
        intent,
    };
    send(&mut peer, FrameKind::SessionOpen, open.encode().unwrap()).await;
    let result = server.await.unwrap();
    drop(peer);
    if existing {
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    } else {
        assert!(!root.exists());
    }
    result.unwrap_err()
}

#[tokio::test]
async fn server_admits_every_preservation_minimum_before_binding_even_without_work() {
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        for existing in [false, true] {
            for (capability, preservation, expected) in requirements() {
                let mut offered = process_capabilities();
                offered.remove(capability);
                let error = refused_open(
                    operation,
                    SessionIntent {
                        preservation,
                        ..Default::default()
                    },
                    offered,
                    Platform::current(),
                    existing,
                )
                .await;
                assert!(
                    matches!(error, RemoteError::PreservationUnavailable { feature } if feature == expected),
                    "{operation:?} {expected}: {error:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn server_refuses_pull_following_and_cross_platform_acl_intent_before_binding() {
    let error = refused_open(
        Operation::Pull,
        SessionIntent {
            follow_source_symlinks: true,
            ..Default::default()
        },
        process_capabilities(),
        Platform::current(),
        false,
    )
    .await;
    assert!(matches!(error, RemoteError::SourceFollowingUnsupported));
    let other = Platform {
        os: if Platform::current().os == PlatformOs::Linux {
            PlatformOs::Macos
        } else {
            PlatformOs::Linux
        },
        ..Platform::current()
    };
    let error = refused_open(
        Operation::Push,
        SessionIntent {
            preservation: PreservationRequest {
                acls: true,
                ..Default::default()
            },
            ..Default::default()
        },
        process_capabilities() | CapabilitySet::ACL,
        other,
        false,
    )
    .await;
    assert!(matches!(
        error,
        RemoteError::PreservationUnavailable { feature: "ACLs" }
    ));
}

#[tokio::test]
async fn client_rejects_ready_that_drops_an_admitted_minimum() {
    for (capability, preservation, expected) in requirements() {
        if !process_capabilities().contains(capability) {
            continue;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("not-created");
        let intent = SessionIntent {
            preservation,
            ..Default::default()
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(client_io);
        let (mut peer_reader, mut peer_writer) = tokio::io::split(server_io);
        let peer = tokio::spawn(async move {
            let hello = read_frame(&mut peer_reader).await.unwrap();
            let hello = ClientHello::decode(hello.payload()).unwrap();
            let response = ServerHello::new(
                SUPPORTED_VERSIONS.max,
                hello.capabilities,
                Platform::current(),
                "minimum-peer",
            )
            .unwrap();
            send(
                &mut peer_writer,
                FrameKind::ServerHello,
                response.encode().unwrap(),
            )
            .await;
            let open = read_frame(&mut peer_reader).await.unwrap();
            let open = SessionOpen::decode(open.payload()).unwrap();
            assert_eq!(open.intent, intent);
            let mut ready = SessionReady::new(hello.capabilities, 0);
            ready.capabilities.remove(capability);
            ready.pending = true;
            ready.validate_for(&open).unwrap();
            send(
                &mut peer_writer,
                FrameKind::SessionReady,
                ready.encode().unwrap(),
            )
            .await;
            let mut byte = [0];
            assert_eq!(peer_reader.read(&mut byte).await.unwrap(), 0);
        });
        let result = ClientRemoteSession::connect(
            reader,
            writer,
            SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root,
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent,
            },
            RouterConfig::default(),
        )
        .await;
        let error = match result {
            Ok(mut session) => {
                let _ = session.shutdown().await;
                None
            }
            Err(error) => Some(error),
        };
        peer.await.unwrap();
        assert!(
            matches!(error, Some(RemoteSessionError::Control(RemoteError::PreservationUnavailable { feature })) if feature == expected),
            "{expected}: {error:?}"
        );
        assert!(!root.exists());
    }
}

#[cfg(feature = "acl")]
#[tokio::test]
async fn client_rejects_known_cross_platform_acl_minimum() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("not-disclosed");
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(client_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(server_io);
    let peer = tokio::spawn(async move {
        let hello = read_frame(&mut peer_reader).await.unwrap();
        let hello = ClientHello::decode(hello.payload()).unwrap();
        let platform = Platform {
            os: if Platform::current().os == PlatformOs::Linux {
                PlatformOs::Macos
            } else {
                PlatformOs::Linux
            },
            ..Platform::current()
        };
        let response = ServerHello::new(
            SUPPORTED_VERSIONS.max,
            hello.capabilities | CapabilitySet::ACL,
            platform,
            "cross-acl-peer",
        )
        .unwrap();
        send(
            &mut peer_writer,
            FrameKind::ServerHello,
            response.encode().unwrap(),
        )
        .await;
        assert_eq!(
            read_frame(&mut peer_reader).await.unwrap().kind(),
            FrameKind::SessionOpen
        );
        let mut byte = [0];
        assert_eq!(peer_reader.read(&mut byte).await.unwrap(), 0);
    });
    let result = ClientRemoteSession::connect(
        reader,
        writer,
        SessionQuery::Source {
            path: &root,
            contents: true,
            intent: SessionIntent {
                preservation: PreservationRequest {
                    acls: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        RouterConfig::default(),
    )
    .await;
    let error = match result {
        Ok(mut session) => {
            let _ = session.shutdown().await;
            None
        }
        Err(error) => Some(error),
    };
    peer.await.unwrap();
    assert!(matches!(
        error,
        Some(RemoteSessionError::Control(
            RemoteError::PreservationUnavailable { feature: "ACLs" }
        ))
    ));
    assert!(!root.exists());
}

#[tokio::test]
async fn native_pull_following_is_refused_before_any_source_binding() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("missing-source");
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(client_io);
    let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
    let server =
        tokio::spawn(async move { server_handshake(&mut server_reader, &mut server_writer).await });
    let result = ClientRemoteSession::connect(
        reader,
        writer,
        SessionQuery::Source {
            path: &root,
            contents: true,
            intent: SessionIntent {
                follow_source_symlinks: true,
                ..Default::default()
            },
        },
        RouterConfig::default(),
    )
    .await;
    let error = match result {
        Ok(mut session) => {
            let _ = session.shutdown().await;
            None
        }
        Err(error) => Some(error),
    };
    assert!(server.await.unwrap().is_err());
    assert!(matches!(
        error,
        Some(RemoteSessionError::Control(
            RemoteError::SourceFollowingUnsupported
        ))
    ));
    assert!(!root.exists());
}

#[tokio::test]
async fn empty_minimum_allows_supported_dynamic_metadata_and_never_remote_following() {
    use crate::engine::domain::RelativePath;
    use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    ::xattr::set(root.path().join("file"), "user.dynamic", b"value").unwrap();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(client_io);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        server_reader,
        server_writer,
        RouterConfig::default(),
    ));
    let mut client = ClientRemoteSession::connect(
        reader,
        writer,
        SessionQuery::Source {
            path: root.path(),
            contents: true,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let handle = client.request_handle();
    assert_eq!(handle.intent(), SessionIntent::default());
    let request = ScanRequest {
        metadata: EntryMetadataRequest {
            identity: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let entries: Vec<_> = handle
        .scan(request)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let entry = entries
        .iter()
        .find(|e| e.path == RelativePath::new("file").unwrap())
        .unwrap();
    let attrs = handle
        .read_xattrs(&entry.path, entry.kind, entry.identity.unwrap())
        .await
        .unwrap();
    assert!(attrs
        .iter()
        .any(|(name, value)| name == "user.dynamic" && value == b"value"));
    let result = handle
        .scan(ScanRequest {
            follow_symlinks: true,
            ..request
        })
        .await;
    let refused = match result {
        Ok(stream) => stream.try_collect::<Vec<_>>().await.is_err(),
        Err(_) => true,
    };
    let _ = client.shutdown().await;
    assert!(server.await.unwrap().is_err());
    assert!(refused);
}
