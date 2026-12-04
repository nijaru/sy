//! Read-only whole-file and delta source fetch for pull sessions.
//!
//! The server opens and validates the scanned source entry, streams its
//! bytes, then closes the verified capture with `FileEnd` and a BLAKE3 digest.
//! The client acknowledges verified capture before publishing its private
//! destination stage. The ACK ends the read-only operation; it does not
//! report destination success.

use crate::endpoint::{io::Preservation, Capabilities};
use crate::engine::compression::CompressionPolicy;
use crate::engine::work::TransferSummary;
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, StreamId, WireAcl, WireAclResult,
    WireFetchCompression, WireFileEnd, WireFileFetchRequest, WireXattr, WireXattrResult,
};
use crate::remote::data::{DataChunk, DataDecoder};
use crate::remote::path::{decode_relative_path, ensure_compatible_path_encoding};
use crate::remote::router::{IncomingStream, RouterSender, StreamInbox};
use crate::remote::source_file::SourceFile;
use crate::rooted_fs::RootedFs;

use crate::remote::transfer::{RemoteTransferError, PRODUCER_QUEUE_DEPTH};
use bytes::Bytes;
use std::ffi::OsString;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Optional source preservation data requested as part of the same file-fetch
/// transaction. The server reads it from the validated open source handle.
#[derive(Debug, Clone, Copy, Default)]
pub struct FetchPreservationRequest {
    pub xattrs: bool,
    pub acls: bool,
    pub flags: bool,
}

/// A verified transfer stream and the preservation payload associated with it.
#[derive(Debug)]
pub struct FetchResult {
    pub stream_id: StreamId,
    pub summary: TransferSummary,
    pub preservation: Preservation,
}

/// Completed SOURCE capture; only metadata and readless acknowledgement state remain.
#[derive(Debug)]
pub struct FetchedFile {
    pub metadata: crate::endpoint::FileMetadata,
    pub flags: Option<u32>,
    pub payload: FetchResult,
}

/// Per-fetch policy, including capabilities/version needed to reject a
/// request that the peer cannot satisfy before staging begins.
pub struct FetchPolicy<'a> {
    pub compression: Option<CompressionPolicy>,
    pub rate_limiter: Option<&'a Arc<crate::sync::ratelimit::RateLimiter>>,
    pub preservation: FetchPreservationRequest,
    pub capabilities: &'a Capabilities,
}

/// Request a source file into owned private staging, aborting on any failure.
///
/// `staged` receives the decompressed source bytes and must be positioned at
/// write start; `expected_size` and `identity` come from the source scan so
/// the server can detect a changed source before any bytes flow. The staged
/// bytes are verified against the server-reported BLAKE3 digest before this
/// returns; a mismatch is a transfer failure, not a soft warning.
pub async fn fetch_file(
    sender: &RouterSender,
    source: &crate::engine::domain::Entry,
    peer: PlatformOs,
    mut staged: Box<dyn crate::endpoint::io::StagedWriter>,
    policy: FetchPolicy<'_>,
) -> std::result::Result<
    (FetchedFile, Box<dyn crate::endpoint::io::StagedWriter>),
    RemoteTransferError,
> {
    let fetched = async {
    ensure_compatible_path_encoding(peer)?;
    crate::protocol::PreservationRequest {
        xattrs: policy.preservation.xattrs,
        acls: policy.preservation.acls,
        flags: policy.preservation.flags,
        ..Default::default()
    }
    .validate(policy.capabilities)?;
    if !source.is_file() {
        return Err(RemoteTransferError::InvalidSource);
    }
    let identity = source
        .identity
        .ok_or(RemoteTransferError::MissingSourceIdentity)?;
    let encoded = crate::remote::path::encode_relative_path(source.path.as_path())?;
    let request = WireFileFetchRequest::new(
        encoded,
        source.size,
        *identity.as_bytes(),
        match policy.compression {
            None => WireFetchCompression::None,
            Some(CompressionPolicy::Auto) => WireFetchCompression::Auto,
            Some(CompressionPolicy::Always) => WireFetchCompression::Always,
        },
    )
    .with_preservation(policy.preservation.xattrs, policy.preservation.acls, policy.preservation.flags);

    let payload = request.encode()?;
    let mut inbox = sender.open_stream().map_err(RemoteTransferError::Router)?;
    let stream_id = inbox.stream_id();
    let result = async {
        sender
            .send(Frame::new(
                FrameKind::FileFetchRequest,
                FrameFlags::empty(),
                stream_id,
                payload,
            )?)
            .await
            .map_err(RemoteTransferError::Router)?;

        let (metadata, flags) = receive_metadata(&mut inbox, source.size, policy.preservation.flags).await?;
        let payload = receive_payload(
            &mut inbox,
            source.size,
            staged.as_mut(),
            policy.preservation,
            policy.rate_limiter.map(|limiter| limiter.as_ref()),
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
        )
        .await?;
        Ok(FetchedFile { metadata, flags, payload })
    }
    .await;
    if result.is_err() {
        inbox.abandon_fetch();
        if let Err(error) = cancel_fetch(sender, stream_id).await {
            tracing::debug!(%error, stream_id = stream_id.get(), "failed to cancel aborted file fetch");
        }
    }
    result
    }.await;
    match fetched {
        Ok(result) => Ok((result, staged)),
        Err(operation) => match staged.abort().await {
            Ok(()) => Err(operation),
            Err(abort) => Err(RemoteTransferError::ReconstructionAbortFailed {
                operation: Box::new(operation),
                abort: Box::new(abort.into()),
            }),
        },
    }
}

/// The peer must stay connected until it receives the capture acknowledgement.
/// Abort pacing on transport close, without dropping the staged file's owner.
pub(super) async fn pace_inbound_data(
    inbox: &StreamInbox,
    frame: &super::router::RoutedFrame,
    limiter: &crate::sync::ratelimit::RateLimiter,
    bytes: u64,
) -> Result<(), RemoteTransferError> {
    tokio::select! {
        biased;
        error = inbox.wait_closed() => Err(error.into()),
        result = limiter.pace_with_wait(bytes, |until| frame.pacing(until)) => result.map_err(Into::into),
    }
}

