use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, RemovalOutcome, Timestamp};
use crate::protocol::{
    CapabilitySet, Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, StreamId,
    WireEntryKind, WireMutation, WireMutationAction, WireMutationResult,
};
use crate::remote::path::{
    decode_native_target, decode_relative_path, encode_native_target, encode_relative_path,
    ensure_compatible_path_encoding, RemotePathError,
};
use crate::remote::router::{IncomingStream, RouterSender, SharedRouterError, StreamInbox};
use crate::rooted_fs::{DirectoryAccess, RootedFs, RootedFsError};
use std::path::Path;

#[path = "mutation/directory_chain.rs"]
pub(super) mod directory_chain;

#[derive(Debug, thiserror::Error)]
pub enum RemoteMutationError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("frame router failed: {0}")]
    Router(SharedRouterError),

    #[error(transparent)]
    Path(#[from] RemotePathError),

    #[error(transparent)]
    RootedFs(#[from] RootedFsError),

    #[error("remote namespace mutation failed: {0}")]
    Peer(String),

    #[error(transparent)]
    Finalize(Box<super::metadata::RemoteMetadataError>),

    #[error("namespace mutation worker failed: {0}")]
    Worker(String),

    #[error("namespace mutation stream {stream_id} ended before acknowledgement")]
    UnexpectedStreamEnd { stream_id: u32 },

    #[error("expected namespace-mutation frame {expected:?}, got {actual:?}")]
    UnexpectedFrame {
        expected: FrameKind,
        actual: FrameKind,
    },

    #[error("namespace-mutation frame arrived on stream {actual}, expected {expected}")]
    StreamMismatch { expected: u32, actual: u32 },

    #[error("Mutation must use FINAL|ACK_REQUIRED and no other flags, got 0x{flags:02x}")]
    MutationFlags { flags: u8 },

    #[error("namespace mutation acknowledgement has invalid payload kind, size, or flags")]
    InvalidAck,

    #[error("directory chain '{head}' through '{last}' has unconfirmed outcomes: {source}")]
    DirectoryChainUnconfirmed {
        head: RelativePath,
        last: RelativePath,
        #[source]
        source: Box<RemoteMutationError>,
    },

    #[error("spelling change '{old}' -> '{desired}' may have committed: {source}")]
    RespellUnconfirmed {
        old: RelativePath,
        desired: RelativePath,
        #[source]
        source: Box<RemoteMutationError>,
    },
}

impl From<SharedRouterError> for RemoteMutationError {
    fn from(error: SharedRouterError) -> Self {
        Self::Router(error)
    }
}

pub type Result<T> = std::result::Result<T, RemoteMutationError>;

pub async fn request_create_directory(
    sender: &RouterSender,
    path: &RelativePath,
    peer: PlatformOs,
) -> Result<EntryIdentity> {
    request_create_directory_with_access(sender, path, peer, false).await
}

pub(crate) async fn request_create_directory_with_access(
    sender: &RouterSender,
    path: &RelativePath,
    peer: PlatformOs,
    private: bool,
) -> Result<EntryIdentity> {
    ensure_compatible_path_encoding(peer)?;
    request_directory(
        sender,
        WireMutation::create_directory_with_access(encode_relative_path(path.as_path())?, private),
    )
    .await
}

pub(crate) async fn request_prepare_existing_directory(
    sender: &RouterSender,
    path: &RelativePath,
    peer: PlatformOs,
    expected: EntryIdentity,
    access: DirectoryAccess,
) -> Result<EntryIdentity> {
    ensure_compatible_path_encoding(peer)?;
    request_directory(
        sender,
        WireMutation::prepare_existing_directory(
            encode_relative_path(path.as_path())?,
            *expected.as_bytes(),
            access,
        ),
    )
    .await
}

async fn request_directory(sender: &RouterSender, request: WireMutation) -> Result<EntryIdentity> {
    match request_mutation_payload(sender, request).await? {
        WireMutationResult::DirectoryPrepared(identity) => Ok(EntryIdentity::from_bytes(identity)),
        _ => Err(RemoteMutationError::InvalidAck),
    }
}

pub async fn request_replace_symlink(
    sender: &RouterSender,
    path: &RelativePath,
    target: &Path,
    expected_identity: Option<EntryIdentity>,
    modified: Option<Timestamp>,
    peer: PlatformOs,
) -> Result<crate::rooted_fs::PublishedEntryProof> {
    ensure_compatible_path_encoding(peer)?;
    let payload = request_mutation_payload(
        sender,
        WireMutation::replace_symlink(
            encode_relative_path(path.as_path())?,
            encode_native_target(target, peer)?,
            expected_identity.map(|identity| *identity.as_bytes()),
            modified.map(|time| (time.seconds(), time.nanoseconds())),
        )?,
    )
    .await?;
    let WireMutationResult::Published { kind, identity } = payload else {
        return Err(RemoteMutationError::InvalidAck);
    };
    if kind != WireEntryKind::Symlink {
        return Err(RemoteMutationError::InvalidAck);
    }
    Ok(crate::rooted_fs::PublishedEntryProof {
        path: path.clone(),
        kind: EntryKind::Symlink,
        identity: EntryIdentity::from_bytes(identity),
    })
}

pub async fn request_remove(
    sender: &RouterSender,
    path: &RelativePath,
    is_directory: bool,
    expected_identity: Option<EntryIdentity>,
    peer: PlatformOs,
) -> Result<RemovalOutcome> {
    ensure_compatible_path_encoding(peer)?;
    let path = encode_relative_path(path.as_path())?;
    let expected_identity = expected_identity.map(|id| *id.as_bytes());
    let mutation = if is_directory {
        WireMutation::remove_directory(path, expected_identity)
    } else {
        WireMutation::remove_file_like(path, expected_identity)
    };
    let payload = request_mutation_payload(sender, mutation).await?;
    let WireMutationResult::Removed(outcome) = payload else {
        return Err(RemoteMutationError::InvalidAck);
    };
    if !is_directory && outcome == RemovalOutcome::RetainedNonempty {
        return Err(RemoteMutationError::InvalidAck);
    }
    Ok(outcome)
}

/// Request a server-side copy beneath the pinned root (`--backup`: copy the
/// soon-to-be-replaced or deleted destination file before the mutation).
pub async fn request_copy_file(
    sender: &RouterSender,
    source: &RelativePath,
    destination: &RelativePath,
    expected_source_identity: EntryIdentity,
    peer: PlatformOs,
) -> Result<()> {
    ensure_compatible_path_encoding(peer)?;
    let source = encode_relative_path(source.as_path())?;
    let destination = encode_relative_path(destination.as_path())?;
    match request_mutation_payload(
        sender,
        WireMutation::copy_file(source, destination, *expected_source_identity.as_bytes()),
    )
    .await?
    {
        WireMutationResult::Copied => Ok(()),
        _ => Err(RemoteMutationError::InvalidAck),
    }
}

pub(crate) async fn request_respell_file(
    sender: &RouterSender,
    old: &RelativePath,
    desired: &RelativePath,
    expected: EntryIdentity,
    peer: PlatformOs,
) -> Result<()> {
    ensure_compatible_path_encoding(peer)?;
    let mutation = WireMutation::respell_file(
        encode_relative_path(old.as_path())?,
        encode_relative_path(desired.as_path())?,
        *expected.as_bytes(),
    );
    let mut inbox = send_mutation(sender, mutation).await?;
    let stream_id = inbox.stream_id();
    let unconfirmed = |source| RemoteMutationError::RespellUnconfirmed {
        old: old.clone(),
        desired: desired.clone(),
        source: Box::new(source),
    };
    match receive_ack(&mut inbox, stream_id).await {
        Ok(WireMutationResult::Respelled) => Ok(()),
        Ok(_) => Err(unconfirmed(RemoteMutationError::InvalidAck)),
        // The agent's own diagnostic can distinguish a refusal from an
        // error after the native rename. Preserve it as reported.
        Err(error @ RemoteMutationError::Peer(_)) => Err(error),
        Err(error) => Err(unconfirmed(error)),
    }
}

pub(crate) async fn request_verify_publication(
    sender: &RouterSender,
    proof: &crate::rooted_fs::PublishedEntryProof,
    peer: PlatformOs,
) -> Result<()> {
    request_verify_destination(sender, &proof.path, proof.kind, proof.identity, peer)
        .await
        .map(|_| ())
}

pub(crate) async fn request_verify_destination(
    sender: &RouterSender,
    path: &RelativePath,
    kind: EntryKind,
    identity: EntryIdentity,
    peer: PlatformOs,
) -> Result<[u8; 32]> {
    ensure_compatible_path_encoding(peer)?;
    let payload = request_mutation_payload(
        sender,
        WireMutation::verify_publication(
            encode_relative_path(path.as_path())?,
            *identity.as_bytes(),
            wire_kind(kind),
        )?,
    )
    .await?;
    match payload {
        WireMutationResult::Verified { binding } => Ok(binding),
        _ => Err(RemoteMutationError::InvalidAck),
    }
}

async fn request_mutation_payload(
    sender: &RouterSender,
    mutation: WireMutation,
) -> Result<WireMutationResult> {
    let mut inbox = send_mutation(sender, mutation).await?;
    let stream_id = inbox.stream_id();
    receive_ack(&mut inbox, stream_id).await
}

async fn send_mutation(sender: &RouterSender, mutation: WireMutation) -> Result<StreamInbox> {
    let payload = mutation.encode()?;
    let inbox = sender.open_stream()?;
    let stream_id = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::Mutation,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            stream_id,
            payload,
        )?)
        .await?;
    Ok(inbox)
}

