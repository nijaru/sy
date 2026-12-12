//! CLI integration with only the external SSH transport substituted.
//! Authentication/configuration behavior belongs in real OpenSSH tests.

#![cfg(all(unix, feature = "ssh"))]

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

#[cfg(all(feature = "acl", any(target_os = "linux", target_os = "macos")))]
#[path = "remote_cli/acl_principals.rs"]
mod acl_principals;

#[path = "remote_cli/directory_access.rs"]
mod directory_access;

#[path = "remote_cli/write_failure.rs"]
mod write_failure;

#[tokio::test]
async fn default_client_window_respects_the_peers_low_fd_limit() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path_with_limit(fixture.path(), Some(32));
    let source = fixture.path().join("source");
    std::fs::create_dir(&source).unwrap();
    for index in 0..1_200_u32 {
        std::fs::write(
            source.join(format!("file-{index:05}")),
            index.to_le_bytes().repeat(256),
        )
        .unwrap();
    }
    for direction in ["push", "pull"] {
        let destination = fixture.path().join(direction);
        let (src, dst) = if direction == "push" {
            (
                format!("{}/", source.display()),
                format!("test-peer:{}", destination.display()),
            )
        } else {
            (
                format!("test-peer:{}/", source.display()),
                destination.display().to_string(),
            )
        };
        copy(src.as_ref(), dst.as_ref(), &["-a"], &search_path).await;
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1_200);
        for index in 0..1_200_u32 {
            let name = format!("file-{index:05}");
            let expected = index.to_le_bytes().repeat(256);
            assert_eq!(std::fs::read(source.join(&name)).unwrap(), expected);
            assert_eq!(std::fs::read(destination.join(&name)).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn remote_roots_and_filenames_survive_cli_dispatch_in_both_directions() {
    let fixture = tempfile::TempDir::new().unwrap();
    let search_path = ssh_path(fixture.path());
    // APFS rejects non-UTF-8 names; Linux exercises the raw-byte contract.
    let name = if cfg!(target_os = "linux") {
        OsString::from_vec(b"file-\xff".to_vec())
    } else {
        OsString::from("file-日 space")
    };
    let root_name = if cfg!(target_os = "linux") {
        OsString::from_vec(b"remote-\xfe".to_vec())
    } else {
        OsString::from("remote-日 space ' ; $")
    };

    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        let local = scope.join("local");
        let remote = scope.join(&root_name);
        let (source, destination) = if pull {
            (&remote, &local)
        } else {
            (&local, &remote)
        };
        std::fs::create_dir_all(source).unwrap();
        std::fs::write(source.join(&name), b"native path content").unwrap();
        for directory in ["left", "right"] {
            std::fs::create_dir(source.join(directory)).unwrap();
            std::fs::write(source.join(directory).join(&name), directory.as_bytes()).unwrap();
        }
        let mut remote_arg = OsString::from("test-peer:");
        remote_arg.push(&remote);
        let mut source_arg = if pull {
            remote_arg.clone()
        } else {
            local.as_os_str().to_owned()
        };
        source_arg.push("/");
        let destination_arg = if pull {
            local.as_os_str().to_owned()
        } else {
            remote_arg
        };

        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read(destination.join(&name)).unwrap(),
            b"native path content"
        );

        // Size changes force replacement without mtime sleeps. Two equal
        // basenames in different directories must not share a backup slot.
        std::fs::write(source.join(&name), b"changed native path content").unwrap();
        for directory in ["left", "right"] {
            std::fs::write(source.join(directory).join(&name), b"changed content").unwrap();
        }
        copy(
            &source_arg,
            &destination_arg,
            &["--backup", "--backup-dir=backups"],
            &search_path,
        )
        .await;
        let mut backup_name = name.clone();
        backup_name.push("~");
        assert_eq!(
            std::fs::read(destination.join("backups").join(&backup_name)).unwrap(),
            b"native path content"
        );
        for directory in ["left", "right"] {
            assert_eq!(
                std::fs::read(
                    destination
                        .join("backups")
                        .join(directory)
                        .join(&backup_name)
                )
                .unwrap(),
                directory.as_bytes()
            );
        }
    }
}

