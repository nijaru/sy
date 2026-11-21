use super::*;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::domain::RelativePath;
use crate::error::SyncError;
use crate::rooted_fs::RootedFs;
use futures::TryStreamExt;
use tokio::io::AsyncReadExt;

async fn fixture() -> (tempfile::TempDir, RootedFs, SourceReader) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("file"), vec![b'a'; CHUNK_BYTES * 2]).unwrap();
    let source = SourceRoot::open(directory.path().to_path_buf())
        .await
        .unwrap();
    source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let rooted = source.rooted();
    let path = RelativePath::new("file").unwrap();
    let file = rooted.open_observed_regular_blocking(&path).unwrap();
    let input = NativeSource::new(file, Some(rooted.clone()), path).unwrap();
    let reader = SourceReader::new(input);
    (directory, rooted, reader)
}

#[tokio::test]
async fn admission_is_lazy_and_real_eof_releases_the_window() {
    let (directory, _rooted, mut reader) = fixture().await;
    let opening = crate::endpoint::local_identity::metadata_identity(
        &std::fs::metadata(directory.path().join("file")).unwrap(),
        crate::engine::domain::EntryKind::File,
    )
    .unwrap();
    assert_eq!(reader.read(&mut []).await.unwrap(), 0);
    // A zero-sized caller read is neither an IO window nor successful EOF.
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, vec![b'a'; CHUNK_BYTES * 2]);
    // After verified real EOF there is no new SOURCE I/O to admit or rebase.
    std::fs::hard_link(
        directory.path().join("file"),
        directory.path().join("alias"),
    )
    .unwrap();
    std::fs::remove_file(directory.path().join("alias")).unwrap();
    assert_eq!(reader.read(&mut [0]).await.unwrap(), 0);
    let closed = reader.into_closed().unwrap();
    assert_eq!(closed.version, Some(*opening.as_bytes()));
    assert_ne!(
        closed.version,
        crate::endpoint::local_identity::metadata_identity(
            &std::fs::metadata(directory.path().join("file")).unwrap(),
            crate::engine::domain::EntryKind::File,
        )
        .map(|identity| *identity.as_bytes()),
        "completion is the closed input, not a later name lookup"
    );
}

#[tokio::test]
async fn empty_or_partial_caller_reads_cannot_supply_completion() {
    for partial in [false, true] {
        let (_directory, _rooted, mut reader) = fixture().await;
        if partial {
            reader.read_exact(&mut [0; 7]).await.unwrap();
        } else {
            assert_eq!(reader.read(&mut []).await.unwrap(), 0);
        }
        assert!(reader.into_closed().is_err());
    }
}

#[tokio::test]
async fn lazy_first_read_does_not_adopt_foreign_link_bookkeeping() {
    let (directory, _rooted, mut reader) = fixture().await;
    assert_eq!(reader.read(&mut []).await.unwrap(), 0);
    std::fs::hard_link(
        directory.path().join("file"),
        directory.path().join("alias"),
    )
    .unwrap();
    let error = reader.read_to_end(&mut Vec::new()).await.unwrap_err();
    assert!(matches!(
        error.get_ref().and_then(|e| e.downcast_ref::<SyncError>()),
        Some(SyncError::SourceChanged { .. })
    ));
}

#[tokio::test]
async fn strict_baseline_survives_between_chunks_for_bytes_and_preservation() {
    for metadata_edit in [false, true] {
        let (directory, _rooted, mut reader) = fixture().await;
        let mut prefix = [0; 7];
        reader.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"aaaaaaa");
        let path = directory.path().join("file");
        if metadata_edit {
            xattr::set(&path, "user.sy-window", b"foreign").unwrap();
        } else {
            let mtime =
                filetime::FileTime::from_last_modification_time(&std::fs::metadata(&path).unwrap());
            std::fs::write(&path, vec![b'b'; CHUNK_BYTES * 2]).unwrap();
            filetime::set_file_mtime(&path, mtime).unwrap();
        }
        let error = reader.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(matches!(
            error.get_ref().and_then(|e| e.downcast_ref::<SyncError>()),
            Some(SyncError::SourceChanged { .. })
        ));
    }
}

#[test]
fn chunked_reads_and_private_writes_progress_with_one_blocking_worker() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_directory, _rooted, mut reader) = fixture().await;
        let destination = tempfile::tempfile().unwrap();
        let mut destination = tokio::fs::File::from_std(destination);
        let copied = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::io::copy(&mut reader, &mut destination),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(copied, (CHUNK_BYTES * 2) as u64);
    });
}

#[tokio::test]
async fn cancellation_keeps_the_running_chunk_and_its_observation_owned() {
    let (directory, _rooted, mut reader) = fixture().await;
    let chunk = reader.ready.take().unwrap();
    let (entered, entering) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let (done, finished) = tokio::sync::oneshot::channel();
    reader.reading = Some(tokio::task::spawn_blocking(move || {
        let result = chunk
            .input
            .unwrap()
            .read(|_| {
                entered.send(()).unwrap();
                released
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(())
            })
            .map(|(input, ())| Chunk {
                input: Some(input),
                bytes: Vec::new(),
                closed: None,
            })
            .map_err(io::Error::other);
        done.send(result.is_err()).unwrap();
        result
    }));
    entering.await.unwrap();
    drop(reader);
    let path = directory.path().join("file");
    let mtime = filetime::FileTime::from_last_modification_time(&std::fs::metadata(&path).unwrap());
    std::fs::write(&path, vec![b'b'; CHUNK_BYTES * 2]).unwrap();
    filetime::set_file_mtime(&path, mtime).unwrap();
    release.send(()).unwrap();
    assert!(finished.await.unwrap());
}
