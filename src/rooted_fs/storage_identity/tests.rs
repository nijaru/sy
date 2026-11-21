use super::*;
use std::fs::File;
use std::os::fd::AsFd;

fn storage(family: StorageFamily) -> PhysicalStorageKey {
    PhysicalStorageKey::new(family, [0xa5; 16]).unwrap()
}

// Fixtures describe the independent key24 contract, not an export handle parser.
fn linux_key(tag: &[u8; 4], mount: u64, root: u64, inode: u64) -> NativeObjectKey {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(tag);
    bytes[4..12].copy_from_slice(&mount.to_ne_bytes());
    bytes[12..20].copy_from_slice(&root.to_ne_bytes());
    bytes[24..32].copy_from_slice(&inode.to_ne_bytes());
    NativeObjectKey(bytes)
}

fn apfs_key(inode: u64) -> NativeObjectKey {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(b"apfs");
    bytes[4..8].copy_from_slice(&17u32.to_ne_bytes());
    bytes[8..16].copy_from_slice(&[17, 0, 0, 1, 26, 0, 0, 0]);
    bytes[16..24].copy_from_slice(&[17, 0, 0, 1, 26, 0, 0, 0]);
    bytes[24..32].copy_from_slice(&inode.to_ne_bytes());
    NativeObjectKey(bytes)
}

#[test]
fn canonicalization_refuses_every_wrong_local_domain_byte() {
    for (family, key) in [
        (StorageFamily::Ext, linux_key(b"extN", 0x1234, 0, 91)),
        (StorageFamily::Xfs, linux_key(b"xfs\0", 0x1234, 0, 91)),
        (StorageFamily::Btrfs, linux_key(b"btrf", 0x1234, 257, 91)),
        (StorageFamily::Apfs, apfs_key(91)),
    ] {
        let view = QualifiedLocalView::from_native(storage(family), key).unwrap();
        assert!(view.canonicalize(&key.0).is_some());
        assert_eq!(&view.local_domain, &key.0[..24]);
        // Equal inode + UUID is not permission to borrow a qualified mapping
        // from another mounted view, root, physical FSID, or backend.
        for index in 0..24 {
            let mut wrong = key.0;
            wrong[index] ^= 1;
            assert!(view.canonicalize(&wrong).is_none(), "domain byte {index}");
        }
    }
}

#[test]
fn numeric_coordinates_and_inode_range() {
    for (family, tag, scope) in [
        (StorageFamily::Ext, b"extN", 0),
        (StorageFamily::Xfs, b"xfs\0", 0),
        (StorageFamily::Btrfs, b"btrf", 0x1122_3344_5566_7788),
    ] {
        let key = linux_key(tag, u64::MAX, scope, 0x8877_6655_4433_2211);
        let view = QualifiedLocalView::from_native(storage(family), key).unwrap();
        let canonical = view.canonicalize(&key.0).unwrap();
        assert_eq!(canonical.storage(), storage(family));
        assert_eq!(canonical.scope(), scope);
        assert_eq!(canonical.inode(), 0x8877_6655_4433_2211);
        let mut zero = key.0;
        zero[24..].fill(0);
        assert!(view.canonicalize(&zero).is_none());
        assert!(QualifiedLocalView::from_native(storage(family), NativeObjectKey(zero)).is_none());
        zero[24..].copy_from_slice(&u64::MAX.to_ne_bytes());
        assert_eq!(view.canonicalize(&zero).unwrap().inode(), u64::MAX);
    }
    let key = apfs_key(u64::MAX);
    let view = QualifiedLocalView::from_native(storage(StorageFamily::Apfs), key).unwrap();
    let canonical = view.canonicalize(&key.0).unwrap();
    assert_eq!(canonical.scope(), 0);
    assert_eq!(canonical.inode(), u64::MAX);
}

