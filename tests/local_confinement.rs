#![cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output};

fn sync(source: &Path, destination: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(format!("{}/", source.display()))
        .arg(destination)
        .args(flags)
        .output()
        .unwrap()
}
#[test]
fn direct_tree_copy_creates_a_disjoint_destination_but_not_a_nested_one() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let source = base.join("source");
    std::fs::create_dir_all(source.join("sub")).unwrap();
    std::fs::write(source.join("sub/file"), b"source bytes").unwrap();
    std::os::unix::fs::symlink("sub/file", source.join("link")).unwrap();
    let directory_time = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    filetime::set_file_mtime(source.join("sub"), directory_time).unwrap();

    let nested = source.join("nested");
    assert!(!sync(&source, &nested, &["-a"]).status.success());
    assert!(!nested.exists());

    let destination = base.join("missing/destination");
    let output = sync(&source, &destination, &["-a"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(destination.join("sub/file")).unwrap(),
        b"source bytes"
    );
    assert_eq!(
        std::fs::read_link(destination.join("link")).unwrap(),
        Path::new("sub/file")
    );

    // Run-owned staging directories must be gone before final directory times.
    let sub = destination.join("sub");
    assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 1);
    assert_eq!(
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&sub).unwrap()),
        directory_time
    );
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);

    // Retiring an OLD hardlink name must not write through to a SOURCE inode.
    let old = destination.join("sub/file");
    let unrelated_source = source.join("untouched");
    std::fs::remove_file(&old).unwrap();
    std::fs::write(&unrelated_source, b"unrelated SOURCE").unwrap();
    std::fs::hard_link(&unrelated_source, &old).unwrap();
    let original = preservation(&unrelated_source);
    let output = sync(&source, &destination, &["-a", "--exclude=untouched"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&old).unwrap(), b"source bytes");
    assert_eq!(
        std::fs::read(&unrelated_source).unwrap(),
        b"unrelated SOURCE"
    );
    assert_eq!(preservation(&unrelated_source), original);
}

