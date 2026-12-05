use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, SignatureBatch, SignatureBlockSize,
    StreamId, WireSignatureEnd, WireSignatureRequest, MAX_SIGNATURE_BATCH_BYTES,
    MAX_SIGNATURE_BLOCK_SIZE, MIN_SIGNATURE_BLOCK_SIZE, STRONG_SIGNATURE_LEN,
};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding, RemotePathError,
};
use crate::remote::router::{IncomingStream, RouterSender, SharedRouterError, StreamInbox};
use crate::rooted_fs::{RootedFs, RootedFsError};
use futures::{Stream, StreamExt};
use std::error::Error as StdError;
use std::io::{self, Read};
#[cfg(test)]
use std::path::Path;
use std::pin::Pin;
use tokio::sync::mpsc;

const TARGET_SIGNATURE_BLOCKS: u64 = 4096;
const PRODUCER_QUEUE_DEPTH: usize = 2;
// Large blocks must not leave a busy basis reader silent until 512 records
// accumulate. Small blocks still use full batches on ordinary local storage.
const MAX_BATCH_BASIS_BYTES: usize = 8 * 1024 * 1024;
const MAX_BATCH_AGE: std::time::Duration = std::time::Duration::from_millis(250);

pub type BoxSignatureError = Box<dyn StdError + Send + Sync + 'static>;
pub type SignatureStream =
    Pin<Box<dyn Stream<Item = std::result::Result<SignatureEvent, BoxSignatureError>> + Send>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSignature {
    pub index: u64,
    pub size: u32,
    pub weak: u32,
    pub strong: [u8; STRONG_SIGNATURE_LEN],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureSummary {
    pub file_size: u64,
    pub block_count: u64,
    /// Requested observation, validated against the held basis through exact
    /// session-owned retirements; not necessarily its current physical token.
    pub basis_identity: EntryIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureEvent {
    Block(BlockSignature),
    End(SignatureSummary),
}

#[derive(Debug, thiserror::Error)]
pub enum SignatureProducerError {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    RootedFs(#[from] RootedFsError),

    #[error("signature consumer closed while producer was still running")]
    ConsumerClosed,

    #[error("signature byte count overflow")]
    ByteCountOverflow,

    #[error("signature block count overflow")]
    BlockCountOverflow,

    #[error("opened signature basis did not provide a stable identity")]
    MissingBasisIdentity,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteSignatureError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("frame router failed: {0}")]
    Router(SharedRouterError),

    #[error(transparent)]
    Path(#[from] RemotePathError),

    #[error(transparent)]
    RootedFs(#[from] RootedFsError),

    #[error(transparent)]
    Producer(#[from] SignatureProducerError),

    #[error("signature producer task failed: {0}")]
    ProducerJoin(String),

    #[error("expected signature frame {expected:?}, got {actual:?}")]
    UnexpectedFrame {
        expected: FrameKind,
        actual: FrameKind,
    },

    #[error("signature frame arrived on stream {actual}, expected {expected}")]
    StreamMismatch { expected: u32, actual: u32 },

    #[error("signature frame {kind:?} used unsupported flags 0x{flags:02x}")]
    FrameFlags { kind: FrameKind, flags: u8 },

    #[error("SignatureEnd must use ACK_REQUIRED and no other flags, got 0x{flags:02x}")]
    SignatureEndFlags { flags: u8 },

    #[error("signature acknowledgement payload must be empty")]
    NonEmptyAck,

    #[error("signature stream {stream_id} ended before {expected:?}")]
    UnexpectedStreamEnd { stream_id: u32, expected: FrameKind },

    #[error("peer did not advertise rolling-signature support")]
    UnsupportedByPeer,

    #[error("rolling signatures require a regular-file basis entry")]
    InvalidBasis,

    #[error("rolling signatures require a scanned basis identity")]
    MissingBasisIdentity,

    #[error(
        "signature basis changed since scan (expected {expected_size} bytes, observed {actual_size} bytes)"
    )]
    BasisChanged {
        expected_size: u64,
        actual_size: u64,
    },

    #[error(
        "signature summary mismatch: received {actual_count} blocks/{actual_size} bytes, expected {expected_count} blocks/{expected_size} bytes"
    )]
    SummaryMismatch {
        expected_count: u64,
        actual_count: u64,
        expected_size: u64,
        actual_size: u64,
    },
}

impl From<SharedRouterError> for RemoteSignatureError {
    fn from(error: SharedRouterError) -> Self {
        Self::Router(error)
    }
}

pub type Result<T> = std::result::Result<T, RemoteSignatureError>;

pub fn choose_signature_block_size(file_size: u64) -> u32 {
    let ideal = file_size.div_ceil(TARGET_SIGNATURE_BLOCKS).max(1);
    let rounded = ideal.checked_next_power_of_two().unwrap_or(u64::MAX);
    let minimum = if file_size >= 8 * 1024 * 1024 {
        8 * 1024
    } else {
        MIN_SIGNATURE_BLOCK_SIZE
    };
    rounded.clamp(u64::from(minimum), u64::from(MAX_SIGNATURE_BLOCK_SIZE)) as u32
}

pub async fn request_signatures(
    sender: &RouterSender,
    path: &RelativePath,
    file_size: u64,
    expected_identity: EntryIdentity,
    peer: PlatformOs,
) -> Result<(u32, SignatureStream)> {
    ensure_compatible_path_encoding(peer)?;
    let block_size = choose_signature_block_size(file_size);
    let block_size_wire = SignatureBlockSize::new(block_size)?;
    let request = WireSignatureRequest {
        path: encode_relative_path(path.as_path())?,
        block_size: block_size_wire,
        basis_size: file_size,
        expected_identity: *expected_identity.as_bytes(),
    };
    let payload = request.encode()?;
    let inbox = sender.open_stream()?;
    inbox.expect_signatures(file_size.div_ceil(u64::from(block_size)))?;
    let stream_id = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::SignatureRequest,
            FrameFlags::empty(),
            stream_id,
            payload,
        )?)
        .await?;

    Ok((
        block_size,
        remote_signature_stream(
            inbox,
            sender.clone(),
            block_size,
            file_size,
            expected_identity,
        )?,
    ))
}

