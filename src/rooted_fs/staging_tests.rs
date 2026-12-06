//! Native regressions for publication seals and private cleanup ownership.
use super::*;
use std::io::{Seek, SeekFrom, Write};

fn relative(path: &str) -> RelativePath {
    RelativePath::new(path).unwrap()
}

#[tokio::test]
async fn staging_rejects_broad_directory_permissions_without_changing_old() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::write(&target, b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterPrivateDirectoryCreation,
            reached,
            resume: resume_rx,
        },
    );
    let worker =
        tokio::task::spawn_blocking(move || rooted.begin_staged_file_blocking(&relative("target")));
    tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx)
        .await
        .unwrap()
        .unwrap();
    let stage = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    // Mimic a filesystem that grants broader mode bits than mkdir requested.
    std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o777)).unwrap();
    drop(resume);
    let result = worker.await.unwrap();
    assert!(matches!(
        result,
        Err(RootedFsError::Io(error))
            if error.kind() == std::io::ErrorKind::PermissionDenied
                && error.to_string().contains("found mode 0o0777")
    ));
    assert!(
        !stage.exists(),
        "the held stage belongs to us and is removed"
    );
    assert_eq!(std::fs::read(target).unwrap(), b"old");
}

#[tokio::test]
async fn commit_and_finalize_refuses_a_substituted_published_name() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let displaced = root.path().join("displaced");
    let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    rooted.verify_destination_address = true;
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("target"),
            ExpectedDestination::Absent,
        )
        .unwrap();
    staged.file_mut().write_all(b"staged").unwrap();
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterPublication,
            reached,
            resume: resume_rx,
        },
    );
    let worker = tokio::task::spawn_blocking(move || {
        staged.commit_finalized_blocking(&PublicationAdmission::default())
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let substitute =
        std::fs::rename(&target, &displaced).and_then(|()| std::fs::write(&target, b"foreign"));
    drop(resume);
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    substitute.unwrap();
    assert!(
        matches!(
            result,
            Err(RootedFsError::CommittedFinalizationFailed { .. })
        ),
        "{result:?}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"foreign");
    assert_eq!(std::fs::read(&displaced).unwrap(), b"staged");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn ordinary_create_preserves_a_destination_arriving_after_admission() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    rooted.verify_destination_address = true;
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("target"),
            ExpectedDestination::Absent,
        )
        .unwrap();
    staged.file_mut().write_all(b"staged").unwrap();
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    staged.pause_publication(PublicationPause {
        point: PublicationPausePoint::AfterAdmission,
        reached,
        resume: resume_rx,
    });
    let worker = tokio::task::spawn_blocking(move || staged.commit());
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let arrival = std::fs::write(&target, b"late arrival");
    drop(resume);
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    arrival.unwrap();
    assert!(matches!(result, Err(RootedFsError::DestinationChanged(_))));
    assert_eq!(std::fs::read(target).unwrap(), b"late arrival");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn fresh_absent_publication_does_not_wait_for_unrelated_old_retirement() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("old"), b"old").unwrap();
    std::fs::hard_link(root.path().join("old"), root.path().join("old-alias")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let original = rooted
        .path_identity_blocking(&relative("old"))
        .unwrap()
        .unwrap()
        .1;
    let mut old = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("old"),
            ExpectedDestination::Unchanged(original),
        )
        .unwrap();
    old.file_mut().write_all(b"replaced").unwrap();
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    old.pause_publication(PublicationPause {
        point: PublicationPausePoint::BeforeAdmission,
        reached,
        resume: resume_rx,
    });
    let old_worker = tokio::task::spawn_blocking(move || old.commit());
    reached_rx.await.unwrap();
    let fresh_root = rooted.clone();
    let mut fresh_worker = tokio::task::spawn_blocking(move || {
        let mut file = fresh_root.begin_staged_file_with_expectation_blocking(
            &relative("fresh"),
            ExpectedDestination::Absent,
        )?;
        file.file_mut().write_all(b"fresh")?;
        file.commit()?;
        fresh_root
            .begin_staged_symlink_blocking(
                &relative("link"),
                Path::new("fresh"),
                ExpectedDestination::Absent,
                None,
            )?
            .commit()?;
        let mut file = fresh_root.begin_staged_file_with_expectation_blocking(
            &relative("group-first"),
            ExpectedDestination::Absent,
        )?;
        file.file_mut().write_all(b"group")?;
        let mut group = file.into_group_blocking()?;
        let admission = Arc::new(PublicationAdmission::default());
        for name in ["group-first", "group-second"] {
            group.publish_member_blocking(
                &relative(name),
                ExpectedDestination::Absent,
                &admission,
                || Ok(()),
            )?;
        }
        group.finish_blocking(relative("group-first"), None, admission)?;
        Ok::<_, RootedFsError>(())
    });
    // Release and join both workers even when the old implementation blocks.
    let progress = tokio::time::timeout(std::time::Duration::from_secs(5), &mut fresh_worker).await;
    resume.send(()).unwrap();
    old_worker.await.unwrap().unwrap();
    match progress {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => {
            fresh_worker.await.unwrap().unwrap();
            panic!("fresh publication waited for unrelated OLD retirement");
        }
    }
    for (name, bytes) in [
        ("old", b"replaced".as_slice()),
        ("fresh", b"fresh"),
        ("group-first", b"group"),
        ("group-second", b"group"),
    ] {
        assert_eq!(std::fs::read(root.path().join(name)).unwrap(), bytes);
    }
    assert_eq!(
        std::fs::read_link(root.path().join("link")).unwrap(),
        Path::new("fresh")
    );
    let first = std::fs::metadata(root.path().join("group-first")).unwrap();
    let second = std::fs::metadata(root.path().join("group-second")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        (first.dev(), first.ino(), first.nlink()),
        (second.dev(), second.ino(), 2)
    );
    // The same real lineage must still advance the remaining original OLD alias.
    let mut alias = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("old-alias"),
            ExpectedDestination::Unchanged(original),
        )
        .unwrap();
    alias.file_mut().write_all(b"alias replacement").unwrap();
    alias.commit().unwrap();
    assert_eq!(
        std::fs::read(root.path().join("old-alias")).unwrap(),
        b"alias replacement"
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 6);
}

