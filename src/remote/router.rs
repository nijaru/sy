mod idle;

use self::idle::{Direction, Idle, Phase, Transport};
use crate::protocol::{
    read_frame_header, write_frame, Frame, FrameFlags, FrameHeader, FrameKind, StreamId,
    MAX_FRAME_PAYLOAD,
};
use futures::FutureExt;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

const BYTE_QUANTUM: u64 = 64 * 1024;
const COALESCE_BYTES: usize = 256 * 1024;
const READ_AHEAD_BYTES: usize = 8 * 1024;
const READ_AHEAD_STARTUP: std::time::Duration = std::time::Duration::from_millis(12);
const COMMIT_SLOT_STARTUP: std::time::Duration = std::time::Duration::from_millis(8);
const COALESCE_FRAMES: usize = 32;
const MIN_COMPLETION_FRAMES: usize = 64;
const COMPLETION_QUANTUM: u64 = 4 * 1024;
const COMPLETION_BYTES: u64 = 4 * 1024 * 1024;
const CONTROL_FRAMES: usize = 8;
const ADMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterRole {
    Client,
    Server,
}

impl RouterRole {
    const fn first_local_stream(self) -> u32 {
        match self {
            Self::Client => 1,
            Self::Server => 2,
        }
    }

    const fn local_owns(self, stream_id: StreamId) -> bool {
        !stream_id.is_control()
            && match self {
                Self::Client => !stream_id.get().is_multiple_of(2),
                Self::Server => stream_id.get().is_multiple_of(2),
            }
    }

