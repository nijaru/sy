use super::*;
use crate::protocol::{read_frame, write_frame, NameFolding};
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
use bytes::Bytes;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, DuplexStream};

const DEADLINE: Duration = Duration::from_secs(10);

fn platform() -> PlatformOs {
    crate::protocol::Platform::current().os
}

fn rel(path: impl Into<std::path::PathBuf>) -> RelativePath {
    RelativePath::new(path).unwrap()
}

fn raw_peer(config: RouterConfig) -> (FrameRouter, DuplexStream) {
    let (client, peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(client);
    (
        FrameRouter::start(reader, writer, RouterRole::Client, config).unwrap(),
        peer,
    )
}

async fn opener(peer: &mut DuplexStream) -> (StreamId, WireNamespaceRequest) {
    let frame = read_frame(peer).await.unwrap();
    require_frame(
        &frame,
        frame.stream_id(),
        FrameKind::NamespaceRequest,
        FrameFlags::FINAL,
    )
    .unwrap();
    (
        frame.stream_id(),
        WireNamespaceRequest::decode(frame.payload()).unwrap(),
    )
}

async fn send_result(peer: &mut DuplexStream, id: StreamId, body: Bytes) {
    write_frame(
        peer,
        &Frame::new(
            FrameKind::NamespaceResult,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            id,
            body,
        )
        .unwrap(),
    )
    .await
    .unwrap();
}

async fn reply(peer: &mut DuplexStream, id: StreamId, result: WireNamespaceResult) {
    send_result(peer, id, result.encode().unwrap()).await;
    let ack = read_frame(peer).await.unwrap();
    require_frame(&ack, id, FrameKind::Ack, FrameFlags::empty()).unwrap();
    assert!(ack.payload().is_empty());
}

async fn begin_batch(
    client: &FrameRouter,
    peer: &mut DuplexStream,
) -> RemoteNamespaceQualification {
    let (namespace, ()) = tokio::join!(
        begin(
            client.sender(),
            platform(),
            false,
            false,
            CapabilitySet::NAMESPACE_PARENT_BATCH
        ),
        async {
            let (id, request) = opener(peer).await;
            assert_eq!(request, WireNamespaceRequest::Begin);
            reply(peer, id, WireNamespaceResult::BegunNonUniform).await;
        }
    );
    namespace.unwrap()
}

fn position_profile(n: usize) -> crate::protocol::WireParentProfile {
    let axes = [
        NameFolding::Exact,
        NameFolding::Folded,
        NameFolding::Unspecified,
    ];
    (
        crate::protocol::WireNamespaceSemantics {
            case: axes[n % 3],
            normalization: axes[n / 3 % 3],
        },
        WireMountCapabilities {
            mount_id: Some(n as u64),
            ..crate::protocol::test_mount()
        },
    )
}

#[tokio::test]
async fn observed_parents_split_by_count_and_bytes_and_reuse_positional_profiles() {
    tokio::time::timeout(DEADLINE, async {
        for byte_split in [false, true] {
            let (mut client, mut peer) = raw_peer(RouterConfig {
                max_inbound_frames: 1,
                max_outbound_frames: 1,
                ..RouterConfig::default()
            });
            let namespace = begin_batch(&client, &mut peer).await;
            assert!(namespace.wants_scanned_parents());
            let paths = if byte_split {
                // Two 65,524-byte encoded paths fit, but three don't.
                (0..5)
                    .map(|i| rel(format!("{i}/{}", "d".repeat(65_517))))
                    .collect::<Vec<_>>()
            } else {
                (0..129)
                    .map(|i| rel(format!("p{i:03}")))
                    .collect::<Vec<_>>()
            };
            let batches = if byte_split { [2, 2, 1] } else { [64, 64, 1] };
            let ((), ()) = tokio::join!(
                async {
                    namespace
                        .prime(
                            paths.iter().cloned().collect(),
                            &PreflightStop::default(),
                            ParentBatchKind::Observed,
                        )
                        .await
                        .unwrap();
                    {
                        let slot = namespace.planning.lock().unwrap();
                        let PlanningState::Ready(cache) = &*slot else {
                            panic!("prime did not finish");
                        };
                        assert!(cache.recent.is_none());
                        assert!(cache.profile.is_none());
                        assert!(cache.spool.is_none());
                        assert_eq!(cache.profiles.len(), paths.len());
                    }
                    // Read in reverse, not the request order. The peer is waiting
                    // for a root miss, so any single-parent RPC here fails the test.
                    for (n, path) in paths.iter().enumerate().rev() {
                        let (semantics, mount) = position_profile(n);
                        assert_eq!(
                            namespace
                                .profile(NamespaceParent::Directory(path.clone()))
                                .await
                                .unwrap(),
                            (semantics.into(), mount)
                        );
                    }
                    for parent in demand_parents() {
                        namespace.profile(parent).await.unwrap();
                    }
                    namespace.seal().await.unwrap();
                },
                async {
                    let mut at = 0;
                    for size in batches {
                        let (id, request) = opener(&mut peer).await;
                        let expected = paths[at..at + size]
                            .iter()
                            .map(|path| encode_relative_path(path.as_path()).unwrap())
                            .collect();
                        assert_eq!(request, WireNamespaceRequest::QualifyParents(expected));
                        reply(
                            &mut peer,
                            id,
                            WireNamespaceResult::QualifiedParents(
                                (at..at + size).map(position_profile).collect(),
                            ),
                        )
                        .await;
                        at += size;
                    }
                    for parent in demand_parents() {
                        let (id, request) = opener(&mut peer).await;
                        let expected = match parent {
                            NamespaceParent::Root => WireNamespaceParent::Root,
                            NamespaceParent::Directory(path) => WireNamespaceParent::Directory(
                                encode_relative_path(path.as_path()).unwrap(),
                            ),
                        };
                        assert_eq!(request, WireNamespaceRequest::Qualify(expected));
                        let (semantics, mount) = position_profile(at);
                        reply(
                            &mut peer,
                            id,
                            WireNamespaceResult::Qualified(semantics, mount),
                        )
                        .await;
                    }
                    let (id, request) = opener(&mut peer).await;
                    assert_eq!(request, WireNamespaceRequest::Seal);
                    reply(&mut peer, id, WireNamespaceResult::Sealed).await;
                }
            );
            peer.shutdown().await.unwrap();
            client.finish().await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn deferred_write_checks_share_the_preflight_window_before_seal() {
    tokio::time::timeout(DEADLINE, async {
        let (mut client, mut peer) = raw_peer(RouterConfig {
            max_active_streams: 5,
            ..RouterConfig::default()
        });
        let (namespace, ()) = tokio::join!(
            begin(client.sender(), platform(), false, false,
                CapabilitySet::NAMESPACE_PARENT_BATCH | CapabilitySet::NAMESPACE_NEW_PARENT_BATCH),
            async {
                let (id, request) = opener(&mut peer).await;
                assert_eq!(request, WireNamespaceRequest::Begin);
                reply(&mut peer, id, WireNamespaceResult::BegunNonUniform).await;
            }
        );
        let namespace = namespace.unwrap();
        for n in 0..5 * MAX_NAMESPACE_PARENTS {
            namespace.qualify_namespace_write(&rel(format!("d{n}/file"))).await.unwrap();
        }
        let (sealed, ()) = tokio::join!(namespace.seal(), async {
            // Withhold replies until the spooled batches and the tail are all in flight.
            let mut ids = Vec::new();
            for _ in 0..5 {
                let (id, request) = opener(&mut peer).await;
                assert!(matches!(request, WireNamespaceRequest::CheckParentsWrite(paths) if paths.len() == MAX_NAMESPACE_PARENTS));
                ids.push(id);
            }
            for id in ids.into_iter().rev() {
                reply(&mut peer, id, WireNamespaceResult::ParentsWritable).await;
            }
            let (id, request) = opener(&mut peer).await;
            assert_eq!(request, WireNamespaceRequest::Seal);
            reply(&mut peer, id, WireNamespaceResult::Sealed).await;
        });
        sealed.unwrap();
        peer.shutdown().await.unwrap();
        client.finish().await.unwrap();
    }).await.unwrap();
}

fn demand_parents() -> [NamespaceParent; 4] {
    [
        NamespaceParent::Root,
        NamespaceParent::Directory(rel("empty")),
        NamespaceParent::Directory(rel("missing")),
        NamespaceParent::Directory(rel("source-only")),
    ]
}

#[tokio::test]
async fn invalid_batch_results_are_never_acknowledged_or_installed() {
    tokio::time::timeout(DEADLINE, async {
        let valid =
            WireNamespaceResult::QualifiedParents(vec![position_profile(0), position_profile(1)])
                .encode()
                .unwrap();
        for body in [
            WireNamespaceResult::Sealed.encode().unwrap(),
            WireNamespaceResult::QualifiedParents(vec![position_profile(0)])
                .encode()
                .unwrap(),
            Bytes::from(postcard::to_allocvec(&(11_u32, vec![position_profile(0); 65])).unwrap()),
            Bytes::from_static(&[11, 1, 0xff, 0x7f]),
            valid.slice(..valid.len() - 1),
        ] {
            let (mut client, mut peer) = raw_peer(RouterConfig::default());
            let namespace = begin_batch(&client, &mut peer).await;
            let stop = PreflightStop::default();
            let (result, ()) = tokio::join!(
                namespace.prime(
                    [rel("a"), rel("b")].into(),
                    &stop,
                    ParentBatchKind::Observed
                ),
                async {
                    let (id, request) = opener(&mut peer).await;
                    assert!(matches!(request, WireNamespaceRequest::QualifyParents(_)));
                    send_result(&mut peer, id, body).await;
                    assert!(matches!(
                        read_frame(&mut peer).await,
                        Err(ProtocolError::CleanEof)
                    ));
                }
            );
            assert!(result.is_err());
            assert!(matches!(
                *namespace.planning.lock().unwrap(),
                PlanningState::Failed
            ));
            assert!(client.sender().open_stream().is_err());
            assert!(client.finish().await.is_err());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn uniform_new_parent_reply_requires_opt_in_and_a_present_tree() {
    let old = CapabilitySet::NAMESPACE_PARENT_BATCH | CapabilitySet::NAMESPACE_NEW_PARENT_BATCH;
    let current = old | CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS;
    tokio::time::timeout(DEADLINE, async {
        for (selected, pending, capabilities, accepted) in [
            (false, false, current, true),
            (false, false, old, false),
            (true, false, current, false),
            (false, true, current, false),
        ] {
            let (mut client, mut peer) = raw_peer(RouterConfig::default());
            let (result, ()) = tokio::join!(
                begin(client.sender(), platform(), selected, pending, capabilities),
                async {
                    let (id, request) = opener(&mut peer).await;
                    assert_eq!(request, WireNamespaceRequest::Begin);
                    let reply_kind = WireNamespaceResult::BegunUniformNewParents;
                    if accepted {
                        reply(&mut peer, id, reply_kind).await;
                    } else {
                        send_result(&mut peer, id, reply_kind.encode().unwrap()).await;
                    }
                }
            );
            if accepted {
                let namespace = result.unwrap();
                assert!(namespace.wants_new_parents());
                assert!(!namespace.wants_scanned_parents());
                assert!(!namespace.wants_scan_profiles());
                peer.shutdown().await.unwrap();
                client.finish().await.unwrap();
            } else {
                assert!(result.is_err());
                assert!(client.finish().await.is_err());
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_between_batches_prevents_another_request() {
    tokio::time::timeout(DEADLINE, async {
        let (mut client, mut peer) = raw_peer(RouterConfig::default());
        let namespace = begin_batch(&client, &mut peer).await;
        let parents = (0..65).map(|i| rel(format!("dir{i:02}"))).collect();
        let (tx, stop) = PreflightStop::channel();
        let (result, ()) = tokio::join!(namespace.prime(parents, &stop, ParentBatchKind::Observed), async {
            let (id, request) = opener(&mut peer).await;
            assert!(matches!(request, WireNamespaceRequest::QualifyParents(paths) if paths.len() == 64));
            tx.send_replace(true);
            reply(&mut peer, id, WireNamespaceResult::QualifiedParents(vec![position_profile(0); 64])).await;
        });
        assert!(matches!(result, Err(NamespaceRpcError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted));
        assert!(matches!(*namespace.planning.lock().unwrap(), PlanningState::Failed));
        peer.shutdown().await.unwrap();
        client.finish().await.unwrap();
        assert!(matches!(read_frame(&mut peer).await, Err(ProtocolError::CleanEof)));
    }).await.unwrap();
}

#[tokio::test]
async fn batch_begin_requires_negotiation_and_tree_and_skips_local_idle_timeout() {
    tokio::time::timeout(DEADLINE, async {
        for (selected_leaf, can_batch) in [(true, true), (false, false), (false, true)] {
            let (mut client, mut peer) = raw_peer(RouterConfig {
                idle_timeout: Some(DEADLINE),
                ..RouterConfig::default()
            });
            let accepted = !selected_leaf && can_batch;
            let (result, ()) = tokio::join!(
                begin(
                    client.sender(),
                    platform(),
                    selected_leaf,
                    false,
                    if can_batch {
                        CapabilitySet::NAMESPACE_PARENT_BATCH
                    } else {
                        CapabilitySet::empty()
                    }
                ),
                async {
                    let (id, request) = opener(&mut peer).await;
                    assert_eq!(request, WireNamespaceRequest::Begin);
                    if accepted {
                        reply(&mut peer, id, WireNamespaceResult::BegunNonUniform).await;
                    } else {
                        send_result(
                            &mut peer,
                            id,
                            WireNamespaceResult::BegunNonUniform.encode().unwrap(),
                        )
                        .await;
                        assert!(matches!(
                            read_frame(&mut peer).await,
                            Err(ProtocolError::CleanEof)
                        ));
                    }
                }
            );
            if accepted {
                let namespace = result.unwrap();
                assert!(!namespace.wants_scanned_parents());
                namespace
                    .prime(
                        [rel("a")].into(),
                        &PreflightStop::default(),
                        ParentBatchKind::Observed,
                    )
                    .await
                    .unwrap();
                peer.shutdown().await.unwrap();
                client.finish().await.unwrap();
            } else {
                assert!(result.is_err());
                assert!(client.finish().await.is_err());
            }
        }
    })
    .await
    .unwrap();
}

#[derive(Default)]
struct ObservedProbe {
    paths: Mutex<Vec<RelativePath>>,
    pause: Option<tokio::sync::Notify>,
}

impl NamespaceQualification for ObservedProbe {
    fn qualify(&self, _: NamespaceParent) -> BoxFuture<'_, PreflightResult<NamespaceSemantics>> {
        panic!("unexpected demand qualification")
    }

    fn validate_backup_address(&self, _: RelativePath) -> BoxFuture<'_, PreflightResult<()>> {
        panic!("unexpected backup validation")
    }

    fn seal(&self) -> BoxFuture<'_, PreflightResult<()>> {
        panic!("unexpected seal")
    }

    fn wire_qualify_observed_parent(
        &self,
        parent: &RelativePath,
    ) -> BoxFuture<'_, PreflightResult<crate::protocol::WireParentProfile>> {
        self.paths.lock().unwrap().push(parent.clone());
        Box::pin(async move {
            if let Some(pause) = &self.pause {
                pause.notified().await;
            }
            Ok(position_profile(0))
        })
    }
}

async fn start_handler_batch(
    authority: Arc<ObservedProbe>,
    resolved: ResolvedOperand,
    parent_batch: bool,
    tree_spelling: bool,
    second: &[u8],
    flags: FrameFlags,
) -> (
    FrameRouter,
    DuplexStream,
    NamespaceHandler,
    std::result::Result<Option<IncomingStream>, SharedRouterError>,
) {
    let (io, mut peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(io);
    let mut server =
        FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default()).unwrap();
    let handler = NamespaceHandler {
        authority,
        sender: server.sender(),
        peer: platform(),
        resolved,
        tree_spelling,
        parent_batch,
        new_parent_batch: false,
        seal_writes: false,
    };
    let request = WireNamespaceRequest::QualifyParents(vec![
        RelativeWirePath::from_components([b"a"]).unwrap(),
        RelativeWirePath::from_components([second]).unwrap(),
    ]);
    write_frame(
        &mut peer,
        &Frame::new(
            FrameKind::NamespaceRequest,
            flags,
            StreamId::new(1),
            request.encode().unwrap(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let incoming = server.incoming().recv().await;
    (server, peer, handler, incoming)
}

#[tokio::test]
async fn handler_checks_run_scope_flags_and_all_native_paths_before_first_walk() {
    tokio::time::timeout(DEADLINE, async {
        for case in 0..5 {
            let authority = Arc::new(ObservedProbe::default());
            let resolved = if case == 1 {
                ResolvedOperand::Entry {
                    name: crate::protocol::WirePath::new(Bytes::from_static(b"selected")).unwrap(),
                }
            } else {
                ResolvedOperand::Tree
            };
            let second = if case == 3 {
                b"invalid/component".as_slice()
            } else {
                b"b"
            };
            let flags = if case == 4 {
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED
            } else {
                FrameFlags::FINAL
            };
            let (mut server, _peer, handler, incoming) = start_handler_batch(
                authority.clone(),
                resolved,
                case != 0,
                case == 2,
                second,
                flags,
            )
            .await;
            if case == 4 {
                assert!(matches!(incoming, Err(error) if error.to_string().contains("flags are invalid")));
                assert!(server.shutdown().await.is_err());
            } else {
                assert!(handler.serve(incoming.unwrap().unwrap()).await.is_err());
                server.shutdown().await.unwrap();
            }
            assert!(authority.paths.lock().unwrap().is_empty());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn batch_handler_drains_current_walk_without_admitting_next_after_transport_loss() {
    tokio::time::timeout(DEADLINE, async {
        let authority = Arc::new(ObservedProbe {
            pause: Some(tokio::sync::Notify::new()),
            ..ObservedProbe::default()
        });
        let (mut server, peer, handler, incoming) = start_handler_batch(
            authority.clone(),
            ResolvedOperand::Tree,
            true,
            false,
            b"b",
            FrameFlags::FINAL,
        )
        .await;
        let mut batch = Box::pin(handler.serve(incoming.unwrap().unwrap()));
        assert!(futures::poll!(&mut batch).is_pending());
        assert_eq!(*authority.paths.lock().unwrap(), [rel("a")]);
        drop(peer);
        handler.sender.closed().await;
        // An admitted native operation cannot be cancelled by transport loss.
        assert!(futures::poll!(&mut batch).is_pending());
        authority.pause.as_ref().unwrap().notify_one();
        assert!(matches!(batch.await, Err(NamespaceRpcError::Router(_))));
        assert_eq!(*authority.paths.lock().unwrap(), [rel("a")]);
        let _ = server.shutdown().await;
    })
    .await
    .unwrap();
}

/// Real native custody, using a directly constructed handler so the test does
/// not depend on the machine's temporary filesystem advertising batching.
#[tokio::test]
async fn failed_batch_has_no_prefix_and_successful_batch_cannot_authorize_a_replaced_parent() {
    use crate::rooted_fs::RootedFs;
    use futures::TryStreamExt;
    use std::fs;

    tokio::time::timeout(DEADLINE, async {
        for replace_after_batch in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path();
            for path in ["a", "b", "c"] {
                fs::create_dir(root.join(path)).unwrap();
                fs::write(root.join(path).join("file"), b"OLD").unwrap();
            }
            fs::write(root.join("pending-delete"), b"retained").unwrap();
            fs::write(root.join("b/file~"), b"existing backup").unwrap();
            let native = RootedFs::open(root.to_owned()).await.unwrap();
            let (native, proof) = native.with_namespace_qualification().await.unwrap();
            native.entry_stream(Default::default()).try_collect::<Vec<_>>().await.unwrap();
            let replace = || {
                fs::rename(root.join("b"), root.join("original-b")).unwrap();
                fs::create_dir(root.join("b")).unwrap();
                fs::write(root.join("b/file"), b"replacement parent").unwrap();
            };
            if !replace_after_batch { replace(); }

            let (client_io, server_io) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let mut client = FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
            let mut server = FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
            let handler = NamespaceHandler { authority: Arc::new(proof), sender: server.sender(), peer: platform(), resolved: ResolvedOperand::Tree, tree_spelling: false, parent_batch: true, new_parent_batch: false, seal_writes: false };
            let server_task = tokio::spawn(async move {
                let incoming = server.incoming().recv().await.unwrap().unwrap();
                let (request, inbox) = decode_request(incoming).unwrap();
                assert_eq!(request, WireNamespaceRequest::Begin);
                reply_and_ack(&handler.sender, inbox, WireNamespaceResult::BegunNonUniform).await.unwrap();
                let batch = handler.serve(server.incoming().recv().await.unwrap().unwrap()).await;
                let error = if replace_after_batch {
                    batch.unwrap();
                    handler.serve(server.incoming().recv().await.unwrap().unwrap()).await.unwrap_err()
                } else {
                    batch.unwrap_err()
                };
                let detail = error.to_string();
                assert!(detail.contains("changed") && detail.contains('b'), "{detail}");
                let _ = server.shutdown().await;
            });
            let namespace = begin(client.sender(), platform(), false, false, CapabilitySet::NAMESPACE_PARENT_BATCH).await.unwrap();
            let batch = namespace.prime([rel("a"), rel("b"), rel("c")].into(), &PreflightStop::default(), ParentBatchKind::Observed).await;
            if replace_after_batch {
                batch.unwrap();
                replace();
                assert!(namespace.seal().await.is_err());
            } else {
                let error = batch.unwrap_err();
                assert!(matches!(error, NamespaceRpcError::Peer(detail) if detail.contains("destination parent b") && detail.contains("changed")));
            }
            server_task.await.unwrap();
            let _ = client.shutdown().await;
            for path in ["a/file", "c/file", "original-b/file"] { assert_eq!(fs::read(root.join(path)).unwrap(), b"OLD"); }
            assert_eq!(fs::read(root.join("b/file")).unwrap(), b"replacement parent");
            assert_eq!(fs::read(root.join("original-b/file~")).unwrap(), b"existing backup");
            assert_eq!(fs::read(root.join("pending-delete")).unwrap(), b"retained");
            assert!(!root.join("b/file~").exists());
        }
    }).await.unwrap();
}