#[tokio::test]
async fn remote_selection_checksum_and_absent_preview_follow_shared_cli_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("keep.bin"), b"original").unwrap();
    std::fs::write(source.join("small.bin"), b"x").unwrap();
    std::fs::write(source.join("large.bin"), [b'x'; 17]).unwrap();
    std::fs::write(source.join("excluded.tmp"), b"excluded").unwrap();
    std::fs::create_dir(source.join("ignored")).unwrap();
    std::fs::write(source.join("ignored/hidden.bin"), b"hidden").unwrap();
    std::os::unix::fs::symlink("keep.bin", source.join("link.bin")).unwrap();
    let flags = [
        "--include=*.bin",
        "--exclude=ignored/",
        "--exclude=*.tmp",
        "--min-size=4",
        "--max-size=16",
        "--links=skip",
    ];

    for pull in [true, false] {
        std::fs::write(source.join("keep.bin"), b"original").unwrap();
        let destination = fixture
            .path()
            .join(if pull { "pull/nested" } else { "push/nested" });
        let mut source_arg = source.as_os_str().to_os_string();
        let mut destination_arg = destination.as_os_str().to_os_string();
        let remote = if pull {
            &mut source_arg
        } else {
            &mut destination_arg
        };
        let mut address = OsString::from("test-peer:");
        address.push(&*remote);
        *remote = address;
        source_arg.push("/");
        let mut preview_flags = flags.to_vec();
        preview_flags.extend(["--dry-run", "--json"]);
        let preview = copy(&source_arg, &destination_arg, &preview_flags, &search_path).await;
        let summary = std::str::from_utf8(&preview.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["type"] == "summary")
            .expect("dry-run JSON summary missing");
        assert_eq!(summary["files_created"], 1);
        assert!(!destination.parent().unwrap().exists());
        assert_eq!(std::fs::read(source.join("keep.bin")).unwrap(), b"original");

        copy(&source_arg, &destination_arg, &flags, &search_path).await;
        assert_eq!(
            std::fs::read(destination.join("keep.bin")).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        let observed_time = std::fs::metadata(source.join("keep.bin"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::File::open(destination.join("keep.bin"))
            .unwrap()
            .set_modified(observed_time)
            .unwrap();
        let preview_existing =
            copy(&source_arg, &destination_arg, &preview_flags, &search_path).await;
        assert!(std::str::from_utf8(&preview_existing.stdout)
            .unwrap()
            .lines()
            .any(|line| {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                event["type"] == "summary" && event["files_skipped"] == 1
            }));
        assert_eq!(
            std::fs::read(destination.join("keep.bin")).unwrap(),
            b"original"
        );
        // Same size AND timestamps: --checksum must compare content, not silently
        // use quick equality or refuse an otherwise supported synchronization.
        std::fs::write(source.join("keep.bin"), b"modified").unwrap();
        let modified = std::fs::metadata(source.join("keep.bin"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::File::open(destination.join("keep.bin"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let mut checksum_flags = flags.to_vec();
        checksum_flags.push("--checksum");
        copy(&source_arg, &destination_arg, &checksum_flags, &search_path).await;
        assert_eq!(
            std::fs::read(destination.join("keep.bin")).unwrap(),
            b"modified"
        );
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(source.join("ignored/hidden.bin")).unwrap(),
            b"hidden"
        );
    }
}

#[tokio::test]
async fn transferred_file_times_default_on_and_allow_opt_out_in_every_direction() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let old = filetime::FileTime::from_unix_time(1_600_000_000, 123_456_000);
    for direction in ["local", "local-stream", "push", "pull"] {
        for (label, time_flag) in [
            ("default", None),
            ("explicit", Some("-t")),
            ("off", Some("--no-times")),
        ] {
            let scope = fixture.path().join(format!("{direction}-{label}"));
            let source = scope.join("source");
            let destination = scope.join("destination");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::create_dir(&destination).unwrap();
            for name in ["create", "update", "replace"] {
                let file = source.join(name);
                std::fs::write(&file, b"selected source bytes").unwrap();
                filetime::set_file_mtime(file, old).unwrap();
            }
            std::fs::write(destination.join("update"), b"old").unwrap();
            std::os::unix::fs::symlink("absent", destination.join("replace")).unwrap();
            let remote = |path: &std::path::Path| {
                let mut operand = OsString::from("test-peer:");
                operand.push(path);
                operand
            };
            let mut source_operand = if direction == "pull" {
                remote(&source)
            } else {
                source.as_os_str().to_owned()
            };
            // Local operands use rsync's explicit contents spelling.
            source_operand.push("/");
            let destination_operand = if direction == "push" {
                remote(&destination)
            } else {
                destination.as_os_str().to_owned()
            };
            let before = std::time::SystemTime::now() - Duration::from_secs(2);
            let mut flags: Vec<_> = time_flag.into_iter().collect();
            if direction == "local-stream" {
                flags.push("--bwlimit=1M");
            }
            copy(&source_operand, &destination_operand, &flags, &search_path).await;
            let after = std::time::SystemTime::now() + Duration::from_secs(2);
            for name in ["create", "update", "replace"] {
                let file = destination.join(name);
                assert_eq!(std::fs::read(&file).unwrap(), b"selected source bytes");
                let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
                if time_flag != Some("--no-times") {
                    assert_eq!(
                        filetime::FileTime::from_system_time(modified),
                        old,
                        "{direction}: {name}"
                    );
                } else {
                    assert!(
                        modified >= before && modified <= after,
                        "{direction}: {name} inherited a source/old timestamp: {modified:?}"
                    );
                }
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &std::fs::metadata(source.join(name)).unwrap()
                    ),
                    old
                );
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "acl"))]
#[tokio::test]
async fn acl_only_refresh_uses_native_mode_in_every_direction() {
    use std::os::unix::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for direction in ["local", "push", "pull"] {
        let scope = fixture.path().join(direction);
        let source = scope.join("source");
        let destination = scope.join("destination");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let mut entries = exacl::from_mode(0o640);
        entries.push(exacl::AclEntry::allow_user(
            "12345",
            exacl::Perm::READ | exacl::Perm::WRITE,
            exacl::Flag::empty(),
        ));
        entries.push(exacl::AclEntry::allow_mask(
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        let cases = [
            ("different-mode", 0o640, 0o600),
            ("equal-mode", 0o640, 0o640),
            ("special-bits", 0o4640, 0o2640),
        ];
        for (name, source_mode, destination_mode) in cases {
            let source_file = source.join(name);
            let destination_file = destination.join(name);
            // Quick equality deliberately does not imply equal bytes. ACL-only
            // refresh must preserve OLD destination bytes and inode identity.
            std::fs::write(&source_file, b"source").unwrap();
            std::fs::write(&destination_file, b"target").unwrap();
            exacl::setfacl(&[&source_file], &entries, None).unwrap();
            std::fs::set_permissions(&source_file, std::fs::Permissions::from_mode(source_mode))
                .unwrap();
            std::fs::set_permissions(
                &destination_file,
                std::fs::Permissions::from_mode(destination_mode),
            )
            .unwrap();
            for file in [&source_file, &destination_file] {
                filetime::set_file_mtime(
                    file,
                    filetime::FileTime::from_unix_time(1_600_000_000, 123),
                )
                .unwrap();
            }
        }
        let before = cases.map(|(name, ..)| std::fs::metadata(destination.join(name)).unwrap());
        let remote = |path: &std::path::Path| {
            let mut operand = OsString::from("test-peer:");
            operand.push(path);
            operand
        };
        let mut source_operand = if direction == "pull" {
            remote(&source)
        } else {
            source.as_os_str().to_owned()
        };
        source_operand.push("/");
        let destination_operand = if direction == "push" {
            remote(&destination)
        } else {
            destination.as_os_str().to_owned()
        };
        copy(&source_operand, &destination_operand, &["-A"], &search_path).await;
        for ((name, source_mode, _), before) in cases.into_iter().zip(before) {
            let file = destination.join(name);
            let after = std::fs::metadata(&file).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            assert_eq!(after.mode() & 0o7777, source_mode);
            assert_eq!(std::fs::read(&file).unwrap(), b"target");
            assert_eq!(
                exacl::getfacl(&file, None).unwrap(),
                exacl::getfacl(source.join(name), None).unwrap()
            );
            assert_eq!(std::fs::read(source.join(name)).unwrap(), b"source");
            assert_eq!(
                std::fs::metadata(source.join(name)).unwrap().mode() & 0o7777,
                source_mode
            );
        }
    }
}

#[cfg(all(target_os = "linux", feature = "acl"))]
#[tokio::test]
async fn acl_permissions_cover_data_retained_groups_and_directory_finalization() {
    use std::os::unix::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for direction in ["local", "push", "pull"] {
        for explicit_permissions in [false, true] {
            let scope = fixture
                .path()
                .join(format!("{direction}-{explicit_permissions}"));
            let source = scope.join("source");
            let destination = scope.join("destination");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::create_dir(&destination).unwrap();
            for (name, bytes) in [
                ("update", b"source payload".as_slice()),
                ("create", b"new".as_slice()),
                ("shared", b"source".as_slice()),
                ("group-a", b"source".as_slice()),
            ] {
                std::fs::write(source.join(name), bytes).unwrap();
            }
            std::fs::hard_link(source.join("group-a"), source.join("group-b")).unwrap();
            std::fs::create_dir(source.join("directory")).unwrap();
            std::fs::write(source.join("directory/child"), b"child").unwrap();
            let mut entries = exacl::from_mode(0o640);
            entries.push(exacl::AclEntry::allow_user(
                "12345",
                exacl::Perm::READ | exacl::Perm::WRITE,
                exacl::Flag::empty(),
            ));
            entries.push(exacl::AclEntry::allow_mask(
                exacl::Perm::READ,
                exacl::Flag::empty(),
            ));
            for name in ["update", "create", "shared", "group-a", "directory/child"] {
                let path = source.join(name);
                exacl::setfacl(&[&path], &entries, None).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o4640)).unwrap();
            }
            let mut directory_entries = exacl::from_mode(0o750);
            directory_entries.push(exacl::AclEntry::allow_user(
                "12345",
                exacl::Perm::READ | exacl::Perm::EXECUTE,
                exacl::Flag::empty(),
            ));
            directory_entries.push(exacl::AclEntry::allow_mask(
                exacl::Perm::READ | exacl::Perm::EXECUTE,
                exacl::Flag::empty(),
            ));
            exacl::setfacl(&[&source.join("directory")], &directory_entries, None).unwrap();
            std::fs::set_permissions(
                source.join("directory"),
                std::fs::Permissions::from_mode(0o2750),
            )
            .unwrap();
            for (name, bytes) in [
                ("update", b"old".as_slice()),
                ("shared", b"target"),
                ("group-a", b"target"),
            ] {
                let path = destination.join(name);
                std::fs::write(&path, bytes).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o2600)).unwrap();
                xattr::set(&path, "user.retained", b"OLD metadata").unwrap();
            }
            std::fs::hard_link(destination.join("group-a"), destination.join("group-b")).unwrap();
            let outside_shared = scope.join("outside-shared");
            let outside_group = scope.join("outside-group");
            std::fs::hard_link(destination.join("shared"), &outside_shared).unwrap();
            std::fs::hard_link(destination.join("group-a"), &outside_group).unwrap();
            std::fs::create_dir(destination.join("directory")).unwrap();
            std::fs::set_permissions(
                destination.join("directory"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            let names = [
                "update",
                "create",
                "shared",
                "group-a",
                "group-b",
                "directory",
                "directory/child",
            ];
            for name in names {
                for root in [&source, &destination] {
                    let path = root.join(name);
                    if path.exists() {
                        filetime::set_file_mtime(
                            path,
                            filetime::FileTime::from_unix_time(1_600_000_000, 123),
                        )
                        .unwrap();
                    }
                }
            }
            let source_before = names.map(|name| std::fs::metadata(source.join(name)).unwrap());
            let (mut source_operand, destination_operand) = if direction == "local" {
                (
                    source.as_os_str().to_owned(),
                    destination.as_os_str().to_owned(),
                )
            } else {
                operands(&source, &destination, direction == "pull")
            };
            source_operand.push("/");
            let flags = if explicit_permissions {
                vec!["-p", "-A", "-H"]
            } else {
                vec!["-A", "-H"]
            };
            copy(&source_operand, &destination_operand, &flags, &search_path).await;
            for ((name, before), expected_bytes) in names.into_iter().zip(source_before).zip([
                Some(b"source payload".as_slice()),
                Some(b"new"),
                Some(b"target"),
                Some(b"target"),
                Some(b"target"),
                None,
                Some(b"child"),
            ]) {
                let source_file = source.join(name);
                let destination_file = destination.join(name);
                let source_after = std::fs::metadata(&source_file).unwrap();
                let destination_after = std::fs::metadata(&destination_file).unwrap();
                assert_eq!(
                    (
                        source_after.dev(),
                        source_after.ino(),
                        source_after.mode(),
                        source_after.nlink(),
                        source_after.ctime(),
                        source_after.ctime_nsec()
                    ),
                    (
                        before.dev(),
                        before.ino(),
                        before.mode(),
                        before.nlink(),
                        before.ctime(),
                        before.ctime_nsec()
                    ),
                    "SOURCE changed: {direction}: {name}"
                );
                assert_eq!(
                    destination_after.mode() & 0o7777,
                    before.mode() & 0o7777,
                    "{direction}: {name}"
                );
                assert_eq!(
                    exacl::getfacl(&destination_file, None).unwrap(),
                    exacl::getfacl(&source_file, None).unwrap(),
                    "{direction}: {name}"
                );
                if let Some(bytes) = expected_bytes {
                    assert_eq!(
                        std::fs::read(&destination_file).unwrap(),
                        bytes,
                        "{direction}: {name}"
                    );
                }
            }
            let group_a = std::fs::metadata(destination.join("group-a")).unwrap();
            let group_b = std::fs::metadata(destination.join("group-b")).unwrap();
            assert_eq!(
                (group_a.dev(), group_a.ino(), group_a.nlink()),
                (group_b.dev(), group_b.ino(), 2)
            );
            for (name, outside) in [("shared", outside_shared), ("group-a", outside_group)] {
                let old = std::fs::metadata(&outside).unwrap();
                let new = std::fs::metadata(destination.join(name)).unwrap();
                assert_ne!((old.dev(), old.ino()), (new.dev(), new.ino()));
                assert_eq!(old.mode() & 0o7777, 0o2600);
                assert_eq!(std::fs::read(&outside).unwrap(), b"target");
                assert_eq!(
                    xattr::get(destination.join(name), "user.retained").unwrap(),
                    Some(b"OLD metadata".to_vec())
                );
            }
            // Satisfied metadata and group topology must not churn inode/ctime.
            let retained = ["shared", "group-a", "group-b"];
            let before = retained.map(|name| std::fs::metadata(destination.join(name)).unwrap());
            copy(&source_operand, &destination_operand, &flags, &search_path).await;
            for (name, before) in retained.into_iter().zip(before) {
                let after = std::fs::metadata(destination.join(name)).unwrap();
                assert_eq!(
                    (after.dev(), after.ino(), after.ctime(), after.ctime_nsec()),
                    (
                        before.dev(),
                        before.ino(),
                        before.ctime(),
                        before.ctime_nsec()
                    ),
                    "{direction}: repeated {name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn planned_backup_outputs_survive_mirror_deletion_in_every_direction() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for direction in ["local", "push", "pull"] {
        for layout in ["same-parent", "redirected", "redundant"] {
            let redirected = layout != "same-parent";
            let directory = if layout == "redundant" {
                "backups//./nested"
            } else {
                "backups"
            };
            let scope = fixture.path().join(format!("{direction}-{layout}"));
            let source = scope.join("source");
            let destination = scope.join("destination");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::create_dir_all(destination.join("old")).unwrap();
            std::fs::write(source.join("keep"), b"new source bytes").unwrap();
            std::fs::write(destination.join("keep"), b"old").unwrap();
            std::fs::write(destination.join("old/child"), b"deleted old bytes").unwrap();
            let backup = if redirected {
                destination.join(directory)
            } else {
                destination.clone()
            };
            std::fs::create_dir_all(&backup).unwrap();
            std::fs::write(backup.join("keep~"), b"previous backup").unwrap();
            let (mut source_operand, destination_operand) = if direction == "local" {
                (
                    source.as_os_str().to_owned(),
                    destination.as_os_str().to_owned(),
                )
            } else {
                operands(&source, &destination, direction == "pull")
            };
            source_operand.push("/");
            let mut flags = vec![
                "--backup",
                "--delete",
                if redirected {
                    "--max-delete=2"
                } else {
                    "--max-delete=1"
                },
            ];
            if redirected {
                flags.push(if layout == "redundant" {
                    "--backup-dir=backups//./nested"
                } else {
                    "--backup-dir=backups"
                });
            }
            flags.push("--dry-run");
            copy(&source_operand, &destination_operand, &flags, &search_path).await;
            assert_eq!(
                std::fs::read(destination.join("old/child")).unwrap(),
                b"deleted old bytes"
            );
            assert_eq!(
                std::fs::read(backup.join("keep~")).unwrap(),
                b"previous backup"
            );
            flags.pop();
            copy(&source_operand, &destination_operand, &flags, &search_path).await;
            assert_eq!(
                std::fs::read(destination.join("keep")).unwrap(),
                b"new source bytes"
            );
            assert_eq!(std::fs::read(backup.join("keep~")).unwrap(), b"old");
            assert_eq!(
                std::fs::read(backup.join("old/child~")).unwrap(),
                b"deleted old bytes"
            );
            assert!(!destination.join("old/child").exists());
            assert_eq!(destination.join("old").exists(), !redirected);
            assert_eq!(
                std::fs::read(source.join("keep")).unwrap(),
                b"new source bytes"
            );
        }
    }
}

fn operands(
    source: &std::path::Path,
    destination: &std::path::Path,
    pull: bool,
) -> (OsString, OsString) {
    let remote = |path: &std::path::Path| {
        let mut value = OsString::from("test-peer:");
        value.push(path);
        value
    };
    if pull {
        (remote(source), destination.as_os_str().to_owned())
    } else {
        (source.as_os_str().to_owned(), remote(destination))
    }
}

#[tokio::test]
async fn backup_output_cannot_replace_an_unchanged_source_name() {
    for direction in ["local", "push", "pull"] {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let source = fixture.path().join("source");
        let destination = fixture.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("report"), b"new report").unwrap();
        std::fs::write(source.join("pending"), b"new file").unwrap();
        std::fs::write(destination.join("report"), b"old").unwrap();
        for root in [&source, &destination] {
            let kept = root.join("report.bak");
            std::fs::write(&kept, b"unrelated").unwrap();
            filetime::set_file_mtime(kept, filetime::FileTime::from_unix_time(1_600_000_000, 0))
                .unwrap();
        }
        let (mut source, target) = match direction {
            "push" => operands(&source, &destination, false),
            "pull" => operands(&source, &destination, true),
            _ => (source.into_os_string(), destination.as_os_str().to_owned()),
        };
        source.push("/");
        for preview in [true, false] {
            let mut flags = vec!["-a", "--backup", "--backup-mode=simple", "--suffix=.bak"];
            if preview {
                flags.push("--dry-run");
            }
            let output = run_copy(&source, &target, &flags, &search_path).await;
            assert!(!output.status.success(), "{direction}, preview={preview}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains("backup output") && error.contains("report.bak"),
                "{direction}, preview={preview}: {error}"
            );
            assert_eq!(std::fs::read(destination.join("report")).unwrap(), b"old");
            assert_eq!(
                std::fs::read(destination.join("report.bak")).unwrap(),
                b"unrelated"
            );
            assert!(!destination.join("pending").exists());
        }
    }
}

#[tokio::test]
async fn archive_preserves_copied_operand_root() {
    for direction in ["local", "push", "pull"] {
        for layout in ["missing-container", "existing-container", "existing-copy"] {
            let fixture = tempfile::tempdir().unwrap();
            let search_path = ssh_path(fixture.path());
            let source = fixture.path().join("source");
            let container = fixture.path().join("target");
            let copied = container.join("source");
            std::fs::create_dir(&source).unwrap();
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(source.join("data"), b"private content").unwrap();
            let mtime = filetime::FileTime::from_unix_time(1_600_000_000, 123_000_000);
            filetime::set_file_mtime(&source, mtime).unwrap();
            match layout {
                "existing-container" => std::fs::create_dir(&container).unwrap(),
                "existing-copy" => {
                    std::fs::create_dir_all(&copied).unwrap();
                    std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                _ => {}
            }
            let (source_arg, target_arg) = match direction {
                "push" => operands(&source, &container, false),
                "pull" => operands(&source, &container, true),
                _ => (source.into_os_string(), container.into_os_string()),
            };
            copy(&source_arg, &target_arg, &["-a"], &search_path).await;
            let metadata = std::fs::metadata(&copied).unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o700,
                "{direction}, {layout}"
            );
            assert_eq!(
                filetime::FileTime::from_last_modification_time(&metadata),
                mtime,
                "{direction}, {layout}"
            );
            assert_eq!(
                std::fs::read(copied.join("data")).unwrap(),
                b"private content"
            );
        }
    }
}

#[tokio::test]
async fn empty_and_filtered_copied_roots_follow_creation_policy() {
    for direction in ["local", "push", "pull"] {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let source = fixture.path().join("source");
        let dest = fixture.path().join("absent/nested");
        let copied = dest.join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o701)).unwrap();
        let (mut source_arg, dest_arg) = match direction {
            "push" => operands(&source, &dest, false),
            "pull" => operands(&source, &dest, true),
            _ => (source.as_os_str().to_owned(), dest.as_os_str().to_owned()),
        };
        for flags in [&["-a", "--existing"][..], &["-a", "--dry-run"][..]] {
            copy(&source_arg, &dest_arg, flags, &search_path).await;
            assert!(!dest.parent().unwrap().exists(), "{direction}, {flags:?}");
        }
        let rejected = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
            .args([&source_arg, &dest_arg])
            .arg("-X")
            .env("PATH", &search_path)
            .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
            .env("SY_TEST_SSH_LOG", fixture.path().join("extended-attempt"))
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(!rejected.status.success());
        let diagnostic = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            diagnostic.contains("copied directory root"),
            "{direction}: {diagnostic}"
        );
        assert!(!dest.parent().unwrap().exists());

        let mtime = filetime::FileTime::from_unix_time(1_650_000_000, 123_000_000);
        filetime::set_file_mtime(&source, mtime).unwrap();
        copy(&source_arg, &dest_arg, &["-a"], &search_path).await;
        let stat = std::fs::metadata(&copied).unwrap();
        assert_eq!(stat.permissions().mode() & 0o777, 0o701);
        assert_eq!(
            filetime::FileTime::from_last_modification_time(&stat),
            mtime
        );
        assert_eq!(std::fs::read_dir(&copied).unwrap().count(), 0);

        // Empty contents-only copy leaves the chosen operator root alone.
        let previous = filetime::FileTime::from_unix_time(1_610_000_000, 0);
        filetime::set_file_mtime(&dest, previous).unwrap();
        source_arg.push("/");
        copy(&source_arg, &dest_arg, &["-a"], &search_path).await;
        assert_eq!(
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(&dest).unwrap()),
            previous
        );
        source_arg = OsString::from_vec(source_arg.into_vec().strip_suffix(b"/").unwrap().to_vec());

        std::fs::remove_dir(&copied).unwrap();
        std::fs::write(source.join("ignored"), b"not selected").unwrap();
        filetime::set_file_mtime(&source, mtime).unwrap();
        copy(&source_arg, &dest_arg, &["-a", "--exclude=*"], &search_path).await;
        assert_eq!(std::fs::read_dir(&copied).unwrap().count(), 0);
        assert_eq!(
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(&copied).unwrap()),
            mtime
        );
    }
}