#[test]
fn visible_alias_and_snapshot_absence_cannot_bypass_failed_retirement_authority() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("source"), b"visible").unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let source = rooted
        .path_identity_blocking(&relative("source"))
        .unwrap()
        .unwrap()
        .1;
    let mut snapshot = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("snapshot"),
            ExpectedDestination::SnapshotAtOpen,
        )
        .unwrap();
    snapshot.file_mut().write_all(b"snapshot").unwrap();
    let retirement = Arc::clone(&rooted.retirement);
    assert!(std::thread::spawn(move || {
        let _guard = retirement.lock().unwrap();
        panic!("failed OLD authority");
    })
    .join()
    .is_err());
    let mut fresh = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("fresh"),
            ExpectedDestination::Absent,
        )
        .unwrap();
    fresh.file_mut().write_all(b"fresh").unwrap();
    fresh.commit().unwrap();
    assert!(snapshot.commit().is_err());
    assert!(rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("snapshot"),
            ExpectedDestination::SnapshotAtOpen,
        )
        .is_err());
    assert!(rooted
        .create_hardlink_path_blocking(
            Path::new("source"),
            Path::new("alias"),
            source,
            ExpectedDestination::Absent,
        )
        .is_err());
    assert_eq!(
        std::fs::read(root.path().join("source")).unwrap(),
        b"visible"
    );
    assert_eq!(std::fs::read(root.path().join("fresh")).unwrap(), b"fresh");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(root.path().join("source"))
            .unwrap()
            .nlink(),
        1
    );
}