    const fn peer_owns(self, stream_id: StreamId) -> bool {
        !stream_id.is_control() && !self.local_owns(stream_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouterConfig {
    pub max_active_streams: u32,
    pub max_inbound_frames: u32,
    pub max_inbound_bytes: u64,
    pub max_outbound_frames: u32,
    pub max_outbound_bytes: u64,
    /// Optional outbound `Data` payload pacing in bytes per second across all
    /// multiplexed streams (`--bwlimit`). Token-bucket with a one-second
    /// burst, matching the legacy limiter. Only Data incurs pacing; other
    /// frames have no additional delay but retain serialized queue order.
    pub outbound_payload_limit: Option<NonZeroU64>,
    /// Optional I/O idle deadline (`--timeout`) for reads and writes.
    /// Exhausted inbound admission also has a bounded stall deadline.
    pub idle_timeout: Option<std::time::Duration>,
}

impl RouterConfig {
    pub(super) fn signature_upload_credit(self) -> u8 {
        self.max_inbound_frames
            .clamp(1, u32::from(crate::protocol::MAX_SIGNATURE_UPLOAD_CREDIT)) as u8
    }

    pub(super) fn signature_builder_window(self) -> u8 {
        let budget = crate::engine::scheduler::ResourceBudget::default().buffered_bytes;
        let builders = (budget / super::delta_pull::SERVER_WORKING_SET) as usize;
        crate::resource::ProcessProfile::current()
            .file_window(builders)
            .min(self.max_active_streams as usize) as u8
    }

    pub fn for_process() -> Self {
        match crate::resource::ProcessProfile::current() {
            crate::resource::ProcessProfile::Normal => Self::default(),
            crate::resource::ProcessProfile::Constrained => Self {
                max_inbound_bytes: 4 * 1024 * 1024,
                max_outbound_bytes: 4 * 1024 * 1024,
                ..Self::default()
            },
        }
    }
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            max_active_streams: 256,
            max_inbound_frames: 128,
            max_inbound_bytes: 16 * 1024 * 1024,
            max_outbound_frames: 128,
            max_outbound_bytes: 16 * 1024 * 1024,
            outbound_payload_limit: None,
            idle_timeout: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RouterError {
    #[error("active stream budget must be greater than zero")]
    ZeroStreamBudget,

    #[error("no progress within the configured I/O timeout (--timeout); aborting session")]
    IdleTimeoutExceeded,

    #[error("{direction} frame budget must be greater than zero")]
    ZeroFrameBudget { direction: &'static str },

    #[error(
        "{direction} byte budget must be at least one maximum protocol frame ({minimum} bytes), got {budget}"
    )]
    ByteBudgetTooSmall {
        direction: &'static str,
        budget: u64,
        minimum: u64,
    },

    #[error(
        "{direction} byte budget is too large to represent: {bytes} bytes with {quantum}-byte permits"
    )]
    ByteBudgetTooLarge {
        direction: &'static str,
        bytes: u64,
        quantum: u64,
    },

    #[error("frame router state lock was poisoned")]
    StatePoisoned,

    #[error("frame router is shutting down")]
    ShuttingDown,

    #[error("transport reached EOF")]
    TransportEof,

    #[error("peer terminated the session with a control Error")]
    PeerError,

    #[error("unexpected control frame: {0:?}")]
    UnexpectedControl(FrameKind),

    #[error("session failed: {0}")]
    SessionFailed(String),

    #[error("transport task failed: {0}")]
    TaskFailed(String),

    #[error("transport reader failed ({reader}); transport writer failed ({writer})")]
    TransportFailures {
        reader: SharedRouterError,
        writer: SharedRouterError,
    },

    #[error("transport {0} actor stopped before session termination")]
    ActorStopped(&'static str),

    #[error("local stream id space exhausted")]
    StreamIdExhausted,

    #[error("stream {0} is already registered")]
    StreamAlreadyRegistered(u32),

    #[error("active stream limit reached ({0})")]
    TooManyStreams(u32),

    #[error("stream {0} was closed while the peer was still sending frames")]
    StreamClosed(u32),

    #[error("peer cannot open stream {stream_id} on a {role:?} router")]
    InvalidPeerStreamId { role: RouterRole, stream_id: u32 },

    #[error("peer attempted to open stream {stream_id} with non-opening frame {kind:?}")]
    InvalidStreamOpen { stream_id: u32, kind: FrameKind },

    #[error("incoming stream acceptor is closed")]
    IncomingClosed,

    #[error("frame router {0} capacity was exhausted")]
    CapacityExhausted(&'static str),

    #[error("frame router writer is closed")]
    WriterClosed,

    #[error("frame router {direction} budget semaphore was closed")]
    BudgetClosed { direction: &'static str },

    #[error(transparent)]
    Protocol(#[from] crate::protocol::ProtocolError),
}

pub type SharedRouterError = Arc<RouterError>;

/// EOF stops admission and drains admitted output; already received stream
/// responses remain readable. Failure discards work and can supersede EOF;
/// the first failure remains authoritative.
#[derive(Clone)]
enum Terminal {
    Eof,
    Failed(SharedRouterError),
}

impl Terminal {
    fn error(&self) -> SharedRouterError {
        match self {
            Self::Eof => Arc::new(RouterError::TransportEof),
            Self::Failed(error) => Arc::clone(error),
        }
    }
}

struct OutboundFrame {
    frame: Frame,
    written: Option<oneshot::Sender<()>>,
    _frame_permit: OwnedSemaphorePermit,
    _byte_permit: Option<OwnedSemaphorePermit>,
}

/// A received frame that retains its global router capacity until dropped.
///
/// Keeping the permits attached to the frame means queue memory remains bounded
/// even though individual stream inboxes use unbounded channels internally.
pub struct RoutedFrame {
    frame: Frame,
    _frame_permit: Option<OwnedSemaphorePermit>,
    _byte_permit: Option<OwnedSemaphorePermit>,
    // Drop after releasing the permits: admission can now move forward.
    _released: ReleasedCapacity,
}

struct ReleasedCapacity(Option<Arc<Idle>>);

impl Drop for ReleasedCapacity {
    fn drop(&mut self) {
        if let Some(idle) = &self.0 {
            idle.progress(Direction::Inbound);
        }
    }
}

impl RoutedFrame {
    pub const fn frame(&self) -> &Frame {
        &self.frame
    }

    pub(super) fn release_capacity(&mut self) {
        self._frame_permit.take();
        self._byte_permit.take();
        drop(std::mem::replace(
            &mut self._released,
            ReleasedCapacity(None),
        ));
    }

    pub(super) fn pacing(&self, until: tokio::time::Instant) -> Option<idle::Pacing> {
        self._released
            .0
            .as_ref()
            .map(|idle| idle.pace(Direction::Inbound, until))
    }
}

impl fmt::Debug for RoutedFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.frame.fmt(formatter)
    }
}

enum StreamRoute {
    Deliver {
        sender: mpsc::UnboundedSender<RoutedFrame>,
        signature_remaining: Option<u64>,
        source_scan: bool,
        inbound_complete: bool,
    },
    // The local owner failed before its fetch footer. Bytes already sent by
    // the peer can cross Cancel on the pipe while the session shuts down.
    AbandonedFetch,
    DiscardRefused(RefusedStream),
}

struct Capacity {
    frames: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    quantum: u64,
}

#[derive(Clone, Copy)]
pub(super) enum RefusedStream {
    Group,
    Push,
}

impl RefusedStream {
    fn ends_at(self, kind: FrameKind, flags: FrameFlags) -> bool {
        kind == FrameKind::Cancel
            || match self {
                Self::Group => {
                    kind == FrameKind::GroupMembersEnd || flags.contains(FrameFlags::FINAL)
                }
                // FileEnd closes the bytes. An optimistic sender can already
                // have its publication control in flight on the same stream.
                Self::Push => matches!(
                    kind,
                    FrameKind::FilePublish | FrameKind::FileAbort | FrameKind::FileGroup
                ),
            }
    }
}

fn signature_credit_byte_units() -> u32 {
    (crate::protocol::MAX_SIGNATURE_BATCH_BYTES as u64).div_ceil(COMPLETION_QUANTUM) as u32
}

type FramePermits = (OwnedSemaphorePermit, Option<OwnedSemaphorePermit>);

impl Capacity {
    fn new(frames: usize, bytes: u32, quantum: u64) -> Self {
        Self {
            frames: Arc::new(Semaphore::new(frames)),
            bytes: Arc::new(Semaphore::new(bytes as usize)),
            quantum,
        }
    }

    fn completion(config: RouterConfig, reserved_signatures: usize) -> Self {
        Self::new(
            (config.max_active_streams as usize).max(MIN_COMPLETION_FRAMES) - reserved_signatures,
            (COMPLETION_BYTES / COMPLETION_QUANTUM) as u32
                - reserved_signatures as u32 * signature_credit_byte_units(),
            COMPLETION_QUANTUM,
        )
    }

    fn units(&self, payload_len: usize) -> u32 {
        // Headers cap payloads at 1 MiB.
        (payload_len as u64).div_ceil(self.quantum) as u32
    }

    fn try_acquire(&self, payload_len: usize) -> Option<FramePermits> {
        let frame = Arc::clone(&self.frames).try_acquire_owned().ok()?;
        let units = self.units(payload_len);
        let bytes = if units == 0 {
            None
        } else {
            Some(Arc::clone(&self.bytes).try_acquire_many_owned(units).ok()?)
        };
        Some((frame, bytes))
    }

    async fn acquire(
        &self,
        payload_len: usize,
        direction: &'static str,
    ) -> Result<FramePermits, RouterError> {
        let closed = |_| RouterError::BudgetClosed { direction };
        let frame = Arc::clone(&self.frames)
            .acquire_owned()
            .await
            .map_err(closed)?;
        let units = self.units(payload_len);
        let bytes = if units == 0 {
            None
        } else {
            Some(
                Arc::clone(&self.bytes)
                    .acquire_many_owned(units)
                    .await
                    .map_err(closed)?,
            )
        };
        Ok((frame, bytes))
    }

    fn close(&self) {
        self.frames.close();
        self.bytes.close();
    }
}

const NATIVE_PREFLIGHT_READS: usize = 16;

struct RouterInner {
    // This lock serializes registry/admission changes with terminal publication.
    streams: Mutex<HashMap<StreamId, StreamRoute>>,
    terminal: watch::Sender<Option<Terminal>>,
    closing: watch::Sender<bool>,
    publication: Arc<crate::endpoint::publication::PublicationAdmission>,
    incoming_tx: mpsc::UnboundedSender<IncomingStream>,
    inbound: Capacity,
    inbound_completion: Capacity,
    signature_inbound: Capacity,
    signature_credit_limit: u8,
    signature_outbound: Semaphore,
    signature_batches_in_flight: AtomicU32,
    signature_builders: Arc<Semaphore>,
    preflight_reads: Semaphore,
    signature_builder_window: u8,
    outbound: Capacity,
    outbound_completion: Capacity,
    control: Capacity,
    scratch: Arc<super::scratch::ScratchQuota>,
    idle: Arc<Idle>,
    short_push_turn: AtomicBool,
    config: RouterConfig,
    role: RouterRole,
    next_stream_id: AtomicU32,
}

impl RouterInner {
    // Update under the stream registry lock so the read clock sees stream
    // admission, retirement, and the start of the EOF wait in order.
    fn update_boundary_expectation(&self, streams: &HashMap<StreamId, StreamRoute>) {
        if self.config.idle_timeout.is_some() {
            self.idle
                .expect_boundary_read(!streams.is_empty() || *self.closing.borrow());
        }
    }
}

#[derive(Clone)]
pub struct RouterSender {
    inner: Arc<RouterInner>,
    outbound_tx: mpsc::UnboundedSender<OutboundFrame>,
    control_tx: mpsc::UnboundedSender<OutboundFrame>,
}

impl RouterSender {
    pub(super) fn has_idle_timeout(&self) -> bool {
        self.inner.config.idle_timeout.is_some()
    }

    /// Receiver observation only; this neither changes the wire nor grants custody.
    pub(super) fn short_push_turn(&self) -> bool {
        self.inner.short_push_turn.load(Ordering::Relaxed)
    }

    #[cfg(feature = "ssh")]
    pub(super) fn has_wide_stream_budget(&self) -> bool {
        // Leave room for streams whose final acknowledgements are still in flight.
        self.inner.config.max_active_streams >= 2 * super::WIDE_PULL_FILES
    }

    /// Release the opener before waiting, and the native slot before
    /// sending a result or waiting for its ACK. Neither consumes the other.
    pub(crate) async fn reserve_preflight_read(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.inner
            .preflight_reads
            .acquire()
            .await
            .expect("preflight read slots are never closed")
    }

    pub(super) fn preflight_window(&self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::new(self.inner.config.max_active_streams.min(16) as usize)
            .expect("validated nonzero stream budget")
    }

    /// Allocate and register a locally initiated non-zero stream.
    ///
    /// The wire assigns odd IDs to clients and even IDs to servers. v5.0 only
    /// admits client request openers. Registration precedes the opening frame
    /// so a fast peer response cannot race ahead of the inbox.
    #[allow(deprecated)]
    pub fn open_stream(&self) -> Result<StreamInbox, SharedRouterError> {
        let raw = self
            .inner
            .next_stream_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                if current == 0 {
                    None
                } else {
                    Some(current.checked_add(2).unwrap_or(0))
                }
            })
            .map_err(|_| Arc::new(RouterError::StreamIdExhausted))?;
        register_stream(&self.inner, StreamId::new(raw))
    }

    pub(super) async fn reserve_signature_builder(
        &self,
    ) -> Result<OwnedSemaphorePermit, SharedRouterError> {
        if self.inner.signature_builder_window == 0 || self.inner.role != RouterRole::Client {
            return Err(Arc::new(RouterError::SessionFailed(
                "PULL signature upload was not negotiated".into(),
            )));
        }
        let mut terminal = self.inner.terminal.subscribe();
        tokio::select! {
            biased;
            state = terminated(&mut terminal) => Err(state.error()),
            permit = Arc::clone(&self.inner.signature_builders).acquire_owned() => {
                permit.map_err(|_| Arc::new(RouterError::ShuttingDown))
            }
        }
    }

    pub(super) async fn send_signature_batch(
        &self,
        stream: StreamId,
        batch: crate::protocol::SignatureBatch,
    ) -> Result<(), SharedRouterError> {
        self.check_active()?;
        if self.inner.signature_credit_limit == 0 || self.inner.role != RouterRole::Client {
            return Err(Arc::new(RouterError::SessionFailed(
                "PULL signature upload was not negotiated".into(),
            )));
        }
        let mut terminal = self.inner.terminal.subscribe();
        let credit = tokio::select! {
            biased;
            state = terminated(&mut terminal) => return Err(state.error()),
            permit = self.inner.signature_outbound.acquire() => permit.map_err(|_| Arc::new(RouterError::ShuttingDown))?,
        };
        let frame = Frame::new(
            FrameKind::SignatureBatch,
            FrameFlags::empty(),
            stream,
            batch.into_payload(),
        )
        .map_err(RouterError::from)
        .map_err(Arc::new)?;
        // Commit the charge together with enqueue. Waiting for ordinary
        // writer capacity can be cancelled without leaking a credit.
        let (frames, bytes) = tokio::select! {
            biased;
            state = terminated(&mut terminal) => return Err(state.error()),
            permits = self.inner.outbound.acquire(frame.payload().len(), "outbound") => permits.map_err(Arc::new)?,
        };
        let queued = OutboundFrame {
            frame,
            written: None,
            _frame_permit: frames,
            _byte_permit: bytes,
        };
        self.inner
            .signature_batches_in_flight
            .fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.enqueue(&self.outbound_tx, queued) {
            // A closed writer can no longer complete any upload.
            self.fail(Arc::clone(&error));
            return Err(error);
        }
        credit.forget();
        Ok(())
    }

    pub(super) async fn return_signature_credit(&self) -> Result<(), SharedRouterError> {
        self.send(
            Frame::control(FrameKind::SignatureCredit, bytes::Bytes::new())
                .map_err(RouterError::from)
                .map_err(Arc::new)?,
        )
        .await
    }

    /// Queue a frame for the single serialized transport writer.
    ///
    /// Frame-count and byte permits are acquired before enqueueing and remain
    /// held until the writer finishes the frame, providing backpressure without
    /// a second hidden buffering policy. Operation results wait for the writer
    /// to flush them so a success or failure isn't lost when the router closes.
    pub async fn send(&self, frame: Frame) -> Result<(), SharedRouterError> {
        let mut terminal = self.inner.terminal.subscribe();
        self.check_active()?;
        let (capacity, queue) = if frame.stream_id().is_control() {
            (&self.inner.control, &self.control_tx)
        } else if uses_completion_reserve(frame.kind(), frame.payload().len()) {
            (&self.inner.outbound_completion, &self.outbound_tx)
        } else {
            (&self.inner.outbound, &self.outbound_tx)
        };
        let (frame_permit, byte_permit) = tokio::select! {
            biased;
            state = terminated(&mut terminal) => return Err(state.error()),
            capacity = capacity.acquire(frame.payload().len(), "outbound") => capacity.map_err(Arc::new)?,
        };
        let (written, completion) = if matches!(
            frame.kind(),
            FrameKind::Ack
                | FrameKind::PublishPageResult
                | FrameKind::GroupResult
                | FrameKind::FileAborted
                | FrameKind::Error
        ) {
            let (written, completion) = oneshot::channel();
            (Some(written), Some(completion))
        } else {
            (None, None)
        };
        let queued = OutboundFrame {
            frame,
            written,
            _frame_permit: frame_permit,
            _byte_permit: byte_permit,
        };
        self.enqueue(queue, queued)?;
        if let Some(completion) = completion {
            tokio::select! {
                biased;
                // EOF is a read half-close, not evidence that an admitted Ack
                // failed. The peer can read it before our async flush completes.
                // Wait for the writer's actual result; failures still interrupt.
                completed = completion => completed.map_err(|_| {
                    self.check_active().err().unwrap_or_else(|| Arc::new(RouterError::WriterClosed))
                })?,
                error = failed(&mut terminal) => return Err(error),
            }
        }
        Ok(())
    }

    fn enqueue(
        &self,
        queue: &mpsc::UnboundedSender<OutboundFrame>,
        queued: OutboundFrame,
    ) -> Result<(), SharedRouterError> {
        let _streams = self
            .inner
            .streams
            .lock()
            .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
        self.check_active()?;
        queue
            .send(queued)
            .map_err(|_| Arc::new(RouterError::WriterClosed))
    }

    /// Send the v5.0 stream error before the caller tears down the session.
    pub(super) async fn flush_stream_error(&self, stream: StreamId, detail: &str) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.send_stream_error(stream, FrameFlags::FINAL, detail),
        )
        .await;
    }

    pub(super) async fn send_stream_error(
        &self,
        stream: StreamId,
        flags: FrameFlags,
        detail: &str,
    ) -> Result<(), SharedRouterError> {
        let detail: String = detail
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .scan(0, |len, ch| {
                *len += ch.len_utf8();
                (*len <= MAX_STREAM_ERROR_BYTES).then_some(ch)
            })
            .collect();
        let frame =
            Frame::new(FrameKind::Error, flags, stream, detail).expect("bounded stream error");
        self.send(frame).await
    }

    fn pong(&self, payload: bytes::Bytes) -> Result<(), SharedRouterError> {
        let (frame, bytes) = self
            .inner
            .control
            .try_acquire(payload.len())
            .ok_or_else(|| Arc::new(RouterError::CapacityExhausted("Pong response")))?;
        self.enqueue(
            &self.control_tx,
            OutboundFrame {
                frame: Frame::control(FrameKind::Pong, payload)
                    .map_err(RouterError::from)
                    .map_err(Arc::new)?,
                written: None,
                _frame_permit: frame,
                _byte_permit: bytes,
            },
        )
    }

    #[cfg(test)]
    pub(super) fn hold_outbound_completion(&self) -> OwnedSemaphorePermit {
        let frames = &self.inner.outbound_completion.frames;
        Arc::clone(frames)
            .try_acquire_many_owned(frames.available_permits() as u32)
            .unwrap()
    }

    pub(crate) fn check_active(&self) -> Result<(), SharedRouterError> {
        match self.inner.terminal.borrow().as_ref() {
            Some(state) => Err(state.error()),
            None if *self.inner.closing.borrow() => Err(Arc::new(RouterError::ShuttingDown)),
            None => Ok(()),
        }
    }

    /// Wake producers even if traversal/read work has not yielded its first item.
    pub(crate) async fn closed(&self) -> SharedRouterError {
        let mut terminal = self.inner.terminal.subscribe();
        terminated(&mut terminal).await.error()
    }

    pub(super) fn reserve_scratch(&self) -> super::scratch::ScratchReservation {
        self.inner.scratch.reserve()
    }

    pub(crate) fn publication_admission(
        &self,
    ) -> Arc<crate::endpoint::publication::PublicationAdmission> {
        Arc::clone(&self.inner.publication)
    }

    pub(crate) fn fail(&self, error: SharedRouterError) {
        publish_terminal(&self.inner, Terminal::Failed(error));
    }
}

