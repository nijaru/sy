#[cfg(test)]
use crate::engine::domain::Timestamp;
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath};
use crate::engine::work::TransferSummary;
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, StreamId, WireData, WireDeltaCopy,
    WireFileBasis, WireFileBegin, WireFileEnd, MAX_DELTA_COPY_SIZE, MAX_TRANSFER_DATA_SIZE,
};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding, RemotePathError,
};
use crate::remote::router::{IncomingStream, RouterSender, SharedRouterError, StreamInbox};
use crate::rooted_fs::{RootedFs, RootedFsError};
use crate::transfer::delta::{match_delta, BasisIndex, DeltaMatchError, DeltaOp};
use bytes::Bytes;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
#[cfg(test)]
use std::io::{Seek, Write};
use std::path::PathBuf;
use tokio::sync::{mpsc, Semaphore};

pub(crate) const PRODUCER_QUEUE_DEPTH: usize = 8;
pub(crate) mod population;
use population::ReconstructionReceiver;
#[cfg(test)]
use population::{prepare_reconstruction, reconstruct_file, ReconstructionOp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransferPreservationRequest {
    /// Capture xattrs from the held source file used for the byte stream.
    pub xattrs: bool,
    /// Capture ACLs from the held source file used for the byte stream.
    pub acls: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TransferStreamPolicy {
    pub preservation: TransferPreservationRequest,
    pub compression: Option<crate::engine::compression::CompressionPolicy>,
    pub preserve_flags: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransferMetadata {
    pub intent: crate::endpoint::transfer::MetadataIntent,
    /// Complete xattr set applied to staging before commit when `-X` is on.
    pub xattrs: Option<Vec<(OsString, Vec<u8>)>>,
    /// Complete exacl-unified ACL text applied to staging before commit when
    /// `-A` is on (empty text clears).
    pub acls: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteTransferError {
    #[error("{0}")]
    Group(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("frame router failed: {0}")]
    Router(SharedRouterError),

    #[error(transparent)]
    Path(#[from] RemotePathError),

    #[error(transparent)]
    RootedFs(#[from] RootedFsError),

    #[error(transparent)]
    Local(#[from] crate::error::SyncError),

    #[error(transparent)]
    Delta(#[from] DeltaMatchError),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("remote file operation refused: {0}")]
    Peer(String),

    #[error("publication of {path} committed, but required finalization failed: {detail}")]
    PublishedButFinalizationFailed { path: RelativePath, detail: String },

    #[error("peer reported a file publication error: {0}")]
    PeerPublication(String),

    #[error("publication of {path} may have committed: peer did not confirm it")]
    PublicationUnconfirmed {
        path: RelativePath,
        #[source]
        source: Box<RemoteTransferError>,
    },

    #[error("file transfer stream {stream_id} ended before {expected:?}")]
    MissingFileControl { stream_id: u32, expected: FrameKind },

    #[error("file transfer requires a regular-file source entry")]
    InvalidSource,

    #[error("compressed Data payload failed to decompress: {0}")]
    Decompression(String),

    #[error("file transfer requires a scanned source identity")]
    MissingSourceIdentity,

    #[error("peer did not negotiate transaction-bound {feature} preservation for file transfer")]
    PreservationUnavailable { feature: &'static str },

    #[error("file fetch omitted requested {0} preservation metadata")]
    MissingFetchPreservation(&'static str),

    #[error("peer cancelled file fetch stream {stream_id} before commit acknowledgement")]
    FetchCancelled { stream_id: u32 },

    #[error("file fetch supplied unrequested {0} preservation metadata")]
    UnexpectedFetchPreservation(&'static str),

    #[error("delta transfer requires a regular-file basis at the destination path")]
    InvalidBasis,

    #[error("invalid delta PULL signature phase: {0}")]
    InvalidDeltaSignatures(&'static str),

    #[error("file fetch received premature {0:?} before its completion footer")]
    PrematureFetchFrame(FrameKind),

    #[error(
        "opened source changed since scan (expected {expected_size} bytes, observed {actual_size} bytes)"
    )]
    SourceChanged {
        expected_size: u64,
        actual_size: u64,
    },

    #[error(
        "opened destination basis changed since scan (expected {expected_size} bytes, observed {actual_size} bytes)"
    )]
    BasisChanged {
        expected_size: u64,
        actual_size: u64,
    },

    #[error("destination entry appeared during transfer: {path} must remain absent until commit")]
    UnexpectedDestination { path: PathBuf },

    #[error("destination changed since scan: {path} was replaced or modified before commit")]
    DestinationChanged { path: PathBuf },

    #[error("opened file did not provide a stable endpoint identity")]
    MissingOpenedIdentity,

    #[error("file transfer producer task failed: {0}")]
    ProducerJoin(String),

    #[error("file transfer send failed ({operation}); native producer also failed ({producer})")]
    SendAndProducerFailed {
        #[source]
        operation: Box<RemoteTransferError>,
        producer: Box<RemoteTransferError>,
    },

    #[error("file reconstruction worker failed: {0}")]
    ReconstructionJoin(String),

    #[error("file reconstruction worker stopped before transfer completion")]
    ReconstructionStopped,

    #[error(
        "file reconstruction failed ({operation}); private staging abort also failed ({abort})"
    )]
    ReconstructionAbortFailed {
        operation: Box<RemoteTransferError>,
        abort: Box<RemoteTransferError>,
    },

    #[error("file reconstruction requires an empty private staging file")]
    NonemptyReconstructionStage,

    #[error("file transfer stream {stream_id} ended before FileEnd")]
    UnexpectedStreamEnd { stream_id: u32 },

    #[error("expected file-transfer frame {expected:?}, got {actual:?}")]
    UnexpectedFrame {
        expected: FrameKind,
        actual: FrameKind,
    },

    #[error("file-transfer frame arrived on stream {actual}, expected {expected}")]
    StreamMismatch { expected: u32, actual: u32 },

    #[error("file-transfer frame {kind:?} used unsupported flags 0x{flags:02x}")]
    FrameFlags { kind: FrameKind, flags: u8 },

    #[error("FileEnd must use FINAL|ACK_REQUIRED and no other flags, got 0x{flags:02x}")]
    FileEndFlags { flags: u8 },

    #[error("delta copy was received for a whole-file transfer")]
    CopyWithoutBasis,

    #[error("delta copy range {offset}..{end} exceeds basis size {basis_size}")]
    CopyOutOfBounds {
        offset: u64,
        end: u64,
        basis_size: u64,
    },

    #[error("reconstructed file exceeded announced size {expected_size}")]
    ReconstructionTooLarge { expected_size: u64 },

    #[error(
        "file size mismatch at transfer end: announced {announced_size}, reconstructed {actual_size}, expected {expected_size}"
    )]
    SizeMismatch {
        expected_size: u64,
        announced_size: u64,
        actual_size: u64,
    },

    #[error("reconstructed file digest does not match FileEnd digest")]
    DigestMismatch,

    #[error("file transfer ended without FileEnd")]
    MissingFileEnd,

    #[error("file-transfer byte count overflow")]
    ByteCountOverflow,

    #[error("pulled source digest mismatch: server reported {expected:02x?}, staged bytes hash to {actual:02x?}")]
    FetchDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

impl From<SharedRouterError> for RemoteTransferError {
    fn from(error: SharedRouterError) -> Self {
        Self::Router(error)
    }
}

pub type Result<T> = std::result::Result<T, RemoteTransferError>;

pub(crate) enum ProducerItem {
    Data(Bytes),
    /// Compressed with zstd level `ZSTD_FAST_LEVEL`; the frame loop must set
    /// `FrameFlags::COMPRESSED` so the receiver knows to decompress.
    CompressedData(Bytes),
    Copy(WireDeltaCopy),
}

/// Prove the destination still carries the state the client scanned.
///
/// `None` expectation is a create: the destination must remain absent. This is
/// stat-based race detection over separate syscalls, with the same documented
/// limits as local transfers (see `endpoint::transfer`).
fn validate_destination_state(
    rooted: &RootedFs,
    relative: &RelativePath,
    expectation: Option<WireFileBasis>,
) -> Result<()> {
    let expected_identity = expectation
        .map(|expected| {
            rooted.retired_destination_identity_blocking(EntryIdentity::from_bytes(
                expected.identity(),
            ))
        })
        .transpose()?;
    let observed = rooted.path_identity_blocking(relative)?;
    let path = relative.as_path().to_path_buf();
    match expected_identity {
        Some(expected) => match observed {
            Some((_, identity)) if identity == expected => Ok(()),
            _ => Err(RemoteTransferError::DestinationChanged { path }),
        },
        None if observed.is_some() => Err(RemoteTransferError::UnexpectedDestination { path }),
        None => Ok(()),
    }
}

/// The scanned destination state one transfer commits against.
///
/// An absent expectation is a create: the receiver requires the explicit
/// destination path to remain absent. Updates carry the scanned identity
/// expectation so a racing replacement aborts staging before commit; delta
/// transfers add the signature index produced from that same destination entry.
#[derive(Debug)]
pub struct TransferDestination {
    path: RelativePath,
    expectation: Option<WireFileBasis>,
    delta_index: Option<BasisIndex>,
}

impl TransferDestination {
    pub fn create(path: RelativePath) -> Self {
        Self {
            path,
            expectation: None,
            delta_index: None,
        }
    }

    pub fn whole(path: RelativePath, expectation: WireFileBasis) -> Self {
        Self {
            path,
            expectation: Some(expectation),
            delta_index: None,
        }
    }

    pub fn delta(path: RelativePath, expectation: WireFileBasis, delta_index: BasisIndex) -> Self {
        Self {
            path,
            expectation: Some(expectation),
            delta_index: Some(delta_index),
        }
    }
}

pub async fn request_file_transfer(
    sender: &RouterSender,
    source_root: crate::endpoint::source_root::SourceRoot,
    source: Entry,
    destination: TransferDestination,
    peer: PlatformOs,
) -> Result<TransferSummary> {
    request_file_transfer_with_metadata(
        sender,
        source_root,
        source,
        destination,
        TransferMetadata::default(),
        peer,
    )
    .await
}

pub async fn request_file_transfer_with_metadata(
    sender: &RouterSender,
    source_root: crate::endpoint::source_root::SourceRoot,
    source: Entry,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
) -> Result<TransferSummary> {
    request_file_transfer_with_policy(
        sender,
        source_root,
        source,
        destination,
        metadata,
        peer,
        None,
    )
    .await
}

pub async fn request_file_transfer_with_policy(
    sender: &RouterSender,
    source_root: crate::endpoint::source_root::SourceRoot,
    source: Entry,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
    compression: Option<crate::engine::compression::CompressionPolicy>,
) -> Result<TransferSummary> {
    request_file_transfer_with_stream_policy(
        sender,
        source_root,
        source,
        destination,
        metadata,
        peer,
        TransferStreamPolicy {
            preservation: TransferPreservationRequest::default(),
            compression,
            preserve_flags: false,
        },
    )
    .await
    .map(|(summary, _)| summary)
}

pub async fn request_file_transfer_with_stream_policy(
    sender: &RouterSender,
    source_root: crate::endpoint::source_root::SourceRoot,
    source: Entry,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
    stream_policy: TransferStreamPolicy,
) -> Result<(TransferSummary, crate::rooted_fs::PublishedFileProof)> {
    send_file_transfer(
        sender,
        source_root,
        source,
        destination,
        metadata,
        peer,
        stream_policy,
    )
    .await?
    .publish()
    .await
    .map(|(summary, proof, _)| (summary, proof))
}

// These are textual details in the existing v5.0 stream Error frame.
const FILE_REFUSED: &str = "file publication refused: ";
const FILE_COMMITTED: &str = "file publication committed: ";

pub(super) fn file_refusal(detail: &str) -> String {
    format!("{FILE_REFUSED}{detail}")
}

fn refusal_detail(detail: &str) -> &str {
    detail.strip_prefix(FILE_REFUSED).unwrap_or(detail)
}

fn file_reply_error(
    frame: &Frame,
    publishing: Option<&RelativePath>,
) -> Option<RemoteTransferError> {
    let Some(path) = publishing else {
        return crate::remote::router::stream_error(frame)
            .map(|detail| RemoteTransferError::Peer(refusal_detail(&detail).into()));
    };
    let detail = crate::remote::router::error_detail(frame)?;
    if frame.flags() == FrameFlags::FINAL {
        if let Some(detail) = detail.strip_prefix(FILE_REFUSED) {
            return Some(RemoteTransferError::Peer(detail.into()));
        }
    } else if let Some(detail) = detail.strip_prefix(FILE_COMMITTED) {
        return Some(RemoteTransferError::PublishedButFinalizationFailed {
            path: path.clone(),
            detail: detail.into(),
        });
    }
    // An older peer can send an unmarked Error|FINAL after publication.
    Some(RemoteTransferError::PeerPublication(detail))
}

fn publication_reply_error(path: RelativePath, source: RemoteTransferError) -> RemoteTransferError {
    match source {
        RemoteTransferError::Peer(_)
        | RemoteTransferError::PublishedButFinalizationFailed { .. } => source,
        source => RemoteTransferError::PublicationUnconfirmed {
            path,
            source: Box::new(source),
        },
    }
}

/// A verified remote DEST stage. The bulk SOURCE producer has already joined;
/// only same-stream destination publication control remains.
#[must_use = "a ready destination must be published or aborted"]
pub(crate) struct PreparedRemoteFile {
    sender: RouterSender,
    inbox: StreamInbox,
    path: RelativePath,
    summary: TransferSummary,
    copied_input: crate::endpoint::source_input::CopiedInput,
}

impl PreparedRemoteFile {
    pub(crate) async fn into_group(
        self,
    ) -> crate::remote::group::Result<(
        crate::remote::group::destination_client::DestinationGroup,
        TransferSummary,
        crate::endpoint::source_input::CopiedInput,
    )> {
        self.sender
            .send(Frame::new(
                FrameKind::FileGroup,
                FrameFlags::empty(),
                self.inbox.stream_id(),
                Bytes::new(),
            )?)
            .await?;
        Ok((
            crate::remote::group::destination_client::DestinationGroup::adopted(
                self.sender,
                self.inbox,
                self.summary,
            ),
            self.summary,
            self.copied_input,
        ))
    }

    pub(crate) async fn publish(
        self,
    ) -> Result<(
        TransferSummary,
        crate::rooted_fs::PublishedFileProof,
        crate::endpoint::source_input::CopiedInput,
    )> {
        let stream_id = self.inbox.stream_id();
        self.sender
            .send(Frame::new(
                FrameKind::FilePublish,
                FrameFlags::empty(),
                stream_id,
                Bytes::new(),
            )?)
            .await?;
        self.receive_publication().await
    }

    async fn receive_publication(
        mut self,
    ) -> Result<(
        TransferSummary,
        crate::rooted_fs::PublishedFileProof,
        crate::endpoint::source_input::CopiedInput,
    )> {
        let stream_id = self.inbox.stream_id();
        let ack = receive_ack(&mut self.inbox, stream_id, &self.path)
            .await
            .map_err(|source| publication_reply_error(self.path.clone(), source))?;
        Ok((
            self.summary,
            crate::rooted_fs::PublishedFileProof {
                path: self.path,
                identity: EntryIdentity::from_bytes(ack.identity()),
            },
            self.copied_input,
        ))
    }

    pub(crate) async fn abort(mut self) -> Result<()> {
        let stream = self.inbox.stream_id();
        self.sender
            .send(Frame::new(
                FrameKind::FileAbort,
                FrameFlags::empty(),
                stream,
                Bytes::new(),
            )?)
            .await?;
        receive_file_control(&mut self.inbox, stream, FrameKind::FileAborted, &[], None).await?;
        Ok(())
    }
}

/// Sent bytes own no SOURCE reader. The peer must still verify FileEnd before
/// either explicit readiness or immediate same-stream publication can succeed.
pub(crate) struct SentRemoteFile(PreparedRemoteFile);

impl SentRemoteFile {
    pub(crate) async fn abort(self) -> Result<()> {
        self.ready().await?.abort().await
    }

    async fn ready(self) -> Result<PreparedRemoteFile> {
        self.wait_ready(false).await
    }

    async fn wait_ready(mut self, publishing: bool) -> Result<PreparedRemoteFile> {
        let stream = self.0.inbox.stream_id();
        let path = publishing.then_some(&self.0.path);
        receive_file_control(&mut self.0.inbox, stream, FrameKind::FileReady, &[], path).await?;
        Ok(self.0)
    }

    pub(crate) async fn publish(
        mut self,
    ) -> Result<(
        TransferSummary,
        crate::rooted_fs::PublishedFileProof,
        crate::endpoint::source_input::CopiedInput,
    )> {
        let stream = self.0.inbox.stream_id();
        if let Err(error) = self
            .0
            .sender
            .send(Frame::new(
                FrameKind::FilePublish,
                FrameFlags::empty(),
                stream,
                Bytes::new(),
            )?)
            .await
        {
            return Err(self.0.inbox.take_peer_error().map_or_else(
                || error.into(),
                |detail| RemoteTransferError::Peer(refusal_detail(&detail).into()),
            ));
        }
        // FIFO preserves verification before publication on the server, but
        // it may have consumed FilePublish even if FileReady never reached us.
        let path = self.0.path.clone();
        self.wait_ready(true)
            .await
            .map_err(|source| publication_reply_error(path, source))?
            .receive_publication()
            .await
    }
}

pub(super) enum SourcePayload {
    Streaming(Box<crate::endpoint::io::NativeSource>),
    Small(
        Option<ProducerItem>,
        TransferSummary,
        crate::endpoint::source_input::ClosedInput,
    ),
}

pub(crate) async fn send_file_transfer(
    sender: &RouterSender,
    source_root: crate::endpoint::source_root::SourceRoot,
    source: Entry,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
    stream_policy: TransferStreamPolicy,
) -> Result<SentRemoteFile> {
    send_captured_file_transfer(
        sender,
        move || {
            crate::endpoint::source_capture::SourceCapture::open_candidate_blocking(
                source_root,
                source,
                crate::endpoint::source_capture::CaptureRequest {
                    preservation: crate::endpoint::io::PreservationRequest {
                        xattrs: stream_policy.preservation.xattrs,
                        acl: stream_policy.preservation.acls,
                    },
                    flags: stream_policy.preserve_flags,
                },
            )
        },
        destination,
        metadata,
        peer,
        stream_policy,
    )
    .await
}

pub(crate) async fn prepare_captured_file_transfer(
    sender: &RouterSender,
    capture: crate::endpoint::source_capture::SourceCapture,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
    stream_policy: TransferStreamPolicy,
) -> Result<PreparedRemoteFile> {
    send_captured_file_transfer(
        sender,
        move || Ok(capture),
        destination,
        metadata,
        peer,
        stream_policy,
    )
    .await?
    .ready()
    .await
}

async fn send_captured_file_transfer(
    sender: &RouterSender,
    capture: impl FnOnce() -> Result<crate::endpoint::source_capture::SourceCapture> + Send + 'static,
    destination: TransferDestination,
    metadata: TransferMetadata,
    peer: PlatformOs,
    stream_policy: TransferStreamPolicy,
) -> Result<SentRemoteFile> {
    let preservation_request = stream_policy.preservation;
    let compression = stream_policy.compression;
    let intent = metadata.intent;
    let (source, preservation, payload, published_path, basis_index, expected_size) =
        tokio::task::spawn_blocking(move || {
            let capture = capture()?;
            let expected_size = capture.metadata().size;
            ensure_compatible_path_encoding(peer)?;
            let encoded_path = encode_relative_path(destination.path.as_path())?;
            let begin = match destination.expectation {
                Some(expectation) => WireFileBegin::delta(encoded_path, expected_size, expectation),
                None => WireFileBegin::whole(encoded_path, expected_size),
            };
            let resolved = intent.resolve(capture.metadata())?;
            let (source, preservation, flags) = capture.into_native_parts();
            let begin = begin
                .with_metadata(
                    resolved.unix_mode,
                    resolved
                        .modified
                        .map(|time| (time.seconds(), time.nanoseconds())),
                )?
                .with_bsd_flags(flags);
            let payload = begin.encode()?;
            let source = if destination.delta_index.is_none()
                && expected_size <= MAX_TRANSFER_DATA_SIZE as u64
            {
                let (item, summary, closed) =
                    capture_small_source(source, expected_size, compression)?;
                SourcePayload::Small(item, summary, closed)
            } else {
                SourcePayload::Streaming(Box::new(source))
            };
            Ok::<_, RemoteTransferError>((
                source,
                preservation,
                payload,
                destination.path,
                destination.delta_index,
                expected_size,
            ))
        })
        .await
        .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))??;
    let mut metadata = metadata;
    if preservation_request.xattrs {
        metadata.xattrs = preservation.xattrs;
    }
    if preservation_request.acls {
        metadata.acls = preservation.acl;
    }

    let begun: Result<StreamInbox> = async {
        let inbox = sender.open_stream()?;
        sender
            .send(Frame::new(
                FrameKind::FileBegin,
                FrameFlags::empty(),
                inbox.stream_id(),
                payload,
            )?)
            .await?;
        Ok(inbox)
    }
    .await;
    let (mut inbox, summary, closed) = match source {
        SourcePayload::Small(item, summary, closed) => {
            let mut inbox = begun?;
            if let Some(item) = item {
                let stream = inbox.stream_id();
                send_while_observing_refusal(&mut inbox, send_producer_item(sender, stream, item))
                    .await?;
            }
            (inbox, summary, closed)
        }
        SourcePayload::Streaming(source) => {
            // Failed admission still releases the native owner on joined work.
            let (source, mut inbox) = tokio::task::spawn_blocking(move || {
                let inbox = begun?;
                Ok::<_, RemoteTransferError>((source, inbox))
            })
            .await
            .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))??;
            let (producer_tx, producer_rx) = mpsc::channel(PRODUCER_QUEUE_DEPTH);
            let producer = tokio::task::spawn_blocking(move || {
                produce_captured_source(
                    *source,
                    expected_size,
                    basis_index,
                    producer_tx,
                    compression,
                )
            });
            let (summary, closed) = send_produced_file_controlled(
                sender,
                inbox.stream_id(),
                producer_rx,
                producer,
                Some(&mut inbox),
            )
            .await?;
            (inbox, summary, closed)
        }
    };
    let stream_id = inbox.stream_id();
    send_while_observing_refusal(&mut inbox, async {
        // Requested preservation shares the DATA owner and private transfer stream.
        if let Some(xattrs) = &metadata.xattrs {
            let entries = xattrs
                .iter()
                .map(|(name, value)| {
                    crate::protocol::WireXattr::new(
                        crate::remote::xattr::name_bytes(name),
                        value.clone(),
                    )
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let payload = crate::protocol::WireXattrResult::new(entries)?;
            sender
                .send(Frame::new(
                    FrameKind::FileXattrs,
                    FrameFlags::empty(),
                    stream_id,
                    payload.encode()?,
                )?)
                .await?;
        }
        if let Some(acls) = &metadata.acls {
            let payload = crate::protocol::WireAcl::new(acls.clone())?;
            sender
                .send(Frame::new(
                    FrameKind::FileAcls,
                    FrameFlags::empty(),
                    stream_id,
                    payload.encode()?,
                )?)
                .await?;
        }
        // Every SOURCE owner is closed before emitting FileEnd.
        sender
            .send(Frame::new(
                FrameKind::FileEnd,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                stream_id,
                WireFileEnd::new(summary.file_size, summary.digest).encode()?,
            )?)
            .await?;
        Ok(())
    })
    .await?;
    Ok(SentRemoteFile(PreparedRemoteFile {
        sender: sender.clone(),
        inbox,
        path: published_path,
        summary,
        copied_input: crate::endpoint::source_input::CopiedInput {
            input: closed,
            digest: summary.digest,
        },
    }))
}

async fn send_while_observing_refusal(
    inbox: &mut StreamInbox,
    send: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        biased;
        result = inbox.recv() => Err(early_stream_response(result?, inbox.stream_id())),
        result = send => result,
    }
}

fn early_stream_response(
    frame: Option<crate::remote::router::RoutedFrame>,
    stream: StreamId,
) -> RemoteTransferError {
    match frame {
        Some(frame) => file_reply_error(frame.frame(), None)
            .unwrap_or_else(|| RemoteTransferError::PrematureFetchFrame(frame.frame().kind())),
        None => RemoteTransferError::UnexpectedStreamEnd {
            stream_id: stream.get(),
        },
    }
}

/// Own the bounded producer queue and join its blocking worker on every send
/// outcome. Closing the receiver before joining wakes a backpressured producer
/// when the transport fails instead of leaving it detached.
#[cfg(test)]
pub(super) async fn send_produced_file<T>(
    sender: &RouterSender,
    stream_id: StreamId,
    producer_rx: mpsc::Receiver<ProducerItem>,
    producer: tokio::task::JoinHandle<Result<T>>,
) -> Result<T> {
    send_produced_file_controlled(sender, stream_id, producer_rx, producer, None).await
}

/// A SOURCE fetch allows no peer frames between upload and completion. Retain
/// and join the native producer even when a phase error/cancel interrupts send.
pub(super) async fn send_produced_file_controlled<T>(
    sender: &RouterSender,
    stream_id: StreamId,
    mut producer_rx: mpsc::Receiver<ProducerItem>,
    producer: tokio::task::JoinHandle<Result<T>>,
    control: Option<&mut StreamInbox>,
) -> Result<T> {
    let sent: Result<()> = tokio::select! {
        biased;
        result = async {
            match control {
                Some(inbox) => {
                    Err(early_stream_response(inbox.recv().await?, stream_id))
                }
                None => std::future::pending::<Result<()>>().await,
            }
        } => result,
        error = sender.closed() => Err(RemoteTransferError::Router(error)),
        result = async {
            while let Some(item) = producer_rx.recv().await {
                send_producer_item(sender, stream_id, item).await?;
            }
            Ok(())
        } => result,
    };
    drop(producer_rx);
    let produced = producer
        .await
        .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))
        .and_then(std::convert::identity);
    match (sent, produced) {
        (Ok(()), produced) => produced,
        (Err(operation @ RemoteTransferError::Peer(_)), _) | (Err(operation), Ok(_)) => {
            Err(operation)
        }
        (Err(operation), Err(producer)) => Err(RemoteTransferError::SendAndProducerFailed {
            operation: Box::new(operation),
            producer: Box::new(producer),
        }),
    }
}

