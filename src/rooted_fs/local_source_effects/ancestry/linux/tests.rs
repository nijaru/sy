use super::*;

#[test]
#[ignore = "requires Linux 6.12+ and TMPDIR on ext2/3/4 or Btrfs with its native root visible"]
fn physical_parents_protect_ancestors_not_independent_directories() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::create_dir(fixture.path().join("source")).unwrap();
    std::fs::create_dir(fixture.path().join("destination")).unwrap();
    let root = File::open(fixture.path().join("source")).unwrap();
    let parent = File::open(fixture.path()).unwrap();
    let destination = File::open(fixture.path().join("destination")).unwrap();
    let expected = object_key(root.as_raw_fd(), None).unwrap().unwrap();
    let ancestor = object_key(parent.as_raw_fd(), None).unwrap().unwrap();
    let independent = object_key(destination.as_raw_fd(), None).unwrap().unwrap();
    assert!(excludes(root.as_raw_fd(), expected, independent).unwrap());
    assert!(!excludes(root.as_raw_fd(), expected, expected).unwrap());
    assert!(!excludes(root.as_raw_fd(), expected, ancestor).unwrap());
    let mut foreign = independent;
    foreign.0[4] ^= 1;
    assert!(!excludes(root.as_raw_fd(), expected, foreign).unwrap());
    std::fs::remove_dir(fixture.path().join("source")).unwrap();
    assert!(!excludes(root.as_raw_fd(), expected, independent).unwrap());
}

#[test]
#[ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"]
fn shared_mount_checks_only_to_the_common_ancestor() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let nested = source.join("nested");
    let sibling = fixture.path().join("source-sibling/child");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let source = File::open(source).unwrap();
    let source_key = object_key(source.as_raw_fd(), None).unwrap().unwrap();
    for (path, outside) in [
        (nested.as_path(), false),
        (sibling.as_path(), true),
        (fixture.path(), true),
    ] {
        let candidate = File::open(path).unwrap();
        let key = object_key(candidate.as_raw_fd(), None).unwrap().unwrap();
        assert_eq!(
            outside_shared_tree(candidate.as_raw_fd(), key, source.as_raw_fd(), source_key)
                .unwrap(),
            outside,
            "{path:?}"
        );
        assert_eq!(
            excludes_tree_effect(
                source.as_raw_fd(),
                source_key,
                Some((candidate.as_raw_fd(), key))
            )
            .unwrap(),
            outside,
            "combined frontier and ancestry check for {path:?}"
        );
    }
    assert!(!outside_shared_tree(
        source.as_raw_fd(),
        source_key,
        source.as_raw_fd(),
        source_key
    )
    .unwrap());
}