#[tokio::test]
async fn transient_destination_kind_cannot_turn_absent_publication_into_exchange() {
    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let target = root.path().join("target");
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("target"),
            ExpectedDestination::Absent,
        )
        .unwrap();
    staged.file_mut().write_all(b"ours").unwrap();
    let (before_kind, before_kind_rx) = tokio::sync::oneshot::channel();
    let (resume_before, resume_before_rx) = std::sync::mpsc::channel();
    staged.pause_publication(PublicationPause {
        point: PublicationPausePoint::BeforeDestinationObservation,
        reached: before_kind,
        resume: resume_before_rx,
    });
    let (after_kind, after_kind_rx) = tokio::sync::oneshot::channel();
    let (resume_after, resume_after_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterDestinationObservation,
            reached: after_kind,
            resume: resume_after_rx,
        },
    );
    let late_target = target.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let validations = std::sync::atomic::AtomicUsize::new(0);
        staged.commit_prepared(None, || {
            if validations.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                // After the final absence check, as with a concurrent writer.
                std::fs::write(&late_target, b"foreign")?;
            }
            Ok(())
        })
    });
    before_kind_rx.await.unwrap();
    std::fs::create_dir(&target).unwrap();
    resume_before.send(()).unwrap();
    after_kind_rx.await.unwrap();
    std::fs::remove_dir(&target).unwrap();
    resume_after.send(()).unwrap();
    let result = worker.await.unwrap();
    assert!(
        matches!(result, Err(RootedFsError::DestinationChanged(_))),
        "{result:?}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"foreign");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn failed_staging_descriptor_duplication_does_not_authorize_cleanup() {
    const CHILD: &str = "SY_STAGING_DUPLICATION_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rooted_fs::staging_tests::failed_staging_descriptor_duplication_does_not_authorize_cleanup",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // Isolate descriptor exhaustion from the parallel test harness.
    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut namespace = rooted
        .begin_namespace_blocking(
            Path::new("target"),
            ExpectedDestination::Absent,
            StagingOrigin::Created,
        )
        .unwrap();
    let contents = root
        .path()
        .join(&namespace.staging_dir_name)
        .join("contents");
    std::os::unix::fs::symlink("owned", &contents).unwrap();
    let held = open_symlink_at(namespace.staging_dir_fd.as_raw_fd(), &namespace.temp_name).unwrap();
    let mut created_namespace = rooted
        .begin_namespace_blocking(
            Path::new("created"),
            ExpectedDestination::Absent,
            StagingOrigin::Created,
        )
        .unwrap();
    let created_private = root.path().join(&created_namespace.staging_dir_name);
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limits is writable storage; the child changes only its own soft
    // descriptor limit and exits without affecting the parent test process.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
        0
    );
    limits.rlim_cur = limits.rlim_cur.min(64);
    // SAFETY: the initialized limit retains the existing hard limit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
    let mut occupied = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => occupied.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }
    assert!(
        matches!(namespace.register_staging(&held), Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::EMFILE))
    );
    // Leave exactly one slot for O_EXCL; duplicating its genuine FD must fail.
    drop(occupied.pop().unwrap());
    assert!(
        matches!(created_namespace.create_regular_staging_file_blocking(), Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::EMFILE))
    );
    drop(occupied);
    drop(held);
    // Genuine creation moves its original FD into the owner before duplication;
    // the same exhaustion must now leave enough authority for safe cleanup.
    created_namespace.abort().unwrap();
    assert!(!created_private.exists());
    // Even if the cached inode numbers still match, no retained descriptor
    // pins their identity. Refuse cleanup rather than assume no inode reuse.
    assert!(matches!(
        namespace.abort(),
        Err(RootedFsError::StagingAbortFailed { .. })
    ));
    assert_eq!(std::fs::read_link(&contents).unwrap(), Path::new("owned"));

    // Pause real symlink preparation after its private directory and leaf exist,
    // but before opening the inode. One slot is sufficient to take custody.
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterSymlinkCreation,
            reached,
            resume: resume_rx,
        },
    );
    let worker = std::thread::spawn(move || {
        rooted.begin_staged_symlink_blocking(
            &relative("link"),
            Path::new("target"),
            ExpectedDestination::Absent,
            None,
        )
    });
    reached_rx.blocking_recv().unwrap();
    let mut occupied = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => occupied.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }
    drop(occupied.pop().unwrap());
    resume.send(()).unwrap();
    let result = worker.join().unwrap();
    drop(occupied);
    result.unwrap().abort().unwrap();
    // Only the deliberately unowned entry from the first part remains.
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn staged_verification_and_unverified_preparation_cannot_adopt_later_fd_edits() {
    for verify in [true, false] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target"), b"old").unwrap();
        let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("target"))
            .unwrap();
        staged.file_mut().write_all(b"verified").unwrap();
        staged.apply_metadata_blocking(Some(0o600), None).unwrap();
        if verify {
            assert_eq!(
                staged.staged_hash_blocking().unwrap(),
                blake3::hash(b"verified")
            );
        } else {
            staged.prepare_publication_blocking().unwrap();
        }
        let mut duplicate = staged.try_clone_file().unwrap();
        duplicate.seek(SeekFrom::Start(0)).unwrap();
        duplicate.write_all(b"tampered").unwrap();
        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::StagingEntryChanged(_))
        ));
        assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[test]