pub(super) async fn send_producer_item(
    sender: &RouterSender,
    stream_id: StreamId,
    item: ProducerItem,
) -> Result<()> {
    let frame = match item {
        ProducerItem::Data(bytes) => Frame::new(
            FrameKind::Data,
            FrameFlags::empty(),
            stream_id,
            WireData::new(bytes)?.into_bytes(),
        )?,
        // The COMPRESSED flag appears only on frames whose payload is
        // actually zstd-compressed, per the protocol contract.
        ProducerItem::CompressedData(bytes) => Frame::new(
            FrameKind::Data,
            FrameFlags::COMPRESSED,
            stream_id,
            WireData::new(bytes)?.into_bytes(),
        )?,
        ProducerItem::Copy(copy) => Frame::new(
            FrameKind::DeltaCopy,
            FrameFlags::empty(),
            stream_id,
            copy.encode()?,
        )?,
    };
    sender.send(frame).await?;
    Ok(())
}

/// Shared preparation for fresh PUSH and PULL literals. Hashing seals the stage.
#[cfg(unix)]
pub(crate) fn prepare_literal(
    root: &RootedFs,
    path: &RelativePath,
    metadata: crate::endpoint::transfer::ResolvedMetadata,
    bytes: &[u8],
    digest: &[u8; 32],
) -> Result<crate::rooted_fs::RootedStagedFile> {
    use std::io::Write;
    let mut stage = root.begin_verified_create_blocking(path)?;
    let prepare = (|| -> Result<()> {
        stage.file_mut().write_all(bytes)?;
        stage.apply_preservation_blocking(metadata.unix_mode, metadata.modified, None, None)?;
        if stage.staged_hash_blocking()?.as_bytes() != digest {
            return Err(RemoteTransferError::DigestMismatch);
        }
        Ok(())
    })();
    if let Err(operation) = prepare {
        return Err(match stage.abort() {
            Ok(()) => operation,
            Err(abort) => RemoteTransferError::ReconstructionAbortFailed {
                operation: Box::new(operation),
                abort: Box::new(abort.into()),
            },
        });
    }
    Ok(stage)
}

