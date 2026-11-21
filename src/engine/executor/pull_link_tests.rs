use super::*;
use crate::engine::domain::{EntryKind, Timestamp};
use std::path::Path;

#[cfg(unix)]
#[tokio::test]
async fn pull_symlink_executor_uses_rooted_empty_directory_exchange() {
    use crate::engine::domain::SyncOp;
    use crate::engine::planner::ExecutionPolicy;
    use crate::engine::scheduler::ResourceBudget;
    use crate::remote::router::RouterConfig;
    use crate::remote::runtime::ClientRemoteSession;
    use futures::TryStreamExt;
    use std::os::unix::fs::MetadataExt;

    let source_root = tempfile::TempDir::new().unwrap();
    let dest_root = tempfile::TempDir::new().unwrap();
    let dest = dest_root.path().join("link");
    std::fs::create_dir(&dest).unwrap();
    let mut destination =
        Entry::directory(RelativePath::new("link").unwrap(), Timestamp::UNIX_EPOCH);
    destination.identity = crate::endpoint::local_identity::metadata_identity(
        &std::fs::symlink_metadata(&dest).unwrap(),
        EntryKind::Directory,
    );
    let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();
    let input = source_root.path().join("link");
    std::os::unix::fs::symlink("../target", &input).unwrap();
    let time = filetime::FileTime::from_unix_time(modified.seconds(), modified.nanoseconds());
    filetime::set_symlink_file_times(&input, time, time).unwrap();
    let source = crate::endpoint::source_root::SourceRoot::open(source_root.path().into())
        .await
        .unwrap()
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let work = WorkLocation::Connected
        .lower(
            SyncOp::Replace {
                source,
                destination,
            },
            ExecutionPolicy {
                preserve_times: true,
                ..ExecutionPolicy::default()
            },
            false,
        )
        .unwrap()
        .unwrap();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client_io);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        server_reader,
        server_writer,
        RouterConfig::default(),
    ));
    let client = ClientRemoteSession::connect(
        client_reader,
        client_writer,
        crate::remote::operand::SessionQuery::Source {
            path: source_root.path(),
            contents: true,
            intent: Default::default(),
        },
        RouterConfig::default(),
    )
    .await
    .unwrap();
    client
        .scan(Default::default())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Pull {
            source: client.request_handle(),
            destination: (dest_root.path().to_path_buf()).into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    );
    executor.execute(work).await.unwrap();
    assert_eq!(std::fs::read_link(&dest).unwrap(), Path::new("../target"));
    let metadata = std::fs::symlink_metadata(&dest).unwrap();
    assert_eq!(metadata.mtime(), modified.seconds());
    assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
    assert_eq!(std::fs::read_dir(dest_root.path()).unwrap().count(), 1);
    drop(executor);
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
