use super::*;
use crate::protocol::{read_frame_or_eof, FrameFlags, ReadFrame};
use bytes::Bytes;
use std::time::Duration;

fn frame(kind: FrameKind, stream_id: StreamId, payload: &'static [u8]) -> Frame {
    Frame::new(
        kind,
        FrameFlags::empty(),
        stream_id,
        Bytes::from_static(payload),
    )
    .unwrap()
}

#[test]
fn read_ahead_needs_a_short_namespace_turn() {
    let namespace = Some(FrameKind::NamespaceRequest);
    assert_eq!(
        read_ahead_capacity(Some(Duration::ZERO), namespace),
        READ_AHEAD_BYTES
    );
    assert_eq!(read_ahead_capacity(Some(READ_AHEAD_STARTUP), namespace), 1);
    assert_eq!(read_ahead_capacity(None, namespace), 1);
    assert_eq!(
        read_ahead_capacity(Some(Duration::ZERO), Some(FrameKind::ScanRequest)),
        1
    );
}

#[test]
fn native_commit_limit_needs_a_shorter_namespace_turn_than_read_ahead() {
    let first = Some(FrameKind::NamespaceRequest);
    assert!(short_namespace_turn(
        Some(Duration::from_millis(5)),
        first,
        COMMIT_SLOT_STARTUP
    ));
    assert!(!short_namespace_turn(
        Some(COMMIT_SLOT_STARTUP),
        first,
        COMMIT_SLOT_STARTUP
    ));
    assert_eq!(
        read_ahead_capacity(Some(COMMIT_SLOT_STARTUP), first),
        READ_AHEAD_BYTES
    );
    assert!(!short_namespace_turn(None, first, COMMIT_SLOT_STARTUP));
    assert!(!short_namespace_turn(
        Some(Duration::ZERO),
        Some(FrameKind::ScanRequest),
        COMMIT_SLOT_STARTUP
    ));
}

#[tokio::test]
async fn push_startup_probe_replays_the_first_header_and_preserves_eof() {
    for lag in [Duration::ZERO, Duration::from_millis(30)] {
        let (mut peer, transport) = tokio::io::duplex(128);
        let (reader, writer) = tokio::io::split(transport);
        let config = RouterConfig::default();
        let mut router = FrameRouter::start_with_signature_credit(
            reader,
            writer,
            RouterRole::Server,
            config,
            config.signature_upload_credit(),
            config.signature_builder_window(),
            Some(std::time::Instant::now() - lag),
        )
        .unwrap();
        let first = frame(FrameKind::NamespaceRequest, StreamId::new(1), b"first");
        let second = frame(FrameKind::ScanRequest, StreamId::new(3), b"second");
        write_frame(&mut peer, &first).await.unwrap();
        write_frame(&mut peer, &second).await.unwrap();
        for expected in [first, second] {
            let received = router.incoming().recv().await.unwrap().unwrap();
            assert_eq!(received.first.frame().stream_id(), expected.stream_id());
            assert_eq!(received.first.frame().kind(), expected.kind());
            assert_eq!(received.first.frame().payload(), expected.payload());
        }
        // EOF closes unopened request admission; let the server consume the
        // queued openers before the peer shuts down its write half.
        peer.shutdown().await.unwrap();
        assert!(router.incoming().recv().await.unwrap().is_none());
        router.finish().await.unwrap();
    }
}

#[tokio::test]
async fn push_startup_probe_refuses_a_truncated_first_header() {
    let config = RouterConfig::default();
    let mut router = FrameRouter::start_with_signature_credit(
        std::io::Cursor::new([0; 5]),
        tokio::io::sink(),
        RouterRole::Server,
        config,
        config.signature_upload_credit(),
        config.signature_builder_window(),
        Some(std::time::Instant::now()),
    )
    .unwrap();
    let Err(error) = router.incoming().recv().await else {
        panic!("partial first header must not become clean EOF or a request");
    };
    assert!(matches!(
        error.as_ref(),
        RouterError::Protocol(crate::protocol::ProtocolError::Io(error))
            if error.kind() == std::io::ErrorKind::UnexpectedEof
    ));
    assert!(router.shutdown().await.is_err());
}

