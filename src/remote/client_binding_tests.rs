use super::*;
use crate::remote::router::RouterConfig;
use crate::rooted_fs::operand::SourceShape;
use futures::TryStreamExt;

#[cfg(feature = "ssh")]
#[tokio::test]
async fn pull_read_flight_respects_peer_admission_and_explicit_limits() {
    use std::num::NonZeroUsize;
    let root = tempfile::tempdir().unwrap();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        read,
        write,
        Default::default(),
    ));
    let (read, write) = tokio::io::split(client);
    let mut session = ClientRemoteSession::connect(
        read,
        write,
        crate::remote::operand::SessionQuery::Source {
            path: root.path(),
            contents: true,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    let window = |session: &ClientRemoteSession, files| {
        session
            .request_handle()
            .preflight_window(NonZeroUsize::new(files).unwrap())
            .get()
    };
    let wide = crate::resource::ProcessProfile::supports_wide_transfers();
    assert_eq!(window(&session, 128), if wide { 64 } else { 16 });
    assert_eq!(window(&session, 2), 2);
    assert_eq!(session.sender().preflight_window().get(), 16);
    // An older wide-transfer agent doesn't bound native preflight reads.
    session
        .server
        .capabilities
        .remove(CapabilitySet::BOUNDED_PREFLIGHT_READS);
    assert_eq!(window(&session, 128), 16);
    drop(session);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn acquisition_is_one_shared_acknowledged_epoch_for_all_handles() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing/parent");
        let selected = RelativePath::new("renamed").unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));
        let intent = crate::protocol::SessionIntent {
            preservation: crate::protocol::PreservationRequest {
                hardlinks: true,
                ..Default::default()
            },
            follow_source_symlinks: true,
        };
        let mut client = ClientRemoteSession::connect(
            reader,
            writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root.join(selected.as_path()),
                preview: false,
                intent,
                source: SourceShape::Leaf {
                    name: RelativePath::new("original").unwrap(),
                },
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let first = client.request_handle();
        let second = first.clone();
        let independently_obtained = client.request_handle();
        assert!(first.binding().pending);
        let namespace = first.begin_namespace_qualification().await.unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let (a, b) = tokio::join!(
            first.acquire_root_for_create(&selected),
            second.acquire_root_for_create(&selected),
        );
        a.unwrap();
        b.unwrap();
        let newly_obtained = client.request_handle();
        for handle in [&first, &second, &independently_obtained, &newly_obtained] {
            assert!(!handle.binding().pending);
            assert_eq!(handle.intent(), intent);
            assert!(handle
                .binding()
                .capabilities
                .contains(crate::protocol::CapabilitySet::HARDLINK));
            handle.acquire_root_for_create(&selected).await.unwrap();
        }
        newly_obtained
            .replace_symlink(&selected, Path::new("opaque-target"), None, None)
            .await
            .unwrap();
        let entries: Vec<_> = independently_obtained
            .scan_entry(Default::default(), selected)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            std::fs::read_link(root.join("renamed")).unwrap(),
            Path::new("opaque-target")
        );
        client.finish().await.unwrap();
        server.await.unwrap().unwrap();
    })
    .await
    .expect("shared acquisition did not drain");
}

#[tokio::test]
async fn interrupted_acquisition_fails_the_session_instead_of_retrying_an_unknown_epoch() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing/parent");
        let selected = RelativePath::new("renamed").unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let (received, request_received) = tokio::sync::oneshot::channel();
        let (resume, resumed) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut session = crate::remote::runtime::ServerRemoteSession::accept(
                server_reader,
                server_writer,
                RouterConfig::default(),
            )
            .await
            .unwrap();
            let Some(crate::remote::runtime::IncomingRequest::AcquireRoot(incoming)) =
                session.next_request().await.unwrap()
            else {
                panic!("missing acquisition request")
            };
            received.send(()).unwrap();
            resumed.await.unwrap();
            // Cancellation can leave completion uncertain. This deliberately
            // holds the request before native admission; shutdown must close
            // that admission too, not allow a second acquisition attempt.
            let result = session.acquire_root(incoming).await;
            let _ = session.shutdown().await;
            result
        });
        let mut client = ClientRemoteSession::connect(
            reader,
            writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root.join(selected.as_path()),
                preview: false,
                intent: Default::default(),
                source: SourceShape::Leaf {
                    name: RelativePath::new("original").unwrap(),
                },
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let handle = client.request_handle();
        let attempt_handle = handle.clone();
        let attempt_name = selected.clone();
        let attempt =
            tokio::spawn(
                async move { attempt_handle.acquire_root_for_create(&attempt_name).await },
            );
        request_received.await.unwrap();
        attempt.abort();
        assert!(attempt.await.unwrap_err().is_cancelled());
        assert!(handle.acquire_root_for_create(&selected).await.is_err());
        assert!(handle.binding().pending);
        let _ = client.shutdown().await;
        resume.send(()).unwrap();
        assert!(server.await.unwrap().is_err());
        assert!(!root.parent().unwrap().exists());
    })
    .await
    .expect("interrupted acquisition did not drain");
}

#[tokio::test]
async fn acquisition_cannot_downgrade_or_expand_the_accepted_session_contract() {
    use crate::protocol::{
        read_frame, write_frame, CapabilitySet, Frame, FrameFlags, SessionIntent,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (mandatory, expand) in [(false, false), (true, false), (true, true)] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing");
        let intent = SessionIntent {
            preservation: crate::protocol::PreservationRequest {
                hardlinks: mandatory,
                ..Default::default()
            },
            follow_source_symlinks: true,
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
        let peer = tokio::spawn(async move {
            let opened = crate::remote::server_handshake(&mut server_reader, &mut server_writer)
                .await
                .unwrap();
            assert_eq!(opened.intent, intent);
            let request = read_frame(&mut server_reader).await.unwrap();
            assert_eq!(request.kind(), FrameKind::AcquireRoot);
            let mut ready = opened.ready;
            ready.pending = false;
            if expand {
                ready
                    .capabilities
                    .insert(CapabilitySet::from_bits_retain(1 << 63));
            } else {
                ready.capabilities.remove(CapabilitySet::HARDLINK);
            }
            let ack = Frame::new(
                FrameKind::Ack,
                FrameFlags::empty(),
                request.stream_id(),
                ready.encode().unwrap(),
            )
            .unwrap();
            write_frame(&mut server_writer, &ack).await.unwrap();
            server_writer.flush().await.unwrap();
            let mut byte = [0];
            assert_eq!(server_reader.read(&mut byte).await.unwrap(), 0);
        });
        let mut client = ClientRemoteSession::connect(
            reader,
            writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root,
                source: SourceShape::Directory { basename: None },
                preview: false,
                intent,
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let handle = client.request_handle();
        let result = handle
            .acquire_root_for_create(&RelativePath::new("file").unwrap())
            .await;
        let pending = handle.binding().pending;
        let retained_intent = handle.intent();
        let _ = client.shutdown().await;
        peer.await.unwrap();
        assert!(
            result.is_err(),
            "accepted changed capabilities: mandatory={mandatory}, expand={expand}"
        );
        assert!(pending);
        assert_eq!(retained_intent, intent);
        assert!(!root.exists());
    }
}
