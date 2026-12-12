use super::{receive_ack_frame, send_mutation, RemoteMutationError, Result};
use crate::engine::domain::RelativePath;
use crate::protocol::directory_chain::{
    ChainStop, DirectoryChainReceipt, FinalizeChainMember, FinalizeChainReceipt,
    MAX_DIRECTORY_CHAIN,
};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, StreamId, WireMutation,
};
use crate::remote::path::{encode_relative_path, ensure_compatible_path_encoding};
use crate::remote::router::RouterSender;
use crate::rooted_fs::{RootedFs, RootedFsError};

fn page(paths: &[RelativePath], items: Option<Vec<FinalizeChainMember>>) -> Result<WireMutation> {
    let (first, rest) = paths
        .split_first()
        .ok_or(ProtocolError::InvalidMessage("empty directory page"))?;
    Ok(WireMutation::directory_page(
        encode_relative_path(first.as_path())?,
        rest.iter()
            .map(|path| encode_relative_path(path.as_path()))
            .collect::<std::result::Result<_, _>>()?,
        items,
    ))
}

pub(in crate::remote) async fn request(
    sender: &RouterSender,
    paths: &[RelativePath],
    siblings: bool,
    peer: PlatformOs,
) -> Result<DirectoryChainReceipt> {
    ensure_compatible_path_encoding(peer)?;
    let count = paths.len();
    let head = &paths[0];
    let last = &paths[count - 1];
    let mutation = if siblings {
        page(paths, None)?
    } else {
        WireMutation::create_directory_chain(
            encode_relative_path(head.as_path())?,
            encode_relative_path(last.as_path())?,
        )
    };
    let result = async {
        let mut inbox = send_mutation(sender, mutation).await?;
        let stream_id = inbox.stream_id();
        let frame = receive_ack_frame(&mut inbox, stream_id).await?;
        Ok(DirectoryChainReceipt::decode(
            frame.frame().payload(),
            count,
        )?)
    };
    result
        .await
        .map_err(|source| RemoteMutationError::DirectoryChainUnconfirmed {
            head: head.clone(),
            last: last.clone(),
            source: Box::new(source),
        })
}

pub(super) fn paths(head: RelativePath, last: RelativePath) -> Result<Vec<RelativePath>> {
    let bad_shape = || ProtocolError::InvalidMessage("invalid direct directory chain");
    if last == head || !last.as_path().starts_with(head.as_path()) {
        return Err(bad_shape().into());
    }
    let mut paths = Vec::with_capacity(MAX_DIRECTORY_CHAIN);
    let mut current = last;
    loop {
        if paths.len() == MAX_DIRECTORY_CHAIN {
            return Err(bad_shape().into());
        }
        if current == head {
            paths.push(current);
            paths.reverse();
            return Ok(paths);
        }
        let parent = current.parent().ok_or_else(bad_shape)?;
        paths.push(current);
        current = parent;
    }
}

pub(super) async fn serve(
    rooted: RootedFs,
    sender: &RouterSender,
    stream: StreamId,
    paths: Vec<RelativePath>,
) -> Result<()> {
    let (receipt, failure) = tokio::task::spawn_blocking(move || {
        let mut receipt = DirectoryChainReceipt::default();
        for path in paths {
            // Each call obtains its own late admission. A closed transport
            // can let an admitted mkdir finish, but not start the next member.
            match rooted.create_directory_with_access_blocking(&path, false) {
                Ok(identity) => receipt.confirm(*identity.as_bytes()),
                Err(error) => {
                    receipt.stop = Some(if matches!(error, RootedFsError::CommitCancelled) {
                        ChainStop::Cancelled
                    } else {
                        ChainStop::unconfirmed(&error.to_string())
                    });
                    return (receipt, Some(error));
                }
            }
        }
        (receipt, None)
    })
    .await
    .map_err(|error| RemoteMutationError::Worker(error.to_string()))?;
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream,
            receipt.encode()?,
        )?)
        .await?;
    failure.map_or(Ok(()), |error| Err(error.into()))
}

pub(in crate::remote) async fn request_finalize(
    sender: &RouterSender,
    paths: &[RelativePath],
    siblings: bool,
    items: Vec<FinalizeChainMember>,
    peer: PlatformOs,
) -> Result<FinalizeChainReceipt> {
    ensure_compatible_path_encoding(peer)?;
    let count = items.len();
    let first = &paths[0];
    let last = &paths[paths.len() - 1];
    let mutation = if siblings {
        page(paths, Some(items))?
    } else {
        WireMutation::finalize_directory_chain(
            encode_relative_path(last.as_path())?,
            encode_relative_path(first.as_path())?,
            items,
        )
    };
    let result = async {
        let mut inbox = send_mutation(sender, mutation).await?;
        let stream_id = inbox.stream_id();
        let frame = receive_ack_frame(&mut inbox, stream_id).await?;
        Ok(FinalizeChainReceipt::decode(
            frame.frame().payload(),
            count,
        )?)
    };
    result
        .await
        .map_err(|source| RemoteMutationError::DirectoryChainUnconfirmed {
            head: first.clone(),
            last: last.clone(),
            source: Box::new(source),
        })
}