fn mode000_publication_verifies_and_finalizes_through_original_stage_fd() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no pointer arguments or side effects.
    assert_ne!(unsafe { libc::geteuid() }, 0);
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::write(&target, b"old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o0)).unwrap();
    assert_eq!(
        File::open(&target).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged
        .file_mut()
        .write_all(b"verified replacement")
        .unwrap();
    let mut original = staged.try_clone_file().unwrap();
    staged.apply_metadata_blocking(Some(0), None).unwrap();
    assert_eq!(
        staged.staged_hash_blocking().unwrap(),
        blake3::hash(b"verified replacement")
    );
    #[cfg(target_os = "macos")]
    let flags = Some(libc::UF_NODUMP);
    #[cfg(not(target_os = "macos"))]
    let flags = None;
    let proof = staged.commit().unwrap().finalize_blocking(flags).unwrap();
    proof.revalidate_blocking(&rooted).unwrap();
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0
    );
    assert_eq!(
        File::open(&target).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    original.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    original.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"verified replacement");
    #[cfg(target_os = "macos")]
    assert_eq!(
        stat_fd(original.as_raw_fd()).unwrap().st_flags,
        libc::UF_NODUMP
    );
}

#[tokio::test]
async fn late_staging_name_substitution_never_overwrites_or_cleans_foreign_data() {
    for cancel in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target"), b"old").unwrap();
        let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let admission = Arc::new(PublicationAdmission::default());
        rooted.bind_session_mutations(Arc::clone(&admission), false);
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("target"))
            .unwrap();
        staged.file_mut().write_all(b"original").unwrap();
        let private = root.path().join(&staged.namespace.staging_dir_name);
        let contents = private.join("contents");
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        staged.pause_publication(PublicationPause {
            point: PublicationPausePoint::BeforeAdmission,
            reached: reached_tx,
            resume: resume_rx,
        });
        let worker = tokio::task::spawn_blocking(move || staged.commit());
        let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
        let substitute = (|| -> std::io::Result<()> {
            std::fs::rename(&contents, root.path().join("original"))?;
            std::fs::write(&contents, b"foreign")
        })();
        if cancel {
            admission.close();
        }
        let _ = resume_tx.send(());
        let result = worker.await.unwrap();
        reached.unwrap().unwrap();
        substitute.unwrap();
        assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"old");
        assert!(matches!(
            result,
            Err(RootedFsError::StagingOperationAbortFailed { .. })
        ));
        assert_eq!(
            std::fs::read(root.path().join("original")).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read(&contents).unwrap(), b"foreign");
        assert!(private.is_dir());
    }
}

#[tokio::test]
async fn admitted_staging_fd_edit_does_not_produce_a_completion_proof() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("target"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged.file_mut().write_all(b"original").unwrap();
    staged.staged_hash_blocking().unwrap();
    let mut duplicate = staged.try_clone_file().unwrap();
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    staged.pause_publication(PublicationPause {
        point: PublicationPausePoint::AfterAdmission,
        reached: reached_tx,
        resume: resume_rx,
    });
    let worker = tokio::task::spawn_blocking(move || {
        staged
            .commit()
            .and_then(|pending| pending.finalize_blocking(None))
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let edit = duplicate
        .seek(SeekFrom::Start(0))
        .and_then(|_| duplicate.write_all(b"tampered"));
    let _ = resume_tx.send(());
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    edit.unwrap();
    assert!(matches!(result, Err(RootedFsError::StagingEntryChanged(_))));
    assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"old");
}

#[test]
fn abort_and_drop_retain_substituted_entries_for_file_and_symlink_owners() {
    for symlink in [false, true] {
        for explicit in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
            let staged = if symlink {
                rooted
                    .begin_staged_symlink_blocking(
                        &relative("target"),
                        Path::new("original"),
                        ExpectedDestination::Absent,
                        None,
                    )
                    .unwrap()
            } else {
                rooted
                    .begin_staged_file_blocking(&relative("target"))
                    .unwrap()
                    .namespace
            };
            let private = root.path().join(&staged.staging_dir_name);
            let contents = private.join("contents");
            std::fs::rename(&contents, root.path().join("original")).unwrap();
            std::fs::write(&contents, b"foreign").unwrap();
            if explicit {
                assert!(matches!(
                    staged.abort(),
                    Err(RootedFsError::StagingAbortFailed { .. })
                ));
            } else {
                drop(staged);
            }
            assert_eq!(std::fs::read(&contents).unwrap(), b"foreign");
            assert!(private.is_dir());
        }
    }
}

