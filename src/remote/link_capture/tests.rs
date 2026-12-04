use super::*;
use crate::endpoint::connected::ConnectedSource;
use crate::endpoint::destination::Destination;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::source::{Source, SourceError};
use crate::engine::domain::{EntryKind, RelativePath};
use crate::engine::link::{LinkError, LinkPlan};
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::{
    ClientRemoteSession, IncomingRequest, RemoteSessionError, ServerRemoteSession,
};
use bytes::Bytes;
use futures::TryStreamExt;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn link_capture_refuses_wrong_role_and_selected_source_sibling_before_native_work() {
    for wrong_scope in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("selected");
        std::os::unix::fs::symlink("dangling", &input).unwrap();
        std::fs::write(root.path().join("sibling"), b"KEEP").unwrap();
        let config = RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        };
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session = ServerRemoteSession::accept(sr, sw, config).await.unwrap();
            session.next_request().await
        });
        let (operation, operand) = if wrong_scope {
            (Operation::Pull, input.as_path())
        } else {
            (Operation::Push, root.path())
        };
        let client = ClientRemoteSession::connect(
            cr,
            cw,
            match operation {
                crate::protocol::Operation::Pull => crate::remote::operand::SessionQuery::Source {
                    path: operand,
                    contents: true,
                    intent: Default::default(),
                },
                operation => crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: operand,
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: operation == crate::protocol::Operation::PreviewPush,
                    intent: Default::default(),
                },
            },
            config,
        )
        .await
        .unwrap();
        let remote = client.request_handle();
        if !wrong_scope {
            let result = ConnectedSource { remote: &remote }.validate_link();
            assert!(matches!(
                result,
                Err(RemoteSessionError::OperationMismatch {
                    kind: FrameKind::Metadata,
                    ..
                })
            ));
        }
        // Bypass the CLIENT role guard to exercise the untrusted opener boundary.
        let sender = client.sender();
        let inbox = sender.open_stream().unwrap();
        let request = WireLinkCapture {
            path: encode_relative_path(std::path::Path::new("sibling")).unwrap(),
            identity: [7; 32],
        };
        sender
            .send(
                Frame::new(
                    FrameKind::Metadata,
                    FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                    inbox.stream_id(),
                    request.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        if wrong_scope {
            assert!(matches!(
                result,
                Err(RemoteSessionError::Scope(
                    crate::remote::runtime::ScopeError::ScopeMismatch {
                        kind: FrameKind::Metadata,
                        ..
                    }
                ))
            ));
        } else {
            assert!(matches!(
                result,
                Err(RemoteSessionError::OperationMismatch {
                    kind: FrameKind::Metadata,
                    ..
                })
            ));
        }
        assert_eq!(
            std::fs::read_link(&input).unwrap(),
            std::path::Path::new("dangling")
        );
        assert_eq!(std::fs::read(root.path().join("sibling")).unwrap(), b"KEEP");
        drop(inbox);
        drop(remote);
        drop(client);
    }
}

#[tokio::test]
async fn malformed_link_capture_cannot_start_destination_effects_or_source_completion_rpc() {
    for case in [
        "empty",
        "empty-target",
        "truncated",
        "trailing",
        "nanos",
        "nul",
        "oversize",
        "kind",
        "ack-flags",
    ] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let output = destination.path().join("target");
        std::fs::write(&output, b"OLD").unwrap();
        let old = crate::endpoint::local_entry_scan::local_entry_stream(
            destination.path().into(),
            Default::default(),
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
        let mut candidate = Entry::symlink(
            RelativePath::new("link").unwrap(),
            "scan".into(),
            Timestamp::UNIX_EPOCH,
        );
        candidate.identity = Some(EntryIdentity::from_bytes([7; 32]));
        let config = RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        };
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let peer = tokio::spawn(async move {
            let mut session = ServerRemoteSession::accept(sr, sw, config).await.unwrap();
            let Some(IncomingRequest::Metadata(incoming)) = session.next_request().await.unwrap()
            else {
                panic!("expected SOURCE link capture")
            };
            let request = WireLinkCapture::decode(incoming.first.frame().payload()).unwrap();
            assert_eq!(request.identity, [7; 32]);
            let stream = incoming.first.frame().stream_id();
            drop(incoming);
            let target = match case {
                "empty-target" => b"".as_slice(),
                "nul" => b"bad\0target",
                _ => b"captured-target",
            };
            let nanos = if case == "nanos" {
                1_000_000_000u32
            } else {
                123u32
            };
            let mut payload = postcard::to_allocvec(&((12i64, nanos), target)).unwrap();
            match case {
                "empty" => payload.clear(),
                "truncated" => {
                    payload.pop();
                }
                "trailing" => payload.push(0),
                "oversize" => payload = vec![0; crate::protocol::MAX_WIRE_PATH_BYTES + 33],
                _ => {}
            }
            let kind = if case == "kind" {
                FrameKind::FileMetadata
            } else {
                FrameKind::Ack
            };
            let flags = if case == "ack-flags" {
                FrameFlags::FINAL
            } else {
                FrameFlags::empty()
            };
            session
                .sender()
                .send(Frame::new(kind, flags, stream, Bytes::from(payload)).unwrap())
                .await
                .unwrap();
            assert!(
                session.next_request().await.unwrap().is_none(),
                "no SOURCE fallback or completion RPC"
            );
        });
        let client = ClientRemoteSession::connect(
            cr,
            cw,
            crate::remote::operand::SessionQuery::Source {
                path: source.path(),
                contents: true,
                intent: Default::default(),
            },
            config,
        )
        .await
        .unwrap();
        let remote = client.request_handle();
        let endpoint = LocalEndpoint::new(destination.path().into());
        let result = crate::engine::link::prepare(
            Source::Connected(ConnectedSource { remote: &remote }),
            Destination::Native(&endpoint),
            LinkPlan {
                source: &candidate,
                destination_path: &old.path,
                old: Some(&old),
                preserve_times: true,
            },
            Arc::new(PublicationAdmission::default()),
            None,
        )
        .await;
        let Err(LinkError::Source(SourceError::Session(RemoteSessionError::Metadata(error)))) =
            result
        else {
            panic!("expected a SOURCE capture refusal: {case}");
        };
        match case {
            "kind" => assert!(matches!(error, RemoteMetadataError::InvalidAck)),
            "ack-flags" => assert!(matches!(error, RemoteMetadataError::Router(_))),
            "nul" => assert!(matches!(
                error,
                RemoteMetadataError::Path(crate::remote::path::RemotePathError::PathContainsNul)
            )),
            _ => assert!(matches!(error, RemoteMetadataError::Protocol(_))),
        }
        assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
        assert_eq!(
            crate::endpoint::local_identity::metadata_identity(
                &std::fs::metadata(&output).unwrap(),
                EntryKind::File
            ),
            old.identity
        );
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 0);
        drop(remote);
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
    }
}