#[tokio::test]
async fn copied_operand_root_must_not_follow_derived_link() {
    for direction in ["local", "push", "pull"] {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let source = fixture.path().join("source");
        let container = fixture.path().join("target");
        let foreign = fixture.path().join("other");
        for path in [&source, &container, &foreign] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(source.join("data"), b"new").unwrap();
        std::os::unix::fs::symlink(&foreign, container.join("source")).unwrap();
        let (source_arg, target_arg) = match direction {
            "push" => operands(&source, &container, false),
            "pull" => operands(&source, &container, true),
            _ => (source.into_os_string(), container.as_os_str().to_owned()),
        };
        let output = run_copy(&source_arg, &target_arg, &["-a"], &search_path).await;
        assert!(!output.status.success(), "{direction}");
        assert!(container.join("source").is_symlink(), "{direction}");
        assert_eq!(
            std::fs::read_dir(&foreign).unwrap().count(),
            0,
            "{direction}"
        );

        // The operator's container link is intentional; only the appended
        // child must be opened without following it.
        std::fs::remove_file(container.join("source")).unwrap();
        std::fs::remove_dir(&container).unwrap();
        std::os::unix::fs::symlink(&foreign, &container).unwrap();
        copy(&source_arg, &target_arg, &[], &search_path).await;
        assert_eq!(std::fs::read(foreign.join("source/data")).unwrap(), b"new");
    }
}