/// Serve one peer-opened destination signature request beneath a root that was
/// pinned when the session was opened. No request-time root pathname lookup
/// is performed.
pub async fn serve_incoming_signatures_rooted(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    let IncomingStream { first, mut inbox } = incoming;
    let stream_id = inbox.stream_id();
    let first_frame = first.frame();
    require_stream(first_frame, stream_id)?;
    let request = decode_signature_request(first_frame)?;
    let relative = decode_relative_path(request.path, peer)?;
    let block_size = request.block_size;
    let expected_identity = EntryIdentity::from_bytes(request.expected_identity);
    drop(first);

    let (producer_tx, producer_rx) = mpsc::channel(PRODUCER_QUEUE_DEPTH);
    let producer = tokio::task::spawn_blocking(move || {
        produce_signatures(
            rooted,
            relative,
            block_size,
            expected_identity,
            request.basis_size,
            producer_tx,
        )
    });

    let summary = send_produced_signatures(sender, stream_id, producer_rx, producer).await?;
    let end = WireSignatureEnd::new(
        summary.file_size,
        summary.block_count,
        *summary.basis_identity.as_bytes(),
    )?;
    sender
        .send(Frame::new(
            FrameKind::SignatureEnd,
            FrameFlags::ACK_REQUIRED,
            stream_id,
            end.encode()?,
        )?)
        .await?;
    receive_signature_ack(&mut inbox, stream_id).await
}

async fn send_produced_signatures(
    sender: &RouterSender,
    stream_id: StreamId,
    mut producer_rx: mpsc::Receiver<SignatureBatch>,
    producer: tokio::task::JoinHandle<
        std::result::Result<SignatureSummary, SignatureProducerError>,
    >,
) -> Result<SignatureSummary> {
    let sent: Result<()> = tokio::select! {
        biased;
        error = sender.closed() => Err(RemoteSignatureError::Router(error)),
        result = async {
            while let Some(signature) = producer_rx.recv().await {
                sender
                    .send(Frame::new(
                        FrameKind::SignatureBatch,
                        FrameFlags::empty(),
                        stream_id,
                        signature.into_payload(),
                    )?)
                    .await?;
            }
            Ok(())
        } => result,
    };
    // Closing first wakes a producer blocked behind the bounded queue. A send
    // failure must not return while that worker still owns the basis file.
    drop(producer_rx);
    let produced = producer
        .await
        .map_err(|error| RemoteSignatureError::ProducerJoin(error.to_string()))?;
    sent?;
    produced.map_err(RemoteSignatureError::Producer)
}