#[test]
fn qualification_rejects_unknown_or_inconsistent_domains() {
    for (family, key) in [
        (StorageFamily::Ext, linux_key(b"extN", 0, 0, 1)),
        (StorageFamily::Ext, linux_key(b"extN", 1, 5, 1)),
        (StorageFamily::Xfs, linux_key(b"xfs\0", 1, 5, 1)),
        (StorageFamily::Btrfs, linux_key(b"btrf", 1, 0, 1)),
        (StorageFamily::Ext, linux_key(b"xfs\0", 1, 0, 1)),
        (StorageFamily::Apfs, apfs_key(0)),
    ] {
        assert!(QualifiedLocalView::from_native(storage(family), key).is_none());
    }
    let mut key = linux_key(b"btrf", 1, 256, 1);
    key.0[20] = 1;
    assert!(QualifiedLocalView::from_native(storage(StorageFamily::Btrfs), key).is_none());
    let key = apfs_key(2);
    for index in 8..24 {
        let mut mixed = key;
        mixed.0[index] ^= 1;
        assert!(QualifiedLocalView::from_native(storage(StorageFamily::Apfs), mixed).is_none());
    }
    let mut zero_fsid = key;
    zero_fsid.0[8..24].fill(0);
    assert!(QualifiedLocalView::from_native(storage(StorageFamily::Apfs), zero_fsid).is_none());
}

#[test]
fn separate_native_qualifications_remove_mount_not_btrfs_scope() {
    let storage = storage(StorageFamily::Btrfs);
    let a = linux_key(b"btrf", 101, 256, 500);
    let b = linux_key(b"btrf", 202, 256, 500);
    let c = linux_key(b"btrf", 202, 257, 500);
    let av = QualifiedLocalView::from_native(storage, a).unwrap();
    let bv = QualifiedLocalView::from_native(storage, b).unwrap();
    let cv = QualifiedLocalView::from_native(storage, c).unwrap();
    assert!(av.canonicalize(&b.0).is_none());
    assert_eq!(av.canonicalize(&a.0), bv.canonicalize(&b.0));
    assert_eq!(cv.canonicalize(&c.0).unwrap().scope(), 257);
    assert_ne!(bv.canonicalize(&b.0), cv.canonicalize(&c.0));
    // No disjointness API: unequal Btrfs scope says nothing about topology.
}

#[test]
fn storage_namespaces_and_nonzero_uuid() {
    assert!(PhysicalStorageKey::new(StorageFamily::Ext, [0; 16]).is_none());
    let ext = storage(StorageFamily::Ext);
    assert_ne!(ext, storage(StorageFamily::Xfs));
    assert_ne!(
        ext,
        PhysicalStorageKey::new(StorageFamily::Ext, [0x5a; 16]).unwrap()
    );
    // Equal/colliding UUIDs intentionally remain potential sameness.
    assert_eq!(ext, storage(StorageFamily::Ext));
}

#[test]
fn unsupported_does_not_hide_io_or_bad_descriptor_errors() {
    for errno in [libc::EIO, libc::EBADF, libc::EFAULT, libc::ENOENT] {
        assert!(!unsupported(&std::io::Error::from_raw_os_error(errno)));
    }
    for errno in [
        libc::ENOTTY,
        libc::EOPNOTSUPP,
        libc::ENOSYS,
        libc::EINVAL,
        libc::EPERM,
        libc::EACCES,
    ] {
        assert!(unsupported(&std::io::Error::from_raw_os_error(errno)));
    }
}