#[tokio::test]
async fn hardlink_publication_checks_private_name_and_retains_foreign_substitution() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("source"), b"original").unwrap();
    std::fs::write(root.path().join("target"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let expected = rooted
        .path_identity_blocking(&relative("source"))
        .unwrap()
        .unwrap()
        .1;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        1,
        PublicationPause {
            point: PublicationPausePoint::BeforeAdmission,
            reached: reached_tx,
            resume: resume_rx,
        },
    );
    let worker = tokio::task::spawn_blocking(move || {
        rooted.publish_hardlink_blocking(
            &relative("source"),
            &relative("target"),
            expected,
            ExpectedDestination::SnapshotAtOpen,
        )
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let substitute = (|| -> std::io::Result<PathBuf> {
        let private = std::fs::read_dir(root.path())?
            .find_map(|entry| {
                let entry = entry.ok()?;
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".sy-stage-")
                    .then(|| entry.path())
            })
            .ok_or_else(|| std::io::Error::other("missing private staging"))?;
        std::fs::rename(private.join("contents"), root.path().join("owned-link"))?;
        std::fs::write(private.join("contents"), b"foreign")?;
        Ok(private)
    })();
    let _ = resume_tx.send(());
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    let private = substitute.unwrap();
    assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"old");
    assert!(matches!(
        result,
        Err(RootedFsError::StagingOperationAbortFailed { .. })
    ));
    assert_eq!(
        std::fs::read(root.path().join("source")).unwrap(),
        b"original"
    );
    assert_eq!(std::fs::read(private.join("contents")).unwrap(), b"foreign");
}

fn private_directory(rooted: &RootedFs) -> RootedNamespaceTransaction {
    let mut namespace = rooted
        .begin_namespace_blocking(
            Path::new("target"),
            ExpectedDestination::SnapshotAtOpen,
            StagingOrigin::Created,
        )
        .unwrap();
    let name = component_cstring(&namespace.temp_name).unwrap();
    // SAFETY: the held directory and live single-component name create only a
    // private fixture directory, never a visible destination or recursive tree.
    assert_eq!(
        unsafe { libc::mkdirat(namespace.staging_dir_fd.as_raw_fd(), name.as_ptr(), 0o700) },
        0
    );
    let file: File = open_dir_at(namespace.staging_dir_fd.as_raw_fd(), &namespace.temp_name)
        .unwrap()
        .into();
    namespace.register_staging(&file).unwrap();
    namespace
}

#[test]
fn exchanged_old_cleanup_requires_ownership_for_directories_and_single_link_files() {
    // The public directory-subtree transaction is not implemented yet. Exercise
    // the common namespace owner directly for its nondirectory-to-directory half.
    for old_directory in [true, false] {
        let root = tempfile::tempdir().unwrap();
        if old_directory {
            std::fs::create_dir(root.path().join("target")).unwrap();
        } else {
            std::fs::write(root.path().join("target"), b"old bytes").unwrap();
        }
        let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
        let mut namespace = if old_directory {
            let mut staged = rooted
                .begin_staged_file_blocking(&relative("target"))
                .unwrap();
            staged.file_mut().write_all(b"new").unwrap();
            staged.namespace
        } else {
            private_directory(&rooted)
        };
        let private = root.path().join(&namespace.staging_dir_name);
        namespace.seal_staging().unwrap();
        let mut lineage = rooted.retirement.lock().unwrap();
        namespace
            .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()), None)
            .unwrap();
        std::fs::rename(private.join("contents"), root.path().join("old")).unwrap();
        std::fs::write(private.join("contents"), b"foreign").unwrap();
        assert!(matches!(
            namespace.finish_commit_blocking(Some(&mut lineage)),
            Err(RootedFsError::CommittedCleanupPending { .. })
        ));
        drop(namespace);
        assert_eq!(std::fs::read(private.join("contents")).unwrap(), b"foreign");
        if old_directory {
            assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"new");
            assert!(root.path().join("old").is_dir());
        } else {
            assert!(root.path().join("target").is_dir());
            assert_eq!(
                std::fs::read(root.path().join("old")).unwrap(),
                b"old bytes"
            );
        }
    }
}

#[test]
fn exchange_cleanup_retains_an_edited_old_inode() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::write(&target, b"old").unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut namespace = private_directory(&rooted);
    let old = root
        .path()
        .join(&namespace.staging_dir_name)
        .join("contents");
    namespace.seal_staging().unwrap();
    let mut lineage = rooted.retirement.lock().unwrap();
    let _permits = namespace
        .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()), None)
        .unwrap();
    std::fs::write(&old, b"edited old").unwrap();
    assert!(matches!(
        namespace.finish_commit_blocking(Some(&mut lineage)),
        Err(RootedFsError::CommittedCleanupPending { .. })
    ));
    assert!(target.is_dir());
    assert_eq!(std::fs::read(old).unwrap(), b"edited old");
}