#[cfg(test)]
async fn serve_incoming_signatures(
    root: &Path,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    let rooted = RootedFs::open(root.to_path_buf()).await?;
    serve_incoming_signatures_rooted(rooted, incoming, sender, peer).await
}

fn produce_signatures(
    rooted: RootedFs,
    relative: RelativePath,
    block_size: SignatureBlockSize,
    expected_identity: EntryIdentity,
    expected_size: u64,
    sender: mpsc::Sender<SignatureBatch>,
) -> std::result::Result<SignatureSummary, SignatureProducerError> {
    let mut file = rooted.open_regular_blocking(&relative)?;
    let initial = file.metadata()?;
    let initial_identity =
        crate::endpoint::local_identity::metadata_identity(&initial, EntryKind::File)
            .ok_or(SignatureProducerError::MissingBasisIdentity)?;
    if initial.len() != expected_size
        || rooted.retired_destination_identity_blocking(expected_identity)? != initial_identity
        || rooted.path_identity_blocking(&relative)? != Some((EntryKind::File, initial_identity))
    {
        return Err(RootedFsError::DestinationChanged(relative.as_path().to_path_buf()).into());
    }
    let (file_size, block_count) =
        produce_reader_signatures(&mut file, block_size, expected_size, sender)?;
    let metadata = file.metadata()?;
    let final_identity =
        crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File)
            .ok_or(SignatureProducerError::MissingBasisIdentity)?;
    if rooted.retired_destination_identity_blocking(expected_identity)? != final_identity
        || rooted.path_identity_blocking(&relative)? != Some((EntryKind::File, final_identity))
        || initial.len() != file_size
        || metadata.len() != file_size
    {
        return Err(RootedFsError::DestinationChanged(relative.as_path().to_path_buf()).into());
    }
    Ok(SignatureSummary {
        file_size,
        block_count,
        basis_identity: expected_identity,
    })
}

/// Generate signatures only from a caller-owned genuine reader. The caller
/// retains observation validation and descriptor lifetime around this pass.
pub(crate) fn produce_reader_signatures(
    file: &mut std::fs::File,
    block_size: SignatureBlockSize,
    expected_size: u64,
    sender: mpsc::Sender<SignatureBatch>,
) -> std::result::Result<(u64, u64), SignatureProducerError> {
    produce_signature_batches(file, block_size, expected_size, sender, MAX_BATCH_AGE)
}

fn produce_signature_batches(
    file: &mut impl Read,
    block_size: SignatureBlockSize,
    expected_size: u64,
    sender: mpsc::Sender<SignatureBatch>,
    max_age: std::time::Duration,
) -> std::result::Result<(u64, u64), SignatureProducerError> {
    let mut file = file.take(expected_size);
    let block_size = block_size.get() as usize;
    let mut buffer = vec![0_u8; block_size];
    let mut file_size = 0_u64;
    let mut block_count = 0_u64;
    let mut batch = bytes::BytesMut::with_capacity(MAX_SIGNATURE_BATCH_BYTES);
    let mut batch_started = std::time::Instant::now();
    let mut batch_basis_bytes = 0;

    loop {
        let mut read = 0_usize;
        while read < block_size {
            match file.read(&mut buffer[read..]) {
                Ok(0) => break,
                Ok(count) => read += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if read == 0 {
            break;
        }

        let block = &buffer[..read];
        let weak = crate::engine::rolling::WeakChecksum::hash(block);
        let digest = blake3::hash(block);
        let mut strong = [0_u8; STRONG_SIGNATURE_LEN];
        strong.copy_from_slice(&digest.as_bytes()[..STRONG_SIGNATURE_LEN]);
        let size = u32::try_from(read).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "signature block size exceeds u32",
            )
        })?;
        batch.extend_from_slice(&weak.to_le_bytes());
        batch.extend_from_slice(&strong);
        batch_basis_bytes += read;
        if batch.len() == MAX_SIGNATURE_BATCH_BYTES
            || batch_basis_bytes >= MAX_BATCH_BASIS_BYTES
            || batch_started.elapsed() >= max_age
        {
            sender
                .blocking_send(SignatureBatch::decode(batch.split().freeze())?)
                .map_err(|_| SignatureProducerError::ConsumerClosed)?;
            batch_basis_bytes = 0;
            batch_started = std::time::Instant::now();
        }

        file_size = file_size
            .checked_add(u64::from(size))
            .ok_or(SignatureProducerError::ByteCountOverflow)?;
        block_count = block_count
            .checked_add(1)
            .ok_or(SignatureProducerError::BlockCountOverflow)?;

        if read < block_size {
            break;
        }
    }

    if !batch.is_empty() {
        sender
            .blocking_send(SignatureBatch::decode(batch.freeze())?)
            .map_err(|_| SignatureProducerError::ConsumerClosed)?;
    }
    Ok((file_size, block_count))
}

