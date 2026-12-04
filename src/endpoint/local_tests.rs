use super::*;
use tempfile::TempDir;

#[test]
fn source_error_mapping_preserves_native_io_kind_and_destination_role() {
    use sy::rooted_fs::RootedFsError;
    let error = map_source_rooted_fs_error(RootedFsError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "SOURCE read denied",
    )));
    assert!(matches!(error, SyncError::Io(error)
        if error.kind() == std::io::ErrorKind::PermissionDenied));
    let path = PathBuf::from("root");
    assert!(
        matches!(map_source_rooted_fs_error(RootedFsError::RootChanged(path.clone())),
        SyncError::Io(error) if matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<RootedFsError>()),
            Some(RootedFsError::RootChanged(changed)) if changed == &path))
    );
    assert!(
        matches!(map_rooted_fs_error(RootedFsError::RootChanged(path.clone())),
        SyncError::DestinationChanged { path: changed } if changed == path)
    );
}

#[test]
fn staging_identity_changes_are_not_mapped_to_destination_conflicts() {
    use sy::rooted_fs::RootedFsError;
    let path = PathBuf::from("file");
    let error = map_rooted_fs_error(RootedFsError::StagingEntryChanged(path.clone()));
    assert!(matches!(error, SyncError::Io(error)
        if matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<RootedFsError>()),
            Some(RootedFsError::StagingEntryChanged(changed)) if changed == &path)));
}

#[tokio::test]
async fn absent_staged_timestamp_does_not_replace_native_observation() {
    let root = tempfile::tempdir().unwrap();
    let endpoint = LocalEndpoint::new(root.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"private bytes").await.unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(123);
    writer
        .prepare_metadata(
            &crate::endpoint::io::StagedMetadata {
                modified: Some(old),
                unix_mode: Some(0o600),
            },
            &crate::endpoint::io::Preservation::default(),
        )
        .await
        .unwrap();
    let metadata = crate::endpoint::io::StagedMetadata {
        modified: None,
        unix_mode: Some(0o640),
    };
    crate::endpoint::io::prepare_staged_file(
        writer,
        &metadata,
        &crate::endpoint::io::Preservation::default(),
        None,
        None,
    )
    .await
    .unwrap()
    .into_prepared()
    .unwrap()
    .publish()
    .await
    .unwrap();
    let observed = std::fs::metadata(root.path().join("file")).unwrap();
    assert_eq!(observed.modified().unwrap(), old);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(observed.permissions().mode() & 0o7777, 0o640);
    }
}

