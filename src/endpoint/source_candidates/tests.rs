use super::*;
use crate::endpoint::connected::ConnectedSource;
use crate::endpoint::source_root::SourceRoot;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use futures::TryStreamExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::Duration;

fn observation(path: &std::path::Path) -> (u64, u64, u32, u64, u64, i64, i64, i64, i64) {
    let stat = std::fs::metadata(path).unwrap();
    (
        stat.dev(),
        stat.ino(),
        stat.mode(),
        stat.nlink(),
        stat.len(),
        stat.mtime(),
        stat.mtime_nsec(),
        stat.ctime(),
        stat.ctime_nsec(),
    )
}

#[tokio::test]
async fn finished_candidate_probes_release_max_one_stream_and_never_require_source_data() {
    for connected in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("a");
        let b = fixture.path().join("b");
        std::fs::write(&a, b"unreadable SOURCE").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            std::fs::File::open(&a).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let before = [observation(&a), observation(&b)];
        let root = SourceRoot::open(fixture.path().into()).await.unwrap();
        let native_entries = root
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let session = if connected {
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
                crate::remote::operand::SessionQuery::Source {
                    path: fixture.path(),
                    contents: true,
                    intent: Default::default(),
                },
                config,
            )
            .await
            .unwrap();
            let remote = client.request_handle();
            Some((client, remote, server))
        } else {
            None
        };
        let (source, entries) = match &session {
            Some((_, remote, _)) => (
                Source::Connected(ConnectedSource { remote }),
                remote
                    .scan(Default::default())
                    .await
                    .unwrap()
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap(),
            ),
            None => (Source::Native(&root), native_entries),
        };
        assert_eq!(entries.len(), 2);
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..2 {
                let mut probe = source.candidate_probe(&entries[0]).await.unwrap();
                for entry in &entries {
                    probe = probe.declare(entry).await.unwrap();
                }
                probe.finish().await.unwrap();
                // A second request cannot progress with maxstreams=1 if the
                // candidate probe retained either an inbox or a SOURCE lease.
                let metadata = source
                    .capture_metadata(&entries[0], Default::default())
                    .await
                    .unwrap();
                assert_eq!(metadata.metadata.mode & 0o7777, 0);
                assert_eq!(metadata.metadata.size, b"unreadable SOURCE".len() as u64);
            }
        })
        .await
        .unwrap();
        if let Some((client, remote, server)) = session {
            drop(remote);
            drop(client);
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        assert_eq!([observation(&a), observation(&b)], before);
        assert_eq!(
            std::fs::File::open(&a).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