async fn receive_signature_ack(inbox: &mut StreamInbox, stream_id: StreamId) -> Result<()> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteSignatureError::UnexpectedStreamEnd {
            stream_id: stream_id.get(),
            expected: FrameKind::Ack,
        })?;
    let frame = routed.frame();
    require_stream(frame, stream_id)?;
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::Ack {
        return Err(RemoteSignatureError::UnexpectedFrame {
            expected: FrameKind::Ack,
            actual: frame.kind(),
        });
    }
    if !frame.payload().is_empty() {
        return Err(RemoteSignatureError::NonEmptyAck);
    }
    Ok(())
}

fn decode_signature_request(frame: &Frame) -> Result<WireSignatureRequest> {
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::SignatureRequest {
        return Err(RemoteSignatureError::UnexpectedFrame {
            expected: FrameKind::SignatureRequest,
            actual: frame.kind(),
        });
    }
    WireSignatureRequest::decode(frame.payload()).map_err(Into::into)
}

struct SignatureReceiveState {
    inbox: StreamInbox,
    sender: RouterSender,
    stream_id: StreamId,
    block_size: u32,
    expected_file_size: u64,
    expected_identity: EntryIdentity,
    next_index: u64,
    batch: bytes::Bytes,
    done: bool,
}

fn remote_signature_stream(
    inbox: StreamInbox,
    sender: RouterSender,
    block_size: u32,
    expected_file_size: u64,
    expected_identity: EntryIdentity,
) -> Result<SignatureStream> {
    let stream_id = inbox.stream_id();
    let state = SignatureReceiveState {
        inbox,
        sender,
        stream_id,
        block_size,
        expected_file_size,
        expected_identity,
        next_index: 0,
        batch: bytes::Bytes::new(),
        done: false,
    };

    let stream = futures::stream::try_unfold(state, |mut state| async move {
        if state.done {
            return Ok(None);
        }

        let count = state
            .expected_file_size
            .div_ceil(u64::from(state.block_size));
        if !state.batch.is_empty() {
            let record = state
                .batch
                .split_to(crate::protocol::SIGNATURE_RECORD_BYTES);
            let block = batch_blocks(
                record,
                state.next_index,
                state.expected_file_size,
                state.block_size,
            )?
            .next()
            .expect("one record");
            state.next_index += 1;
            return Ok(Some((SignatureEvent::Block(block), state)));
        }
        let routed =
            state
                .inbox
                .recv()
                .await?
                .ok_or(RemoteSignatureError::UnexpectedStreamEnd {
                    stream_id: state.stream_id.get(),
                    expected: FrameKind::SignatureEnd,
                })?;
        let frame = routed.frame();
        require_stream(frame, state.stream_id)?;

        let event = match frame.kind() {
            FrameKind::SignatureBatch => {
                require_empty_flags(frame)?;
                let payload = frame.payload().clone();
                let blocks = SignatureBatch::record_count(payload.len())? as u64;
                if blocks > count - state.next_index {
                    return Err(ProtocolError::InvalidMessage(
                        "signature batch exceeds remaining basis",
                    )
                    .into());
                }
                state.batch = payload;
                let record = state
                    .batch
                    .split_to(crate::protocol::SIGNATURE_RECORD_BYTES);
                let block = batch_blocks(
                    record,
                    state.next_index,
                    state.expected_file_size,
                    state.block_size,
                )?
                .next()
                .expect("one record");
                state.next_index += 1;
                SignatureEvent::Block(block)
            }
            FrameKind::SignatureEnd => {
                require_signature_end_flags(frame)?;
                let end = WireSignatureEnd::decode(frame.payload())?;
                if end.block_count() != count
                    || state.next_index != count
                    || end.file_size() != state.expected_file_size
                {
                    return Err(RemoteSignatureError::SummaryMismatch {
                        expected_count: count,
                        actual_count: end.block_count(),
                        expected_size: state.expected_file_size,
                        actual_size: end.file_size(),
                    });
                }

                let basis_identity = EntryIdentity::from_bytes(end.basis_identity());
                if end.file_size() != state.expected_file_size
                    || basis_identity != state.expected_identity
                {
                    return Err(RemoteSignatureError::BasisChanged {
                        expected_size: state.expected_file_size,
                        actual_size: end.file_size(),
                    });
                }

                state
                    .sender
                    .send(Frame::new(
                        FrameKind::Ack,
                        FrameFlags::empty(),
                        state.stream_id,
                        bytes::Bytes::new(),
                    )?)
                    .await?;
                state.done = true;
                SignatureEvent::End(SignatureSummary {
                    file_size: end.file_size(),
                    block_count: end.block_count(),
                    basis_identity,
                })
            }
            actual => {
                return Err(RemoteSignatureError::UnexpectedFrame {
                    expected: FrameKind::SignatureBatch,
                    actual,
                });
            }
        };

        Ok(Some((event, state)))
    })
    .map(|result| result.map_err(|error| Box::new(error) as BoxSignatureError));

    Ok(Box::pin(stream))
}