/// Receive one required snapshot before accepting preservation or file bytes.
pub(crate) async fn receive_metadata(
    inbox: &mut StreamInbox,
    expected_size: u64,
    flags_requested: bool,
) -> std::result::Result<(crate::endpoint::FileMetadata, Option<u32>), RemoteTransferError> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteTransferError::UnexpectedStreamEnd {
            stream_id: inbox.stream_id().get(),
        })?;
    let frame = routed.frame();
    if let Some(error) = crate::remote::router::stream_error(frame) {
        return Err(RemoteTransferError::Peer(error));
    }
    if frame.kind() != FrameKind::FileMetadata {
        return Err(RemoteTransferError::UnexpectedFrame {
            expected: FrameKind::FileMetadata,
            actual: frame.kind(),
        });
    }
    if !frame.flags().is_empty() {
        return Err(RemoteTransferError::FrameFlags {
            kind: frame.kind(),
            flags: frame.flags().bits(),
        });
    }
    let metadata = crate::protocol::WireFileMetadata::decode(frame.payload())?;
    if metadata.size() != expected_size {
        return Err(RemoteTransferError::SourceChanged {
            expected_size,
            actual_size: metadata.size(),
        });
    }
    let flags = metadata.bsd_flags();
    if flags_requested && flags.is_none() {
        return Err(RemoteTransferError::MissingFetchPreservation("BSD flags"));
    }
    if !flags_requested && flags.is_some() {
        return Err(RemoteTransferError::UnexpectedFetchPreservation(
            "BSD flags",
        ));
    }
    let modified = metadata.modified().to_system_time().ok_or(
        crate::protocol::ProtocolError::InvalidMessage("SOURCE timestamp out of range"),
    )?;
    Ok((
        crate::endpoint::FileMetadata {
            size: metadata.size(),
            modified,
            is_dir: false,
            is_symlink: false,
            #[cfg(unix)]
            mode: metadata
                .unix_mode()
                .ok_or(crate::protocol::ProtocolError::InvalidMessage(
                    "SOURCE Unix mode is missing",
                ))?,
        },
        flags,
    ))
}

/// Receive the existing bounded whole-file payload while its caller retains the
/// inbox and any source lease. Completion flags belong to the outer lifecycle.
pub(crate) async fn receive_payload(
    inbox: &mut StreamInbox,
    expected_size: u64,
    staged: &mut dyn crate::endpoint::io::StagedWriter,
    preservation: FetchPreservationRequest,
    rate_limiter: Option<&crate::sync::ratelimit::RateLimiter>,
    expected_flags: FrameFlags,
) -> std::result::Result<FetchResult, RemoteTransferError> {
    let stream_id = inbox.stream_id();
    let mut hasher = blake3::Hasher::new();
    let mut file_size = 0_u64;
    let mut data_started = false;
    let mut decoder = DataDecoder::default();
    let mut xattrs: Option<Vec<(OsString, Vec<u8>)>> = None;
    let mut acl: Option<String> = None;
    loop {
        let routed = inbox
            .recv()
            .await
            .map_err(RemoteTransferError::Router)?
            .ok_or(RemoteTransferError::UnexpectedStreamEnd {
                stream_id: stream_id.get(),
            })?;
        let frame = routed.frame();
        if frame.stream_id() != stream_id {
            return Err(RemoteTransferError::StreamMismatch {
                expected: stream_id.get(),
                actual: frame.stream_id().get(),
            });
        }
        match frame.kind() {
            FrameKind::FileXattrs => {
                if !frame.flags().is_empty() {
                    return Err(RemoteTransferError::FrameFlags {
                        kind: frame.kind(),
                        flags: frame.flags().bits(),
                    });
                }
                if !preservation.xattrs || data_started || xattrs.is_some() {
                    return Err(RemoteTransferError::UnexpectedFetchPreservation("xattrs"));
                }
                let result = WireXattrResult::decode(frame.payload())?;
                xattrs = Some(
                    result
                        .entries()
                        .iter()
                        .map(|entry| {
                            (
                                crate::remote::xattr::os_string_from_name(entry.name()),
                                entry.value().to_vec(),
                            )
                        })
                        .collect(),
                );
            }
            FrameKind::FileAcls => {
                if !frame.flags().is_empty() {
                    return Err(RemoteTransferError::FrameFlags {
                        kind: frame.kind(),
                        flags: frame.flags().bits(),
                    });
                }
                if !preservation.acls || data_started || acl.is_some() {
                    return Err(RemoteTransferError::UnexpectedFetchPreservation("ACLs"));
                }
                acl = Some(
                    WireAclResult::decode(frame.payload())?
                        .acl()
                        .text()
                        .to_string(),
                );
            }
            FrameKind::Data => {
                data_started = true;
                let bytes = decoder.decode(DataChunk::from_frame(frame)?)?;
                file_size = file_size
                    .checked_add(
                        u64::try_from(bytes.len())
                            .map_err(|_| RemoteTransferError::ByteCountOverflow)?,
                    )
                    .ok_or(RemoteTransferError::ByteCountOverflow)?;
                if file_size > expected_size {
                    return Err(RemoteTransferError::SourceChanged {
                        expected_size,
                        actual_size: file_size,
                    });
                }
                hasher.update(&bytes);
                // --bwlimit paces the pull at the userspace staging write:
                // slowing here backpressures the router's bounded inbound
                // queue, which stops the frame reader, which fills the SSH
                // transport window — the server cannot run ahead of the
                // client's configured rate.
                if let Some(limiter) = rate_limiter {
                    pace_inbound_data(inbox, &routed, limiter, bytes.len() as u64).await?;
                }
                staged.write(&bytes).await.map_err(|error| {
                    let message = error.to_string();
                    RemoteTransferError::Io(std::io::Error::other(message))
                })?;
            }
            FrameKind::FileEnd => {
                if preservation.xattrs && xattrs.is_none() {
                    return Err(RemoteTransferError::MissingFetchPreservation("xattrs"));
                }
                if preservation.acls && acl.is_none() {
                    return Err(RemoteTransferError::MissingFetchPreservation("ACLs"));
                }
                if frame.flags() != expected_flags {
                    return Err(RemoteTransferError::FileEndFlags {
                        flags: frame.flags().bits(),
                    });
                }
                let end = WireFileEnd::decode(frame.payload())?;
                if end.file_size() != file_size || file_size != expected_size {
                    return Err(RemoteTransferError::SourceChanged {
                        expected_size,
                        actual_size: file_size,
                    });
                }
                let actual = *hasher.finalize().as_bytes();
                if actual != end.digest() {
                    return Err(RemoteTransferError::FetchDigestMismatch {
                        expected: end.digest(),
                        actual,
                    });
                }
                // The caller acknowledges verified capture and owns the
                // separate destination publication.
                return Ok(FetchResult {
                    stream_id,
                    summary: TransferSummary {
                        file_size,
                        digest: end.digest(),
                        literal_bytes: file_size,
                        reused_bytes: 0,
                    },
                    preservation: Preservation { xattrs, acl },
                });
            }
            actual => {
                return Err(RemoteTransferError::UnexpectedFrame {
                    expected: FrameKind::FileEnd,
                    actual,
                });
            }
        }
    }
}

