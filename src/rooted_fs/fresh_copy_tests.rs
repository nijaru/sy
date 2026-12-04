use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[test]
fn fresh_native_copy_preserves_requested_metadata_without_leaking_xattrs() {
    for batched in [false, true] {
        for xattrs in [false, true] {
            for mode in [0o000, 0o640] {
                let source_dir = tempfile::tempdir().unwrap();
                let destination_dir = tempfile::tempdir().unwrap();
                let source_path = source_dir.path().join("file");
                let content: Vec<u8> = (0..256 * 1024).map(|index| (index % 251) as u8).collect();
                std::fs::write(&source_path, &content).unwrap();
                #[cfg(target_os = "macos")]
                let attr = "com.sy.test";
                #[cfg(not(target_os = "macos"))]
                let attr = "user.sy_test";
                if xattrs {
                    xattr::set(&source_path, attr, b"private source metadata").unwrap();
                }
                // An O_RDWR reopen of a clone would fail for this source mode.
                std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o400))
                    .unwrap();
                let mut source =
                    RootedFs::open_local_source_blocking(source_dir.path().into()).unwrap();
                source.use_direct_source_address();
                let destination = RootedFs::open_blocking(destination_dir.path().into()).unwrap();
                let path = RelativePath::new("file").unwrap();
                let source_parent = source.source_batch_directory(&path).unwrap();
                let input = source_parent.open_source(&source, &path).unwrap();
                let entry = crate::engine::domain::Entry::file(
                    path.clone(),
                    content.len() as u64,
                    Timestamp::new(0, 0).unwrap(),
                );
                let mut fresh = if batched {
                    destination
                        .destination_batch_directory(&path)
                        .unwrap()
                        .fresh_stage(
                            &destination,
                            &path,
                            ExpectedDestination::Absent,
                            &source_parent,
                            &entry,
                            &input.file,
                        )
                        .unwrap()
                } else {
                    destination
                        .begin_fresh_local_file_blocking(
                            &path,
                            ExpectedDestination::Absent,
                            &source,
                            &path,
                            &input.file,
                            content.len() as u64,
                        )
                        .unwrap()
                };
                #[cfg(target_os = "macos")]
                if !xattrs
                    && clean_clone_source(
                        &input.file,
                        content.len() as u64,
                        destination.root_fd.as_raw_fd(),
                    )
                    .unwrap()
                    .is_some()
                {
                    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
                    // SAFETY: root FD is live and fs is a valid output buffer.
                    assert_eq!(
                        unsafe { libc::fstatfs(destination.root_fd.as_raw_fd(), fs.as_mut_ptr()) },
                        0
                    );
                    // SAFETY: successful fstatfs initialized fs and its type name.
                    let fs = unsafe { fs.assume_init() };
                    // SAFETY: f_fstypename is a NUL-terminated SDK field.
                    let apfs = unsafe { std::ffi::CStr::from_ptr(fs.f_fstypename.as_ptr()) }
                        .to_bytes()
                        == b"apfs";
                    if apfs {
                        assert!(
                            matches!(fresh, FreshLocalFile::Clone(_)),
                            "APFS fixture must exercise cloning: flags={} attrs={:?}",
                            stat_fd(input.file.as_raw_fd()).unwrap().st_flags,
                            xattr::list(&source_path).unwrap().collect::<Vec<_>>()
                        );
                    }
                }
                #[cfg(target_os = "macos")]
                if xattrs {
                    assert!(matches!(fresh, FreshLocalFile::Bytes(_)));
                }
                assert_eq!(
                    fresh.copy_bytes(&input.file, content.len() as u64).unwrap(),
                    content.len() as u64
                );
                source_parent.finish_source(&source, &path, input).unwrap();
                let mut staged = fresh.into_staged().unwrap();
                let modified = Timestamp::new(1_234_567, 123_456_789).unwrap();
                staged
                    .apply_metadata_blocking(Some(mode), Some(modified))
                    .unwrap();
                staged.prepare_publication_blocking().unwrap();
                staged
                    .commit_finalized_blocking(&PublicationAdmission::default())
                    .unwrap();
                let copied = destination_dir.path().join("file");
                let metadata = std::fs::metadata(&copied).unwrap();
                assert_eq!(metadata.mode() & 0o7777, mode);
                assert_eq!(metadata.mtime(), modified.seconds());
                assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
                std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(xattr::get(&copied, attr).unwrap(), None);
                assert_eq!(std::fs::read(&copied).unwrap(), content);
                assert_eq!(std::fs::read(&source_path).unwrap(), content);
                assert_eq!(
                    std::fs::read_dir(destination_dir.path()).unwrap().count(),
                    1
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn below_threshold_fresh_copy_uses_bytes_without_a_clone_hint() {
    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    let source = RootedFs::open_local_source_blocking(source_dir.path().into()).unwrap();
    let destination = RootedFs::open_blocking(destination_dir.path().into()).unwrap();
    let size = MIN_CLONE_SIZE - 1;
    let content = vec![23; size as usize];
    std::fs::write(source_dir.path().join("file"), &content).unwrap();
    let path = RelativePath::new("file").unwrap();
    let input = source.open_source_input_blocking(&path).unwrap();
    let mut fresh = destination
        .begin_fresh_local_file_blocking(
            &path,
            ExpectedDestination::Absent,
            &source,
            &path,
            &input,
            size,
        )
        .unwrap();
    assert!(matches!(fresh, FreshLocalFile::Bytes(_)));
    assert_eq!(fresh.copy_bytes(&input, size).unwrap(), size);
    #[cfg(target_os = "linux")]
    {
        use std::io::Seek;
        assert_eq!((&input).stream_position().unwrap(), size);
    }
    assert!(destination
        .unsupported_clone_pairs
        .iter()
        .all(|slot| slot.get().is_none()));
    drop(input);
    let staged = fresh.into_staged().unwrap();
    assert_eq!(staged.file.metadata().unwrap().len(), size);
    staged.abort().unwrap();
    assert_eq!(
        std::fs::read_dir(destination_dir.path()).unwrap().count(),
        0
    );
}

#[cfg(target_os = "linux")]
#[test]
fn threshold_fresh_copy_clones_when_supported_and_copies_fallback_bytes() {
    use std::io::{Read, Seek};
    let source_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    let source = RootedFs::open_local_source_blocking(source_dir.path().into()).unwrap();
    let destination = RootedFs::open_blocking(destination_dir.path().into()).unwrap();
    let size = MIN_CLONE_SIZE;
    let content = vec![23; size as usize];
    std::fs::write(source_dir.path().join("file"), &content).unwrap();
    let path = RelativePath::new("file").unwrap();
    let input = source.open_source_input_blocking(&path).unwrap();
    let probe = tempfile::tempfile_in(destination_dir.path()).unwrap();
    let probe = crate::endpoint::local::try_clone_native_file(&input, &probe);
    let mut fresh = destination
        .begin_fresh_local_file_blocking(
            &path,
            ExpectedDestination::Absent,
            &source,
            &path,
            &input,
            size,
        )
        .unwrap();
    assert_eq!(fresh.copy_bytes(&input, size).unwrap(), size);
    assert_eq!(
        (&input).stream_position().unwrap(),
        if probe.is_ok() { 0 } else { size }
    );
    assert_eq!(
        !destination
            .unsupported_clone_pairs
            .iter()
            .all(|slot| slot.get().is_none()),
        probe.as_ref().is_err_and(clone_mount_unsupported),
    );
    drop(input);

    let mut staged = fresh.into_staged().unwrap();
    staged.file.rewind().unwrap();
    let mut actual = Vec::new();
    staged.file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual, content);
    staged.abort().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn cross_device_fresh_clone_disables_probe_and_copies_bytes() {
    let Ok(source_dir) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    let destination_dir = tempfile::tempdir().unwrap();
    let src_dev = std::fs::metadata(source_dir.path()).unwrap().dev();
    let dst_dev = std::fs::metadata(destination_dir.path()).unwrap().dev();
    if src_dev == dst_dev {
        return;
    }
    let content = vec![37; 128 * 1024];
    std::fs::write(source_dir.path().join("file"), &content).unwrap();
    let source = RootedFs::open_local_source_blocking(source_dir.path().into()).unwrap();
    let destination = RootedFs::open_blocking(destination_dir.path().into()).unwrap();
    let path = RelativePath::new("file").unwrap();
    for _ in 0..2 {
        let input = source.open_source_input_blocking(&path).unwrap();
        let mut fresh = destination
            .begin_fresh_local_file_blocking(
                &path,
                ExpectedDestination::Absent,
                &source,
                &path,
                &input,
                content.len() as u64,
            )
            .unwrap();
        assert_eq!(
            fresh.copy_bytes(&input, content.len() as u64).unwrap(),
            content.len() as u64
        );
        assert!(destination.clone_pair_unsupported((src_dev, dst_dev)));
        assert!(!destination.clone_pair_unsupported((dst_dev, dst_dev)));
        drop(input);
        let staged = fresh.into_staged().unwrap();
        let mut bytes = Vec::new();
        use std::io::{Read, Seek};
        let mut copied = staged.file.try_clone().unwrap();
        copied.rewind().unwrap();
        copied.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, content);
        staged.abort().unwrap();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_clone_stage_closes_source_before_open_and_aborts_source_races() {
    for change in [None, Some(false), Some(true)] {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let source_path = source_dir.path().join("file");
        let content = vec![47; 256 * 1024];
        std::fs::write(&source_path, &content).unwrap();
        std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o400)).unwrap();
        filetime::set_file_mtime(&source_path, filetime::FileTime::from_unix_time(42, 0)).unwrap();
        let source = RootedFs::open_local_source_blocking(source_dir.path().into()).unwrap();
        let destination = RootedFs::open_blocking(destination_dir.path().into()).unwrap();
        let path = RelativePath::new("file").unwrap();
        let parent = source.source_batch_directory(&path).unwrap();
        let input = parent.open_source(&source, &path).unwrap();
        let namespace = destination
            .begin_local_namespace_blocking(&path, ExpectedDestination::Absent)
            .unwrap();
        // Test the actual native allocation/adoption even when macOS injects
        // com.apple.provenance into the fixture. The ordinary strategy tests
        // separately assert that metadata-bearing SOURCE uses byte copying.
        let pair = (
            stat_fd(input.file.as_raw_fd()).unwrap().st_dev,
            stat_fd(namespace.staging_dir_fd.as_raw_fd())
                .unwrap()
                .st_dev,
        );
        let mut cloned = match PendingClone::clone_into(
            namespace,
            parent.directory.as_raw_fd(),
            OsStr::new("file"),
            content.len() as u64,
            pair,
        )
        .unwrap()
        {
            Ok(cloned) => cloned,
            Err(namespace) => {
                namespace.abort().unwrap();
                return;
            } // Non-COW filesystem.
        };
        if let Some(replace) = change {
            if replace {
                std::fs::rename(&source_path, source_dir.path().join("old")).unwrap();
            } else {
                std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o600))
                    .unwrap();
            }
            std::fs::write(&source_path, vec![49; content.len()]).unwrap();
            assert!(matches!(
                parent.finish_source(&source, &path, input),
                Err(RootedFsError::SourceBindingChanged(_))
            ));
            cloned.abort().unwrap();
            assert!(!destination_dir.path().join("file").exists());
            assert_eq!(
                std::fs::read_dir(destination_dir.path()).unwrap().count(),
                0
            );
            continue;
        }
        parent.finish_source(&source, &path, input).unwrap();
        let mut staged = cloned.open().unwrap();
        assert_ne!(staged.file.metadata().unwrap().mtime(), 42);
        assert_eq!(std::fs::metadata(&source_path).unwrap().mtime(), 42);
        // Adoption resets the inherited source mtime even without -t; requested
        // metadata then uses the same ordinary descriptor finalizer.
        let modified = Timestamp::new(1_234_567, 123_456_789).unwrap();
        staged
            .apply_metadata_blocking(Some(0), Some(modified))
            .unwrap();
        staged.prepare_publication_blocking().unwrap();
        staged
            .commit_finalized_blocking(&PublicationAdmission::default())
            .unwrap();
        let copied = destination_dir.path().join("file");
        let stat = std::fs::metadata(&copied).unwrap();
        assert_eq!(stat.mode() & 0o7777, 0);
        assert_eq!(stat.mtime(), modified.seconds());
        assert_eq!(stat.mtime_nsec(), i64::from(modified.nanoseconds()));
        std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&copied).unwrap(), content);
        assert_eq!(std::fs::read(&source_path).unwrap(), content);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn clone_failure_hints_are_scoped_to_one_root_and_exact_device_pair() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let first = RootedFs::open_blocking(first_dir.path().into()).unwrap();
    let second = RootedFs::open_blocking(second_dir.path().into()).unwrap();

    first.remember_unsupported_clone_pair((22, 22));
    second.remember_unsupported_clone_pair((11, 22));
    assert!(first.clone_pair_unsupported((22, 22)));
    assert!(!first.clone_pair_unsupported((11, 22)));
    assert!(second.clone_pair_unsupported((11, 22)));
    assert!(!second.clone_pair_unsupported((22, 22)));
}
