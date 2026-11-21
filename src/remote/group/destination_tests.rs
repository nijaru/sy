use super::*;
use crate::protocol::{Frame, FrameFlags, Platform, RelativeWirePath, WireXattr};
use crate::remote::group::declarations::add_to_seal;
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
use bytes::Bytes;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use tempfile::TempDir;
use tokio::task::JoinHandle;

fn path(name: &str) -> RelativeWirePath {
    crate::remote::path::encode_relative_path(Path::new(name)).unwrap()
}
fn open(mode: Option<u32>) -> WireGroupOpen {
    WireGroupOpen {
        role: WireGroupRole::Destination,
        xattrs: false,
        acls: false,
        source_flags: false,
        file: WireFileBegin::whole(path("first"), 999)
            .with_metadata(mode, None)
            .unwrap(),
    }
}
fn old_group() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("first"), b"OLD").unwrap();
    std::fs::set_permissions(
        root.path().join("first"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    std::fs::hard_link(root.path().join("first"), root.path().join("second")).unwrap();
    std::fs::hard_link(root.path().join("first"), root.path().join("outside")).unwrap();
    root
}
struct Session {
    root: TempDir,
    client: FrameRouter,
    peer: FrameRouter,
    sender: RouterSender,
    inbox: StreamInbox,
    server: JoinHandle<Result<()>>,
    seal: WireGroupSeal,
}
impl Session {
    async fn start(root: TempDir, open: WireGroupOpen) -> Self {
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let worker_root = rooted.clone();
        let members = tokio::task::spawn_blocking(move || {
            ["first", "second"]
                .into_iter()
                .enumerate()
                .map(|(ordinal, name)| {
                    let relative =
                        decode_relative_path(path(name), Platform::current().os).unwrap();
                    let observation = worker_root.path_identity_blocking(&relative).unwrap().map(
                        |(kind, identity)| {
                            (
                                match kind {
                                    EntryKind::File => WireEntryKind::File,
                                    EntryKind::Directory => WireEntryKind::Directory,
                                    EntryKind::Symlink => WireEntryKind::Symlink,
                                },
                                *identity.as_bytes(),
                            )
                        },
                    );
                    WireGroupMember {
                        ordinal: ordinal as u64,
                        path: path(name),
                        observation,
                    }
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap();
        let mut digest = blake3::Hasher::new();
        for member in &members {
            add_to_seal(&mut digest, member).unwrap();
        }
        let seal = WireGroupSeal {
            count: 2,
            digest: *digest.finalize().as_bytes(),
        };
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let config = RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        };
        let client = FrameRouter::start(cr, cw, RouterRole::Client, config).unwrap();
        let mut peer = FrameRouter::start(sr, sw, RouterRole::Server, config).unwrap();
        let sender = client.sender();
        let inbox = sender.open_stream().unwrap();
        sender
            .send(
                Frame::new(
                    FrameKind::GroupOpen,
                    FrameFlags::empty(),
                    inbox.stream_id(),
                    open.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let incoming = peer.incoming().recv().await.unwrap().unwrap();
        let peer_sender = peer.sender();
        let server = tokio::spawn(async move {
            super::serve(
                rooted,
                incoming,
                &peer_sender,
                Platform::current().os,
                ResolvedOperand::Tree,
            )
            .await
        });
        let mut session = Self {
            root,
            client,
            peer,
            sender,
            inbox,
            server,
            seal,
        };
        for member in members {
            session
                .send(FrameKind::GroupMember, member.encode().unwrap())
                .await;
        }
        session
            .send(FrameKind::GroupMembersEnd, seal.encode().unwrap())
            .await;
        assert_eq!(session.reply().await, WireGroupResult::Declarations(seal));
        session
    }
    async fn send(&self, kind: FrameKind, payload: Bytes) {
        self.sender
            .send(Frame::new(kind, FrameFlags::empty(), self.inbox.stream_id(), payload).unwrap())
            .await
            .unwrap();
    }
    async fn step(&self, step: WireGroupStep) {
        self.send(FrameKind::GroupStep, step.encode().unwrap())
            .await;
    }
    async fn reply(&mut self) -> WireGroupResult {
        let routed = tokio::time::timeout(std::time::Duration::from_secs(5), self.inbox.recv())
            .await
            .unwrap()
            .unwrap()
            .expect("missing group reply");
        assert_eq!(routed.frame().kind(), FrameKind::GroupResult);
        assert!(routed.frame().flags().is_empty());
        WireGroupResult::decode(routed.frame().payload()).unwrap()
    }
    async fn prepare(&mut self) -> WireGroupResult {
        self.step(WireGroupStep::Prepare).await;
        self.reply().await
    }
    async fn publish(&mut self, ordinal: u64) {
        self.step(WireGroupStep::Publish(ordinal)).await;
        assert_eq!(self.reply().await, WireGroupResult::Published(ordinal));
    }
    async fn stop(&mut self) {
        self.client.shutdown().await.unwrap();
        self.peer.shutdown().await.unwrap();
    }
    async fn complete(&mut self) -> EntryIdentity {
        self.step(WireGroupStep::Finish(self.seal)).await;
        let WireGroupResult::DestinationComplete { seal, identity } = self.reply().await else {
            panic!("missing final proof")
        };
        assert_eq!(seal, self.seal);
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.stop().await;
        EntryIdentity::from_bytes(identity)
    }
    async fn failure(&mut self) -> GroupError {
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), &mut self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        self.stop().await;
        error
    }
}
#[tokio::test]
async fn retained_bytes_metadata_effect_isolates_outside_alias_and_reports_actual_size() {
    let root = old_group();
    let outside = std::fs::metadata(root.path().join("outside")).unwrap();
    let mut session = Session::start(root, open(Some(0o600))).await;
    assert_eq!(
        session.prepare().await,
        WireGroupResult::DestinationReady {
            publish: true,
            size: 3,
            digest: None,
            literal_bytes: 0,
            reused_bytes: 3
        }
    );
    assert_eq!(
        std::fs::read(session.root.path().join("first")).unwrap(),
        b"OLD"
    );
    session.publish(0).await;
    assert_eq!(
        std::fs::metadata(session.root.path().join("second"))
            .unwrap()
            .ino(),
        outside.ino()
    );
    session.publish(1).await;
    let identity = session.complete().await;
    let a = std::fs::metadata(session.root.path().join("first")).unwrap();
    assert_eq!((a.mode() & 0o7777, a.nlink()), (0o600, 2));
    assert_eq!(
        Some(identity),
        crate::endpoint::local_identity::metadata_identity(&a, EntryKind::File)
    );
    assert_ne!(a.ino(), outside.ino());
    assert_eq!(
        a.ino(),
        std::fs::metadata(session.root.path().join("second"))
            .unwrap()
            .ino()
    );
    let alias = std::fs::metadata(session.root.path().join("outside")).unwrap();
    assert_eq!(
        (alias.mode(), alias.mtime(), alias.mtime_nsec()),
        (outside.mode(), outside.mtime(), outside.mtime_nsec())
    );
    for name in ["first", "second", "outside"] {
        assert_eq!(
            std::fs::read(session.root.path().join(name)).unwrap(),
            b"OLD"
        );
    }
    assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
}
#[tokio::test]
async fn fulfilled_basic_noop_needs_no_old_reader_or_setter() {
    for compare in [false, true] {
        let root = old_group();
        std::fs::set_permissions(
            root.path().join("first"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        assert_eq!(
            std::fs::File::open(root.path().join("first"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let before = std::fs::metadata(root.path().join("first")).unwrap();
        let mut session = Session::start(root, open(Some(0o000))).await;
        session
            .step(if compare {
                WireGroupStep::Compare
            } else {
                WireGroupStep::Prepare
            })
            .await;
        assert_eq!(
            session.reply().await,
            WireGroupResult::DestinationReady {
                publish: false,
                size: 3,
                digest: None,
                literal_bytes: 0,
                reused_bytes: 0
            }
        );
        session.publish(0).await;
        session.publish(1).await;
        session.complete().await;
        let after = std::fs::metadata(session.root.path().join("first")).unwrap();
        assert_eq!(
            (
                before.ino(),
                before.nlink(),
                before.mode(),
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec()
            ),
            (
                after.ino(),
                after.nlink(),
                after.mode(),
                after.mtime(),
                after.mtime_nsec(),
                after.ctime(),
                after.ctime_nsec()
            )
        );
        assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
    }
}
#[tokio::test]
async fn negative_comparison_releases_sole_stream_without_preparing_or_mutating_old() {
    let mut session = Session::start(old_group(), open(Some(0o600))).await;
    let before = std::fs::metadata(session.root.path().join("first")).unwrap();
    session.step(WireGroupStep::Compare).await;
    assert_eq!(
        session.reply().await,
        WireGroupResult::DestinationReady {
            publish: true,
            size: 3,
            digest: None,
            literal_bytes: 0,
            reused_bytes: 0
        }
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), &mut session.server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let after = std::fs::metadata(session.root.path().join("first")).unwrap();
    assert_eq!(
        (
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
            before.nlink(),
            before.mode()
        ),
        (
            after.ino(),
            after.ctime(),
            after.ctime_nsec(),
            after.nlink(),
            after.mode()
        )
    );
    assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
    // Drop the requester reservation, then exercise the peer's actual single
    // incoming slot. It was released before flushing the comparison result.
    let Session {
        mut client,
        mut peer,
        sender,
        inbox,
        ..
    } = session;
    drop(inbox);
    let next = sender.open_stream().unwrap();
    sender
        .send(
            Frame::new(
                FrameKind::Metadata,
                FrameFlags::empty(),
                next.stream_id(),
                Bytes::new(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let incoming = tokio::time::timeout(std::time::Duration::from_secs(5), peer.incoming().recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(incoming.first.frame().stream_id(), next.stream_id());
    drop((incoming, next));
    client.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
}
#[tokio::test]
async fn later_failure_or_abort_never_rolls_back_published_names() {
    for abort in [false, true] {
        let mut session = Session::start(old_group(), open(Some(0o600))).await;
        let old_inode = std::fs::metadata(session.root.path().join("outside"))
            .unwrap()
            .ino();
        session.prepare().await;
        session.publish(0).await;
        if abort {
            session.step(WireGroupStep::Abort).await;
            assert_eq!(session.reply().await, WireGroupResult::Aborted);
        } else {
            std::fs::write(session.root.path().join("foreign"), b"FOREIGN").unwrap();
            std::fs::rename(
                session.root.path().join("foreign"),
                session.root.path().join("second"),
            )
            .unwrap();
            session.step(WireGroupStep::Publish(1)).await;
        }
        let error = session.failure().await;
        assert!(
            matches!(error, GroupError::PartialPublication { published: 1, .. }),
            "{error:?}"
        );
        let first = std::fs::metadata(session.root.path().join("first")).unwrap();
        assert_ne!(first.ino(), old_inode);
        assert_eq!((first.mode() & 0o7777, first.nlink()), (0o600, 1));
        assert_eq!(
            std::fs::read(session.root.path().join("first")).unwrap(),
            b"OLD"
        );
        assert_eq!(
            std::fs::read(session.root.path().join("second")).unwrap(),
            if abort { b"OLD" as &[u8] } else { b"FOREIGN" }
        );
        assert_eq!(
            std::fs::read(session.root.path().join("outside")).unwrap(),
            b"OLD"
        );
        assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
    }
}
#[tokio::test]
async fn root_rebinding_refuses_before_publication_and_cleans_original_private_stage() {
    let mut session = Session::start(old_group(), open(Some(0o600))).await;
    session.prepare().await;
    let container = tempfile::tempdir().unwrap();
    let moved = container.path().join("held");
    std::fs::rename(session.root.path(), &moved).unwrap();
    std::fs::create_dir(session.root.path()).unwrap();
    std::fs::write(session.root.path().join("first"), b"FOREIGN").unwrap();
    session.step(WireGroupStep::Publish(0)).await;
    let error = session.failure().await;
    assert!(
        matches!(error, GroupError::Rooted(RootedFsError::RootChanged(_))),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read(session.root.path().join("first")).unwrap(),
        b"FOREIGN"
    );
    for name in ["first", "second", "outside"] {
        assert_eq!(std::fs::read(moved.join(name)).unwrap(), b"OLD");
    }
    assert_eq!(std::fs::read_dir(moved).unwrap().count(), 3);
}
#[tokio::test]
async fn retained_selection_requires_native_coalescence_and_fresh_noop_metadata() {
    for rebound in [false, true] {
        let root = old_group();
        if !rebound {
            std::fs::remove_file(root.path().join("second")).unwrap();
            std::fs::write(root.path().join("second"), b"OLD").unwrap();
        }
        let mut session = Session::start(root, open(Some(0o640))).await;
        if rebound {
            session.prepare().await;
            session.publish(0).await;
            session.publish(1).await;
            std::fs::set_permissions(
                session.root.path().join("first"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            session.step(WireGroupStep::Finish(session.seal)).await;
        } else {
            session.step(WireGroupStep::Prepare).await;
        }
        let error = session.failure().await;
        if rebound {
            assert!(
                matches!(
                    error,
                    GroupError::Rooted(RootedFsError::DestinationChanged(_))
                ),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(
                    error,
                    GroupError::Phase("retained group is not natively coalesced")
                ),
                "{error:?}"
            );
        }
        assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
    }
}
#[tokio::test]
async fn wrong_cursor_or_finish_seal_cleans_unpublished_private_anchor() {
    for finish in [false, true] {
        let mut session = Session::start(old_group(), open(Some(0o600))).await;
        session.prepare().await;
        session
            .step(if finish {
                WireGroupStep::Finish(WireGroupSeal {
                    count: 3,
                    ..session.seal
                })
            } else {
                WireGroupStep::Publish(1)
            })
            .await;
        assert!(matches!(
            session.failure().await,
            GroupError::Phase("destination command, ordinal or seal mismatch")
        ));
        assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
        assert_eq!(
            std::fs::metadata(session.root.path().join("first"))
                .unwrap()
                .mode()
                & 0o7777,
            0o640
        );
    }
}
#[tokio::test]
async fn unexpected_bytes_or_late_metadata_cannot_change_prepared_group() {
    for kind in [FrameKind::Data, FrameKind::FileXattrs] {
        let mut session = Session::start(old_group(), open(Some(0o600))).await;
        session.prepare().await;
        let payload = if kind == FrameKind::Data {
            Bytes::from_static(b"FOREIGN")
        } else {
            WireXattrResult::new(vec![WireXattr::new(
                b"user.foreign".to_vec(),
                b"FOREIGN".to_vec(),
            )
            .unwrap()])
            .unwrap()
            .encode()
            .unwrap()
        };
        session.send(kind, payload).await;
        assert!(matches!(
            session.failure().await,
            GroupError::Phase("expected destination publication or completion")
        ));
        assert_eq!(std::fs::read_dir(session.root.path()).unwrap().count(), 3);
        for name in ["first", "second", "outside"] {
            assert_eq!(
                std::fs::read(session.root.path().join(name)).unwrap(),
                b"OLD"
            );
        }
    }
}
#[cfg(target_os = "macos")]
#[tokio::test]
async fn retained_flags_finalize_after_anchor_retirement_and_explicit_flags_override() {
    use std::os::fd::AsRawFd;
    use std::os::macos::fs::MetadataExt as MacMetadataExt;
    for flags in [None, Some(0)] {
        let root = old_group();
        let file = std::fs::File::open(root.path().join("first")).unwrap();
        // SAFETY: the fixture owns a live FD and UF_HIDDEN never blocks cleanup.
        assert_eq!(
            unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_HIDDEN) },
            0
        );
        let mut request = open(Some(0o600));
        request.source_flags = flags.is_some();
        request.file = request.file.with_bsd_flags(flags);
        let mut session = Session::start(root, request).await;
        session.prepare().await;
        session.publish(0).await;
        session.publish(1).await;
        session.complete().await;
        for name in ["first", "second"] {
            let stat = std::fs::metadata(session.root.path().join(name)).unwrap();
            assert_eq!(stat.nlink(), 2);
            assert_eq!(stat.st_flags(), flags.unwrap_or(libc::UF_HIDDEN));
        }
        assert_eq!(
            std::fs::metadata(session.root.path().join("outside"))
                .unwrap()
                .st_flags(),
            libc::UF_HIDDEN
        );
    }
}