#[tokio::test]
async fn shutdown_reports_both_actor_failures_without_rejoining_consumed_handles() {
    let mut router = FrameRouter::start(
        tokio::io::empty(),
        tokio::io::sink(),
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    // Cancel both real actor tasks before either is first polled. Joining
    // them must retain both failures, not only the reader's cancellation.
    router.tasks().abort();
    let first = router.shutdown().await.unwrap_err();
    let repeated = router.shutdown().await.unwrap_err();
    assert!(matches!(router.tasks.reader_result, Some(Err(_))));
    assert!(matches!(router.tasks.writer_result, Some(Err(_))));
    let rendered = first.to_string();
    assert!(
        rendered.contains("reader"),
        "missing reader failure: {rendered}"
    );
    assert!(
        rendered.contains("writer"),
        "missing writer failure: {rendered}"
    );
    assert_eq!(rendered, repeated.to_string());
}

// Terminate from inside the final frame read, after reader_loop polled its
// terminal branch but before it can acquire inbound capacity.
struct ReadAtTermination {
    frame: std::io::Cursor<Vec<u8>>,
    sender: oneshot::Receiver<RouterSender>,
    fail_read: bool,
}

impl AsyncRead for ReadAtTermination {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let result = std::pin::Pin::new(&mut self.frame).poll_read(cx, buf);
        if self.frame.position() as usize == self.frame.get_ref().len() {
            let sender = self.sender.try_recv().unwrap();
            sender.fail(Arc::new(RouterError::PeerError));
            if self.fail_read {
                return std::task::Poll::Ready(Err(std::io::Error::other("failed read")));
            }
        }
        result
    }
}

#[tokio::test]
async fn terminal_admission_closure_is_not_a_second_reader_failure() {
    for fail_read in [false, true] {
        let mut encoded = Vec::new();
        write_frame(
            &mut encoded,
            &frame(FrameKind::Data, StreamId::new(1), b"data"),
        )
        .await
        .unwrap();
        let (sender_tx, sender) = oneshot::channel();
        let mut router = FrameRouter::start(
            ReadAtTermination {
                frame: std::io::Cursor::new(encoded),
                sender,
                fail_read,
            },
            tokio::io::sink(),
            RouterRole::Client,
            RouterConfig::default(),
        )
        .unwrap();
        let sender_handle = router.sender();
        let _inbox = sender_handle.open_stream().unwrap();
        assert!(sender_tx.send(sender_handle).is_ok());
        let error = router.finish().await.unwrap_err();
        if fail_read {
            assert!(matches!(*error, RouterError::Protocol(_)), "{error:?}");
        } else {
            assert!(matches!(*error, RouterError::PeerError), "{error:?}");
            assert!(matches!(router.tasks.reader_result, Some(Ok(()))));
        }
    }
}

/// The peer can read an Ack while its writer is still awaiting flush.
/// Hold that flush until the reader has observed peer EOF, then complete
/// (or fail) it. This interleaving must not invent an EOF handler failure.
#[tokio::test]
async fn ack_flush_completion_survives_peer_eof() {
    for ending in ["success", "flush failure", "abort", "idle timeout"] {
        let (router_io, peer_io) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(router_io);
        let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
        let (release_tx, release_rx) = oneshot::channel();
        let mut router = FrameRouter::start(
            reader,
            GatedFlush {
                writer,
                release: Some(release_rx),
                fail: ending == "flush failure",
            },
            RouterRole::Server,
            RouterConfig {
                idle_timeout: (ending == "idle timeout").then_some(Duration::from_millis(200)),
                ..RouterConfig::default()
            },
        )
        .unwrap();
        let sender = router.sender();
        let inbox = sender.open_stream().unwrap();
        let ack_sender = sender.clone();
        let ack = tokio::spawn(async move {
            ack_sender
                .send(frame(FrameKind::Ack, inbox.stream_id(), b"ok"))
                .await
        });
        assert_eq!(
            crate::protocol::read_frame(&mut peer_reader)
                .await
                .unwrap()
                .kind(),
            FrameKind::Ack
        );
        peer_writer.shutdown().await.unwrap();
        assert!(matches!(*sender.closed().await, RouterError::TransportEof));
        if ending == "abort" {
            // A later failure must interrupt an EOF drain without requiring
            // the outstanding flush to complete, and retain its cause.
            sender.fail(Arc::new(RouterError::PeerError));
            sender.fail(Arc::new(RouterError::ShuttingDown));
        } else if ending != "idle timeout" {
            let _ = release_tx.send(());
        }
        let result = tokio::time::timeout(Duration::from_secs(1), ack)
            .await
            .unwrap()
            .unwrap();
        let joined = tokio::time::timeout(Duration::from_secs(1), router.finish())
            .await
            .unwrap();
        if ending == "flush failure" {
            assert!(matches!(
                *result.unwrap_err(),
                RouterError::Protocol(crate::protocol::ProtocolError::Io(_))
            ));
            assert!(
                joined.is_err(),
                "flush failure must survive EOF in actor joins"
            );
        } else if ending == "abort" {
            assert!(matches!(*result.unwrap_err(), RouterError::PeerError));
            assert!(matches!(*joined.unwrap_err(), RouterError::PeerError));
        } else if ending == "idle timeout" {
            assert!(matches!(
                *result.unwrap_err(),
                RouterError::IdleTimeoutExceeded
            ));
            assert!(matches!(
                *joined.unwrap_err(),
                RouterError::IdleTimeoutExceeded
            ));
        } else {
            result.unwrap();
            joined.unwrap();
        }
        assert!(
            sender.open_stream().is_err(),
            "EOF must still close admission"
        );
    }
}

