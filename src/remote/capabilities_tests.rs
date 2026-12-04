#[path = "capabilities_tests/admission.rs"]
mod admission;

use super::*;
use crate::protocol::SourceShape;

fn other_acl_platform() -> Platform {
    Platform {
        os: match Platform::current().os {
            PlatformOs::Linux => PlatformOs::Macos,
            _ => PlatformOs::Linux,
        },
        ..Platform::current()
    }
}

async fn send_control<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: FrameKind,
    payload: bytes::Bytes,
) {
    write_frame(writer, &Frame::control(kind, payload).unwrap())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

#[tokio::test]
async fn server_does_not_negotiate_incompatible_acl_principals() {
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        let root = tempfile::tempdir().unwrap();
        let (mut client, server_io) = tokio::io::duplex(4096);
        let (mut reader, mut writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move { server_handshake(&mut reader, &mut writer).await });
        let hello = ClientHello::new(
            SUPPORTED_VERSIONS,
            process_capabilities() | CapabilitySet::ACL,
            other_acl_platform(),
            "other-acl-platform",
        )
        .unwrap();
        send_control(&mut client, FrameKind::ClientHello, hello.encode().unwrap()).await;
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation,
            path: encode_target_root(root.path(), Platform::current().os).unwrap(),
            operand: match operation {
                crate::protocol::Operation::Pull => {
                    crate::protocol::OperandRequest::Source { contents: true }
                }
                _ => crate::protocol::OperandRequest::Destination {
                    source: crate::protocol::SourceShape::Directory { basename: None },
                },
            },
            intent: Default::default(),
        };
        send_control(&mut client, FrameKind::SessionOpen, open.encode().unwrap()).await;
        let response = read_handshake_frame(&mut client, FrameKind::ServerHello)
            .await
            .unwrap();
        assert_eq!(
            ServerHello::decode(response.payload()).unwrap().version,
            SUPPORTED_VERSIONS.max
        );
        let ready = read_handshake_frame(&mut client, FrameKind::SessionReady)
            .await
            .unwrap();
        let ready = SessionReady::decode(ready.payload()).unwrap();
        let opened = server.await.unwrap().unwrap();
        ready.validate_for(&open).unwrap();
        assert_eq!(ready, opened.ready);
        assert!(ready.capabilities.contains(CapabilitySet::BLAKE3));
        assert!(
            !ready.capabilities.contains(CapabilitySet::ACL),
            "{operation:?}"
        );
        let capabilities = EndpointCapabilities::from_negotiated_wire(ready.capabilities, 0);
        let error = crate::protocol::PreservationRequest {
            acls: true,
            ..Default::default()
        }
        .validate(&capabilities)
        .unwrap_err();
        assert!(matches!(
            error,
            transfer::RemoteTransferError::PreservationUnavailable { feature: "ACLs" }
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
fn acl_negotiation_requires_the_same_supported_native_principals() {
    let platforms = [
        PlatformOs::Linux,
        PlatformOs::Macos,
        PlatformOs::Windows,
        PlatformOs::Other(0),
        PlatformOs::Other(42),
    ];
    for client_os in platforms {
        for server_os in platforms {
            let client_capabilities =
                CapabilitySet::ACL | CapabilitySet::BLAKE3 | CapabilitySet::XATTR;
            let server_capabilities =
                CapabilitySet::ACL | CapabilitySet::BLAKE3 | CapabilitySet::HARDLINK;
            let client = ClientHello::new(
                SUPPORTED_VERSIONS,
                client_capabilities,
                Platform {
                    os: client_os,
                    ..Platform::current()
                },
                "client",
            )
            .unwrap();
            let server = ServerHello::new(
                SUPPORTED_VERSIONS.max,
                server_capabilities,
                Platform {
                    os: server_os,
                    ..Platform::current()
                },
                "server",
            )
            .unwrap();
            let same_principals = matches!(
                (client_os, server_os),
                (PlatformOs::Linux, PlatformOs::Linux) | (PlatformOs::Macos, PlatformOs::Macos)
            );
            let expected = if same_principals {
                CapabilitySet::BLAKE3 | CapabilitySet::ACL
            } else {
                CapabilitySet::BLAKE3
            };
            assert_eq!(negotiated_capabilities(&client, &server), expected);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ReadyCase {
    ServerDidNotOffer,
    ClientDidNotOffer,
    UnknownCapability,
    #[cfg(feature = "acl")]
    IncompatibleAclPrincipals,
    ValidSubset,
}

async fn client_with_ready(operation: Operation, case: ReadyCase) -> Result<ClientSession> {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("not-created");
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
    let (mut reader, mut writer) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        let frame = read_handshake_frame(&mut reader, FrameKind::ClientHello)
            .await
            .unwrap();
        let hello = ClientHello::decode(frame.payload()).unwrap();
        let mut capabilities = hello.capabilities;
        let (platform, ready_capabilities) = match case {
            ReadyCase::ServerDidNotOffer => {
                capabilities.remove(CapabilitySet::BLAKE3);
                (Platform::current(), CapabilitySet::BLAKE3)
            }
            ReadyCase::ClientDidNotOffer => {
                assert!(!hello.capabilities.contains(CapabilitySet::RANDOM_WRITE));
                capabilities.insert(CapabilitySet::RANDOM_WRITE);
                (Platform::current(), CapabilitySet::RANDOM_WRITE)
            }
            ReadyCase::UnknownCapability => {
                let unknown = CapabilitySet::from_bits_retain(1 << 63);
                capabilities.insert(unknown);
                (Platform::current(), unknown)
            }
            #[cfg(feature = "acl")]
            ReadyCase::IncompatibleAclPrincipals => {
                assert!(hello.capabilities.contains(CapabilitySet::ACL));
                (other_acl_platform(), CapabilitySet::ACL)
            }
            ReadyCase::ValidSubset => (other_acl_platform(), CapabilitySet::BLAKE3),
        };
        let response =
            ServerHello::new(SUPPORTED_VERSIONS.max, capabilities, platform, "ready-peer").unwrap();
        send_control(
            &mut writer,
            FrameKind::ServerHello,
            response.encode().unwrap(),
        )
        .await;
        let frame = read_handshake_frame(&mut reader, FrameKind::SessionOpen)
            .await
            .unwrap();
        let open = SessionOpen::decode(frame.payload()).unwrap();
        assert_eq!(open.operation, operation);
        let mut ready = SessionReady::new(ready_capabilities, 0);
        if operation == Operation::Pull {
            ready.source_shape = Some(SourceShape::Directory { basename: None });
        }
        ready.validate_for(&open).unwrap();
        send_control(
            &mut writer,
            FrameKind::SessionReady,
            ready.encode().unwrap(),
        )
        .await;
        // The client must not send any data-plane request during negotiation.
        use tokio::io::AsyncReadExt;
        let mut byte = [0];
        assert_eq!(reader.read(&mut byte).await.unwrap(), 0);
    });
    let result = client_handshake(
        &mut client_reader,
        &mut client_writer,
        &match operation {
            crate::protocol::Operation::Pull => crate::remote::operand::SessionQuery::Source {
                path: &root,
                contents: true,
                intent: Default::default(),
            },
            operation => crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root,
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: operation == crate::protocol::Operation::PreviewPush,
                intent: Default::default(),
            },
        },
    )
    .await;
    drop(client_reader);
    drop(client_writer);
    server.await.unwrap();
    assert!(!root.exists());
    result
}

#[tokio::test]
async fn client_rejects_ready_capabilities_outside_both_hello_declarations() {
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        for case in [
            ReadyCase::ServerDidNotOffer,
            ReadyCase::ClientDidNotOffer,
            ReadyCase::UnknownCapability,
        ] {
            let result = client_with_ready(operation, case).await;
            assert!(
                matches!(
                    result,
                    Err(RemoteError::Protocol(ProtocolError::InvalidMessage(
                        "session capabilities exceed negotiation"
                    )))
                ),
                "{operation:?} {case:?}: {result:?}"
            );
        }
    }
}

#[cfg(feature = "acl")]
#[tokio::test]
async fn client_rejects_ready_acl_capability_with_incompatible_principals() {
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        let result = client_with_ready(operation, ReadyCase::IncompatibleAclPrincipals).await;
        assert!(
            matches!(
                result,
                Err(RemoteError::Protocol(ProtocolError::InvalidMessage(
                    "session capabilities exceed negotiation"
                )))
            ),
            "{operation:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn a_peer_may_negotiate_fewer_capabilities_without_requiring_acl_translation() {
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        let session = client_with_ready(operation, ReadyCase::ValidSubset)
            .await
            .unwrap();
        assert!(session.capabilities.blake3);
        assert!(!session.capabilities.preserve_acls);
        assert!(!session.capabilities.preserve_xattrs);
        assert_eq!(session.ready.capabilities, CapabilitySet::BLAKE3);
    }
}