/// One bounded read window, including EOF/size validation and SOURCE closure.
/// Taking at most size + 1 bytes detects growth without unbounded allocation.
pub(super) fn capture_small_source(
    source: crate::endpoint::io::NativeSource,
    expected_size: u64,
    compression: Option<crate::engine::compression::CompressionPolicy>,
) -> Result<(
    Option<ProducerItem>,
    TransferSummary,
    crate::endpoint::source_input::ClosedInput,
)> {
    let (closed, bytes) = source.read_and_finish(|file| {
        let mut bytes = Vec::with_capacity(expected_size as usize + 1);
        file.take(expected_size + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })?;
    if bytes.len() as u64 != expected_size {
        return Err(RemoteTransferError::SourceChanged {
            expected_size,
            actual_size: bytes.len() as u64,
        });
    }
    let summary = TransferSummary {
        file_size: expected_size,
        digest: *blake3::hash(&bytes).as_bytes(),
        literal_bytes: expected_size,
        reused_bytes: 0,
    };
    let item = if bytes.is_empty() {
        None
    } else {
        Some(LiteralEncoder::new(compression.as_ref(), expected_size).encode(Bytes::from(bytes))?)
    };
    Ok((item, summary, closed))
}

/// Decode the existing FileBegin before preparing native staging. Group owners
/// can use this same boundary for a FileBegin received within their held inbox.
pub(super) fn decode_reconstruction_begin(
    frame: &Frame,
    stream_id: StreamId,
    peer: PlatformOs,
) -> Result<(WireFileBegin, RelativePath)> {
    require_stream(frame, stream_id)?;
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::FileBegin {
        return Err(RemoteTransferError::UnexpectedFrame {
            expected: FrameKind::FileBegin,
            actual: frame.kind(),
        });
    }
    let begin = WireFileBegin::decode(frame.payload())?;
    if begin.bsd_flags().is_some() && !cfg!(target_os = "macos") {
        return Err(RemoteTransferError::PreservationUnavailable {
            feature: "BSD flags",
        });
    }
    let relative = decode_relative_path(begin.path.clone(), peer)?;
    Ok((begin, relative))
}

/// Prepare one peer-opened file beneath the pinned destination root, then wait
/// for explicit publication on that same admitted stream.
pub async fn serve_incoming_file_rooted(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
    group_scope: Option<crate::protocol::ResolvedOperand>,
    acls_supported: bool,
) -> Result<TransferSummary> {
    serve_incoming_file_with_commit_slots(
        rooted,
        incoming,
        sender,
        peer,
        group_scope,
        acls_supported,
        None,
    )
    .await
}

pub(super) async fn serve_incoming_file_with_commit_slots(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
    group_scope: Option<crate::protocol::ResolvedOperand>,
    acls_supported: bool,
    slots: Option<&Semaphore>,
) -> Result<TransferSummary> {
    let IncomingStream { first, mut inbox } = incoming;
    let stream_id = inbox.stream_id();
    let ready = async {
        let (begin, relative) = decode_reconstruction_begin(first.frame(), stream_id, peer)?;
        drop(first);
        let mut receiver =
            ReconstructionReceiver::start_rooted(rooted, relative, begin, acls_supported);
        receiver.receive(&mut inbox, require_file_end_flags).await
    }
    .await;
    let ready = match ready {
        Ok(ready) => ready,
        Err(error) => {
            let _ = sender
                .send_stream_error(
                    stream_id,
                    FrameFlags::FINAL,
                    &file_refusal(&error.to_string()),
                )
                .await;
            return Err(error);
        }
    };
    let slots = slots.filter(|_| ready.uses_small_commit_slots());
    let (summary, publication) =
        publish_ready_reconstruction(ready, &mut inbox, sender, peer, group_scope, slots).await?;
    if let Some(publication) = publication {
        // Native work is complete even if the final flush is still pending.
        inbox.retire_admission();
        sender
            .send(Frame::new(
                FrameKind::Ack,
                FrameFlags::empty(),
                stream_id,
                crate::protocol::WireFileAck::new(*publication.identity.as_bytes()).encode()?,
            )?)
            .await?;
    }
    Ok(summary)
}

async fn abort_ready_after(
    ready: population::ReadyReconstruction,
    operation: RemoteTransferError,
) -> RemoteTransferError {
    let aborted = tokio::task::spawn_blocking(move || ready.abort_blocking())
        .await
        .map_err(|error| RemoteTransferError::ReconstructionJoin(error.to_string()))
        .and_then(|result| result);
    match aborted {
        Ok(()) => operation,
        Err(abort) => RemoteTransferError::ReconstructionAbortFailed {
            operation: Box::new(operation),
            abort: Box::new(abort),
        },
    }
}

async fn publish_ready_reconstruction(
    ready: population::ReadyReconstruction,
    inbox: &mut StreamInbox,
    sender: &RouterSender,
    peer: PlatformOs,
    group_scope: Option<crate::protocol::ResolvedOperand>,
    slots: Option<&Semaphore>,
) -> Result<(
    TransferSummary,
    Option<crate::rooted_fs::PublishedFileProof>,
)> {
    let stream_id = inbox.stream_id();
    let requested = async {
        sender
            .send(Frame::new(
                FrameKind::FileReady,
                FrameFlags::empty(),
                stream_id,
                Bytes::new(),
            )?)
            .await?;
        receive_file_control(
            inbox,
            stream_id,
            FrameKind::FilePublish,
            &[FrameKind::FileAbort, FrameKind::FileGroup],
            None,
        )
        .await
    }
    .await;
    let requested = requested.and_then(|kind| {
        if kind == FrameKind::FileGroup && group_scope.is_none() {
            Err(RemoteTransferError::PreservationUnavailable {
                feature: "hardlinks",
            })
        } else {
            Ok(kind)
        }
    });
    if requested
        .as_ref()
        .is_ok_and(|kind| *kind == FrameKind::FileAbort)
    {
        tokio::task::spawn_blocking(move || ready.abort_blocking())
            .await
            .map_err(|error| RemoteTransferError::ReconstructionJoin(error.to_string()))??;
        inbox.retire_admission();
        sender
            .send(Frame::new(
                FrameKind::FileAborted,
                FrameFlags::empty(),
                stream_id,
                Bytes::new(),
            )?)
            .await?;
        return Err(RemoteTransferError::FetchCancelled {
            stream_id: stream_id.get(),
        });
    }
    if let Err(operation) = requested {
        return Err(abort_ready_after(ready, operation).await);
    }
    if let Some(scope) = group_scope.filter(|_| {
        requested
            .as_ref()
            .is_ok_and(|kind| *kind == FrameKind::FileGroup)
    }) {
        return crate::remote::group::serve_prepared(ready, inbox, sender, peer, scope)
            .await
            .map(|summary| (summary, None))
            .map_err(|error| RemoteTransferError::Group(Box::new(error)));
    }
    match run_ready_commit(ready, sender, slots).await? {
        Ok((summary, proof)) => Ok((summary, Some(proof))),
        Err(error) => {
            let (flags, detail) = match &error {
                RemoteTransferError::PublishedButFinalizationFailed { detail, .. } => {
                    (FrameFlags::empty(), format!("{FILE_COMMITTED}{detail}"))
                }
                RemoteTransferError::PublicationUnconfirmed { source, .. } => {
                    (FrameFlags::empty(), source.to_string())
                }
                _ => (FrameFlags::FINAL, file_refusal(&error.to_string())),
            };
            let _ = sender.send_stream_error(stream_id, flags, &detail).await;
            Err(error)
        }
    }
}

// The outer error is a queue cancellation or worker join failure. Only the
// inner result comes from native publication and drives its receipt flags.
async fn run_ready_commit(
    ready: population::ReadyReconstruction,
    sender: &RouterSender,
    slots: Option<&Semaphore>,
) -> Result<Result<(TransferSummary, crate::rooted_fs::PublishedFileProof)>> {
    // Only already admitted file streams can wait here, after consuming the
    // publish request. A slot is not native mutation admission. Keep it
    // through the joined commit, but not through reply queuing or flushing.
    let _slot = if let Some(slots) = slots {
        let permit = tokio::select! {
            biased;
            error = sender.closed() => Err(RemoteTransferError::Router(error)),
            permit = slots.acquire() => Ok(permit.expect("commit slots never close")),
        };
        match permit {
            Ok(permit) => Some(permit),
            Err(operation) => return Err(abort_ready_after(ready, operation).await),
        }
    } else {
        None
    };
    let admission = sender.publication_admission();
    tokio::task::spawn_blocking(move || ready.commit_blocking(&admission))
        .await
        .map_err(|error| RemoteTransferError::ReconstructionJoin(error.to_string()))
}

#[cfg(test)]
async fn serve_incoming_file(
    root: PathBuf,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<TransferSummary> {
    let rooted = RootedFs::open(root).await?;
    serve_incoming_file_rooted(rooted, incoming, sender, peer, None, cfg!(feature = "acl")).await
}

pub(super) fn produce_captured_source(
    source: crate::endpoint::io::NativeSource,
    expected_size: u64,
    basis: Option<BasisIndex>,
    sender: mpsc::Sender<ProducerItem>,
    compression: Option<crate::engine::compression::CompressionPolicy>,
) -> Result<(TransferSummary, crate::endpoint::source_input::ClosedInput)> {
    let (source, produced) = source.read(|file| {
        Ok(produce_file(
            file,
            expected_size,
            basis,
            sender,
            compression,
        ))
    })?;
    let summary = produced?;
    let closed = source.finish()?;
    Ok((summary, closed))
}

fn produce_file(
    file: &std::fs::File,
    expected_size: u64,
    basis: Option<BasisIndex>,
    sender: mpsc::Sender<ProducerItem>,
    compression: Option<crate::engine::compression::CompressionPolicy>,
) -> Result<TransferSummary> {
    let mut file = file;
    let summary = if let Some(basis) = basis {
        let mut encoder = LiteralEncoder::new(compression.as_ref(), expected_size);
        let send = |item| {
            sender.blocking_send(item).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "file transfer consumer closed")
            })
        };
        // The matcher verifies each block independently. Adjacent basis ranges
        // can share one wire copy and one receiver seek without changing the
        // reconstructed bytes, digest, or the receiver's existing size bound.
        let mut pending: Option<WireDeltaCopy> = None;
        let delta = match_delta(&mut file, &basis, |op| {
            match op {
                DeltaOp::Literal(bytes) => {
                    if let Some(run) = pending.take() {
                        send(ProducerItem::Copy(run))?;
                    }
                    send(encoder.encode(bytes)?)?;
                }
                DeltaOp::Copy { basis_offset, len } => {
                    if let Some(run) = pending.as_mut() {
                        if run.end()? == basis_offset && len <= MAX_DELTA_COPY_SIZE - run.copy_len()
                        {
                            *run = WireDeltaCopy::new(run.basis_offset(), run.copy_len() + len)?;
                            return Ok(());
                        }
                        send(ProducerItem::Copy(*run))?;
                    }
                    pending = Some(WireDeltaCopy::new(basis_offset, len)?);
                }
            }
            Ok(())
        })?;
        if let Some(run) = pending {
            send(ProducerItem::Copy(run))?;
        }
        TransferSummary {
            file_size: delta.source_bytes,
            digest: delta.source_digest,
            literal_bytes: delta.literal_bytes,
            reused_bytes: delta.reused_bytes,
        }
    } else {
        produce_whole(&mut file, expected_size, sender, compression.as_ref())?
    };

    if summary.file_size != expected_size {
        return Err(RemoteTransferError::SourceChanged {
            expected_size,
            actual_size: summary.file_size,
        });
    }
    Ok(summary)
}