struct GatedFlush<W> {
    writer: W,
    release: Option<oneshot::Receiver<()>>,
    fail: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GatedFlush<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.writer).poll_write(cx, bytes)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::future::Future;
        if let Some(release) = &mut self.release {
            std::task::ready!(std::pin::Pin::new(release).poll(cx)).unwrap();
            self.release = None;
        }
        if self.fail {
            std::task::Poll::Ready(Err(std::io::Error::other("injected flush failure")))
        } else {
            std::pin::Pin::new(&mut self.writer).poll_flush(cx)
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn finish_drains_output_and_observes_peer_completion() {
    for peer_error in [false, true] {
        let (router_io, peer_io) = tokio::io::duplex(1);
        let (reader, writer) = tokio::io::split(router_io);
        let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
        let mut router =
            FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                .unwrap();
        let sender = router.sender();
        let inbox = sender.open_stream().unwrap();
        let queued = frame(FrameKind::Data, inbox.stream_id(), b"queued output");
        sender.send(queued.clone()).await.unwrap();
        drop(inbox);
        let peer = async {
            assert_eq!(
                crate::protocol::read_frame(&mut peer_reader).await.unwrap(),
                queued
            );
            assert!(matches!(
                read_frame_or_eof(&mut peer_reader).await.unwrap(),
                ReadFrame::CleanEof
            ));
            if peer_error {
                write_frame(
                    &mut peer_writer,
                    &Frame::control(FrameKind::Error, Bytes::new()).unwrap(),
                )
                .await
                .unwrap();
            }
            peer_writer.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(router.finish(), peer)
        })
        .await
        .unwrap();
        if peer_error {
            assert!(matches!(*result.unwrap_err(), RouterError::PeerError));
        } else {
            result.unwrap();
        }
        assert!(sender.open_stream().is_err());
    }
}

#[tokio::test]
async fn cancelled_finish_can_resume_with_owned_shutdown() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let (mut peer_reader, _peer_writer) = tokio::io::split(peer_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default()).unwrap();
    // The writer joins after half-close, but the peer retains its write
    // side. Timeout must not lose that join result and later poll it twice.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), router.finish())
            .await
            .is_err()
    );
    assert!(matches!(
        read_frame_or_eof(&mut peer_reader).await.unwrap(),
        ReadFrame::CleanEof
    ));
    assert!(router.sender().open_stream().is_err());
    tokio::time::timeout(Duration::from_secs(1), router.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn eof_closes_admission_even_with_queued_requests() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default()).unwrap();
    write_frame(
        &mut peer,
        &frame(FrameKind::ScanRequest, StreamId::new(1), b"request"),
    )
    .await
    .unwrap();
    peer.shutdown().await.unwrap();
    (&mut router.tasks.reader).await.unwrap().unwrap();
    assert!(
        router.sender().open_stream().is_err(),
        "EOF must close admission"
    );
    assert!(
        router.incoming().recv().await.unwrap().is_none(),
        "EOF must not admit queued requests"
    );
}

#[tokio::test]
async fn eof_retains_final_responses_but_inbox_end_is_repeatable() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default()).unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    write_frame(&mut peer, &frame(FrameKind::Ack, inbox.stream_id(), b""))
        .await
        .unwrap();
    peer.shutdown().await.unwrap();
    (&mut router.tasks.reader).await.unwrap().unwrap();
    assert_eq!(
        inbox.recv().await.unwrap().unwrap().frame().kind(),
        FrameKind::Ack
    );
    for _ in 0..2 {
        assert!(inbox.recv().await.unwrap().is_none());
        assert!(router.incoming().recv().await.unwrap().is_none());
    }
    assert!(matches!(
        *router.sender().open_stream().err().unwrap(),
        RouterError::TransportEof
    ));
}

#[tokio::test]
async fn failure_preempts_queued_frames_and_requests() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default()).unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    write_frame(
        &mut peer,
        &frame(FrameKind::Entry, inbox.stream_id(), b"queued"),
    )
    .await
    .unwrap();
    write_frame(
        &mut peer,
        &frame(FrameKind::ScanRequest, StreamId::new(1), b"queued"),
    )
    .await
    .unwrap();
    write_frame(
        &mut peer,
        &frame(FrameKind::Entry, StreamId::new(3), b"invalid"),
    )
    .await
    .unwrap();
    assert!((&mut router.tasks.reader).await.unwrap().is_err());
    assert!(
        inbox.recv().await.is_err(),
        "failure must preempt buffered work"
    );
    assert!(router.incoming().recv().await.is_err());
}

