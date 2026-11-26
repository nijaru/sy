use super::*;
use futures::TryStreamExt;

async fn scanned(root: &Path) -> (RootedFs, Vec<crate::engine::domain::Entry>) {
    let rooted = RootedFs::open(root.to_path_buf()).await.unwrap();
    let entries = rooted
        .source_entry_stream(Default::default())
        .try_collect()
        .await
        .unwrap();
    (rooted, entries)
}

#[tokio::test]
async fn direct_discovery_checks_held_entries_and_original_directory_at_completion() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("parent/child")).unwrap();
    std::fs::write(root.join("parent/child/file"), b"same data").unwrap();
    let mut rooted = RootedFs::open(root.to_path_buf()).await.unwrap();
    rooted.use_direct_source_address();
    let attempt = rooted.start_source_scan_blocking().unwrap();
    let parent = File::open(root.join("parent")).unwrap();
    let child = File::open(root.join("parent/child")).unwrap();
    for (fd, path) in [
        (rooted.root_fd.as_raw_fd(), "parent"),
        (parent.as_raw_fd(), "parent/child"),
        (child.as_raw_fd(), "parent/child/file"),
    ] {
        rooted
            .record_source_name_blocking(fd, Path::new(path), false)
            .unwrap();
    }
    let file = RelativePath::new("parent/child/file").unwrap();
    assert!(rooted.direct_scan_stat_blocking(&child, &file).is_ok());

    // The same active directory FD can still enumerate the same file even
    // under a different ancestor. A successful leaf observation does not
    // authorize completing discovery through the substituted path.
    std::fs::rename(root.join("parent"), root.join("old")).unwrap();
    std::fs::create_dir(root.join("parent")).unwrap();
    std::fs::rename(root.join("old/child"), root.join("parent/child")).unwrap();
    assert!(rooted.direct_scan_stat_blocking(&child, &file).is_ok());
    assert!(matches!(
        rooted.complete_source_directory_blocking(Path::new("parent/child")),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
    attempt.finish(false, || true).unwrap();
}

#[tokio::test]
async fn direct_discovery_refuses_a_replacement_with_identical_bytes() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::write(root.join("file"), b"same data").unwrap();
    let mut rooted = RootedFs::open(root.to_path_buf()).await.unwrap();
    rooted.use_direct_source_address();
    let _attempt = rooted.start_source_scan_blocking().unwrap();
    let parent = File::open(root).unwrap();
    let file = RelativePath::new("file").unwrap();
    rooted
        .record_source_name_blocking(parent.as_raw_fd(), file.as_path(), false)
        .unwrap();
    std::fs::rename(root.join("file"), root.join("old")).unwrap();
    std::fs::write(root.join("file"), b"same data").unwrap();
    assert!(matches!(
        rooted.direct_scan_stat_blocking(&parent, &file),
        Err(RootedFsError::SourceBindingChanged(path)) if path == file.as_path()
    ));
}

#[test]
fn binding_only_stat_checks_do_not_replace_strict_version_evidence() {
    let file = tempfile::tempfile().unwrap();
    let stat = stat_fd(file.as_raw_fd()).unwrap();
    let original = NativeObservation::from_stat(&stat).unwrap();
    let metadata_changes: [fn(&mut libc::stat); 5] = [
        |stat| stat.st_mode ^= libc::S_IXUSR,
        |stat| stat.st_nlink = stat.st_nlink.wrapping_add(1),
        |stat| stat.st_size = stat.st_size.wrapping_add(1),
        |stat| stat.st_mtime_nsec = (stat.st_mtime_nsec + 1) % 1_000_000_000,
        |stat| stat.st_ctime_nsec = (stat.st_ctime_nsec + 1) % 1_000_000_000,
    ];
    for change in metadata_changes {
        let mut changed = stat;
        change(&mut changed);
        assert!(original.same_binding_as_stat(&changed));
        assert!(!original.matches(NativeObservation::from_stat(&changed).unwrap(), true));
    }
    let binding_changes: [fn(&mut libc::stat); 3] = [
        |stat| stat.st_dev = stat.st_dev.wrapping_add(1),
        |stat| stat.st_ino = stat.st_ino.wrapping_add(1),
        |stat| stat.st_mode = (stat.st_mode & !libc::S_IFMT) | libc::S_IFDIR,
    ];
    for change in binding_changes {
        let mut changed = stat;
        change(&mut changed);
        assert!(!original.same_binding_as_stat(&changed));
        assert!(!original.matches(NativeObservation::from_stat(&changed).unwrap(), true));
    }
}

