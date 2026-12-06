use super::*;
use std::fs;
use sy::engine::{
    controller::{preflight_with_options, ControllerError, PlanOptions, PreflightStop},
    reconcile::OrderedReconciler,
};
use sy::protocol::{
    read_frame, write_frame, CapabilitySet, ClientHello, Frame, FrameFlags, FrameKind,
    ProtocolError, StreamId, WireNamespaceParent, WireNamespaceRequest, WireNamespaceResult,
};
use tokio::sync::oneshot;

#[derive(Default)]
struct Trace {
    batches: Vec<usize>,
    new_batches: Vec<usize>,
    uniform_registrations: usize,
    new_waiting_for_ack: std::collections::HashSet<StreamId>,
    new_batch_peak: usize,
    batch_waiting_for_ack: Option<StreamId>,
    single_parents: usize,
    single_root: usize,
    write_paths: Vec<sy::protocol::RelativeWirePath>,
    sealed_writes: bool,
    profiled_scan: bool,
    sealed: bool,
}

// Relay only the hello capability and optionally suppress the first batch
// result. The real agent still decides eligibility and runs native custody.
async fn forward_requests<R, W>(
    mut reader: R,
    mut writer: W,
    allow_new_parents: bool,
    allow_scan_profile_batches: bool,
    allow_uniform_new_parents: bool,
) -> Trace
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = read_frame(&mut reader).await.unwrap();
    assert_eq!(frame.kind(), FrameKind::ClientHello);
    let mut hello = ClientHello::decode(frame.payload()).unwrap();
    hello.capabilities.remove(CapabilitySet::TREE_SPELLING);
    if !allow_new_parents {
        hello.capabilities.remove(
            CapabilitySet::NAMESPACE_NEW_PARENT_BATCH | CapabilitySet::NAMESPACE_SEAL_WRITES,
        );
    }
    if !allow_uniform_new_parents {
        hello
            .capabilities
            .remove(CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS);
    }
    if !allow_scan_profile_batches {
        hello
            .capabilities
            .remove(CapabilitySet::NAMESPACE_SCAN_PROFILE_BATCHES);
    }
    let offer = Frame::control(FrameKind::ClientHello, hello.encode().unwrap()).unwrap();
    write_frame(&mut writer, &offer).await.unwrap();

    let mut trace = Trace::default();
    let mut scan = None;
    let mut scan_acked = false;
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(frame) => frame,
            Err(ProtocolError::CleanEof) => break,
            Err(error) => panic!("request relay: {error}"),
        };
        match frame.kind() {
            FrameKind::ScanRequest => {
                scan = Some(frame.stream_id());
                trace.profiled_scan = sy::protocol::WireScanRequest::decode(frame.payload())
                    .unwrap()
                    .scope
                    == sy::protocol::WireScanScope::ProfiledTree;
            }
            FrameKind::NamespaceRequest => {
                match WireNamespaceRequest::decode(frame.payload()).unwrap() {
                    WireNamespaceRequest::QualifyParents(paths) => {
                        assert!(scan_acked, "batch dispatched during discovery");
                        assert!(trace
                            .batch_waiting_for_ack
                            .replace(frame.stream_id())
                            .is_none());
                        trace.batches.push(paths.len());
                    }
                    WireNamespaceRequest::QualifyNewParents(paths) => {
                        assert!(scan_acked, "new parent batch dispatched during discovery");
                        assert!(trace.new_waiting_for_ack.insert(frame.stream_id()));
                        trace.new_batch_peak =
                            trace.new_batch_peak.max(trace.new_waiting_for_ack.len());
                        assert!(trace.new_batch_peak <= 4);
                        trace.new_batches.push(paths.len());
                    }
                    WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(_)) => {
                        trace.single_parents += 1;
                    }
                    WireNamespaceRequest::Qualify(WireNamespaceParent::Root) => {
                        trace.single_root += 1
                    }
                    WireNamespaceRequest::QualifyUniform(paths) => {
                        trace.uniform_registrations += paths.len();
                    }
                    WireNamespaceRequest::CheckParentsWrite(paths) => {
                        trace.write_paths.extend(paths);
                    }
                    WireNamespaceRequest::Seal => {
                        assert!(trace.new_waiting_for_ack.is_empty());
                        trace.sealed = true;
                    }
                    WireNamespaceRequest::SealWithWrites(paths) => {
                        assert!(trace.new_waiting_for_ack.is_empty());
                        trace.write_paths.extend(paths);
                        trace.sealed_writes = true;
                        trace.sealed = true;
                    }
                    _ => {}
                }
            }
            FrameKind::Ack if scan == Some(frame.stream_id()) => scan_acked = true,
            FrameKind::Ack if trace.batch_waiting_for_ack == Some(frame.stream_id()) => {
                assert_eq!(frame.flags(), FrameFlags::empty());
                assert!(frame.payload().is_empty());
                trace.batch_waiting_for_ack = None;
            }
            FrameKind::Ack if trace.new_waiting_for_ack.remove(&frame.stream_id()) => {
                assert_eq!(frame.flags(), FrameFlags::empty());
                assert!(frame.payload().is_empty());
            }
            _ => {}
        }
        write_frame(&mut writer, &frame).await.unwrap();
    }
    writer.shutdown().await.unwrap();
    trace
}

