//! One read-only SOURCE capture. No payload reader or completion lease crosses
//! its response; the native worker closes before the reply is encoded/sent.
use crate::endpoint::io::{Preservation, PreservationRequest};
use crate::endpoint::source_capture::CaptureRequest;
use crate::endpoint::source_metadata::{CapturedMetadata, MetadataCaptureRequest};
use crate::engine::domain::{Entry, EntryIdentity, Timestamp};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, StreamId, WireAcl, WireFileMetadata,
    WireMetadataCapture, WireMetadataCaptureResult, WireMetadataKind, WireXattr, WireXattrResult,
};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding,
};
use crate::remote::router::RouterSender;
use crate::remote::runtime::metadata::{RemoteMetadataError, Result};
use crate::rooted_fs::RootedFs;

pub(crate) async fn request(
    sender: &RouterSender,
    source: &Entry,
    capture: MetadataCaptureRequest,
    peer: PlatformOs,
) -> Result<CapturedMetadata> {
    ensure_compatible_path_encoding(peer)?;
    let preservation = capture.preservation();
    let identity = source
        .identity
        .filter(|_| source.is_file() || source.is_directory())
        .ok_or_else(|| RemoteMetadataError::MissingObservation(source.path.clone()))?;
    let mut request = WireMetadataCapture::new(
        encode_relative_path(source.path.as_path())?,
        *identity.as_bytes(),
        if source.is_directory() {
            WireMetadataKind::Directory
        } else {
            WireMetadataKind::File
        },
        if source.is_directory() {
            0
        } else {
            source.size
        },
        preservation.preservation.xattrs,
        preservation.preservation.acl,
        preservation.flags,
    );
    request.directory_access = capture.directory_access();
    let payload = request.encode()?;
    let mut inbox = sender.open_stream()?;
    let stream = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::Metadata,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            stream,
            payload,
        )?)
        .await?;
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteMetadataError::UnexpectedStreamEnd {
            stream_id: stream.get(),
        })?;
    let frame = routed.frame();
    if frame.kind() != FrameKind::Ack || !frame.flags().is_empty() || frame.stream_id() != stream {
        return Err(RemoteMetadataError::InvalidAck);
    }
    let result = WireMetadataCaptureResult::decode(frame.payload(), &request)?;
    let modified =
        result
            .metadata
            .modified()
            .to_system_time()
            .ok_or(ProtocolError::InvalidMessage(
                "captured SOURCE timestamp exceeds native range",
            ))?;
    Ok(CapturedMetadata {
        metadata: crate::endpoint::FileMetadata {
            size: result.metadata.size(),
            modified,
            is_dir: request.kind == WireMetadataKind::Directory,
            is_symlink: false,
            #[cfg(unix)]
            mode: result
                .metadata
                .unix_mode()
                .ok_or(ProtocolError::InvalidMessage(
                    "captured SOURCE mode is absent",
                ))?,
        },
        preservation: Preservation {
            xattrs: result.xattrs.map(|attrs| {
                attrs
                    .entries()
                    .iter()
                    .map(|attr| {
                        (
                            crate::remote::xattr::os_string_from_name(attr.name()),
                            attr.value().to_vec(),
                        )
                    })
                    .collect()
            }),
            acl: result.acl.map(|acl| acl.text().to_owned()),
        },
        flags: result.metadata.bsd_flags(),
        directory_acl: result.directory_acl,
    })
}