pub(super) async fn serve_incoming_mutation_rooted(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
    tree_spelling: bool,
    directory_chains: CapabilitySet,
) -> Result<()> {
    ensure_compatible_path_encoding(peer)?;
    let IncomingStream {
        first,
        inbox: _inbox,
    } = incoming;
    let stream_id = first.frame().stream_id();
    let frame = first.frame();
    require_stream(frame, stream_id)?;
    require_mutation_flags(frame)?;
    if frame.kind() != FrameKind::Mutation {
        return Err(RemoteMutationError::UnexpectedFrame {
            expected: FrameKind::Mutation,
            actual: frame.kind(),
        });
    }

    let mutation = WireMutation::decode(frame.payload())?;
    let report_refusal = mutation.copy_source().is_some() || mutation.is_respelling();
    drop(first);
    if mutation.is_respelling() && !tree_spelling {
        let error = ProtocolError::InvalidMessage("tree spelling was not enabled for this run");
        sender
            .flush_stream_error(stream_id, &error.to_string())
            .await;
        return Err(error.into());
    }
    let (path, action) = mutation.into_parts();
    if let WireMutationAction::CreateSiblings { rest }
    | WireMutationAction::FinalizeSiblings { rest, .. } = &action
    {
        if !directory_chains.contains(CapabilitySet::PUSH_DIRECTORY_PAGE) {
            return Err(
                ProtocolError::InvalidMessage("directory pages not enabled in this run").into(),
            );
        }
        // Decode every native name before admitting the first mutation.
        let paths = std::iter::once(path)
            .chain(rest.iter().cloned())
            .map(|path| decode_relative_path(path, peer))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        return match action {
            WireMutationAction::FinalizeSiblings { items, .. } => {
                directory_chain::serve_finalize(rooted, sender, stream_id, paths, items).await
            }
            _ => directory_chain::serve(rooted, sender, stream_id, paths).await,
        };
    }
    if let WireMutationAction::CreateDirectoryChain { last } = action {
        if !directory_chains.contains(CapabilitySet::MKDIR_CHAINS) {
            return Err(
                ProtocolError::InvalidMessage("directory chains not enabled in this run").into(),
            );
        }
        let head = decode_relative_path(path, peer)?;
        let last = decode_relative_path(last, peer)?;
        return directory_chain::serve(
            rooted,
            sender,
            stream_id,
            directory_chain::paths(head, last)?,
        )
        .await;
    }
    if let WireMutationAction::FinalizeDirectoryChain { deepest, items } = action {
        if !directory_chains.contains(CapabilitySet::FINALIZE_CHAINS) {
            return Err(
                ProtocolError::InvalidMessage("finalizer chains not enabled in this run").into(),
            );
        }
        let shallowest = decode_relative_path(path, peer)?;
        let deepest = decode_relative_path(deepest, peer)?;
        let mut paths = directory_chain::paths(shallowest, deepest)?;
        paths.reverse();
        return directory_chain::serve_finalize(rooted, sender, stream_id, paths, items).await;
    }
    let result = tokio::task::spawn_blocking(move || {
        let relative = decode_relative_path(path, peer)?;
        apply_mutation(&rooted, relative, action, peer)
    })
    .await
    .map_err(|error| RemoteMutationError::Worker(error.to_string()))
    .and_then(std::convert::identity);
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            if report_refusal {
                sender
                    .flush_stream_error(stream_id, &error.to_string())
                    .await;
            }
            return Err(error);
        }
    };
    let payload = result.encode()?;

    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream_id,
            payload,
        )?)
        .await?;
    Ok(())
}

