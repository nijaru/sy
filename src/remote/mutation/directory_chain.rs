use super::{receive_ack_frame, send_mutation, RemoteMutationError, Result};
use crate::engine::domain::RelativePath;
use crate::protocol::directory_chain::{ChainStop, DirectoryChainReceipt, MAX_DIRECTORY_CHAIN};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, StreamId, WireMutation,
};
use crate::remote::path::{encode_relative_path, ensure_compatible_path_encoding};
use crate::remote::router::RouterSender;
use crate::rooted_fs::{RootedFs, RootedFsError};

pub(in crate::remote) async fn request(
    sender: &RouterSender,
    head: &RelativePath,
    last: &RelativePath,
    count: usize,
    peer: PlatformOs,
) -> Result<DirectoryChainReceipt> {
    ensure_compatible_path_encoding(peer)?;
    let mutation = WireMutation::create_directory_chain(
        encode_relative_path(head.as_path())?,
        encode_relative_path(last.as_path())?,
    );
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

fn paths(head: RelativePath, last: RelativePath) -> Result<Vec<RelativePath>> {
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
    head: RelativePath,
    last: RelativePath,
) -> Result<()> {
    let paths = paths(head, last)?;
    let (receipt, failure) = tokio::task::spawn_blocking(move || {
        let mut receipt = DirectoryChainReceipt::default();
        for path in paths {
            // Each call obtains its own late admission. A closed transport
            // can let an admitted mkdir finish, but not start its child.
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
    async fn chain_reports_confirmed_prefix_and_stops_after_admission_closes() {
        for disconnect in [false, true] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let own_root = tempfile::tempdir().unwrap();
                let head = rel("a");
                let last = rel("a/b/c");
                let (mut rooted, authority) = RootedFs::open(own_root.path().into()).await.unwrap()
                    .with_namespace_qualification().await.unwrap();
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
                        super::super::serve_incoming_mutation_rooted(rooted, incoming, &ss, peer, false, true).await
                    }
                });
                let request = request(&cs, &head, &last, 3, peer);
                tokio::pin!(request);
                tokio::select! {
                    reached = paused => reached.unwrap(),
                    outcome = &mut request => panic!("chain returned before second admission: {outcome:?}"),
                }
                assert!(own_root.path().join("a").is_dir());
                assert!(!own_root.path().join("a/b").exists());
                if disconnect {
                    ss.fail(Arc::new(RouterError::WriterClosed));
                } else {
                    run.close();
                }
                resume.send(()).unwrap();
                let result = request.await;
                assert!(task.await.unwrap().is_err());
                assert_eq!(own_root.path().join("a/b").is_dir(), disconnect);
                assert!(!own_root.path().join("a/b/c").exists());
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