#[test]
#[ignore = "requires unshare user/mount namespaces, native TMPDIR and /dev/shm tmpfs"]
fn bind_boundary_is_not_a_native_root() {
    const CHILD: &str = "SY_TEST_PRIVATE_BIND_NAMESPACE";
    if std::env::var_os(CHILD).is_none() {
        // The external namespace owner starts before the Rust test runtime's
        // threads. No mount or namespace change reaches the invoking host.
        let status = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "bind_boundary_is_not_a_native_root",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "private namespace setup/test failed: {status}"
        );
        return;
    }
    struct Mount(std::ffi::CString);
    impl Drop for Mount {
        fn drop(&mut self) {
            // SAFETY: owned NUL-terminated mountpoint in this test namespace.
            assert_eq!(
                unsafe { libc::umount2(self.0.as_ptr(), libc::MNT_DETACH) },
                0
            );
        }
    }
    fn bind(source: &Path, destination: &Path) -> Mount {
        let source = std::ffi::CString::new(source.as_os_str().as_bytes()).unwrap();
        let destination = std::ffi::CString::new(destination.as_os_str().as_bytes()).unwrap();
        // SAFETY: owned, existing, NUL-terminated paths; this process is already
        // in its private mount namespace. Bind ignores filesystem type/data.
        assert_eq!(
            unsafe {
                libc::mount(
                    source.as_ptr(),
                    destination.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        Mount(destination)
    }
    let fixture = tempfile::tempdir().unwrap();
    let original = fixture.path().join("ordinary-directory");
    let alias = fixture.path().join("bound-directory");
    std::fs::create_dir(&original).unwrap();
    std::fs::create_dir(&alias).unwrap();
    let mount = bind(&original, &alias);
    let root = File::open(OsStr::from_bytes(mount.0.as_bytes())).unwrap();
    let expected = object_key(root.as_raw_fd(), None).unwrap().unwrap();
    assert!(!native_object::linux::directory_domain_root(expected));
    // A different mounted view must never enter the common-ancestor path,
    // even when both FDs are the very same underlying directory.
    let original_fd = File::open(&original).unwrap();
    let original_key = object_key(original_fd.as_raw_fd(), None).unwrap().unwrap();
    assert!(!outside_shared_tree(
        root.as_raw_fd(),
        expected,
        original_fd.as_raw_fd(),
        original_key
    )
    .unwrap());
    // A completely negative predicate cannot make a partial physical chain
    // complete. Previously the bind's '..' domain transition returned true.
    assert!(!excludes_matching(root.as_raw_fd(), expected, |_| Ok(false)).unwrap());
    drop(root);
    drop(mount);

    // A mount still beneath SOURCE is a current view ambiguity, even when
    // discovery prunes its contents. No historical mount census is needed.
    let source_path = fixture.path().join("source");
    let bound = source_path.join("pruned/bound");
    std::fs::create_dir_all(&bound).unwrap();
    let _nested_mount = bind(&original, &bound);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use crate::endpoint::source_root::SourceRoot;
        use crate::rooted_fs::local_source_effects::{
            LocalSourceEffects, SourceEffect, SourceEffectKind,
        };
        use futures::TryStreamExt;
        {
            // An external bind alias has another native mounted domain but
            // the same live UUID. No mount lies beneath this SOURCE ROOT.
            let _alias_mount = bind(&original, &alias);
            let source = SourceRoot::open(original.clone()).await.unwrap();
            source
                .entries(Default::default())
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let rooted = source.rooted();
            let source_object = object_key(rooted.root_fd.as_raw_fd(), None)
                .unwrap()
                .unwrap();
            assert!(single_view(rooted.root_fd.as_raw_fd(), source_object).unwrap());
            let alias_fd = File::open(&alias).unwrap();
            let alias_object = object_key(alias_fd.as_raw_fd(), None).unwrap().unwrap();
            assert!(source_object.0[..24] != alias_object.0[..24]);
            use crate::rooted_fs::storage_identity::PhysicalStorageKey;
            use std::os::fd::AsFd;
            assert_eq!(
                PhysicalStorageKey::from_fd(rooted.root_fd.as_fd())
                    .unwrap()
                    .unwrap(),
                PhysicalStorageKey::from_fd(alias_fd.as_fd())
                    .unwrap()
                    .unwrap()
            );
            let effects = LocalSourceEffects::seal(&source).await.unwrap();
            assert!(matches!(
                effects.admit_native_effect_blocking(SourceEffect {
                    kind: SourceEffectKind::DirectoryNamespaceChange,
                    parent: alias_fd.as_raw_fd(),
                    name: OsStr::new("new"),
                    object: None,
                    path: Path::new("new"),
                }),
                Err(RootedFsError::SourceEffectUnqualified(_))
            ));
            assert!(!effects
                .excludes_private_creator_blocking(alias_fd.as_raw_fd())
                .unwrap());
            assert!(!original.join("new").exists());
        }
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
        let effects = LocalSourceEffects::seal(&source).await.unwrap();
        let backing = File::open(&original).unwrap();
        assert!(matches!(
            effects.admit_native_effect_blocking(SourceEffect {
                kind: SourceEffectKind::DirectoryNamespaceChange,
                parent: backing.as_raw_fd(),
                name: OsStr::new("new"),
                object: None,
                path: Path::new("new"),
            }),
            Err(crate::rooted_fs::RootedFsError::SourceEffectUnqualified(_))
        ));
        assert!(!source_path.join("pruned/bound/new").exists());
        // A known foreign destination backend cannot bypass SOURCE's live
        // mount frontier, including mounts hidden below pruned directories.
        let foreign = tempfile::tempdir_in("/dev/shm").unwrap();
        let parent = File::open(foreign.path()).unwrap();
        assert!(matches!(
            effects.admit_native_effect_blocking(SourceEffect {
                kind: SourceEffectKind::DirectoryNamespaceChange,
                parent: parent.as_raw_fd(),
                name: OsStr::new("new"),
                object: None,
                path: Path::new("new"),
            }),
            Err(crate::rooted_fs::RootedFsError::SourceEffectUnqualified(_))
        ));
        assert!(!effects
            .excludes_private_creator_blocking(parent.as_raw_fd())
            .unwrap());
        assert_eq!(std::fs::read_dir(foreign.path()).unwrap().count(), 0);

        // nlink=1 is not enough: a named bind-mounted file cannot borrow the
        // actual tmpfs parent's filesystem qualification.
        let source_file = fixture.path().join("single-link-file");
        let target_file = foreign.path().join("bound-file");
        std::fs::write(&source_file, b"SOURCE bytes").unwrap();
        std::fs::write(&target_file, b"OLD bytes").unwrap();
        let _file_mount = bind(&source_file, &target_file);
        let held = File::open(&target_file).unwrap();
        assert_eq!(stat_fd(held.as_raw_fd()).unwrap().st_nlink, 1);
        assert!(
            native_object::effect_key(parent.as_raw_fd(), Some(OsStr::new("bound-file")))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            SourceEffect {
                kind: SourceEffectKind::InodeMetadata,
                parent: parent.as_raw_fd(),
                name: OsStr::new("bound-file"),
                object: Some(held.as_raw_fd()),
                path: Path::new("bound-file"),
            }
            .capture_footprint(),
            Err(RootedFsError::SourceEffectUnqualified(_))
        ));
        assert_eq!(std::fs::read(&source_file).unwrap(), b"SOURCE bytes");

        // A SOURCE mounted on tmpfs still has logical operator ancestors on
        // tmpfs. Foreign-backend exclusion must not authorize their setters.
        let operator_parent = foreign.path().join("operator-parent");
        let source_mount = operator_parent.join("source");
        std::fs::create_dir_all(&source_mount).unwrap();
        let _source_mount = bind(&original, &source_mount);
        let source = SourceRoot::open(source_mount).await.unwrap();
        source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let rooted = source.rooted();
        let root_object = object_key(rooted.root_fd.as_raw_fd(), None)
            .unwrap()
            .unwrap();
        assert!(single_view(rooted.root_fd.as_raw_fd(), root_object).unwrap());
        let effects = LocalSourceEffects::seal(&source).await.unwrap();
        let ancestor = File::open(&operator_parent).unwrap();
        let before = stat_fd(ancestor.as_raw_fd()).unwrap();
        assert!(matches!(
            effects.admit_native_effect_blocking(SourceEffect {
                kind: SourceEffectKind::DirectoryPolicy,
                parent: parent.as_raw_fd(),
                name: OsStr::new("operator-parent"),
                object: Some(ancestor.as_raw_fd()),
                path: Path::new("operator-parent"),
            }),
            Err(RootedFsError::SourceEffectUnqualified(_))
        ));
        assert!(staging::same_observation(
            &before,
            &stat_fd(ancestor.as_raw_fd()).unwrap()
        ));
    });
}