#[test]
fn displaced_exchange_retirement_cannot_report_complete_cleanup() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("target")).unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    let private = root.path().join(&staged.namespace.staging_dir_name);
    staged.namespace.seal_staging().unwrap();
    let mut lineage = rooted.retirement.lock().unwrap();
    let _permits = staged
        .namespace
        .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()), None)
        .unwrap();
    std::fs::rename(private.join("contents"), root.path().join("retained-old")).unwrap();
    assert!(matches!(
        staged.namespace.finish_commit_blocking(Some(&mut lineage)),
        Err(RootedFsError::CommittedCleanupPending { .. })
    ));
    drop(staged);
    assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"new");
    assert!(root.path().join("retained-old").is_dir());
    assert!(private.is_dir());
}

#[test]
fn abort_cleanup_tolerates_missing_contents_but_never_recurses_owned_directory() {
    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let namespace = private_directory(&rooted);
    let private = root.path().join(&namespace.staging_dir_name);
    std::fs::write(private.join("contents/child"), b"owned child").unwrap();
    assert!(matches!(
        namespace.abort(),
        Err(RootedFsError::StagingAbortFailed { .. })
    ));
    assert_eq!(
        std::fs::read(private.join("contents/child")).unwrap(),
        b"owned child"
    );
    let staged = rooted
        .begin_staged_file_blocking(&relative("missing"))
        .unwrap();
    let private = root.path().join(&staged.namespace.staging_dir_name);
    std::fs::remove_file(private.join("contents")).unwrap();
    staged.abort().unwrap();
    assert!(!private.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn linked_publication_releases_data_handles_after_verifying_public_link() {
    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("target"),
            ExpectedDestination::Absent,
        )
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    // Force the atomic link fallback even on a filesystem with RENAME_NOREPLACE.
    staged.namespace.strict_cleanup = true;
    let observation = staged.publish_prepared_blocking(None, || Ok(())).unwrap();
    // SAFETY: F_GETFL only reads the flags of the still-held descriptor.
    let flags = unsafe { libc::fcntl(staged.file.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0 && flags & libc::O_PATH != 0);
    let published = RootedPublishedFile::from_committed(
        staged.file,
        rooted,
        relative("target"),
        None,
        observation,
    )
    .unwrap();
    published.finalize_blocking(None).unwrap();
    let target = root.path().join("target");
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
    assert_eq!(
        std::os::unix::fs::MetadataExt::nlink(&target.metadata().unwrap()),
        1
    );
    assert_eq!(root.path().read_dir().unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn publication_pin_cannot_adopt_an_unrelated_binding() {
    let fixture = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open_blocking(fixture.path().to_path_buf()).unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged.file_mut().write_all(b"same bytes").unwrap();
    staged.prepare_publication_blocking().unwrap();
    std::fs::write(fixture.path().join("unrelated"), b"same bytes").unwrap();
    let (parent, name) = rooted
        .open_parent_blocking(relative("unrelated").as_path())
        .unwrap();
    assert!(matches!(
        staged
            .namespace
            .handoff_observation_pin(Some(&mut staged.file), &parent, &name),
        Err(RootedFsError::StagingEntryChanged(_))
    ));
    staged.abort().unwrap();
    assert_eq!(
        std::fs::read(fixture.path().join("unrelated")).unwrap(),
        b"same bytes"
    );
    assert_eq!(fixture.path().read_dir().unwrap().count(), 1);
}

#[test]
fn pending_publication_retains_sealed_fields_after_native_effect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("target"), b"old").unwrap();
    let rooted = RootedFs::open_blocking(root.path().to_path_buf()).unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged.file_mut().write_all(b"original").unwrap();
    staged.staged_hash_blocking().unwrap();
    let RootedStagedFile {
        file,
        mut namespace,
    } = staged;
    let mut lineage = rooted.retirement.lock().unwrap();
    namespace
        .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()), None)
        .unwrap();
    // A same-inode edit after publication cannot be adopted by from_committed.
    // ctime may advance only around our own namespace effects, never here.
    xattr::set(root.path().join("target"), "user.sy-foreign", b"changed").unwrap();
    namespace
        .finish_commit_blocking(Some(&mut lineage))
        .unwrap();
    let observation = namespace.sealed.unwrap();
    let error = RootedPublishedFile::from_committed(
        file,
        rooted.clone(),
        relative("target"),
        None,
        observation,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        RootedFsError::CommittedFinalizationFailed { .. }
    ));
    assert_eq!(
        xattr::get(root.path().join("target"), "user.sy-foreign").unwrap(),
        Some(b"changed".to_vec())
    );
}