#[test]
fn duplicate_canonical_append_cannot_replace_original_or_other_record_types() {
    for other_record in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let directory = File::open(root.path()).unwrap();
        let mut catalogue = Catalogue::new(directory.as_raw_fd()).unwrap();
        let mut replacement = catalogue.get([0; 32]).unwrap().unwrap();
        replacement.name = OsString::from("not-the-original");
        let key = if other_record {
            let key = [17; 32];
            catalogue
                .set_index_record(key, IndexRecord::Epoch(7))
                .unwrap();
            key
        } else {
            [0; 32]
        };
        let image = |file: &File| {
            let mut bytes = vec![0; file.metadata().unwrap().len() as usize];
            file.read_exact_at(&mut bytes, 0).unwrap();
            bytes
        };
        let original_index = image(&catalogue.index.file);
        let original_hints = image(&catalogue.original_hints);
        let end = catalogue.end;
        let count = catalogue.count;
        catalogue.begin().unwrap();
        let error = catalogue.append(key, &replacement, None).unwrap_err();
        assert!(
            matches!(error, RootedFsError::Io(error) if error.kind() == io::ErrorKind::InvalidData)
        );
        assert_eq!(image(&catalogue.index.file), original_index);
        assert_eq!(image(&catalogue.original_hints), original_hints);
        assert_eq!(catalogue.end, end);
        assert_eq!(catalogue.count, count);
        assert!(matches!(
            catalogue.begin(),
            Err(RootedFsError::SourceCatalogueTerminal)
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn cancellation_between_active_and_begin_irrevocably_ends_the_owner() {
    let root = tempfile::tempdir().unwrap();
    let (rooted, _) = scanned(root.path()).await;
    let inventory = rooted.seal_source_inventory_blocking().unwrap();
    let cancelled = rooted.source_run_cancellation(false).unwrap();
    {
        let mut owner = rooted.source_observations.lock().unwrap();
        let c = owner.active().unwrap();
        cancelled.store(true, Ordering::Release);
        assert!(matches!(
            c.begin(),
            Err(RootedFsError::SourceCatalogueTerminal)
        ));
        assert!(c.healthy, "the failed begin did not enter a batch");
        cancelled.store(false, Ordering::Release);
    }
    assert!(matches!(
        inventory.validate_lifetime_blocking(),
        Err(RootedFsError::SourceCatalogueTerminal)
    ));
    assert!(matches!(
        rooted.seal_source_inventory_blocking(),
        Err(RootedFsError::SourceCatalogueTerminal)
    ));
}

#[tokio::test]
async fn original_scan_parent_is_required_before_first_data_open_and_for_every_hardlink_member() {
    for representative in [true, false] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("selected")).unwrap();
        std::fs::create_dir(root.path().join("alternate")).unwrap();
        std::fs::write(root.path().join("file"), b"original").unwrap();
        for name in ["selected/member", "alternate/member"] {
            std::fs::hard_link(root.path().join("file"), root.path().join(name)).unwrap();
        }
        let (rooted, entries) = scanned(root.path()).await;
        let member = entries
            .iter()
            .find(|entry| entry.path.as_path() == Path::new("selected/member"))
            .unwrap();
        let opener = entries
            .iter()
            .find(|entry| entry.path.as_path() == Path::new("file"))
            .unwrap();
        let source = (!representative).then(|| {
            crate::remote::source_file::SourceObservation::capture_blocking(
                rooted.clone(),
                opener.path.clone(),
                opener.identity.unwrap(),
                opener.size,
            )
            .unwrap()
        });
        std::fs::rename(root.path().join("selected"), root.path().join("held")).unwrap();
        std::fs::rename(root.path().join("alternate"), root.path().join("selected")).unwrap();
        assert_eq!(
            rooted.path_identity_blocking(&member.path).unwrap(),
            Some((EntryKind::File, member.identity.unwrap())),
            "identical inode is not binding evidence"
        );
        if let Some(source) = source {
            assert!(source
                .validate_member_blocking(&member.path, member.identity.unwrap())
                .is_err());
        } else {
            assert!(crate::remote::source_file::SourceFile::capture_blocking(
                rooted.clone(),
                member.path.clone(),
                member.identity.unwrap(),
                member.size
            )
            .is_err());
        }
        assert!(rooted.open_regular_blocking(&member.path).is_err());
        assert_eq!(
            std::fs::read(root.path().join("held/member")).unwrap(),
            b"original"
        );
    }
}

#[tokio::test]
async fn omitted_scope_keeps_parent_bindings_without_recording_special_descendants() {
    let root = tempfile::tempdir().unwrap();
    for name in [".git", "ignored", "depth"] {
        std::fs::create_dir(root.path().join(name)).unwrap();
    }
    std::fs::write(root.path().join(".ignore"), b"ignored/\n").unwrap();
    // Omitted descendants are neither sync work nor catalogue records. Native
    // scope protection must not require opening or enumerating their names.
    for name in [".git/socket", "ignored/socket", "depth/socket"] {
        let _socket = std::os::unix::net::UnixListener::bind(root.path().join(name)).unwrap();
    }
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let entries: Vec<_> = rooted
        .source_entry_stream(crate::engine::scan::ScanRequest {
            respect_gitignore: true,
            include_git_dir: false,
            max_depth: Some(1),
            ..Default::default()
        })
        .try_collect()
        .await
        .unwrap();
    assert!(!entries.iter().any(|entry| [".git", "ignored"]
        .iter()
        .any(|name| entry.path.as_path() == Path::new(name))));
    for name in [".git", "ignored", "depth"] {
        rooted
            .validate_source_observation_blocking(&RelativePath::new(name).unwrap())
            .unwrap();
    }
    let mut owner = rooted.source_observations.lock().unwrap();
    let catalogue = owner.active().unwrap();
    catalogue.begin().unwrap();
    for name in [".git/socket", "ignored/socket", "depth/socket"] {
        assert!(!entries
            .iter()
            .any(|entry| entry.path.as_path() == Path::new(name)));
        assert!(catalogue.get(path_key(Path::new(name))).unwrap().is_none());
    }
    catalogue.healthy = true;
    drop(owner);
    std::fs::rename(root.path().join("ignored"), root.path().join("old")).unwrap();
    std::fs::create_dir(root.path().join("ignored")).unwrap();
    assert!(matches!(
        rooted.validate_source_observation_blocking(&RelativePath::new("ignored").unwrap()),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
}

#[tokio::test]
async fn directly_excluded_special_names_have_bindings_without_transfer_capability() {
    for local in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".ignore"), b"socket\n").unwrap();
        std::fs::write(root.path().join("file"), b"ordinary").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(root.path().join("socket")).unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
            .await
            .unwrap();
        let rooted = source.rooted();
        let stream = if local {
            source.entries(Default::default())
        } else {
            rooted.source_entry_stream(Default::default())
        };
        let entries: Vec<_> = stream.try_collect().await.unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.path.as_path() == Path::new("file")));
        assert!(!entries
            .iter()
            .any(|entry| entry.path.as_path() == Path::new("socket")));
        rooted
            .validate_source_observation_blocking(&RelativePath::new("socket").unwrap())
            .unwrap();
        // .ignore applies independently of the gitignore option. A separate
        // unexcluded fixture proves recording has not enabled special transfer.
        let included = tempfile::tempdir().unwrap();
        let _included_socket =
            std::os::unix::net::UnixListener::bind(included.path().join("socket")).unwrap();
        let included_source =
            crate::endpoint::source_root::SourceRoot::open(included.path().to_path_buf())
                .await
                .unwrap();
        let stream = if local {
            included_source.entries(Default::default())
        } else {
            included_source
                .rooted()
                .source_entry_stream(Default::default())
        };
        assert!(stream.try_collect::<Vec<_>>().await.is_err());
    }
}

