use super::*;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;

fn relative(path: &str) -> RelativePath {
    RelativePath::new(PathBuf::from(path)).unwrap()
}

/// Keep only the caller's attribute namespace. macOS attaches
/// `com.apple.provenance` to freshly written files, so tests must not
/// assume the file has exactly the attributes they set.
fn user_xattrs(xattrs: Vec<(OsString, Vec<u8>)>) -> Vec<(OsString, Vec<u8>)> {
    xattrs
        .into_iter()
        .filter(|(name, _)| name.to_string_lossy().starts_with("user."))
        .collect()
}

#[test]
fn owned_hardlink_effects_preserve_ownership_and_native_stat_flags() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let alias = root.path().join("alias");
    std::fs::write(&source, b"bytes").unwrap();
    let held = File::open(&source).unwrap();
    let before = hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
    std::fs::hard_link(&source, &alias).unwrap();
    let linked = hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
    assert!(after_own_link(before, linked));
    std::fs::remove_file(&alias).unwrap();
    let unlinked = hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
    assert!(after_own_unlink(linked, unlinked));
    for (original, effect, is_link) in [(before, linked, true), (linked, unlinked, false)] {
        // Scratch encoding must retain the same ownership authority too.
        assert_eq!(
            HardlinkSourceState::decode(&effect.encode()).unwrap(),
            effect
        );
        for changed in [
            HardlinkSourceState {
                uid: effect.uid ^ 1,
                ..effect
            },
            HardlinkSourceState {
                gid: effect.gid ^ 1,
                ..effect
            },
            HardlinkSourceState {
                flags: effect.flags ^ 1,
                ..effect
            },
        ] {
            assert!(!if is_link {
                after_own_link(original, changed)
            } else {
                after_own_unlink(original, changed)
            });
        }
    }
}

#[tokio::test]
async fn backup_copy_rejects_stale_identity_before_creating_parents() {
    for external in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("source"), b"scanned").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let source = relative("source");
        let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
        std::fs::write(root.path().join("source"), b"changed after scan").unwrap();
        let destination = if external {
            backup.path().join("missing/file")
        } else {
            root.path().join("missing/file")
        };
        let result = if external {
            rooted.backup_file_blocking(&source, &destination, expected)
        } else {
            rooted.copy_file_blocking(&source, &relative("missing/file"), expected)
        };
        assert!(matches!(result, Err(RootedFsError::CopySourceChanged(_))));
        assert!(!destination.parent().unwrap().exists());
        assert_eq!(
            std::fs::read(root.path().join("source")).unwrap(),
            b"changed after scan"
        );
    }
}

#[tokio::test]
async fn backup_source_binding_revalidates_held_file_and_parent() {
    for moved_parent in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/source"), b"scanned").unwrap();
        std::fs::write(root.path().join("backup"), b"previous backup").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let source = relative("dir/source");
        let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
        let binding = rooted.bind_copy_source(source.as_path(), expected).unwrap();
        if moved_parent {
            std::fs::rename(root.path().join("dir"), root.path().join("moved")).unwrap();
            std::fs::create_dir(root.path().join("dir")).unwrap();
        }
        std::fs::write(root.path().join("dir/source"), b"raced").unwrap();
        assert!(matches!(
            binding.copy_to(&rooted, Path::new("backup")),
            Err(RootedFsError::CopySourceChanged(_))
        ));
        assert_eq!(
            std::fs::read(root.path().join("backup")).unwrap(),
            b"previous backup"
        );
        assert_eq!(
            std::fs::read(root.path().join("dir/source")).unwrap(),
            b"raced"
        );
    }
}

#[tokio::test]
async fn backup_cannot_replace_its_own_source() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("source"), b"precious").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let source = relative("source");
    std::fs::hard_link(root.path().join("source"), root.path().join("linked")).unwrap();
    // Adding a hardlink changes ctime, so observe the new stable identity.
    let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
    let (rooted, namespace) = rooted.with_namespace_qualification().await.unwrap();
    crate::engine::namespace::NamespaceQualification::seal(&namespace)
        .await
        .unwrap();
    for destination in [&source, &relative("linked")] {
        assert!(matches!(
            rooted.copy_file_blocking(&source, destination, expected),
            Err(RootedFsError::BackupAliasesSource(_))
        ));
    }
    assert_eq!(
        std::fs::read(root.path().join("source")).unwrap(),
        b"precious"
    );
    assert_eq!(
        std::fs::read(root.path().join("linked")).unwrap(),
        b"precious"
    );
}

#[tokio::test]
async fn opens_nested_regular_file_beneath_held_root() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(root.path().join("dir/file"), b"inside").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    let mut file = rooted.open_regular_blocking(&relative("dir/file")).unwrap();
    let mut contents = String::new();
    file.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "inside");
}

#[tokio::test]
async fn refuses_parent_symlink_escape() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted
        .open_regular_blocking(&relative("escape/secret"))
        .is_err());
}

