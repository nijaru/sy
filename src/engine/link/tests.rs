use super::*;
use crate::endpoint::connected::{ConnectedDestination, ConnectedSource};
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::scan::ScanRequest;
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

async fn entry(stream: crate::engine::reconcile::EntryStream, name: &str) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.path.as_path() == std::path::Path::new(name))
        .unwrap()
}

#[tokio::test]
async fn failed_old_backup_does_not_start_main_link_capture() {
    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    std::fs::write(destination_dir.path().join("target"), b"OLD").unwrap();
    std::fs::create_dir(destination_dir.path().join("target~")).unwrap();
    std::fs::write(destination_dir.path().join("target~/late"), b"KEEP").unwrap();
    let old = entry(
        crate::endpoint::local_entry_scan::local_entry_stream(
            destination_dir.path().into(),
            Default::default(),
        ),
        "target",
    )
    .await;
    // Acquisition cannot succeed. The requested OLD backup must fail first,
    // without consulting this absent main SOURCE candidate.
    let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
    let mut candidate = Entry::symlink(
        RelativePath::new("missing").unwrap(),
        "unused".into(),
        Timestamp::UNIX_EPOCH,
    );
    candidate.identity = Some(EntryIdentity::from_bytes([7; 32]));
    let endpoint = LocalEndpoint::new(destination_dir.path().into());
    let backup = FileBackup::local(destination_dir.path(), None, "~".into(), None).unwrap();
    let result = prepare(
        Source::Native(&root),
        Destination::Native(&endpoint),
        LinkPlan {
            source: &candidate,
            destination_path: &old.path,
            old: Some(&old),
            preserve_times: true,
        },
        Arc::new(PublicationAdmission::default()),
        Some(backup),
    )
    .await;
    assert!(matches!(result, Err(LinkError::Destination(_))));
    assert_eq!(
        std::fs::read(destination_dir.path().join("target")).unwrap(),
        b"OLD"
    );
    assert_eq!(
        std::fs::read(destination_dir.path().join("target~/late")).unwrap(),
        b"KEEP"
    );
    assert_eq!(
        std::fs::read_dir(destination_dir.path()).unwrap().count(),
        2
    );
    assert_eq!(std::fs::read_dir(source_dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn link_change_in_the_actual_readlink_window_refuses_capture() {
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    let source_dir = tempfile::tempdir().unwrap();
    let input = source_dir.path().join("link");
    std::os::unix::fs::symlink("first", &input).unwrap();
    let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
    let candidate = entry(root.entries(Default::default()), "link").await;
    let rooted = root.rooted();
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterSourceValidation,
            reached: reached_tx,
            resume: resume_rx,
        },
    );
    let capture = tokio::spawn(crate::endpoint::source_link::CapturedLink::open_candidate(
        rooted, candidate,
    ));
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .unwrap()
        .unwrap();
    std::fs::rename(&input, source_dir.path().join("held")).unwrap();
    std::os::unix::fs::symlink("later", &input).unwrap();
    resume_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), capture)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result,
        Err(crate::error::SyncError::SourceChanged { .. })
    ));
    assert_eq!(
        std::fs::read_link(input).unwrap(),
        std::path::Path::new("later")
    );
    assert_eq!(
        std::fs::read_link(source_dir.path().join("held")).unwrap(),
        std::path::Path::new("first")
    );
}