#[tokio::test]
async fn timeout_releases_ack_waiter_during_stalled_write() {
    let (router_io, _peer) = tokio::io::duplex(1);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            idle_timeout: Some(Duration::from_millis(50)),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let inbox = router.sender().open_stream().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        router
            .sender()
            .send(frame(FrameKind::Ack, inbox.stream_id(), b"ok")),
    )
    .await;
    assert!(result.expect("Ack waiter stuck after timeout").is_err());
}

#[tokio::test]
async fn inbound_capacity_wait_is_covered_by_timeout() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_inbound_frames: 1,
            idle_timeout: Some(Duration::from_millis(50)),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let inbox = router.sender().open_stream().unwrap();
    for _ in 0..2 {
        write_frame(
            &mut peer,
            &frame(FrameKind::Entry, inbox.stream_id(), b"held"),
        )
        .await
        .unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(1), router.incoming().recv()).await;
    assert!(
        matches!(result.expect("permit wait escaped timeout"), Err(error) if matches!(*error, RouterError::IdleTimeoutExceeded))
    );
}

#[tokio::test]
async fn inbound_pacing_can_own_the_permit_needed_for_admission() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_inbound_frames: 1,
            idle_timeout: Some(Duration::from_millis(200)),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    for _ in 0..2 {
        write_frame(
            &mut peer,
            &frame(FrameKind::Data, inbox.stream_id(), b"held"),
        )
        .await
        .unwrap();
    }
    let held = inbox.recv().await.unwrap().unwrap();
    let until = tokio::time::Instant::now() + Duration::from_millis(450);
    let pacing = held.pacing(until);
    tokio::time::sleep_until(until).await;
    drop(pacing);
    drop(held);
    assert!(inbox.recv().await.unwrap().is_some());
}

#[tokio::test]
async fn outbound_pacing_can_exceed_the_idle_window_but_still_send() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            outbound_payload_limit: NonZeroU64::new(1024),
            idle_timeout: Some(Duration::from_millis(200)),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let inbox = router.sender().open_stream().unwrap();
    let data = frame(FrameKind::Data, inbox.stream_id(), &[0; 1536]);
    let started = tokio::time::Instant::now();
    router.sender().send(data).await.unwrap();
    let received = tokio::time::timeout(
        Duration::from_secs(2),
        crate::protocol::read_frame(&mut peer),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(received.payload().len(), 1536);
    assert!(started.elapsed() >= Duration::from_millis(450));
}

#[tokio::test]
async fn actor_abort_before_first_poll_terminates_surviving_handles() {
    let (router_io, _peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default()).unwrap();
    let sender = router.sender();
    let mut inbox = sender.open_stream().unwrap();
    router.tasks.writer.abort();
    assert!((&mut router.tasks.writer).await.unwrap_err().is_cancelled());
    let error = tokio::time::timeout(Duration::from_secs(1), inbox.recv())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(*error, RouterError::ActorStopped("writer")));
    assert!(sender.open_stream().is_err());
}

#[tokio::test]
async fn control_traffic_cannot_fill_the_inbound_budget() {
    let (router_io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_inbound_frames: 1,
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    for _ in 0..4 {
        write_frame(
            &mut peer,
            &frame(FrameKind::Pong, StreamId::CONTROL, b"pong"),
        )
        .await
        .unwrap();
    }
    write_frame(
        &mut peer,
        &frame(FrameKind::Entry, inbox.stream_id(), b"entry"),
    )
    .await
    .unwrap();
    let entry = tokio::time::timeout(Duration::from_secs(1), inbox.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(entry.frame().payload(), &Bytes::from_static(b"entry"));
}

#[tokio::test]
async fn shutdown_interrupts_payload_pacing_and_budget_waiters() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let (mut peer_reader, _peer_writer) = tokio::io::split(peer_io);
    let mut router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_outbound_frames: 1,
            outbound_payload_limit: NonZeroU64::new(1024),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let inbox = sender.open_stream().unwrap();
    let data = frame(FrameKind::Data, inbox.stream_id(), &[0; 1024]);
    sender.send(data.clone()).await.unwrap();
    crate::protocol::read_frame(&mut peer_reader).await.unwrap();
    sender.send(data).await.unwrap();
    let ack_sender = sender.clone();
    let ack = tokio::spawn(async move {
        ack_sender
            .send(frame(FrameKind::Ack, inbox.stream_id(), b"ok"))
            .await
    });
    tokio::task::yield_now().await;
    sender.fail(Arc::new(RouterError::PeerError));
    tokio::time::timeout(Duration::from_millis(250), router.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        *ack.await.unwrap().unwrap_err(),
        RouterError::PeerError
    ));
    assert!(matches!(
        *sender.open_stream().err().unwrap(),
        RouterError::PeerError
    ));
}

