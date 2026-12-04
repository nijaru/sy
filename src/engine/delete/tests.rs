use super::*;
use crate::endpoint::connected::ConnectedDestination;
use crate::endpoint::local::LocalEndpoint;
use crate::engine::scan::ScanRequest;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

#[derive(Clone, Copy, Debug)]
enum Case {
    Backup,
    BackupFailure,
    Changed,
    MissingIdentity,
    Cancelled,
    Symlink,
    EmptyDirectory,
    LateChild,
}

#[tokio::test]
async fn common_deletion_preserves_observations_backups_and_late_arrivals() {
    for connected in [false, true] {
        for case in [
            Case::Backup,
            Case::BackupFailure,
            Case::Changed,
            Case::MissingIdentity,
            Case::Cancelled,
            Case::Symlink,
            Case::EmptyDirectory,
            Case::LateChild,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let path = directory.path().join("entry");
            let target = outside.path().join("target");
            std::fs::write(&target, b"outside").unwrap();
            match case {
                Case::Symlink => std::os::unix::fs::symlink(&target, &path).unwrap(),
                Case::EmptyDirectory | Case::LateChild => std::fs::create_dir(&path).unwrap(),
                _ => std::fs::write(&path, b"old").unwrap(),
            }
            let entry = crate::endpoint::local_entry_scan::local_entry_stream(
                directory.path().to_path_buf(),
                ScanRequest::default(),
            )
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .find(|entry| entry.path.as_path() == std::path::Path::new("entry"))
            .unwrap();
            let mut action = DeleteAction {
                path: entry.path,
                kind: entry.kind,
                identity: entry.identity,
            };
            let (endpoint, namespace) = LocalEndpoint::new(directory.path().to_path_buf())
                .with_namespace_qualification()
                .await
                .unwrap();
            namespace.seal().await.unwrap();
            let remote = if connected {
                let config = RouterConfig {
                    max_active_streams: 1,
                    ..Default::default()
                };
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (cr, cw) = tokio::io::split(client);
                let (sr, sw) = tokio::io::split(server);
                let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
                let client = ClientRemoteSession::connect(
                    cr,
                    cw,
                    crate::remote::operand::SessionQuery::Destination {
                        assume_exclusive_destination: false,
                        path: directory.path(),
                        source: crate::rooted_fs::operand::SourceShape::Directory {
                            basename: None,
                        },
                        preview: false,
                        intent: Default::default(),
                    },
                    config,
                )
                .await
                .unwrap();
                let remote = client.request_handle();
                let namespace = remote.begin_namespace_qualification().await.unwrap();
                namespace
                    .qualify(crate::engine::namespace::NamespaceParent::Root)
                    .await
                    .unwrap();
                namespace.seal().await.unwrap();
                Some((client, remote, server))
            } else {
                None
            };
            let destination = match &remote {
                Some((_, remote, _)) => Destination::Connected(ConnectedDestination { remote }),
                None => Destination::Native(&endpoint),
            };
            match case {
                Case::BackupFailure => {
                    std::fs::create_dir(directory.path().join("entry~")).unwrap();
                    std::fs::write(directory.path().join("entry~/keep"), b"keep").unwrap();
                }
                Case::Changed => std::fs::write(&path, b"changed").unwrap(),
                Case::LateChild => std::fs::write(path.join("arrival"), b"arrival").unwrap(),
                Case::MissingIdentity => action.identity = None,
                _ => {}
            }
            let admission = PublicationAdmission::default();
            if matches!(case, Case::Cancelled) {
                admission.close();
            }
            let scheduler = Scheduler::new(Default::default()).unwrap();
            let backup = FileBackup::connected(crate::engine::backup::BackupPolicy::in_root(
                None,
                "~".into(),
            ));
            let result = execute_delete(
                destination,
                &action,
                Some(&backup),
                &admission,
                &scheduler,
                None,
            )
            .await;
            match case {
                Case::Backup => {
                    assert_eq!(result.unwrap(), RemovalOutcome::Removed);
                    assert!(!path.exists());
                    assert_eq!(
                        std::fs::read(directory.path().join("entry~")).unwrap(),
                        b"old"
                    );
                    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
                }
                Case::Symlink | Case::EmptyDirectory => {
                    assert_eq!(result.unwrap(), RemovalOutcome::Removed);
                    assert!(!path.try_exists().unwrap());
                    assert!(!directory.path().join("entry~").exists());
                    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
                }
                Case::LateChild => {
                    assert!(
                        matches!(result, Err(DeleteError::UnexpectedNonempty(ref path))
                        if path.as_path() == std::path::Path::new("entry"))
                    );
                    assert_eq!(std::fs::read(path.join("arrival")).unwrap(), b"arrival");
                    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
                }
                Case::MissingIdentity => {
                    assert!(matches!(result, Err(DeleteError::MissingIdentity(_))));
                    assert_eq!(std::fs::read(&path).unwrap(), b"old");
                    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
                }
                Case::Cancelled => {
                    assert!(matches!(
                        result,
                        Err(DeleteError::Cancelled(
                            crate::rooted_fs::RootedFsError::CommitCancelled
                        ))
                    ));
                    assert_eq!(std::fs::read(&path).unwrap(), b"old");
                    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
                }
                Case::Changed | Case::BackupFailure => {
                    let error = result.unwrap_err();
                    match (case, &error) {
                        (
                            Case::Changed,
                            DeleteError::Destination(DestinationError::Rooted(
                                crate::rooted_fs::RootedFsError::CopySourceChanged(changed),
                            )),
                        ) if !connected && changed == std::path::Path::new("entry") => {}
                        (
                            Case::BackupFailure,
                            DeleteError::Destination(DestinationError::Rooted(
                                crate::rooted_fs::RootedFsError::NonEmptyDirectoryReplacement(
                                    changed,
                                ),
                            )),
                        ) if !connected && changed == std::path::Path::new("entry~") => {}
                        (
                            _,
                            DeleteError::Destination(DestinationError::Session(
                                crate::remote::runtime::RemoteSessionError::Mutation(_),
                            )),
                        ) if connected => {}
                        _ => panic!("{connected}/{case:?}: lost operation cause: {error:?}"),
                    }
                    assert_eq!(
                        std::fs::read(&path).unwrap(),
                        if matches!(case, Case::Changed) {
                            &b"changed"[..]
                        } else {
                            &b"old"[..]
                        }
                    );
                    if matches!(case, Case::BackupFailure) {
                        assert_eq!(
                            std::fs::read(directory.path().join("entry~/keep")).unwrap(),
                            b"keep"
                        );
                        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
                    } else {
                        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
                    }
                }
            }
            assert_eq!(std::fs::read(&target).unwrap(), b"outside");
            if let Some((client, handle, server)) = remote {
                drop(handle);
                drop(client);
                let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(case, Case::Changed | Case::BackupFailure) {
                    let expected = match case {
                        Case::Changed => {
                            crate::rooted_fs::RootedFsError::CopySourceChanged("entry".into())
                        }
                        Case::BackupFailure => {
                            crate::rooted_fs::RootedFsError::NonEmptyDirectoryReplacement(
                                "entry~".into(),
                            )
                        }
                        _ => unreachable!(),
                    };
                    assert!(
                        matches!(result, Err(crate::remote::serve::ServeError::Request(reason))
                        if reason == expected.to_string())
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }
}

/// Gate a completed server operation's response, not the filesystem work under
/// test. Armed only after handshake and namespace qualification have finished.
struct ResponseGate<W> {
    writer: W,
    armed: Arc<AtomicBool>,
    reached: Option<tokio::sync::oneshot::Sender<()>>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ResponseGate<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.armed.load(Ordering::Acquire) {
            if let Some(reached) = this.reached.take() {
                reached.send(()).unwrap();
            }
            match Pin::new(&mut this.resume).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => this.armed.store(false, Ordering::Release),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(std::io::Error::other(error))),
            }
        }
        Pin::new(&mut this.writer).poll_write(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn cutoff_after_backup_refuses_new_removal_and_joins_the_real_session() {
    use crate::endpoint::source_root::SourceRoot;
    use crate::engine::controller::SyncPlanExecutor;
    use crate::engine::executor::{ExecutionError, SyncExecutor};

    let source_directory = tempfile::tempdir().unwrap();
    let source = SourceRoot::open(source_directory.path().to_path_buf())
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("entry");
    std::fs::write(&path, b"old").unwrap();
    let entry = crate::endpoint::local_entry_scan::local_entry_stream(
        directory.path().to_path_buf(),
        ScanRequest::default(),
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap()
    .into_iter()
    .find(|entry| entry.is_file())
    .unwrap();
    let action = DeleteAction {
        path: entry.path,
        kind: entry.kind,
        identity: entry.identity,
    };
    let config = RouterConfig {
        max_active_streams: 1,
        ..Default::default()
    };
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let armed = Arc::new(AtomicBool::new(false));
    let (reached, waiting) = tokio::sync::oneshot::channel();
    let (resume, resumed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        sr,
        ResponseGate {
            writer: sw,
            armed: Arc::clone(&armed),
            reached: Some(reached),
            resume: resumed,
        },
        config,
    ));
    let client = ClientRemoteSession::connect(
        cr,
        cw,
        crate::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: directory.path(),
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: false,
            intent: Default::default(),
        },
        config,
    )
    .await
    .unwrap();
    let remote = client.request_handle();
    let namespace = remote.begin_namespace_qualification().await.unwrap();
    namespace
        .qualify(crate::engine::namespace::NamespaceParent::Root)
        .await
        .unwrap();
    namespace.seal().await.unwrap();
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Push {
            source,
            destination: remote,
        },
        Scheduler::new(Default::default()).unwrap(),
    )
    .with_backup(Some(crate::engine::backup::FileBackup::connected(
        crate::engine::backup::BackupPolicy::in_root(None, "~".into()),
    )));
    armed.store(true, Ordering::Release);
    let cancellation = async {
        waiting.await.unwrap();
        // The actual backup has committed, but its ACK has not reached CLIENT.
        assert_eq!(
            std::fs::read(directory.path().join("entry~")).unwrap(),
            b"old"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        executor.close_mutation_admission();
        resume.send(()).unwrap();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(executor.execute_delete(action), cancellation)
    })
    .await
    .unwrap();
    assert!(
        matches!(
            result,
            Err(ExecutionError::Delete(DeleteError::Cancelled(
                crate::rooted_fs::RootedFsError::CommitCancelled
            )))
        ),
        "{result:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert_eq!(
        std::fs::read(directory.path().join("entry~")).unwrap(),
        b"old"
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    drop(executor);
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
