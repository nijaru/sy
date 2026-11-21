use super::*;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::controller::SyncPlanExecutor;
use futures::TryStreamExt;

#[tokio::test]
async fn publication_retirement_error_keeps_confirmed_transfer_after_source_root_loss() {
    let parent = tempfile::tempdir().unwrap();
    let source_path = parent.path().join("source");
    let held = parent.path().join("held-source");
    let output = tempfile::tempdir().unwrap();
    std::fs::create_dir(&source_path).unwrap();
    std::fs::write(source_path.join("input"), b"closed actual input").unwrap();
    let source = SourceRoot::open(source_path.clone()).await.unwrap();
    let entry = source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let executor = SyncExecutor::new(
        EndpointPair::Local {
            source,
            destination: LocalEndpoint::new(output.path().to_path_buf()).into(),
        },
        Scheduler::new(Default::default()).unwrap(),
    )
    .with_remove_source_files(true)
    .unwrap();
    let destination = RelativePath::new("output").unwrap();
    let completed = crate::engine::file::prepare_file(
        executor.endpoints.source(),
        executor.endpoints.destination(),
        FilePlan {
            source: &entry,
            destination_path: &destination,
            old: None,
            metadata: Default::default(),
        },
        executor.file_options(),
        None,
    )
    .await
    .unwrap()
    .publish()
    .await
    .unwrap();
    let expected = completed.summary;
    // The actual reader has already closed and publication has completed.
    // Lose the operator SOURCE root before separate retirement bookkeeping.
    std::fs::rename(&source_path, &held).unwrap();
    std::fs::create_dir(&source_path).unwrap();
    std::fs::write(source_path.join("input"), b"foreign").unwrap();
    let error = executor.finish_file(completed, &entry).await.unwrap_err();
    assert!(matches!(error,
        ExecutionError::RetirementAfterCompletion {
            confirmed: WorkResult::Transfer(summary), source,
        } if summary == expected && matches!(*source,
            ExecutionError::Rooted(crate::rooted_fs::RootedFsError::RootChanged(ref path))
            if path == &source_path
        )
    ));
    assert_eq!(executor.close_source_removals().await.unwrap(), 0);
    assert_eq!(
        std::fs::read(output.path().join("output")).unwrap(),
        b"closed actual input"
    );
    assert_eq!(
        std::fs::read(held.join("input")).unwrap(),
        b"closed actual input"
    );
    assert_eq!(
        std::fs::read(source_path.join("input")).unwrap(),
        b"foreign"
    );
}

#[tokio::test]
async fn connected_source_cannot_enable_following_or_removal_or_acquire_destination() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let pending = destination.path().join("missing/output");
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        reader,
        writer,
        Default::default(),
    ));
    let (reader, writer) = tokio::io::split(client_io);
    let client = crate::remote::runtime::ClientRemoteSession::connect(
        reader,
        writer,
        crate::remote::operand::SessionQuery::Source {
            path: source.path(),
            contents: true,
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();
    for following in [false, true] {
        let executor = SyncExecutor::new(
            EndpointPair::Pull {
                source: client.request_handle(),
                destination: pending.clone().into(),
            },
            Scheduler::new(Default::default()).unwrap(),
        );
        let result = if following {
            executor.with_follow_symlinks(true)
        } else {
            executor.with_remove_source_files(true)
        };
        assert!(matches!(
            result,
            Err(ExecutionError::NativeSourceRequired(_))
        ));
    }
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
}