pub(crate) fn produce_whole(
    file: &mut impl Read,
    expected_size: u64,
    sender: mpsc::Sender<ProducerItem>,
    compression: Option<&crate::engine::compression::CompressionPolicy>,
) -> Result<TransferSummary> {
    let buffer_size = usize::try_from(expected_size.min(MAX_TRANSFER_DATA_SIZE as u64))
        .unwrap_or(MAX_TRANSFER_DATA_SIZE)
        .max(1);
    let mut buffer = vec![0_u8; buffer_size];
    let mut hasher = blake3::Hasher::new();
    let mut file_size = 0_u64;

    let mut encoder = LiteralEncoder::new(compression, expected_size);

    loop {
        let read = loop {
            match file.read(&mut buffer) {
                Ok(read) => break read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        };
        if read == 0 {
            break;
        }
        let bytes = &buffer[..read];
        hasher.update(bytes);
        file_size = file_size
            .checked_add(u64::try_from(read).map_err(|_| RemoteTransferError::ByteCountOverflow)?)
            .ok_or(RemoteTransferError::ByteCountOverflow)?;

        let item = encoder.encode(Bytes::copy_from_slice(bytes))?;
        sender.blocking_send(item).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "file transfer consumer closed")
        })?;
    }

    Ok(TransferSummary {
        file_size,
        digest: *hasher.finalize().as_bytes(),
        literal_bytes: file_size,
        reused_bytes: 0,
    })
}

