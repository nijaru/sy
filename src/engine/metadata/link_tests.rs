use super::*;
use crate::endpoint::connected::{ConnectedDestination, ConnectedSource};
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::namespace::NamespaceParent;
use crate::protocol::Operation;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

async fn entry(stream: crate::engine::reconcile::EntryStream, name: &str) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.path.as_path() == Path::new(name))
        .unwrap()
}

#[tokio::test]
async fn link_metadata_custody_is_readless_mapped_and_cancellable_without_copying_payload() {
    for placement in 0..3 {
        for completion in 0..3 {
            let source_dir = tempfile::tempdir().unwrap();
            let destination_dir = tempfile::tempdir().unwrap();
            let input = source_dir.path().join("source");
            let output = destination_dir.path().join("target");
            std::os::unix::fs::symlink("../SOURCE-payload-not-requested", &input).unwrap();
            std::os::unix::fs::symlink("../OLD-payload", &output).unwrap();
            let time = filetime::FileTime::from_unix_time(12, 123);
            filetime::set_symlink_file_times(&input, time, time).unwrap();
            let old_time = filetime::FileTime::from_unix_time(44, 456);
            filetime::set_symlink_file_times(&output, old_time, old_time).unwrap();
            let old = entry(
                crate::endpoint::local_entry_scan::local_entry_stream(
                    destination_dir.path().into(),
                    Default::default(),
                ),
                "target",
            )
            .await;
            let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
            let mut candidate = entry(root.entries(Default::default()), "source").await;
            let mut endpoint = LocalEndpoint::new(destination_dir.path().into());
            if placement == 0 {
                let effects =
                    crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(&root)
                        .await
                        .unwrap();
                let (qualified, namespace) = endpoint.with_namespace_qualification().await.unwrap();
                namespace.qualify(NamespaceParent::Root).await.unwrap();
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
                let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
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
                        entry(remote.scan(Default::default()).await.unwrap(), "source").await;
                } else {
                    let namespace = remote.begin_namespace_qualification().await.unwrap();
                    namespace.qualify(NamespaceParent::Root).await.unwrap();
                    namespace.seal().await.unwrap();
                }
                Some((client, remote, server))
            } else {
                None
            };
            candidate.modified = Timestamp::UNIX_EPOCH;
            candidate.symlink_target = Some("SCAN-poison".into());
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
                    &candidate,
                    &old,
                    MetadataOptions {
                        admission: Arc::clone(&admission),
                        // All three remain skipped on symlinks, including on a
                        // platform/build without their native preservation support.
                        capture: CaptureRequest {
                            preservation: crate::endpoint::io::PreservationRequest {
                                xattrs: true,
                                acl: true,
                            },
                            flags: true,
                        },
                        policy: ExecutionPolicy {
                            preserve_permissions: true,
                            preserve_times: true,
                        },
                    },
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let state = |path: &Path| {
                let m = std::fs::symlink_metadata(path).unwrap();
                (
                    m.ino(),
                    m.nlink(),
                    m.mode(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                )
            };
            let before = state(&output);
            assert_eq!((before.3, before.4), (44, 456));
            assert_eq!(
                std::fs::read_link(&output).unwrap(),
                Path::new("../OLD-payload")
            );
            // Change the SOURCE binding after capture while retaining its old
            // inode. Publication must not perform a second SOURCE request.
            let held = source_dir.path().join("held");
            std::fs::rename(&input, &held).unwrap();
            std::os::unix::fs::symlink("later-SOURCE", &input).unwrap();
            let source_before = state(&input);
            let held_before = state(&held);
            match completion {
                0 => {
                    let completed =
                        tokio::time::timeout(Duration::from_secs(5), prepared.publish())
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(completed.modified, Some(Timestamp::new(12, 123).unwrap()));
                    assert_eq!(completed.unix_mode, None);
                    let actual = state(&output);
                    assert_eq!((actual.3, actual.4), (12, 123));
                    assert_eq!(
                        actual.0, before.0,
                        "supported in-place link metadata replaced OLD"
                    );
                }
                1 => {
                    drop(prepared);
                    assert_eq!(state(&output), before);
                }
                _ => {
                    admission.close();
                    let result = tokio::time::timeout(Duration::from_secs(5), prepared.publish())
                        .await
                        .unwrap();
                    assert!(matches!(
                        result,
                        Err(MetadataError::Admission(
                            crate::rooted_fs::RootedFsError::CommitCancelled
                        ))
                    ));
                    assert_eq!(state(&output), before);
                }
            }
            assert_eq!(
                std::fs::read_link(&output).unwrap(),
                Path::new("../OLD-payload")
            );
            assert_eq!(
                std::fs::read_dir(destination_dir.path()).unwrap().count(),
                1
            );
            assert_eq!(state(&input), source_before);
            assert_eq!(state(&held), held_before);
            assert_eq!(
                std::fs::read_link(&input).unwrap(),
                Path::new("later-SOURCE")
            );
            assert_eq!(
                std::fs::read_link(&held).unwrap(),
                Path::new("../SOURCE-payload-not-requested")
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