async fn forward_results<R, W>(
    mut reader: R,
    mut writer: W,
    mut cancel_at_batch: Option<oneshot::Sender<()>>,
) -> usize
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut suppress = false;
    let mut profile_frames = 0;
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(frame) => frame,
            Err(ProtocolError::CleanEof) => break,
            Err(error) => panic!("response relay: {error}"),
        };
        if cancel_at_batch.is_some()
            && frame.kind() == FrameKind::NamespaceResult
            && matches!(
                WireNamespaceResult::decode(frame.payload()).unwrap(),
                WireNamespaceResult::QualifiedParents(_)
            )
        {
            suppress = true;
            cancel_at_batch.take().unwrap().send(()).unwrap();
        }
        profile_frames += usize::from(frame.kind() == FrameKind::ScanProfiles);
        if !suppress {
            write_frame(&mut writer, &frame).await.unwrap();
        }
    }
    writer.shutdown().await.unwrap();
    profile_frames
}

#[tokio::test]
async fn observed_parent_preflight_and_cancel_over_real_agent_pipes() {
    tokio::time::timeout(Duration::from_secs(90), async {
        for (preview, cancel, count, depth, profiled, batches) in [
            (false, false, 129_usize, 0, false, true),
            (true, false, 129, 0, false, true),
            (true, true, 129, 0, false, true),
            (false, false, 129, 0, true, true),
            (false, false, 577, 0, true, true), // multiple profile frames
            (true, false, 577, 0, true, false), // old single-frame peer
            (true, false, 4097, 0, true, true), // count budgets
            (true, false, 1320, 4, false, true), // OLD batch byte budget
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let destination = fixture.path().join("destination");
            let source = fixture.path().join("source");
            let prefix: std::path::PathBuf = (0..depth).map(|_| "d".repeat(200)).collect();
            let overflow = count > 4096 || depth != 0;
            for n in 0..count {
                let dir = destination.join(&prefix).join(format!("p{n:04}"));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("file"), b"OLD").unwrap();
            }
            let changed = prefix.join("p0000/file");
            fs::create_dir_all(source.join(&prefix).join("p0000")).unwrap();
            fs::write(source.join(&changed), b"SOURCE update").unwrap();

            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
                .arg("__serve")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (io, proxy) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(io);
            let (proxy_read, proxy_write) = tokio::io::split(proxy);
            let requests = tokio::spawn(forward_requests(proxy_read, child.stdin.take().unwrap(), true, batches, true));
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let responses = tokio::spawn(forward_results(child.stdout.take().unwrap(), proxy_write, cancel.then_some(cancel_tx)));
            let mut session = ClientRemoteSession::connect(reader, writer,
                sy::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &destination,
                    source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview,
                    intent: Default::default(),
                }, RouterConfig { max_inbound_frames: 1, max_outbound_frames: 1, ..RouterConfig::default() },
            ).await.unwrap();
            let remote = session.request_handle();
            let namespace = remote.begin_namespace_qualification().await.unwrap();
            let eligible = namespace.wants_scanned_parents();
            if cancel && !eligible {
                eprintln!("temporary filesystem announced no batch path; native batch cancellation exercised on non-uniform filesystems only");
            }
            let cancel = cancel && eligible;
            let mut parents = ScannedParents::new(namespace.as_ref());
            let scan = ScanRequest {
                metadata: EntryMetadataRequest { unix_mode: true, ..Default::default() },
                ..Default::default()
            };
            let old = if profiled {
                remote.scan_for_planning(scan, None, namespace.as_ref(), |entry| parents.observe(&entry.path)).await.unwrap()
            } else {
                remote.scan_observed(scan, None, |entry| parents.observe(&entry.path)).await.unwrap()
            };
            let source = SourceRoot::open(source).await.unwrap();
            let (stop_tx, stop) = PreflightStop::channel();
            let preflight = preflight_with_options(
                OrderedReconciler::with_scope(stop.watch(source.entries(scan)), stop.watch(old), sy::engine::domain::SyncScope::Tree),
                PlanOptions { comparison: ComparisonPolicy::default(), delete: None, retain_unchanged_leaves: true, stop },
                NamespacePreflight::new(namespace.as_ref()).with_scanned_parents(parents),
                |_| true,
                |_| async { Ok(true) },
                |_, _| async { Ok(false) },
            );
            if cancel {
                let (result, ()) = tokio::join!(preflight, async {
                    cancel_rx.await.unwrap();
                    stop_tx.send_replace(true);
                    remote.cancel_requests();
                });
                assert!(matches!(result, Err(ControllerError::Cancelled { .. })));
                let _ = session.shutdown().await;
            } else {
                let plan = preflight.await.unwrap();
                if !preview {
                    let scheduler = Scheduler::new(ResourceBudget::remote(1)).unwrap();
                    let executor = SyncExecutor::new(EndpointPair::Push { source, destination: remote }, scheduler);
                    let summary = SyncController::new(executor, NonZeroUsize::MIN).execute(plan).await.unwrap();
                    assert_eq!(summary.files_updated, 1);
                }
                session.finish().await.unwrap();
            }
            assert_eq!(child.wait().await.unwrap().success(), !cancel);
            let trace = requests.await.unwrap();
            let profile_frames = responses.await.unwrap();
            let profile_requested = namespace.wants_scan_profiles() && profiled;
            let used_profiles = profile_requested && !overflow && (batches || count < 512);
            assert_eq!(profile_frames, if used_profiles { (count + 1).div_ceil(512) } else { 0 });
            assert_eq!(trace.profiled_scan, profile_requested);
            let expected = if cancel { vec![64] } else if eligible && !overflow && !used_profiles {
                let mut batches = vec![64; count / 64];
                if count % 64 != 0 {
                    batches.push(count % 64);
                }
                batches
            } else { Vec::new() };
            assert_eq!(trace.batches, expected);
            if used_profiles {
                assert_eq!(trace.single_root, 0);
            }
            assert_eq!(trace.batch_waiting_for_ack.is_some(), cancel);
            assert_eq!(trace.sealed, !cancel);
            if eligible {
                assert_eq!(trace.single_parents, if overflow { count + depth } else { 0 });
            }
            assert_eq!(fs::read(destination.join(changed)).unwrap(), if preview { b"OLD".as_slice() } else { b"SOURCE update" });
            assert_eq!(fs::read(destination.join(prefix).join("p0001/file")).unwrap(), b"OLD");
        }
    }).await.expect("parent preflight or real agent drain stalled");
}