fn apply_mutation(
    rooted: &RootedFs,
    path: RelativePath,
    action: WireMutationAction,
    peer: PlatformOs,
) -> Result<WireMutationResult> {
    match action {
        WireMutationAction::CreateDirectoryChain { .. }
        | WireMutationAction::CreateSiblings { .. }
        | WireMutationAction::FinalizeSiblings { .. }
        | WireMutationAction::FinalizeDirectoryChain { .. } => {
            Err(ProtocolError::InvalidMessage("directory chain bypassed batch handler").into())
        }
        WireMutationAction::CreateDirectory { private } => {
            let identity = rooted.create_directory_with_access_blocking(&path, private)?;
            Ok(WireMutationResult::DirectoryPrepared(*identity.as_bytes()))
        }
        WireMutationAction::PrepareExistingDirectory { expected, access } => {
            let identity = rooted.prepare_existing_directory_blocking(
                &path,
                EntryIdentity::from_bytes(expected),
                access,
            )?;
            Ok(WireMutationResult::DirectoryPrepared(*identity.as_bytes()))
        }
        WireMutationAction::ReplaceSymlink {
            target,
            expected_identity,
            modified,
        } => {
            let target = decode_native_target(target, peer)?;
            let expected = expected_identity.map(EntryIdentity::from_bytes).map_or(
                crate::endpoint::ExpectedDestination::Absent,
                crate::endpoint::ExpectedDestination::Unchanged,
            );
            let modified = modified
                .map(|(seconds, nanos)| Timestamp::new(seconds, nanos))
                .transpose()
                .map_err(|_| ProtocolError::InvalidMessage("invalid symlink timestamp"))?;
            let proof = rooted.publish_symlink_blocking(&path, &target, expected, modified)?;
            Ok(WireMutationResult::Published {
                kind: wire_kind(proof.kind),
                identity: *proof.identity.as_bytes(),
            })
        }
        WireMutationAction::RemoveFileLike { expected_identity } => Ok(
            WireMutationResult::Removed(rooted.remove_destination_blocking(
                &path,
                false,
                expected_identity.map(EntryIdentity::from_bytes),
            )?),
        ),
        WireMutationAction::RemoveDirectory { expected_identity } => Ok(
            WireMutationResult::Removed(rooted.remove_destination_blocking(
                &path,
                true,
                expected_identity.map(EntryIdentity::from_bytes),
            )?),
        ),
        WireMutationAction::CopyFile {
            source,
            expected_source_identity,
        } => {
            let source = decode_relative_path(source, peer)?;
            rooted.copy_file_blocking(
                &source,
                &path,
                EntryIdentity::from_bytes(expected_source_identity),
            )?;
            Ok(WireMutationResult::Copied)
        }
        WireMutationAction::RespellFile { old, expected } => {
            let old = decode_relative_path(old, peer)?;
            // The client checks its local source. Mutation authority here is
            // only the sealed destination and a fresh native alias proof.
            rooted.respell_file_blocking(
                &old,
                &path,
                EntryIdentity::from_bytes(expected),
                || Ok(()),
            )?;
            Ok(WireMutationResult::Respelled)
        }
        WireMutationAction::VerifyPublication { kind, identity } => {
            let proof = crate::rooted_fs::PublishedEntryProof {
                path,
                kind: domain_kind(kind),
                identity: EntryIdentity::from_bytes(identity),
            };
            rooted.verify_root_path_blocking()?;
            proof.revalidate_blocking(rooted)?;
            let binding = rooted.entry_binding_blocking(&proof.path)?;
            proof.revalidate_blocking(rooted)?;
            rooted.verify_root_path_blocking()?;
            Ok(WireMutationResult::Verified { binding })
        }
    }
}