#[tokio::test]
async fn refuses_symlink_leaf() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("leaf")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted.open_regular_blocking(&relative("leaf")).is_err());
}

#[tokio::test]
async fn staged_file_is_invisible_until_atomic_commit() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(root.path().join("dir/file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    let mut staged = rooted
        .begin_staged_file_blocking(&relative("dir/file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    assert_eq!(std::fs::read(root.path().join("dir/file")).unwrap(), b"old");
    staged.commit().unwrap();
    assert_eq!(std::fs::read(root.path().join("dir/file")).unwrap(), b"new");
}

#[cfg(all(target_os = "linux", feature = "acl"))]
#[tokio::test]
async fn inherited_linux_default_acl_is_not_published_with_staged_file() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let mut inherited = exacl::from_mode(0o777);
    inherited.push(exacl::AclEntry::allow_user(
        "2147483646",
        exacl::Perm::READ,
        exacl::Flag::empty(),
    ));
    exacl::setfacl(
        &[root.path()],
        &inherited,
        Some(exacl::AclOption::DEFAULT_ACL),
    )
    .unwrap();

    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    staged.apply_metadata_blocking(Some(0o644), None).unwrap();

    let staging_path = root.path().join(&staged.namespace.staging_dir_name);
    let staged_acl = exacl::to_string(
        &exacl::getfacl(staging_path.join(&staged.namespace.temp_name), None).unwrap(),
    )
    .unwrap();
    assert!(!staged_acl.contains("2147483646"));
    staged.commit().unwrap();

    let committed_acl =
        exacl::to_string(&exacl::getfacl(root.path().join("file"), None).unwrap()).unwrap();
    assert!(!committed_acl.contains("2147483646"));
}

#[tokio::test]
async fn staged_commit_rejects_destination_replacement_through_held_parent() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let (_, identity) = rooted
        .path_identity_blocking(&relative("file"))
        .unwrap()
        .unwrap();
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("file"),
            ExpectedDestination::Unchanged(identity),
        )
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();

    let replacement = root.path().join("replacement");
    std::fs::write(&replacement, b"raced").unwrap();
    std::fs::rename(replacement, root.path().join("file")).unwrap();

    assert!(matches!(
        staged.commit(),
        Err(RootedFsError::DestinationChanged(_))
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"raced");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn staged_commit_refuses_parent_moved_outside_root() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(root.path().join("dir/file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("dir/file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();

    let moved_parent = outside.path().join("moved-dir");
    std::fs::rename(root.path().join("dir"), &moved_parent).unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(root.path().join("dir/file"), b"replacement").unwrap();

    assert!(matches!(
        staged.commit(),
        Err(RootedFsError::DestinationChanged(_))
    ));
    assert_eq!(std::fs::read(moved_parent.join("file")).unwrap(), b"old");
    assert_eq!(
        std::fs::read(root.path().join("dir/file")).unwrap(),
        b"replacement"
    );
    assert_eq!(std::fs::read_dir(&moved_parent).unwrap().count(), 1);
}

#[tokio::test]
async fn failed_commit_reports_unowned_staging_cleanup_pending() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let (_, identity) = rooted
        .path_identity_blocking(&relative("file"))
        .unwrap()
        .unwrap();
    let mut staged = rooted
        .begin_staged_file_with_expectation_blocking(
            &relative("file"),
            ExpectedDestination::Unchanged(identity),
        )
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();

    let staging_path = root.path().join(&staged.namespace.staging_dir_name);
    let moved_path = root.path().join("moved-stage");
    std::fs::rename(&staging_path, &moved_path).unwrap();
    std::fs::create_dir(&staging_path).unwrap();
    std::fs::write(root.path().join("replacement"), b"raced").unwrap();
    std::fs::rename(root.path().join("replacement"), root.path().join("file")).unwrap();

    assert!(matches!(
        staged.commit(),
        Err(RootedFsError::StagingOperationAbortFailed { .. })
    ));
    assert!(staging_path.is_dir());
    assert!(moved_path.is_dir());
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"raced");
}

#[tokio::test]
async fn staged_abort_reports_relocated_private_directory() {
    let root = tempfile::TempDir::new().unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    let relocated = root.path().join("relocated-stage");
    std::fs::rename(
        root.path().join(&staged.namespace.staging_dir_name),
        &relocated,
    )
    .unwrap();

    assert!(matches!(
        staged.abort(),
        Err(RootedFsError::StagingAbortFailed {
            directory: Some(_),
            ..
        })
    ));
    assert!(relocated.is_dir());
    // The original parent/name no longer owns this namespace. Even its
    // genuine creator FD must not authorize child deletion after relocation.
    assert!(relocated.join("contents").is_file());
    std::fs::remove_file(relocated.join("contents")).unwrap();
    std::fs::remove_dir(relocated).unwrap();
}

#[tokio::test]
async fn staged_abort_reports_success_after_owned_cleanup() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();

    staged.abort().unwrap();
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn closed_publication_admission_aborts_staging() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    let admission = Arc::new(PublicationAdmission::default());
    admission.close();

    assert!(matches!(
        staged.commit_with_admission(&admission),
        Err(RootedFsError::CommitCancelled)
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn permissive_staged_mode_remains_behind_private_directory() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    staged.apply_metadata_blocking(Some(0o777), None).unwrap();

    let staging_path = root.path().join(&staged.namespace.staging_dir_name);
    assert_eq!(
        std::fs::metadata(&staging_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(staging_path.join(&staged.namespace.temp_name))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o777
    );
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");

    staged.commit().unwrap();
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
    assert!(!staging_path.exists());
}

#[cfg(all(target_os = "macos", feature = "acl"))]
#[tokio::test]
async fn inherited_macos_acl_is_cleared_on_private_staging_directory() {
    let root = tempfile::TempDir::new().unwrap();
    // SAFETY: `getuid` reads process credentials and has no pointer arguments.
    let uid = unsafe { libc::getuid() };
    let inherited = exacl::AclEntry::allow_user(
        &uid.to_string(),
        exacl::Perm::READ | exacl::Perm::EXECUTE | exacl::Perm::READATTR,
        exacl::Flag::FILE_INHERIT | exacl::Flag::DIRECTORY_INHERIT,
    );
    exacl::setfacl(&[root.path()], &[inherited], None).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();

    let directory_acl =
        acl_macos::read_fd_entries(staged.namespace.staging_dir_fd.as_raw_fd()).unwrap();
    let file_acl = acl_macos::read_fd_entries(staged.file.as_raw_fd()).unwrap();
    assert!(directory_acl.is_empty());
    assert!(file_acl.is_empty());
    drop(staged);
}

#[tokio::test]
async fn staging_preserves_setgid_parent_group_inheritance() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = tempfile::TempDir::new().unwrap();
    let parent = root.path().join("shared");
    std::fs::create_dir(&parent).unwrap();
    if let Some(group) = supplementary_group_other_than_effective() {
        std::os::unix::fs::chown(&parent, None, Some(group)).unwrap();
    }
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o2770)).unwrap();
    let parent_metadata = std::fs::metadata(&parent).unwrap();
    let parent_gid = parent_metadata.gid();
    let _parent_setgid = parent_metadata.mode() & 0o2000;
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("shared/file"))
        .unwrap();
    let staging_path = parent.join(&staged.namespace.staging_dir_name);

    let staging_mode = std::fs::metadata(&staging_path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(staging_mode & 0o700, 0o700);
    assert_eq!(staging_mode & 0o077, 0);
    #[cfg(target_os = "linux")]
    assert_eq!(staging_mode & 0o2000, _parent_setgid);
    assert_eq!(std::fs::metadata(&staging_path).unwrap().gid(), parent_gid);
    assert_eq!(staged.file.metadata().unwrap().gid(), parent_gid);
    staged.file_mut().write_all(b"new").unwrap();
    staged.commit().unwrap();
    assert_eq!(
        std::fs::metadata(parent.join("file")).unwrap().gid(),
        parent_gid
    );
}

