use super::*;
use crate::endpoint::source_root::SourceRoot;
use crate::rooted_fs::local_source_effects::{LocalSourceEffects, SourceEffect, SourceEffectKind};
use futures::TryStreamExt;
use std::os::unix::fs::MetadataExt;

#[test]
fn effect_domains_do_not_confuse_nested_subvolumes_or_mount_aliases_with_foreign_backends() {
    let mut source = NativeObjectKey([0; 32]);
    source.0[..4].copy_from_slice(b"btrf");
    source.0[4..12].copy_from_slice(&42u64.to_ne_bytes());
    source.0[12..20].copy_from_slice(&257u64.to_ne_bytes());
    source.0[24..].copy_from_slice(&999u64.to_ne_bytes());
    let mut same_domain = source;
    same_domain.0[24..].copy_from_slice(&1000u64.to_ne_bytes());
    assert_eq!(
        EffectDomain::between(source, same_domain),
        Some(EffectDomain::Shared)
    );
    let mut nested_subvolume = source;
    nested_subvolume.0[12..20].copy_from_slice(&258u64.to_ne_bytes());
    let mut mounted_subvolume = nested_subvolume;
    mounted_subvolume.0[4..12].copy_from_slice(&43u64.to_ne_bytes());
    let mut mounted_alias = source;
    mounted_alias.0[4..12].copy_from_slice(&43u64.to_ne_bytes());
    for unresolved in [nested_subvolume, mounted_subvolume, mounted_alias] {
        assert_eq!(EffectDomain::between(source, unresolved), None);
    }
    let mut tmpfs = same_domain;
    tmpfs.0[..4].copy_from_slice(b"tmpf");
    tmpfs.0[12..20].fill(0);
    assert_eq!(
        EffectDomain::between(source, tmpfs),
        Some(EffectDomain::ForeignBackend)
    );
    assert_eq!(
        EffectDomain::between(tmpfs, source),
        Some(EffectDomain::ForeignBackend)
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn selected_domain_requires_the_named_followed_and_resolution_objects() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("file"), b"SOURCE").unwrap();
    std::os::unix::fs::symlink("file", fixture.path().join("link")).unwrap();
    let source = SourceRoot::open(fixture.path().to_path_buf())
        .await
        .unwrap();
    source
        .selected_entries(
            RelativePath::new("link").unwrap(),
            crate::engine::scan::ScanRequest {
                follow_symlinks: true,
                ..Default::default()
            },
            false,
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let inventory = source.rooted().seal_source_inventory_blocking().unwrap();
    inventory
        .with_original_batch(|catalogue, root| {
            let domain = root.object_key.unwrap().0[..24].try_into().unwrap();
            let (_, mut original, _) = catalogue.original_at(1)?;
            assert!(original.followed);
            assert!(observation_in_domain(&original, &domain));
            let followed = original.followed_object_key.take();
            assert!(!observation_in_domain(&original, &domain));
            original.followed_object_key = followed;
            let named = original.object_key.take();
            assert!(!observation_in_domain(&original, &domain));
            original.object_key = named;
            assert!(!original.resolution.is_empty());
            for index in 0..original.resolution.len() {
                let ResolutionStep::Entry(entry) = &mut original.resolution[index] else {
                    continue;
                };
                let known = entry.object_key.take();
                assert!(!observation_in_domain(&original, &domain));
                let ResolutionStep::Entry(entry) = &mut original.resolution[index] else {
                    unreachable!()
                };
                entry.object_key = known;
            }
            let mut foreign = followed.unwrap();
            foreign.0[4] ^= 1;
            original.followed_object_key = Some(foreign);
            assert!(!observation_in_domain(&original, &domain));
            Ok(())
        })
        .unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires distinct APFS System/Data volumes and /usr/local Data firmlink"]
async fn separate_apfs_storage_does_not_close_a_logical_source_tree() {
    let source = SourceRoot::open(PathBuf::from("/usr")).await.unwrap();
    source
        .entries(crate::engine::scan::ScanRequest {
            max_depth: Some(0),
            ..Default::default()
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let rooted = source.rooted();
    let source_key = object_key(rooted.root_fd.as_raw_fd(), None)
        .unwrap()
        .unwrap();
    let source_view = QualifiedLocalView::from_fd(rooted.root_fd.as_fd())
        .unwrap()
        .unwrap();
    let parent = File::open("/usr/local").unwrap();
    let parent_key = object_key(parent.as_raw_fd(), None).unwrap().unwrap();
    let parent_view = QualifiedLocalView::from_fd(parent.as_fd())
        .unwrap()
        .unwrap();
    assert_ne!(
        source_view.canonicalize(&source_key.0).unwrap().storage(),
        parent_view.canonicalize(&parent_key.0).unwrap().storage()
    );
    let inventory = rooted.seal_source_inventory_blocking().unwrap();
    assert!(!inventory
        .excludes_private_creator_blocking(parent.as_raw_fd())
        .unwrap());
    let effects = LocalSourceEffects::seal(&source).await.unwrap();
    let label = tempfile::tempdir().unwrap();
    let name = label.path().file_name().unwrap();
    assert!(matches!(
        effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name,
            object: None,
            path: Path::new(name),
        }),
        Err(RootedFsError::SourceEffectUnqualified(_))
    ));
    assert!(!Path::new("/usr/local").join(name).exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"]
async fn directory_policy_refuses_operator_ancestors_through_another_mounted_view() {
    let fixture = tempfile::tempdir().unwrap();
    let source_path = fixture.path().join("source");
    std::fs::create_dir(&source_path).unwrap();
    let source = SourceRoot::open(source_path).await.unwrap();
    source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let rooted = source.rooted();
    let inventory = rooted.seal_source_inventory_blocking().unwrap();
    let ancestor = File::open(fixture.path()).unwrap();
    let mut alias = object_key(ancestor.as_raw_fd(), None).unwrap().unwrap();
    // A mounted view changes the mount ID, not the native inode/root tuple.
    alias.0[4] ^= 1;
    assert!(!inventory
        .with_original_batch(|catalogue, _| {
            catalogue.excludes_operator_ancestors(
                &rooted,
                alias,
                stat_fd(ancestor.as_raw_fd())?.st_dev,
            )
        })
        .unwrap());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Linux 6.12+, native ext2/3/4 or Btrfs TMPDIR and /dev/shm tmpfs"]
async fn foreign_operator_bindings_compare_effects_without_becoming_source_grants() {
    use std::os::unix::fs::OpenOptionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let source_path = fixture.path().join("source/nested");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(source_path.join("file"), b"original SOURCE").unwrap();
    let operator = tempfile::tempdir_in("/dev/shm").unwrap();
    let link_path = operator.path().join("source-link");
    std::os::unix::fs::symlink(fixture.path().join("source"), &link_path).unwrap();
    let destination = tempfile::tempdir_in("/dev/shm").unwrap();
    let (source, effects) = observe(&link_path.join("nested")).await;
    let rooted = source.rooted();
    let parent = File::open(destination.path()).unwrap();
    effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        })
        .unwrap();

    let operator_parent = File::open(operator.path()).unwrap();
    assert!(object_key(operator_parent.as_raw_fd(), None)
        .unwrap()
        .is_none());
    let link = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(&link_path)
        .unwrap();
    let link_before = stat_fd(link.as_raw_fd()).unwrap();
    for kind in [
        SourceEffectKind::LeafPublication,
        SourceEffectKind::NamespaceRetirement,
        SourceEffectKind::SymlinkMetadata,
    ] {
        assert!(matches!(
            effects.admit_native_effect_blocking(SourceEffect {
                kind,
                parent: operator_parent.as_raw_fd(),
                name: OsStr::new("source-link"),
                object: matches!(kind, SourceEffectKind::SymlinkMetadata)
                    .then_some(link.as_raw_fd()),
                path: Path::new("source-link"),
            }),
            Err(RootedFsError::SourceEffectUnqualified(_))
        ));
    }
    // A genuine private-link caller owns its allocation. Even a mistakenly
    // supplied operator LINK must still fail this independent SOURCE gate.
    assert!(matches!(
        effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::PrivateLeafMetadata,
            parent: parent.as_raw_fd(),
            name: OsStr::new("private-link"),
            object: Some(link.as_raw_fd()),
            path: Path::new("private-link"),
        }),
        Err(RootedFsError::SourceEffectUnqualified(_))
    ));
    assert!(staging::same_observation(
        &link_before,
        &stat_fd(link.as_raw_fd()).unwrap()
    ));

    let ancestor_parent = File::open(operator.path().parent().unwrap()).unwrap();
    let before = stat_fd(operator_parent.as_raw_fd()).unwrap();
    assert!(matches!(
        effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryPolicy,
            parent: ancestor_parent.as_raw_fd(),
            name: operator.path().file_name().unwrap(),
            object: Some(operator_parent.as_raw_fd()),
            path: Path::new("operator-parent"),
        }),
        Err(RootedFsError::SourceEffectUnqualified(_))
    ));
    assert!(staging::same_observation(
        &before,
        &stat_fd(operator_parent.as_raw_fd()).unwrap()
    ));
    assert!(object_key(operator_parent.as_raw_fd(), None)
        .unwrap()
        .is_none());
    let input = rooted
        .open_source_following_blocking(&RelativePath::new("file").unwrap())
        .unwrap();
    drop(input);
    assert_eq!(
        std::fs::read(source_path.join("file")).unwrap(),
        b"original SOURCE"
    );
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
    assert_eq!(
        std::fs::read_link(&link_path).unwrap(),
        fixture.path().join("source")
    );

    // Reaching the very same ROOT through a new LINK does not repair the
    // original operator binding. Pin the old inode so reuse cannot mask it.
    let replacement = operator.path().join("replacement");
    std::os::unix::fs::symlink(fixture.path().join("source"), &replacement).unwrap();
    std::fs::rename(replacement, &link_path).unwrap();
    let error = effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        })
        .unwrap_err();
    let is_original_root_failure = |error: RootedFsError| {
        matches!(error, RootedFsError::Io(ref error)
        if error.get_ref().and_then(|inner| inner.downcast_ref::<RootedFsError>())
            .is_some_and(|inner| matches!(inner, RootedFsError::RootChanged(_))))
    };
    assert!(is_original_root_failure(error));
    assert!(is_original_root_failure(
        effects.validate_lifetime_blocking().unwrap_err()
    ));
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
    assert_eq!(
        std::fs::read(source_path.join("file")).unwrap(),
        b"original SOURCE"
    );
}