struct StallingWriter {
    flush: bool,
    fail: bool,
    first_write: bool,
    reached: Option<oneshot::Sender<()>>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

impl AsyncWrite for StallingWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.flush {
            return std::task::Poll::Ready(Ok(bytes.len()));
        }
        if self.first_write {
            self.first_write = false;
            return std::task::Poll::Ready(Ok(1));
        }
        if let Some(reached) = self.reached.take() {
            let _ = reached.send(());
        }
        if self.fail {
            std::task::Poll::Ready(Err(std::io::Error::other("injected write failure")))
        } else {
            std::task::Poll::Pending
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if let Some(reached) = self.reached.take() {
            let _ = reached.send(());
        }
        if self.fail {
            std::task::Poll::Ready(Err(std::io::Error::other("injected flush failure")))
        } else {
            std::task::Poll::Pending
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl Drop for StallingWriter {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn interrupted_or_failed_write_and_flush_drop_transport_and_wake_ack() {
    for kind in [
        FrameKind::Ack,
        FrameKind::GroupResult,
        FrameKind::FileAborted,
    ] {
        for (flush, fail) in [(false, false), (true, false), (false, true), (true, true)] {
            let (reached_tx, reached_rx) = oneshot::channel();
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (reader, _peer) = tokio::io::duplex(4096);
            let mut router = FrameRouter::start(
                reader,
                StallingWriter {
                    flush,
                    fail,
                    first_write: true,
                    reached: Some(reached_tx),
                    dropped: Arc::clone(&dropped),
                },
                RouterRole::Client,
                RouterConfig::default(),
            )
            .unwrap();
            let sender = router.sender();
            let inbox = sender.open_stream().unwrap();
            let ack =
                tokio::spawn(
                    async move { sender.send(frame(kind, inbox.stream_id(), b"ok")).await },
                );
            tokio::time::timeout(Duration::from_secs(1), reached_rx)
                .await
                .unwrap()
                .unwrap();
            let result = tokio::time::timeout(Duration::from_secs(1), router.shutdown())
                .await
                .unwrap();
            assert_eq!(result.is_err(), fail);
            assert!(
                dropped.load(Ordering::SeqCst),
                "interrupted transport must be dropped"
            );
            let error = ack.await.unwrap().unwrap_err();
            if fail {
                assert!(matches!(
                    *error,
                    RouterError::Protocol(crate::protocol::ProtocolError::Io(_))
                ));
            } else {
                assert!(matches!(*error, RouterError::ShuttingDown));
            }
        }
    }
}

#[test]
fn rejects_unbounded_or_impossibly_small_configs() {
    let zero_streams = RouterConfig {
        max_active_streams: 0,
        ..RouterConfig::default()
    };
    assert!(matches!(
        FrameRouter::start(
            tokio::io::empty(),
            tokio::io::sink(),
            RouterRole::Client,
            zero_streams
        ),
        Err(RouterError::ZeroStreamBudget)
    ));

    let zero_frames = RouterConfig {
        max_inbound_frames: 0,
        ..RouterConfig::default()
    };
    assert!(matches!(
        FrameRouter::start(
            tokio::io::empty(),
            tokio::io::sink(),
            RouterRole::Client,
            zero_frames
        ),
        Err(RouterError::ZeroFrameBudget {
            direction: "inbound"
        })
    ));

    let small = RouterConfig {
        max_inbound_bytes: (MAX_FRAME_PAYLOAD - 1) as u64,
        ..RouterConfig::default()
    };
    assert!(matches!(
        FrameRouter::start(
            tokio::io::empty(),
            tokio::io::sink(),
            RouterRole::Client,
            small
        ),
        Err(RouterError::ByteBudgetTooSmall {
            direction: "inbound",
            ..
        })
    ));
}

#[tokio::test]
async fn allocates_disjoint_client_and_server_stream_namespaces() {
    let (client_io, _peer) = tokio::io::duplex(4096);
    let (client_reader, client_writer) = tokio::io::split(client_io);
    let client = FrameRouter::start(
        client_reader,
        client_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    assert_eq!(client.sender().open_stream().unwrap().stream_id().get(), 1);
    assert_eq!(client.sender().open_stream().unwrap().stream_id().get(), 3);

    let (server_io, _peer) = tokio::io::duplex(4096);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let server = FrameRouter::start(
        server_reader,
        server_writer,
        RouterRole::Server,
        RouterConfig::default(),
    )
    .unwrap();
    assert_eq!(server.sender().open_stream().unwrap().stream_id().get(), 2);
    assert_eq!(server.sender().open_stream().unwrap().stream_id().get(), 4);
}

#[tokio::test]
async fn active_stream_limit_is_enforced() {
    let config = RouterConfig {
        max_active_streams: 1,
        ..RouterConfig::default()
    };
    let (router_io, _peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(reader, writer, RouterRole::Client, config).unwrap();
    let first = router.sender().open_stream().unwrap();
    let error = match router.sender().open_stream() {
        Err(error) => error,
        Ok(_) => panic!("expected active stream limit error"),
    };
    assert!(matches!(error.as_ref(), RouterError::TooManyStreams(1)));
    drop(first);
    assert!(router.sender().open_stream().is_ok());
}

#[tokio::test]
async fn routes_registered_streams() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let router = FrameRouter::start(
        router_reader,
        router_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    let stream_id = inbox.stream_id();

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, stream_id, b"metadata"),
    )
    .await
    .unwrap();
    let routed = inbox.recv().await.unwrap().unwrap();
    assert_eq!(routed.frame().kind(), FrameKind::Entry);
    assert_eq!(routed.frame().payload(), &Bytes::from_static(b"metadata"));

    router
        .sender()
        .send(frame(FrameKind::Ack, stream_id, b"ok"))
        .await
        .unwrap();
    let outbound = crate::protocol::read_frame(&mut peer_reader).await.unwrap();
    assert_eq!(outbound.kind(), FrameKind::Ack);
    assert_eq!(outbound.stream_id(), stream_id);
}

#[tokio::test]
async fn accepts_peer_opened_stream_and_routes_followups() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let mut router = FrameRouter::start(
        router_reader,
        router_writer,
        RouterRole::Server,
        RouterConfig::default(),
    )
    .unwrap();
    let stream_id = StreamId::new(77);

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::ScanRequest, stream_id, b"request"),
    )
    .await
    .unwrap();
    let mut incoming = router.incoming().recv().await.unwrap().unwrap();
    assert_eq!(incoming.stream_id(), stream_id);
    assert_eq!(incoming.first.frame().kind(), FrameKind::ScanRequest);

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, stream_id, b"entry"),
    )
    .await
    .unwrap();
    let followup = incoming.inbox.recv().await.unwrap().unwrap();
    assert_eq!(followup.frame().kind(), FrameKind::Entry);
}