fn make_meta() -> FileMetadata {
    FileMetadata {
        size: 7,
        modified: SystemTime::now(),
        is_dir: false,
        is_symlink: false,
        #[cfg(unix)]
        mode: 0o644,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn reflink_clone_uses_held_files_or_leaves_staging_empty() {
    const BUFFER: usize = 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let source_path = dir.path().join("source");
    let basis_path = dir.path().join("basis");
    let staged_path = dir.path().join("staged");
    let mut source = vec![b'a'; BUFFER + 1];
    source[BUFFER] = b'b';
    let basis = vec![b'a'; source.len()];
    fs::write(&source_path, &source).unwrap();
    fs::write(&basis_path, &basis).unwrap();
    fs::write(&staged_path, b"stale staging bytes").unwrap();

    let source_file = fs::File::open(source_path).unwrap();
    let mut basis_file = fs::File::open(basis_path).unwrap();
    let mut staged_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&staged_path)
        .unwrap();
    let result = reflink_patch_native_files_blocking(
        &source_file,
        &mut basis_file,
        &mut staged_file,
        source.len() as u64,
    )
    .unwrap();
    drop(staged_file);

    match result {
        Some(bytes_written) => {
            assert_eq!(bytes_written, 1);
            assert_eq!(fs::read(staged_path).unwrap(), source);
        }
        None => assert_eq!(fs::metadata(staged_path).unwrap().len(), 0),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn held_reflink_patch_matches_source_across_changed_and_equal_blocks() {
    const BUFFER: usize = 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let source_path = dir.path().join("source");
    let basis_path = dir.path().join("basis");
    let staged_path = dir.path().join("staged");
    let mut source = vec![b'a'; 2 * BUFFER + 11];
    source[7] = b'b';
    source[2 * BUFFER + 10] = b'c';
    let basis = vec![b'a'; source.len()];
    fs::write(&source_path, &source).unwrap();
    fs::write(&basis_path, &basis).unwrap();
    fs::write(&staged_path, &basis).unwrap();

    let source_file = fs::File::open(source_path).unwrap();
    let mut basis_file = fs::File::open(basis_path).unwrap();
    let mut staged_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&staged_path)
        .unwrap();
    let bytes_written = patch_native_reflink_ranges_blocking(
        &source_file,
        &mut basis_file,
        &mut staged_file,
        source.len() as u64,
    )
    .unwrap();
    drop(staged_file);

    assert_eq!(bytes_written, (BUFFER + 11) as u64);
    assert_eq!(fs::read(staged_path).unwrap(), source);
}

#[test]
fn rooted_io_error_keeps_its_kind_when_mapped() {
    let operation = sy::rooted_fs::RootedFsError::Io(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "source changed during sparse copy",
    ));
    let SyncError::Io(error) = map_rooted_fs_error(operation) else {
        panic!("rooted I/O error was mapped to the wrong error kind");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[cfg(unix)]
#[tokio::test]
async fn native_source_open_is_rooted_and_does_not_create_roots() {
    let dir = TempDir::new().unwrap();
    let missing_root = dir.path().join("missing");
    let missing_endpoint = LocalEndpoint::new(missing_root.clone());
    assert!(missing_endpoint
        .open_native_file(Path::new("file"))
        .await
        .is_err());
    assert!(!missing_root.exists());

    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let outside = dir.path().join("outside");
    fs::write(&outside, b"outside").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let outside_dir = dir.path().join("outside-dir");
    fs::create_dir(&outside_dir).unwrap();
    fs::write(outside_dir.join("file"), b"outside").unwrap();
    std::os::unix::fs::symlink(&outside_dir, root.join("ancestor")).unwrap();
    let endpoint = LocalEndpoint::new(root);
    for path in ["link", "ancestor/file"] {
        assert!(endpoint.open_native_file(Path::new(path)).await.is_err());
    }
}

#[tokio::test]
async fn staged_write_creates_missing_root_and_parent_directories_confined() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("new-root");
    let endpoint = LocalEndpoint::new(root.clone());
    let mut writer = endpoint
        .begin_write(Path::new("nested/dir/file"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    writer.commit().await.unwrap().finalize(None).await.unwrap();

    assert_eq!(fs::read(root.join("nested/dir/file")).unwrap(), b"content");
}

#[test]
fn cancelling_root_bound_queued_commit_preserves_destination_and_session() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"old").unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let session =
            std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
        rooted.bind_session_mutations(session, false);
        let rooted = std::sync::Arc::new(rooted);
        let relative = sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap();
        let mut writer = LocalStagedWriter::new(
            std::sync::Arc::clone(&rooted),
            relative,
            ExpectedDestination::SnapshotAtOpen,
            dir.path().join("file"),
        )
        .await
        .unwrap();
        writer.write(b"new").await.unwrap();
        let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
        writer.commit_queued = Some(queued_tx);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        let commit = tokio::spawn(async move { Box::new(writer).commit().await });
        queued_rx.await.unwrap();
        commit.abort();
        assert!(commit.await.unwrap_err().is_cancelled());
        release_tx.send(()).unwrap();
        blocker.await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if fs::read_dir(dir.path()).unwrap().count() == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");

        // Cancellation belongs to this writer, not the shared session.
        let mut independent = LocalStagedWriter::new(
            rooted,
            sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
            ExpectedDestination::Absent,
            dir.path().join("independent"),
        )
        .await
        .unwrap();
        independent.write(b"independent").await.unwrap();
        Box::new(independent)
            .commit()
            .await
            .unwrap()
            .finalize(None)
            .await
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("independent")).unwrap(),
            b"independent"
        );
    });
}