#[tokio::test]
async fn directory_moves_refuse_followed_links_before_effects() {
    for push in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let source = fixture.path().join("source");
        let target = fixture.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a"), b"referent").unwrap();
        std::os::unix::fs::symlink("a", source.join("z")).unwrap();
        let (mut source_arg, target_arg) = if push {
            operands(&source, &target, false)
        } else {
            (source.as_os_str().to_owned(), target.as_os_str().to_owned())
        };
        source_arg.push("/");
        for follow in ["--copy-links", "--links=follow"] {
            let log = fixture.path().join("unexpected-launch");
            let output = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
                    .args([&source_arg, &target_arg])
                    .args(["--remove-source-files", "--parallel=1", follow])
                    .env("PATH", &search_path)
                    .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                    .env("SY_TEST_SSH_LOG", &log)
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(!log.exists());
            assert!(!output.status.success());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("cannot be combined"), "push={push}: {error}");
            assert!(!target.exists());
            assert_eq!(std::fs::read(source.join("a")).unwrap(), b"referent");
            assert_eq!(
                std::fs::read_link(source.join("z")).unwrap(),
                std::path::Path::new("a")
            );
        }
    }
}

#[tokio::test]
async fn excluded_selected_file_cannot_delete_its_renamed_target() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("original");
    let destination = fixture.path().join("renamed");
    std::fs::write(&source, b"source").unwrap();
    for pull in [false, true] {
        std::fs::write(&destination, b"keep old").unwrap();
        let (source, target) = operands(&source, &destination, pull);
        copy(
            &source,
            &target,
            &["--delete", "--max-delete=1", "--exclude=original"],
            &search_path,
        )
        .await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep old");
    }
}

#[tokio::test]
async fn invalid_syignore_refuses_local_and_push_mirror_before_effects() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(source.join(".syignore"), b"-\n- protected\n").unwrap();
    std::fs::write(source.join("new"), b"new").unwrap();
    for push in [false, true] {
        for preview in [false, true] {
            std::fs::write(destination.join("protected"), b"keep old").unwrap();
            let source = format!("{}/", source.display());
            let destination_arg = if push {
                format!("test-peer:{}", destination.display())
            } else {
                destination.display().to_string()
            };
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"));
            command
                .args([&source, &destination_arg])
                .args(["--json", "--delete", "--max-delete=1"])
                .env("PATH", &search_path)
                .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                .env("SY_TEST_SSH_LOG", fixture.path().join("ssh-launched"))
                .kill_on_drop(true);
            if preview {
                command.arg("--dry-run");
            }
            let output = tokio::time::timeout(Duration::from_secs(30), command.output())
                .await
                .unwrap()
                .unwrap();
            assert!(!output.status.success(), "push={push}, dry-run={preview}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid rule at line 1"));
            assert_eq!(
                std::fs::read(destination.join("protected")).unwrap(),
                b"keep old"
            );
            assert!(!destination.join("new").exists());
            assert!(!fixture.path().join("ssh-launched").exists());
        }
    }
}

#[tokio::test]
async fn selected_remote_files_bind_original_source_and_actual_destination() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        let source_dir = scope.join("source ; ' $ ");
        let destination_dir = scope.join("destination ; ' $ ");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir(&destination_dir).unwrap();
        let name = if cfg!(target_os = "linux") {
            OsString::from_vec(b"original-\xff".to_vec())
        } else {
            OsString::from("original-日 ; ' $")
        };
        let source = source_dir.join(&name);
        let destination = destination_dir.join("renamed ; ' $");
        std::fs::write(&source, b"first bytes").unwrap();
        // Either sibling would fail a tree scan. Selected work must never
        // enumerate either namespace or authorize sibling deletion.
        assert!(std::process::Command::new("mkfifo")
            .arg(source_dir.join("unsupported"))
            .status()
            .unwrap()
            .success());
        let unreadable = source_dir.join("unreadable");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o0)).unwrap();
        std::fs::write(destination_dir.join("protected-sibling"), b"keep").unwrap();
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"first bytes");
        assert!(!destination_dir.join(&name).exists());
        std::fs::write(&source, b"updated original bytes").unwrap();
        copy(
            &source_arg,
            &destination_arg,
            &["--backup", "--checksum"],
            &search_path,
        )
        .await;
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"updated original bytes"
        );
        assert_eq!(
            std::fs::read(destination_dir.join("renamed ; ' $~")).unwrap(),
            b"first bytes"
        );
        if !pull {
            copy(
                &source_arg,
                &destination_arg,
                &["--delete", "--force-delete"],
                &search_path,
            )
            .await;
        }
        assert_eq!(
            std::fs::read(destination_dir.join("protected-sibling")).unwrap(),
            b"keep"
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"updated original bytes");
        // An operator-selected directory symlink is followed only initially;
        // a selected leaf still keeps its source basename under the held FD.
        let destination_alias = scope.join("destination-alias");
        std::os::unix::fs::symlink(&destination_dir, &destination_alias).unwrap();
        let (source_arg, destination_arg) = operands(&source, &destination_alias, pull);
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read(destination_dir.join(&name)).unwrap(),
            b"updated original bytes"
        );
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[tokio::test]
async fn remote_directory_basename_and_contents_spellings_bind_real_tree_roots() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        for contents in [false, true] {
            let scope = fixture.path().join(format!("{pull}-{contents}"));
            let source = scope.join("tree");
            let destination = scope.join("destination");
            std::fs::create_dir_all(source.join("nested")).unwrap();
            std::fs::write(source.join("nested/file"), b"directory bytes").unwrap();
            let (mut source_arg, destination_arg) = operands(&source, &destination, pull);
            if contents {
                source_arg.push("/");
            }
            copy(
                &source_arg,
                &destination_arg,
                &["--preserve-times"],
                &search_path,
            )
            .await;
            let actual = if contents {
                destination.clone()
            } else {
                destination.join("tree")
            };
            assert_eq!(
                std::fs::read(actual.join("nested/file")).unwrap(),
                b"directory bytes"
            );
            assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
            assert!(!actual.join("tree").exists());
            assert_eq!(
                filetime::FileTime::from_last_modification_time(
                    &std::fs::metadata(source.join("nested")).unwrap()
                ),
                filetime::FileTime::from_last_modification_time(
                    &std::fs::metadata(actual.join("nested")).unwrap()
                )
            );
        }
    }
}