#[tokio::test]
async fn rejects_peer_streams_from_local_namespace() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let mut router = FrameRouter::start(
        router_reader,
        router_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::ScanRequest, StreamId::new(3), b"bad"),
    )
    .await
    .unwrap();
    let error = match router.incoming().recv().await {
        Err(error) => error,
        Ok(_) => panic!("expected peer namespace error"),
    };
    assert!(matches!(
        error.as_ref(),
        RouterError::InvalidPeerStreamId {
            role: RouterRole::Client,
            stream_id: 3
        }
    ));
}

#[tokio::test]
async fn aborted_fetch_discards_queued_and_late_payload_without_unbinding_other_streams() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let config = RouterConfig {
        max_active_streams: 2,
        max_inbound_frames: 1,
        ..RouterConfig::default()
    };
    let router =
        FrameRouter::start(router_reader, router_writer, RouterRole::Client, config).unwrap();
    let sender = router.sender();
    let mut abandoned = sender.open_stream().unwrap();
    let old = abandoned.stream_id();
    let mut live = sender.open_stream().unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Data, old, b"before cancel"),
    )
    .await
    .unwrap();
    assert!(abandoned.recv().await.unwrap().is_some());

    abandoned.abandon_fetch();
    assert!(
        matches!(sender.open_stream(), Err(error) if matches!(*error, RouterError::TooManyStreams(2)))
    );
    write_frame(&mut peer_writer, &frame(FrameKind::Data, old, b"late data"))
        .await
        .unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::FileEnd, old, b"late footer"),
    )
    .await
    .unwrap();
    write_frame(
        &mut peer_writer,
        &frame(
            FrameKind::HashResult,
            live.stream_id(),
            b"independent reply",
        ),
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), live.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.frame().payload().as_ref(), b"independent reply");
}

#[tokio::test]
async fn rejects_non_opening_frame_for_unknown_peer_stream() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let mut router = FrameRouter::start(
        router_reader,
        router_writer,
        RouterRole::Server,
        RouterConfig::default(),
    )
    .unwrap();

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, StreamId::new(77), b"bad"),
    )
    .await
    .unwrap();
    let error = match router.incoming().recv().await {
        Err(error) => error,
        Ok(_) => panic!("expected stream opener error"),
    };
    assert!(matches!(
        error.as_ref(),
        RouterError::InvalidStreamOpen {
            stream_id: 77,
            kind: FrameKind::Entry
        }
    ));
}

#[tokio::test]
async fn inbound_frame_budget_applies_backpressure_until_frame_drop() {
    let config = RouterConfig {
        max_inbound_frames: 1,
        ..RouterConfig::default()
    };
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let router =
        FrameRouter::start(router_reader, router_writer, RouterRole::Client, config).unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    let stream_id = inbox.stream_id();

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, stream_id, b"first"),
    )
    .await
    .unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, stream_id, b"second"),
    )
    .await
    .unwrap();

    let first = inbox.recv().await.unwrap().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), inbox.recv())
            .await
            .is_err()
    );
    drop(first);
    let second = tokio::time::timeout(Duration::from_secs(1), inbox.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(second.frame().payload(), &Bytes::from_static(b"second"));
}