#[tokio::test]
async fn uncertain_network_rename_retains_stage_and_closes_admission() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};

    let root = tempfile::tempdir().unwrap();
    let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let admission = Arc::new(PublicationAdmission::default());
    rooted.bind_run_mutations(Arc::clone(&admission));
    let mut staged = rooted
        .begin_staged_path_blocking(Path::new("destination"), ExpectedDestination::Absent)
        .unwrap();
    let private = root
        .path()
        .join(&staged.namespace.staging_dir_name)
        .join(&staged.namespace.temp_name);
    let mut file = staged.try_clone_file().unwrap();
    std::io::Write::write_all(&mut file, b"staged bytes").unwrap();
    drop(file);

    staged.namespace.mount = MountCapabilities::new(MountClass::Nfs, true, None);
    let error = staged.namespace.namespace_mutation_error(
        "rename destination",
        std::io::Error::from_raw_os_error(libc::ETIMEDOUT).into(),
    );
    assert!(matches!(
        error,
        RootedFsError::NamespaceMutationUncertain { .. }
    ));
    assert!(admission.is_closed());
    drop(staged);
    assert_eq!(std::fs::read(private).unwrap(), b"staged bytes");
    assert!(!root.path().join("destination").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fuse_cleanup_only_waits_for_the_original_retired_link() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};

    for foreign in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_path_blocking(Path::new("target"), ExpectedDestination::Absent)
            .unwrap();
        staged.file_mut().write_all(b"prepared").unwrap();
        staged.prepare_publication_blocking().unwrap();
        let namespace = &mut staged.namespace;
        namespace.mount = MountCapabilities::new(MountClass::Ntfs3g, false, None);
        let directory = root.path().join(&namespace.staging_dir_name);
        let private = directory.join(&namespace.temp_name);
        let public = root.path().join("target");
        std::fs::hard_link(&private, &public).unwrap();
        namespace.advance_staging(1).unwrap();
        let before = namespace.sealed.unwrap().stat;

        let hidden = directory.join(".fuse_hidden0000000100000001");
        std::fs::rename(&private, &hidden).unwrap();
        assert!(namespace.only_deferred_fuse_link_remains(&before).unwrap());
        let removal = namespace.remove_private_directory_blocking();
        assert!(
            matches!(&removal, Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOTEMPTY))
        );
        std::fs::remove_file(&hidden).unwrap();
        if foreign {
            // Looking like a FUSE retirement name is not custody.
            std::fs::write(&hidden, b"foreign").unwrap();
        }
        let mut advanced = false;
        let retry = namespace.settle_fuse_stage_directory(removal, &mut advanced);
        assert_eq!(retry.is_ok(), !foreign);
        assert_eq!(advanced, !foreign);
        if foreign {
            assert_eq!(std::fs::read(hidden).unwrap(), b"foreign");
        } else {
            assert!(!directory.exists());
            assert_eq!(namespace.sealed.unwrap().stat.st_nlink, 1);
        }
        assert_eq!(std::fs::read(public).unwrap(), b"prepared");
    }
}

#[tokio::test]
async fn fskit_sidecar_cleanup_leaves_the_artifact_for_future_runs() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};

    let root = tempfile::tempdir().unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_path_blocking(Path::new("output"), ExpectedDestination::Absent)
        .unwrap();
    let name = &staged.namespace.staging_dir_name;
    let directory = root.path().join(name);
    // Exercise the ENOTEMPTY handler directly. On APFS rmdir may remove
    // AppleDouble files itself, so an actual rmdir cannot model this case.
    std::fs::remove_file(directory.join(&staged.namespace.temp_name)).unwrap();
    let sidecar = directory.join("._foreign");
    std::fs::write(&sidecar, b"sidecar").unwrap();

    let mount = MountCapabilities::new(MountClass::MacExfat, false, None);
    staged.namespace.mount = mount;
    staged.namespace.rooted.mount_policy.assume_exclusive = true;
    assert!(staged
        .namespace
        .rooted
        .mount_policy
        .protects_name(mount, name.as_bytes()));
    assert!(!staged
        .namespace
        .rooted
        .mount_policy
        .protects_name(mount, b".sy-stage-report-1"));
    assert!(staged.namespace.retain_fskit_sidecars().unwrap());
    assert_eq!(std::fs::read(&sidecar).unwrap(), b"sidecar");
    std::fs::write(directory.join("foreign"), b"ordinary file").unwrap();
    assert!(!staged.namespace.retain_fskit_sidecars().unwrap());
    assert_eq!(std::fs::read(sidecar).unwrap(), b"sidecar");
}