#[tokio::test]
async fn matching_preservation_through_ssh_does_not_touch_the_source() {
    use std::os::unix::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("source");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    let file = source.join("nested/file");
    std::fs::write(&file, b"original source bytes").unwrap();
    xattr::set(&file, "user.sy-idempotent", b"original attribute").unwrap();
    #[cfg(feature = "acl")]
    let original_acls = {
        [&source, &source.join("nested"), &file].map(|path| {
            let mut entries = exacl::getfacl(path, None).unwrap();
            entries.push(exacl::AclEntry::allow_user(
                "1",
                exacl::Perm::READ,
                exacl::Flag::empty(),
            ));
            #[cfg(target_os = "linux")]
            entries.push(exacl::AclEntry::allow_mask(
                exacl::Perm::READ | exacl::Perm::EXECUTE,
                exacl::Flag::empty(),
            ));
            exacl::setfacl(&[path], &entries, None).unwrap();
            exacl::getfacl(path, None).unwrap()
        })
    };
    #[cfg(target_os = "macos")]
    for path in [&source, &source.join("nested"), &file] {
        use std::os::fd::AsRawFd;
        let held = std::fs::File::open(path).unwrap();
        // SAFETY: held is live; this fixture only adds the nonblocking NODUMP flag.
        assert_eq!(
            unsafe { libc::fchflags(held.as_raw_fd(), libc::UF_NODUMP) },
            0
        );
    }
    let observe = || {
        [&source, &source.join("nested"), &file].map(|path| {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            (
                metadata.dev(),
                metadata.ino(),
                metadata.mode(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        })
    };
    let original = observe();
    for pull in [false, true] {
        let (mut source_arg, destination_arg) = operands(&source, &source, pull);
        source_arg.push("/");
        let mut preservation_flags = vec!["-pX", "-ptX"];
        if cfg!(feature = "acl") {
            preservation_flags.push("-pA");
        }
        if cfg!(all(feature = "acl", target_os = "macos")) {
            preservation_flags.push("-pAF");
        }
        for flags in preservation_flags {
            copy(&source_arg, &destination_arg, &[flags], &search_path).await;
            assert_eq!(
                observe(),
                original,
                "equal preservation mutated source metadata"
            );
            #[cfg(feature = "acl")]
            assert_eq!(
                [&source, &source.join("nested"), &file]
                    .map(|path| exacl::getfacl(path, None).unwrap()),
                original_acls
            );
            #[cfg(target_os = "macos")]
            for path in [&source, &source.join("nested"), &file] {
                use std::os::macos::fs::MetadataExt;
                assert_eq!(std::fs::metadata(path).unwrap().st_flags(), libc::UF_NODUMP);
            }
            assert_eq!(std::fs::read(&file).unwrap(), b"original source bytes");
            assert_eq!(
                xattr::get(&file, "user.sy-idempotent").unwrap().unwrap(),
                b"original attribute"
            );
        }
    }
}

#[tokio::test]
async fn destination_directory_syntax_cannot_authorize_leaf_replacement() {
    use std::os::unix::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("source");
    let destination = fixture.path().join("renamed");
    let link = fixture.path().join("leaf-link");
    std::fs::write(&source, b"original source").unwrap();
    std::fs::write(&destination, b"previous destination bytes").unwrap();
    std::os::unix::fs::symlink("renamed", &link).unwrap();
    let observation = |path: &std::path::Path| {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mode(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    let original = [
        observation(&source),
        observation(&destination),
        observation(&link),
    ];
    let log = std::env::split_paths(&search_path)
        .next()
        .unwrap()
        .join("ssh-launches");
    for pull in [false, true] {
        for target in [&destination, &link] {
            for suffix in ["/", "/."] {
                let (source_arg, mut destination_arg) = operands(&source, target, pull);
                destination_arg.push(suffix);
                let output = tokio::time::timeout(
                    Duration::from_secs(15),
                    tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
                        .args([source_arg, destination_arg])
                        .args(["-a", "--quiet"])
                        .env("PATH", &search_path)
                        .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                        .env("SY_TEST_SSH_LOG", &log)
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .expect("directory-syntax refusal stalled")
                .unwrap();
                assert!(
                    !output.status.success(),
                    "directory syntax became leaf replacement"
                );
                assert_eq!(std::fs::read(&source).unwrap(), b"original source");
                assert_eq!(
                    std::fs::read(&destination).unwrap(),
                    b"previous destination bytes"
                );
                assert_eq!(
                    std::fs::read_link(&link).unwrap(),
                    std::path::Path::new("renamed")
                );
                assert_eq!(
                    [
                        observation(&source),
                        observation(&destination),
                        observation(&link)
                    ],
                    original
                );
                assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 4);
            }
        }
    }
}

#[tokio::test]
async fn directory_root_links_honor_explicit_directory_and_local_follow_intent() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let actual = fixture.path().join("real");
    std::fs::create_dir(&actual).unwrap();
    std::fs::write(actual.join("file"), b"original directory bytes").unwrap();
    let alias = fixture.path().join("alias");
    std::os::unix::fs::symlink("real", &alias).unwrap();
    let observed = std::fs::symlink_metadata(&alias).unwrap();
    for (index, (pull, contents, follow)) in [
        (false, true, false),
        (true, true, false),
        (false, false, true),
        (false, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut source = alias.as_os_str().to_owned();
        if contents {
            source.push("/");
        }
        let destination = fixture.path().join(format!("destination-{index}"));
        let (source_arg, destination_arg) =
            operands(std::path::Path::new(&source), &destination, pull);
        copy(
            &source_arg,
            &destination_arg,
            if follow { &["-L"] } else { &[] },
            &search_path,
        )
        .await;
        let root = if contents {
            destination
        } else {
            destination.join("alias")
        };
        assert_eq!(
            std::fs::read(root.join("file")).unwrap(),
            b"original directory bytes"
        );
    }
    // Without directory syntax or --copy-links, the same link stays opaque.
    for pull in [false, true] {
        let destination = fixture
            .path()
            .join(if pull { "opaque-pull" } else { "opaque-push" });
        let (source_arg, destination_arg) = operands(&alias, &destination, pull);
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read_link(destination).unwrap(),
            std::path::Path::new("real")
        );
    }
    let after = std::fs::symlink_metadata(&alias).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        (after.ino(), after.ctime(), after.ctime_nsec()),
        (observed.ino(), observed.ctime(), observed.ctime_nsec())
    );
}

#[tokio::test]
async fn remote_selected_links_are_opaque_and_type_transitions_are_transactional() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        std::fs::create_dir(&scope).unwrap();
        let source = scope.join("source");
        let destination = scope.join("renamed");
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        std::fs::create_dir(scope.join("real-directory")).unwrap();
        std::fs::write(scope.join("real-directory/child"), b"not selected").unwrap();
        for target in ["absent", "source", "other", "real-directory"] {
            if std::fs::symlink_metadata(&source).is_ok() {
                std::fs::remove_file(&source).unwrap();
            }
            std::os::unix::fs::symlink(target, &source).unwrap();
            if target == "other" {
                std::os::unix::fs::symlink("source", scope.join("other")).unwrap();
            }
            // Isolate leaf replacement from destination-directory selection:
            // breaking the preceding source cycle would make the old destination
            // link designate real-directory, correctly selecting that directory.
            if std::fs::symlink_metadata(&destination).is_ok() {
                std::fs::remove_file(&destination).unwrap();
            }
            std::fs::write(&destination, b"old leaf").unwrap();
            copy(&source_arg, &destination_arg, &["--backup"], &search_path).await;
            assert_eq!(std::fs::read(scope.join("renamed~")).unwrap(), b"old leaf");
            assert_eq!(
                std::fs::read_link(&destination).unwrap(),
                std::path::Path::new(target)
            );
            assert_eq!(
                std::fs::read_link(&source).unwrap(),
                std::path::Path::new(target)
            );
        }
        assert_eq!(
            std::fs::read(scope.join("real-directory/child")).unwrap(),
            b"not selected"
        );
        // A directory-designating destination link selects that directory;
        // file-over-link replacement instead needs a nondirectory leaf target.
        std::fs::remove_file(&destination).unwrap();
        std::os::unix::fs::symlink("absent-for-file", &destination).unwrap();
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, b"file replaces opaque link").unwrap();
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"file replaces opaque link"
        );
        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink("absent-again", &source).unwrap();
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read_link(&destination).unwrap(),
            std::path::Path::new("absent-again")
        );
        // Cyclic destination is a leaf, not a directory or its followed target.
        std::fs::remove_file(&destination).unwrap();
        std::os::unix::fs::symlink("renamed", &destination).unwrap();
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read_link(&destination).unwrap(),
            std::path::Path::new("absent-again")
        );
    }
}

#[tokio::test]
async fn remote_selected_directory_spelling_keeps_basename_and_protects_links() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("original");
    std::fs::write(&source, b"selected bytes").unwrap();
    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        std::fs::create_dir(&scope).unwrap();
        let destination = scope.join("missing/nested/");
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        copy(&source_arg, &destination_arg, &["--dry-run"], &search_path).await;
        assert!(!scope.join("missing").exists());
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read(destination.join("original")).unwrap(),
            b"selected bytes"
        );

        for (name, target) in [("dangling", "absent"), ("cycle", "cycle")] {
            let link = scope.join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let destination = scope.join(format!("{name}/"));
            let (source_arg, destination_arg) = operands(&source, &destination, pull);
            let output = run_copy(&source_arg, &destination_arg, &[], &search_path).await;
            assert!(!output.status.success(), "accepted {destination:?}");
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                std::path::Path::new(target)
            );
        }
    }
}

#[tokio::test]
async fn remote_selected_missing_parents_are_acquired_only_for_chosen_create() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        std::fs::create_dir(&scope).unwrap();
        let source = scope.join("source");
        std::fs::write(&source, b"selected bytes").unwrap();
        let selections: &[&[&str]] = &[
            &["--dry-run"],
            &["--exclude=*"],
            &["--min-size=100"],
            &["--max-size=1"],
            &["--existing"],
        ];
        for (index, flags) in selections.iter().enumerate() {
            let parent = scope.join(format!("missing-{index}"));
            let destination = parent.join("nested/renamed");
            let (source_arg, destination_arg) = operands(&source, &destination, pull);
            copy(&source_arg, &destination_arg, flags, &search_path).await;
            assert!(!parent.exists(), "{flags:?} created parents");
        }
        // Metadata-only classification must work on an unreadable regular file
        // when selection excludes reading it (ordinary macOS UID included).
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o0)).unwrap();
        let parent = scope.join("unreadable-preview");
        let (source_arg, destination_arg) = operands(&source, &parent.join("nested/renamed"), pull);
        copy(&source_arg, &destination_arg, &["--dry-run"], &search_path).await;
        assert!(!parent.exists());
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        let destination = scope.join("created/nested/renamed");
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"selected bytes");
        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink("absent", &source).unwrap();
        let parent = scope.join("skipped-link");
        let destination = parent.join("nested/renamed");
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        copy(
            &source_arg,
            &destination_arg,
            &["--links=skip"],
            &search_path,
        )
        .await;
        assert!(!parent.exists());
        copy(&source_arg, &destination_arg, &[], &search_path).await;
        assert_eq!(
            std::fs::read_link(destination).unwrap(),
            std::path::Path::new("absent")
        );
    }
}

#[tokio::test]
async fn bandwidth_cap_is_shared_by_parallel_transfers_in_all_directions() {
    // Four full seconds of payload at 256 KiB/s, less the one-second burst.
    // Only sy paces the data: the CLI and __serve use ordinary process pipes.
    futures::future::join_all(["local", "push", "pull"].map(|direction| async move {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let source = fixture.path().join("source");
        let destination = fixture.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        for index in 0..4 {
            std::fs::write(source.join(index.to_string()), vec![index; 256 * 1024]).unwrap();
        }
        let (mut source_arg, destination_arg) = match direction {
            "push" => operands(&source, &destination, false),
            "pull" => operands(&source, &destination, true),
            _ => (source.into_os_string(), destination.as_os_str().into()),
        };
        source_arg.push("/");
        let output = copy(
            &source_arg,
            &destination_arg,
            &["-j4", "--bwlimit=256KB", "--json", "--perf"],
            &search_path,
        )
        .await;
        let perf = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["type"] == "performance")
            .unwrap();
        let elapsed = perf["transfer_duration_secs"].as_f64().unwrap();
        assert_eq!(perf["bytes_transferred"], 1024 * 1024);
        assert!(
            elapsed >= 2.9,
            "{direction} exceeded the shared rate: 1 MiB in {elapsed:.3}s at 256 KiB/s"
        );
        for index in 0..4 {
            assert!(
                std::fs::read(destination.join(index.to_string())).unwrap()
                    == vec![index; 256 * 1024]
            );
        }
    }))
    .await;
}

#[tokio::test]
async fn paced_ssh_uses_delta_for_mid_sized_bases() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    let mut old = vec![b'a'; 4 * 1024 * 1024];
    for (index, block) in old.as_chunks_mut::<4096>().0.iter_mut().enumerate() {
        block[..4].copy_from_slice(&(index as u32).to_le_bytes());
    }
    let mut updated = old.clone();
    updated[65536..69632].fill(b'b');
    updated.push(b'!');
    std::fs::write(&source, &updated).unwrap();
    for pull in [false, true] {
        let (source, destination_arg) = operands(&source, &destination, pull);
        for paced in [false, true] {
            std::fs::write(&destination, &old).unwrap();
            let mut flags = vec!["--json"];
            if paced {
                flags.push("--bwlimit=4194304");
            }
            let output = copy(&source, &destination_arg, &flags, &search_path).await;
            let event = std::str::from_utf8(&output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|event| event["type"] == "update")
                .expect("expected a file update");
            assert_eq!(event["delta_used"], paced, "pull={pull}");
            let bytes = event["bytes_transferred"].as_u64().unwrap();
            if paced {
                assert!(bytes < 16 * 1024, "pull={pull}: {bytes} literal bytes");
            } else {
                assert_eq!(bytes, updated.len() as u64);
            }
            assert!(std::fs::read(&destination).unwrap() == updated);
        }
    }
}