/// Inbox for one protocol stream.
pub struct StreamInbox {
    stream_id: StreamId,
    receiver: mpsc::UnboundedReceiver<RoutedFrame>,
    terminal: watch::Receiver<Option<Terminal>>,
    inner: Weak<RouterInner>,
    admission: Option<OwnedSemaphorePermit>,
}

impl StreamInbox {
    pub const fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    pub(super) fn expect_signatures(&self, blocks: u64) -> Result<(), SharedRouterError> {
        self.configure_response(|remaining, _| *remaining = Some(blocks))
    }

    pub(super) fn expect_source_scan(&self) -> Result<(), SharedRouterError> {
        self.configure_response(|_, source_scan| *source_scan = true)
    }

    fn configure_response(
        &self,
        configure: impl FnOnce(&mut Option<u64>, &mut bool),
    ) -> Result<(), SharedRouterError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| Arc::new(RouterError::ShuttingDown))?;
        let mut routes = inner
            .streams
            .lock()
            .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
        let Some(StreamRoute::Deliver {
            signature_remaining,
            source_scan,
            ..
        }) = routes.get_mut(&self.stream_id)
        else {
            return Err(Arc::new(RouterError::StreamClosed(self.stream_id.get())));
        };
        configure(signature_remaining, source_scan);
        Ok(())
    }

    pub(super) fn set_admission(&mut self, permit: OwnedSemaphorePermit) {
        self.admission = Some(permit);
    }

    pub(super) fn retire_admission(&mut self) {
        self.admission.take();
    }

    pub(super) fn discard_refused(mut self, kind: RefusedStream) {
        if let Some(inner) = self.inner.upgrade() {
            debug_assert!(inner.role.peer_owns(self.stream_id));
            if let Ok(mut streams) = inner.streams.lock() {
                let mut ended = false;
                while let Ok(routed) = self.receiver.try_recv() {
                    ended |= kind.ends_at(routed.frame.kind(), routed.frame.flags());
                }
                if let Some(route) = streams.get_mut(&self.stream_id) {
                    if ended {
                        streams.remove(&self.stream_id);
                        inner.update_boundary_expectation(&streams);
                    } else {
                        *route = StreamRoute::DiscardRefused(kind);
                    }
                }
            }
        }
    }

    pub(crate) fn abandon_fetch(self) {
        if let Some(inner) = self.inner.upgrade() {
            debug_assert!(inner.role.local_owns(self.stream_id));
            if let Ok(mut streams) = inner.streams.lock() {
                if let Some(route) = streams.get_mut(&self.stream_id) {
                    *route = StreamRoute::AbandonedFetch;
                }
            }
        }
        // Drop queued frames (and permits) with the receiver. Retain only the
        // bounded registry slot, until terminal transport cleanup removes it.
    }

    pub(crate) async fn wait_closed(&self) -> SharedRouterError {
        terminated(&mut self.terminal.clone()).await.error()
    }

    fn take_error_frame(&mut self) -> Option<RoutedFrame> {
        while let Ok(frame) = self.receiver.try_recv() {
            if is_error_detail(frame.frame()) {
                return Some(frame);
            }
        }
        None
    }

    pub(super) fn take_peer_error(&mut self) -> Option<String> {
        self.take_error_frame()
            .and_then(|frame| stream_error(frame.frame()))
    }

    pub async fn recv(&mut self) -> Result<Option<RoutedFrame>, SharedRouterError> {
        tokio::select! {
            biased;
            state = terminated(&mut self.terminal) => {
                self.receiver.close();
                match state {
                    Terminal::Failed(error) => {
                        self.take_error_frame().map_or(Err(error), |frame| Ok(Some(frame)))
                    }
                    // A peer may exit immediately after flushing its final Ack.
                    // Retain those already received responses, but never admit
                    // more requests through IncomingStreams after EOF.
                    Terminal::Eof => Ok(self.receiver.recv().await),
                }
            }
            frame = self.receiver.recv() => Ok(frame),
        }
    }
}