pub(super) fn batch_blocks(
    payload: bytes::Bytes,
    start: u64,
    basis_size: u64,
    block_size: u32,
) -> crate::protocol::Result<impl Iterator<Item = BlockSignature>> {
    let batch = SignatureBatch::decode(payload)?;
    let block_size = u64::from(block_size);
    let total = basis_size.div_ceil(block_size);
    let count = batch.records().len() as u64;
    if start > total || count > total - start {
        return Err(ProtocolError::InvalidMessage(
            "signature batch exceeds remaining basis",
        ));
    }
    Ok((0..count).map(move |offset| {
        let index = start + offset;
        let (weak, strong) = batch
            .records()
            .nth(offset as usize)
            .expect("validated batch count");
        BlockSignature {
            index,
            size: (basis_size - index * block_size).min(block_size) as u32,
            weak,
            strong,
        }
    }))
}

fn require_stream(frame: &Frame, stream_id: StreamId) -> Result<()> {
    if frame.stream_id() == stream_id {
        Ok(())
    } else {
        Err(RemoteSignatureError::StreamMismatch {
            expected: stream_id.get(),
            actual: frame.stream_id().get(),
        })
    }
}

fn require_empty_flags(frame: &Frame) -> Result<()> {
    if frame.flags().is_empty() {
        Ok(())
    } else {
        Err(RemoteSignatureError::FrameFlags {
            kind: frame.kind(),
            flags: frame.flags().bits(),
        })
    }
}

