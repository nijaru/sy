use super::*;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    flushes: Vec<usize>,
}

struct RecordingWriter {
    output: Arc<Mutex<Output>>,
    blocked: Arc<AtomicBool>,
    reached: Arc<tokio::sync::Notify>,
}

impl AsyncWrite for RecordingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.output.lock().unwrap().bytes.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.reached.notify_one();
        if self.blocked.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        let mut output = self.output.lock().unwrap();
        let len = output.bytes.len();
        output.flushes.push(len);
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[tokio::test]
async fn queued_frames_coalesce_with_exact_order_and_bounded_batches() {
    let output = Arc::new(Mutex::new(Output::default()));
    let (reader, _peer) = tokio::io::duplex(64);
    let mut router = FrameRouter::start(
        reader,
        RecordingWriter {
            output: output.clone(),
            blocked: Arc::new(AtomicBool::new(false)),
            reached: Arc::new(tokio::sync::Notify::new()),
        },
        RouterRole::Client,
        RouterConfig::default(),
    )
    .unwrap();
    let sender = router.sender();
    let inbox = sender.open_stream().unwrap();
    let mut expected = Vec::new();
    // No yield before all frames are queued: batch boundaries are deterministic.
    for index in 0..70 {
        let size = match index {
            33 | 34 => 140 * 1024,
            65 => MAX_FRAME_PAYLOAD,
            _ => 1000,
        };
        let frame = Frame::new(
            FrameKind::Data,
            crate::protocol::FrameFlags::empty(),
            inbox.stream_id(),
            bytes::Bytes::from(vec![index as u8; size]),
        )
        .unwrap();
        write_frame(&mut expected, &frame).await.unwrap();
        sender.send(frame).await.unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while output.lock().unwrap().bytes.len() != expected.len() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let output = output.lock().unwrap();
        assert_eq!(output.bytes, expected);
        assert!(output.flushes.len() < 12, "per-frame flushing returned");
        let mut start = 0;
        for end in &output.flushes {
            let mut encoded = &output.bytes[start..*end];
            let mut frames = 0;
            // Check batch boundaries using the unchanged wire lengths.
            while !encoded.is_empty() {
                let payload = u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize;
                encoded = &encoded[12 + payload..];
                frames += 1;
            }
            assert!(frames <= COALESCE_FRAMES);
            assert!(*end - start <= COALESCE_BYTES || frames == 1);
            start = *end;
        }
    }
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn coalesced_frames_retain_backpressure_until_flush_and_cancel_cleanly() {
    let output = Arc::new(Mutex::new(Output::default()));
    let reached = Arc::new(tokio::sync::Notify::new());
    let (reader, _peer) = tokio::io::duplex(64);
    let mut router = FrameRouter::start(
        reader,
        RecordingWriter {
            output,
            blocked: Arc::new(AtomicBool::new(true)),
            reached: reached.clone(),
        },
        RouterRole::Client,
        RouterConfig {
            max_outbound_frames: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let inbox = sender.open_stream().unwrap();
    let frame = Frame::new(
        FrameKind::Data,
        crate::protocol::FrameFlags::empty(),
        inbox.stream_id(),
        bytes::Bytes::from_static(b"data"),
    )
    .unwrap();
    for _ in 0..4 {
        sender.send(frame.clone()).await.unwrap();
    }
    reached.notified().await;
    assert_eq!(sender.inner.outbound.frames.available_permits(), 0);
    let mut waiting = Box::pin(sender.send(frame));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
            .await
            .is_err()
    );
    sender.fail(Arc::new(RouterError::PeerError));
    assert!(matches!(
        *waiting.await.unwrap_err(),
        RouterError::PeerError
    ));
    router.shutdown().await.unwrap();
    assert_eq!(sender.inner.outbound.frames.available_permits(), 4);
}

#[tokio::test]
async fn paced_writer_flushes_ready_batch_before_waiting_for_tokens() {
    let output = Arc::new(Mutex::new(Output::default()));
    let reached = Arc::new(tokio::sync::Notify::new());
    let (reader, _peer) = tokio::io::duplex(64);
    let mut router = FrameRouter::start(
        reader,
        RecordingWriter {
            output: output.clone(),
            blocked: Arc::new(AtomicBool::new(false)),
            reached: reached.clone(),
        },
        RouterRole::Client,
        RouterConfig {
            outbound_payload_limit: NonZeroU64::new(1024),
            ..Default::default()
        },
    )
    .unwrap();
    let sender = router.sender();
    let inbox = sender.open_stream().unwrap();
    for bytes in [512, 512, 1024] {
        sender
            .send(
                Frame::new(
                    FrameKind::Data,
                    crate::protocol::FrameFlags::empty(),
                    inbox.stream_id(),
                    vec![0; bytes],
                )
                .unwrap(),
            )
            .await
            .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
        .await
        .unwrap();
    assert_eq!(output.lock().unwrap().flushes[0], 1024 + 2 * 12);
    router.shutdown().await.unwrap();
}