const MAX_STREAM_ERROR_BYTES: usize = 2048;

fn is_error_detail(frame: &Frame) -> bool {
    frame.kind() == FrameKind::Error && frame.payload().len() <= MAX_STREAM_ERROR_BYTES
}

pub(super) fn error_detail(frame: &Frame) -> Option<String> {
    is_error_detail(frame).then(|| String::from_utf8_lossy(frame.payload()).into_owned())
}

pub(super) fn stream_error(frame: &Frame) -> Option<String> {
    (frame.flags() == FrameFlags::FINAL)
        .then(|| error_detail(frame))
        .flatten()
}

impl Drop for StreamInbox {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if let Ok(mut streams) = inner.streams.lock() {
            if matches!(
                streams.get(&self.stream_id),
                Some(StreamRoute::Deliver { .. })
            ) {
                streams.remove(&self.stream_id);
                inner.update_boundary_expectation(&streams);
            }
        };
    }
}

/// First frame and inbox for a stream initiated by the peer.
pub struct IncomingStream {
    pub first: RoutedFrame,
    pub inbox: StreamInbox,
}

impl IncomingStream {
    pub const fn stream_id(&self) -> StreamId {
        self.inbox.stream_id()
    }
}

pub struct IncomingStreams {
    receiver: mpsc::UnboundedReceiver<IncomingStream>,
    terminal: watch::Receiver<Option<Terminal>>,
}

impl IncomingStreams {
    #[cfg(test)]
    pub(super) fn has_queued_request(&self) -> bool {
        !self.receiver.is_empty()
    }

    pub async fn recv(&mut self) -> Result<Option<IncomingStream>, SharedRouterError> {
        tokio::select! {
            biased;
            state = terminated(&mut self.terminal) => {
                self.receiver.close();
                while self.receiver.try_recv().is_ok() {}
                match state {
                    Terminal::Eof => Ok(None),
                    Terminal::Failed(error) => Err(error),
                }
            }
            incoming = self.receiver.recv() => Ok(incoming),
        }
    }
}

// Also terminate on actor panic/abort, including before its first poll.
// Ordinary exits publish terminal state or disarm after a graceful half-close;
// this last-resort failure cannot overwrite an authoritative failure.
struct ActorLifetime {
    inner: Arc<RouterInner>,
    direction: &'static str,
    completed: bool,
}

impl Drop for ActorLifetime {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        publish_terminal(
            &self.inner,
            Terminal::Failed(Arc::new(RouterError::ActorStopped(self.direction))),
        );
    }
}

pub struct RouterTasks {
    inner: Arc<RouterInner>,
    reader: JoinHandle<Result<(), SharedRouterError>>,
    writer: JoinHandle<Result<(), SharedRouterError>>,
    reader_result: Option<Result<(), SharedRouterError>>,
    writer_result: Option<Result<(), SharedRouterError>>,
}

impl RouterTasks {
    pub fn abort(&self) {
        publish_terminal(
            &self.inner,
            Terminal::Failed(Arc::new(RouterError::ShuttingDown)),
        );
        self.reader.abort();
        self.writer.abort();
    }

    async fn finish(&mut self) -> Result<(), SharedRouterError> {
        // Store each join result before yielding again. A completion deadline
        // may cancel this wait, then ordinary-error cleanup resumes it; never
        // poll a JoinHandle again after consuming its result.
        async fn join(
            task: &mut JoinHandle<Result<(), SharedRouterError>>,
            result: &mut Option<Result<(), SharedRouterError>>,
        ) -> Result<(), SharedRouterError> {
            if let Some(result) = result {
                return result.clone();
            }
            let joined = match task.await {
                Ok(result) => result,
                Err(error) => Err(Arc::new(RouterError::TaskFailed(error.to_string()))),
            };
            *result = Some(joined.clone());
            joined
        }
        let (reader, writer) = tokio::join!(
            join(&mut self.reader, &mut self.reader_result),
            join(&mut self.writer, &mut self.writer_result),
        );
        match (reader, writer) {
            (Err(reader), Err(writer)) if !Arc::ptr_eq(&reader, &writer) => {
                Err(Arc::new(RouterError::TransportFailures { reader, writer }))
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }
}

impl Drop for RouterTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Owns the central reader/writer actors for one already-negotiated transport.
/// Control traffic is handled by the reader, never left in an unconsumed inbox.
pub struct FrameRouter {
    sender: RouterSender,
    incoming: IncomingStreams,
    tasks: RouterTasks,
}

impl FrameRouter {
    pub fn start<R, W>(
        reader: R,
        writer: W,
        role: RouterRole,
        config: RouterConfig,
    ) -> Result<Self, RouterError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::start_with_signature_credit(
            reader,
            writer,
            role,
            config,
            config.signature_upload_credit(),
            config.signature_builder_window(),
            None,
        )
    }

    pub(super) fn start_with_signature_credit<R, W>(
        reader: R,
        writer: W,
        role: RouterRole,
        config: RouterConfig,
        signature_credit: u8,
        signature_builder_window: u8,
        push_ready_at: Option<std::time::Instant>,
    ) -> Result<Self, RouterError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let inbound_byte_units = validate_config(config)?;
        let server_credit = if role == RouterRole::Server {
            usize::from(signature_credit)
        } else {
            0
        };
        let outbound_byte_units = byte_units(config.max_outbound_bytes, "outbound")?;
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let (closing, closing_rx) = watch::channel(false);
        let inner = Arc::new(RouterInner {
            streams: Mutex::new(HashMap::new()),
            terminal: terminal_tx,
            closing,
            publication: Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
            incoming_tx,
            inbound: Capacity::new(
                config.max_inbound_frames as usize,
                inbound_byte_units,
                BYTE_QUANTUM,
            ),
            // Carve full batch slots out of the existing secondary inbound
            // budget. Even a one-frame bulk budget stays available to openers.
            inbound_completion: Capacity::completion(config, server_credit),
            signature_inbound: Capacity::new(
                server_credit,
                server_credit as u32 * signature_credit_byte_units(),
                COMPLETION_QUANTUM,
            ),
            signature_credit_limit: signature_credit,
            signature_batches_in_flight: AtomicU32::new(0),
            signature_builder_window,
            signature_builders: Arc::new(Semaphore::new(usize::from(signature_builder_window))),
            preflight_reads: Semaphore::new(NATIVE_PREFLIGHT_READS),
            signature_outbound: Semaphore::new(usize::from(signature_credit) - server_credit),
            outbound: Capacity::new(
                config.max_outbound_frames as usize,
                outbound_byte_units,
                BYTE_QUANTUM,
            ),
            outbound_completion: Capacity::completion(config, 0),
            control: Capacity::new(
                CONTROL_FRAMES,
                CONTROL_FRAMES as u32 * (MAX_FRAME_PAYLOAD as u64 / BYTE_QUANTUM) as u32,
                BYTE_QUANTUM,
            ),
            scratch: Arc::default(),
            idle: Idle::new(config.idle_timeout.unwrap_or(ADMISSION_TIMEOUT)),
            short_push_turn: AtomicBool::new(false),
            config,
            role,
            next_stream_id: AtomicU32::new(role.first_local_stream()),
        });
        let sender = RouterSender {
            inner: Arc::clone(&inner),
            outbound_tx,
            control_tx,
        };
        let reader_sender = sender.clone();
        let reader_terminal = terminal_rx.clone();
        let reader_lifetime = ActorLifetime {
            inner: Arc::clone(&inner),
            direction: "reader",
            completed: false,
        };
        let reader_task = tokio::spawn(async move {
            let mut lifetime = reader_lifetime;
            let result = reader_loop(reader, &reader_sender, reader_terminal, push_ready_at).await;
            if let Err(error) = &result {
                reader_sender.fail(Arc::clone(error));
            }
            lifetime.completed = true;
            result
        });
        let writer_inner = Arc::clone(&inner);
        let writer_terminal = terminal_rx.clone();
        let writer_lifetime = ActorLifetime {
            inner: Arc::clone(&inner),
            direction: "writer",
            completed: false,
        };
        let writer_task = tokio::spawn(async move {
            let mut lifetime = writer_lifetime;
            let result = writer_loop(
                writer,
                WriterQueues {
                    ordered: outbound_rx,
                    control: control_rx,
                },
                &writer_inner,
                writer_terminal,
                closing_rx,
                config.outbound_payload_limit,
            )
            .await;
            if let Err(error) = &result {
                publish_terminal(&writer_inner, Terminal::Failed(Arc::clone(error)));
            }
            // Half-close is an ordinary writer exit, not session termination:
            // the reader must still observe peer EOF/errors after the last Ack.
            lifetime.completed = true;
            result
        });
        Ok(Self {
            sender,
            incoming: IncomingStreams {
                receiver: incoming_rx,
                terminal: terminal_rx,
            },
            tasks: RouterTasks {
                inner,
                reader: reader_task,
                writer: writer_task,
                reader_result: None,
                writer_result: None,
            },
        })
    }