#[tokio::test]
async fn unreadable_selected_destination_is_replaced_without_old_payload_reads() {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no pointer arguments or side effects.
    assert_ne!(unsafe { libc::geteuid() }, 0);
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        let scope = fixture.path().join(if pull { "pull" } else { "push" });
        std::fs::create_dir(&scope).unwrap();
        let source = scope.join("original");
        let destination = scope.join("renamed");
        // OLD qualifies by size for optional signatures, but mode 000 must
        // select whole bytes rather than fail that optimization request.
        let old_size = sy::engine::file::DEFAULT_DELTA_MIN_SIZE as usize;
        let payload = vec![b'n'; old_size + 1];
        std::fs::write(&source, &payload).unwrap();
        std::fs::write(&destination, vec![b'o'; old_size]).unwrap();
        std::fs::write(scope.join("sibling"), b"untouched").unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(
            std::fs::File::open(&destination).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let source_observation = || {
            let stat = std::fs::metadata(&source).unwrap();
            (
                stat.dev(),
                stat.ino(),
                stat.nlink(),
                stat.len(),
                stat.mode(),
                stat.mtime(),
                stat.mtime_nsec(),
                stat.ctime(),
                stat.ctime_nsec(),
            )
        };
        let before = source_observation();
        let (source_arg, destination_arg) = operands(&source, &destination, pull);
        copy(
            &source_arg,
            &destination_arg,
            &["-p", "--verify=after"],
            &search_path,
        )
        .await;
        assert_eq!(std::fs::read(&destination).unwrap(), payload);
        assert_eq!(std::fs::read(&source).unwrap(), payload);
        assert_eq!(source_observation(), before);
        assert_eq!(std::fs::read(scope.join("sibling")).unwrap(), b"untouched");
    }
}

#[tokio::test]
async fn hardlink_topology_preview_matches_apply_with_backups_and_an_excluded_alias() {
    use std::os::unix::fs::MetadataExt;
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for direction in ["local", "push", "pull"] {
        let source = fixture.path().join(format!("{direction}-src"));
        let dest = fixture.path().join(format!("{direction}-dst"));
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(source.join("a"), b"same data").unwrap();
        std::fs::File::open(source.join("a"))
            .unwrap()
            .set_modified(time)
            .unwrap();
        for name in ["b", "c"] {
            std::fs::hard_link(source.join("a"), source.join(name)).unwrap();
        }
        for name in ["a", "b", "c"] {
            std::fs::write(dest.join(name), b"same data").unwrap();
            std::fs::File::open(dest.join(name))
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
        let inodes =
            || ["a", "b", "c"].map(|name| std::fs::metadata(dest.join(name)).unwrap().ino());
        let before = inodes();
        let src_arg = OsString::from(format!(
            "{}{}/",
            if direction == "pull" {
                "test-peer:"
            } else {
                ""
            },
            source.display()
        ));
        let dest_arg = OsString::from(format!(
            "{}{}",
            if direction == "push" {
                "test-peer:"
            } else {
                ""
            },
            dest.display()
        ));
        let flags = [
            "-aHi",
            "--backup",
            "--backup-mode=simple",
            "--suffix=.bak",
            "--exclude=c",
            "--json",
        ];
        for preview in [true, false] {
            let mut args = flags.to_vec();
            if preview {
                args.push("--dry-run");
            }
            let output = copy(&src_arg, &dest_arg, &args, &search_path).await;
            let summary = std::str::from_utf8(&output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|event| event["type"] == "summary")
                .unwrap();
            assert_eq!(summary["files_updated"], 2, "{direction}/{preview}");
            assert_eq!(summary["files_skipped"], 0, "{direction}/{preview}");
            let after = inodes();
            if preview {
                assert_eq!(before, after);
            } else {
                assert_eq!(after[0], after[1]);
                assert_eq!(before[2], after[2]);
                assert_ne!(after[0], after[2]);
            }
            for name in ["a", "b"] {
                assert_eq!(dest.join(format!("{name}.bak")).exists(), !preview);
            }
            assert!(!dest.join("c.bak").exists());
        }
    }
}

#[tokio::test]
async fn checksum_mirror_preview_matches_apply_for_equal_size_and_mtime() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for direction in ["local", "push", "pull"] {
        let source = fixture.path().join(format!("{direction}-source"));
        let destination = fixture.path().join(format!("{direction}-destination"));
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        for (path, bytes) in [
            (source.join("file"), b"NEW"),
            (destination.join("file"), b"OLD"),
        ] {
            std::fs::write(&path, bytes).unwrap();
            std::fs::File::open(path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
        std::fs::write(source.join("excluded"), b"source").unwrap();
        std::fs::write(destination.join("excluded"), b"protected").unwrap();
        std::fs::write(destination.join("stale"), b"stale").unwrap();
        let source_arg = OsString::from(format!(
            "{}{}/",
            if direction == "pull" {
                "test-peer:"
            } else {
                ""
            },
            source.display()
        ));
        let destination_arg = OsString::from(format!(
            "{}{}",
            if direction == "push" {
                "test-peer:"
            } else {
                ""
            },
            destination.display()
        ));
        let options = [
            "-a",
            "--checksum",
            "--delete",
            "--max-delete=1",
            "--exclude=excluded",
            "--json",
        ];
        for preview in [true, false] {
            let mut args = options.to_vec();
            if preview {
                args.push("--dry-run");
            }
            let output = copy(&source_arg, &destination_arg, &args, &search_path).await;
            let summary = std::str::from_utf8(&output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|event| event["type"] == "summary")
                .unwrap();
            assert_eq!(summary["files_updated"], 1, "{direction}/{preview}");
            assert_eq!(summary["files_deleted"], 1, "{direction}/{preview}");
            assert_eq!(std::fs::read(source.join("file")).unwrap(), b"NEW");
            assert_eq!(
                std::fs::read(destination.join("excluded")).unwrap(),
                b"protected"
            );
            assert_eq!(
                std::fs::read(destination.join("file")).unwrap(),
                if preview { b"OLD" } else { b"NEW" }
            );
            assert_eq!(destination.join("stale").exists(), preview);
        }
    }
}

#[tokio::test]
async fn preview_names_the_selected_destination_like_apply() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for (direction, pull) in [("local", None), ("push", Some(false)), ("pull", Some(true))] {
        let root = fixture.path().join(direction);
        std::fs::create_dir(&root).unwrap();
        let source = root.join("original");
        let destination = root.join("renamed");
        std::fs::write(&source, b"new data").unwrap();
        let (source_arg, destination_arg) = match pull {
            Some(pull) => operands(&source, &destination, pull),
            None => (
                source.clone().into_os_string(),
                destination.clone().into_os_string(),
            ),
        };
        let preview = copy(
            &source_arg,
            &destination_arg,
            &["-n", "-i", "--diff"],
            &search_path,
        )
        .await;
        assert!(!destination.exists());
        let actual = copy(&source_arg, &destination_arg, &["-i"], &search_path).await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"new data");
        for run in [&preview, &actual] {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(
                stderr.lines().any(|line| line == ">f+++++++++ renamed"),
                "{direction}: {stderr}"
            );
        }
        assert!(String::from_utf8_lossy(&preview.stdout).contains("Would create: renamed ("));

        std::fs::write(&source, b"different size").unwrap();
        let preview = copy(
            &source_arg,
            &destination_arg,
            &["-n", "-i", "--diff"],
            &search_path,
        )
        .await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"new data");
        let actual = copy(&source_arg, &destination_arg, &["-i"], &search_path).await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"different size");
        for run in [&preview, &actual] {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(
                stderr.lines().any(|line| line == ">f......... renamed"),
                "{direction}: {stderr}"
            );
        }
        assert!(String::from_utf8_lossy(&preview.stdout).contains("Would update: renamed ("));
    }
}

#[tokio::test]
async fn itemized_mirror_identifies_the_bound_copied_root() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for (direction, pull) in [("local", None), ("push", Some(false)), ("pull", Some(true))] {
        let root = fixture.path().join(direction);
        let source = root.join("source");
        let destination = root.join("container");
        let copied_root = destination.join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&copied_root).unwrap();
        std::fs::write(copied_root.join("stale"), b"delete this").unwrap();
        std::fs::write(destination.join("stale"), b"outside the mirror").unwrap();
        let (source_arg, destination_arg) = match pull {
            Some(pull) => operands(&source, &destination, pull),
            None => (source.into_os_string(), destination.as_os_str().to_owned()),
        };
        let flags = ["-ai", "--delete", "--max-delete=1"];
        let preview = copy(
            &source_arg,
            &destination_arg,
            &[&flags[..], &["-n", "--diff"]].concat(),
            &search_path,
        )
        .await;
        assert!(copied_root.join("stale").exists());
        let diff_header = format!("Diff paths are relative to: {}", copied_root.display());
        assert!(String::from_utf8_lossy(&preview.stdout)
            .lines()
            .any(|line| line == diff_header));
        let actual = copy(&source_arg, &destination_arg, &flags, &search_path).await;
        assert!(!copied_root.join("stale").exists());
        assert!(destination.join("stale").exists());
        let header = format!("Itemized paths are relative to: {}", copied_root.display());
        for run in [&preview, &actual] {
            let stderr = String::from_utf8_lossy(&run.stderr);
            let mut lines = stderr.lines();
            assert!(lines.any(|line| line == header), "{direction}: {stderr}");
            assert!(
                lines.any(|line| line == "*deleting   stale"),
                "{direction}: {stderr}"
            );
        }
    }
}