fn wire_kind(kind: EntryKind) -> WireEntryKind {
    match kind {
        EntryKind::File => WireEntryKind::File,
        EntryKind::Symlink => WireEntryKind::Symlink,
        EntryKind::Directory => WireEntryKind::Directory,
    }
}

fn domain_kind(kind: WireEntryKind) -> EntryKind {
    match kind {
        WireEntryKind::File => EntryKind::File,
        WireEntryKind::Symlink => EntryKind::Symlink,
        WireEntryKind::Directory => EntryKind::Directory,
    }
}

async fn receive_ack(inbox: &mut StreamInbox, stream_id: StreamId) -> Result<WireMutationResult> {
    let routed = receive_ack_frame(inbox, stream_id).await?;
    Ok(WireMutationResult::decode(routed.frame().payload())?)
}

async fn receive_ack_frame(
    inbox: &mut StreamInbox,
    stream_id: StreamId,
) -> Result<crate::remote::router::RoutedFrame> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteMutationError::UnexpectedStreamEnd {
            stream_id: stream_id.get(),
        })?;
    let frame = routed.frame();
    require_stream(frame, stream_id)?;
    if let Some(error) = crate::remote::router::stream_error(frame) {
        return Err(RemoteMutationError::Peer(error));
    }
    if frame.kind() != FrameKind::Ack || !frame.flags().is_empty() {
        return Err(RemoteMutationError::InvalidAck);
    }
    Ok(routed)
}