fn supplementary_group_other_than_effective() -> Option<libc::gid_t> {
    // SAFETY: a zero-sized getgroups query has no output pointer and only
    // asks for the number of supplementary groups.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count <= 0 {
        return None;
    }
    let mut groups = vec![0; count as usize];
    // SAFETY: `groups` has `count` writable gid_t slots, matching the size.
    let written = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if written < 0 {
        return None;
    }
    groups.truncate(written as usize);
    // SAFETY: getegid reads process credentials and has no pointer arguments.
    let effective = unsafe { libc::getegid() };
    groups.into_iter().find(|group| *group != effective)
}

#[tokio::test]
async fn staging_cleanup_never_removes_replacement_directory() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    let staging_path = root.path().join(&staged.namespace.staging_dir_name);
    let moved_path = root.path().join("moved-private-stage");
    std::fs::rename(&staging_path, &moved_path).unwrap();
    std::fs::create_dir(&staging_path).unwrap();

    assert!(matches!(
        staged.commit(),
        Err(RootedFsError::CommittedCleanupPending { .. })
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
    assert!(staging_path.is_dir());
    assert_eq!(std::fs::read_dir(&staging_path).unwrap().count(), 0);
    assert!(moved_path.is_dir());
    assert_eq!(std::fs::read_dir(moved_path).unwrap().count(), 0);
}

#[tokio::test]
async fn staged_metadata_is_applied_before_atomic_commit() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();

    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    staged
        .apply_metadata_blocking(Some(0), Some(modified))
        .unwrap();
    assert_eq!(staged.staged_hash_blocking().unwrap(), blake3::hash(b"new"));
    staged.commit().unwrap();

    let metadata = std::fs::metadata(root.path().join("file")).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0);
    assert_eq!(metadata.mtime(), modified.seconds());
    assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
}