#[test]
fn genuine_unsupported_fd_is_not_qualified() {
    // Both a directory and device on a non-native backend: neither may borrow
    // the enclosing root volume's native storage identity.
    for path in ["/dev", "/dev/null"] {
        let file = File::open(path).unwrap();
        assert!(PhysicalStorageKey::from_fd(file.as_fd()).unwrap().is_none());
        assert!(QualifiedLocalView::from_fd(file.as_fd()).unwrap().is_none());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn genuine_apfs_directory_file_and_hardlink_coordinates() {
    use std::ffi::OsStr;
    let dir = tempfile::tempdir().unwrap();
    let directory = File::open(dir.path()).unwrap();
    // This semantic gate deliberately requires real APFS, not a mocked or
    // silently skipped native implementation (macOS CI uses APFS).
    let directory_storage = PhysicalStorageKey::from_fd(directory.as_fd())
        .unwrap()
        .expect("native APFS storage membership without object query");
    let directory_view = QualifiedLocalView::from_fd(directory.as_fd())
        .unwrap()
        .expect("native APFS directory qualification");
    assert_eq!(directory_storage.family(), StorageFamily::Apfs);
    assert_ne!(directory_storage.uuid(), &[0; 16]);
    assert_eq!(directory_view.storage, directory_storage);
    std::fs::write(dir.path().join("file"), b"native identity").unwrap();
    std::fs::hard_link(dir.path().join("file"), dir.path().join("alias")).unwrap();
    let file = File::open(dir.path().join("file")).unwrap();
    assert_eq!(
        PhysicalStorageKey::from_fd(file.as_fd()).unwrap(),
        Some(directory_storage)
    );
    let file_view = QualifiedLocalView::from_fd(file.as_fd())
        .unwrap()
        .expect("native APFS regular-file qualification");
    assert_eq!(file_view.storage, directory_view.storage);
    assert_eq!(&file_view.local_domain, &directory_view.local_domain);
    let original = object_key(file.as_raw_fd(), None).unwrap().unwrap();
    let alias = object_key(directory.as_raw_fd(), Some(OsStr::new("alias")))
        .unwrap()
        .unwrap();
    let canonical = directory_view.canonicalize(&original.0).unwrap();
    assert_eq!(canonical, file_view.canonicalize(&alias.0).unwrap());
    assert_eq!(canonical.scope(), 0);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(canonical.inode(), file.metadata().unwrap().ino());
    let mut mixed_view = original.0;
    mixed_view[16] ^= 1;
    assert!(directory_view.canonicalize(&mixed_view).is_none());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux 6.12+ with TMPDIR on native ext2/3/4, XFS or Btrfs"]
fn genuine_linux_directory_file_and_hardlink_coordinates() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let directory = File::open(dir.path()).unwrap();
    let directory_storage = PhysicalStorageKey::from_fd(directory.as_fd())
        .unwrap()
        .expect("native Linux storage membership without export-handle query");
    let directory_view = QualifiedLocalView::from_fd(directory.as_fd())
        .unwrap()
        .expect("native Linux directory qualification");
    assert_eq!(directory_view.storage, directory_storage);
    assert!(matches!(
        directory_storage.family(),
        StorageFamily::Ext | StorageFamily::Xfs | StorageFamily::Btrfs
    ));
    std::fs::write(dir.path().join("file"), b"native identity").unwrap();
    std::fs::hard_link(dir.path().join("file"), dir.path().join("alias")).unwrap();
    let file = File::open(dir.path().join("file")).unwrap();
    let alias = File::open(dir.path().join("alias")).unwrap();
    for fd in [file.as_fd(), alias.as_fd()] {
        assert_eq!(
            PhysicalStorageKey::from_fd(fd).unwrap(),
            Some(directory_storage)
        );
    }
    let view = QualifiedLocalView::from_fd(file.as_fd()).unwrap().unwrap();
    assert_eq!(view.storage, directory_view.storage);
    let original = object_key(file.as_raw_fd(), None).unwrap().unwrap();
    let alias_key = object_key(alias.as_raw_fd(), None).unwrap().unwrap();
    let canonical = view.canonicalize(&original.0).unwrap();
    assert_eq!(
        canonical,
        directory_view.canonicalize(&alias_key.0).unwrap()
    );
    assert_eq!(canonical.inode(), file.metadata().unwrap().ino());
    if view.storage.family() == StorageFamily::Btrfs {
        assert_ne!(canonical.scope(), 0);
    } else {
        assert_eq!(canonical.scope(), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn genuine_opath_is_unqualified() {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path_fd = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(dir.path())
        .unwrap();
    assert!(PhysicalStorageKey::from_fd(path_fd.as_fd())
        .unwrap()
        .is_none());
    assert!(QualifiedLocalView::from_fd(path_fd.as_fd())
        .unwrap()
        .is_none());
}