#[tokio::test]
async fn catalogue_corruption_and_truncation_poison_real_read_callers() {
    for truncate in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"original").unwrap();
        let (rooted, entries) = scanned(root.path()).await;
        {
            let mut owner = rooted.source_observations.lock().unwrap();
            let catalogue = owner.active().unwrap();
            if truncate {
                catalogue.file.set_len(catalogue.end - 1).unwrap();
            } else {
                let locator = catalogue
                    .entry(path_key(Path::new("file")))
                    .unwrap()
                    .unwrap()
                    .locator;
                let offset = u64::from_le_bytes(locator[..8].try_into().unwrap());
                catalogue.file.seek(SeekFrom::Start(offset)).unwrap();
                catalogue.file.write_all(&[99]).unwrap();
            }
        }
        assert!(rooted.open_regular_blocking(&entries[0].path).is_err());
        assert!(matches!(
            rooted.open_regular_blocking(&entries[0].path),
            Err(RootedFsError::SourceCatalogueTerminal)
        ));
        assert!(
            rooted
                .source_entry_stream(Default::default())
                .try_collect::<Vec<_>>()
                .await
                .is_err(),
            "rescan must not repair scratch authority"
        );
    }
}

#[tokio::test]
async fn cancelled_source_scan_cannot_reuse_a_partial_attempt() {
    for local in [false, true] {
        let root = tempfile::tempdir().unwrap();
        // More than either producer's bounded channel, so closing after one
        // item cannot be mistaken for naturally exhausted work.
        for number in 0..600 {
            std::fs::write(root.path().join(format!("file-{number:04}")), b"original").unwrap();
        }
        let source = crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
            .await
            .unwrap();
        let rooted = source.rooted();
        let mut stream = if local {
            source.entries(Default::default())
        } else {
            rooted.source_entry_stream(Default::default())
        };
        let entry = stream.try_next().await.unwrap().unwrap();
        stream.close().await.unwrap();
        assert!(matches!(
            rooted.open_regular_blocking(&entry.path),
            Err(RootedFsError::SourceCatalogueTerminal)
        ));
        let stream = if local {
            source.entries(Default::default())
        } else {
            rooted.source_entry_stream(Default::default())
        };
        assert!(stream.try_collect::<Vec<_>>().await.is_err());
    }
}

#[tokio::test]
async fn rescan_cannot_adopt_a_replaced_original() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"original").unwrap();
    let (rooted, _) = scanned(root.path()).await;
    std::fs::rename(root.path().join("file"), root.path().join("held")).unwrap();
    std::fs::write(root.path().join("file"), b"original").unwrap();
    assert!(rooted
        .source_entry_stream(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .is_err());
}