    pub fn sender(&self) -> RouterSender {
        self.sender.clone()
    }

    pub fn incoming(&mut self) -> &mut IncomingStreams {
        &mut self.incoming
    }

    pub fn tasks(&self) -> &RouterTasks {
        &self.tasks
    }

    /// Reject new local work, drain queued output, half-close the transport, then
    /// join both actors after peer EOF. The SSH owner bounds this wait.
    pub(crate) async fn finish(&mut self) -> Result<(), SharedRouterError> {
        {
            let inner = &self.sender.inner;
            let streams = inner
                .streams
                .lock()
                .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
            inner.publication.close();
            inner.closing.send_replace(true);
            inner.update_boundary_expectation(&streams);
        }
        self.tasks.finish().await?;
        match self.sender.inner.terminal.borrow().as_ref() {
            Some(Terminal::Failed(error)) => Err(Arc::clone(error)),
            _ => Ok(()),
        }
    }

    /// Stop transport I/O and await its actors. Admitted handlers are owned
    /// and drained by the server, not by the router.
    pub(crate) async fn shutdown(&mut self) -> Result<(), SharedRouterError> {
        self.sender.fail(Arc::new(RouterError::ShuttingDown));
        self.tasks.finish().await
    }
}

async fn terminated(terminal: &mut watch::Receiver<Option<Terminal>>) -> Terminal {
    loop {
        if let Some(state) = terminal.borrow_and_update().clone() {
            return state;
        }
        if terminal.changed().await.is_err() {
            return Terminal::Failed(Arc::new(RouterError::ShuttingDown));
        }
    }
}

/// Clean EOF does not cancel admitted writes. A transport/protocol failure does.
async fn failed(terminal: &mut watch::Receiver<Option<Terminal>>) -> SharedRouterError {
    loop {
        if let Some(Terminal::Failed(error)) = terminal.borrow_and_update().as_ref() {
            return Arc::clone(error);
        }
        if terminal.changed().await.is_err() {
            return Arc::new(RouterError::ShuttingDown);
        }
    }
}

// Read-ahead can change scheduling pressure during discovery. Switch once,
// for fast sessions, when validated PUSH file traffic actually starts. The
// buffer is always empty until then, so bypassing it never skips any bytes.
struct InboundReader<R> {
    io: tokio::io::BufReader<R>,
    file_traffic: bool,
}

impl<R: AsyncRead + Unpin> AsyncRead for InboundReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let reader = self.get_mut();
        if reader.file_traffic {
            std::pin::Pin::new(&mut reader.io).poll_read(cx, buf)
        } else {
            std::pin::Pin::new(reader.io.get_mut()).poll_read(cx, buf)
        }
    }
}

fn short_namespace_turn(
    elapsed: Option<std::time::Duration>,
    first: Option<FrameKind>,
    ceiling: std::time::Duration,
) -> bool {
    elapsed.is_some_and(|elapsed| elapsed < ceiling) && first == Some(FrameKind::NamespaceRequest)
}

fn read_ahead_capacity(elapsed: Option<std::time::Duration>, first: Option<FrameKind>) -> usize {
    if short_namespace_turn(elapsed, first, READ_AHEAD_STARTUP) {
        READ_AHEAD_BYTES
    } else {
        // Tokio bypasses the buffer for all nonempty reads at this size.
        1
    }
}

async fn reader_loop<R>(
    reader: R,
    sender: &RouterSender,
    mut terminal: watch::Receiver<Option<Terminal>>,
    push_ready_at: Option<std::time::Instant>,
) -> Result<(), SharedRouterError>
where
    R: AsyncRead + Unpin,
{
    let inner = &sender.inner;
    let timed = inner.config.idle_timeout.is_some();
    let idle = &inner.idle;
    let receive = async {
        let mut io = reader;
        let mut first = if push_ready_at.is_some() {
            // No body or route is admitted by the probe. Keep it as the next
            // header and apply the ordinary validation and permit rules below.
            let Some(header) = read_frame_header(&mut io)
                .await
                .map_err(RouterError::from)
                .map_err(Arc::new)?
            else {
                return Ok(());
            };
            Some(header)
        } else {
            None
        };
        let elapsed = push_ready_at.map(|ready| ready.elapsed());
        let first_kind = first.map(|header| header.kind);
        // Route the first request only after recording the timing observation.
        // Missing or wrong-scope startup evidence leaves commit concurrency alone.
        if short_namespace_turn(elapsed, first_kind, COMMIT_SLOT_STARTUP) {
            inner.short_push_turn.store(true, Ordering::Relaxed);
        }
        let capacity = read_ahead_capacity(elapsed, first_kind);
        let mut reader = Transport {
            io: InboundReader {
                io: tokio::io::BufReader::with_capacity(capacity, io),
                file_traffic: false,
            },
            idle: timed.then(|| inner.idle.clone()),
        };
        // One unadmitted bulk frame allows us to read EOF and bounded
        // completion/control traffic while the regular budget is full.
        let mut pending = PendingInbound::default();
        loop {
            if pending.frame.is_some() {
                idle.phase(Phase::Admission);
            } else if timed {
                idle.phase(Phase::Boundary);
            }
            let header = match first.take() {
                Some(header) => Some(header),
                None => {
                    pending
                        .read_while_draining(inner, read_frame_header(&mut reader))
                        .await?
                }
            };
            let Some(header) = header else {
                if pending.frame.is_some() {
                    return Err(Arc::new(RouterError::CapacityExhausted("inbound at EOF")));
                }
                return Ok(());
            };
            let follows_parked = pending
                .frame
                .as_ref()
                .is_some_and(|frame| frame.stream_id() == header.stream_id);
            if follows_parked
                && inner.role == RouterRole::Server
                && matches!(
                    header.kind,
                    FrameKind::SignatureBatch | FrameKind::SignatureEnd
                )
            {
                pending.drain(inner).await?;
            }
            let refused =
                validate_inbound_header(inner, header, follows_parked).map_err(Arc::new)?;
            if refused.is_none()
                && capacity == READ_AHEAD_BYTES
                && header.kind == FrameKind::FileBegin
            {
                reader.io.file_traffic = true;
            }
            if header.stream_id.is_control() {
                if timed {
                    idle.phase(Phase::Control);
                }
                let frame = pending
                    .read_while_draining(inner, header.read_body(&mut reader))
                    .await?;
                handle_control(sender, frame)?;
                continue;
            }
            if let Some(refused) = refused {
                if follows_parked {
                    pending.discard_parked(inner)?;
                }
                header
                    .discard_body(&mut reader)
                    .await
                    .map_err(RouterError::from)
                    .map_err(Arc::new)?;
                if refused.ends_at(header.kind, header.flags) {
                    let mut streams = inner
                        .streams
                        .lock()
                        .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
                    streams.remove(&header.stream_id);
                    inner.update_boundary_expectation(&streams);
                }
                continue;
            }
            if inner.role == RouterRole::Server && header.kind == FrameKind::SignatureBatch {
                let permits = inner
                    .signature_inbound
                    .try_acquire(crate::protocol::MAX_SIGNATURE_BATCH_BYTES)
                    .ok_or_else(|| {
                        Arc::new(RouterError::CapacityExhausted(
                            "PULL signature upload credit",
                        ))
                    })?;
                let frame = pending
                    .read_while_draining(inner, header.read_body(&mut reader))
                    .await?;
                route_inbound(inner, routed_frame(inner, frame, permits)).map_err(Arc::new)?;
                continue;
            }
            if uses_completion_reserve(header.kind, header.payload_len) {
                let permits = inner
                    .inbound_completion
                    .try_acquire(header.payload_len)
                    .ok_or_else(|| {
                        Arc::new(RouterError::CapacityExhausted("inbound completion"))
                    })?;
                let frame = pending
                    .read_while_draining(inner, header.read_body(&mut reader))
                    .await?;
                let routed = routed_frame(inner, frame, permits);
                if pending
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.stream_id() == header.stream_id)
                {
                    // Preserve the order of a stream whose preceding data is
                    // parked. Other streams can complete independently.
                    pending.following.push(routed);
                } else {
                    route_inbound(inner, routed).map_err(Arc::new)?;
                }
                continue;
            }
            // A second bulk frame has to wait at its header. The peer can
            // send arbitrary bulk before EOF, so bound this wait even when
            // --timeout is disabled.
            if pending.frame.is_some() {
                idle.phase(Phase::Admission);
                pending.drain(inner).await?;
            }
            let permits = inner.inbound.try_acquire(header.payload_len);
            let frame = header
                .read_body(&mut reader)
                .await
                .map_err(RouterError::from)
                .map_err(Arc::new)?;
            if let Some(permits) = permits {
                route_inbound(inner, routed_frame(inner, frame, permits)).map_err(Arc::new)?;
            } else {
                pending.frame = Some(frame);
            }
        }
    };
    tokio::select! {
        biased;
        _ = terminated(&mut terminal) => Ok(()),
        result = receive => {
            match result {
                Ok(()) => {
                    publish_terminal(inner, Terminal::Eof);
                    Ok(())
                }
                Err(error) if matches!(*error, RouterError::ShuttingDown | RouterError::BudgetClosed { .. })
                    && terminal.borrow().is_some() => Ok(()),
                Err(error) => Err(error),
            }
        }
        () = Idle::read_expired(timed.then_some(idle.as_ref())) => Err(Arc::new(RouterError::IdleTimeoutExceeded)),
    }
}