/// Probe every 32 literals (at most 8 MiB apart), including while sending raw.
/// COPY instructions do not consume the literal window.
const AUTO_SAMPLE_LITERALS: u8 = 32;

struct AutoCompression {
    decision: crate::engine::compression::CompressionChoice,
    until_sample: u8,
    window_bytes: u64,
}

/// Whole-file chunks and delta literals share the policy and reuse one codec
/// context per admitted producer. Every chunk remains independently decodable.
struct LiteralEncoder {
    compressor: Option<zstd::bulk::Compressor<'static>>,
    enabled: bool,
    auto: Option<AutoCompression>,
}

impl LiteralEncoder {
    fn new(
        policy: Option<&crate::engine::compression::CompressionPolicy>,
        expected_size: u64,
    ) -> Self {
        use crate::engine::compression::{CompressionChoice, CompressionPolicy};
        Self {
            compressor: None,
            enabled: policy.is_some(),
            auto: (policy == Some(&CompressionPolicy::Auto)).then_some(AutoCompression {
                decision: CompressionChoice::None,
                until_sample: 0,
                window_bytes: expected_size
                    .min(u64::from(AUTO_SAMPLE_LITERALS) * MAX_TRANSFER_DATA_SIZE as u64),
            }),
        }
    }

    fn encode(&mut self, bytes: Bytes) -> Result<ProducerItem> {
        use crate::engine::compression::{
            choose_for_min_elapsed, ByteRate, CompressionChoice, CompressionSample,
            CompressionTiming, DEFAULT_LINK_RATE_BYTES_PER_SEC, ZSTD_FAST_LEVEL,
        };
        if !self.enabled || (self.auto.is_some() && bytes.len() < 512) {
            return Ok(ProducerItem::Data(bytes));
        }
        let sample_now = if let Some(auto) = &mut self.auto {
            if auto.until_sample == 0 {
                auto.until_sample = AUTO_SAMPLE_LITERALS - 1;
                true
            } else {
                auto.until_sample -= 1;
                if auto.decision == CompressionChoice::None {
                    return Ok(ProducerItem::Data(bytes));
                }
                false
            }
        } else {
            false
        };
        if self.compressor.is_none() {
            self.compressor = Some(zstd::bulk::Compressor::new(ZSTD_FAST_LEVEL)?);
        }
        let compressed = self
            .compressor
            .as_mut()
            .expect("initialized above")
            .compress(&bytes)?;
        if let Some(auto) = self.auto.as_mut().filter(|_| sample_now) {
            let sample = CompressionSample::new(bytes.len() as u64, compressed.len() as u64)
                .expect("literal is nonempty");
            // Initial codec-rate estimates, not host throughput measurements.
            let timing = CompressionTiming::new(
                ByteRate::new(DEFAULT_LINK_RATE_BYTES_PER_SEC).expect("constant is non-zero"),
                ByteRate::new(800 * 1024 * 1024).expect("constant is non-zero"),
                ByteRate::new(1600 * 1024 * 1024).expect("constant is non-zero"),
                std::num::NonZeroU32::new(MAX_TRANSFER_DATA_SIZE as u32)
                    .expect("chunk size is non-zero"),
            );
            auto.decision = choose_for_min_elapsed(auto.window_bytes, sample, timing);
        }
        // Even when the window favors zstd, never send an expanded chunk.
        if compressed.len() < bytes.len()
            && self
                .auto
                .as_ref()
                .is_none_or(|auto| auto.decision == CompressionChoice::ZstdFast)
        {
            Ok(ProducerItem::CompressedData(Bytes::from(compressed)))
        } else {
            Ok(ProducerItem::Data(bytes))
        }
    }
}