#[cfg(unix)]
#[tokio::test]
async fn hardlink_publication_rejects_foreign_metadata_after_private_preparation() {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let representative = root.path().join("a");
    std::fs::write(&representative, b"owned bytes").unwrap();
    xattr::set(&representative, "user.sy-owned", b"good").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let expected = rooted
        .path_identity_blocking(&relative("a"))
        .unwrap()
        .unwrap()
        .1;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    // Skip private linkat admission; pause actual namespace publication.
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
            &relative("a"),
            &relative("b"),
            expected,
            ExpectedDestination::Absent,
        )
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let mutation = xattr::set(&representative, "user.sy-owned", b"bad");
    // Release and join before assertions, including a failed fixture edit.
    let _ = resume_tx.send(());
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    mutation.unwrap();
    assert!(matches!(result, Err(RootedFsError::DestinationChanged(_))));
    assert!(!root.path().join("b").exists());
    assert_eq!(std::fs::metadata(&representative).unwrap().nlink(), 1);
    assert_eq!(std::fs::read(&representative).unwrap(), b"owned bytes");
    assert_eq!(
        xattr::get(&representative, "user.sy-owned").unwrap(),
        Some(b"bad".to_vec())
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn finalized_publication_rejects_foreign_changes_to_name_or_original_inode() {
    use std::io::Write;
    // The descriptor must retain its publication observation, not adopt
    // whatever state a foreign writer leaves on that same original inode.
    for replacement in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let path = relative("file");
        let mut staged = rooted.begin_staged_file_blocking(&path).unwrap();
        staged.file_mut().write_all(b"published").unwrap();
        let published = staged.commit().unwrap();
        if replacement {
            std::fs::rename(root.path().join("file"), root.path().join("owned")).unwrap();
            std::fs::write(root.path().join("file"), b"foreign").unwrap();
        } else {
            xattr::set(root.path().join("file"), "user.sy-foreign", b"changed").unwrap();
        }
        #[cfg(target_os = "macos")]
        let flags = Some(1); // UF_NODUMP must not reach foreign state, even on our inode.
        #[cfg(not(target_os = "macos"))]
        let flags = None;
        let error = published.finalize_blocking(flags).unwrap_err();
        assert!(matches!(
            error,
            RootedFsError::CommittedFinalizationFailed { .. }
        ));
        assert_eq!(
            std::fs::read(root.path().join("file")).unwrap(),
            if replacement {
                &b"foreign"[..]
            } else {
                &b"published"[..]
            }
        );
        if replacement {
            assert_eq!(
                std::fs::read(root.path().join("owned")).unwrap(),
                b"published"
            );
        } else {
            assert_eq!(
                xattr::get(root.path().join("file"), "user.sy-foreign").unwrap(),
                Some(b"changed".to_vec())
            );
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(root.path().join("file"))
                    .unwrap()
                    .st_flags(),
                0
            );
            if replacement {
                assert_eq!(
                    std::fs::metadata(root.path().join("owned"))
                        .unwrap()
                        .st_flags(),
                    0
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn publication_flags_require_new_admission_after_namespace_commit() {
    use std::os::macos::fs::MetadataExt;
    // Native session roots and the local staged-writer's explicit admission
    // must both survive in the publication owner until flag finalization.
    for root_bound in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let admission = Arc::new(PublicationAdmission::default());
        if root_bound {
            rooted.bind_session_mutations(Arc::clone(&admission), false);
        }
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"published").unwrap();
        let published = if root_bound {
            staged.commit()
        } else {
            staged.commit_with_admission(&admission)
        }
        .unwrap();
        admission.close();
        assert!(matches!(
            published.finalize_blocking(Some(libc::UF_NODUMP)),
            Err(RootedFsError::CommittedFinalizationFailed { .. })
        ));
        assert_eq!(
            std::fs::metadata(root.path().join("file"))
                .unwrap()
                .st_flags(),
            0
        );
        assert_eq!(
            std::fs::read(root.path().join("file")).unwrap(),
            b"published"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn committed_stage_cleanup_failure_is_not_reported_as_rollback() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"new").unwrap();
    let staging_path = root.path().join(&staged.namespace.staging_dir_name);
    std::fs::write(staging_path.join("unexpected"), b"keep").unwrap();

    let result = staged.commit();
    assert!(matches!(
        result,
        Err(RootedFsError::CommittedCleanupPending { .. })
    ));
    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
    assert_eq!(
        std::fs::read(staging_path.join("unexpected")).unwrap(),
        b"keep"
    );
}

#[tokio::test]
async fn hardlink_shares_inode_and_replaces_atomically() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("first"), b"shared").unwrap();
    std::fs::write(root.path().join("second"), b"replaced").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    rooted
        .create_hardlink_blocking(&relative("first"), &relative("linked"))
        .unwrap();
    let first = std::fs::metadata(root.path().join("first")).unwrap();
    let linked = std::fs::metadata(root.path().join("linked")).unwrap();
    assert_eq!(first.ino(), linked.ino());
    assert_eq!(
        std::fs::read(root.path().join("linked")).unwrap(),
        b"shared"
    );

    rooted
        .create_hardlink_blocking(&relative("first"), &relative("second"))
        .unwrap();
    let second = std::fs::metadata(root.path().join("second")).unwrap();
    assert_eq!(first.ino(), second.ino());
    assert_eq!(
        std::fs::read(root.path().join("second")).unwrap(),
        b"shared"
    );
}

#[tokio::test]
async fn hardlink_refuses_symlink_source_and_parent_escape() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret"), b"outside").unwrap();
    std::fs::write(root.path().join("real"), b"real").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("leaf")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted
        .create_hardlink_blocking(&relative("leaf"), &relative("linked"))
        .is_err());
    assert!(rooted
        .create_hardlink_blocking(&relative("escape/secret"), &relative("linked"))
        .is_err());
    assert!(!root.path().join("linked").exists());
    assert_eq!(
        std::fs::read(outside.path().join("secret")).unwrap(),
        b"outside"
    );
}

