#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

fn copy(source: &Path, destination: &Path, contents: bool, flags: &[&str]) {
    let mut operand = OsString::from(source);
    if contents {
        operand.push("/");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(flags)
        .arg(operand)
        .arg(destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn stamp(path: &Path) -> (u64, u64, u64, u32, i64, i64, i64, i64) {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    (
        metadata.dev(),
        metadata.ino(),
        metadata.nlink(),
        metadata.mode(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

#[test]
#[ignore = "requires Linux 6.12+, native ext2/3/4 or Btrfs TMPDIR and /dev/shm tmpfs"]
fn foreign_filesystem_archive_preserves_source_and_rebuilds_independent_groups() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in("/dev/shm").unwrap();
    assert_ne!(stamp(source.path()).0, stamp(destination.path()).0);
    std::fs::create_dir(source.path().join("group")).unwrap();
    let original = source.path().join("group/a");
    let payload = vec![0x83; 32 * 1024 + 17];
    std::fs::write(&original, &payload).unwrap();
    for name in ["group/b", "group/c"] {
        std::fs::hard_link(&original, source.path().join(name)).unwrap();
    }
    std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o4640)).unwrap();
    let time = filetime::FileTime::from_unix_time(-2, 999_999_999);
    filetime::set_file_mtime(&original, time).unwrap();
    std::os::unix::fs::symlink("group/a", source.path().join("link")).unwrap();
    std::fs::write(source.path().join("replace-directory"), b"new regular file").unwrap();
    std::fs::create_dir(destination.path().join("replace-directory")).unwrap();
    std::fs::create_dir(destination.path().join("group")).unwrap();
    std::fs::write(destination.path().join("group/a"), b"OLD destination").unwrap();
    std::fs::set_permissions(
        source.path().join("group"),
        std::fs::Permissions::from_mode(0o2750),
    )
    .unwrap();
    let before = stamp(&original);

    copy(source.path(), destination.path(), true, &["-aH", "--json"]);

    assert_eq!(stamp(&original), before);
    assert_eq!(std::fs::read(&original).unwrap(), payload);
    let first = std::fs::metadata(destination.path().join("group/a")).unwrap();
    assert_eq!(first.nlink(), 3);
    assert_ne!((first.dev(), first.ino()), (before.0, before.1));
    assert_eq!(first.mode() & 0o7777, 0o4640);
    assert_eq!((first.mtime(), first.mtime_nsec()), (-2, 999_999_999));
    for name in ["group/a", "group/b", "group/c"] {
        let path = destination.path().join(name);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), first.ino());
        assert_eq!(std::fs::read(path).unwrap(), payload);
    }
    assert_eq!(
        std::fs::metadata(destination.path().join("group"))
            .unwrap()
            .mode()
            & 0o7777,
        0o2750
    );
    assert_eq!(
        std::fs::read_link(destination.path().join("link")).unwrap(),
        Path::new("group/a")
    );
    assert_eq!(
        std::fs::read(destination.path().join("replace-directory")).unwrap(),
        b"new regular file"
    );
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 3);
    assert_eq!(
        std::fs::read_dir(destination.path().join("group"))
            .unwrap()
            .count(),
        3
    );
}

#[test]
#[ignore = "requires Linux 6.12+, native ext2/3/4 or Btrfs TMPDIR and /dev/shm tmpfs"]
fn foreign_filesystem_pending_roots_metadata_only_updates_and_backups() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in("/dev/shm").unwrap();
    let input = source.path().join("file");
    std::fs::write(&input, b"initial payload").unwrap();
    let root = destination.path().join("new/deeper/root");
    copy(source.path(), &root, true, &["-a", "--json"]);
    let output = root.join("file");
    assert_eq!(std::fs::read(&output).unwrap(), b"initial payload");

    std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o640)).unwrap();
    filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(123, 456)).unwrap();
    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o000)).unwrap();
    let before = stamp(&input);
    copy(
        source.path(),
        &root,
        true,
        &[
            "--size-only",
            "--preserve-permissions",
            "--preserve-times",
            "--json",
        ],
    );
    assert_eq!(stamp(&input), before);
    assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&output).unwrap()),
        filetime::FileTime::from_unix_time(123, 456)
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"initial payload");

    std::fs::write(&input, b"changed payload with a different size").unwrap();
    let before = stamp(&input);
    copy(source.path(), &root, true, &["-a", "--backup", "--json"]);
    assert_eq!(stamp(&input), before);
    assert_eq!(
        std::fs::read(&output).unwrap(),
        b"changed payload with a different size"
    );
    assert_eq!(
        std::fs::read(root.join("file~")).unwrap(),
        b"initial payload"
    );
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
}