#[derive(Default)]
struct PendingInbound {
    frame: Option<Frame>,
    following: Vec<RoutedFrame>,
}

impl PendingInbound {
    async fn drain(&mut self, inner: &Arc<RouterInner>) -> Result<(), SharedRouterError> {
        let Some(frame) = &self.frame else {
            return Ok(());
        };
        let refused = {
            let streams = inner
                .streams
                .lock()
                .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
            refused_route(&streams, frame.stream_id()).is_some()
        };
        if refused {
            return self.discard_parked(inner);
        }
        let capacity = inner.inbound.acquire(frame.payload().len(), "inbound");
        let permits = tokio::select! {
            biased;
            permits = capacity => permits.map_err(Arc::new)?,
            () = Idle::read_expired(Some(&inner.idle)), if inner.config.idle_timeout.is_none() => {
                return Err(Arc::new(RouterError::CapacityExhausted("inbound")));
            }
        };
        let frame = self.frame.take().expect("pending bulk frame");
        route_inbound(inner, routed_frame(inner, frame, permits)).map_err(Arc::new)?;
        for routed in self.following.drain(..) {
            route_inbound(inner, routed).map_err(Arc::new)?;
        }
        Ok(())
    }

    fn discard_parked(&mut self, inner: &Arc<RouterInner>) -> Result<(), SharedRouterError> {
        // Following frames may include the terminal frame for this route.
        self.frame = None;
        for routed in self.following.drain(..) {
            route_inbound(inner, routed).map_err(Arc::new)?;
        }
        Ok(())
    }

    async fn read_while_draining<T>(
        &mut self,
        inner: &Arc<RouterInner>,
        read: impl std::future::Future<Output = crate::protocol::Result<T>>,
    ) -> Result<T, SharedRouterError> {
        let mut read = std::pin::pin!(read);
        tokio::select! {
            biased;
            result = self.drain(inner), if self.frame.is_some() => {
                result?;
                inner.idle.finish_admission();
                read.await
            }
            result = &mut read => result,
        }
        .map_err(RouterError::from)
        .map_err(Arc::new)
    }
}

fn routed_frame(inner: &RouterInner, frame: Frame, (count, bytes): FramePermits) -> RoutedFrame {
    RoutedFrame {
        frame,
        _frame_permit: Some(count),
        _byte_permit: bytes,
        _released: ReleasedCapacity(Some(inner.idle.clone())),
    }
}

fn uses_completion_reserve(kind: FrameKind, payload_len: usize) -> bool {
    // Metadata capture reuses Ack for potentially large data results.
    // Keep those on the bulk budget so they cannot consume the control reserve.
    if kind == FrameKind::Ack && payload_len > COMPLETION_QUANTUM as usize {
        return false;
    }
    matches!(
        kind,
        FrameKind::Ack
            | FrameKind::Error
            | FrameKind::Cancel
            | FrameKind::EntryEnd
            | FrameKind::SignatureEnd
            | FrameKind::FileEnd
            | FrameKind::FileReady
            | FrameKind::FilePublish
            | FrameKind::FileAbort
            | FrameKind::FileAborted
            | FrameKind::FileGroup
            | FrameKind::GroupMembersEnd
            | FrameKind::GroupResult
            | FrameKind::PublishPageResult
            | FrameKind::GroupStep
            | FrameKind::HashResult
            | FrameKind::NamespaceResult
            | FrameKind::SourceIgnoreResult
            | FrameKind::BsdFlagsResult
    )
}

fn handle_control(sender: &RouterSender, frame: Frame) -> Result<(), SharedRouterError> {
    match frame.kind() {
        FrameKind::Ping => sender.pong(frame.into_payload()),
        FrameKind::Pong => Ok(()),
        FrameKind::Error => Err(Arc::new(RouterError::PeerError)),
        FrameKind::SignatureCredit
            if sender.inner.role == RouterRole::Client
                && frame.payload().is_empty()
                && sender
                    .inner
                    .signature_batches_in_flight
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                        count.checked_sub(1)
                    })
                    .is_ok() =>
        {
            sender.inner.signature_outbound.add_permits(1);
            Ok(())
        }
        kind => Err(Arc::new(RouterError::UnexpectedControl(kind))),
    }
}

struct WriterQueues {
    ordered: mpsc::UnboundedReceiver<OutboundFrame>,
    control: mpsc::UnboundedReceiver<OutboundFrame>,
}

