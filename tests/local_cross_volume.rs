#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::process::Command;

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires distinct APFS System/Data volumes and an unchanged SystemVersion.plist"]
fn selected_system_file_copies_to_a_separate_data_volume() {
    let source = Path::new("/System/Library/CoreServices/SystemVersion.plist");
    let destination = tempfile::tempdir().unwrap();
    let before = std::fs::metadata(source).unwrap();
    // stat may project both volumes into one logical device. Native UUID and
    // mounted/physical view qualification belongs to the admission engine.
    let payload = std::fs::read(source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg("--json")
        .arg(source)
        .arg(destination.path().join("copy"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(destination.path().join("copy")).unwrap(),
        payload
    );
    let after = std::fs::metadata(source).unwrap();
    assert_eq!(
        (
            before.dev(),
            before.ino(),
            before.nlink(),
            before.mode(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec()
        ),
        (
            after.dev(),
            after.ino(),
            after.nlink(),
            after.mode(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec()
        )
    );
    assert_eq!(std::fs::read(source).unwrap(), payload);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux 6.12+, Btrfs TMPDIR and SY_TEST_OTHER_BTRFS_ROOT on a separate Btrfs filesystem"]
fn separate_btrfs_tree_archive_preserves_source_and_independent_groups() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let other = std::env::var_os("SY_TEST_OTHER_BTRFS_ROOT")
        .expect("provide a writable directory on a separate Btrfs filesystem");
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in(other).unwrap();
    for path in [source.path(), destination.path()] {
        let fd = std::fs::File::open(path).unwrap();
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: fd is held and fs owns writable native statfs storage.
        assert_eq!(unsafe { libc::fstatfs(fd.as_raw_fd(), fs.as_mut_ptr()) }, 0);
        // SAFETY: successful fstatfs initialized the complete struct.
        assert_eq!(
            i128::from(unsafe { fs.assume_init() }.f_type),
            i128::from(libc::BTRFS_SUPER_MAGIC)
        );
    }
    // This only establishes distinct local views for the fixture. Native UUID
    // inequality, not device/subvolume inequality, must admit the actual copy.
    assert_ne!(
        std::fs::metadata(source.path()).unwrap().dev(),
        std::fs::metadata(destination.path()).unwrap().dev()
    );
    std::fs::create_dir(source.path().join("group")).unwrap();
    std::fs::create_dir(destination.path().join("group")).unwrap();
    let input = source.path().join("group/a");
    let payload = vec![0x63; 32771];
    std::fs::write(&input, &payload).unwrap();
    std::fs::hard_link(&input, source.path().join("group/b")).unwrap();
    std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o4640)).unwrap();
    filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(-2, 999_999_999)).unwrap();
    std::fs::set_permissions(
        source.path().join("group"),
        std::fs::Permissions::from_mode(0o2750),
    )
    .unwrap();
    std::fs::write(destination.path().join("group/a"), b"OLD").unwrap();
    let before = std::fs::metadata(&input).unwrap();
    let mut operand = source.path().as_os_str().to_os_string();
    operand.push("/");
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(["-aH", "--json"])
        .arg(operand)
        .arg(destination.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let after = std::fs::metadata(&input).unwrap();
    assert_eq!(
        (
            before.dev(),
            before.ino(),
            before.nlink(),
            before.mode(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec()
        ),
        (
            after.dev(),
            after.ino(),
            after.nlink(),
            after.mode(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec()
        )
    );
    assert_eq!(std::fs::read(&input).unwrap(), payload);
    let first = std::fs::metadata(destination.path().join("group/a")).unwrap();
    let second = std::fs::metadata(destination.path().join("group/b")).unwrap();
    assert_ne!(first.dev(), before.dev());
    assert_eq!((first.dev(), first.ino()), (second.dev(), second.ino()));
    assert_eq!(first.nlink(), 2);
    assert_eq!(first.mode() & 0o7777, 0o4640);
    assert_eq!((first.mtime(), first.mtime_nsec()), (-2, 999_999_999));
    assert_eq!(
        std::fs::metadata(destination.path().join("group"))
            .unwrap()
            .mode()
            & 0o7777,
        0o2750
    );
    for path in ["group/a", "group/b"] {
        assert_eq!(
            std::fs::read(destination.path().join(path)).unwrap(),
            payload
        );
    }
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_dir(destination.path().join("group"))
            .unwrap()
            .count(),
        2
    );
}
