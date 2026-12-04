//! Regression tests for the agent stdio transport boundary.
//!
//! In-memory router/protocol tests use `tokio::io::duplex`, an unbuffered
//! pipe. Real `sy __serve` sessions instead write to process stdio, where
//! `tokio::io::stdout()` wraps `std::io::Stdout` — a LineWriter that holds
//! newlineless binary frames indefinitely. The router must flush every frame
//! it reports as written, or a scan response (whose Entry payloads contain
//! newlines only by hash coincidence) stalls mid-frame and the session
//! deadlocks waiting for EntryEnd/Ack.

use std::process::Stdio;
use std::time::Duration;

use futures::StreamExt;
use tokio::process::Command;

use sy::engine::scan::ScanRequest;
use sy::remote::runtime::ClientRemoteSession;

fn sy_bin() -> String {
    env!("CARGO_BIN_EXE_sy").to_string()
}

/// One scan over a spawned `sy __serve` child's real stdio must terminate.
///
/// The entry and directory names deliberately contain no `\n` bytes, and
/// EntryEnd carries none at all, so without a per-frame flush the scan
/// stream can never reach its end: LineWriter only releases bytes up to a
/// newline, and the 1 KiB buffer never overflows with this payload. The
/// timeout turns that hang into a clear regression failure.
#[tokio::test]
async fn stdio_scan_completes_over_line_buffered_pipe() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    std::fs::write(root.path().join("alpha"), b"alpha content").unwrap();
    std::fs::write(root.path().join("nested/beta"), b"beta content").unwrap();

    let mut child = Command::new(sy_bin())
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();

    let session = ClientRemoteSession::connect(
        child_stdout,
        child_stdin,
        sy::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: root.path(),
            source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();

    let entries = session.scan(ScanRequest::default()).await.unwrap();

    let mut paths = Vec::new();
    let mut entries = Box::pin(entries);
    while let Some(entry) = tokio::time::timeout(Duration::from_secs(30), entries.next())
        .await
        .expect("scan stream stalled: a newlineless frame was not flushed")
    {
        paths.push(
            entry
                .expect("scan stream failed")
                .path
                .as_path()
                .to_path_buf(),
        );
    }
    paths.sort();

    assert_eq!(
        paths,
        vec![
            std::path::PathBuf::from("alpha"),
            std::path::PathBuf::from("nested"),
            std::path::PathBuf::from("nested/beta"),
        ]
    );

    // Dropping the session drops the router and its writer task, closing the
    // child's stdin pipe; the agent must observe EOF at a frame boundary,
    // drain remaining acknowledgements, and terminate promptly. Exit status
    // on clean EOF is pinned by `stdio_agent_exits_zero_on_clean_eof`.
    drop(session);
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("agent did not exit after stdin EOF")
        .unwrap();
}