#[tokio::test]
async fn closed_link_capture_is_private_readless_and_cancellable_in_all_placements() {
    for placement in 0..3 {
        for preserve_times in [false, true] {
            for completion in 0..3 {
                let source_dir = tempfile::tempdir().unwrap();
                let destination_dir = tempfile::tempdir().unwrap();
                let input = source_dir.path().join("link");
                let output = destination_dir.path().join("target");
                std::os::unix::fs::symlink("../dangling-original", &input).unwrap();
                let time = filetime::FileTime::from_unix_time(12, 123);
                filetime::set_symlink_file_times(&input, time, time).unwrap();
                std::fs::write(&output, b"OLD").unwrap();
                let old = entry(
                    crate::endpoint::local_entry_scan::local_entry_stream(
                        destination_dir.path().into(),
                        ScanRequest::default(),
                    ),
                    "target",
                )
                .await;
                let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
                let mut candidate = entry(root.entries(ScanRequest::default()), "link").await;
                let mut endpoint = LocalEndpoint::new(destination_dir.path().into());
                if placement == 0 {
                    let effects =
                        crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(&root)
                            .await
                            .unwrap();
                    let (qualified, namespace) =
                        endpoint.with_namespace_qualification().await.unwrap();
                    namespace.seal().await.unwrap();
                    endpoint = qualified.with_local_source_effects(effects).await.unwrap();
                }
                let connected = if placement != 0 {
                    let config = RouterConfig {
                        max_active_streams: 1,
                        ..Default::default()
                    };
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client_io);
                    let (sr, sw) = tokio::io::split(server_io);
                    let server =
                        tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                    let (operation, path) = if placement == 1 {
                        (Operation::Pull, source_dir.path())
                    } else {
                        (Operation::Push, destination_dir.path())
                    };
                    let client = ClientRemoteSession::connect(
                        cr,
                        cw,
                        match operation {
                            crate::protocol::Operation::Pull => {
                                crate::remote::operand::SessionQuery::Source {
                                    path,
                                    contents: true,
                                    intent: Default::default(),
                                }
                            }
                            operation => crate::remote::operand::SessionQuery::Destination {
                                path,
                                source: crate::rooted_fs::operand::SourceShape::Directory {
                                    basename: None,
                                },
                                preview: operation == crate::protocol::Operation::PreviewPush,
                                intent: Default::default(),
                            },
                        },
                        config,
                    )
                    .await
                    .unwrap();
                    let remote = client.request_handle();
                    if placement == 1 {
                        candidate =
                            entry(remote.scan(ScanRequest::default()).await.unwrap(), "link").await;
                    } else {
                        let namespace = remote.begin_namespace_qualification().await.unwrap();
                        namespace
                            .qualify(crate::engine::namespace::NamespaceParent::Root)
                            .await
                            .unwrap();
                        namespace.seal().await.unwrap();
                    }
                    Some((client, remote, server))
                } else {
                    None
                };
                candidate.symlink_target = Some("scan-poison".into());
                candidate.modified = Timestamp::UNIX_EPOCH;
                let source = match &connected {
                    Some((_, remote, _)) if placement == 1 => {
                        Source::Connected(ConnectedSource { remote })
                    }
                    _ => Source::Native(&root),
                };
                let destination = match &connected {
                    Some((_, remote, _)) if placement == 2 => {
                        Destination::Connected(ConnectedDestination { remote })
                    }
                    _ => Destination::Native(&endpoint),
                };
                let admission = Arc::new(PublicationAdmission::default());
                let prepared = tokio::time::timeout(
                    Duration::from_secs(5),
                    prepare(
                        source,
                        destination,
                        LinkPlan {
                            source: &candidate,
                            destination_path: &RelativePath::new("target").unwrap(),
                            old: Some(&old),
                            preserve_times,
                        },
                        Arc::clone(&admission),
                        None,
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
                assert_eq!(
                    crate::endpoint::local_identity::metadata_identity(
                        &std::fs::symlink_metadata(&output).unwrap(),
                        EntryKind::File
                    ),
                    old.identity
                );
                assert_eq!(
                    std::fs::read_dir(destination_dir.path()).unwrap().count(),
                    1
                );
                // Retarget after capture, holding the old inode to exclude reuse.
                std::fs::rename(&input, source_dir.path().join("held")).unwrap();
                std::os::unix::fs::symlink("later-source", &input).unwrap();
                match completion {
                    0 => {
                        tokio::time::timeout(Duration::from_secs(5), prepared.publish())
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(
                            std::fs::read_link(&output).unwrap(),
                            std::path::Path::new("../dangling-original")
                        );
                        let stat = std::fs::symlink_metadata(&output).unwrap();
                        if preserve_times {
                            assert_eq!((stat.mtime(), stat.mtime_nsec()), (12, 123));
                        } else {
                            assert_ne!((stat.mtime(), stat.mtime_nsec()), (12, 123));
                        }
                    }
                    1 => drop(prepared),
                    2 => {
                        admission.close();
                        assert!(matches!(
                            prepared.publish().await,
                            Err(LinkError::Admission(
                                crate::rooted_fs::RootedFsError::CommitCancelled
                            ))
                        ));
                    }
                    _ => unreachable!(),
                }
                if completion != 0 {
                    assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
                    assert_eq!(
                        crate::endpoint::local_identity::metadata_identity(
                            &std::fs::metadata(&output).unwrap(),
                            EntryKind::File
                        ),
                        old.identity
                    );
                }
                assert_eq!(
                    std::fs::read_dir(destination_dir.path()).unwrap().count(),
                    1
                );
                assert_eq!(
                    std::fs::read_link(&input).unwrap(),
                    std::path::Path::new("later-source")
                );
                assert_eq!(
                    std::fs::read_link(source_dir.path().join("held")).unwrap(),
                    std::path::Path::new("../dangling-original")
                );
                if let Some((client, remote, server)) = connected {
                    drop(remote);
                    drop(client);
                    tokio::time::timeout(Duration::from_secs(5), server)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                }
            }
        }
    }
}