#[test]
#[ignore = "requires Linux 6.12+, native ext2/3/4 or Btrfs TMPDIR and /dev/shm tmpfs"]
fn foreign_operator_portal_allows_unrelated_archive_work_without_changing_source() {
    let source = tempfile::tempdir().unwrap();
    let operator = tempfile::tempdir_in("/dev/shm").unwrap();
    let portal = operator.path().join("portal");
    std::os::unix::fs::symlink(source.path(), &portal).unwrap();
    std::fs::create_dir(source.path().join("nested")).unwrap();
    let input = source.path().join("nested/file");
    std::fs::write(&input, b"SOURCE through a foreign operator binding").unwrap();
    std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::set_permissions(
        source.path().join("nested"),
        std::fs::Permissions::from_mode(0o2750),
    )
    .unwrap();
    std::os::unix::fs::symlink("nested/file", source.path().join("link")).unwrap();
    let destination = operator.path().join("destination");
    std::fs::create_dir_all(destination.join("nested")).unwrap();
    std::fs::write(destination.join("nested/file"), b"OLD").unwrap();
    let before = stamp(&input);
    let portal_before = stamp(&portal);
    copy(&portal.join("."), &destination, true, &["-a", "--json"]);
    assert_eq!(stamp(&input), before);
    assert_eq!(stamp(&portal), portal_before);
    assert_eq!(
        std::fs::read(destination.join("nested/file")).unwrap(),
        b"SOURCE through a foreign operator binding"
    );
    assert_eq!(
        std::fs::metadata(destination.join("nested"))
            .unwrap()
            .mode()
            & 0o7777,
        0o2750
    );
    assert_eq!(
        std::fs::read_link(destination.join("link")).unwrap(),
        Path::new("nested/file")
    );
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);
    assert_eq!(
        std::fs::read_dir(destination.join("nested"))
            .unwrap()
            .count(),
        1
    );
    // Creating a sibling of the authenticated portal compares names through
    // an O_PATH operator parent, not the readable acquired destination ROOT.
    let pending = operator.path().join("pending/deeper/root");
    copy(&portal.join("."), &pending, true, &["-a", "--json"]);
    assert_eq!(stamp(&input), before);
    assert_eq!(stamp(&portal), portal_before);
    assert_eq!(
        std::fs::read(pending.join("nested/file")).unwrap(),
        b"SOURCE through a foreign operator binding"
    );
}

#[test]
#[ignore = "requires Linux 6.12+, native ext2/3/4 or Btrfs TMPDIR and /dev/shm tmpfs"]
fn foreign_filesystem_followed_selected_removal_retires_only_the_link() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in("/dev/shm").unwrap();
    let referent = source.path().join("referent");
    let selected = source.path().join("selected");
    let output = destination.path().join("copy");
    std::fs::write(&referent, b"actual SOURCE input").unwrap();
    std::os::unix::fs::symlink("referent", &selected).unwrap();
    let before = stamp(&referent);
    copy(
        &selected,
        &output,
        false,
        &["-a", "--copy-links", "--remove-source-files", "--json"],
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"actual SOURCE input");
    assert_eq!(std::fs::read(&referent).unwrap(), b"actual SOURCE input");
    assert_eq!(stamp(&referent), before);
    assert!(!selected.try_exists().unwrap());
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
}