fn require_stream(frame: &Frame, stream_id: StreamId) -> Result<()> {
    if frame.stream_id() == stream_id {
        Ok(())
    } else {
        Err(RemoteMutationError::StreamMismatch {
            expected: stream_id.get(),
            actual: frame.stream_id().get(),
        })
    }
}

fn require_mutation_flags(frame: &Frame) -> Result<()> {
    let expected = FrameFlags::FINAL | FrameFlags::ACK_REQUIRED;
    if frame.flags() == expected {
        Ok(())
    } else {
        Err(RemoteMutationError::MutationFlags {
            flags: frame.flags().bits(),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::Platform;
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
    use bytes::Bytes;

    #[test]
    fn native_target_round_trip_preserves_parent_and_absolute_forms() {
        for target in [Path::new("../target"), Path::new("/absolute/target")] {
            let encoded = encode_native_target(target, Platform::current().os).unwrap();
            let decoded = decode_native_target(encoded, Platform::current().os).unwrap();
            assert_eq!(decoded, target);
        }
    }

    #[tokio::test]
    async fn symlink_request_accepts_independent_typed_mutation_result() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let mut client =
            FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
        let mut server =
            FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let incoming = server.incoming().recv().await.unwrap().unwrap();
            let frame = incoming.first.frame();
            assert_eq!(frame.kind(), FrameKind::Mutation);
            let payload = postcard::to_allocvec(&(1_u32, 2_u32, [7_u8; 32])).unwrap();
            server
                .sender()
                .send(
                    Frame::new(
                        FrameKind::Ack,
                        FrameFlags::empty(),
                        frame.stream_id(),
                        Bytes::from(payload),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            released.await.unwrap();
            server.shutdown().await.unwrap();
        });
        let path = RelativePath::new("entry").unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            request_replace_symlink(
                &client.sender(),
                &path,
                Path::new("../target"),
                None,
                None,
                Platform::current().os,
            ),
        )
        .await
        .unwrap();
        release.send(()).unwrap();
        task.await.unwrap();
        client.shutdown().await.unwrap();
        let proof = result.unwrap();
        assert_eq!(proof.path, path);
        assert_eq!(proof.kind, EntryKind::Symlink);
        assert_eq!(proof.identity, EntryIdentity::from_bytes([7; 32]));
    }

    #[tokio::test]
    async fn mutation_clients_refuse_other_operation_results_and_wrong_publication_kinds() {
        for case in [
            "directory",
            "copy",
            "link-file",
            "link-directory",
            "link-other-result",
        ] {
            let payload = match case {
                "directory" => vec![3], // Copied is not a directory identity.
                "copy" | "link-other-result" => {
                    postcard::to_allocvec(&(0_u32, [3_u8; 32])).unwrap()
                }
                "link-file" => postcard::to_allocvec(&(1_u32, 0_u32, [3_u8; 32])).unwrap(),
                _ => postcard::to_allocvec(&(1_u32, 1_u32, [3_u8; 32])).unwrap(),
            };
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let mut client =
                FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
            let mut server =
                FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
            let (release, released) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let incoming = server.incoming().recv().await.unwrap().unwrap();
                let frame = incoming.first.frame();
                assert_eq!(frame.kind(), FrameKind::Mutation);
                server
                    .sender()
                    .send(
                        Frame::new(
                            FrameKind::Ack,
                            FrameFlags::empty(),
                            frame.stream_id(),
                            Bytes::from(payload),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                released.await.unwrap();
                server.shutdown().await.unwrap();
            });
            let path = RelativePath::new("entry").unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                match case {
                    "directory" => {
                        request_create_directory(&client.sender(), &path, Platform::current().os)
                            .await
                            .map(|_| ())
                    }
                    "copy" => {
                        request_copy_file(
                            &client.sender(),
                            &path,
                            &RelativePath::new("backup").unwrap(),
                            EntryIdentity::from_bytes([7; 32]),
                            Platform::current().os,
                        )
                        .await
                    }
                    _ => request_replace_symlink(
                        &client.sender(),
                        &path,
                        Path::new("target"),
                        None,
                        None,
                        Platform::current().os,
                    )
                    .await
                    .map(|_| ()),
                }
            })
            .await
            .unwrap();
            release.send(()).unwrap();
            task.await.unwrap();
            client.shutdown().await.unwrap();
            assert!(
                matches!(result, Err(RemoteMutationError::InvalidAck)),
                "{case}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn mutation_stream_applies_confined_operations_and_acks() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("old"), b"old").unwrap();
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
        let mut server = FrameRouter::start(
            server_reader,
            server_writer,
            RouterRole::Server,
            RouterConfig::default(),
        )
        .unwrap();
        let sender = server.sender();
        let peer = Platform::current().os;

        let server_task = tokio::spawn(async move {
            for _ in 0..5 {
                let incoming = server.incoming().recv().await.unwrap().unwrap();
                serve_incoming_mutation_rooted(
                    rooted.clone(),
                    incoming,
                    &sender,
                    peer,
                    false,
                    CapabilitySet::empty(),
                )
                .await
                .unwrap();
            }
        });

        let dir = RelativePath::new("dir").unwrap();
        request_create_directory(&client.sender(), &dir, peer)
            .await
            .unwrap();
        let link = RelativePath::new("link").unwrap();
        request_replace_symlink(
            &client.sender(),
            &link,
            Path::new("../target"),
            None,
            None,
            peer,
        )
        .await
        .unwrap();
        let link_id = crate::endpoint::local_identity::metadata_identity(
            &std::fs::symlink_metadata(root.path().join("link")).unwrap(),
            crate::engine::domain::EntryKind::Symlink,
        )
        .unwrap();
        let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();
        request_replace_symlink(
            &client.sender(),
            &link,
            Path::new("../updated"),
            Some(link_id),
            Some(modified),
            peer,
        )
        .await
        .unwrap();
        let old = RelativePath::new("old").unwrap();
        let old_meta = std::fs::symlink_metadata(root.path().join("old")).unwrap();
        let old_id = crate::endpoint::local_identity::metadata_identity(
            &old_meta,
            crate::engine::domain::EntryKind::File,
        );
        request_remove(&client.sender(), &old, false, old_id, peer)
            .await
            .unwrap();
        let dir_meta = std::fs::symlink_metadata(root.path().join("dir")).unwrap();
        let dir_id = crate::endpoint::local_identity::metadata_identity(
            &dir_meta,
            crate::engine::domain::EntryKind::Directory,
        );
        request_remove(&client.sender(), &dir, true, dir_id, peer)
            .await
            .unwrap();
        server_task.await.unwrap();

        assert!(!root.path().join("old").exists());
        assert!(!root.path().join("dir").exists());
        assert_eq!(
            std::fs::read_link(root.path().join("link")).unwrap(),
            Path::new("../updated")
        );
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(root.path().join("link")).unwrap();
        assert_eq!(metadata.mtime(), modified.seconds());
        assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
    }

    #[tokio::test]
    async fn remote_symlink_replace_preserves_racing_entries() {
        for update in [false, true] {
            for directory in [false, true] {
                let root = tempfile::TempDir::new().unwrap();
                let path = root.path().join("target");
                let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
                let expected = if update {
                    std::os::unix::fs::symlink("old", &path).unwrap();
                    let (_, identity) = rooted
                        .path_identity_blocking(&RelativePath::new("target").unwrap())
                        .unwrap()
                        .unwrap();
                    std::fs::remove_file(&path).unwrap();
                    Some(identity)
                } else {
                    None
                };
                if directory {
                    std::fs::create_dir(&path).unwrap();
                    std::fs::write(path.join("child"), b"raced").unwrap();
                } else {
                    std::fs::write(&path, b"raced").unwrap();
                }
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
                let mut server = FrameRouter::start(
                    server_reader,
                    server_writer,
                    RouterRole::Server,
                    RouterConfig::default(),
                )
                .unwrap();
                let sender = server.sender();
                let peer = Platform::current().os;
                let server_task = tokio::spawn(async move {
                    let incoming = server.incoming().recv().await.unwrap().unwrap();
                    let result = serve_incoming_mutation_rooted(
                        rooted,
                        incoming,
                        &sender,
                        peer,
                        false,
                        CapabilitySet::empty(),
                    )
                    .await;
                    drop(server);
                    drop(sender);
                    result
                });
                assert!(request_replace_symlink(
                    &client.sender(),
                    &RelativePath::new("target").unwrap(),
                    Path::new("new"),
                    expected,
                    None,
                    peer
                )
                .await
                .is_err());
                assert!(matches!(
                    server_task.await.unwrap(),
                    Err(RemoteMutationError::RootedFs(
                        RootedFsError::DestinationChanged(_)
                    ))
                ));
                let retained = if directory { path.join("child") } else { path };
                assert_eq!(std::fs::read(retained).unwrap(), b"raced");
                assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn destination_binding_ack_is_typed_and_refuses_wrong_results_and_malformed_controls() {
        let good = postcard::to_allocvec(&(4_u32, [9_u8; 32])).unwrap();
        let mut trailing = good.clone();
        trailing.push(0);
        for (kind, flags, payload, valid, wrong_operation) in [
            (FrameKind::Ack, FrameFlags::empty(), vec![], false, false),
            (
                FrameKind::Ack,
                FrameFlags::empty(),
                good[..31].to_vec(),
                false,
                false,
            ),
            (
                FrameKind::Ack,
                FrameFlags::empty(),
                good[..32].to_vec(),
                false,
                false,
            ),
            (
                FrameKind::Ack,
                FrameFlags::empty(),
                vec![9; 32],
                false,
                false,
            ),
            (
                FrameKind::Ack,
                FrameFlags::empty(),
                good.clone(),
                true,
                false,
            ),
            (FrameKind::Ack, FrameFlags::empty(), trailing, false, false),
            (FrameKind::Ack, FrameFlags::empty(), vec![3], false, true),
            (
                FrameKind::Ack,
                FrameFlags::empty(),
                postcard::to_allocvec(&(0_u32, [9_u8; 32])).unwrap(),
                false,
                true,
            ),
            (
                FrameKind::Ack,
                FrameFlags::FINAL,
                good.clone(),
                false,
                false,
            ),
            (
                FrameKind::FileReady,
                FrameFlags::empty(),
                good,
                false,
                false,
            ),
        ] {
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let config = RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            };
            let mut client = FrameRouter::start(cr, cw, RouterRole::Client, config).unwrap();
            let mut server = FrameRouter::start(sr, sw, RouterRole::Server, config).unwrap();
            let (release, released) = tokio::sync::oneshot::channel();
            let bad_header =
                !flags.is_empty() || (kind == FrameKind::FileReady && !payload.is_empty());
            let task = tokio::spawn(async move {
                let incoming = server.incoming().recv().await.unwrap().unwrap();
                let frame = incoming.first.frame();
                assert_eq!(frame.kind(), FrameKind::Mutation);
                assert!(matches!(
                    WireMutation::decode(frame.payload())
                        .unwrap()
                        .into_parts()
                        .1,
                    WireMutationAction::VerifyPublication { .. }
                ));
                server
                    .sender()
                    .send(Frame::new(kind, flags, frame.stream_id(), Bytes::from(payload)).unwrap())
                    .await
                    .unwrap();
                released.await.unwrap();
                server.shutdown().await.unwrap();
            });
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                request_verify_destination(
                    &client.sender(),
                    &RelativePath::new("entry").unwrap(),
                    EntryKind::File,
                    EntryIdentity::from_bytes([7; 32]),
                    Platform::current().os,
                ),
            )
            .await
            .unwrap();
            release.send(()).unwrap();
            task.await.unwrap();
            let _ = client.shutdown().await;
            if bad_header {
                assert!(
                    matches!(result, Err(RemoteMutationError::Router(_))),
                    "{result:?}"
                );
            } else if valid {
                assert_eq!(result.unwrap(), [9; 32]);
            } else if kind != FrameKind::Ack || !flags.is_empty() || wrong_operation {
                assert!(
                    matches!(result, Err(RemoteMutationError::InvalidAck)),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(RemoteMutationError::Protocol(_))),
                    "{result:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn remove_requests_refuse_untyped_malformed_and_operation_inconsistent_acks() {
        for (kind, flags, payload) in [
            (FrameKind::Ack, FrameFlags::empty(), &[][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[0][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[3][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[5][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[128][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[0, 0][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[2, 0, 0][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[0; 65][..]),
            (FrameKind::Ack, FrameFlags::empty(), &[2, 2][..]),
            (FrameKind::Ack, FrameFlags::FINAL, &[2, 0][..]),
            (FrameKind::FileReady, FrameFlags::empty(), &[2, 0][..]),
        ] {
            let config = RouterConfig {
                max_active_streams: 1,
                ..Default::default()
            };
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let client = FrameRouter::start(cr, cw, RouterRole::Client, config).unwrap();
            let mut server = FrameRouter::start(sr, sw, RouterRole::Server, config).unwrap();
            let (release, released) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(async move {
                let incoming = server.incoming().recv().await.unwrap().unwrap();
                let frame = incoming.first.frame();
                assert_eq!(frame.kind(), FrameKind::Mutation);
                let mutation = WireMutation::decode(frame.payload()).unwrap();
                assert!(matches!(
                    mutation.into_parts().1,
                    WireMutationAction::RemoveFileLike { .. }
                ));
                server
                    .sender()
                    .send(
                        Frame::new(
                            kind,
                            flags,
                            frame.stream_id(),
                            Bytes::copy_from_slice(payload),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                // Keep the actual router/stream alive until the client has
                // consumed the reply; EOF must not replace the intended fault.
                released.await.unwrap();
            });
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                request_remove(
                    &client.sender(),
                    &RelativePath::new("entry").unwrap(),
                    false,
                    Some(EntryIdentity::from_bytes([7; 32])),
                    Platform::current().os,
                ),
            )
            .await;
            release.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), server_task)
                .await
                .unwrap()
                .unwrap();
            let error = result.unwrap().unwrap_err();
            if !flags.is_empty() || (kind == FrameKind::FileReady && !payload.is_empty()) {
                assert!(matches!(error, RemoteMutationError::Router(_)), "{error:?}");
            } else if kind != FrameKind::Ack || matches!(payload, [2, 2] | [3] | [5]) {
                assert!(
                    matches!(error, RemoteMutationError::InvalidAck),
                    "{error:?}"
                );
            } else if payload.len() > 34 {
                assert!(
                    matches!(
                        error,
                        RemoteMutationError::Protocol(ProtocolError::PayloadTooLarge {
                            max: 34,
                            ..
                        })
                    ),
                    "{error:?}"
                );
            } else {
                assert!(
                    matches!(
                        error,
                        RemoteMutationError::Protocol(ProtocolError::InvalidMessage(_))
                    ),
                    "{error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn remote_remove_validates_destination_identity() {
        let root = tempfile::TempDir::new().unwrap();
        let file_path = root.path().join("target");
        std::fs::write(&file_path, b"data").unwrap();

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
        let mut server = FrameRouter::start(
            server_reader,
            server_writer,
            RouterRole::Server,
            RouterConfig::default(),
        )
        .unwrap();
        let sender = server.sender();
        let peer = Platform::current().os;

        let server_task = tokio::spawn(async move {
            let incoming = server.incoming().recv().await.unwrap().unwrap();
            let result = serve_incoming_mutation_rooted(
                rooted,
                incoming,
                &sender,
                peer,
                false,
                CapabilitySet::empty(),
            )
            .await;
            drop(server);
            drop(sender);
            result
        });

        let target = RelativePath::new("target").unwrap();

        // Mismatched identity fails and leaves file in place.
        let wrong_id = EntryIdentity::from_bytes([99; 32]);
        let err = request_remove(&client.sender(), &target, false, Some(wrong_id), peer).await;
        assert!(err.is_err());
        assert!(file_path.exists());

        let server_err = server_task.await.unwrap().unwrap_err();
        assert!(matches!(
            server_err,
            RemoteMutationError::RootedFs(RootedFsError::DestinationChanged(_))
        ));
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn backup_refusal_is_flushed_with_the_native_error() {
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};

    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open(root.path().into()).await.unwrap();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, sw) = tokio::io::split(server_io);
    let client = FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
    let mut server =
        FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
    let peer = crate::protocol::Platform::current().os;
    let server = tokio::spawn(async move {
        let incoming = server.incoming().recv().await.unwrap().unwrap();
        let error = serve_incoming_mutation_rooted(
            rooted,
            incoming,
            &server.sender(),
            peer,
            false,
            CapabilitySet::empty(),
        )
        .await
        .unwrap_err();
        server.shutdown().await.unwrap();
        error
    });
    let result = request_copy_file(
        &client.sender(),
        &RelativePath::new("missing").unwrap(),
        &RelativePath::new("backup").unwrap(),
        EntryIdentity::from_bytes([1; 32]),
        peer,
    )
    .await;
    let error = server.await.unwrap().to_string();
    assert!(
        matches!(result, Err(RemoteMutationError::Peer(ref detail)) if *detail == error),
        "{result:?}"
    );
    assert!(!root.path().join("backup").exists());
}