#[test]
fn nested_file_copies_do_not_exhaust_low_descriptor_limit() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    let mut names = Vec::new();
    let mut relative = std::path::PathBuf::new();
    // Cross the local batching depth boundary. A shallower batch can keep
    // two complete chains of pinned ancestors open at once.
    for index in 1..=20_u8 {
        relative.push("dir");
        std::fs::create_dir(source.join(&relative)).unwrap();
        let file = relative.join("file");
        std::fs::write(source.join(&file), [index]).unwrap();
        names.push((file, index));
    }
    let output = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 32 || exit 92; exec \"$@\"", "low-fd-copy"])
        .arg(env!("CARGO_BIN_EXE_sy"))
        .args(["-a", "--json"])
        .arg(format!("{}/", source.display()))
        .arg(&destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (file, index) in names {
        assert_eq!(std::fs::read(source.join(&file)).unwrap(), [index]);
        assert_eq!(std::fs::read(destination.join(&file)).unwrap(), [index]);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_name_aliases_cannot_replace_source_or_a_followed_target() {
    for (name, alias) in [("source", "SOURCE"), ("caf\u{e9}", "cafe\u{301}")] {
        for followed in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let data = fixture.path().join(name);
            let destination = fixture.path().join(alias);
            std::fs::write(&data, b"original source bytes").unwrap();
            xattr::set(&data, "user.sy-binding", b"original metadata").unwrap();
            if !destination.exists() {
                continue; // This native volume preserves this spelling distinction.
            }
            assert_eq!(identity(&data), identity(&destination));
            let operand = if followed {
                let link = fixture.path().join("selected");
                std::os::unix::fs::symlink(name, &link).unwrap();
                link
            } else {
                data.clone()
            };
            let before = identity(&data);
            let metadata = preservation(&data);
            let output = Command::new(env!("CARGO_BIN_EXE_sy"))
                .arg(&operand)
                .arg(&destination)
                .args(["--ignore-times"])
                .args(followed.then_some("--copy-links"))
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "native alias was admitted: {name:?} -> {alias:?}, followed={followed}"
            );
            assert_eq!(identity(&data), before);
            assert_eq!(preservation(&data), metadata);
            assert_eq!(std::fs::read(&data).unwrap(), b"original source bytes");
            assert_eq!(
                xattr::get(&data, "user.sy-binding").unwrap().as_deref(),
                Some(b"original metadata".as_slice())
            );
            if followed {
                assert_eq!(std::fs::read_link(&operand).unwrap(), Path::new(name));
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn pruned_source_admits_copy_update_and_deletion_backups_without_reading_contents() {
    for nonempty in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let opaque = source.join(".git");
        std::fs::create_dir(&opaque).unwrap();
        let hidden = opaque.join("deep/unreadable");
        if nonempty {
            std::fs::create_dir(opaque.join("deep")).unwrap();
            std::fs::write(&hidden, b"protected original").unwrap();
            std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        } else {
            std::fs::set_permissions(&opaque, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let hidden_before = nonempty.then(|| std::fs::metadata(&hidden).unwrap());
        let before = std::fs::symlink_metadata(&opaque).unwrap();
        std::fs::write(source.join("new"), b"new file").unwrap();
        std::fs::write(source.join("updated"), b"new replacement bytes").unwrap();
        std::fs::write(destination.join("updated"), b"old bytes").unwrap();
        std::fs::write(destination.join("deleted"), b"deleted OLD").unwrap();
        let backup = fixture.path().join("backup");
        let output = sync(
            &source,
            &destination,
            &[
                "--delete",
                "--force-delete",
                "--backup",
                "--backup-dir",
                backup.to_str().unwrap(),
                "--exclude-vcs",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(destination.join("new")).unwrap(), b"new file");
        assert_eq!(
            std::fs::read(destination.join("updated")).unwrap(),
            b"new replacement bytes"
        );
        assert!(!destination.join("deleted").exists());
        assert!(!destination.join(".git").exists());
        assert_eq!(
            std::fs::read(backup.join("updated~")).unwrap(),
            b"old bytes"
        );
        assert_eq!(
            std::fs::read(backup.join("deleted~")).unwrap(),
            b"deleted OLD"
        );
        let after = std::fs::symlink_metadata(&opaque).unwrap();
        assert_eq!(
            (
                after.ino(),
                after.nlink(),
                after.mode(),
                after.mtime(),
                after.mtime_nsec(),
                after.ctime(),
                after.ctime_nsec()
            ),
            (
                before.ino(),
                before.nlink(),
                before.mode(),
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec()
            )
        );
        assert_eq!(std::fs::read(source.join("new")).unwrap(), b"new file");
        assert_eq!(
            std::fs::read(source.join("updated")).unwrap(),
            b"new replacement bytes"
        );
        std::fs::set_permissions(opaque, std::fs::Permissions::from_mode(0o700)).unwrap();
        if let Some(before) = hidden_before {
            let after = std::fs::metadata(&hidden).unwrap();
            assert_eq!(
                (
                    after.ino(),
                    after.mode(),
                    after.nlink(),
                    after.mtime(),
                    after.mtime_nsec(),
                    after.ctime(),
                    after.ctime_nsec()
                ),
                (
                    before.ino(),
                    before.mode(),
                    before.nlink(),
                    before.mtime(),
                    before.mtime_nsec(),
                    before.ctime(),
                    before.ctime_nsec()
                )
            );
            std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(hidden).unwrap(), b"protected original");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn off_path_operator_links_are_protected_from_replacement_deletion_and_timestamps() {
    for effect in ["replace", "delete", "timestamp"] {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("physical");
        let destination = fixture.path().join("operator");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("a-first"), b"SOURCE").unwrap();
        let original = destination.join("link");
        std::os::unix::fs::symlink(&source, &original).unwrap();
        let flags = match effect {
            "replace" => {
                std::fs::write(source.join("link"), b"replacement").unwrap();
                vec!["-j1"]
            }
            "delete" => vec!["-j1", "--delete", "--force-delete"],
            "timestamp" => {
                std::os::unix::fs::symlink(&source, source.join("link")).unwrap();
                let time = filetime::FileTime::from_unix_time(100, 123);
                filetime::set_symlink_file_times(source.join("link"), time, time).unwrap();
                vec!["-j1", "-t"]
            }
            _ => unreachable!(),
        };
        let state = || {
            let stat = std::fs::symlink_metadata(&original).unwrap();
            (
                stat.ino(),
                stat.nlink(),
                stat.mtime(),
                stat.mtime_nsec(),
                stat.ctime(),
                stat.ctime_nsec(),
            )
        };
        let before = state();
        let output = sync(&original, &destination, &flags);
        assert!(
            !output.status.success(),
            "{effect} modified original operator LINK"
        );
        assert!(
            !destination.join("a-first").exists(),
            "{effect} escaped complete preflight"
        );
        assert_eq!(state(), before);
        assert_eq!(std::fs::read_link(&original).unwrap(), source);
        assert_eq!(std::fs::read(source.join("a-first")).unwrap(), b"SOURCE");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn guarded_hardlink_groups_fit_low_fd_budget_without_per_member_pins() {
    use std::os::unix::process::CommandExt;

    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    let mut originals = Vec::new();
    let member_counts = [8, 128, 8];
    for (group, members) in member_counts.into_iter().enumerate() {
        let original = source.join(format!("g{group}-0"));
        std::fs::write(&original, [group as u8]).unwrap();
        for member in 1..members {
            std::fs::hard_link(&original, source.join(format!("g{group}-{member}"))).unwrap();
        }
        originals.push(identity(&original));
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
    command
        .arg(format!("{}/", source.display()))
        .arg(&destination)
        .args(["-H", "--json"]);
    // SAFETY: the child performs only setrlimit before exec; no allocation,
    // locks, or access to parent state occurs in the post-fork hook.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 32,
                rlim_max: 32,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (group, before) in originals.into_iter().enumerate() {
        assert_eq!(identity(&source.join(format!("g{group}-0"))), before);
        let expected = identity(&destination.join(format!("g{group}-0")));
        assert_eq!(expected.2, member_counts[group] as u64);
        for member in 0..member_counts[group] {
            let path = destination.join(format!("g{group}-{member}"));
            assert_eq!(identity(&path), expected);
            assert_eq!(std::fs::read(path).unwrap(), [group as u8]);
        }
    }
    assert_eq!(
        std::fs::read_dir(destination).unwrap().count(),
        member_counts.iter().sum::<usize>()
    );
}

fn refused(output: Output) {
    assert!(
        !output.status.success(),
        "unexpected success: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("overlapping local source and destination"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn identity(path: &Path) -> (u64, u64, u64, i64, i64) {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    (
        metadata.dev(),
        metadata.ino(),
        metadata.nlink(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}
// Reading or retiring another hardlink may change atime/nlink/ctime, but must
// not change this original binding, its bytes, or preservation-relevant state.
fn preservation(path: &Path) -> (u64, u64, u32, u32, u32, u64, i64, i64) {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    (
        metadata.dev(),
        metadata.ino(),
        metadata.mode(),
        metadata.uid(),
        metadata.gid(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    )
}

fn directories(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let source = root.join("source");
    let destination = root.join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    (source, destination)
}

#[test]
fn source_root_inside_destination_is_not_delete_authority() {
    let fixture = tempfile::tempdir().unwrap();
    let destination = fixture.path();
    let source = destination.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("input"), b"SOURCE input").unwrap();
    let before = identity(&source.join("input"));
    refused(sync(&source, destination, &["--delete", "--force-delete"]));
    assert_eq!(
        std::fs::read(source.join("input")).unwrap(),
        b"SOURCE input"
    );
    assert_eq!(identity(&source.join("input")), before);
    assert!(
        !destination.join("input").exists(),
        "unrelated copy preceded admission"
    );
}

#[test]
fn backup_cannot_overwrite_an_excluded_original_source_name() {
    for symlink_replacement in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        if symlink_replacement {
            std::os::unix::fs::symlink("literal", source.join("a")).unwrap();
        } else {
            std::fs::write(source.join("a"), b"replacement source bytes").unwrap();
        }
        std::fs::write(source.join("a~"), b"protected SOURCE").unwrap();
        std::fs::write(destination.join("a"), b"OLD").unwrap();
        let before = identity(&source.join("a~"));
        refused(
            Command::new(env!("CARGO_BIN_EXE_sy"))
                .arg(format!("{}/", source.display()))
                .arg(&destination)
                .args(["--exclude", "a~", "--backup", "--backup-dir"])
                .arg(&source)
                .output()
                .unwrap(),
        );
        assert_eq!(
            std::fs::read(source.join("a~")).unwrap(),
            b"protected SOURCE"
        );
        assert_eq!(identity(&source.join("a~")), before);
        assert_eq!(std::fs::read(destination.join("a")).unwrap(), b"OLD");
    }
}

#[test]
fn excluded_source_directory_does_not_admit_destination_writes() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path();
    let destination = source.join("dest");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(source.join("input"), b"SOURCE").unwrap();
    let before = identity(&destination);
    refused(sync(source, &destination, &["--exclude", "dest/"]));
    assert_eq!(identity(&destination), before);
    assert!(!destination.join("input").exists());
}

#[test]
fn retiring_an_omitted_source_hardlink_preserves_its_data_and_metadata() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    std::fs::write(source.join("target"), b"replacement source bytes").unwrap();
    std::fs::write(source.join("protected"), b"protected SOURCE bytes").unwrap();
    std::fs::hard_link(source.join("protected"), destination.join("target")).unwrap();
    let before = preservation(&source.join("protected"));
    let output = sync(&source, &destination, &["--exclude", "protected"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(preservation(&source.join("protected")), before);
    assert_eq!(
        std::fs::metadata(source.join("protected")).unwrap().nlink(),
        1
    );
    assert_eq!(
        std::fs::read(source.join("protected")).unwrap(),
        b"protected SOURCE bytes"
    );
    assert_eq!(
        std::fs::read(destination.join("target")).unwrap(),
        b"replacement source bytes"
    );
}

#[test]
fn delete_only_plan_retires_a_distinct_alias_without_writing_source() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    for root in [&source, &destination] {
        std::fs::write(root.join("keep"), b"same").unwrap();
    }
    std::fs::write(source.join("protected"), b"SOURCE").unwrap();
    std::fs::hard_link(source.join("protected"), destination.join("stale")).unwrap();
    let before = preservation(&source.join("protected"));
    let output = sync(
        &source,
        &destination,
        &[
            "--size-only",
            "--exclude",
            "protected",
            "--delete",
            "--force-delete",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(preservation(&source.join("protected")), before);
    assert_eq!(
        std::fs::metadata(source.join("protected")).unwrap().nlink(),
        1
    );
    assert_eq!(std::fs::read(source.join("protected")).unwrap(), b"SOURCE");
    assert!(!destination.join("stale").exists());
    assert_eq!(std::fs::read(destination.join("keep")).unwrap(), b"same");
}

#[cfg(target_os = "macos")]
#[test]
fn directory_time_only_plan_preserves_source_and_finalizes_after_children() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    for root in [&source, &destination] {
        std::fs::create_dir(root.join("dir")).unwrap();
    }
    std::fs::write(source.join("dir/file"), b"SOURCE bytes").unwrap();
    std::fs::write(destination.join("dir/file"), b"OLD").unwrap();
    let stamp = filetime::FileTime::from_unix_time(1234, 567_890_123);
    filetime::set_file_mtime(source.join("dir"), stamp).unwrap();
    let before = [
        identity(&source),
        identity(&source.join("dir")),
        identity(&source.join("dir/file")),
    ];
    let result = sync(&source, &destination, &["-t"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read(destination.join("dir/file")).unwrap(),
        b"SOURCE bytes"
    );
    let directory = std::fs::metadata(destination.join("dir")).unwrap();
    assert_eq!(
        (directory.mtime(), directory.mtime_nsec()),
        (1234, 567_890_123)
    );
    assert_eq!(
        [
            identity(&source),
            identity(&source.join("dir")),
            identity(&source.join("dir/file"))
        ],
        before
    );
    assert_eq!(
        std::fs::read_dir(destination.join("dir")).unwrap().count(),
        1
    );
}

#[test]
fn directory_setter_only_plan_is_admitted_before_finalization() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    for root in [&source, &destination] {
        std::fs::create_dir(root.join("dir")).unwrap();
    }
    std::fs::set_permissions(source.join("dir"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(
        destination.join("dir"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let before = identity(&destination.join("dir"));
    let source_before = identity(&source.join("dir"));
    let output = sync(&source, &destination, &["-p"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = identity(&destination.join("dir"));
    assert_eq!((after.0, after.1, after.2), (before.0, before.1, before.2));
    assert_eq!(
        std::fs::metadata(destination.join("dir")).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(identity(&source.join("dir")), source_before);
    assert_eq!(
        std::fs::metadata(source.join("dir")).unwrap().mode() & 0o777,
        0o700
    );
}

#[test]
fn directory_policy_cannot_change_an_off_path_original_operator_ancestor() {
    let fixture = tempfile::tempdir().unwrap();
    let physical = fixture.path().join("physical");
    let source = physical.join("root");
    let operator = fixture.path().join("operator");
    std::fs::create_dir_all(source.join("operator")).unwrap();
    std::fs::create_dir(&operator).unwrap();
    std::fs::set_permissions(
        source.join("operator"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::set_permissions(&operator, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(source.join("a-file"), b"SOURCE").unwrap();
    std::os::unix::fs::symlink(&physical, operator.join("alias")).unwrap();
    let before = identity(&operator);
    let source_before = identity(&source.join("a-file"));
    refused(sync(&operator.join("alias/root"), fixture.path(), &["-p"]));
    assert_eq!(identity(&operator), before);
    assert_eq!(std::fs::metadata(&operator).unwrap().mode() & 0o777, 0o755);
    assert_eq!(identity(&source.join("a-file")), source_before);
    assert!(
        !fixture.path().join("a-file").exists(),
        "whole-plan admission must precede copies"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn selected_apfs_leaf_copies_and_independent_old_backup_use_native_admission() {
    for same_parent in [false, true] {
        for changed_old in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("foo");
            std::fs::write(&source, b"selected SOURCE bytes").unwrap();
            let target = if same_parent {
                fixture.path().join("bar")
            } else {
                let directory = fixture.path().join("destination");
                std::fs::create_dir(&directory).unwrap();
                directory.join("bar")
            };
            if changed_old {
                std::fs::write(&target, b"OLD").unwrap();
                std::fs::write(target.with_file_name("bar~"), b"previous backup").unwrap();
            }
            let before = identity(&source);
            let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
            command.arg(&source).arg(&target);
            if changed_old {
                command.arg("--backup");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"selected SOURCE bytes");
            assert_eq!(identity(&source), before);
            if changed_old {
                assert_eq!(
                    std::fs::read(target.with_file_name("bar~")).unwrap(),
                    b"OLD"
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn selected_followed_file_copies_and_backs_up_without_changing_link_or_target() {
    for changed_old in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let outside = fixture.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let target = outside.join("data");
        let selected = source.join("selected");
        let output_path = destination.join("output");
        std::fs::write(&target, b"operator-selected target bytes").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        if changed_old {
            std::fs::write(&output_path, b"OLD").unwrap();
        }
        let before = [identity(&selected), identity(&target)];
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(&selected)
            .arg(&output_path)
            .args(["--copy-links"]);
        if changed_old {
            command.arg("--backup");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(&output_path).unwrap(),
            b"operator-selected target bytes"
        );
        assert_eq!([identity(&selected), identity(&target)], before);
        assert_eq!(std::fs::read_link(&selected).unwrap(), target);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"operator-selected target bytes"
        );
        if changed_old {
            assert_eq!(std::fs::read(destination.join("output~")).unwrap(), b"OLD");
        }
        assert_eq!(
            std::fs::read_dir(&destination).unwrap().count(),
            1 + usize::from(changed_old)
        );
    }
}

#[test]
fn copied_followed_file_removal_retires_only_selected_link() {
    for backup in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let target = fixture.path().join("actual-input");
        let selected = source.join("selected");
        let output = destination.join("output");
        std::fs::write(&target, b"captured input").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        if backup {
            std::fs::write(&output, b"OLD").unwrap();
        }
        let before = identity(&target);
        let result = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(&selected)
            .arg(&output)
            .args(["--copy-links", "--remove-source-files"])
            .args(backup.then_some("--backup"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(std::fs::symlink_metadata(&selected).is_err());
        assert_eq!(identity(&target), before);
        assert_eq!(std::fs::read(&target).unwrap(), b"captured input");
        assert_eq!(std::fs::read(&output).unwrap(), b"captured input");
        if backup {
            assert_eq!(std::fs::read(destination.join("output~")).unwrap(), b"OLD");
        }
    }
}

#[test]
fn followed_source_removal_preserves_retained_data_backups_and_preview() {
    for scenario in ["absent", "backup", "pending", "checksum", "preview"] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let target = fixture.path().join("target");
        let selected = source.join("selected");
        let output = if scenario == "pending" {
            destination.join("missing/output")
        } else {
            destination.join("output")
        };
        std::fs::write(&target, b"selected DATA").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        if matches!(scenario, "backup" | "checksum") {
            std::fs::write(
                &output,
                if scenario == "checksum" {
                    b"selected DATA".as_slice()
                } else {
                    b"OLD".as_slice()
                },
            )
            .unwrap();
        }
        let originals = [identity(&selected), identity(&target)];
        let old = output
            .exists()
            .then(|| (identity(&output), std::fs::read(&output).unwrap()));
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(&selected)
            .arg(&output)
            .args(["--copy-links", "--remove-source-files"]);
        match scenario {
            "backup" => {
                command.arg("--backup");
            }
            "checksum" => {
                // Exercise the unchanged receipt, not a timestamp update.
                command.args(["--checksum", "--no-times"]);
            }
            "preview" => {
                command.arg("--dry-run");
            }
            _ => {}
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{scenario}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(identity(&target), originals[1]);
        assert_eq!(std::fs::read(&target).unwrap(), b"selected DATA");
        if scenario == "preview" {
            assert_eq!(identity(&selected), originals[0]);
            assert_eq!(std::fs::read_link(&selected).unwrap(), target);
            assert!(!output.exists());
            assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
        } else {
            assert!(std::fs::symlink_metadata(&selected).is_err());
            assert_eq!(std::fs::read(&output).unwrap(), b"selected DATA");
            if scenario == "checksum" {
                let (before, bytes) = old.unwrap();
                assert_eq!(identity(&output), before);
                assert_eq!(std::fs::read(&output).unwrap(), bytes);
            }
            if scenario == "backup" {
                assert_eq!(std::fs::read(destination.join("output~")).unwrap(), b"OLD");
            }
            assert_eq!(
                std::fs::read_dir(&destination).unwrap().count(),
                if scenario == "backup" { 2 } else { 1 }
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn source_removal_follow_policy_keeps_regular_and_skipped_bindings_distinct() {
    for followed in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let selected = source.join("selected");
        let target = fixture.path().join("target");
        let output = destination.join("output");
        if followed {
            std::fs::write(&target, b"SOURCE DATA").unwrap();
            std::os::unix::fs::symlink(&target, &selected).unwrap();
            std::fs::write(&output, b"kept OLD").unwrap();
        } else {
            std::fs::write(&selected, b"SOURCE DATA").unwrap();
        }
        let original = identity(&selected);
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(&selected)
            .arg(&output)
            .args(["--copy-links", "--remove-source-files"]);
        if followed {
            command.arg("--ignore-existing");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        if followed {
            assert_eq!(identity(&selected), original);
            assert_eq!(std::fs::read_link(&selected).unwrap(), target);
            assert_eq!(std::fs::read(&target).unwrap(), b"SOURCE DATA");
            assert_eq!(std::fs::read(&output).unwrap(), b"kept OLD");
        } else {
            assert!(!selected.exists());
            assert_eq!(std::fs::read(&output).unwrap(), b"SOURCE DATA");
        }
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn forward_file_follow_copies_and_backs_up_without_adopting_physical_aliases() {
    // Darwin BENEATH is not rename-safe; API presence is not parent support.
    for (target, bridge, unsupported_parent) in [
        ("dir/bridge", "deeper/data", false),
        ("./dir/./bridge", "./deeper/./data", false),
        (".//dir///.//bridge", ".//deeper///.//data", false),
        ("dir/../dir/bridge", "../dir/deeper/data", true),
        ("{ROOT}/dir/bridge", "{ROOT}/dir/deeper/data", false),
        ("dir/bridge", "{ROOT}/.//dir///deeper/data", false),
        ("{ROOT}/.//dir///bridge", "deeper/data", false),
        ("{FD_ROOT}/dir/bridge", "{FD_ROOT}/dir/deeper/data", false),
    ] {
        for target_alias in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let (source, destination) = directories(fixture.path());
            for root in [&source, &destination] {
                std::fs::create_dir_all(root.join("dir/deeper")).unwrap();
            }
            std::fs::write(source.join("dir/deeper/data"), b"SOURCE DATA").unwrap();
            let relative_operand = target.contains("{FD_ROOT}");
            let native_address = source.canonicalize().unwrap();
            let target = target
                .replace("{ROOT}", source.to_str().unwrap())
                .replace("{FD_ROOT}", native_address.to_str().unwrap());
            let bridge = bridge
                .replace("{ROOT}", source.to_str().unwrap())
                .replace("{FD_ROOT}", native_address.to_str().unwrap());
            std::os::unix::fs::symlink(&target, source.join("entry")).unwrap();
            std::os::unix::fs::symlink(&bridge, source.join("dir/bridge")).unwrap();
            let names = ["entry", "dir/bridge", "dir/deeper/data"];
            for name in names {
                if target_alias && name == "entry" {
                    std::fs::hard_link(source.join("dir/deeper/data"), destination.join(name))
                        .unwrap();
                } else {
                    std::fs::write(destination.join(name), format!("OLD {name}")).unwrap();
                }
            }
            let source_originals = names.map(|name| identity(&source.join(name)));
            let data_before = preservation(&source.join("dir/deeper/data"));
            let old = names.map(|name| identity(&destination.join(name)));
            let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
            command
                .current_dir(fixture.path())
                .arg(if relative_operand {
                    "source/".to_string()
                } else {
                    format!("{}/", source.display())
                });
            let output = command
                .arg(&destination)
                .args(["--copy-links", "--ignore-times", "--backup"])
                // Retiring OLD aliases changes the source inode ctime/nlink.
                // Keep this custody test outside concurrent source read windows.
                .args(target_alias.then_some("-j1"))
                .output()
                .unwrap();
            let case = || {
                format!("target={target:?}, bridge={bridge:?}, hardlinked_old={target_alias}, relative_operand={relative_operand}")
            };
            if unsupported_parent {
                assert!(
                    !output.status.success(),
                    "unqualified native parent traversal must refuse: {}",
                    case()
                );
                assert_eq!(names.map(|name| identity(&destination.join(name))), old);
                for name in names {
                    assert!(!destination.join(format!("{name}~")).exists());
                }
            } else {
                assert!(
                    output.status.success(),
                    "{}: {}",
                    case(),
                    String::from_utf8_lossy(&output.stderr)
                );
                for name in names {
                    assert_eq!(
                        std::fs::read(destination.join(name)).unwrap(),
                        b"SOURCE DATA",
                        "{}: {name}",
                        case()
                    );
                    assert!(!std::fs::symlink_metadata(destination.join(name))
                        .unwrap()
                        .file_type()
                        .is_symlink());
                    assert_eq!(
                        std::fs::read(destination.join(format!("{name}~"))).unwrap(),
                        if target_alias && name == "entry" {
                            b"SOURCE DATA".to_vec()
                        } else {
                            format!("OLD {name}").into_bytes()
                        }
                    );
                }
            }
            for (index, name) in names.iter().enumerate() {
                if *name != "dir/deeper/data" || !target_alias || unsupported_parent {
                    assert_eq!(identity(&source.join(name)), source_originals[index]);
                }
            }
            assert_eq!(preservation(&source.join("dir/deeper/data")), data_before);
            assert_eq!(
                std::fs::read(source.join("dir/deeper/data")).unwrap(),
                b"SOURCE DATA"
            );
            assert_eq!(
                std::fs::read_link(source.join("entry"))
                    .unwrap()
                    .as_os_str(),
                Path::new(&target).as_os_str()
            );
            assert_eq!(
                std::fs::read_link(source.join("dir/bridge"))
                    .unwrap()
                    .as_os_str(),
                Path::new(&bridge).as_os_str()
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn sibling_file_follow_copies_and_backs_up_with_physical_source_protection() {
    for (target_alias, chain) in [(false, false), (true, false), (false, true), (true, true)] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let target = source.join("target");
        let link = source.join("link");
        std::fs::write(&target, b"SOURCE DATA").unwrap();
        xattr::set(&target, "user.sy-sibling", b"original").unwrap();
        let mut source_names = vec!["link", "target"];
        let first_target = if chain {
            std::os::unix::fs::symlink("target", source.join("middle")).unwrap();
            source_names.push("middle");
            "middle"
        } else {
            "target"
        };
        std::os::unix::fs::symlink(first_target, &link).unwrap();
        std::fs::write(destination.join("target"), b"OLD target").unwrap();
        if target_alias {
            std::fs::hard_link(&target, destination.join("link")).unwrap();
        } else {
            std::fs::write(destination.join("link"), b"OLD link").unwrap();
        }
        let originals: Vec<_> = source_names
            .iter()
            .map(|name| identity(&source.join(name)))
            .collect();
        let target_before = preservation(&target);
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(format!("{}/", source.display()))
            .arg(&destination)
            .args(["--copy-links", "--ignore-times", "--backup", "-X"])
            .args(target_alias.then_some("-j1"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for name in &source_names {
            assert_eq!(
                std::fs::read(destination.join(name)).unwrap(),
                b"SOURCE DATA"
            );
            assert_eq!(
                xattr::get(destination.join(name), "user.sy-sibling").unwrap(),
                Some(b"original".to_vec())
            );
            assert!(!std::fs::symlink_metadata(destination.join(name))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert_eq!(
            std::fs::read(destination.join("link~")).unwrap(),
            if target_alias {
                b"SOURCE DATA".as_slice()
            } else {
                b"OLD link".as_slice()
            }
        );
        assert_eq!(
            std::fs::read(destination.join("target~")).unwrap(),
            b"OLD target"
        );
        assert_eq!(
            std::fs::read_dir(&destination).unwrap().count(),
            source_names.len() + 2
        );
        for (index, name) in source_names.iter().enumerate() {
            if *name != "target" || !target_alias {
                assert_eq!(identity(&source.join(name)), originals[index]);
            }
        }
        assert_eq!(preservation(&target), target_before);
        assert_eq!(
            xattr::get(&target, "user.sy-sibling").unwrap(),
            Some(b"original".to_vec())
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(first_target));
        assert_eq!(std::fs::read(&target).unwrap(), b"SOURCE DATA");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn selected_followed_file_preserves_requested_target_metadata() {
    use std::os::macos::fs::MetadataExt as MacMetadataExt;
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    let target = fixture.path().join("target");
    let selected = source.join("selected");
    let output_path = destination.join("output");
    std::fs::write(&target, b"selected DATA").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    filetime::set_file_mtime(
        &target,
        filetime::FileTime::from_unix_time(123, 456_000_000),
    )
    .unwrap();
    xattr::set(&target, "user.sy-follow-preservation", b"target metadata").unwrap();
    #[cfg(feature = "acl")]
    let acl = {
        let mut acl = exacl::getfacl(&target, None).unwrap();
        // SAFETY: getuid has no arguments or preconditions. Use the numeric
        // fixture owner, not an account name requiring NSS remapping.
        let uid = unsafe { libc::getuid() };
        acl.push(exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(&[&target], &acl, None).unwrap();
        exacl::to_string(&exacl::getfacl(&target, None).unwrap()).unwrap()
    };
    let path = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: path is a live NUL-terminated fixture path; UF_HIDDEN neither
    // prevents fixture cleanup nor changes access/inheritance policy.
    assert_eq!(unsafe { libc::chflags(path.as_ptr(), libc::UF_HIDDEN) }, 0);
    std::os::unix::fs::symlink(&target, &selected).unwrap();
    let before = [identity(&selected), identity(&target)];
    let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
    command
        .arg(&selected)
        .arg(&output_path)
        .args(["--copy-links", "-p", "-t", "-X", "-F"]);
    #[cfg(feature = "acl")]
    command.arg("-A");
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&output_path).unwrap(), b"selected DATA");
    let metadata = std::fs::metadata(&output_path).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(
        (metadata.mtime(), metadata.mtime_nsec()),
        (123, 456_000_000)
    );
    assert_eq!(metadata.st_flags() & libc::UF_HIDDEN, libc::UF_HIDDEN);
    assert_eq!(
        xattr::get(&output_path, "user.sy-follow-preservation").unwrap(),
        Some(b"target metadata".to_vec())
    );
    #[cfg(feature = "acl")]
    assert_eq!(
        exacl::to_string(&exacl::getfacl(&output_path, None).unwrap()).unwrap(),
        acl
    );
    assert_eq!([identity(&selected), identity(&target)], before);
    assert_eq!(std::fs::read_link(&selected).unwrap(), target);
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn followed_selected_target_alias_retirement_preserves_source_and_backup_bytes() {
    for backup_slot in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let outside = fixture.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let target = outside.join("data");
        let selected = source.join("selected");
        let output_path = destination.join("output");
        std::fs::write(&target, b"protected target").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        let protected = if backup_slot {
            std::fs::write(&output_path, b"OLD").unwrap();
            destination.join("output~")
        } else {
            output_path.clone()
        };
        std::fs::hard_link(&target, &protected).unwrap();
        let before = (identity(&selected), preservation(&target));
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(&selected)
            .arg(&output_path)
            .args(["--copy-links", "--backup", "--ignore-times"])
            .output()
            .unwrap();
        if !backup_slot {
            refused(output);
            assert_eq!((identity(&selected), preservation(&target)), before);
            assert_eq!(identity(&output_path), identity(&target));
            assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
            continue;
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!((identity(&selected), preservation(&target)), before);
        assert_eq!(std::fs::read(&target).unwrap(), b"protected target");
        assert_eq!(std::fs::read(&output_path).unwrap(), b"protected target");
        assert_ne!(identity(&output_path).1, identity(&target).1);
        assert_eq!(
            std::fs::read(destination.join("output~")).unwrap(),
            if backup_slot {
                b"OLD".as_slice()
            } else {
                b"protected target".as_slice()
            }
        );
        assert_eq!(std::fs::read_link(&selected).unwrap(), target);
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn ordinary_selected_copy_into_existing_directory_is_admitted() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("foo");
    let destination = fixture.path().join("destination");
    std::fs::write(&source, b"SOURCE").unwrap();
    std::fs::create_dir(&destination).unwrap();
    let before = identity(&source);
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(&source)
        .arg(&destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(destination.join("foo")).unwrap(), b"SOURCE");
    assert_eq!(identity(&source), before);
}

#[cfg(target_os = "macos")]
#[test]
fn selected_backup_cannot_replace_source_or_waive_old_reads() {
    for protected_slot in [true, false] {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture
            .path()
            .join(if protected_slot { "bar~" } else { "foo" });
        let target = fixture.path().join("bar");
        std::fs::write(&source, b"SOURCE bytes").unwrap();
        std::fs::write(&target, b"OLD").unwrap();
        if !protected_slot {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o0)).unwrap();
            assert_eq!(
                std::fs::File::open(&target).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        let before = (identity(&source), identity(&target));
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(&source)
            .arg(&target)
            .args(["--backup"])
            .output()
            .unwrap();
        if protected_slot {
            refused(output);
        } else {
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .to_lowercase()
                    .contains("permission denied"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!fixture.path().join("bar~").exists());
        }
        assert_eq!((identity(&source), identity(&target)), before);
        assert_eq!(std::fs::read(&source).unwrap(), b"SOURCE bytes");
    }
}

#[test]
fn selected_source_alias_is_refused_before_source_or_destination_changes() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("foo");
    let target = fixture.path().join("bar");
    std::fs::write(&source, b"SOURCE").unwrap();
    std::fs::hard_link(&source, &target).unwrap();
    let before = identity(&source);
    refused(
        Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(&source)
            .arg(&target)
            .args(["--ignore-times"])
            .output()
            .unwrap(),
    );
    assert_eq!(identity(&source), before);
    assert_eq!(identity(&target), before);
    assert_eq!(std::fs::read(&source).unwrap(), b"SOURCE");
}

#[cfg(target_os = "macos")]
#[test]
fn selected_mode000_source_is_not_a_byte_read_waiver() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("foo");
    let target = fixture.path().join("bar");
    std::fs::write(&source, b"SOURCE").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o0)).unwrap();
    assert_eq!(
        std::fs::File::open(&source).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(&source)
        .arg(&target)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!target.exists());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .to_lowercase()
            .contains("permission denied"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn matching_mode000_hardlink_group_remains_readless() {
    // SAFETY: geteuid has no arguments or side effects.
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "requires an unprivileged runner"
    );
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    for root in [&source, &destination] {
        std::fs::write(root.join("a"), b"same").unwrap();
        std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
        std::fs::set_permissions(root.join("a"), std::fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(
            std::fs::File::open(root.join("a")).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    let before = (
        identity(&source.join("a")),
        identity(&destination.join("a")),
    );
    let output = sync(&source, &destination, &["-H", "--size-only"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        (
            identity(&source.join("a")),
            identity(&destination.join("a"))
        ),
        before
    );
}

#[cfg(target_os = "macos")]
#[test]
fn enumerated_tree_can_retire_an_independent_regular_leaf() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    std::fs::write(source.join("input"), b"SOURCE").unwrap();
    std::fs::write(destination.join("stale"), b"STALE").unwrap();
    let before = identity(&source.join("input"));
    let output = sync(&source, &destination, &["--delete", "--force-delete"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(destination.join("input")).unwrap(), b"SOURCE");
    assert!(!destination.join("stale").exists());
    assert_eq!(identity(&source.join("input")), before);
}

#[cfg(target_os = "macos")]
#[test]
fn fully_enumerated_tree_copies_through_existing_native_parents() {
    for changed_old in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        for root in [&source, &destination] {
            std::fs::create_dir_all(root.join("a/b")).unwrap();
        }
        std::fs::create_dir(source.join("new_empty")).unwrap();
        std::fs::write(source.join("top"), b"top SOURCE").unwrap();
        std::fs::write(source.join("a/b/file"), b"nested SOURCE").unwrap();
        // Omitted leaves still belong to the exact original protection census.
        std::fs::write(source.join("omitted"), b"omitted SOURCE").unwrap();
        let before = [
            identity(&source),
            identity(&source.join("top")),
            identity(&source.join("a/b/file")),
            identity(&source.join("omitted")),
        ];
        if changed_old {
            std::fs::write(destination.join("top"), b"OLD").unwrap();
            std::fs::write(destination.join("a/b/file"), b"OLD").unwrap();
        }
        let output = sync(&source, &destination, &["--exclude", "omitted"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(destination.join("top")).unwrap(),
            b"top SOURCE"
        );
        assert_eq!(
            std::fs::read(destination.join("a/b/file")).unwrap(),
            b"nested SOURCE"
        );
        assert!(destination.join("new_empty").is_dir());
        assert!(!destination.join("omitted").exists());
        assert_eq!(
            [
                identity(&source),
                identity(&source.join("top")),
                identity(&source.join("a/b/file")),
                identity(&source.join("omitted"))
            ],
            before
        );
    }
}

#[test]
fn quickequal_hardlink_topology_repair_is_a_publication_effect() {
    let fixture = tempfile::tempdir().unwrap();
    let (source, destination) = directories(fixture.path());
    std::fs::write(source.join("a"), b"NEW!").unwrap();
    std::fs::hard_link(source.join("a"), source.join("b")).unwrap();
    for name in ["a", "b"] {
        std::fs::write(destination.join(name), b"OLD!").unwrap();
    }
    let before = (
        identity(&destination.join("a")),
        identity(&destination.join("b")),
    );
    let source_before = identity(&source.join("a"));
    let output = sync(&source, &destination, &["-H", "--size-only"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let published = identity(&destination.join("a"));
    assert_eq!(published, identity(&destination.join("b")));
    for old in [before.0, before.1, source_before] {
        assert_ne!(
            (published.0, published.1),
            (old.0, old.1),
            "DATA topology repair owns a fresh inode"
        );
    }
    assert_eq!(std::fs::metadata(destination.join("a")).unwrap().nlink(), 2);
    assert_eq!(std::fs::read(destination.join("a")).unwrap(), b"NEW!");
    assert_eq!(std::fs::read(destination.join("b")).unwrap(), b"NEW!");
    assert_eq!(identity(&source.join("a")), source_before);
    assert_eq!(identity(&source.join("b")), source_before);
    assert_eq!(std::fs::read(source.join("a")).unwrap(), b"NEW!");
}

#[cfg(target_os = "macos")]
#[test]
fn hardlink_publication_backs_up_every_potential_member_using_original_roots() {
    // Topology repair uses SOURCE; coalesced M/E isolation retains OLD. Both
    // publish every member and owe backups even for quick-equal plan entries.
    for retained_external in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        std::fs::write(source.join("a"), b"NEW!").unwrap();
        std::fs::set_permissions(source.join("a"), std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(source.join("a"), source.join("b")).unwrap();
        std::fs::write(destination.join("a"), b"OLD!").unwrap();
        std::fs::set_permissions(
            destination.join("a"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        if retained_external {
            std::fs::hard_link(destination.join("a"), destination.join("b")).unwrap();
        } else {
            std::fs::write(destination.join("b"), b"OLD!").unwrap();
        }
        let outside = fixture.path().join("outside");
        std::fs::hard_link(destination.join("a"), &outside).unwrap();
        let backup = if retained_external {
            let path = fixture.path().join("backup");
            std::fs::create_dir(&path).unwrap();
            path
        } else {
            destination.clone()
        };
        for name in ["a~", "b~"] {
            std::fs::write(backup.join(name), b"previous backup").unwrap();
        }
        let before = identity(&source.join("a"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(format!("{}/", source.display()))
            .arg(&destination)
            .args(["-H", "-p", "--size-only", "--backup"]);
        if retained_external {
            command.arg("--backup-dir").arg(&backup);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(identity(&source.join("a")), before);
        assert_eq!(
            identity(&destination.join("a")),
            identity(&destination.join("b"))
        );
        assert_eq!(std::fs::metadata(destination.join("a")).unwrap().nlink(), 2);
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination.join(name)).unwrap(),
                if retained_external { b"OLD!" } else { b"NEW!" }
            );
            assert_eq!(
                std::fs::read(backup.join(format!("{name}~"))).unwrap(),
                b"OLD!"
            );
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"OLD!");
        assert_eq!(std::fs::metadata(outside).unwrap().mode() & 0o7777, 0o600);
    }
}

#[test]
fn hardlink_groups_and_backups_retire_distinct_source_aliases_without_inode_writes() {
    for backup_slot in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        std::fs::write(source.join("a"), b"NEW!").unwrap();
        std::fs::hard_link(source.join("a"), source.join("b")).unwrap();
        std::fs::write(source.join("protected"), b"KEEP").unwrap();
        std::fs::write(destination.join("a"), b"OLD!").unwrap();
        std::fs::write(destination.join("b"), b"OLD!").unwrap();
        let protected_target = destination.join(if backup_slot { "b~" } else { "b" });
        if !backup_slot {
            std::fs::remove_file(&protected_target).unwrap();
        }
        std::fs::hard_link(source.join("protected"), &protected_target).unwrap();
        let before = (
            identity(&source.join("a")),
            preservation(&source.join("protected")),
        );
        let mut flags = vec!["-H", "--size-only", "--exclude", "protected"];
        if backup_slot {
            flags.push("--backup");
        }
        let output = sync(&source, &destination, &flags);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            (
                identity(&source.join("a")),
                preservation(&source.join("protected"))
            ),
            before
        );
        assert_eq!(std::fs::read(source.join("protected")).unwrap(), b"KEEP");
        assert_eq!(
            std::fs::metadata(source.join("protected")).unwrap().nlink(),
            1
        );
        // Repairing separate quick-equal destination inodes uses the canonical
        // SOURCE bytes; only an already-coalesced group can retain OLD bytes.
        for name in ["a", "b"] {
            assert_eq!(std::fs::read(source.join(name)).unwrap(), b"NEW!");
            assert_eq!(std::fs::read(destination.join(name)).unwrap(), b"NEW!");
            let backup = destination.join(format!("{name}~"));
            if backup_slot {
                assert_eq!(std::fs::read(backup).unwrap(), b"OLD!");
            } else {
                assert!(!backup.exists());
            }
        }
        let a = identity(&destination.join("a"));
        let b = identity(&destination.join("b"));
        assert_eq!((a.0, a.1, a.2), (b.0, b.1, 2));
        assert_eq!(
            std::fs::read_dir(&destination).unwrap().count(),
            if backup_slot { 4 } else { 2 }
        );
    }
}

#[test]
fn every_local_mode_refuses_tree_overlap_before_mutation_including_preview() {
    let modes: &[&[&str]] = &[
        &[],
        &["-a"],
        &["--delete", "--force-delete"],
        &["--backup"],
        &["-H"],
        &["-L"],
        &["--remove-source-files"],
        &[
            "-H",
            "-L",
            "--backup",
            "--delete",
            "--force-delete",
            "--remove-source-files",
        ],
    ];
    for flags in modes {
        for preview in [false, true] {
            for relationship in ["same", "inside-source", "enclosing-source"] {
                let fixture = tempfile::tempdir().unwrap();
                let source = fixture.path().join("source");
                std::fs::create_dir(&source).unwrap();
                std::fs::write(source.join("file"), b"SOURCE").unwrap();
                std::fs::hard_link(source.join("file"), source.join("alias")).unwrap();
                let destination = match relationship {
                    "same" => source.clone(),
                    "inside-source" => source.join("missing/destination"),
                    _ => fixture.path().to_path_buf(),
                };
                let before = identity(&source.join("file"));
                let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
                command
                    .arg(format!("{}/", source.display()))
                    .arg(&destination)
                    .args(*flags);
                if preview {
                    command.arg("--dry-run");
                }
                refused(command.output().unwrap());
                assert_eq!(
                    identity(&source.join("file")),
                    before,
                    "{flags:?} {relationship}"
                );
                assert_eq!(std::fs::read(source.join("file")).unwrap(), b"SOURCE");
                assert_eq!(std::fs::read_dir(&source).unwrap().count(), 2);
                assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 1);
            }
        }
    }
}

#[test]
fn backup_directory_overlap_is_refused_before_parent_creation_or_preview() {
    for preview in [false, true] {
        for location in ["source", "source/missing/backup", ".", "alias/missing"] {
            let fixture = tempfile::tempdir().unwrap();
            let (source, destination) = directories(fixture.path());
            std::fs::write(source.join("file"), b"SOURCE").unwrap();
            std::fs::write(destination.join("file"), b"OLD").unwrap();
            std::os::unix::fs::symlink(&source, fixture.path().join("alias")).unwrap();
            let before = identity(&source.join("file"));
            let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
            command
                .arg(format!("{}/", source.display()))
                .arg(&destination)
                .args(["--backup", "--backup-dir"])
                .arg(fixture.path().join(location));
            if preview {
                command.arg("--dry-run");
            }
            refused(command.output().unwrap());
            assert_eq!(identity(&source.join("file")), before);
            assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"OLD");
            assert_eq!(std::fs::read_dir(&source).unwrap().count(), 1);
            assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        }
    }
}

#[test]
fn selected_self_sync_is_refused_in_every_mode_but_siblings_are_allowed() {
    let modes: &[&[&str]] = &[
        &[],
        &["--delete", "--force-delete"],
        &["--backup"],
        &["-H"],
        &["-L"],
        &["--remove-source-files"],
        &["--dry-run"],
    ];
    for flags in modes {
        for alias in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("source");
            let destination = fixture.path().join("alias");
            std::fs::write(&source, b"SOURCE").unwrap();
            std::fs::hard_link(&source, &destination).unwrap();
            let before = identity(&source);
            refused(
                Command::new(env!("CARGO_BIN_EXE_sy"))
                    .arg(&source)
                    .arg(if alias { &destination } else { &source })
                    .args(*flags)
                    .output()
                    .unwrap(),
            );
            assert_eq!(identity(&source), before);
            assert_eq!(identity(&destination), before);
        }
    }
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("copy");
    std::fs::write(&source, b"SOURCE").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(&source)
        .arg(&destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(destination).unwrap(), b"SOURCE");
}

#[test]
fn disjoint_directory_syntax_source_aliases_preserve_the_original_tree() {
    for (suffix, pending) in [("/", false), ("/.", true)] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let source = root.join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(root.join("links")).unwrap();
        std::fs::write(source.join("file"), b"SOURCE").unwrap();
        let alias = root.join("alias");
        let hop = root.join("links/hop");
        std::os::unix::fs::symlink("links/hop", &alias).unwrap();
        std::os::unix::fs::symlink("../source", &hop).unwrap();
        let destination = root.join("output");
        if !pending {
            std::fs::create_dir(&destination).unwrap();
            std::fs::write(destination.join("file"), b"OLD").unwrap();
        }
        let before = [&alias, &hop, &source, &source.join("file")].map(|path| identity(path));
        for preview in [true, false] {
            let output = Command::new(env!("CARGO_BIN_EXE_sy"))
                .arg(format!("{}{suffix}", alias.display()))
                .arg(&destination)
                .args(["-a", "--backup"])
                .args(preview.then_some("--dry-run"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            if preview && pending {
                assert!(!destination.exists());
            } else if preview {
                assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"OLD");
                assert!(!destination.join("file~").exists());
            } else {
                assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"SOURCE");
                if !pending {
                    assert_eq!(std::fs::read(destination.join("file~")).unwrap(), b"OLD");
                }
            }
            assert_eq!(
                [&alias, &hop, &source, &source.join("file")].map(|path| identity(path)),
                before
            );
        }
    }
}

#[test]
fn a_hidden_source_lookup_link_inside_a_write_root_is_refused() {
    for (backup, preview) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let write_root = if backup {
            let backup_root = fixture.path().join("backup");
            std::fs::create_dir(&backup_root).unwrap();
            backup_root
        } else {
            destination.clone()
        };
        let link = fixture.path().join("alias");
        let hop = write_root.join("hop");
        std::os::unix::fs::symlink(&hop, &link).unwrap();
        std::os::unix::fs::symlink(&source, &hop).unwrap();
        std::fs::write(source.join("file"), b"SOURCE").unwrap();
        std::fs::write(destination.join("file"), b"OLD").unwrap();
        let before = [
            identity(&link),
            identity(&hop),
            identity(&source.join("file")),
        ];
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(format!("{}/", link.display()))
            .arg(&destination)
            .args(["-a", "--delete", "--force-delete"])
            .args(preview.then_some("--dry-run"));
        if backup {
            command.arg("--backup-dir").arg(&write_root);
        }
        refused(command.output().unwrap());
        assert_eq!(
            [
                identity(&link),
                identity(&hop),
                identity(&source.join("file"))
            ],
            before
        );
        assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"OLD");
        assert!(!write_root.join("file~").exists());
    }
}

#[test]
fn followed_root_link_is_compared_with_its_derived_output_not_its_container() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let container = root.join("container");
    let data = container.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("file"), b"SOURCE").unwrap();
    let disjoint = root.join("via");
    let overlapping = root.join("data");
    std::os::unix::fs::symlink(&data, &disjoint).unwrap();
    std::os::unix::fs::symlink(&data, &overlapping).unwrap();
    let before = [
        identity(&data.join("file")),
        identity(&disjoint),
        identity(&overlapping),
    ];

    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(["-aL", "--checksum"])
        .arg(&disjoint)
        .arg(&container)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read(container.join("via/file")).unwrap(),
        b"SOURCE"
    );

    refused(
        Command::new(env!("CARGO_BIN_EXE_sy"))
            .args(["-aL", "--delete", "--force-delete"])
            .arg(&overlapping)
            .arg(&container)
            .output()
            .unwrap(),
    );
    assert_eq!(std::fs::read(data.join("file")).unwrap(), b"SOURCE");
    assert_eq!(
        [
            identity(&data.join("file")),
            identity(&disjoint),
            identity(&overlapping)
        ],
        before
    );
}

#[test]
fn selected_follow_cannot_replace_an_intermediate_source_link() {
    for backup in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        let data = source.join("data");
        let selected = source.join("link");
        let output = destination.join("output");
        let hop = if backup {
            std::fs::write(&output, b"OLD").unwrap();
            destination.join("output~")
        } else {
            output.clone()
        };
        std::fs::write(&data, b"SOURCE").unwrap();
        std::os::unix::fs::symlink(&hop, &selected).unwrap();
        std::os::unix::fs::symlink(&data, &hop).unwrap();
        for preview in [true, false] {
            refused(
                Command::new(env!("CARGO_BIN_EXE_sy"))
                    .args(["--copy-links", "--ignore-times"])
                    .args(
                        backup
                            .then_some(["--backup", "--backup-mode=simple"])
                            .into_iter()
                            .flatten(),
                    )
                    .args(preview.then_some("--dry-run"))
                    .arg(&selected)
                    .arg(&output)
                    .output()
                    .unwrap(),
            );
            assert_eq!(std::fs::read_link(&hop).unwrap(), data);
            assert_eq!(std::fs::read(&selected).unwrap(), b"SOURCE");
            if backup {
                assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
            }
        }
    }
}

#[test]
fn copy_links_does_not_discard_a_directory_required_target_suffix() {
    for target in ["file", "file/", "file/."] {
        let fixture = tempfile::tempdir().unwrap();
        let (source, destination) = directories(fixture.path());
        std::fs::write(source.join("file"), b"SOURCE").unwrap();
        std::os::unix::fs::symlink(target, source.join("link")).unwrap();
        let output = sync(&source, &destination, &["--copy-links"]);
        if target == "file" {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(std::fs::read(destination.join("link")).unwrap(), b"SOURCE");
        } else {
            assert_eq!(
                std::fs::metadata(source.join("link"))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::ENOTDIR)
            );
            assert!(
                !output.status.success(),
                "copied invalid target {target}: {output:?}"
            );
            assert!(std::fs::symlink_metadata(destination.join("link")).is_err());
            let output = sync(&source, &destination, &["--links=preserve"]);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                std::fs::read_link(destination.join("link"))
                    .unwrap()
                    .as_os_str(),
                target
            );
        }
    }
}

#[test]
fn selected_siblings_under_an_ancestor_alias_remain_disjoint() {
    let fixture = tempfile::tempdir().unwrap();
    let physical = fixture.path().join("physical");
    let alias = fixture.path().join("alias");
    std::fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, &alias).unwrap();
    std::fs::write(physical.join("source"), b"SOURCE").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(alias.join("source"))
        .arg(physical.join("copy"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(physical.join("copy")).unwrap(), b"SOURCE");
    assert_eq!(std::fs::read(physical.join("source")).unwrap(), b"SOURCE");
    assert_eq!(std::fs::read_link(alias).unwrap(), physical);
}

#[test]
fn selected_followed_backup_directory_protects_both_link_and_data_scope() {
    for backup_in_source in [false, true] {
        for preview in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let (source, destination) = directories(fixture.path());
            let outside = fixture.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            let data = outside.join("data");
            std::fs::write(&data, b"SOURCE").unwrap();
            let selected = source.join("selected");
            std::os::unix::fs::symlink(&data, &selected).unwrap();
            let output = destination.join("output");
            std::fs::write(&output, b"OLD").unwrap();
            let before = (identity(&selected), identity(&data));
            let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
            command
                .arg(&selected)
                .arg(&output)
                .args(["-L", "--backup", "--backup-dir"])
                .arg(if backup_in_source { &source } else { &outside });
            if preview {
                command.arg("--dry-run");
            }
            refused(command.output().unwrap());
            assert_eq!((identity(&selected), identity(&data)), before);
            assert_eq!(std::fs::read(output).unwrap(), b"OLD");
            assert_eq!(std::fs::read_dir(&source).unwrap().count(), 1);
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        }
    }
}