async fn observe(path: &Path) -> (SourceRoot, LocalSourceEffects) {
    let source = SourceRoot::open(path.to_path_buf()).await.unwrap();
    source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let effects = LocalSourceEffects::seal(&source).await.unwrap();
    (source, effects)
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn practical_unrelated_source_edit_does_not_admit_a_changed_reader() {
    let fixture = tempfile::tempdir().unwrap();
    let source_path = fixture.path().join("source");
    let destination_path = fixture.path().join("destination");
    std::fs::create_dir(&source_path).unwrap();
    std::fs::create_dir(&destination_path).unwrap();
    std::fs::write(source_path.join("unrelated"), b"original").unwrap();
    let (source, effects) = observe(&source_path).await;
    std::fs::write(source_path.join("unrelated"), b"changed unrelated entry").unwrap();
    let parent = File::open(&destination_path).unwrap();
    effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        })
        .unwrap();
    assert!(source
        .rooted()
        .validate_catalogued_source_blocking(&RelativePath::new("unrelated").unwrap())
        .is_err());
    assert_eq!(std::fs::read_dir(destination_path).unwrap().count(), 0);
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn practical_foreign_hardlink_retirement_is_not_an_inode_write() {
    let fixture = tempfile::tempdir().unwrap();
    let source_path = fixture.path().join("source");
    let destination_path = fixture.path().join("destination");
    std::fs::create_dir(&source_path).unwrap();
    std::fs::create_dir(&destination_path).unwrap();
    let original = source_path.join("file");
    std::fs::write(&original, b"SOURCE bytes").unwrap();
    std::fs::hard_link(&original, destination_path.join("old")).unwrap();
    let (_, effects) = observe(&source_path).await;
    let parent = File::open(&destination_path).unwrap();
    let before = std::fs::metadata(&original).unwrap();
    effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::NamespaceRetirement,
            parent: parent.as_raw_fd(),
            name: OsStr::new("old"),
            object: None,
            path: Path::new("old"),
        })
        .unwrap();
    assert!(effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::InodeMetadata,
            parent: parent.as_raw_fd(),
            name: OsStr::new("old"),
            object: None,
            path: Path::new("old"),
        })
        .is_err());
    std::fs::remove_file(destination_path.join("old")).unwrap();
    let after = std::fs::metadata(&original).unwrap();
    assert_eq!(std::fs::read(original).unwrap(), b"SOURCE bytes");
    assert_eq!(
        (before.mode(), before.mtime(), before.mtime_nsec()),
        (after.mode(), after.mtime(), after.mtime_nsec())
    );
    assert_eq!(before.nlink(), after.nlink() + 1);
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn practical_pruned_scope_needs_no_descendant_enumeration() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let source_path = fixture.path().join("source");
    let destination_path = fixture.path().join("destination");
    std::fs::create_dir_all(source_path.join("pruned/deep")).unwrap();
    std::fs::create_dir(&destination_path).unwrap();
    std::fs::write(
        source_path.join("pruned/deep/file"),
        b"protected but not selected",
    )
    .unwrap();
    std::fs::set_permissions(
        source_path.join("pruned"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let source = SourceRoot::open(source_path.clone()).await.unwrap();
    let entries = source
        .entries(crate::engine::scan::ScanRequest {
            max_depth: Some(1),
            ..Default::default()
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    let inventory = source.rooted().seal_source_inventory_blocking().unwrap();
    assert_eq!(inventory.count, 2);
    inventory
        .with_original_batch(|catalogue, _| {
            assert!(catalogue
                .get(path_key(Path::new("pruned/deep/file")))?
                .is_none());
            Ok(())
        })
        .unwrap();
    let effects = LocalSourceEffects::seal(&source).await.unwrap();
    let parent = File::open(&destination_path).unwrap();
    effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        })
        .unwrap();
    std::fs::set_permissions(
        source_path.join("pruned"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let parent = File::open(source_path.join("pruned/deep")).unwrap();
    assert!(effects
        .admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        })
        .is_err());
    assert_eq!(
        std::fs::read(source_path.join("pruned/deep/file")).unwrap(),
        b"protected but not selected"
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn practical_source_namespace_remains_protected() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::create_dir(fixture.path().join("child")).unwrap();
    let (_, effects) = observe(fixture.path()).await;
    for path in [fixture.path().to_path_buf(), fixture.path().join("child")] {
        let parent = File::open(path).unwrap();
        assert!(matches!(
            effects.admit_native_effect_blocking(SourceEffect {
                kind: SourceEffectKind::DirectoryNamespaceChange,
                parent: parent.as_raw_fd(),
                name: OsStr::new("new"),
                object: None,
                path: Path::new("new"),
            }),
            Err(RootedFsError::SourceEffectUnqualified(_))
        ));
    }
    assert!(!fixture.path().join("new").exists());
    assert!(!fixture.path().join("child/new").exists());
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn departed_source_names_do_not_rebaseline_original_readers() {
    for move_before_seal in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let source_path = fixture.path().join("source");
        let destination_path = fixture.path().join("destination");
        std::fs::create_dir(&source_path).unwrap();
        std::fs::create_dir(&destination_path).unwrap();
        std::fs::write(source_path.join("file"), b"original bytes").unwrap();
        let source = SourceRoot::open(source_path.clone()).await.unwrap();
        source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let reference = source
            .rooted()
            .source_reference_blocking(&RelativePath::new("file").unwrap())
            .unwrap();
        let moved = destination_path.join("moved");
        if move_before_seal {
            std::fs::rename(source_path.join("file"), &moved).unwrap();
        }
        let effects = LocalSourceEffects::seal(&source).await.unwrap();
        if !move_before_seal {
            std::fs::rename(source_path.join("file"), &moved).unwrap();
        }
        let parent = File::open(&destination_path).unwrap();
        let file = File::open(&moved).unwrap();
        let before = stat_fd(file.as_raw_fd()).unwrap();
        let result = effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::InodeMetadata,
            parent: parent.as_raw_fd(),
            name: OsStr::new("moved"),
            object: Some(file.as_raw_fd()),
            path: Path::new("moved"),
        });
        result.unwrap();
        assert!(source
            .rooted()
            .validate_source_reader_reference_blocking(reference, &file)
            .is_err());
        assert!(staging::same_observation(
            &before,
            &stat_fd(file.as_raw_fd()).unwrap()
        ));
        assert_eq!(std::fs::read(moved).unwrap(), b"original bytes");
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"
)]
async fn departed_pruned_directories_do_not_expand_the_live_source_scope() {
    for move_before_seal in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let source_path = fixture.path().join("source");
        let destination_path = fixture.path().join("destination");
        std::fs::create_dir_all(source_path.join("pruned/deep")).unwrap();
        std::fs::create_dir(&destination_path).unwrap();
        std::fs::write(source_path.join("pruned/deep/file"), b"unobserved bytes").unwrap();
        let source = SourceRoot::open(source_path.clone()).await.unwrap();
        let entries = source
            .entries(crate::engine::scan::ScanRequest {
                max_depth: Some(1),
                ..Default::default()
            })
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        let moved = destination_path.join("moved");
        if move_before_seal {
            std::fs::rename(source_path.join("pruned"), &moved).unwrap();
        }
        let effects = LocalSourceEffects::seal(&source).await.unwrap();
        if !move_before_seal {
            std::fs::rename(source_path.join("pruned"), &moved).unwrap();
        }
        let parent = File::open(moved.join("deep")).unwrap();
        let result = effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("moved/deep/new"),
        });
        result.unwrap();
        assert!(effects
            .excludes_private_creator_blocking(parent.as_raw_fd())
            .unwrap());
        assert!(source
            .rooted()
            .validate_catalogued_source_blocking(&RelativePath::new("pruned").unwrap())
            .is_err());
        assert!(source
            .rooted()
            .source_reference_blocking(&RelativePath::new("pruned/deep/file").unwrap())
            .is_err());
        assert!(!moved.join("deep/new").exists());
        assert_eq!(
            std::fs::read(moved.join("deep/file")).unwrap(),
            b"unobserved bytes"
        );
    }
}
