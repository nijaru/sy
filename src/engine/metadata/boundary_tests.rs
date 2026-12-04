use super::*;
use crate::endpoint::connected::{ConnectedDestination, ConnectedSource};
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::scan::ScanRequest;
use crate::protocol::{FrameKind, Operation};
use crate::remote::router::RouterConfig;
use crate::remote::runtime::{ClientRemoteSession, RemoteSessionError};
use futures::TryStreamExt;

#[tokio::test]
async fn invalid_metadata_plan_or_cutoff_cannot_acquire_source_input() {
    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    std::fs::write(destination_dir.path().join("target"), b"OLD").unwrap();
    let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
    let endpoint = LocalEndpoint::new(destination_dir.path().into());
    let old = crate::endpoint::local_entry_scan::local_entry_stream(
        destination_dir.path().into(),
        ScanRequest::default(),
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap()
    .pop()
    .unwrap();
    // This cannot be captured: even its path does not exist. The guard must
    // return its own typed refusal before entering SOURCE acquisition.
    let source = Entry::file(
        RelativePath::new("missing").unwrap(),
        3,
        Timestamp::UNIX_EPOCH,
    );
    for case in 0..4 {
        let mut source = source.clone();
        let mut old = old.clone();
        let admission = Arc::new(PublicationAdmission::default());
        match case {
            0 => old.identity = None,
            1 => source.kind = EntryKind::Directory,
            2 => old.kind = EntryKind::Directory,
            3 => admission.close(),
            _ => unreachable!(),
        }
        let result = prepare(
            Source::Native(&root),
            Destination::Native(&endpoint),
            &source,
            &old,
            MetadataOptions {
                admission,
                capture: Default::default(),
                policy: Default::default(),
            },
        )
        .await;
        match case {
            0 => assert!(matches!(result, Err(MetadataError::MissingDestination(_)))),
            1 | 2 => assert!(matches!(result, Err(MetadataError::InvalidShape))),
            3 => assert!(matches!(
                result,
                Err(MetadataError::Admission(
                    crate::rooted_fs::RootedFsError::CommitCancelled
                ))
            )),
            _ => unreachable!(),
        }
        assert_eq!(
            std::fs::read(destination_dir.path().join("target")).unwrap(),
            b"OLD"
        );
        assert_eq!(
            std::fs::read_dir(destination_dir.path()).unwrap().count(),
            1
        );
        assert_eq!(std::fs::read_dir(source_dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn connected_metadata_roles_are_checked_before_source_capture() {
    for operation in [Operation::Pull, Operation::Push] {
        let peer_dir = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        std::fs::write(destination_dir.path().join("target"), b"OLD").unwrap();
        let root = SourceRoot::open(source_dir.path().into()).await.unwrap();
        let endpoint = LocalEndpoint::new(destination_dir.path().into());
        let old = crate::endpoint::local_entry_scan::local_entry_stream(
            destination_dir.path().into(),
            ScanRequest::default(),
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .pop()
        .unwrap();
        let source = Entry::file(
            RelativePath::new("missing").unwrap(),
            3,
            Timestamp::UNIX_EPOCH,
        );
        let config = RouterConfig {
            max_active_streams: 1,
            ..Default::default()
        };
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(sr, sw, config));
        let client = ClientRemoteSession::connect(
            cr,
            cw,
            match operation {
                crate::protocol::Operation::Pull => crate::remote::operand::SessionQuery::Source {
                    path: peer_dir.path(),
                    contents: true,
                    intent: Default::default(),
                },
                operation => crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: peer_dir.path(),
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: operation == crate::protocol::Operation::PreviewPush,
                    intent: Default::default(),
                },
            },
            config,
        )
        .await
        .unwrap();
        let remote = client.request_handle();
        let (source_role, destination_role) = match operation {
            Operation::Push => (
                Source::Connected(ConnectedSource { remote: &remote }),
                Destination::Native(&endpoint),
            ),
            Operation::Pull => (
                Source::Native(&root),
                Destination::Connected(ConnectedDestination { remote: &remote }),
            ),
            _ => unreachable!(),
        };
        let result = prepare(
            source_role,
            destination_role,
            &source,
            &old,
            MetadataOptions {
                admission: Arc::new(PublicationAdmission::default()),
                capture: Default::default(),
                policy: Default::default(),
            },
        )
        .await;
        match operation {
            Operation::Push => assert!(matches!(
                result,
                Err(MetadataError::Source(SourceError::Session(
                    RemoteSessionError::OperationMismatch {
                        kind: FrameKind::Metadata,
                        ..
                    }
                )))
            )),
            Operation::Pull => assert!(matches!(
                result,
                Err(MetadataError::Destination(DestinationError::Session(
                    RemoteSessionError::OperationMismatch {
                        kind: FrameKind::Metadata,
                        ..
                    }
                )))
            )),
            _ => unreachable!(),
        }
        assert_eq!(
            std::fs::read(destination_dir.path().join("target")).unwrap(),
            b"OLD"
        );
        assert_eq!(
            std::fs::read_dir(destination_dir.path()).unwrap().count(),
            1
        );
        assert_eq!(std::fs::read_dir(peer_dir.path()).unwrap().count(), 0);
        drop(remote);
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