#[tokio::test]
async fn old_preserving_exchange_is_refused_before_mounted_replacement() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};

    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("old");
    std::fs::create_dir(&old).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_path_blocking(Path::new("old"), ExpectedDestination::SnapshotAtOpen)
        .unwrap();
    staged.file_mut().write_all(b"new bytes").unwrap();
    staged.namespace.mount = MountCapabilities::new(MountClass::MacFat32, false, None);
    assert!(matches!(
        staged.commit(),
        Err(RootedFsError::MountExchangeUnsupported(_))
    ));
    assert!(old.is_dir());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn nfs_replayed_stage_rename_requires_proof_before_cleanup() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};

    for (class, renamed) in [
        (MountClass::Native, false),
        (MountClass::Nfs, false),
        (MountClass::Nfs, true),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let output = fixture.path().join("target");
        let mut rooted = RootedFs::open(fixture.path().into()).await.unwrap();
        let admission = Arc::new(PublicationAdmission::default());
        rooted.bind_run_mutations(Arc::clone(&admission));
        let mut staged = rooted
            .begin_staged_path_blocking(Path::new("target"), ExpectedDestination::Absent)
            .unwrap();
        std::io::Write::write_all(staged.file_mut(), b"prepared").unwrap();
        staged.prepare_publication_blocking().unwrap();
        let private = fixture
            .path()
            .join(&staged.namespace.staging_dir_name)
            .join(&staged.namespace.temp_name);
        staged.namespace.mount = MountCapabilities::new(class, true, None);
        if renamed {
            std::fs::rename(&private, &output).unwrap();
        }
        let result = staged
            .namespace
            .reconcile_stage_rename_error(std::io::Error::from_raw_os_error(libc::ENOENT).into());
        if renamed {
            result.unwrap();
            assert!(!admission.is_closed());
            assert_eq!(std::fs::read(&output).unwrap(), b"prepared");
            staged.namespace.disposition = NamespaceDisposition::Published;
            staged.namespace.finish_commit_blocking(None).unwrap();
        } else if class == MountClass::Nfs {
            assert!(matches!(
                result,
                Err(RootedFsError::NamespaceMutationUncertain { .. })
            ));
            assert!(admission.is_closed());
            drop(staged);
            assert_eq!(std::fs::read(private).unwrap(), b"prepared");
            assert!(!output.exists());
        } else {
            assert!(
                matches!(result, Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT))
            );
            assert!(!admission.is_closed());
            staged.abort().unwrap();
            assert!(!private.exists());
        }
    }
}

#[tokio::test]
async fn metadata_isolation_retains_old_mode_and_xattrs_without_private_mount_permissions() {
    use crate::fs_util::namespace::{MountCapabilities, MountClass};
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let output = fixture.path().join("target");
    let alias = fixture.path().join("alias");
    std::fs::write(&output, b"old bytes").unwrap();
    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o640)).unwrap();
    xattr::set(&output, "user.sy-retained", b"old metadata").unwrap();
    std::fs::hard_link(&output, &alias).unwrap();
    let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
    let mut staged = rooted
        .begin_staged_path_blocking(Path::new("target"), ExpectedDestination::SnapshotAtOpen)
        .unwrap();
    std::io::Write::write_all(staged.file_mut(), b"old bytes").unwrap();
    staged.namespace.mount = MountCapabilities::new(MountClass::Nfs, false, None);
    staged
        .copy_retained_metadata_blocking(&File::open(&output).unwrap(), Default::default())
        .unwrap();
    staged
        .apply_preservation_blocking(None, Some(Timestamp::new(42, 0).unwrap()), None, None)
        .unwrap();
    staged.commit().unwrap();
    for file in [&output, &alias] {
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            xattr::get(file, "user.sy-retained").unwrap().as_deref(),
            Some(b"old metadata".as_slice())
        );
    }
    assert_eq!(
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&output).unwrap())
            .unix_seconds(),
        42
    );
    assert_ne!(
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&alias).unwrap())
            .unix_seconds(),
        42
    );
}