#[tokio::test]
async fn control_ping_is_answered_without_an_inbox() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let _router = FrameRouter::start(
        router_reader,
        router_writer,
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();

    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Ping, StreamId::CONTROL, b"ping"),
    )
    .await
    .unwrap();
    let pong = tokio::time::timeout(
        Duration::from_secs(1),
        crate::protocol::read_frame(&mut peer_reader),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pong.kind(), FrameKind::Pong);
    assert_eq!(pong.payload(), &Bytes::from_static(b"ping"));
}

#[tokio::test]
async fn idle_timeout_allows_quiescence_and_aborts_an_unanswered_request() {
    let idle_timeout = Duration::from_millis(150);
    let config = RouterConfig {
        idle_timeout: Some(idle_timeout),
        ..RouterConfig::default()
    };
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let router =
        FrameRouter::start(router_reader, router_writer, RouterRole::Client, config).unwrap();
    let sender = router.sender();
    let mut first = sender.open_stream().unwrap();
    sender
        .send(frame(FrameKind::HashRequest, first.stream_id(), b"first"))
        .await
        .unwrap();
    crate::protocol::read_frame(&mut peer_reader).await.unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::HashResult, first.stream_id(), b"hash"),
    )
    .await
    .unwrap();
    assert!(first.recv().await.unwrap().is_some());
    drop(first);

    // Between requests, local work may take several I/O timeout windows.
    assert!(tokio::time::timeout(idle_timeout * 3, sender.closed())
        .await
        .is_err());

    let mut inbox = sender.open_stream().unwrap();
    sender
        .send(frame(FrameKind::HashRequest, inbox.stream_id(), b"second"))
        .await
        .unwrap();
    let request = crate::protocol::read_frame(&mut peer_reader).await.unwrap();
    assert_eq!(request.stream_id(), inbox.stream_id());
    let error = tokio::time::timeout(idle_timeout * 4, inbox.recv())
        .await
        .expect("unanswered request escaped the configured timeout")
        .unwrap_err();
    assert!(matches!(*error, RouterError::IdleTimeoutExceeded));
}

#[tokio::test]
async fn idle_timeout_aborts_a_partial_header_without_an_active_stream() {
    let (router_io, mut peer) = tokio::io::duplex(64);
    let (reader, writer) = tokio::io::split(router_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            idle_timeout: Some(Duration::from_millis(50)),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    peer.write_all(&[0]).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), router.sender().closed())
        .await
        .expect("partial header escaped the configured timeout");
    assert!(matches!(*error, RouterError::IdleTimeoutExceeded));
}

/// A session that keeps receiving frames resets the idle deadline each
/// time and must survive windows far beyond the configured timeout.
#[tokio::test]
async fn steady_frames_never_trip_idle_deadline() {
    let config = RouterConfig {
        idle_timeout: Some(Duration::from_millis(200)),
        ..RouterConfig::default()
    };
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let router =
        FrameRouter::start(router_reader, router_writer, RouterRole::Client, config).unwrap();
    let mut inbox = router.sender().open_stream().unwrap();
    let stream_id = inbox.stream_id();

    // Frames arrive well inside each 200 ms window; five windows pass,
    // far beyond the timeout, without tripping it.
    for tick in 0..5 {
        write_frame(
            &mut peer_writer,
            &Frame::new(
                FrameKind::Entry,
                FrameFlags::empty(),
                stream_id,
                Bytes::from(format!("tick {tick}")),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let routed = tokio::time::timeout(Duration::from_millis(500), inbox.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            routed.frame().payload(),
            &Bytes::from(format!("tick {tick}"))
        );
    }

    // Session is still healthy: a final frame routes normally.
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Entry, stream_id, b"final"),
    )
    .await
    .unwrap();
    let routed = tokio::time::timeout(Duration::from_millis(500), inbox.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(routed.frame().payload(), &Bytes::from_static(b"final"));
}

/// --bwlimit paces outbound `Data` payload bytes across all streams while
/// control frames bypass the limiter entirely.
#[tokio::test]
async fn data_frames_are_paced_by_payload_limit() {
    let config = RouterConfig {
        // 1 KiB/s with a 1 KiB burst: the first frame is free, the second
        // identical frame must wait a full second.
        outbound_payload_limit: NonZeroU64::new(1024),
        ..RouterConfig::default()
    };
    let (router_io, peer_io) = tokio::io::duplex(64 * 1024);
    let (router_reader, router_writer) = tokio::io::split(router_io);
    let (mut peer_reader, _peer_writer) = tokio::io::split(peer_io);
    let router =
        FrameRouter::start(router_reader, router_writer, RouterRole::Client, config).unwrap();
    let inbox = router.sender().open_stream().unwrap();
    let stream_id = inbox.stream_id();

    let data = frame(FrameKind::Data, stream_id, &[0_u8; 1024]);
    let start = std::time::Instant::now();
    router.sender().send(data.clone()).await.unwrap();
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        crate::protocol::read_frame(&mut peer_reader),
    )
    .await
    .expect("first data frame must pass within the burst")
    .unwrap();
    assert_eq!(first.kind(), FrameKind::Data);

    // Second 1 KiB frame: burst budget spent, ~1 s token deficit.
    router.sender().send(data).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        crate::protocol::read_frame(&mut peer_reader),
    )
    .await
    .expect("second data frame must still arrive")
    .unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900),
        "paced frame arrived too early: {elapsed:?}"
    );

    // Once the paced data is written, Ack incurs no additional token
    // delay even though the bucket is exhausted.
    let ack = frame(FrameKind::Ack, stream_id, b"ok");
    router.sender().send(ack).await.unwrap();
    let control = tokio::time::timeout(
        Duration::from_millis(250),
        crate::protocol::read_frame(&mut peer_reader),
    )
    .await
    .expect("control frames must bypass the payload limiter")
    .unwrap();
    assert_eq!(control.kind(), FrameKind::Ack);
}