pub(crate) async fn serve(
    rooted: RootedFs,
    request: WireMetadataCapture,
    stream: StreamId,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    let path = decode_relative_path(request.path.clone(), peer)?;
    let mut candidate = match request.kind {
        WireMetadataKind::File => Entry::file(path, request.size, Timestamp::UNIX_EPOCH),
        WireMetadataKind::Directory => Entry::directory(path, Timestamp::UNIX_EPOCH),
    };
    candidate.identity = Some(EntryIdentity::from_bytes(request.identity));
    let capture = CapturedMetadata::open_candidate(
        rooted,
        candidate,
        if request.directory_access {
            MetadataCaptureRequest::DirectoryAccess
        } else {
            CaptureRequest {
                preservation: PreservationRequest {
                    xattrs: request.xattrs(),
                    acl: request.acl(),
                },
                flags: request.flags(),
            }
            .into()
        },
    )
    .await?;
    let modified = Timestamp::from_system_time(capture.metadata.modified).ok_or(
        ProtocolError::InvalidMessage("captured SOURCE timestamp exceeds wire range"),
    )?;
    #[cfg(unix)]
    let mode = Some(capture.metadata.mode & 0o7777);
    #[cfg(not(unix))]
    let mode = None;
    let xattrs = capture
        .preservation
        .xattrs
        .map(|attrs| {
            attrs
                .into_iter()
                .map(|(name, value)| WireXattr::new(crate::remote::xattr::name_bytes(&name), value))
                .collect::<crate::protocol::Result<Vec<_>>>()
                .and_then(WireXattrResult::new)
        })
        .transpose()?;
    let result = WireMetadataCaptureResult {
        metadata: WireFileMetadata::new(capture.metadata.size, mode, modified, capture.flags)?,
        xattrs,
        acl: capture.preservation.acl.map(WireAcl::new).transpose()?,
        directory_acl: capture.directory_acl,
    };
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream,
            result.encode()?,
        )?)
        .await?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::engine::action::WorkLocation;
    use crate::engine::domain::{RelativePath, SyncOp};
    use crate::engine::executor::{ExecutionError, SyncExecutor};
    use crate::engine::planner::ExecutionPolicy;
    use crate::engine::scheduler::Scheduler;
    use crate::remote::router::RouterConfig;
    use crate::remote::runtime::{
        ClientRemoteSession, IncomingRequest, RemoteSessionError, ServerRemoteSession,
    };
    use bytes::Bytes;
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    #[tokio::test]
    async fn malformed_closed_capture_response_cannot_start_destination_metadata_effects() {
        for case in [
            "empty",
            "truncated",
            "trailing",
            "size",
            "mode",
            "nanos",
            "missing-mode",
            "extra-xattrs",
            "extra-directory-acl",
            "missing-xattrs",
            "flags",
            "extra-flags",
            "ack-flags",
            "kind",
        ] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            std::fs::write(source.path().join("file"), b"SOURCE!").unwrap();
            let output = destination.path().join("file");
            std::fs::write(&output, b"OLDOLD!").unwrap();
            let before = std::fs::metadata(&output).unwrap();
            let old = crate::endpoint::local_entry_scan::local_entry_stream(
                destination.path().to_path_buf(),
                Default::default(),
            );
            let mut entries = futures::TryStreamExt::try_collect::<Vec<_>>(old)
                .await
                .unwrap();
            let destination_entry = entries.remove(0);
            let mut candidate =
                Entry::file(RelativePath::new("file").unwrap(), 7, Timestamp::UNIX_EPOCH);
            candidate.identity = Some(EntryIdentity::from_bytes([7; 32]));
            candidate.unix_mode = Some(0o600);
            let request_xattrs = case == "missing-xattrs";
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (sr, sw) = tokio::io::split(server_io);
            let (cr, cw) = tokio::io::split(client_io);
            let config = RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            };
            let peer = tokio::spawn(async move {
                // The untrusted SOURCE response is the isolation boundary; the
                // real client/coordinator/native DEST operation stay under test.
                let mut session = ServerRemoteSession::accept(sr, sw, config).await.unwrap();
                let Some(IncomingRequest::Metadata(incoming)) =
                    session.next_request().await.unwrap()
                else {
                    panic!("expected one SOURCE metadata request");
                };
                let wire = WireMetadataCapture::decode(incoming.first.frame().payload()).unwrap();
                assert_eq!(wire.xattrs(), request_xattrs);
                let stream = incoming.first.frame().stream_id();
                drop(incoming);
                let size = if case == "size" { 8_u64 } else { 7 };
                let mode: Option<u32> = match case {
                    "mode" => Some(0o100600),
                    "missing-mode" => None,
                    _ => Some(0o600),
                };
                let nanos = if case == "nanos" {
                    1_000_000_000_u32
                } else {
                    0
                };
                let flags = match case {
                    "flags" => Some(0_u32),
                    "extra-flags" => Some(1_u32),
                    _ => None,
                };
                // Independent primitive wire encoding permits malformed values
                // that the validated production DTO constructors cannot mint.
                let metadata = (size, mode, (123_i64, nanos), flags);
                let attrs = (case == "extra-xattrs").then(Vec::<(&[u8], &[u8])>::new);
                let directory_acl = (case == "extra-directory-acl").then_some([7_u8; 32]);
                let mut payload =
                    postcard::to_allocvec(&(metadata, attrs, None::<&str>, directory_acl)).unwrap();
                match case {
                    "empty" => payload.clear(),
                    "truncated" => {
                        payload.pop();
                    }
                    "trailing" => payload.push(0),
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
                    "no fallback or completion SOURCE RPC"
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
            let executor = SyncExecutor::new(
                crate::endpoint::execution::EndpointPair::Pull {
                    source: client.request_handle(),
                    destination: (destination.path().to_path_buf()).into(),
                },
                Scheduler::new(Default::default()).unwrap(),
            )
            .with_xattrs(request_xattrs);
            let work = WorkLocation::Connected
                .lower(
                    SyncOp::Metadata {
                        source: candidate,
                        destination: destination_entry,
                    },
                    ExecutionPolicy {
                        preserve_permissions: true,
                        preserve_times: true,
                    },
                    request_xattrs,
                )
                .unwrap()
                .unwrap();
            let result = executor.execute(work).await;
            drop(executor);
            drop(client);
            tokio::time::timeout(Duration::from_secs(5), peer)
                .await
                .unwrap()
                .unwrap();
            if case == "ack-flags" {
                assert!(
                    matches!(
                        result,
                        Err(ExecutionError::Metadata(
                            crate::engine::metadata::MetadataError::Source(
                                crate::endpoint::source::SourceError::Session(
                                    RemoteSessionError::Metadata(RemoteMetadataError::Router(_))
                                )
                            )
                        ))
                    ),
                    "{case}: {result:?}"
                );
            } else if case == "kind" {
                assert!(
                    matches!(
                        result,
                        Err(ExecutionError::Metadata(
                            crate::engine::metadata::MetadataError::Source(
                                crate::endpoint::source::SourceError::Session(
                                    RemoteSessionError::Metadata(RemoteMetadataError::InvalidAck)
                                )
                            )
                        ))
                    ),
                    "{case}: {result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(ExecutionError::Metadata(
                            crate::engine::metadata::MetadataError::Source(
                                crate::endpoint::source::SourceError::Session(
                                    RemoteSessionError::Metadata(RemoteMetadataError::Protocol(_))
                                )
                            )
                        ))
                    ),
                    "{case}: {result:?}"
                );
            }
            if case == "missing-mode" {
                assert!(matches!(
                    result,
                    Err(ExecutionError::Metadata(
                        crate::engine::metadata::MetadataError::Source(
                            crate::endpoint::source::SourceError::Session(
                                RemoteSessionError::Metadata(RemoteMetadataError::Protocol(
                                    ProtocolError::InvalidMessage("captured SOURCE mode is absent")
                                ))
                            )
                        )
                    ))
                ));
            }
            let after = std::fs::metadata(&output).unwrap();
            assert_eq!(
                (
                    after.dev(),
                    after.ino(),
                    after.nlink(),
                    after.mode(),
                    after.mtime(),
                    after.mtime_nsec(),
                    after.ctime(),
                    after.ctime_nsec()
                ),
                (
                    before.dev(),
                    before.ino(),
                    before.nlink(),
                    before.mode(),
                    before.mtime(),
                    before.mtime_nsec(),
                    before.ctime(),
                    before.ctime_nsec()
                ),
                "{case}"
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"OLDOLD!", "{case}");
            assert_eq!(
                std::fs::read_dir(destination.path()).unwrap().count(),
                1,
                "{case}: no stage"
            );
            assert_eq!(
                std::fs::read(source.path().join("file")).unwrap(),
                b"SOURCE!",
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn closed_capture_requires_source_role_at_both_connected_boundaries() {
        for raw in [false, true] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("file"), b"unchanged").unwrap();
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (sr, sw) = tokio::io::split(server_io);
            let (cr, cw) = tokio::io::split(client_io);
            let config = RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            };
            let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
            let client = ClientRemoteSession::connect(
                cr,
                cw,
                crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: root.path(),
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: false,
                    intent: Default::default(),
                },
                config,
            )
            .await
            .unwrap();
            if raw {
                let sender = client.sender();
                let mut inbox = sender.open_stream().unwrap();
                let request = WireMetadataCapture::new(
                    encode_relative_path(std::path::Path::new("file")).unwrap(),
                    [7; 32],
                    WireMetadataKind::File,
                    9,
                    false,
                    false,
                    false,
                );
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
                assert!(!matches!(inbox.recv().await, Ok(Some(_))));
            } else {
                let mut candidate =
                    Entry::file(RelativePath::new("file").unwrap(), 9, Timestamp::UNIX_EPOCH);
                candidate.identity = Some(EntryIdentity::from_bytes([7; 32]));
                let remote = client.request_handle();
                let result = crate::endpoint::connected::ConnectedSource { remote: &remote }
                    .capture_metadata(&candidate, CaptureRequest::default().into())
                    .await;
                assert!(matches!(
                    result,
                    Err(RemoteSessionError::OperationMismatch {
                        kind: FrameKind::Metadata,
                        ..
                    })
                ));
            }
            drop(client);
            let result = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            if raw {
                assert!(
                    matches!(
                        result,
                        Err(crate::remote::serve::ServeError::Session(
                            RemoteSessionError::OperationMismatch {
                                kind: FrameKind::Metadata,
                                ..
                            }
                        ))
                    ),
                    "{result:?}"
                );
            } else {
                result.unwrap();
            }
            assert_eq!(
                std::fs::read(root.path().join("file")).unwrap(),
                b"unchanged"
            );
        }
    }
}
