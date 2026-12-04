use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::controller::{
    preflight_sync, SyncController, SyncPlan, SyncPlanExecutor, SyncSummary,
};
use crate::engine::delete_plan::{DeleteLimit, DeletePolicy};
use crate::engine::executor::SyncExecutor;
use crate::engine::namespace::{NamespacePreflight, NamespaceQualification};
use crate::engine::planner::ComparisonPolicy;
use crate::engine::reconcile::EntryStream;
use crate::engine::scan::ScanRequest;
use crate::engine::scheduler::Scheduler;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use std::num::NonZeroUsize;
use std::time::Duration;

async fn deletion_plan(
    source: &SourceRoot,
    destination: EntryStream,
    namespace: &dyn NamespaceQualification,
) -> SyncPlan {
    preflight_sync(
        source.entries(ScanRequest::default()),
        destination,
        ComparisonPolicy::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        NamespacePreflight::new(namespace),
        |_| true,
    )
    .await
    .unwrap()
}

async fn execute<E: SyncPlanExecutor + 'static>(executor: E, plan: SyncPlan) -> SyncSummary {
    let controller = SyncController::new(executor, NonZeroUsize::new(1).unwrap());
    let result = controller.execute(plan).await;
    controller.close().await.unwrap();
    result.unwrap()
}

#[tokio::test]
async fn controller_counts_confirmed_removals_not_already_absent_candidates() {
    for connected in [false, true] {
        let source_directory = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("absent"), b"old").unwrap();
        std::fs::write(directory.path().join("removed"), b"old").unwrap();
        let source = SourceRoot::open(source_directory.path().to_path_buf())
            .await
            .unwrap();
        let scheduler = Scheduler::new(Default::default()).unwrap();
        let arrive = || {
            std::fs::remove_file(directory.path().join("absent")).unwrap();
        };
        let summary = if connected {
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
            let entries = remote.scan(ScanRequest::default()).await.unwrap();
            let plan = deletion_plan(&source, entries, namespace.as_ref()).await;
            arrive();
            let summary = execute(
                SyncExecutor::new(
                    crate::endpoint::execution::EndpointPair::Push {
                        source,
                        destination: remote,
                    },
                    scheduler,
                ),
                plan,
            )
            .await;
            drop(client);
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            summary
        } else {
            let (endpoint, namespace) = LocalEndpoint::new(directory.path().to_path_buf())
                .with_namespace_qualification()
                .await
                .unwrap();
            let entries = crate::endpoint::local_entry_scan::local_entry_stream(
                directory.path().to_path_buf(),
                ScanRequest::default(),
            );
            let plan = deletion_plan(&source, entries, namespace.as_ref()).await;
            arrive();
            execute(
                SyncExecutor::new(
                    crate::endpoint::execution::EndpointPair::Local {
                        source,
                        destination: (endpoint).into(),
                    },
                    scheduler,
                ),
                plan,
            )
            .await
        };
        assert!(!directory.path().join("removed").exists());
        assert!(!directory.path().join("absent").exists());
        assert_eq!(summary.delete_candidates, 2);
        assert_eq!(summary.deleted_entries, 1, "connected={connected}");
    }
}

async fn reject_arrival<E: SyncPlanExecutor + 'static>(executor: E, plan: SyncPlan) {
    let controller = SyncController::new(executor, NonZeroUsize::new(1).unwrap());
    let error = controller.execute(plan).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unexpected nonempty destination directory: a-late"),
        "{error:?}"
    );
    assert!(controller.close().await.unwrap().is_none());
}

#[tokio::test]
async fn unexpected_nonempty_directory_fails_after_partial_deletion_and_retains_source() {
    for connected in [false, true] {
        let source_directory = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(source_directory.path().join("copy"), b"new bytes").unwrap();
        std::fs::create_dir(directory.path().join("a-late")).unwrap();
        std::fs::write(directory.path().join("z-removed"), b"old").unwrap();
        let source = SourceRoot::open(source_directory.path().to_path_buf())
            .await
            .unwrap();
        let scheduler = Scheduler::new(Default::default()).unwrap();
        let arrive =
            || std::fs::write(directory.path().join("a-late/arrival"), b"arrival").unwrap();
        if connected {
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
            let entries = remote.scan(ScanRequest::default()).await.unwrap();
            let plan = deletion_plan(&source, entries, namespace.as_ref()).await;
            arrive();
            reject_arrival(
                SyncExecutor::new(
                    crate::endpoint::execution::EndpointPair::Push {
                        source,
                        destination: remote,
                    },
                    scheduler,
                )
                .with_remove_source_files(true)
                .unwrap(),
                plan,
            )
            .await;
            drop(client);
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        } else {
            let (endpoint, namespace) = LocalEndpoint::new(directory.path().to_path_buf())
                .with_namespace_qualification()
                .await
                .unwrap();
            let entries = crate::endpoint::local_entry_scan::local_entry_stream(
                directory.path().to_path_buf(),
                ScanRequest::default(),
            );
            let plan = deletion_plan(&source, entries, namespace.as_ref()).await;
            arrive();
            reject_arrival(
                SyncExecutor::new(
                    crate::endpoint::execution::EndpointPair::Local {
                        source,
                        destination: (endpoint).into(),
                    },
                    scheduler,
                )
                .with_remove_source_files(true)
                .unwrap(),
                plan,
            )
            .await;
        }
        assert!(!directory.path().join("z-removed").exists());
        assert_eq!(
            std::fs::read(directory.path().join("a-late/arrival")).unwrap(),
            b"arrival"
        );
        assert_eq!(
            std::fs::read(directory.path().join("copy")).unwrap(),
            b"new bytes"
        );
        assert_eq!(
            std::fs::read(source_directory.path().join("copy")).unwrap(),
            b"new bytes"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}