#[tokio::test]
async fn rooted_metadata_updates_file_directory_and_symlink_without_following() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(outside.path().join("target"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path().join("target"), root.path().join("link")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let file_time = Timestamp::new(1_600_000_001, 0).unwrap();
    let dir_time = Timestamp::new(1_600_000_002, 0).unwrap();
    let link_time = Timestamp::new(1_600_000_003, 0).unwrap();
    let outside_before = std::fs::metadata(outside.path().join("target"))
        .unwrap()
        .mtime();

    rooted
        .apply_metadata_blocking(
            &relative("file"),
            EntryKind::File,
            rooted
                .path_identity_blocking(&relative("file"))
                .unwrap()
                .unwrap()
                .1,
            Some(0o600),
            Some(file_time),
        )
        .unwrap();
    rooted
        .apply_metadata_blocking(
            &relative("dir"),
            EntryKind::Directory,
            rooted
                .path_identity_blocking(&relative("dir"))
                .unwrap()
                .unwrap()
                .1,
            Some(0o750),
            Some(dir_time),
        )
        .unwrap();
    rooted
        .apply_metadata_blocking(
            &relative("link"),
            EntryKind::Symlink,
            rooted
                .path_identity_blocking(&relative("link"))
                .unwrap()
                .unwrap()
                .1,
            None,
            Some(link_time),
        )
        .unwrap();

    let file = std::fs::metadata(root.path().join("file")).unwrap();
    assert_eq!(file.mode() & 0o7777, 0o600);
    assert_eq!(file.mtime(), file_time.seconds());
    let dir = std::fs::metadata(root.path().join("dir")).unwrap();
    assert_eq!(dir.mode() & 0o7777, 0o750);
    assert_eq!(dir.mtime(), dir_time.seconds());
    let link = std::fs::symlink_metadata(root.path().join("link")).unwrap();
    assert_eq!(link.mtime(), link_time.seconds());
    assert_eq!(
        std::fs::metadata(outside.path().join("target"))
            .unwrap()
            .mtime(),
        outside_before
    );
}

#[tokio::test]
async fn rooted_metadata_refuses_parent_symlink_escape() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("file"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let outside_metadata = std::fs::metadata(outside.path().join("file")).unwrap();
    let before = outside_metadata.mode();
    // A valid outside token must not grant access through a symlink ancestor.
    let outside_identity =
        crate::endpoint::local_identity::identity_for_metadata(&outside_metadata).unwrap();

    assert!(rooted
        .apply_metadata_blocking(
            &relative("escape/file"),
            EntryKind::File,
            outside_identity,
            Some(0o600),
            None,
        )
        .is_err());
    assert_eq!(
        std::fs::metadata(outside.path().join("file"))
            .unwrap()
            .mode(),
        before
    );
}

#[tokio::test]
async fn rooted_xattrs_round_trip_and_mirror_removes_stale_values() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let name = OsString::from("user.sy-test");
    let file = rooted.open_regular_blocking(&relative("file")).unwrap();
    // A successful exact request includes native fields (e.g. SELinux's
    // automatic label), changing only the intentional user attribute.
    let native_attrs = read_xattrs_from_file(&file).unwrap();
    let mut attrs = native_attrs.clone();
    attrs.push((name.clone(), b"one".to_vec()));

    rooted
        .write_xattrs_blocking(&relative("file"), EntryKind::File, &attrs)
        .unwrap();
    let written_identity = rooted
        .path_identity_blocking(&relative("file"))
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(
        user_xattrs(
            rooted
                .read_observed_xattrs_blocking(&relative("file"), EntryKind::File, written_identity)
                .unwrap()
        ),
        vec![(name.clone(), b"one".to_vec())]
    );

    // Mirroring the original native set clears the stale user attribute.
    rooted
        .write_xattrs_blocking(&relative("file"), EntryKind::File, &native_attrs)
        .unwrap();
    let cleared_identity = rooted
        .path_identity_blocking(&relative("file"))
        .unwrap()
        .unwrap()
        .1;
    assert!(user_xattrs(
        rooted
            .read_observed_xattrs_blocking(&relative("file"), EntryKind::File, cleared_identity)
            .unwrap()
    )
    .is_empty());

    let directory_identity = rooted
        .path_identity_blocking(&relative("dir"))
        .unwrap()
        .unwrap()
        .1;
    let directory = rooted
        .open_xattr_entry_blocking(Path::new("dir"), EntryKind::Directory)
        .unwrap();
    let mut attrs = read_xattrs_from_file(&directory).unwrap();
    attrs.push((name.clone(), b"dir".to_vec()));
    rooted
        .finalize_directory_blocking(
            &relative("dir"),
            directory_identity,
            None,
            None,
            &DirectoryPreservation {
                xattrs: Some(attrs),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        user_xattrs(
            rooted
                .read_observed_xattrs_blocking(
                    &relative("dir"),
                    EntryKind::Directory,
                    directory_identity
                )
                .unwrap()
        ),
        vec![(name, b"dir".to_vec())]
    );
}

#[tokio::test]
async fn open_file_xattrs_stay_bound_after_path_replacement() {
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("file");
    std::fs::write(&path, b"scanned source").unwrap();
    xattr::set(&path, "user.sy-source", b"scanned").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let opened = rooted.open_regular_blocking(&relative("file")).unwrap();

    std::fs::rename(&path, root.path().join("old-file")).unwrap();
    std::fs::write(&path, b"replacement source").unwrap();
    xattr::set(&path, "user.sy-source", b"replacement").unwrap();

    assert_eq!(
        user_xattrs(
            rooted
                .read_open_file_xattrs_blocking(&opened, &relative("file"))
                .unwrap()
        ),
        vec![(OsString::from("user.sy-source"), b"scanned".to_vec())]
    );
}

#[tokio::test]
async fn rooted_xattrs_refuse_parent_escape_and_symlink_leaf() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("file"), b"outside").unwrap();
    std::fs::write(root.path().join("real"), b"real").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("file"), root.path().join("leaf")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let name = OsString::from("user.sy-test");
    // Match the escaped inode so identity rejection cannot mask a broken
    // no-follow boundary in either the ancestor or leaf case.
    let outside_identity = crate::endpoint::local_identity::metadata_identity(
        &std::fs::metadata(outside.path().join("file")).unwrap(),
        EntryKind::File,
    )
    .unwrap();

    assert!(rooted
        .read_observed_xattrs_blocking(&relative("escape/file"), EntryKind::File, outside_identity)
        .is_err());
    assert!(rooted
        .read_observed_xattrs_blocking(&relative("leaf"), EntryKind::File, outside_identity)
        .is_err());
    assert!(rooted
        .write_xattrs_blocking(
            &relative("escape/file"),
            EntryKind::File,
            &[(name.clone(), b"escape".to_vec())],
        )
        .is_err());
    assert!(rooted
        .write_xattrs_blocking(
            &relative("leaf"),
            EntryKind::File,
            &[(name, b"escape".to_vec())],
        )
        .is_err());
    assert!(xattr::get(outside.path().join("file"), "user.sy-test")
        .unwrap()
        .is_none());
}
#[tokio::test]
async fn dropped_stage_preserves_destination_and_removes_temp() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    {
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
    }

    assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn staged_file_refuses_parent_symlink_escape() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted
        .begin_staged_file_blocking(&relative("escape/file"))
        .is_err());
    assert!(!outside.path().join("file").exists());
}