#[tokio::test]
async fn itemize_reports_copied_root_preservation_without_preview_writes() {
    use std::os::unix::fs::MetadataExt;
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for (direction, pull) in [("local", None), ("push", Some(false)), ("pull", Some(true))] {
        let root = fixture.path().join(direction);
        let source = root.join("source");
        let destination = root.join("container");
        let copied_root = destination.join("source");
        for (path, mode, modified) in [
            (&source, 0o700, 1600000000),
            (&copied_root, 0o755, 1600000100),
        ] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(modified, 0))
                .unwrap();
        }
        let observed = || {
            let metadata = copied_root.metadata().unwrap();
            (metadata.mode() & 0o7777, metadata.mtime())
        };
        let (source_arg, destination_arg) = match pull {
            Some(pull) => operands(&source, &destination, pull),
            None => (source.into_os_string(), destination.into_os_string()),
        };
        let skipped = copy(
            &source_arg,
            &destination_arg,
            &["-ain", "--ignore-existing"],
            &search_path,
        )
        .await;
        assert!(!String::from_utf8_lossy(&skipped.stderr).contains("copied root permissions"));
        assert_eq!(observed(), (0o755, 1600000100));
        let preview = copy(&source_arg, &destination_arg, &["-ain"], &search_path).await;
        assert_eq!(observed(), (0o755, 1600000100));
        let actual = copy(&source_arg, &destination_arg, &["-ai"], &search_path).await;
        assert_eq!(observed(), (0o700, 1600000000));
        for (run, verb) in [(&preview, "Would preserve"), (&actual, "Preserved")] {
            let expected = format!("{verb} copied root permissions and modification time: .");
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(
                stderr.lines().any(|line| line == expected),
                "{direction}: {stderr}"
            );
        }
        std::fs::remove_dir(&copied_root).unwrap();
        let absent = copy(
            &source_arg,
            &destination_arg,
            &["-ain", "--existing"],
            &search_path,
        )
        .await;
        assert!(!String::from_utf8_lossy(&absent.stderr).contains("copied root permissions"));
        assert!(!copied_root.exists());
    }
}

async fn namespace_publication_reports(json: bool) {
    use std::os::unix::fs::MetadataExt;
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for (direction, pull) in [("local", None), ("push", Some(false)), ("pull", Some(true))] {
        let scope = fixture.path().join(direction);
        let source = scope.join("source");
        let destination = scope.join("destination");
        std::fs::create_dir_all(source.join("empty")).unwrap();
        std::os::unix::fs::symlink("first", source.join("link")).unwrap();
        let (mut source_arg, destination_arg) = match pull {
            Some(pull) => operands(&source, &destination, pull),
            None => (
                source.as_os_str().to_owned(),
                destination.as_os_str().to_owned(),
            ),
        };
        source_arg.push("/");
        let mut flags = vec!["-a", "--itemize-changes"];
        if json {
            flags.push("--json");
        }
        let parse_events = |output: &std::process::Output| -> Vec<serde_json::Value> {
            std::str::from_utf8(&output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let created = copy(&source_arg, &destination_arg, &flags, &search_path).await;
        if json {
            let events = parse_events(&created);
            for path in ["empty", "link"] {
                let publications: Vec<_> = events
                    .iter()
                    .filter(|event| event["type"] == "create" && event["path"] == path)
                    .collect();
                assert_eq!(publications.len(), 1, "{direction}: {events:?}");
                assert_eq!(publications[0]["size"], 0);
                assert_eq!(publications[0]["bytes_transferred"], 0);
            }
            assert!(!String::from_utf8_lossy(&created.stderr)
                .lines()
                .any(|line| line.starts_with('>')));
        } else {
            let stderr = String::from_utf8_lossy(&created.stderr);
            for expected in [">d+++++++++ empty", ">L+++++++++ link"] {
                assert!(
                    stderr.lines().any(|line| line == expected),
                    "{direction}: {stderr}"
                );
                assert!(!String::from_utf8_lossy(&created.stdout).contains(expected));
            }
        }
        assert!(std::fs::symlink_metadata(destination.join("empty"))
            .unwrap()
            .is_dir());
        assert_eq!(
            std::fs::read_dir(destination.join("empty"))
                .unwrap()
                .count(),
            0
        );
        assert!(std::fs::symlink_metadata(destination.join("link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(destination.join("link")).unwrap(),
            std::path::Path::new("first")
        );

        std::fs::remove_file(source.join("link")).unwrap();
        std::os::unix::fs::symlink("second", source.join("link")).unwrap();
        let assert_updated = |updated: &std::process::Output| {
            if json {
                let events = parse_events(updated);
                assert_eq!(events[0]["type"], "start");
                let locate = |phase: &str| {
                    events
                        .iter()
                        .position(|event| event["type"] == "planning" && event["phase"] == phase)
                        .unwrap_or_else(|| panic!("{direction}: missing {phase}: {events:?}"))
                };
                let comparison = locate("comparison");
                for phase in ["source_discovery", "destination_discovery"] {
                    let discovery = locate(phase);
                    assert!(discovery < comparison, "{direction}: {events:?}");
                    assert_eq!(events[discovery]["entries_seen"], 1);
                    assert!(events[discovery]["path"].is_string());
                    assert!(events[discovery].get("total").is_none());
                }
                assert!(
                    comparison
                        < events
                            .iter()
                            .position(|event| event["type"] == "update")
                            .unwrap()
                );
                let publications: Vec<_> = events
                    .iter()
                    .filter(|event| event["type"] == "update" && event["path"] == "link")
                    .collect();
                assert_eq!(publications.len(), 1, "{direction}: {events:?}");
                assert_eq!(publications[0]["size"], 0);
                assert_eq!(publications[0]["bytes_transferred"], 0);
                assert_eq!(publications[0]["delta_used"], false);
                assert!(!events.iter().any(|event| event["type"] == "create"));
            } else {
                let stderr = String::from_utf8_lossy(&updated.stderr);
                assert!(
                    stderr.lines().any(|line| line == ">L......... link"),
                    "{direction}: {stderr}"
                );
                assert!(!stderr.lines().any(|line| line.starts_with(">L+")));
            }
        };
        let updated = copy(&source_arg, &destination_arg, &flags, &search_path).await;
        assert_updated(&updated);
        assert_eq!(
            std::fs::read_link(destination.join("link")).unwrap(),
            std::path::Path::new("second")
        );
        std::fs::remove_file(destination.join("link")).unwrap();
        std::fs::write(destination.join("link"), b"OLD regular file").unwrap();
        let replaced_file = copy(&source_arg, &destination_arg, &flags, &search_path).await;
        assert_updated(&replaced_file);
        assert_eq!(
            std::fs::read_link(destination.join("link")).unwrap(),
            std::path::Path::new("second")
        );
        let stamp = || {
            let meta = std::fs::symlink_metadata(destination.join("link")).unwrap();
            (
                meta.dev(),
                meta.ino(),
                meta.nlink(),
                meta.mode(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        };
        let before = stamp();
        let unchanged = copy(&source_arg, &destination_arg, &flags, &search_path).await;
        assert_eq!(stamp(), before, "unchanged link was mutated in {direction}");
        if json {
            let events = parse_events(&unchanged);
            assert!(
                !events.iter().any(|event| matches!(
                    event["type"].as_str(),
                    Some("create" | "update" | "delete")
                )),
                "{direction}: {events:?}"
            );
        } else {
            assert!(!String::from_utf8_lossy(&unchanged.stderr)
                .lines()
                .any(|line| line.starts_with('>') || line.starts_with("*deleting")));
        }
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);
        assert_eq!(
            std::fs::read_link(source.join("link")).unwrap(),
            std::path::Path::new("second")
        );
        assert!(source.join("empty").is_dir());
    }
}

#[tokio::test]
async fn namespace_publications_emit_kind_correct_itemization() {
    namespace_publication_reports(false).await;
}

#[tokio::test]
async fn namespace_publications_emit_json_events() {
    namespace_publication_reports(true).await;
}

fn ssh_path(root: &std::path::Path) -> OsString {
    ssh_path_with_limit(root, None)
}

fn ssh_path_with_limit(root: &std::path::Path, fd_limit: Option<u32>) -> OsString {
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let ssh = bin.join("ssh");
    // Only transport is substituted; paths remain real protocol data.
    let mut launch = String::from("#!/bin/sh\n[ \"$#\" -eq 5 ] && [ \"$1\" = -T ] && [ \"$2\" = -- ] && [ \"$3\" = test-peer ] && [ \"$4\" = sy ] && [ \"$5\" = __serve ] || exit 91\nprintf 'launch\\n' >> \"$SY_TEST_SSH_LOG\"\n");
    if let Some(limit) = fd_limit {
        launch.push_str(&format!("ulimit -n {limit} || exit 92\n"));
    }
    launch.push_str("exec \"$SY_TEST_AGENT\" __serve\n");
    std::fs::write(&ssh, launch).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut search_path = vec![bin];
    search_path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    std::env::join_paths(search_path).unwrap()
}

async fn copy(
    source: &OsStr,
    destination: &OsStr,
    flags: &[&str],
    search_path: &OsStr,
) -> std::process::Output {
    let output = run_copy(source, destination, flags, search_path).await;
    assert!(
        output.status.success(),
        "remote copy failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

async fn run_copy(
    source: &OsStr,
    destination: &OsStr,
    flags: &[&str],
    search_path: &OsStr,
) -> std::process::Output {
    let log = std::env::split_paths(search_path)
        .next()
        .unwrap()
        .join("ssh-launches");
    let before = std::fs::read(&log).unwrap_or_default().len();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"));
    command
        .args([source, destination])
        .args(flags)
        .env("PATH", search_path)
        .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
        .env("SY_TEST_SSH_LOG", &log)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(45), command.output())
        .await
        .unwrap_or_else(|_| panic!("CLI transfer stalled: {source:?} to {destination:?}"))
        .unwrap();
    if source.as_bytes().starts_with(b"test-peer:")
        || destination.as_bytes().starts_with(b"test-peer:")
    {
        assert_eq!(
            std::fs::read(&log).unwrap().len() - before,
            b"launch\n".len(),
            "operand classification must not reconnect"
        );
    }
    output
}

#[tokio::test]
async fn matching_agent_reports_missing_source_without_ssh_stderr() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let ssh = fixture.path().join("bin/ssh");
    let script = std::fs::read_to_string(&ssh).unwrap();
    std::fs::write(&ssh, script.replace("__serve\n", "__serve 2>/dev/null\n")).unwrap();
    let missing = fixture.path().join("missing");
    let source = format!("test-peer:{}", missing.display());
    let destination = fixture.path().join("untouched");
    let output = run_copy(
        OsStr::new(&source),
        destination.as_os_str(),
        &[],
        &search_path,
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("remote session refused"), "{stderr}");
    assert!(
        stderr.contains("cannot bind remote source operand"),
        "{stderr}"
    );
    assert!(!stderr.contains("update the remote sy binary"), "{stderr}");
    assert!(!destination.exists());
}

#[tokio::test]
async fn selected_remote_backup_rejects_unscanned_native_aliases_before_effects() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for pull in [false, true] {
        for prefix in [false, true] {
            let scope = fixture.path().join(format!("pull-{pull}-prefix-{prefix}"));
            std::fs::create_dir(&scope).unwrap();
            let source = scope.join("original");
            let destination = scope.join("renamed");
            std::os::unix::fs::symlink("opaque", &source).unwrap();
            std::fs::write(&destination, b"old").unwrap();
            std::fs::write(scope.join("unrelated"), b"untouched").unwrap();
            let kept = if prefix {
                std::fs::create_dir(scope.join("BACKUPS")).unwrap();
                scope.join("BACKUPS/keep")
            } else {
                scope.join("RENAMED~")
            };
            std::fs::write(&kept, b"keep").unwrap();
            let alias = if prefix {
                scope.join("backups")
            } else {
                scope.join("renamed~")
            };
            if !alias.exists() {
                eprintln!("observed prerequisite unavailable: native case aliases do not resolve");
                return;
            }
            let (source_arg, destination_arg) = operands(&source, &destination, pull);
            for preview in [false, true] {
                let mut flags = vec!["--backup"];
                if prefix {
                    flags.push("--backup-dir=backups");
                }
                if preview {
                    flags.push("--dry-run");
                }
                let output = run_copy(&source_arg, &destination_arg, &flags, &search_path).await;
                assert!(
                    !output.status.success(),
                    "pull={pull} prefix={prefix} preview={preview}"
                );
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("native spelling"),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(std::fs::read(&destination).unwrap(), b"old");
                assert_eq!(std::fs::read(&kept).unwrap(), b"keep");
                assert_eq!(
                    std::fs::read(scope.join("unrelated")).unwrap(),
                    b"untouched"
                );
                assert_eq!(
                    std::fs::read_link(&source).unwrap(),
                    std::path::Path::new("opaque")
                );
            }
        }
    }
}

#[tokio::test]
async fn pull_gitignore_directory_rule_protects_a_local_file_in_preview_and_apply() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("src");
    let destination = fixture.path().join("dst");
    std::fs::create_dir_all(source.join("build")).unwrap();
    std::fs::write(source.join(".gitignore"), b"build/\n").unwrap();
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("build"), b"protected local file").unwrap();
    std::fs::write(destination.join("obsolete"), b"delete").unwrap();
    let (mut from, to) = operands(&source, &destination, true);
    from.push("/");

    for preview in [true, false] {
        let mut flags = vec!["-ai", "--gitignore", "--delete", "--force-delete"];
        if preview {
            flags.push("--dry-run");
        }
        let output = copy(&from, &to, &flags, &search_path).await;
        let itemized = String::from_utf8_lossy(&output.stderr);
        let deletions: Vec<_> = itemized
            .lines()
            .filter_map(|line| line.strip_prefix("*deleting   "))
            .collect();
        assert_eq!(deletions, ["obsolete"], "preview={preview}");
        assert_eq!(
            std::fs::read(destination.join("build")).unwrap(),
            b"protected local file"
        );
        assert_eq!(destination.join("obsolete").exists(), preview);
    }
}

#[tokio::test]
async fn pruned_source_directory_protects_different_destination_kinds_in_every_direction() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for direction in ["local", "push", "pull"] {
        let scope = fixture.path().join(direction);
        let source = scope.join("source");
        let destination = scope.join("destination");
        for name in ["cache-file", "cache-link", "cache-dir"] {
            std::fs::create_dir_all(source.join(name)).unwrap();
            std::fs::write(source.join(name).join("keep"), b"excluded").unwrap();
        }
        std::fs::create_dir_all(destination.join("cache-dir")).unwrap();
        std::fs::write(destination.join("cache-dir/keep"), b"protected subtree").unwrap();
        std::fs::write(destination.join("cache-file"), b"protected file").unwrap();
        symlink("literal old target", destination.join("cache-link")).unwrap();
        std::fs::write(destination.join("obsolete"), b"delete").unwrap();
        let (mut from, to) = match direction {
            "push" => operands(&source, &destination, false),
            "pull" => operands(&source, &destination, true),
            _ => (source.into_os_string(), destination.as_os_str().to_owned()),
        };
        from.push("/");
        let flags = [
            "--filter=+ keep",
            "--exclude=cache-*/",
            "--delete",
            "--max-delete=1",
        ];
        let output = run_copy(&from, &to, &flags, &search_path).await;
        assert!(output.status.success(), "{direction}: {output:?}");
        assert_eq!(
            std::fs::read(destination.join("cache-file")).unwrap(),
            b"protected file"
        );
        assert_eq!(
            std::fs::read_link(destination.join("cache-link")).unwrap(),
            std::path::Path::new("literal old target")
        );
        assert_eq!(
            std::fs::read(destination.join("cache-dir/keep")).unwrap(),
            b"protected subtree"
        );
        assert!(!destination.join("obsolete").exists());
    }
}

#[cfg(target_pointer_width = "64")]
#[tokio::test]
async fn invalid_worker_count_fails_before_preview_or_apply_in_every_direction() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let ssh_log = fixture.path().join("worker-count-launches");
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"source").unwrap();
    for direction in ["local", "push", "pull"] {
        let (mut from, to) = match direction {
            "push" => operands(&source, &destination, false),
            "pull" => operands(&source, &destination, true),
            _ => (
                source.as_os_str().to_owned(),
                destination.as_os_str().to_owned(),
            ),
        };
        from.push("/");
        for invalid in ["--parallel=0", "--parallel=4294967296"] {
            for preview in [true, false] {
                let mut flags = vec![invalid, "--json"];
                if preview {
                    flags.push("--dry-run");
                }
                let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
                    .args([&from, &to])
                    .args(flags)
                    .env("PATH", &search_path)
                    .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                    .env("SY_TEST_SSH_LOG", &ssh_log)
                    .output()
                    .await
                    .unwrap();
                assert!(!output.status.success(), "{direction}: {output:?}");
                let event: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(event["type"], "error");
                assert_eq!(event["terminal"], true);
                let message = event["error"].as_str().unwrap();
                assert!(message.contains("--parallel"), "{message}");
                assert!(!destination.exists());
                assert!(!ssh_log.exists());
            }
        }
    }
}

