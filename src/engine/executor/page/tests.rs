use super::*;
use crate::engine::controller::{preflight_sync, SyncController};
use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
use crate::remote::runtime::ClientRemoteSession;
use std::num::NonZeroUsize;
use std::time::Duration;

#[tokio::test]
async fn fetch_page_drains_a_short_tail_and_preserves_a_late_arrival() {
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    for race in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        for n in 0..35 {
            std::fs::write(source.path().join(format!("f{n:02}")), vec![n; 16384]).unwrap();
        }
        // A response is much larger than this pipe. Neither a short final page
        // nor a blocked writer may require another request to make progress.
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            reader,
            writer,
            Default::default(),
        ));
        let (reader, writer) = tokio::io::split(client);
        let mut client = ClientRemoteSession::connect(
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
        let mut executor = SyncExecutor::new(
            EndpointPair::Pull {
                source: client.request_handle(),
                destination: destination.path().to_owned().into(),
            },
            Scheduler::new(Default::default()).unwrap(),
        )
        .with_fetch_pages();
        let request = ScanRequest {
            metadata: EntryMetadataRequest {
                identity: true,
                unix_mode: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let (namespace, old) = executor.destination_entries(request).await.unwrap();
        let entries = client.request_handle().scan(request).await.unwrap();
        let plan = preflight_sync(
            entries,
            old,
            Default::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
            |_| false,
        )
        .await
        .unwrap();
        let late = destination.path().join("f33");
        if race {
            std::fs::write(&late, b"late").unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            SyncController::new(executor, NonZeroUsize::MIN).execute(plan),
        )
        .await
        .unwrap();
        if race {
            assert!(result.is_err());
            assert_eq!(std::fs::read(&late).unwrap(), b"late");
            assert!(!destination.path().join("f34").exists());
            let _ = client.shutdown().await;
        } else {
            let summary = result.unwrap();
            assert_eq!(summary.files_transferred, 35);
            assert_eq!(summary.literal_bytes, 35 * 16384);
            client.finish().await.unwrap();
        }
        drop(client);
        let joined = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        if !race {
            joined.unwrap();
        }
        assert_eq!(
            std::fs::read_dir(destination.path()).unwrap().count(),
            if race { 34 } else { 35 }
        );
        for n in 0..if race { 33 } else { 35 } {
            assert_eq!(
                std::fs::read(destination.path().join(format!("f{n:02}"))).unwrap(),
                vec![n; 16384]
            );
        }
    }
}