#[tokio::test]
async fn confined_directory_create_refuses_parent_symlink_escape() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted
        .create_directory_blocking(&relative("escape/new-dir"))
        .is_err());
    assert!(!outside.path().join("new-dir").exists());
}

#[tokio::test]
async fn confined_symlink_replace_is_atomic_and_preserves_target_bytes() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("entry"), b"old").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    rooted
        .replace_symlink_blocking(
            &relative("entry"),
            Path::new("../target"),
            ExpectedDestination::SnapshotAtOpen,
            None,
        )
        .unwrap();
    let metadata = std::fs::symlink_metadata(root.path().join("entry")).unwrap();
    assert!(metadata.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(root.path().join("entry")).unwrap(),
        Path::new("../target")
    );
}

#[tokio::test]
async fn confined_remove_never_follows_parent_symlink() {
    let root = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("keep"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    assert!(rooted
        .remove_destination_blocking(&relative("escape/keep"), false, None)
        .is_err());
    assert_eq!(
        std::fs::read(outside.path().join("keep")).unwrap(),
        b"outside"
    );
}

#[tokio::test]
async fn confined_remove_handles_filelike_and_directory_leaves() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    rooted
        .remove_destination_blocking(&relative("file"), false, None)
        .unwrap();
    rooted
        .remove_destination_blocking(&relative("dir"), true, None)
        .unwrap();
    assert!(!root.path().join("file").exists());
    assert!(!root.path().join("dir").exists());
    std::fs::create_dir(root.path().join("protected")).unwrap();
    std::fs::write(root.path().join("protected/child"), b"keep").unwrap();
    rooted
        .remove_destination_blocking(&relative("protected"), true, None)
        .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("protected/child")).unwrap(),
        b"keep"
    );
}