#[tokio::test]
async fn inbound_completion_and_eof_pass_a_saturated_bulk_budget() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let (_peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_inbound_frames: 1,
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let mut bulk = sender.open_stream().unwrap();
    let mut completing = sender.open_stream().unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Data, bulk.stream_id(), b"held"),
    )
    .await
    .unwrap();
    let held = bulk.recv().await.unwrap().unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Data, bulk.stream_id(), b"parked"),
    )
    .await
    .unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Ack, completing.stream_id(), b"ok"),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        assert_eq!(
            completing.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::Ack
        );
        peer_writer.shutdown().await.unwrap();
        let error = sender.closed().await;
        assert!(
            matches!(*error, RouterError::CapacityExhausted("inbound at EOF")),
            "{error}"
        );
    })
    .await
    .unwrap();
    assert_eq!(held.frame().payload(), &Bytes::from_static(b"held"));
}

#[tokio::test]
async fn pong_does_not_wait_for_bulk_admission_or_prevent_eof() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let (release, gate) = oneshot::channel();
    let mut router = FrameRouter::start(
        reader,
        GatedFlush {
            writer,
            release: Some(gate),
            fail: false,
        },
        RouterRole::Client,
        RouterConfig {
            max_outbound_frames: 1,
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let stream = sender.open_stream().unwrap();
    sender
        .send(frame(FrameKind::Data, stream.stream_id(), b"bulk"))
        .await
        .unwrap();
    assert_eq!(
        crate::protocol::read_frame(&mut peer_reader)
            .await
            .unwrap()
            .kind(),
        FrameKind::Data
    );
    assert_eq!(sender.inner.outbound.frames.available_permits(), 0);
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Ping, StreamId::CONTROL, b"ping"),
    )
    .await
    .unwrap();
    peer_writer.shutdown().await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), sender.closed())
        .await
        .unwrap();
    assert!(matches!(*error, RouterError::TransportEof));
    release.send(()).unwrap();
    let pong = crate::protocol::read_frame(&mut peer_reader).await.unwrap();
    assert_eq!(pong.kind(), FrameKind::Pong);
    assert_eq!(pong.payload(), &Bytes::from_static(b"ping"));
    router.finish().await.unwrap();
}

#[tokio::test]
async fn client_rejects_server_opener_at_header_without_waiting_for_payload() {
    let (reader, mut peer) = tokio::io::duplex(64);
    let router = FrameRouter::start(
        reader,
        tokio::io::sink(),
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    let mut encoded = Vec::new();
    write_frame(
        &mut encoded,
        &frame(FrameKind::ScanRequest, StreamId::new(2), b"body"),
    )
    .await
    .unwrap();
    peer.write_all(&encoded[..12]).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), router.sender().closed())
        .await
        .unwrap();
    assert!(matches!(
        *error,
        RouterError::InvalidPeerStreamId {
            role: RouterRole::Client,
            stream_id: 2
        }
    ));
}

#[tokio::test]
async fn pong_bypasses_a_waiting_bandwidth_reservation() {
    let (router_io, peer_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_io);
    let mut router = FrameRouter::start(
        reader,
        writer,
        RouterRole::Client,
        RouterConfig {
            max_outbound_frames: 1,
            outbound_payload_limit: NonZeroU64::new(1),
            ..RouterConfig::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let inbox = sender.open_stream().unwrap();
    sender
        .send(frame(FrameKind::Data, inbox.stream_id(), &[0; 1024]))
        .await
        .unwrap();
    write_frame(
        &mut peer_writer,
        &frame(FrameKind::Ping, StreamId::CONTROL, b"ping"),
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(1),
        crate::protocol::read_frame(&mut peer_reader),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reply.kind(), FrameKind::Pong);
    router.shutdown().await.unwrap();
}