fn checked_output_size(current: u64, added: usize, expected_size: u64) -> Result<u64> {
    let added = u64::try_from(added).map_err(|_| RemoteTransferError::ByteCountOverflow)?;
    let next = current
        .checked_add(added)
        .ok_or(RemoteTransferError::ByteCountOverflow)?;
    if next > expected_size {
        return Err(RemoteTransferError::ReconstructionTooLarge { expected_size });
    }
    Ok(next)
}

pub(crate) fn validate_source(
    file: &File,
    expected: EntryIdentity,
    expected_size: u64,
) -> Result<()> {
    let metadata = file.metadata()?;
    let identity = opened_identity(&metadata)?;
    if metadata.len() != expected_size || identity != expected {
        return Err(RemoteTransferError::SourceChanged {
            expected_size,
            actual_size: metadata.len(),
        });
    }
    Ok(())
}

fn validate_basis(
    rooted: &RootedFs,
    file: &File,
    relative: &RelativePath,
    expected: WireFileBasis,
) -> Result<()> {
    // Always resolve the ORIGINAL scanned identity through exact own retirement
    // records. A fresh opened stat is not permission to adopt a different basis.
    let metadata = rooted.observed_regular_metadata_blocking(
        file,
        relative,
        EntryIdentity::from_bytes(expected.identity()),
    )?;
    if metadata.len() != expected.file_size() {
        return Err(RemoteTransferError::BasisChanged {
            expected_size: expected.file_size(),
            actual_size: metadata.len(),
        });
    }
    Ok(())
}