#[tokio::test]
async fn overwriting_a_symlink_with_backups_refuses_in_every_direction() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    for direction in ["local", "push", "pull"] {
        for source_link in [false, true] {
            let scope = fixture.path().join(format!("{direction}-{source_link}"));
            let source = scope.join("source");
            let destination = scope.join("destination");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::create_dir_all(&destination).unwrap();
            if source_link {
                symlink("literal new target", source.join("link")).unwrap();
            } else {
                std::fs::write(source.join("link"), b"new file").unwrap();
            }
            symlink("literal old target", destination.join("link")).unwrap();
            std::fs::write(source.join("new"), b"unrelated new file").unwrap();
            let (mut from, to) = match direction {
                "push" => operands(&source, &destination, false),
                "pull" => operands(&source, &destination, true),
                _ => (source.into_os_string(), destination.as_os_str().to_owned()),
            };
            from.push("/");
            for preview in [true, false] {
                let mut flags = vec!["--backup"];
                if preview {
                    flags.push("--dry-run");
                }
                let output = run_copy(&from, &to, &flags, &search_path).await;
                assert!(!output.status.success(), "{direction}: {output:?}");
                let error = String::from_utf8_lossy(&output.stderr);
                assert!(
                    error.contains("symlink overwrite backups are unsupported"),
                    "{direction}: {error}"
                );
                assert_eq!(
                    std::fs::read_link(destination.join("link")).unwrap(),
                    std::path::Path::new("literal old target")
                );
                assert!(!destination.join("new").exists());
            }
        }
    }
}

#[tokio::test]
async fn pull_filters_fifo_before_mutation_and_protects_the_excluded_slot() {
    use std::ffi::CString;
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let source = fixture.path().join("src");
    let destination = fixture.path().join("dst");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    let fifo = CString::new(source.join("pipe").as_os_str().as_bytes()).unwrap();
    // SAFETY: fifo is a NUL-terminated native pathname within the fixture.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    std::fs::write(source.join("new"), b"source bytes").unwrap();
    std::fs::write(destination.join("pipe"), b"protected").unwrap();
    std::fs::write(destination.join("old"), b"remove on success").unwrap();
    let (mut from, to) = operands(&source, &destination, true);
    from.push("/");
    let mirror = ["--delete", "--max-delete=unlimited"];
    let refusal = run_copy(&from, &to, &mirror, &search_path).await;
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("unsupported special file at pipe"));
    assert!(!destination.join("new").exists());
    assert!(destination.join("old").exists());
    assert_eq!(
        std::fs::read(destination.join("pipe")).unwrap(),
        b"protected"
    );

    for rules in ["--exclude=pipe", "--gitignore"] {
        if rules == "--gitignore" {
            std::fs::write(source.join(".gitignore"), b"pipe\n").unwrap();
        }
        std::fs::write(destination.join("old"), b"remove on success").unwrap();
        copy(&from, &to, &[mirror[0], mirror[1], rules], &search_path).await;
        assert_eq!(
            std::fs::read(destination.join("new")).unwrap(),
            b"source bytes"
        );
        assert!(!destination.join("old").exists());
        assert_eq!(
            std::fs::read(destination.join("pipe")).unwrap(),
            b"protected"
        );
    }
}