/// Cancel a fetched file whose receiving transaction failed before publication.
pub async fn cancel_fetch(
    sender: &RouterSender,
    stream_id: StreamId,
) -> std::result::Result<(), RemoteTransferError> {
    sender
        .send(Frame::new(
            FrameKind::Cancel,
            FrameFlags::empty(),
            stream_id,
            Bytes::new(),
        )?)
        .await
        .map_err(RemoteTransferError::Router)
}

/// Acknowledge capture of one verified file on its fetch stream. This does
/// not acknowledge destination publication.
pub async fn acknowledge_fetch(
    sender: &RouterSender,
    stream_id: StreamId,
) -> std::result::Result<(), RemoteTransferError> {
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream_id,
            Bytes::new(),
        )?)
        .await
        .map_err(RemoteTransferError::Router)
}

/// Server side: serve a whole-file or delta peer-opened source fetch stream.
///
/// The source entry is validated against the scan identity before streaming;
/// `FileEnd` carries the source digest; the client's final `Ack` is awaited so
/// the request task only finishes once the peer confirmed receipt, mirroring
/// the push-side reconstruction ordering.
pub async fn serve_incoming_file_fetch(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> std::result::Result<TransferSummary, RemoteTransferError> {
    let (decoded, inbox) = decode_incoming_file_fetch(incoming, peer);
    serve_decoded_file_fetch(rooted, decoded, inbox, sender).await
}

pub(crate) struct DecodedFileFetch {
    request: WireFileFetchRequest,
    relative: crate::engine::domain::RelativePath,
    delta: Option<crate::protocol::WireDeltaFetchRequest>,
}

impl DecodedFileFetch {
    pub(crate) fn working_set(&self) -> u64 {
        if self.is_delta() {
            crate::remote::delta_pull::SERVER_WORKING_SET
        } else if self.request.compression() == crate::protocol::WireFetchCompression::None
            && !self.request.preserve_xattrs()
            && !self.request.preserve_acls()
        {
            crate::engine::action::whole_file_working_set(self.request.file_size())
        } else {
            crate::engine::action::FILE_WORKING_SET
        }
    }
    pub(crate) fn is_delta(&self) -> bool {
        self.delta.is_some()
    }
}

/// Detach the bounded opener before scheduler admission. Waiting requests must
/// not hold the shared inbound window needed by admitted uploads and ACKs.
pub(crate) fn decode_incoming_file_fetch(
    incoming: IncomingStream,
    peer: PlatformOs,
) -> (
    std::result::Result<DecodedFileFetch, RemoteTransferError>,
    StreamInbox,
) {
    let IncomingStream { first, inbox } = incoming;
    let stream_id = inbox.stream_id();
    let decoded = (|| {
        let frame = first.frame();
        if frame.stream_id() != stream_id {
            return Err(RemoteTransferError::StreamMismatch {
                expected: stream_id.get(),
                actual: frame.stream_id().get(),
            });
        }
        if !frame.flags().is_empty() {
            return Err(RemoteTransferError::FrameFlags {
                kind: frame.kind(),
                flags: frame.flags().bits(),
            });
        }
        if !matches!(
            frame.kind(),
            FrameKind::FileFetchRequest | FrameKind::DeltaFetchRequest
        ) {
            return Err(RemoteTransferError::UnexpectedFrame {
                expected: FrameKind::FileFetchRequest,
                actual: frame.kind(),
            });
        }
        let delta = if frame.kind() == FrameKind::DeltaFetchRequest {
            Some(crate::protocol::WireDeltaFetchRequest::decode(
                frame.payload(),
            )?)
        } else {
            None
        };
        let request = match &delta {
            Some(delta) => delta.source.clone(),
            None => WireFileFetchRequest::decode(frame.payload())?,
        };
        let relative = decode_relative_path(request.path.clone(), peer)?;
        Ok(DecodedFileFetch {
            request,
            relative,
            delta,
        })
    })();
    drop(first);
    (decoded, inbox)
}

pub(crate) async fn serve_decoded_file_fetch(
    rooted: RootedFs,
    decoded: std::result::Result<DecodedFileFetch, RemoteTransferError>,
    mut inbox: StreamInbox,
    sender: &RouterSender,
) -> std::result::Result<TransferSummary, RemoteTransferError> {
    let stream_id = inbox.stream_id();
    // Invalid requests also release their held root on the joined worker.
    let captured = tokio::task::spawn_blocking(move || {
        let DecodedFileFetch {
            request,
            relative,
            delta,
        } = decoded?;
        let capture = SourceFile::capture_input_blocking(
            rooted,
            relative,
            crate::engine::domain::EntryIdentity::from_bytes(request.identity()),
            request.file_size(),
            crate::endpoint::source_capture::CaptureRequest {
                preservation: crate::endpoint::io::PreservationRequest {
                    xattrs: request.preserve_xattrs(),
                    acl: request.preserve_acls(),
                },
                flags: request.preserve_flags(),
            },
        )?;
        let (source, preservation, flags) = capture.into_native_parts();
        let actual = source.metadata();
        let modified = crate::engine::domain::Timestamp::from_system_time(actual.modified).ok_or(
            crate::protocol::ProtocolError::InvalidMessage("SOURCE timestamp out of range"),
        )?;
        #[cfg(unix)]
        let mode = Some(actual.mode & 0o7777);
        #[cfg(not(unix))]
        let mode = None;
        let metadata = crate::protocol::WireFileMetadata::new(actual.size, mode, modified, flags)?;
        let source = if delta.is_none()
            && request.file_size() <= crate::protocol::MAX_TRANSFER_DATA_SIZE as u64
        {
            let compression = fetch_compression(request.compression());
            let (item, summary, closed) = crate::remote::transfer::capture_small_source(
                source,
                request.file_size(),
                compression,
            )?;
            crate::remote::transfer::SourcePayload::Small(item, summary, closed)
        } else {
            crate::remote::transfer::SourcePayload::Streaming(Box::new(source))
        };
        Ok::<_, RemoteTransferError>((source, preservation, metadata, request, delta))
    })
    .await
    .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))
    .and_then(std::convert::identity);
    let (source, preservation, metadata, request, delta) = match captured {
        Ok(captured) => captured,
        Err(error) => {
            sender
                .flush_stream_error(stream_id, &error.to_string())
                .await;
            return Err(error);
        }
    };
    let expected_size = request.file_size();
    // The client selects compression; ZSTD was negotiated at handshake.
    let compression = fetch_compression(request.compression());

    let uploaded = async {
        match &delta {
            Some(delta) => {
                // The serving handler already owns scheduler admission. Do not
                // solicit signatures until the original SOURCE is captured too.
                let ready = Frame::new(
                    FrameKind::DeltaFetchReady,
                    FrameFlags::empty(),
                    stream_id,
                    bytes::Bytes::new(),
                )?;
                tokio::select! {
                    biased;
                    early = inbox.recv() => {
                        let early = early?.ok_or(RemoteTransferError::UnexpectedStreamEnd { stream_id: stream_id.get() })?;
                        return Err(RemoteTransferError::PrematureFetchFrame(early.frame().kind()));
                    }
                    sent = sender.send(ready) => sent?,
                }
                crate::remote::delta_pull::receive_basis(&mut inbox, delta).await.map(Some)
            }
            None => Ok(None),
        }
    }.await;
    // Signature upload is read-only. Revalidate the same original SOURCE after
    // the peer-controlled phase, never recapture it as a fresh observation.
    let (source, basis) = match source {
        crate::remote::transfer::SourcePayload::Streaming(source) => {
            let (source, basis) = tokio::task::spawn_blocking(move || {
                let basis = uploaded?;
                source.verify()?;
                Ok::<_, RemoteTransferError>((source, basis))
            })
            .await
            .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))??;
            (
                crate::remote::transfer::SourcePayload::Streaming(source),
                basis,
            )
        }
        small => {
            uploaded?;
            (small, None)
        }
    };

    let metadata_sent: std::result::Result<(), RemoteTransferError> = async {
        sender
            .send(Frame::new(
                FrameKind::FileMetadata,
                FrameFlags::empty(),
                stream_id,
                metadata.encode()?,
            )?)
            .await?;
        if let Some(xattrs) = preservation.xattrs {
            let entries = xattrs
                .iter()
                .map(|(name, value)| {
                    WireXattr::new(
                        crate::remote::xattr::name_bytes(name),
                        Bytes::copy_from_slice(value),
                    )
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let payload = WireXattrResult::new(entries)?.encode()?;
            sender
                .send(Frame::new(
                    FrameKind::FileXattrs,
                    FrameFlags::empty(),
                    stream_id,
                    payload,
                )?)
                .await
                .map_err(RemoteTransferError::Router)?;
        }
        if let Some(acl) = preservation.acl {
            let payload = WireAclResult::new(WireAcl::new(acl)?).encode()?;
            sender
                .send(Frame::new(
                    FrameKind::FileAcls,
                    FrameFlags::empty(),
                    stream_id,
                    payload,
                )?)
                .await
                .map_err(RemoteTransferError::Router)?;
        }

        Ok(())
    }
    .await;

    let summary = match source {
        crate::remote::transfer::SourcePayload::Small(item, summary, _closed) => {
            metadata_sent?;
            if let Some(item) = item {
                tokio::select! {
                    biased;
                    early = inbox.recv() => {
                        let early = early?.ok_or(RemoteTransferError::UnexpectedStreamEnd { stream_id: stream_id.get() })?;
                        return Err(RemoteTransferError::PrematureFetchFrame(early.frame().kind()));
                    }
                    sent = crate::remote::transfer::send_producer_item(sender, stream_id, item) => sent?,
                }
            }
            summary
        }
        crate::remote::transfer::SourcePayload::Streaming(source) => {
            // Release native owners on joined work even after a send failure.
            let source = tokio::task::spawn_blocking(move || {
                metadata_sent?;
                Ok::<_, RemoteTransferError>(source)
            })
            .await
            .map_err(|error| RemoteTransferError::ProducerJoin(error.to_string()))??;
            let (producer_tx, producer_rx) = mpsc::channel(PRODUCER_QUEUE_DEPTH);
            let producer = tokio::task::spawn_blocking(move || {
                crate::remote::transfer::produce_captured_source(
                    *source,
                    expected_size,
                    basis,
                    producer_tx,
                    compression,
                )
                .map(|(summary, _)| summary)
            });
            crate::remote::transfer::send_produced_file_controlled(
                sender,
                stream_id,
                producer_rx,
                producer,
                Some(&mut inbox),
            )
            .await?
        }
    };
    // The joined producer closed its sole SOURCE reader before FileEnd. A
    // destination receipt must not revalidate or reopen that captured input.
    async {
        let end = Frame::new(
            FrameKind::FileEnd,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            stream_id,
            WireFileEnd::new(summary.file_size, summary.digest).encode()?,
        )?;
        tokio::select! {
            biased;
            early = inbox.recv() => {
                let early = early?.ok_or(RemoteTransferError::UnexpectedStreamEnd { stream_id: stream_id.get() })?;
                return Err(RemoteTransferError::PrematureFetchFrame(early.frame().kind()));
            }
            sent = sender.send(end) => sent.map_err(RemoteTransferError::Router)?,
        }
        receive_fetch_ack(&mut inbox, stream_id).await
    }
    .await?;
    Ok(summary)
}

fn fetch_compression(compression: WireFetchCompression) -> Option<CompressionPolicy> {
    match compression {
        WireFetchCompression::None => None,
        WireFetchCompression::Auto => Some(CompressionPolicy::Auto),
        WireFetchCompression::Always => Some(CompressionPolicy::Always),
    }
}

async fn receive_fetch_ack(
    inbox: &mut StreamInbox,
    stream_id: StreamId,
) -> std::result::Result<(), RemoteTransferError> {
    let routed = inbox
        .recv()
        .await
        .map_err(RemoteTransferError::Router)?
        .ok_or(RemoteTransferError::UnexpectedStreamEnd {
            stream_id: stream_id.get(),
        })?;
    let frame = routed.frame();
    if frame.stream_id() != stream_id {
        return Err(RemoteTransferError::StreamMismatch {
            expected: stream_id.get(),
            actual: frame.stream_id().get(),
        });
    }
    if !frame.flags().is_empty() || !frame.payload().is_empty() {
        return Err(RemoteTransferError::FrameFlags {
            kind: frame.kind(),
            flags: frame.flags().bits(),
        });
    }
    match frame.kind() {
        FrameKind::Ack => Ok(()),
        FrameKind::Cancel => Err(RemoteTransferError::FetchCancelled {
            stream_id: stream_id.get(),
        }),
        actual => Err(RemoteTransferError::UnexpectedFrame {
            expected: FrameKind::Ack,
            actual,
        }),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::endpoint::{local::LocalEndpoint, Endpoint, ExpectedDestination};
    use crate::engine::domain::Entry;
    use crate::protocol::{
        read_frame, write_frame, Platform, MAX_FRAME_PAYLOAD, MAX_TRANSFER_DATA_SIZE,
    };
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
    use futures::TryStreamExt;
    use std::path::Path;

    async fn scanned_file(root: &Path) -> Entry {
        crate::endpoint::source_root::SourceRoot::open(root.to_path_buf())
            .await
            .unwrap()
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .find(|entry| entry.is_file())
            .unwrap()
    }

    struct FailingAbort(Box<dyn crate::endpoint::io::StagedWriter>);

    #[async_trait::async_trait]
    impl crate::endpoint::io::StagedWriter for FailingAbort {
        async fn write(&mut self, data: &[u8]) -> crate::error::Result<()> {
            self.0.write(data).await
        }

        async fn prepare_metadata(
            &mut self,
            metadata: &crate::endpoint::io::StagedMetadata,
            preservation: &Preservation,
        ) -> crate::error::Result<()> {
            self.0.prepare_metadata(metadata, preservation).await
        }

        async fn prepare_publication(&mut self) -> crate::error::Result<()> {
            self.0.prepare_publication().await
        }

        async fn commit(
            self: Box<Self>,
        ) -> crate::error::Result<Box<dyn crate::endpoint::io::PendingPublication>> {
            self.0.commit().await
        }

        async fn abort(self: Box<Self>) -> crate::error::Result<()> {
            self.0.abort().await?;
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected abort failure",
            )
            .into())
        }
    }

    #[tokio::test]
    async fn invalid_capture_metadata_aborts_before_publication_and_keeps_both_errors() {
        for case in [
            "missing",
            "duplicate",
            "flags",
            "oversized",
            "size",
            "unsolicited BSD",
            "missing BSD",
            "missing mode",
        ] {
            let source_root = tempfile::tempdir().unwrap();
            let destination_root = tempfile::tempdir().unwrap();
            std::fs::write(source_root.path().join("file"), b"ten bytes!").unwrap();
            let destination = destination_root.path().join("file");
            std::fs::write(&destination, b"OLD").unwrap();
            let before = std::fs::metadata(&destination).unwrap();
            let source = scanned_file(source_root.path()).await;
            let old =
                crate::endpoint::local_identity::metadata_identity(&before, source.kind).unwrap();
            let endpoint = LocalEndpoint::new(destination_root.path().to_path_buf());
            let staged = endpoint
                .begin_write(Path::new("file"), ExpectedDestination::Unchanged(old))
                .await
                .unwrap();
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (mut sr, mut sw) = tokio::io::split(server_io);
            let client =
                FrameRouter::start(cr, cw, RouterRole::Client, Default::default()).unwrap();
            let (release, released) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let opener = read_frame(&mut sr).await.unwrap();
                let metadata = crate::protocol::WireFileMetadata::new(
                    if case == "size" { 11 } else { 10 },
                    if case == "missing mode" {
                        None
                    } else {
                        Some(0o640)
                    },
                    crate::engine::domain::Timestamp::UNIX_EPOCH,
                    (case == "unsolicited BSD").then_some(0),
                )
                .unwrap();
                let payload = if case == "oversized" {
                    vec![0; 65].into()
                } else {
                    metadata.encode().unwrap()
                };
                let frame = Frame::new(
                    if case == "missing" {
                        FrameKind::Data
                    } else {
                        FrameKind::FileMetadata
                    },
                    if case == "flags" {
                        FrameFlags::FINAL
                    } else {
                        FrameFlags::empty()
                    },
                    opener.stream_id(),
                    payload,
                )
                .unwrap();
                write_frame(&mut sw, &frame).await.unwrap();
                if case == "duplicate" {
                    write_frame(&mut sw, &frame).await.unwrap();
                }
                released.await.unwrap();
            });
            // This is a mock SOURCE's declaration, independent of the native
            // destination. A missing requested value must fail before any setter.
            let mut capabilities = *endpoint.capabilities();
            capabilities.preserve_flags = true;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                fetch_file(
                    &client.sender(),
                    &source,
                    Platform::current().os,
                    Box::new(FailingAbort(staged)),
                    FetchPolicy {
                        compression: None,
                        rate_limiter: None,
                        preservation: FetchPreservationRequest {
                            flags: case == "missing BSD",
                            ..Default::default()
                        },
                        capabilities: &capabilities,
                    },
                ),
            )
            .await
            .unwrap();
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("accepted {case}"),
            };
            let RemoteTransferError::ReconstructionAbortFailed { operation, abort } = error else {
                panic!("lost awaited abort error for {case}: {error:?}")
            };
            assert!(abort.to_string().contains("injected abort failure"));
            match (case, *operation) {
                ("missing" | "duplicate", RemoteTransferError::UnexpectedFrame { .. })
                | ("flags" | "oversized", RemoteTransferError::Router(_))
                | ("missing mode", RemoteTransferError::Protocol(_))
                | (
                    "size",
                    RemoteTransferError::SourceChanged {
                        expected_size: 10,
                        actual_size: 11,
                    },
                )
                | (
                    "unsolicited BSD",
                    RemoteTransferError::UnexpectedFetchPreservation("BSD flags"),
                )
                | ("missing BSD", RemoteTransferError::MissingFetchPreservation("BSD flags")) => {}
                (_, operation) => panic!("wrong metadata failure for {case}: {operation:?}"),
            }
            assert_eq!(std::fs::read(&destination).unwrap(), b"OLD");
            assert_eq!(
                crate::endpoint::local_identity::metadata_identity(
                    &std::fs::metadata(&destination).unwrap(),
                    source.kind
                ),
                Some(old)
            );
            assert_eq!(
                std::fs::read_dir(destination_root.path()).unwrap().count(),
                1,
                "cleanup must finish before returning {case}"
            );
            release.send(()).unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn valid_short_footer_cannot_replace_the_scanned_source_size() {
        short_footer_failure(false).await;
    }

    #[tokio::test]
    async fn failed_fetch_preserves_operation_and_abort_errors() {
        short_footer_failure(true).await;
    }

    async fn short_footer_failure(abort_fails: bool) {
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        std::fs::write(source_root.path().join("file"), b"ten bytes!").unwrap();
        std::fs::write(destination_root.path().join("file"), b"old").unwrap();
        let source = scanned_file(source_root.path()).await;
        let mut original = scanned_file(destination_root.path()).await;
        original.identity = crate::endpoint::local_identity::metadata_identity(
            &std::fs::metadata(destination_root.path().join("file")).unwrap(),
            original.kind,
        );
        let endpoint = LocalEndpoint::new(destination_root.path().to_path_buf());
        let staged = endpoint
            .begin_write(
                Path::new("file"),
                ExpectedDestination::Unchanged(original.identity.unwrap()),
            )
            .await
            .unwrap();
        let staged: Box<dyn crate::endpoint::io::StagedWriter> = if abort_fails {
            Box::new(FailingAbort(staged))
        } else {
            staged
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (mut sr, mut sw) = tokio::io::split(server_io);
        let client =
            FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let request = read_frame(&mut sr).await.unwrap();
            assert_eq!(request.kind(), FrameKind::FileFetchRequest);
            let data = b"short";
            for frame in [
                Frame::new(
                    FrameKind::FileMetadata,
                    FrameFlags::empty(),
                    request.stream_id(),
                    crate::protocol::WireFileMetadata::new(
                        10,
                        Some(0o600),
                        crate::engine::domain::Timestamp::UNIX_EPOCH,
                        None,
                    )
                    .unwrap()
                    .encode()
                    .unwrap(),
                )
                .unwrap(),
                Frame::new(
                    FrameKind::Data,
                    FrameFlags::empty(),
                    request.stream_id(),
                    crate::protocol::WireData::new(Bytes::from_static(data))
                        .unwrap()
                        .into_bytes(),
                )
                .unwrap(),
                Frame::new(
                    FrameKind::FileEnd,
                    FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                    request.stream_id(),
                    WireFileEnd::new(data.len() as u64, *blake3::hash(data).as_bytes())
                        .encode()
                        .unwrap(),
                )
                .unwrap(),
            ] {
                write_frame(&mut sw, &frame).await.unwrap();
            }
            released.await.unwrap();
        });
        let result = fetch_file(
            &client.sender(),
            &source,
            Platform::current().os,
            staged,
            FetchPolicy {
                compression: None,
                rate_limiter: None,
                preservation: FetchPreservationRequest::default(),
                capabilities: endpoint.capabilities(),
            },
        )
        .await;
        release.send(()).unwrap();
        server.await.unwrap();
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("short fetch unexpectedly succeeded"),
        };
        let operation = if abort_fails {
            let RemoteTransferError::ReconstructionAbortFailed { operation, abort } = error else {
                panic!("lost abort failure: {error}");
            };
            assert!(
                matches!(*abort, RemoteTransferError::Local(crate::error::SyncError::Io(error))
                if error.kind() == std::io::ErrorKind::PermissionDenied)
            );
            *operation
        } else {
            error
        };
        assert!(matches!(
            operation,
            RemoteTransferError::SourceChanged {
                expected_size: 10,
                actual_size: 5,
            }
        ));
        assert_eq!(
            std::fs::read_dir(destination_root.path()).unwrap().count(),
            1
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("file")).unwrap(),
            b"old"
        );
        assert_eq!(
            crate::endpoint::local_identity::metadata_identity(
                &std::fs::metadata(destination_root.path().join("file")).unwrap(),
                original.kind,
            ),
            original.identity
        );
    }

    #[tokio::test]
    async fn fetch_client_preserves_policy_through_verified_staging() {
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let data = vec![b'x'; 2048];
        std::fs::write(source_root.path().join("file"), &data).unwrap();
        let source = scanned_file(source_root.path()).await;
        let peer = Platform::current().os;
        let endpoint = LocalEndpoint::new(destination_root.path().to_path_buf());

        for (compression, wire) in [
            (None, WireFetchCompression::None),
            (Some(CompressionPolicy::Auto), WireFetchCompression::Auto),
            (
                Some(CompressionPolicy::Always),
                WireFetchCompression::Always,
            ),
        ] {
            let rooted = RootedFs::open(source_root.path().to_path_buf())
                .await
                .unwrap();
            crate::rooted_fs::test_source::scan(&rooted).await;
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let client =
                FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
            let server = tokio::spawn(async move {
                let mut router =
                    FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default())
                        .unwrap();
                let incoming = router.incoming().recv().await.unwrap().unwrap();
                let request =
                    WireFileFetchRequest::decode(incoming.first.frame().payload()).unwrap();
                assert_eq!(request.compression(), wire);
                serve_incoming_file_fetch(rooted, incoming, &router.sender(), peer)
                    .await
                    .unwrap()
            });
            let destination = Path::new(match wire {
                WireFetchCompression::None => "none",
                WireFetchCompression::Auto => "auto",
                WireFetchCompression::Always => "always",
            });
            let staged = endpoint
                .begin_write(destination, ExpectedDestination::Absent)
                .await
                .unwrap();
            let sender = client.sender();
            let (result, mut staged) = fetch_file(
                &sender,
                &source,
                peer,
                staged,
                FetchPolicy {
                    compression,
                    rate_limiter: None,
                    preservation: FetchPreservationRequest::default(),
                    capabilities: endpoint.capabilities(),
                },
            )
            .await
            .unwrap();
            let digest = blake3::hash(&data);
            assert_eq!(result.payload.summary.digest, *digest.as_bytes());
            assert_eq!(staged.staged_hash().await.unwrap(), Some(digest));
            staged.prepare_publication().await.unwrap();
            staged.commit().await.unwrap().finalize(None).await.unwrap();
            acknowledge_fetch(&sender, result.payload.stream_id)
                .await
                .unwrap();
            assert_eq!(server.await.unwrap(), result.payload.summary);
            assert_eq!(
                std::fs::read(destination_root.path().join(destination)).unwrap(),
                data
            );
        }
        assert_eq!(
            std::fs::read(source_root.path().join("file")).unwrap(),
            data
        );
        assert_eq!(
            scanned_file(source_root.path()).await.identity,
            source.identity
        );
    }

    #[tokio::test]
    async fn source_changes_after_capture_do_not_block_local_publication() {
        for replace_ancestor in [false, true] {
            let source_root = tempfile::tempdir().unwrap();
            let destination_root = tempfile::tempdir().unwrap();
            std::fs::create_dir(source_root.path().join("dir")).unwrap();
            let source_path = source_root.path().join("dir/file");
            std::fs::write(&source_path, b"original").unwrap();
            let source = scanned_file(source_root.path()).await;
            let rooted = RootedFs::open(source_root.path().to_path_buf())
                .await
                .unwrap();
            crate::rooted_fs::test_source::scan(&rooted).await;
            let peer = Platform::current().os;
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let client =
                FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
            let server = tokio::spawn(async move {
                let mut router =
                    FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default())
                        .unwrap();
                let incoming = router.incoming().recv().await.unwrap().unwrap();
                serve_incoming_file_fetch(rooted, incoming, &router.sender(), peer).await
            });
            let endpoint = LocalEndpoint::new(destination_root.path().to_path_buf());
            let staged = endpoint
                .begin_write(Path::new("file"), ExpectedDestination::Absent)
                .await
                .unwrap();
            let sender = client.sender();
            let (result, mut staged) = fetch_file(
                &sender,
                &source,
                peer,
                staged,
                FetchPolicy {
                    compression: None,
                    rate_limiter: None,
                    preservation: FetchPreservationRequest::default(),
                    capabilities: endpoint.capabilities(),
                },
            )
            .await
            .unwrap();
            assert!(!server.is_finished()); // Still awaiting the destination receipt.
            if replace_ancestor {
                std::fs::rename(
                    source_root.path().join("dir"),
                    source_root.path().join("old-dir"),
                )
                .unwrap();
                std::fs::create_dir(source_root.path().join("dir")).unwrap();
                std::fs::write(&source_path, b"foreign!").unwrap();
                let original = std::fs::metadata(source_root.path().join("old-dir/file")).unwrap();
                assert_eq!(
                    crate::endpoint::source_identity::metadata_identity(
                        &original,
                        crate::engine::domain::EntryKind::File
                    ),
                    source.identity
                );
            } else {
                std::fs::write(&source_path, b"changed!").unwrap();
            }
            staged.prepare_publication().await.unwrap();
            staged.commit().await.unwrap().finalize(None).await.unwrap();
            acknowledge_fetch(&sender, result.payload.stream_id)
                .await
                .unwrap();
            let summary = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(summary, result.payload.summary);
            assert_eq!(
                std::fs::read(destination_root.path().join("file")).unwrap(),
                b"original"
            );
        }
    }

    #[tokio::test]
    async fn source_name_change_during_production_refuses_file_end() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        // More than the bounded producer queue + one outbound frame: after
        // the first received frame, production cannot already have completed.
        let data = vec![b'x'; (PRODUCER_QUEUE_DEPTH + 4) * MAX_TRANSFER_DATA_SIZE];
        std::fs::write(root.path().join("dir/file"), &data).unwrap();
        let source = scanned_file(root.path()).await;
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        crate::rooted_fs::test_source::scan(&rooted).await;
        let peer = Platform::current().os;
        let (mut client_io, server_io) = tokio::io::duplex(4096);
        let (sr, sw) = tokio::io::split(server_io);
        let mut server = tokio::spawn(async move {
            let mut router = FrameRouter::start(
                sr,
                sw,
                RouterRole::Server,
                RouterConfig {
                    max_outbound_frames: 1,
                    ..Default::default()
                },
            )
            .unwrap();
            let incoming = router.incoming().recv().await.unwrap().unwrap();
            serve_incoming_file_fetch(rooted, incoming, &router.sender(), peer).await
        });
        let stream_id = StreamId::new(1);
        let request = WireFileFetchRequest::new(
            crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
            source.size,
            *source.identity.unwrap().as_bytes(),
            WireFetchCompression::None,
        );
        write_frame(
            &mut client_io,
            &Frame::new(
                FrameKind::FileFetchRequest,
                FrameFlags::empty(),
                stream_id,
                request.encode().unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let metadata = read_frame(&mut client_io).await.unwrap();
        assert_eq!(metadata.kind(), FrameKind::FileMetadata);
        assert_eq!(
            crate::protocol::WireFileMetadata::decode(metadata.payload())
                .unwrap()
                .size(),
            source.size
        );
        assert_eq!(
            read_frame(&mut client_io).await.unwrap().kind(),
            FrameKind::Data
        );
        std::fs::rename(root.path().join("dir"), root.path().join("old-dir")).unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), b"foreign!").unwrap();
        let original = std::fs::metadata(root.path().join("old-dir/file")).unwrap();
        assert_eq!(
            crate::endpoint::source_identity::metadata_identity(
                &original,
                crate::engine::domain::EntryKind::File
            ),
            source.identity
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut server => break result.unwrap(),
                    frame = read_frame(&mut client_io) => {
                        match frame {
                            Ok(frame) => assert_eq!(frame.kind(), FrameKind::Data, "changed source must not authorize publication with FileEnd"),
                            Err(_) => break server.await.unwrap(),
                        }
                    }
                }
            }
        }).await.unwrap();
        let error = outcome.unwrap_err();
        assert!(
            matches!(
                &error,
                RemoteTransferError::Local(crate::error::SyncError::SourceChanged { path })
                    if path == Path::new("dir/file")
            ),
            "lost typed SOURCE-change cause: {error:?}"
        );
    }

    #[tokio::test]
    async fn fetch_auto_declines_after_sample_but_always_compresses_later_chunk() {
        let root = tempfile::tempdir().unwrap();
        // A non-compressible first chunk makes Auto decline the entire transfer;
        // the second chunk is compressible, so Always has an observable wire win.
        let mut data = Vec::with_capacity(2 * MAX_TRANSFER_DATA_SIZE);
        let mut state = 0x8d12_e3a5_6b7c_90f1_u64;
        for _ in 0..MAX_TRANSFER_DATA_SIZE {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            data.push(state as u8);
        }
        assert!(
            zstd::bulk::compress(&data, crate::engine::compression::ZSTD_FAST_LEVEL)
                .unwrap()
                .len()
                >= data.len()
        );
        data.resize(2 * MAX_TRANSFER_DATA_SIZE, b'x');
        std::fs::write(root.path().join("file"), &data).unwrap();
        let source = scanned_file(root.path()).await;
        let peer = Platform::current().os;
        for compression in [
            WireFetchCompression::None,
            WireFetchCompression::Auto,
            WireFetchCompression::Always,
        ] {
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            crate::rooted_fs::test_source::scan(&rooted).await;
            let (mut client_io, server_io) = tokio::io::duplex(4096);
            let (sr, sw) = tokio::io::split(server_io);
            let server = tokio::spawn(async move {
                let mut router =
                    FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default())
                        .unwrap();
                let incoming = router.incoming().recv().await.unwrap().unwrap();
                serve_incoming_file_fetch(rooted, incoming, &router.sender(), peer)
                    .await
                    .unwrap()
            });
            let stream_id = StreamId::new(1);
            let request = WireFileFetchRequest::new(
                crate::remote::path::encode_relative_path(source.path.as_path()).unwrap(),
                source.size,
                *source.identity.unwrap().as_bytes(),
                compression,
            );
            write_frame(
                &mut client_io,
                &Frame::new(
                    FrameKind::FileFetchRequest,
                    FrameFlags::empty(),
                    stream_id,
                    request.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            let metadata = read_frame(&mut client_io).await.unwrap();
            assert_eq!(metadata.kind(), FrameKind::FileMetadata);
            assert_eq!(
                crate::protocol::WireFileMetadata::decode(metadata.payload())
                    .unwrap()
                    .size(),
                source.size
            );
            let mut received = Vec::new();
            let mut compressed_chunks = Vec::new();
            let end = loop {
                let frame = read_frame(&mut client_io).await.unwrap();
                assert_eq!(frame.stream_id(), stream_id);
                assert!(frame.payload().len() <= MAX_FRAME_PAYLOAD);
                if frame.kind() == FrameKind::FileEnd {
                    assert_eq!(frame.flags(), FrameFlags::FINAL | FrameFlags::ACK_REQUIRED);
                    break WireFileEnd::decode(frame.payload()).unwrap();
                }
                assert_eq!(frame.kind(), FrameKind::Data);
                let decoded = DataChunk::from_frame(&frame)
                    .unwrap()
                    .decode_blocking()
                    .unwrap();
                assert!(decoded.len() <= MAX_TRANSFER_DATA_SIZE);
                let compressed = frame.flags().contains(FrameFlags::COMPRESSED);
                if compressed {
                    assert!(frame.payload().len() < decoded.len());
                } else {
                    assert_eq!(frame.payload().as_ref(), decoded.as_ref());
                }
                compressed_chunks.push(compressed);
                received.extend_from_slice(&decoded);
            };
            assert_eq!(
                compressed_chunks,
                [false, compression == WireFetchCompression::Always]
            );
            assert_eq!(received, data);
            assert_eq!(end.file_size(), source.size);
            assert_eq!(end.digest(), *blake3::hash(&data).as_bytes());
            write_frame(
                &mut client_io,
                &Frame::new(FrameKind::Ack, FrameFlags::empty(), stream_id, Bytes::new()).unwrap(),
            )
            .await
            .unwrap();
            let summary = server.await.unwrap();
            assert_eq!(summary.digest, end.digest());
            assert_eq!(summary.file_size, source.size);
        }
        assert_eq!(scanned_file(root.path()).await.identity, source.identity);
    }
}