#[cfg(unix)]
#[tokio::test]
async fn qualification_keeps_acquired_pending_owner_without_readopting_root() {
    for replace in [false, true] {
        let fixture = TempDir::new().unwrap();
        let destination = fixture.path().join("missing/root");
        let endpoint = LocalEndpoint::new(destination.clone());
        assert!(matches!(
            endpoint.destination_authority().await.unwrap(),
            sy::rooted_fs::operand::DestinationRoot::Pending(_)
        ));
        endpoint.rooted_fs(true).await.unwrap();
        fs::write(destination.join("file"), b"acquired").unwrap();
        if replace {
            fs::rename(&destination, fixture.path().join("held")).unwrap();
            fs::create_dir(&destination).unwrap();
            fs::write(destination.join("foreign"), b"foreign").unwrap();
        }
        let (endpoint, namespace) = endpoint.with_namespace_qualification().await.unwrap();
        assert!(matches!(
            endpoint.destination_authority().await.unwrap(),
            sy::rooted_fs::operand::DestinationRoot::Present(_)
        ));
        // Qualification binds the held directory; operator-path continuity
        // is checked by native operations and completion, not this builder.
        if replace {
            assert!(matches!(
                endpoint.validate_completion().await,
                Err(sy::rooted_fs::RootedFsError::RootChanged(path)) if path == destination
            ));
            assert_eq!(fs::read(destination.join("foreign")).unwrap(), b"foreign");
            assert_eq!(
                fs::read(fixture.path().join("held/file")).unwrap(),
                b"acquired"
            );
        } else {
            namespace
                .qualify(sy::engine::namespace::NamespaceParent::Root)
                .await
                .unwrap();
            namespace.seal().await.unwrap();
            endpoint.validate_completion().await.unwrap();
            assert_eq!(fs::read(destination.join("file")).unwrap(), b"acquired");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pending_acquisition_keeps_original_ancestor_and_admission() {
    for replace_ancestor in [false, true] {
        let dir = TempDir::new().unwrap();
        let ancestor = dir.path().join("ancestor");
        fs::create_dir(&ancestor).unwrap();
        let endpoint = LocalEndpoint::new(ancestor.join("missing/root"));
        assert!(
            matches!(endpoint.rooted_fs(false).await, Err(sy::rooted_fs::RootedFsError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
        );
        if replace_ancestor {
            fs::rename(&ancestor, dir.path().join("held")).unwrap();
            fs::create_dir(&ancestor).unwrap();
        } else {
            // Explicit rebinding must cover the captured pending ancestor
            // as well as an already acquired root and staged writer.
            let admission =
                std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
            let endpoint = endpoint.with_publication_admission(std::sync::Arc::clone(&admission));
            admission.close();
            assert!(endpoint.rooted_fs(true).await.is_err());
            assert!(!ancestor.join("missing").exists());
            continue;
        }
        assert!(endpoint.rooted_fs(true).await.is_err());
        assert!(!ancestor.join("missing").exists());
        assert!(!dir.path().join("held/missing").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_and_router_cutoffs_cover_acquired_endpoint_effects() {
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
    for supplied in [false, true] {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        // Rebinding must reach an ALREADY acquired root, not just writers
        // or roots opened by a later get_or_init.
        endpoint.rooted_fs(false).await.unwrap();
        let (io, _peer) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(io);
        let mut router =
            FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                .unwrap();
        let endpoint = if supplied {
            endpoint.with_publication_admission(router.sender().publication_admission())
        } else {
            endpoint
        };
        let admission = endpoint.publication_admission();
        let inherited = LocalEndpoint::new(dir.path().to_path_buf())
            .with_rooted_authority(endpoint.acquired_rooted_fs().unwrap().clone());
        assert!(std::sync::Arc::ptr_eq(
            &inherited.publication_admission(),
            &admission
        ));
        admission.close();
        assert!(endpoint.create_dir_all(Path::new("newdir")).await.is_err());
        assert!(endpoint
            .replace_symlink(
                Path::new("target"),
                Path::new("link"),
                ExpectedDestination::Absent,
                None
            )
            .await
            .is_err());
        assert!(endpoint
            .create_hardlink(Path::new("file"), Path::new("alias"))
            .await
            .is_err());
        assert!(endpoint.remove(Path::new("file"), false).await.is_err());
        assert!(endpoint
            .write_xattrs(
                Path::new("file"),
                &[(OsString::from("user.sy-lifecycle"), b"new".to_vec())]
            )
            .await
            .is_err());
        let mut staged = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        staged.write(b"new").await.unwrap();
        assert!(staged.commit().await.is_err());
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(!endpoint
            .read_xattrs(Path::new("file"))
            .await
            .unwrap()
            .iter()
            .any(|(name, _)| name == "user.sy-lifecycle"));
        router.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn binding_endpoint_admission_never_upgrades_readonly_source() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"source").unwrap();
    let source = crate::endpoint::source_root::SourceRoot::open(dir.path().to_path_buf())
        .await
        .unwrap();
    // SOURCE reads require the original catalogue record, not a fresh
    // observation after binding/cutoff.
    use futures::TryStreamExt;
    let _: Vec<_> = source
        .entries(Default::default())
        .try_collect()
        .await
        .unwrap();
    let admission =
        std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
    let endpoint = source
        .endpoint()
        .with_publication_admission(std::sync::Arc::clone(&admission));
    assert!(endpoint.create_dir_all(Path::new("foreign")).await.is_err());
    admission.close();
    assert_eq!(endpoint.metadata(Path::new("file")).await.unwrap().size, 6);
    assert!(endpoint.remove(Path::new("file"), false).await.is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn session_closure_prevents_local_staged_writer_publication() {
    use crate::remote::router::{FrameRouter, RouterConfig, RouterError, RouterRole};
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"old").unwrap();
    let (router_io, _peer) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(router_io);
    let mut router =
        FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default()).unwrap();
    let sender = router.sender();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf())
        .with_publication_admission(sender.publication_admission());
    let mut staged = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    staged.write(b"new").await.unwrap();
    sender.fail(std::sync::Arc::new(RouterError::WriterClosed));
    sender.closed().await;
    let result = staged.commit().await;
    router.shutdown().await.unwrap();
    assert!(matches!(result, Err(SyncError::Io(error))
        if matches!(error.get_ref().and_then(|e| e.downcast_ref()),
            Some(sy::rooted_fs::RootedFsError::CommitCancelled))));
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_admitted_commit_does_not_block_or_revoke_native_work() {
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
    rooted.bind_session_mutations(
        std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
        false,
    );
    let rooted = std::sync::Arc::new(rooted);
    let mut writer = LocalStagedWriter::new(
        std::sync::Arc::clone(&rooted),
        sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
        ExpectedDestination::SnapshotAtOpen,
        dir.path().join("file"),
    )
    .await
    .unwrap();
    writer.write(b"new").await.unwrap();
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    writer
        .staged
        .as_mut()
        .unwrap()
        .pause_publication(PublicationPause {
            point: PublicationPausePoint::AfterAdmission,
            reached: reached_tx,
            resume: resume_rx,
        });
    let mut commit = tokio::spawn(async move { Box::new(writer).commit().await });
    let paused = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    commit.abort();
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), &mut commit).await;
    let still_private = fs::read(dir.path().join("file")).unwrap() == b"old";
    // Cancellation must finish before releasing the admitted native commit.
    let _ = resume_tx.send(());
    if cancelled.is_err() {
        let _ = commit.await;
    }
    let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if fs::read_dir(dir.path()).unwrap().count() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(matches!(paused, Ok(Ok(()))));
    assert!(matches!(cancelled, Ok(Err(error)) if error.is_cancelled()));
    assert!(still_private);
    assert!(completed.is_ok());
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"new");

    let mut independent = LocalStagedWriter::new(
        rooted,
        sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
        ExpectedDestination::Absent,
        dir.path().join("independent"),
    )
    .await
    .unwrap();
    independent.write(b"independent").await.unwrap();
    Box::new(independent)
        .commit()
        .await
        .unwrap()
        .finalize(None)
        .await
        .unwrap();
    assert_eq!(
        fs::read(dir.path().join("independent")).unwrap(),
        b"independent"
    );
}

#[tokio::test]
async fn rooted_local_writer_refuses_root_replacement_during_transaction() {
    let parent = TempDir::new().unwrap();
    let root = parent.path().join("root");
    let moved = parent.path().join("moved-root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(root.clone());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    writer.write(b"new").await.unwrap();

    fs::rename(&root, &moved).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(matches!(
        writer.commit().await,
        Err(SyncError::DestinationChanged { .. })
    ));
    assert_eq!(fs::read(moved.join("file")).unwrap(), b"old");
    assert!(!root.join("file").exists());
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
    assert!(matches!(
        endpoint
            .begin_write(Path::new("another"), ExpectedDestination::Absent)
            .await,
        Err(SyncError::DestinationChanged { .. })
    ));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn pending_publication_retains_original_inode_observation() {
    for race in [0, 1, 2] {
        let dir = TempDir::new().unwrap();
        let retained = TempDir::new().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"published").await.unwrap();
        let pending = writer.commit().await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"published");

        if race == 2 {
            fs::rename(dir.path(), retained.path().join("held")).unwrap();
            fs::create_dir(dir.path()).unwrap();
            fs::write(&path, b"foreign").unwrap();
        } else if race == 1 {
            fs::rename(&path, dir.path().join("owned")).unwrap();
            fs::write(&path, b"foreign").unwrap();
        } else {
            // Same original inode, but no longer the publication's exact
            // observation. Retaining an FD must not adopt this new state.
            xattr::set(&path, "user.sy-foreign", b"changed").unwrap();
        }
        let result = pending.finalize(None).await;
        if race == 2 {
            assert!(matches!(
                result,
                Err(SyncError::CommittedRootChanged { .. })
            ));
            assert_eq!(fs::read(&path).unwrap(), b"foreign");
            assert_eq!(
                fs::read(retained.path().join("held/file")).unwrap(),
                b"published"
            );
        } else {
            assert!(matches!(
                result,
                Err(SyncError::CommittedFinalizationFailed { .. })
            ));
        }
        if race == 1 {
            assert_eq!(fs::read(&path).unwrap(), b"foreign");
            assert_eq!(fs::read(dir.path().join("owned")).unwrap(), b"published");
        } else if race == 0 {
            assert_eq!(fs::read(&path).unwrap(), b"published");
            assert_eq!(
                xattr::get(&path, "user.sy-foreign").unwrap(),
                Some(b"changed".to_vec())
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn cancelling_pending_flags_respects_native_admission() {
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use std::os::macos::fs::MetadataExt;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for (session_bound, point, expected_flags) in [
            (false, PublicationPausePoint::BeforeAdmission, 0),
            (
                false,
                PublicationPausePoint::AfterAdmission,
                libc::UF_NODUMP,
            ),
            (true, PublicationPausePoint::BeforeAdmission, 0),
            (true, PublicationPausePoint::AfterAdmission, libc::UF_NODUMP),
        ] {
            let dir = TempDir::new().unwrap();
            let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
            let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
            if session_bound {
                rooted.bind_session_mutations(
                    std::sync::Arc::new(
                        crate::endpoint::publication::PublicationAdmission::default(),
                    ),
                    false,
                );
            }
            let rooted = std::sync::Arc::new(rooted);
            let mut writer = LocalStagedWriter::new(
                std::sync::Arc::clone(&rooted),
                sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
                ExpectedDestination::Absent,
                dir.path().join("file"),
            )
            .await
            .unwrap();
            writer.write(b"published").await.unwrap();
            let pending = Box::new(writer).commit().await.unwrap();
            let (reached, paused) = tokio::sync::oneshot::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            rooted.pause_mutation_at(
                0,
                PublicationPause {
                    point,
                    reached,
                    resume: wait,
                },
            );
            let mut completion =
                tokio::spawn(async move { pending.finalize(Some(libc::UF_NODUMP)).await });
            let reached = tokio::time::timeout(std::time::Duration::from_secs(5), paused).await;
            completion.abort();
            // The awaiting future must cancel while native work is paused,
            // without waiting for the syscall or claiming its revocation.
            let cancelled =
                tokio::time::timeout(std::time::Duration::from_secs(5), &mut completion).await;
            let _ = resume.send(());
            if cancelled.is_err() {
                let _ = completion.await;
            }
            // The sole blocking worker finishes finalization before this
            // queued barrier, including work whose awaiting future vanished.
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            assert!(matches!(reached, Ok(Ok(()))));
            assert!(matches!(cancelled, Ok(Err(error)) if error.is_cancelled()));
            assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"published");
            assert_eq!(
                fs::metadata(dir.path().join("file")).unwrap().st_flags(),
                expected_flags
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

            let mut independent = LocalStagedWriter::new(
                rooted,
                sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
                ExpectedDestination::Absent,
                dir.path().join("independent"),
            )
            .await
            .unwrap();
            independent.write(b"independent").await.unwrap();
            Box::new(independent)
                .commit()
                .await
                .unwrap()
                .finalize(Some(libc::UF_NODUMP))
                .await
                .unwrap();
            assert_eq!(
                fs::read(dir.path().join("independent")).unwrap(),
                b"independent"
            );
            assert_eq!(
                fs::metadata(dir.path().join("independent"))
                    .unwrap()
                    .st_flags(),
                libc::UF_NODUMP
            );
        }
    });
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn closed_session_refuses_pending_flags_without_rollback() {
    use std::os::macos::fs::MetadataExt;

    let dir = TempDir::new().unwrap();
    let admission =
        std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
    rooted.bind_session_mutations(std::sync::Arc::clone(&admission), false);
    let mut writer = LocalStagedWriter::new(
        std::sync::Arc::new(rooted),
        sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
        ExpectedDestination::Absent,
        dir.path().join("file"),
    )
    .await
    .unwrap();
    writer.write(b"published").await.unwrap();
    let pending = Box::new(writer).commit().await.unwrap();
    admission.close();

    assert!(matches!(
        pending.finalize(Some(libc::UF_NODUMP)).await,
        Err(SyncError::CommittedFinalizationFailed { .. })
    ));
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"published");
    assert_eq!(fs::metadata(dir.path().join("file")).unwrap().st_flags(), 0);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn finalization_rechecks_root_after_admitted_flags() {
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use std::os::macos::fs::MetadataExt;

    let parent = TempDir::new().unwrap();
    let root = parent.path().join("root");
    let moved = parent.path().join("moved");
    fs::create_dir(&root).unwrap();
    let endpoint = LocalEndpoint::new(root.clone());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    let rooted = endpoint.rooted_fs(false).await.unwrap();
    let (reached, paused) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    // Skip namespace admission; hold the subsequent native flag mutation.
    rooted.pause_mutation_at(
        1,
        PublicationPause {
            point: PublicationPausePoint::AfterAdmission,
            reached,
            resume: wait,
        },
    );
    let completion = tokio::spawn(async move {
        crate::endpoint::io::prepare_staged_file(
            writer,
            &crate::endpoint::io::StagedMetadata::from(&make_meta()),
            &crate::endpoint::io::Preservation::default(),
            Some(blake3::hash(b"content")),
            Some(libc::UF_NODUMP),
        )
        .await?
        .into_prepared()?
        .publish()
        .await
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), paused).await;
    fs::rename(&root, &moved).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"foreign").unwrap();
    let _ = resume.send(());
    let result = completion.await.unwrap();

    assert!(matches!(reached, Ok(Ok(()))));
    assert!(matches!(
        result,
        Err(SyncError::CommittedRootChanged { .. })
    ));
    // Admitted native work may finish on the original inode. The error is
    // a committed failure, not rollback or authority over the new root.
    assert_eq!(fs::read(moved.join("file")).unwrap(), b"content");
    assert_eq!(
        fs::metadata(moved.join("file")).unwrap().st_flags(),
        libc::UF_NODUMP
    );
    assert_eq!(fs::read(root.join("file")).unwrap(), b"foreign");
    assert_eq!(fs::metadata(root.join("file")).unwrap().st_flags(), 0);
}

#[tokio::test]
async fn staged_abort_preserves_destination() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    writer.write(b"new").await.unwrap();
    writer.abort().await.unwrap();
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
}

#[tokio::test]
async fn native_stage_needs_no_async_writer_and_streaming_can_follow_native_copy() {
    use crate::engine::domain::RelativePath;
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::write(&source, b"native").unwrap();
    let rooted = std::sync::Arc::new(
        sy::rooted_fs::RootedFs::open(root.path().into())
            .await
            .unwrap(),
    );
    let target = root.path().join("target");
    let mut writer = LocalStagedWriter::new(
        rooted,
        RelativePath::new("target").unwrap(),
        ExpectedDestination::Absent,
        target.clone(),
    )
    .await
    .unwrap();
    let input = super::super::io::NativeSource::new(
        std::fs::File::open(source).unwrap(),
        None,
        RelativePath::new("source").unwrap(),
    )
    .unwrap();
    let (input, bytes) = writer.copy_from_native_file(input).await.unwrap();
    assert_eq!(bytes, 6);
    input.finish().unwrap();
    assert!(writer.file.is_none());
    assert!(!target.exists());
    writer.write(b" and streamed").await.unwrap();
    assert!(writer.file.is_some());
    writer.prepare_publication().await.unwrap();
    Box::new(writer).commit_and_finalize(None).await.unwrap();
    assert_eq!(std::fs::read(target).unwrap(), b"native and streamed");
}

#[tokio::test]
async fn staged_hash_reads_uncommitted_bytes() {
    let dir = TempDir::new().unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    let hash = writer.staged_hash().await.unwrap().unwrap();
    assert_eq!(hash, blake3::hash(b"content"));
    writer.abort().await.unwrap();
    assert!(!dir.path().join("file").exists());
}

#[tokio::test]
async fn common_preparation_verifies_staging_without_publication() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("existing"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let metadata = make_meta();
    let preservation = crate::endpoint::io::Preservation::default();

    let mut writer = endpoint
        .begin_write(Path::new("existing"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    let mismatch = crate::endpoint::io::prepare_staged_file(
        writer,
        &crate::endpoint::io::StagedMetadata::from(&metadata),
        &preservation,
        Some(blake3::hash(b"different")),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        mismatch,
        crate::endpoint::io::PreparationOutcome::VerificationFailed { .. }
    ));
    assert_eq!(fs::read(dir.path().join("existing")).unwrap(), b"old");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let mut writer = endpoint
        .begin_write(Path::new("created"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    let verified = crate::endpoint::io::prepare_staged_file(
        writer,
        &crate::endpoint::io::StagedMetadata::from(&metadata),
        &preservation,
        Some(blake3::hash(b"content")),
        None,
    )
    .await
    .unwrap()
    .into_prepared()
    .unwrap();
    assert_eq!(
        verified.verification(),
        crate::endpoint::io::VerificationStatus::Verified
    );
    assert!(!dir.path().join("created").exists());
    verified.publish().await.unwrap();
    assert_eq!(fs::read(dir.path().join("created")).unwrap(), b"content");
}

#[cfg(unix)]
#[tokio::test]
async fn prepared_file_rejects_changed_staging_before_publication() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("source"), b"content").unwrap();
    fs::write(dir.path().join("target"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("target"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    writer
        .write(&fs::read(dir.path().join("source")).unwrap())
        .await
        .unwrap();
    let private = fs::read_dir(dir.path())
        .unwrap()
        .find_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".sy-stage-")
                .then(|| entry.path())
        })
        .unwrap();
    let mut duplicate = fs::OpenOptions::new()
        .write(true)
        .open(private.join("contents"))
        .unwrap();
    let prepared = crate::endpoint::io::prepare_staged_file(
        writer,
        &crate::endpoint::io::StagedMetadata::from(&make_meta()),
        &crate::endpoint::io::Preservation::default(),
        Some(blake3::hash(b"content")),
        None,
    )
    .await
    .unwrap()
    .into_prepared()
    .unwrap();
    duplicate.seek(SeekFrom::Start(0)).unwrap();
    duplicate.write_all(b"changed").unwrap();
    let result = prepared.publish().await;
    assert!(matches!(result, Err(SyncError::DestinationChanged { .. })));
    assert_eq!(fs::read(dir.path().join("source")).unwrap(), b"content");
    assert_eq!(fs::read(dir.path().join("target")).unwrap(), b"old");
    assert!(!private.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn preparation_hashes_staging_with_restrictive_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("private"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"private bytes").await.unwrap();
    let mut metadata = make_meta();
    metadata.mode = 0;

    let prepared = crate::endpoint::io::prepare_staged_file(
        writer,
        &crate::endpoint::io::StagedMetadata::from(&metadata),
        &crate::endpoint::io::Preservation::default(),
        Some(blake3::hash(b"private bytes")),
        None,
    )
    .await
    .unwrap()
    .into_prepared()
    .unwrap();
    assert_eq!(
        prepared.verification(),
        crate::endpoint::io::VerificationStatus::Verified
    );
    prepared.publish().await.unwrap();
    let path = dir.path().join("private");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
        0
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"private bytes");
}

#[tokio::test]
async fn staged_commit_replaces_destination() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"old").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
        .await
        .unwrap();
    writer.write(b"content").await.unwrap();
    writer
        .prepare_metadata(
            &crate::endpoint::io::StagedMetadata::from(&make_meta()),
            &crate::endpoint::io::Preservation::default(),
        )
        .await
        .unwrap();
    writer.commit().await.unwrap().finalize(None).await.unwrap();
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"content");
}

#[tokio::test]
async fn staged_commit_preserves_a_concurrent_destination_replacement() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, b"scanned").unwrap();
    let metadata = fs::symlink_metadata(&path).unwrap();
    let identity = crate::endpoint::local_identity::identity_for_metadata(&metadata).unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::Unchanged(identity))
        .await
        .unwrap();
    writer.write(b"replacement").await.unwrap();

    fs::remove_file(&path).unwrap();
    fs::write(&path, b"concurrent edit").unwrap();
    let error = match writer.commit().await {
        Ok(_) => panic!("concurrent destination replacement must abort"),
        Err(error) => error,
    };

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(fs::read(&path).unwrap(), b"concurrent edit");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn staged_create_refuses_a_destination_appearing_before_commit() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("file");
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    let mut writer = endpoint
        .begin_write(Path::new("file"), ExpectedDestination::Absent)
        .await
        .unwrap();
    writer.write(b"staged").await.unwrap();

    fs::write(&path, b"concurrent create").unwrap();
    let error = match writer.commit().await {
        Ok(_) => panic!("a path appearing after scan must abort"),
        Err(error) => error,
    };

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(fs::read(&path).unwrap(), b"concurrent create");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn followed_native_open_rejects_a_fifo_without_blocking() {
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let fifo = dir.path().join("fifo");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is NUL-terminated and points to a valid temporary
    // pathname; mkfifo only reads it for the duration of this call.
    let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    assert_eq!(result, 0);
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        endpoint.open_native_file_following(Path::new("fifo")),
    )
    .await
    .expect("opening a FIFO must not block")
    .unwrap_err();
    let SyncError::Io(error) = result else {
        panic!("lost typed unqualified SOURCE cause")
    };
    assert!(matches!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<crate::rooted_fs::RootedFsError>()),
        Some(crate::rooted_fs::RootedFsError::SourceFollowUnsupported(_))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn source_preservation_rejects_a_replaced_original_name_without_touching_either_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, b"original").unwrap();
    xattr::set(&path, "user.sy-bound", b"original").unwrap();
    let source = crate::endpoint::source_root::SourceRoot::open(dir.path().to_path_buf())
        .await
        .unwrap();
    crate::rooted_fs::test_source::scan(&source.rooted()).await;
    let source_endpoint = source.endpoint();
    let opened = source_endpoint
        .open_native_file(Path::new("file"))
        .await
        .unwrap()
        .unwrap();

    fs::rename(&path, dir.path().join("original-file")).unwrap();
    fs::write(&path, b"replacement").unwrap();
    xattr::set(&path, "user.sy-bound", b"replacement").unwrap();

    let error = tokio::task::spawn_blocking(move || {
        super::super::source_capture::SourceCapture::capture_blocking(
            opened,
            super::super::source_capture::CaptureRequest {
                preservation: crate::endpoint::io::PreservationRequest {
                    xattrs: true,
                    acl: false,
                },
                flags: false,
            },
        )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(
        xattr::get(dir.path().join("original-file"), "user.sy-bound").unwrap(),
        Some(b"original".to_vec())
    );
    assert_eq!(
        xattr::get(&path, "user.sy-bound").unwrap(),
        Some(b"replacement".to_vec())
    );
    assert_eq!(
        fs::read(dir.path().join("original-file")).unwrap(),
        b"original"
    );
    assert_eq!(fs::read(path).unwrap(), b"replacement");
}

#[cfg(unix)]
#[tokio::test]
async fn local_xattrs_round_trip_and_remove_stale_values() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), b"content").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    // The API mirrors an exact set, including native labels such as
    // security.selinux. Do not request their privileged removal.
    let native = endpoint.read_xattrs(Path::new("file")).await.unwrap();
    let mut requested = native.clone();
    requested.push((OsString::from("user.sy-test"), b"first".to_vec()));
    let as_map = |attrs: Vec<(OsString, Vec<u8>)>| {
        attrs
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    endpoint
        .write_xattrs(Path::new("file"), &requested)
        .await
        .unwrap();
    assert_eq!(
        as_map(endpoint.read_xattrs(Path::new("file")).await.unwrap()),
        as_map(requested)
    );

    endpoint
        .write_xattrs(Path::new("file"), &native)
        .await
        .unwrap();
    assert_eq!(
        as_map(endpoint.read_xattrs(Path::new("file")).await.unwrap()),
        as_map(native)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_update_is_atomic_at_endpoint_boundary() {
    let dir = TempDir::new().unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    endpoint
        .replace_symlink(
            Path::new("first"),
            Path::new("link"),
            ExpectedDestination::Absent,
            None,
        )
        .await
        .unwrap();
    let identity = crate::endpoint::local_identity::metadata_identity(
        &fs::symlink_metadata(dir.path().join("link")).unwrap(),
        crate::engine::domain::EntryKind::Symlink,
    )
    .unwrap();
    endpoint
        .replace_symlink(
            Path::new("second"),
            Path::new("link"),
            ExpectedDestination::Unchanged(identity),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_link(dir.path().join("link")).unwrap(),
        Path::new("second")
    );
}

#[tokio::test]
async fn hardlink_update_is_atomic_at_endpoint_boundary() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("first"), b"one").unwrap();
    fs::write(dir.path().join("second"), b"two").unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    endpoint
        .create_hardlink(Path::new("first"), Path::new("link"))
        .await
        .unwrap();
    endpoint
        .create_hardlink(Path::new("second"), Path::new("link"))
        .await
        .unwrap();
    assert_eq!(fs::read(dir.path().join("link")).unwrap(), b"two");
}

#[cfg(unix)]
#[tokio::test]
async fn exists_sees_dangling_symlink() {
    let dir = TempDir::new().unwrap();
    std::os::unix::fs::symlink("missing", dir.path().join("link")).unwrap();
    let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
    assert!(endpoint.exists(Path::new("link")).await.unwrap());
    assert!(
        endpoint
            .metadata(Path::new("link"))
            .await
            .unwrap()
            .is_symlink
    );
}

#[test]
fn empty_endpoint_root_means_current_directory() {
    let endpoint = LocalEndpoint::new(PathBuf::new());
    assert_eq!(endpoint.root(), Path::new("."));
    assert_eq!(
        endpoint.native_path(Path::new("dest")),
        Some(PathBuf::from("./dest"))
    );
}

#[test]
fn exposes_native_path() {
    let endpoint = LocalEndpoint::new(PathBuf::from("/tmp/root"));
    assert_eq!(
        endpoint.native_path(Path::new("file")),
        Some(PathBuf::from("/tmp/root/file"))
    );
}