async fn writer_loop<W>(
    writer: W,
    mut queues: WriterQueues,
    inner: &Arc<RouterInner>,
    mut terminal: watch::Receiver<Option<Terminal>>,
    mut closing: watch::Receiver<bool>,
    payload_limit: Option<NonZeroU64>,
) -> Result<(), SharedRouterError>
where
    W: AsyncWrite + Unpin,
{
    let limiter = payload_limit.map(crate::sync::ratelimit::RateLimiter::new);
    let idle = inner.config.idle_timeout.map(|_| inner.idle.as_ref());
    let mut writer = tokio::io::BufWriter::with_capacity(
        COALESCE_BYTES,
        Transport {
            io: writer,
            idle: idle.map(|_| inner.idle.clone()),
        },
    );
    let mut pending = None;
    let mut batch = Vec::with_capacity(COALESCE_FRAMES);
    loop {
        let eof = matches!(terminal.borrow().as_ref(), Some(Terminal::Eof));
        let draining = *closing.borrow_and_update() || eof;
        if draining {
            queues.ordered.close();
            queues.control.close();
        }
        let queued = tokio::select! {
            biased;
            state = terminated(&mut terminal), if !eof => match state {
                Terminal::Failed(_) => return Ok(()),
                Terminal::Eof => continue,
            },
            _ = closing.changed(), if !draining => continue,
            Some(pong) = queues.control.recv() => Some(pong),
            queued = async {
                match pending.take() {
                    Some(queued) => Some(queued),
                    None => queues.ordered.recv().await,
                }
            } => queued,
        };
        let Some(queued) = queued else {
            return tokio::select! {
                biased;
                _ = failed(&mut terminal) => Ok(()),
                result = write_with_deadline(idle, async {
                    writer.shutdown().await.map_err(crate::protocol::ProtocolError::from)
                        .map_err(RouterError::from).map_err(Arc::new)
                }) => result,
            };
        };
        let result = tokio::select! {
            biased;
            _ = failed(&mut terminal) => return Ok(()),
            result = async {
                let mut bytes = 0;
                let mut next = queued;
                loop {
                    if let (Some(limiter), FrameKind::Data) = (&limiter, next.frame.kind()) {
                        let mut pace = std::pin::pin!(limiter.pace_with_wait(next.frame.payload().len() as u64, |until| {
                            idle.map(|_| inner.idle.pace(Direction::Outbound, until))
                        }));
                        let paced = match pace.as_mut().now_or_never() {
                            Some(ready) => ready,
                            None => {
                                // The outstanding reservation owns this frame.
                                // Release already paced bytes before its timer.
                                flush_batch(&mut writer, idle, &mut batch).await?;
                                bytes = 0;
                                loop {
                                    tokio::select! {
                                        biased;
                                        result = &mut pace => break result,
                                        Some(pong) = queues.control.recv() => {
                                            batch.push(pong);
                                            flush_batch(&mut writer, idle, &mut batch).await?;
                                        }
                                    }
                                }
                            }
                        };
                        paced.map_err(crate::protocol::ProtocolError::from)
                            .map_err(RouterError::from).map_err(Arc::new)?;
                    }
                    bytes += next.frame.payload().len() + 12;
                    batch.push(next);
                    if batch.len() == COALESCE_FRAMES || bytes >= COALESCE_BYTES {
                        break;
                    }
                    let Some(candidate) = pending.take().or_else(|| queues.ordered.try_recv().ok()) else { break };
                    if candidate.frame.payload().len() + 12 > COALESCE_BYTES - bytes {
                        pending = Some(candidate);
                        break;
                    }
                    next = candidate;
                }
                flush_batch(&mut writer, idle, &mut batch).await
            } => result,
        };
        if let Err(error) = result {
            // Publish before dropping Ack completion, including after EOF:
            // its waiter and actor joins must retain the actual flush error.
            publish_terminal(inner, Terminal::Failed(Arc::clone(&error)));
            return Err(error);
        }
        // Cancellation may interrupt a partial frame or flush. We always drop
        // the transport on that path; it must never resume writing another frame.
    }
}

async fn flush_batch(
    writer: &mut (impl AsyncWrite + Unpin),
    idle: Option<&Idle>,
    batch: &mut Vec<OutboundFrame>,
) -> Result<(), SharedRouterError> {
    if batch.is_empty() {
        return Ok(());
    }
    write_with_deadline(idle, async {
        for queued in &*batch {
            write_frame(writer, &queued.frame)
                .await
                .map_err(RouterError::from)
                .map_err(Arc::new)?;
        }
        writer
            .flush()
            .await
            .map_err(crate::protocol::ProtocolError::from)
            .map_err(RouterError::from)
            .map_err(Arc::new)
    })
    .await?;
    for mut queued in batch.drain(..) {
        if let Some(written) = queued.written.take() {
            let _ = written.send(());
        }
    }
    Ok(())
}

async fn write_with_deadline<T>(
    idle: Option<&Idle>,
    write: impl std::future::Future<Output = Result<T, SharedRouterError>>,
) -> Result<T, SharedRouterError> {
    if let Some(idle) = idle {
        idle.arm_write();
    }
    tokio::select! {
        biased;
        result = write => result,
        () = Idle::write_expired(idle) => Err(Arc::new(RouterError::IdleTimeoutExceeded)),
    }
}

fn refused_route(
    streams: &HashMap<StreamId, StreamRoute>,
    stream: StreamId,
) -> Option<RefusedStream> {
    match streams.get(&stream) {
        Some(StreamRoute::DiscardRefused(refused)) => Some(*refused),
        _ => None,
    }
}

fn validate_inbound_header(
    inner: &RouterInner,
    header: FrameHeader,
    follows_parked: bool,
) -> Result<Option<RefusedStream>, RouterError> {
    let stream_id = header.stream_id;
    let kind = header.kind;
    if stream_id.is_control() {
        return if matches!(
            kind,
            FrameKind::Ping | FrameKind::Pong | FrameKind::Error | FrameKind::SignatureCredit
        ) {
            Ok(None)
        } else {
            Err(RouterError::UnexpectedControl(kind))
        };
    }
    let mut streams = inner
        .streams
        .lock()
        .map_err(|_| RouterError::StatePoisoned)?;
    if inner.terminal.borrow().is_some() {
        return Err(RouterError::ShuttingDown);
    }
    if matches!(
        streams.get(&stream_id),
        Some(StreamRoute::Deliver {
            inbound_complete: true,
            ..
        })
    ) {
        return Err(crate::protocol::ProtocolError::InvalidMessage(
            "extra frame after publication page",
        )
        .into());
    }
    if inner.role == RouterRole::Server
        && matches!(
            streams.get(&stream_id),
            Some(StreamRoute::Deliver {
                signature_remaining: Some(_),
                ..
            })
        )
        && !matches!(
            kind,
            FrameKind::SignatureBatch | FrameKind::SignatureEnd | FrameKind::Cancel
        )
    {
        return Err(crate::protocol::ProtocolError::InvalidMessage(
            "wrong frame during PULL signature upload",
        )
        .into());
    }
    if matches!(kind, FrameKind::SpecialEntry | FrameKind::PrunedEntry)
        && !matches!(
            streams.get(&stream_id),
            Some(StreamRoute::Deliver {
                source_scan: true,
                ..
            })
        )
    {
        return Err(crate::protocol::ProtocolError::InvalidMessage(
            "source-only entry outside a source scan",
        )
        .into());
    }
    if matches!(kind, FrameKind::SignatureBatch | FrameKind::SignatureEnd) {
        let invalid = || {
            RouterError::from(crate::protocol::ProtocolError::InvalidMessage(
                "unexpected, excess, or incomplete signature stream",
            ))
        };
        let Some(StreamRoute::Deliver {
            signature_remaining: Some(remaining),
            ..
        }) = streams.get_mut(&stream_id)
        else {
            return Err(invalid());
        };
        let end_flags = if inner.role == RouterRole::Client && kind == FrameKind::SignatureEnd {
            FrameFlags::ACK_REQUIRED
        } else {
            FrameFlags::empty()
        };
        if header.flags != end_flags {
            return Err(invalid());
        }
        if kind == FrameKind::SignatureBatch {
            let count = crate::protocol::SignatureBatch::record_count(header.payload_len)? as u64;
            *remaining = remaining.checked_sub(count).ok_or_else(invalid)?;
        } else {
            if *remaining != 0 {
                return Err(invalid());
            }
            if let Some(StreamRoute::Deliver {
                signature_remaining,
                ..
            }) = streams.get_mut(&stream_id)
            {
                *signature_remaining = None;
            }
        }
    }
    if follows_parked || streams.contains_key(&stream_id) {
        return Ok(refused_route(&streams, stream_id));
    }
    if inner.role == RouterRole::Client || !inner.role.peer_owns(stream_id) {
        return Err(RouterError::InvalidPeerStreamId {
            role: inner.role,
            stream_id: stream_id.get(),
        });
    }
    if !is_stream_opening_kind(kind) {
        return Err(RouterError::InvalidStreamOpen {
            stream_id: stream_id.get(),
            kind,
        });
    }
    ensure_stream_capacity(inner, &streams)?;
    if kind == FrameKind::DeltaFetchRequest
        && inner.signature_builder_window != 0
        && streams
            .values()
            .filter(|route| {
                matches!(
                    route,
                    StreamRoute::Deliver {
                        signature_remaining: Some(_),
                        ..
                    }
                )
            })
            .count()
            >= usize::from(inner.signature_builder_window)
    {
        return Err(RouterError::CapacityExhausted(
            "PULL signature builder window",
        ));
    }
    Ok(None)
}