fn opened_identity(metadata: &std::fs::Metadata) -> Result<EntryIdentity> {
    crate::endpoint::local_identity::metadata_identity(metadata, EntryKind::File)
        .ok_or(RemoteTransferError::MissingOpenedIdentity)
}

async fn receive_file_control(
    inbox: &mut StreamInbox,
    stream_id: StreamId,
    expected: FrameKind,
    alternatives: &[FrameKind],
    publishing: Option<&RelativePath>,
) -> Result<FrameKind> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteTransferError::MissingFileControl {
            stream_id: stream_id.get(),
            expected,
        })?;
    let frame = routed.frame();
    require_stream(frame, stream_id)?;
    if let Some(error) = file_reply_error(frame, publishing) {
        return Err(error);
    }
    require_empty_flags(frame)?;
    if frame.kind() != expected && !alternatives.contains(&frame.kind()) {
        return Err(RemoteTransferError::UnexpectedFrame {
            expected,
            actual: frame.kind(),
        });
    }
    if !frame.payload().is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "file_control",
            reason: "expected empty payload",
        }
        .into());
    }
    Ok(frame.kind())
}

async fn receive_ack(
    inbox: &mut StreamInbox,
    stream_id: StreamId,
    path: &RelativePath,
) -> Result<crate::protocol::WireFileAck> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteTransferError::MissingFileControl {
            stream_id: stream_id.get(),
            expected: FrameKind::Ack,
        })?;
    let frame = routed.frame();
    require_stream(frame, stream_id)?;
    if let Some(error) = file_reply_error(frame, Some(path)) {
        return Err(error);
    }
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::Ack {
        return Err(RemoteTransferError::UnexpectedFrame {
            expected: FrameKind::Ack,
            actual: frame.kind(),
        });
    }
    Ok(crate::protocol::WireFileAck::decode(frame.payload())?)
}

fn require_stream(frame: &Frame, stream_id: StreamId) -> Result<()> {
    if frame.stream_id() == stream_id {
        Ok(())
    } else {
        Err(RemoteTransferError::StreamMismatch {
            expected: stream_id.get(),
            actual: frame.stream_id().get(),
        })
    }
}

fn require_empty_flags(frame: &Frame) -> Result<()> {
    if frame.flags().is_empty() {
        Ok(())
    } else {
        Err(RemoteTransferError::FrameFlags {
            kind: frame.kind(),
            flags: frame.flags().bits(),
        })
    }
}

fn require_file_end_flags(frame: &Frame) -> Result<()> {
    let expected = FrameFlags::FINAL | FrameFlags::ACK_REQUIRED;
    if frame.flags() == expected {
        Ok(())
    } else {
        Err(RemoteTransferError::FileEndFlags {
            flags: frame.flags().bits(),
        })
    }
}

#[cfg(all(test, unix))]
mod population_tests;
#[cfg(all(test, unix))]
mod publication_tests;

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod pipeline_tests;