/// A one-frame client queue cannot buffer even one bulk stream. Independent
/// consumers must drain both fetches while a small hash RPC makes progress.
#[cfg(unix)]
#[tokio::test]
async fn constrained_stdio_queues_allow_concurrent_fetches_and_hash() {
    use sy::endpoint::{io::ExpectedDestination, local::LocalEndpoint, Endpoint};
    use sy::remote::{
        fetch::{acknowledge_fetch, fetch_file, FetchPolicy},
        router::RouterConfig,
    };

    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let endpoint = LocalEndpoint::new(destination.path().to_path_buf());
    const FILE_BYTES: usize = 4 * 1024 * 1024;
    let first = vec![b'a'; FILE_BYTES];
    let second = vec![b'b'; FILE_BYTES];
    let small = b"independent hash request";
    for (name, bytes) in [
        ("alpha", first.as_slice()),
        ("beta", second.as_slice()),
        ("small", small.as_slice()),
    ] {
        std::fs::write(source.path().join(name), bytes).unwrap();
    }
    let mut child = Command::new(sy_bin())
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let reader = child.stdout.take().unwrap();
    let writer = child.stdin.take().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut session = ClientRemoteSession::connect(
            reader,
            writer,
            sy::remote::operand::SessionQuery::Source {
                path: source.path(),
                contents: true,
                intent: Default::default(),
            },
            RouterConfig {
                max_active_streams: 3,
                max_inbound_frames: 1,
                max_outbound_frames: 1,
                max_inbound_bytes: sy::protocol::MAX_FRAME_PAYLOAD as u64,
                max_outbound_bytes: sy::protocol::MAX_FRAME_PAYLOAD as u64,
                idle_timeout: Some(Duration::from_secs(10)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut scan = Box::pin(session.scan(ScanRequest::default()).await.unwrap());
        let mut entries = Vec::new();
        while let Some(entry) = scan.next().await {
            entries.push(entry.unwrap());
        }
        drop(scan);
        assert_eq!(entries.len(), 3);
        let entry = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.path.as_path() == std::path::Path::new(name))
                .unwrap()
        };
        let fetch = |name: &'static str, bytes: &[u8]| {
            let digest = blake3::hash(bytes);
            let session = &session;
            let endpoint = &endpoint;
            async move {
                let entry = entry(name);
                let writer = endpoint
                    .begin_write(entry.path.as_path(), ExpectedDestination::Absent)
                    .await
                    .unwrap();
                let sender = session.sender();
                let limiter = std::sync::Arc::new(sy::sync::ratelimit::RateLimiter::new(
                    std::num::NonZeroU64::new(2 * 1024 * 1024).unwrap(),
                ));
                let (capture, mut writer) = fetch_file(
                    &sender,
                    entry,
                    session.server().platform.os,
                    writer,
                    FetchPolicy {
                        compression: None,
                        rate_limiter: Some(&limiter),
                        preservation: Default::default(),
                        capabilities: session.capabilities(),
                    },
                )
                .await
                .unwrap();
                acknowledge_fetch(&sender, capture.payload.stream_id)
                    .await
                    .unwrap();
                assert_eq!(capture.payload.summary.digest, *digest.as_bytes());
                assert_eq!(writer.staged_hash().await.unwrap(), Some(digest));
                writer.abort().await.unwrap();
            }
        };
        let hash = async {
            // Observe both real writers before issuing the third request so
            // its success cannot come from running ahead of bulk traffic.
            loop {
                let partial = std::fs::read_dir(destination.path())
                    .unwrap()
                    .filter(|stage| {
                        std::fs::metadata(stage.as_ref().unwrap().path().join("contents"))
                            .is_ok_and(|stat| (1..FILE_BYTES as u64).contains(&stat.len()))
                    })
                    .count();
                if partial == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(
                session.content_hash(entry("small")).await.unwrap(),
                *blake3::hash(small).as_bytes()
            );
        };
        tokio::join!(fetch("alpha", &first), fetch("beta", &second), hash);
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
        session.finish().await.unwrap();
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .expect("real-pipe session stalled under a one-frame queue budget");
}

/// After a completed session, the client drops its transport handles (the
/// usual way an SSH client ends a push: the `sy` process closes stdin). The
/// agent must observe clean EOF at a frame boundary, finish remaining
/// acknowledgements, and exit 0 — EOF is a peer hangup, not an I/O error.
///
/// EOF mid-frame remains an error: a header that promises payload bytes and
/// never delivers them is truncation and must be loud.
#[tokio::test]
async fn stdio_agent_exits_zero_on_clean_eof() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"content").unwrap();

    let mut child = Command::new(sy_bin())
        .arg("__serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();

    let session = ClientRemoteSession::connect(
        child_stdout,
        child_stdin,
        sy::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: root.path(),
            source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();

    let entries = session.scan(ScanRequest::default()).await.unwrap();
    let count = Box::pin(entries).count().await;
    assert_eq!(count, 1, "scan should list the one file");

    drop(session);

    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("agent did not exit after stdin EOF")
        .unwrap();
    assert!(
        status.success(),
        "agent must exit 0 on clean EOF at a frame boundary, got {status}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn constrained_agent_refuses_over_window_push_and_accepts_a_retry() {
    use sy::engine::namespace::NamespaceParent;
    use sy::protocol::{
        CapabilitySet, Frame, FrameFlags, FrameKind, RelativeWirePath, WireFileBegin, WireFileEnd,
    };

    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 128 || exit 92; exec \"$1\" __serve", "sh"])
        .arg(sy_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut session = ClientRemoteSession::connect(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        assert!(session
            .server()
            .capabilities
            .contains(CapabilitySet::SERIAL_FILE_WINDOW));
        let namespace = session
            .request_handle()
            .begin_namespace_qualification()
            .await
            .unwrap();
        namespace.qualify(NamespaceParent::Root).await.unwrap();
        namespace.seal().await.unwrap();
        let sender = session.sender();

        let open = |name: &'static [u8]| {
            let sender = sender.clone();
            async move {
                let inbox = sender.open_stream().unwrap();
                let stream = inbox.stream_id();
                let path = RelativeWirePath::from_components([name]).unwrap();
                let begin = WireFileBegin::whole(path, 0);
                let end = WireFileEnd::new(0, *blake3::hash(b"").as_bytes());
                for frame in [
                    Frame::new(
                        FrameKind::FileBegin,
                        FrameFlags::empty(),
                        stream,
                        begin.encode().unwrap(),
                    )
                    .unwrap(),
                    Frame::new(
                        FrameKind::FileEnd,
                        FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                        stream,
                        end.encode().unwrap(),
                    )
                    .unwrap(),
                ] {
                    sender.send(frame).await.unwrap();
                }
                inbox
            }
        };
        let mut first = open(b"first").await;
        assert_eq!(
            first.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::FileReady
        );
        let mut second = open(b"second").await;
        let refusal = second.recv().await.unwrap().unwrap();
        assert_eq!(refusal.frame().kind(), FrameKind::Error);
        assert_eq!(refusal.frame().flags(), FrameFlags::FINAL);
        assert!(refusal
            .frame()
            .payload()
            .ends_with(b"too many concurrent PUSH files"));
        drop(refusal);

        let publish = |stream| {
            let sender = sender.clone();
            async move {
                sender
                    .send(
                        Frame::new(
                            FrameKind::FilePublish,
                            FrameFlags::empty(),
                            stream,
                            bytes::Bytes::new(),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
        };
        // A queued Publish for the refused stream must leave this session live.
        publish(second.stream_id()).await;
        drop(second);
        publish(first.stream_id()).await;
        assert_eq!(
            first.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::Ack
        );
        assert!(!root.path().join("second").exists());
        let mut second = open(b"second").await;
        assert_eq!(
            second.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::FileReady
        );
        publish(second.stream_id()).await;
        assert_eq!(
            second.recv().await.unwrap().unwrap().frame().kind(),
            FrameKind::Ack
        );
        session.finish().await.unwrap();
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .unwrap();
    assert!(root.path().join("first").is_file());
    assert!(root.path().join("second").is_file());
}