fn route_inbound(inner: &Arc<RouterInner>, routed: RoutedFrame) -> Result<(), RouterError> {
    let stream_id = routed.frame.stream_id();
    let mut streams = inner
        .streams
        .lock()
        .map_err(|_| RouterError::StatePoisoned)?;
    if inner.terminal.borrow().is_some() {
        return Err(RouterError::ShuttingDown);
    }
    if let Some(route) = streams.get_mut(&stream_id) {
        match route {
            StreamRoute::Deliver {
                sender,
                inbound_complete,
                ..
            } => {
                *inbound_complete = routed.frame.kind() == FrameKind::PublishPageResult;
                sender
                    .send(routed)
                    .map_err(|_| RouterError::StreamClosed(stream_id.get()))
            }
            StreamRoute::DiscardRefused(kind) => {
                if kind.ends_at(routed.frame.kind(), routed.frame.flags()) {
                    streams.remove(&stream_id);
                    inner.update_boundary_expectation(&streams);
                }
                Ok(())
            }
            StreamRoute::AbandonedFetch => match routed.frame.kind() {
                FrameKind::FileMetadata
                | FrameKind::Error
                | FrameKind::FileXattrs
                | FrameKind::FileAcls
                | FrameKind::Data
                | FrameKind::DeltaCopy
                | FrameKind::FileEnd => Ok(()),
                kind => Err(RouterError::InvalidStreamOpen {
                    stream_id: stream_id.get(),
                    kind,
                }),
            },
        }
    } else {
        if inner.role == RouterRole::Client || !inner.role.peer_owns(stream_id) {
            return Err(RouterError::InvalidPeerStreamId {
                role: inner.role,
                stream_id: stream_id.get(),
            });
        }
        if !is_stream_opening_kind(routed.frame.kind()) {
            return Err(RouterError::InvalidStreamOpen {
                stream_id: stream_id.get(),
                kind: routed.frame.kind(),
            });
        }
        ensure_stream_capacity(inner, &streams)?;
        let (sender, receiver) = mpsc::unbounded_channel();
        let signature_remaining = if routed.frame.kind() == FrameKind::DeltaFetchRequest
            && inner.signature_credit_limit != 0
        {
            crate::protocol::WireDeltaFetchRequest::decode(routed.frame.payload())
                .ok()
                .map(|request| {
                    request
                        .basis_size
                        .div_ceil(u64::from(request.block_size.get()))
                })
        } else {
            None
        };
        streams.insert(
            stream_id,
            StreamRoute::Deliver {
                sender,
                signature_remaining,
                source_scan: false,
                inbound_complete: routed.frame.kind() == FrameKind::PublishPage,
            },
        );
        inner.update_boundary_expectation(&streams);
        let inbox = StreamInbox {
            stream_id,
            receiver,
            terminal: inner.terminal.subscribe(),
            inner: Arc::downgrade(inner),
            admission: None,
        };
        // Publication is serialized with termination. Never drop an inbox while
        // holding the registry lock: its Drop removes its registration.
        let result = inner.incoming_tx.send(IncomingStream {
            first: routed,
            inbox,
        });
        drop(streams);
        result.map_err(|_| RouterError::IncomingClosed)
    }
}

fn is_stream_opening_kind(kind: FrameKind) -> bool {
    matches!(
        kind,
        FrameKind::ScanRequest
            | FrameKind::HashRequest
            | FrameKind::FileFetchRequest
            | FrameKind::FetchPage
            | FrameKind::FetchDirectoryPage
            | FrameKind::PublishPage
            | FrameKind::DeltaFetchRequest
            | FrameKind::SignatureRequest
            | FrameKind::FileBegin
            | FrameKind::Metadata
            | FrameKind::Mutation
            | FrameKind::XattrRequest
            | FrameKind::AclRequest
            | FrameKind::BsdFlagsRequest
            | FrameKind::SourceIgnoreRequest
            | FrameKind::NamespaceRequest
            | FrameKind::AcquireRoot
            | FrameKind::CopiedRoot
            | FrameKind::GroupOpen
    )
}

fn register_stream(
    inner: &Arc<RouterInner>,
    stream_id: StreamId,
) -> Result<StreamInbox, SharedRouterError> {
    let mut streams = inner
        .streams
        .lock()
        .map_err(|_| Arc::new(RouterError::StatePoisoned))?;
    if let Some(state) = inner.terminal.borrow().as_ref() {
        return Err(state.error());
    }
    if *inner.closing.borrow() {
        return Err(Arc::new(RouterError::ShuttingDown));
    }
    if streams.contains_key(&stream_id) {
        return Err(Arc::new(RouterError::StreamAlreadyRegistered(
            stream_id.get(),
        )));
    }
    ensure_stream_capacity(inner, &streams).map_err(Arc::new)?;
    let (sender, receiver) = mpsc::unbounded_channel();
    streams.insert(
        stream_id,
        StreamRoute::Deliver {
            sender,
            signature_remaining: None,
            source_scan: false,
            inbound_complete: false,
        },
    );
    inner.update_boundary_expectation(&streams);
    Ok(StreamInbox {
        stream_id,
        receiver,
        terminal: inner.terminal.subscribe(),
        inner: Arc::downgrade(inner),
        admission: None,
    })
}

fn ensure_stream_capacity(
    inner: &RouterInner,
    streams: &HashMap<StreamId, StreamRoute>,
) -> Result<(), RouterError> {
    if streams.len() >= inner.config.max_active_streams as usize {
        return Err(RouterError::TooManyStreams(inner.config.max_active_streams));
    }
    Ok(())
}

fn publish_terminal(inner: &Arc<RouterInner>, state: Terminal) {
    // Cut off new native publications before notifying terminal observers.
    // Admitted work remains owned by its worker and may finish after this point.
    inner.publication.close();
    let Ok(mut streams) = inner.streams.lock() else {
        // Poisoning is itself terminal; still wake waiters and close budgets.
        inner.terminal.send_if_modified(|terminal| {
            if matches!(terminal, Some(Terminal::Failed(_))) {
                return false;
            }
            *terminal = Some(Terminal::Failed(Arc::new(RouterError::StatePoisoned)));
            true
        });
        inner.inbound.close();
        inner.inbound_completion.close();
        inner.signature_inbound.close();
        inner.signature_outbound.close();
        inner.signature_builders.close();
        inner.outbound.close();
        inner.outbound_completion.close();
        inner.control.close();
        return;
    };
    let changed = inner
        .terminal
        .send_if_modified(|terminal| match (&*terminal, &state) {
            (Some(Terminal::Failed(_)), _) | (Some(Terminal::Eof), Terminal::Eof) => false,
            _ => {
                *terminal = Some(state);
                true
            }
        });
    if changed {
        inner.inbound.close();
        inner.inbound_completion.close();
        inner.signature_inbound.close();
        inner.signature_outbound.close();
        inner.signature_builders.close();
        inner.outbound.close();
        inner.outbound_completion.close();
        inner.control.close();
        streams.clear();
    }
}

fn validate_config(config: RouterConfig) -> Result<u32, RouterError> {
    if config.max_active_streams == 0 {
        return Err(RouterError::ZeroStreamBudget);
    }
    if config.max_inbound_frames == 0 {
        return Err(RouterError::ZeroFrameBudget {
            direction: "inbound",
        });
    }
    if config.max_outbound_frames == 0 {
        return Err(RouterError::ZeroFrameBudget {
            direction: "outbound",
        });
    }
    validate_byte_budget(config.max_inbound_bytes, "inbound")?;
    validate_byte_budget(config.max_outbound_bytes, "outbound")?;
    byte_units(config.max_inbound_bytes, "inbound")
}

fn validate_byte_budget(bytes: u64, direction: &'static str) -> Result<(), RouterError> {
    let minimum = MAX_FRAME_PAYLOAD as u64;
    if bytes < minimum {
        return Err(RouterError::ByteBudgetTooSmall {
            direction,
            budget: bytes,
            minimum,
        });
    }
    byte_units(bytes, direction).map(|_| ())
}

fn byte_units(bytes: u64, direction: &'static str) -> Result<u32, RouterError> {
    let units = bytes.div_ceil(BYTE_QUANTUM);
    u32::try_from(units).map_err(|_| RouterError::ByteBudgetTooLarge {
        direction,
        bytes,
        quantum: BYTE_QUANTUM,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod coalescing_tests;