#[tokio::test]
async fn confined_remove_validates_destination_identity() {
    let root = tempfile::TempDir::new().unwrap();
    let file_path = root.path().join("file");
    let dir_path = root.path().join("dir");
    std::fs::write(&file_path, b"initial content").unwrap();
    std::fs::create_dir(&dir_path).unwrap();

    let file_meta = std::fs::symlink_metadata(&file_path).unwrap();
    let file_id =
        crate::endpoint::local_identity::metadata_identity(&file_meta, EntryKind::File).unwrap();

    let dir_meta = std::fs::symlink_metadata(&dir_path).unwrap();
    let dir_id =
        crate::endpoint::local_identity::metadata_identity(&dir_meta, EntryKind::Directory)
            .unwrap();

    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

    // Vanished entry is idempotent success.
    rooted
        .remove_destination_blocking(&relative("nonexistent"), false, Some(file_id))
        .unwrap();

    // Mismatched file identity fails and preserves the file.
    let wrong_id = EntryIdentity::from_bytes([99; 32]);
    let err = rooted
        .remove_destination_blocking(&relative("file"), false, Some(wrong_id))
        .unwrap_err();
    assert!(matches!(err, RootedFsError::DestinationChanged(_)));
    assert!(file_path.exists());

    // Type mismatch (file requested as directory) fails.
    let err = rooted
        .remove_destination_blocking(&relative("file"), true, None)
        .unwrap_err();
    assert!(matches!(err, RootedFsError::DestinationChanged(_)));
    assert!(file_path.exists());

    // Matching file identity succeeds.
    rooted
        .remove_destination_blocking(&relative("file"), false, Some(file_id))
        .unwrap();
    assert!(!file_path.exists());

    // Mismatched directory identity fails and preserves the dir.
    let err = rooted
        .remove_destination_blocking(&relative("dir"), true, Some(wrong_id))
        .unwrap_err();
    assert!(matches!(err, RootedFsError::DestinationChanged(_)));
    assert!(dir_path.exists());

    // Matching directory identity succeeds.
    rooted
        .remove_destination_blocking(&relative("dir"), true, Some(dir_id))
        .unwrap();
    assert!(!dir_path.exists());
}

#[tokio::test]
async fn root_descriptor_remains_pinned_after_path_swap() {
    let parent = tempfile::TempDir::new().unwrap();
    let root_path = parent.path().join("root");
    let moved_path = parent.path().join("moved");
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(&root_path).unwrap();
    std::fs::write(root_path.join("file"), b"pinned").unwrap();
    std::fs::write(outside.path().join("file"), b"outside").unwrap();

    let rooted = RootedFs::open(root_path.clone()).await.unwrap();
    std::fs::rename(&root_path, &moved_path).unwrap();
    std::os::unix::fs::symlink(outside.path(), &root_path).unwrap();

    let mut file = rooted.open_regular_blocking(&relative("file")).unwrap();
    let mut contents = String::new();
    file.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "pinned");

    let mut staged = rooted
        .begin_staged_file_blocking(&relative("file"))
        .unwrap();
    staged.file_mut().write_all(b"committed").unwrap();
    staged.commit().unwrap();
    assert_eq!(
        std::fs::read(moved_path.join("file")).unwrap(),
        b"committed"
    );
    assert_eq!(
        std::fs::read(outside.path().join("file")).unwrap(),
        b"outside"
    );
}