#[tokio::test]
async fn either_peer_idle_deadline_disables_new_parent_batches() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (client_deadline, server_deadline) in [(true, false), (false, true)] {
            let root = tempfile::tempdir().unwrap();
            let (client, server) = tokio::io::duplex(4096);
            let (client_read, client_write) = tokio::io::split(client);
            let (server_read, server_write) = tokio::io::split(server);
            let config = |deadline: bool| RouterConfig {
                idle_timeout: deadline.then_some(Duration::from_secs(5)),
                ..RouterConfig::default()
            };
            let agent = tokio::spawn(sy::remote::serve::serve_transport(
                server_read,
                server_write,
                config(server_deadline),
            ));
            let mut session = ClientRemoteSession::connect(
                client_read,
                client_write,
                sy::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: root.path(),
                    source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: true,
                    intent: Default::default(),
                },
                config(client_deadline),
            )
            .await
            .unwrap();
            let namespace = session
                .request_handle()
                .begin_namespace_qualification()
                .await
                .unwrap();
            assert!(!namespace.wants_new_parents());
            assert!(!namespace.wants_scanned_parents());
            session.finish().await.unwrap();
            agent.await.unwrap().unwrap();
        }
    })
    .await
    .expect("idle deadline negotiation stalled");
}

#[tokio::test]
async fn empty_destination_batches_new_parents_only_with_compatible_peer() {
    tokio::time::timeout(Duration::from_secs(45), async {
        for (preview, allow_new_parents, allow_uniform_new_parents) in [
            (false, true, true),
            (true, true, true),
            (true, true, false), // Peer with only the non-uniform path.
            (true, false, false),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let destination = fixture.path().join("destination");
            let source = fixture.path().join("source");
            fs::create_dir(&destination).unwrap();
            fs::create_dir(&source).unwrap();
            for n in 0..65 {
                let parent = source.join(format!("p{n:02}"));
                fs::create_dir(&parent).unwrap();
                fs::write(parent.join("file"), b"NEW").unwrap();
            }
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
                .arg("__serve")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (io, proxy) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(io);
            let (proxy_read, proxy_write) = tokio::io::split(proxy);
            let requests = tokio::spawn(forward_requests(
                proxy_read,
                child.stdin.take().unwrap(),
                allow_new_parents,
                true,
                allow_uniform_new_parents,
            ));
            let responses = tokio::spawn(forward_results(
                child.stdout.take().unwrap(),
                proxy_write,
                None,
            ));
            let mut session = ClientRemoteSession::connect(
                reader,
                writer,
                sy::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &destination,
                    source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview,
                    intent: Default::default(),
                },
                RouterConfig::default(),
            )
            .await
            .unwrap();
            let remote = session.request_handle();
            let namespace = remote.begin_namespace_qualification().await.unwrap();
            let non_uniform = namespace.wants_scanned_parents();
            let eligible = namespace.wants_new_parents();
            assert_eq!(
                eligible,
                allow_new_parents && (non_uniform || allow_uniform_new_parents)
            );
            let scan = ScanRequest {
                metadata: EntryMetadataRequest {
                    unix_mode: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let old = remote
                .scan_observed(scan, None, |_| panic!("OLD tree must be empty"))
                .await
                .unwrap();
            let source = SourceRoot::open(source).await.unwrap();
            let plan = preflight_with_options(
                OrderedReconciler::new(source.entries(scan), old),
                PlanOptions {
                    comparison: ComparisonPolicy::default(),
                    delete: None,
                    retain_unchanged_leaves: preview,
                    stop: PreflightStop::default(),
                },
                NamespacePreflight::new(namespace.as_ref()).with_new_parent_batch(true),
                |_| true,
                |_| async { Ok(true) },
                |_, _| async { Ok(false) },
            )
            .await
            .unwrap();
            assert!(
                fs::read_dir(&destination).unwrap().next().is_none(),
                "preflight must not create parents"
            );
            if !preview {
                let scheduler = Scheduler::new(ResourceBudget::remote(4)).unwrap();
                let executor = SyncExecutor::new(
                    EndpointPair::Push {
                        source,
                        destination: remote,
                    },
                    scheduler,
                );
                let summary = SyncController::new(executor, NonZeroUsize::new(4).unwrap())
                    .execute(plan)
                    .await
                    .unwrap();
                assert_eq!(summary.dirs_created, 65);
                assert_eq!(summary.files_created, 65);
                assert_eq!(fs::read(destination.join("p00/file")).unwrap(), b"NEW");
            }
            session.finish().await.unwrap();
            assert!(child.wait().await.unwrap().success());
            let trace = requests.await.unwrap();
            responses.await.unwrap();
            assert!(trace.batches.is_empty());
            assert!(trace.sealed);
            assert_eq!(
                trace.new_batches,
                if eligible { vec![64, 1] } else { vec![] }
            );
            assert_eq!(trace.new_batch_peak, if eligible { 2 } else { 0 });
            if non_uniform {
                assert_eq!(trace.single_parents, if eligible { 0 } else { 65 });
            }
            assert_eq!(trace.sealed_writes, eligible);
            if eligible {
                assert_eq!(trace.uniform_registrations, 0);
                assert_eq!(trace.write_paths.len(), 1);
                assert_eq!(trace.write_paths[0].components().count(), 1);
            } else {
                assert!(trace.write_paths.len() > 1);
            }
        }
    })
    .await
    .expect("new parent batching or real agent drain stalled");
}