pub(super) async fn serve_finalize(
    rooted: RootedFs,
    sender: &RouterSender,
    stream: StreamId,
    paths: Vec<RelativePath>,
    items: Vec<FinalizeChainMember>,
) -> Result<()> {
    if paths.len() != items.len() {
        return Err(
            ProtocolError::InvalidMessage("finalizer chain count does not match path").into(),
        );
    }
    let (receipt, failure) = tokio::task::spawn_blocking(move || {
        let mut receipt = FinalizeChainReceipt::default();
        for (path, item) in paths.into_iter().zip(items) {
            let result = super::super::directory::apply(
                &rooted,
                &path,
                crate::engine::domain::EntryIdentity::from_bytes(item.identity),
                None,
                Some(item.modified),
                &Default::default(),
            );
            if let Err(error) = result {
                receipt.stop = Some(
                    if matches!(
                        error,
                        super::super::metadata::RemoteMetadataError::RootedFs(
                            RootedFsError::CommitCancelled
                        )
                    ) {
                        ChainStop::Cancelled
                    } else {
                        ChainStop::unconfirmed(&error.to_string())
                    },
                );
                return (receipt, Some(error));
            }
            receipt.completed += 1;
        }
        (receipt, None)
    })
    .await
    .map_err(|error| RemoteMutationError::Worker(error.to_string()))?;
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream,
            receipt.encode()?,
        )?)
        .await?;
    failure.map_or(Ok(()), |error| {
        Err(RemoteMutationError::Finalize(Box::new(error)))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::endpoint::publication::PublicationAdmission;
    use crate::engine::namespace::NamespaceQualification;
    use crate::protocol::Platform;
    use crate::remote::router::{FrameRouter, RouterConfig, RouterError, RouterRole};
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use std::sync::Arc;
    use std::time::Duration;

    fn rel(path: &str) -> RelativePath {
        RelativePath::new(path).unwrap()
    }

    #[test]
    fn chain_paths_require_exact_bound_and_ancestor() {
        assert_eq!(
            paths(rel("a/b"), rel("a/b/c/d")).unwrap(),
            [rel("a/b"), rel("a/b/c"), rel("a/b/c/d")]
        );
        for tail in [
            "a/b",
            "a/bc/d",
            "a/B/c",
            "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r",
        ] {
            assert!(paths(rel("a/b"), rel(tail)).is_err(), "{tail}");
        }
    }

    #[tokio::test]
    async fn finalizer_chain_reports_prefix_and_joins_the_admitted_timestamp() {
        use crate::engine::domain::Timestamp;
        for (siblings, disconnect) in [(false, false), (false, true), (true, false), (true, true)] {
            let capability = if siblings {
                crate::protocol::CapabilitySet::PUSH_DIRECTORY_PAGE
            } else {
                crate::protocol::CapabilitySet::FINALIZE_CHAINS
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                let root = tempfile::tempdir().unwrap();
                let shallowest = rel("a");
                let parent = rel(if siblings { "b" } else { "a/b" });
                let deepest = rel(if siblings { "c" } else { "a/b/c" });
                let (mut rooted, authority) = RootedFs::open(root.path().into()).await.unwrap()
                    .with_namespace_qualification().await.unwrap();
                if siblings {
                    authority.wire_qualify_new_parent(&shallowest).await.unwrap();
                    authority.wire_qualify_new_parent(&parent).await.unwrap();
                }
                authority.wire_qualify_new_parent(&deepest).await.unwrap();
                authority.seal().await.unwrap();
                let modified = Timestamp::new(1_700_000_123, 0).unwrap();
                let items = [&shallowest, &parent, &deepest].into_iter().map(|path| {
                    let identity = rooted.create_directory_with_access_blocking(path, false).unwrap();
                    FinalizeChainMember { identity: *identity.as_bytes(), modified }
                }).collect::<Vec<_>>().into_iter().rev().collect();
                let (client, server) = tokio::io::duplex(4096);
                let (cr, cw) = tokio::io::split(client);
                let (sr, sw) = tokio::io::split(server);
                let client = FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
                let mut server = FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
                let cs = client.sender();
                let ss = server.sender();
                let run = Arc::new(PublicationAdmission::default());
                rooted.bind_session_mutations(ss.publication_admission(), false);
                rooted.bind_run_mutations(Arc::clone(&run));
                let (reached, paused) = tokio::sync::oneshot::channel();
                let (resume, wait) = std::sync::mpsc::channel();
                rooted.pause_mutation_at(1, PublicationPause {
                    point: if disconnect { PublicationPausePoint::AfterAdmission } else { PublicationPausePoint::BeforeAdmission },
                    reached,
                    resume: wait,
                });
                let peer = Platform::current().os;
                let task = tokio::spawn({
                    let ss = ss.clone();
                    async move {
                        let incoming = server.incoming().recv().await.unwrap().unwrap();
                        super::super::serve_incoming_mutation_rooted(rooted, incoming, &ss, peer, false, capability).await
                    }
                });
                let paths = [deepest.clone(), parent.clone(), shallowest.clone()];
                let result = request_finalize(&cs, &paths, siblings, items, peer);
                tokio::pin!(result);
                tokio::select! {
                    reached = paused => reached.unwrap(),
                    actual = &mut result => panic!("finalizer returned before second admission: {actual:?}"),
                }
                let changed = |path: &RelativePath| {
                    std::fs::metadata(root.path().join(path.as_path())).unwrap().modified().unwrap()
                        == modified.to_system_time().unwrap()
                };
                assert!(changed(&deepest));
                assert!(!changed(&parent));
                if disconnect {
                    ss.fail(Arc::new(RouterError::WriterClosed));
                } else {
                    run.close();
                }
                resume.send(()).unwrap();
                let result = result.await;
                assert!(task.await.unwrap().is_err());
                assert_eq!(changed(&parent), disconnect);
                assert!(!changed(&shallowest));
                if disconnect {
                    assert!(matches!(result, Err(RemoteMutationError::DirectoryChainUnconfirmed { .. })));
                } else {
                    assert_eq!(result.unwrap(), FinalizeChainReceipt { completed: 1, stop: Some(ChainStop::Cancelled) });
                }
            }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn chain_reports_confirmed_prefix_and_stops_after_admission_closes() {
        for (siblings, disconnect) in [(false, false), (false, true), (true, false), (true, true)] {
            let capability = if siblings {
                crate::protocol::CapabilitySet::PUSH_DIRECTORY_PAGE
            } else {
                crate::protocol::CapabilitySet::MKDIR_CHAINS
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                let own_root = tempfile::tempdir().unwrap();
                let head = rel("a");
                let middle = rel(if siblings { "b" } else { "a/b" });
                let last = rel(if siblings { "c" } else { "a/b/c" });
                let (mut rooted, authority) = RootedFs::open(own_root.path().into()).await.unwrap()
                    .with_namespace_qualification().await.unwrap();
                if siblings {
                    authority.wire_qualify_new_parent(&head).await.unwrap();
                    authority.wire_qualify_new_parent(&middle).await.unwrap();
                }
                authority.wire_qualify_new_parent(&last).await.unwrap();
                authority.seal().await.unwrap();
                let (client, server) = tokio::io::duplex(4096);
                let (cr, cw) = tokio::io::split(client);
                let (sr, sw) = tokio::io::split(server);
                let client = FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
                let mut server = FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
                let cs = client.sender();
                let ss = server.sender();
                let run = Arc::new(PublicationAdmission::default());
                rooted.bind_session_mutations(ss.publication_admission(), false);
                rooted.bind_run_mutations(Arc::clone(&run));
                let (reached, paused) = tokio::sync::oneshot::channel();
                let (resume, wait) = std::sync::mpsc::channel();
                // In both arms mkdir a is finished. If the connection dies
                // while b is admitted, b can finish, but c must never run.
                rooted.pause_mutation_at(1, PublicationPause {
                    point: if disconnect { PublicationPausePoint::AfterAdmission } else { PublicationPausePoint::BeforeAdmission },
                    reached,
                    resume: wait,
                });
                let peer = Platform::current().os;
                let task = tokio::spawn({
                    let ss = ss.clone();
                    async move {
                        let incoming = server.incoming().recv().await.unwrap().unwrap();
                        super::super::serve_incoming_mutation_rooted(rooted, incoming, &ss, peer, false, capability).await
                    }
                });
                let paths = [head, middle, last];
                let request = request(&cs, &paths, siblings, peer);
                tokio::pin!(request);
                tokio::select! {
                    reached = paused => reached.unwrap(),
                    outcome = &mut request => panic!("chain returned before second admission: {outcome:?}"),
                }
                assert!(own_root.path().join("a").is_dir());
                assert!(!own_root.path().join(paths[1].as_path()).exists());
                if disconnect {
                    ss.fail(Arc::new(RouterError::WriterClosed));
                } else {
                    run.close();
                }
                resume.send(()).unwrap();
                let result = request.await;
                assert!(task.await.unwrap().is_err());
                assert_eq!(own_root.path().join(paths[1].as_path()).is_dir(), disconnect);
                assert!(!own_root.path().join(paths[2].as_path()).exists());
                if disconnect {
                    assert!(matches!(result, Err(RemoteMutationError::DirectoryChainUnconfirmed { .. })));
                } else {
                    let receipt = result.unwrap();
                    let native = std::fs::symlink_metadata(own_root.path().join("a")).unwrap();
                    let identity = crate::endpoint::local_identity::metadata_identity(&native, crate::engine::domain::EntryKind::Directory).unwrap();
                    assert_eq!(receipt.confirmed(), &[*identity.as_bytes()]);
                    assert_eq!(receipt.stop, Some(ChainStop::Cancelled));
                }
            }).await.unwrap();
        }
    }
}