#[tokio::test]
async fn staged_symlink_rejects_racing_create_and_update_destinations() {
    for update in [false, true] {
        for directory in [false, true] {
            let root = tempfile::TempDir::new().unwrap();
            let dest = root.path().join("target");
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let expected = if update {
                std::os::unix::fs::symlink("old", &dest).unwrap();
                let (_, identity) = rooted
                    .path_identity_blocking(&relative("target"))
                    .unwrap()
                    .unwrap();
                ExpectedDestination::Unchanged(identity)
            } else {
                ExpectedDestination::Absent
            };
            let staged = rooted
                .begin_staged_symlink_blocking(
                    &relative("target"),
                    Path::new("new"),
                    expected,
                    None,
                )
                .unwrap();
            if update {
                std::fs::remove_file(&dest).unwrap();
            }
            if directory {
                std::fs::create_dir(&dest).unwrap();
                std::fs::write(dest.join("child"), b"raced").unwrap();
            } else {
                std::fs::write(&dest, b"raced").unwrap();
            }
            assert!(matches!(
                staged.commit(),
                Err(RootedFsError::DestinationChanged(_))
            ));
            let retained = if directory { dest.join("child") } else { dest };
            assert_eq!(std::fs::read(retained).unwrap(), b"raced");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }
}

#[tokio::test]
async fn symlink_mtime_is_applied_behind_private_staging_before_publication() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink("old", root.path().join("target")).unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();
    let staged = rooted
        .begin_staged_symlink_blocking(
            &relative("target"),
            Path::new("new"),
            ExpectedDestination::SnapshotAtOpen,
            Some(modified),
        )
        .unwrap();
    let private = root.path().join(&staged.staging_dir_name);
    assert_eq!(
        std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let metadata = std::fs::symlink_metadata(private.join(&staged.temp_name)).unwrap();
    assert_eq!(metadata.mtime(), modified.seconds());
    assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
    assert_eq!(
        std::fs::read_link(root.path().join("target")).unwrap(),
        Path::new("old")
    );
    staged.commit().unwrap();
    let metadata = std::fs::symlink_metadata(root.path().join("target")).unwrap();
    assert_eq!(metadata.mtime(), modified.seconds());
    assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
    assert!(!private.exists());
}

#[tokio::test]
async fn directory_gaining_child_before_commit_survives_file_and_symlink_replacement() {
    for symlink in [false, true] {
        let root = tempfile::TempDir::new().unwrap();
        let dest = root.path().join("target");
        std::fs::create_dir(&dest).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (_, identity) = rooted
            .path_identity_blocking(&relative("target"))
            .unwrap()
            .unwrap();
        let expected = ExpectedDestination::Unchanged(identity);
        let staged = if symlink {
            rooted
                .begin_staged_symlink_blocking(
                    &relative("target"),
                    Path::new("new"),
                    expected,
                    None,
                )
                .unwrap()
        } else {
            rooted
                .begin_staged_file_with_expectation_blocking(&relative("target"), expected)
                .unwrap()
                .namespace
        };
        std::fs::write(dest.join("child"), b"keep").unwrap();
        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::NonEmptyDirectoryReplacement(_))
        ));
        assert_eq!(std::fs::read(dest.join("child")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn exchange_cleanup_retains_raced_in_children_and_reports_committed_failure() {
    for symlink in [false, true] {
        let root = tempfile::TempDir::new().unwrap();
        let dest = root.path().join("target");
        std::fs::create_dir(&dest).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (_, identity) = rooted
            .path_identity_blocking(&relative("target"))
            .unwrap()
            .unwrap();
        let expected = ExpectedDestination::Unchanged(identity);
        let mut staged = if symlink {
            rooted
                .begin_staged_symlink_blocking(
                    &relative("target"),
                    Path::new("new"),
                    expected,
                    None,
                )
                .unwrap()
        } else {
            rooted
                .begin_staged_file_with_expectation_blocking(&relative("target"), expected)
                .unwrap()
                .namespace
        };
        let private = root.path().join(&staged.staging_dir_name);
        let old = private.join(&staged.temp_name);
        let held_directory =
            open_dir_at(staged.parent_fd.as_raw_fd(), &staged.destination_name).unwrap();
        staged.seal_staging().unwrap();
        let mut lineage = rooted.retirement.lock().unwrap();
        staged
            .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()), None)
            .unwrap();
        // A writer can keep using its old directory FD after exchange.
        let mut child =
            create_staging_file_at(held_directory.as_raw_fd(), OsStr::new("child")).unwrap();
        child.write_all(b"keep").unwrap();
        assert!(matches!(
            staged.finish_commit_blocking(Some(&mut lineage)),
            Err(RootedFsError::CommittedCleanupPending { .. })
        ));
        drop(staged);
        assert_eq!(std::fs::read(old.join("child")).unwrap(), b"keep");
        let metadata = std::fs::symlink_metadata(&dest).unwrap();
        assert_eq!(metadata.file_type().is_symlink(), symlink);
        assert_eq!(metadata.is_file(), !symlink);
    }
}

#[tokio::test]
async fn staged_file_replaces_empty_directory() {
    let root = tempfile::TempDir::new().unwrap();
    let dir_path = root.path().join("target");
    std::fs::create_dir(&dir_path).unwrap();

    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let mut staged = rooted
        .begin_staged_file_blocking(&relative("target"))
        .unwrap();
    staged.file_mut().write_all(b"new file content").unwrap();
    staged.commit().unwrap();

    let meta = std::fs::symlink_metadata(&dir_path).unwrap();
    assert!(meta.is_file());
    assert_eq!(std::fs::read(&dir_path).unwrap(), b"new file content");
}

#[tokio::test]
async fn symlink_replaces_empty_directory() {
    let root = tempfile::TempDir::new().unwrap();
    let dir_path = root.path().join("target");
    std::fs::create_dir(&dir_path).unwrap();

    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    rooted
        .replace_symlink_blocking(
            &relative("target"),
            Path::new("somewhere/else"),
            ExpectedDestination::SnapshotAtOpen,
            None,
        )
        .unwrap();

    let meta = std::fs::symlink_metadata(&dir_path).unwrap();
    assert!(meta.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(&dir_path).unwrap(),
        PathBuf::from("somewhere/else")
    );
}