fn require_signature_end_flags(frame: &Frame) -> Result<()> {
    if frame.flags() == FrameFlags::ACK_REQUIRED {
        Ok(())
    } else {
        Err(RemoteSignatureError::SignatureEndFlags {
            flags: frame.flags().bits(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Platform;
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
    use crate::remote::{client_handshake, server_handshake};
    use std::path::PathBuf;

    fn file_identity(path: &Path) -> EntryIdentity {
        let metadata = std::fs::metadata(path).unwrap();
        crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File).unwrap()
    }

    #[tokio::test]
    async fn terminal_session_closes_signature_queue_and_joins_worker() {
        for before_first_item in [false, true] {
            let (router_io, _peer) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(router_io);
            let mut router =
                FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default())
                    .unwrap();
            let sender = router.sender();
            sender.fail(std::sync::Arc::new(
                crate::remote::router::RouterError::SessionFailed(
                    "injected transport failure".into(),
                ),
            ));

            let (producer_tx, producer_rx) = mpsc::channel(1);
            let queue_observer = producer_tx.clone();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let producer = tokio::task::spawn_blocking(move || {
                let signature =
                    SignatureBatch::decode(bytes::Bytes::from_static(&[0; 20])).unwrap();
                if before_first_item {
                    // Model a basis read that has not produced any output yet.
                    release_rx.recv().unwrap();
                }
                while producer_tx.blocking_send(signature.clone()).is_ok() {}
                if !before_first_item {
                    // Model cleanup after a backpressured producer is woken.
                    release_rx.recv().unwrap();
                }
                Err(SignatureProducerError::ConsumerClosed)
            });
            let sending = tokio::spawn(async move {
                send_produced_signatures(&sender, StreamId::new(1), producer_rx, producer).await
            });
            let closed =
                tokio::time::timeout(std::time::Duration::from_secs(10), queue_observer.closed())
                    .await;
            let returned_before_cleanup = sending.is_finished();
            // Release before asserting so a regression cannot strand the runtime.
            release_tx.send(()).unwrap();
            drop(queue_observer);
            let result = sending.await.unwrap();
            assert!(
                closed.is_ok(),
                "terminal session did not close the producer queue"
            );
            assert!(matches!(result, Err(RemoteSignatureError::Router(_))));
            assert!(
                !returned_before_cleanup,
                "handler detached its blocking worker"
            );
            router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn signature_producer_has_exact_v5_wire_size_for_full_short_and_empty_bases() {
        for (size, block_size, expected_lengths) in [
            (0, 4096, vec![]),
            (4097, 4096, vec![40]),
            (8 * 1024 * 1024, 8192, vec![10_240, 10_240]),
            (16 * 1024 * 1024 + 1, 1024 * 1024, vec![160, 160, 20]),
        ] {
            let block_size = SignatureBlockSize::new(block_size).unwrap();
            let mut file = tempfile::tempfile().unwrap();
            file.set_len(size).unwrap();
            let (sender, mut receiver) = mpsc::channel(1);
            let producer = tokio::task::spawn_blocking(move || {
                produce_signature_batches(
                    &mut file,
                    block_size,
                    size,
                    sender,
                    std::time::Duration::MAX,
                )
            });
            let mut lengths = Vec::new();
            let mut blocks = 0;
            let mut last_size = None;
            let mut wire = Vec::new();
            while let Some(batch) = receiver.recv().await {
                let payload = batch.into_payload();
                lengths.push(payload.len());
                for block in batch_blocks(payload.clone(), blocks, size, block_size.get()).unwrap()
                {
                    assert_eq!(block.index, blocks);
                    blocks += 1;
                    last_size = Some(block.size);
                }
                crate::protocol::write_frame(
                    &mut wire,
                    &Frame::new(
                        FrameKind::SignatureBatch,
                        FrameFlags::empty(),
                        StreamId::new(1),
                        payload,
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            }
            assert_eq!(lengths, expected_lengths);
            assert_eq!(
                wire.len(),
                expected_lengths.iter().sum::<usize>() + 12 * expected_lengths.len()
            );
            assert_eq!(producer.await.unwrap().unwrap(), (size, blocks));
            let expected_tail =
                (size != 0).then(|| ((size - 1) % u64::from(block_size.get()) + 1) as u32);
            assert_eq!(last_size, expected_tail);
        }
    }

    #[test]
    fn adaptive_block_size_targets_bounded_power_of_two_blocks() {
        assert_eq!(choose_signature_block_size(0), 4 * 1024);
        assert_eq!(choose_signature_block_size(8 * 1024 * 1024 - 1), 4 * 1024);
        assert_eq!(choose_signature_block_size(8 * 1024 * 1024), 8 * 1024);
        assert_eq!(choose_signature_block_size(32 * 1024 * 1024), 8 * 1024);
        assert_eq!(choose_signature_block_size(32 * 1024 * 1024 + 1), 16 * 1024);
        assert_eq!(choose_signature_block_size(100 * 1024 * 1024), 32 * 1024);
        assert_eq!(
            choose_signature_block_size(4 * 1024 * 1024 * 1024),
            1024 * 1024
        );
        assert_eq!(choose_signature_block_size(u64::MAX), 1024 * 1024);
    }

    #[tokio::test]
    async fn handshake_and_routed_signatures_stream_without_materializing() {
        let root = tempfile::TempDir::new().unwrap();
        let data = (0..10_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(root.path().join("data.bin"), &data).unwrap();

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
            serve_incoming_signatures(&opened.root, incoming, &sender, opened.client.platform.os)
                .await
                .unwrap();
        });

        let session = client_handshake(
            &mut client_reader,
            &mut client_writer,
            &crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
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
        let sender = router.sender();
        let path = RelativePath::new(PathBuf::from("data.bin")).unwrap();
        let expected_identity = file_identity(&root.path().join("data.bin"));
        let (block_size, mut signatures) = request_signatures(
            &sender,
            &path,
            data.len() as u64,
            expected_identity,
            session.server.platform.os,
        )
        .await
        .unwrap();
        assert_eq!(block_size, 4 * 1024);

        let mut blocks = Vec::new();
        let mut summary = None;
        while let Some(event) = signatures.next().await {
            match event.unwrap() {
                SignatureEvent::Block(block) => blocks.push(block),
                SignatureEvent::End(end) => summary = Some(end),
            }
        }
        server.await.unwrap();

        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks.iter().map(|block| block.size).collect::<Vec<_>>(),
            vec![4096, 4096, 1808]
        );
        assert_eq!(
            summary,
            Some(SignatureSummary {
                file_size: 10_000,
                block_count: 3,
                basis_identity: expected_identity,
            })
        );
        assert_eq!(
            blocks[0].weak,
            crate::engine::rolling::WeakChecksum::hash(&data[..4096])
        );
        let digest = blake3::hash(&data[..4096]);
        assert_eq!(blocks[0].strong, digest.as_bytes()[..STRONG_SIGNATURE_LEN]);
        assert_eq!(Platform::current().os, session.server.platform.os);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signatures_reject_same_size_basis_change_since_scan() {
        let root = tempfile::TempDir::new().unwrap();
        let path = root.path().join("data.bin");
        std::fs::write(&path, b"original").unwrap();
        let expected_identity = file_identity(&path);
        std::fs::write(&path, b"modified").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let relative = RelativePath::new("data.bin").unwrap();
        let (sender, _receiver) = mpsc::channel(1);
        let error = tokio::task::spawn_blocking(move || {
            produce_signatures(
                rooted,
                relative,
                SignatureBlockSize::new(4096).unwrap(),
                expected_identity,
                8,
                sender,
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(
            error,
            SignatureProducerError::RootedFs(RootedFsError::DestinationChanged(_))
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"modified");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signatures_bind_the_requested_owned_observation_after_retirement() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), b"old bytes").unwrap();
        std::fs::hard_link(root.path().join("a"), root.path().join("b")).unwrap();
        let scanned = file_identity(&root.path().join("b"));
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        tokio::task::spawn_blocking(move || {
            let mut staged = rooted
                .begin_staged_file_with_expectation_blocking(
                    &RelativePath::new("a").unwrap(),
                    crate::endpoint::ExpectedDestination::Unchanged(scanned),
                )
                .unwrap();
            staged.file_mut().write_all(b"new bytes").unwrap();
            staged.commit().unwrap().finalize_blocking(None).unwrap();
            let current = file_identity(&root.path().join("b"));
            assert_ne!(scanned, current);
            // A rescan in the same session requests CURRENT, not the canonical
            // ancestor. Both explicit observations bind to the same OLD bytes.
            for requested in [scanned, current] {
                let (sender, mut receiver) = mpsc::channel(1);
                let summary = produce_signatures(
                    rooted.clone(),
                    RelativePath::new("b").unwrap(),
                    SignatureBlockSize::new(4096).unwrap(),
                    requested,
                    9,
                    sender,
                )
                .unwrap();
                assert_eq!(summary.basis_identity, requested);
                assert_eq!(summary.file_size, 9);
                assert_eq!(summary.block_count, 1);
                let block = receiver.blocking_recv().unwrap();
                assert_eq!(
                    block.records().next().unwrap().1,
                    blake3::hash(b"old bytes").as_bytes()[..STRONG_SIGNATURE_LEN]
                );
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signature_basis_refuses_parent_symlink_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let relative = RelativePath::new(PathBuf::from("escape/secret")).unwrap();
        let block_size = SignatureBlockSize::new(4 * 1024).unwrap();
        let (sender, _receiver) = mpsc::channel(1);

        let error = tokio::task::spawn_blocking(move || {
            produce_signatures(
                rooted,
                relative,
                block_size,
                EntryIdentity::from_bytes([0; 32]),
                7,
                sender,
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(error, SignatureProducerError::RootedFs(_)));
    }
}
