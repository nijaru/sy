use super::{run_copy, ssh_path};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

fn operand(direction: &str, which: &str, path: &std::path::Path, slash: bool) -> OsString {
    let mut arg = OsString::from(if direction == which { "test-peer:" } else { "" });
    arg.push(path);
    if slash {
        arg.push("/");
    }
    arg
}

#[tokio::test]
async fn archive_child_working_mode_survives_interruption() {
    for direction in ["local", "push", "pull"] {
        for existing in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("source");
            let destination = temp.path().join("destination");
            let source_child = source.join("private");
            let child = destination.join("private");
            std::fs::create_dir_all(&source_child).unwrap();
            std::fs::set_permissions(&source_child, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::fs::create_dir(&destination).unwrap();
            if existing {
                std::fs::create_dir(&child).unwrap();
                std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let first = source_child.join("a-first");
            std::fs::write(&first, b"retained bytes").unwrap();
            std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::write(source_child.join("z-last"), vec![1; 4 * 1024 * 1024]).unwrap();
            let mut cli = Command::new("/bin/sh")
                .args([
                    "-c",
                    "umask 022; exec \"$@\"",
                    "sh",
                    env!("CARGO_BIN_EXE_sy"),
                ])
                .args(["-a", "--quiet", "--parallel=1", "--bwlimit=512KB"])
                .arg(operand(direction, "pull", &source, true))
                .arg(operand(direction, "push", &destination, false))
                .env("PATH", ssh_path(temp.path()))
                .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                .env("SY_TEST_SSH_LOG", temp.path().join("ssh-launches"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mode = || std::fs::metadata(&child).unwrap().permissions().mode() & 0o777;
            let during = tokio::time::timeout(Duration::from_secs(25), async {
                loop {
                    if child.join("a-first").is_file() {
                        break Some(mode());
                    }
                    if cli.try_wait().unwrap().is_some() {
                        break None;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let Some(during) = during else {
                let output = cli.wait_with_output().await.unwrap();
                panic!(
                    "copy exited early ({direction}, existing={existing}): {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            assert!(Command::new("/bin/kill")
                .args(["-INT", &cli.id().unwrap().to_string()])
                .status()
                .await
                .unwrap()
                .success());
            let output = tokio::time::timeout(Duration::from_secs(20), cli.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert!(!output.status.success(), "{direction}, existing={existing}");
            assert_eq!(
                std::fs::read(child.join("a-first")).unwrap(),
                b"retained bytes"
            );
            assert!(!child.join("z-last").exists());
            assert_eq!(
                (during, mode()),
                (0o700, 0o700),
                "{direction}, existing={existing}"
            );
        }
    }
}

#[tokio::test]
async fn retained_directory_mode_must_be_safe_before_writing_children() {
    for direction in ["local", "push", "pull"] {
        for (copied_root, flag) in [
            (false, "--ignore-existing"),
            (false, "--update"),
            (true, "--ignore-existing"),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let search_path = ssh_path(fixture.path());
            let src = fixture.path().join("source");
            let dst = fixture.path().join("destination");
            let (original, existing) = if copied_root {
                (src.clone(), dst.join("source"))
            } else {
                (src.join("child"), dst.join("child"))
            };
            std::fs::create_dir_all(&original).unwrap();
            std::fs::create_dir_all(&existing).unwrap();
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(original.join("new"), b"archive payload").unwrap();
            std::fs::File::open(&original)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
            let source = operand(direction, "pull", &src, !copied_root);
            let destination = operand(direction, "push", &dst, false);
            let error = run_copy(&source, &destination, &["-a", flag], &search_path).await;
            let stderr = String::from_utf8_lossy(&error.stderr);
            assert!(
                !error.status.success() && stderr.contains("more permissive than SOURCE"),
                "{direction} {flag} {copied_root}: {stderr}"
            );
            assert!(!existing.join("new").exists());
            assert_eq!(
                std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
                0o755
            );

            // Once the operator fixes access, retaining that mode permits the copy.
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o700)).unwrap();
            super::copy(&source, &destination, &["-a", flag], &search_path).await;
            assert_eq!(
                std::fs::read(existing.join("new")).unwrap(),
                b"archive payload"
            );
        }
    }
}

#[tokio::test]
async fn pull_into_writable_child_does_not_need_a_writable_root() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let src = fixture.path().join("source");
    let dst = fixture.path().join("destination");
    for root in [&src, &dst] {
        std::fs::create_dir_all(root.join("child")).unwrap();
    }
    std::fs::write(src.join("child/new"), b"bytes").unwrap();
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
    let output = run_copy(
        &operand("pull", "pull", &src, true),
        &operand("pull", "push", &dst, false),
        &[],
        &search_path,
    )
    .await;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(dst.join("child/new")).unwrap(), b"bytes");
}

#[tokio::test]
async fn push_checks_late_unwritable_parent_before_effects() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let src = fixture.path().join("source");
    let dst = fixture.path().join("destination");
    for n in 0..70 {
        let dir = format!("dir{n:02}");
        std::fs::create_dir_all(src.join(&dir)).unwrap();
        std::fs::create_dir_all(dst.join(&dir)).unwrap();
        std::fs::write(src.join(dir).join("new"), b"bytes").unwrap();
    }
    let last = dst.join("dir69");
    std::fs::set_permissions(&last, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root can bypass this fixture's DAC restrictions.
    if std::fs::File::create(last.join("probe")).is_ok() {
        return;
    }
    let source = operand("push", "pull", &src, true);
    let destination = operand("push", "push", &dst, false);
    for flags in [&["--dry-run"][..], &[][..]] {
        let output = run_copy(&source, &destination, flags, &search_path).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("not writable"),
            "{stderr}"
        );
        for directory in std::fs::read_dir(&dst).unwrap() {
            assert!(std::fs::read_dir(directory.unwrap().path())
                .unwrap()
                .next()
                .is_none());
        }
    }
}

#[tokio::test]
async fn push_checks_unwritable_ancestor_of_pending_root() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let src = fixture.path().join("source");
    let fixed = fixture.path().join("fixed");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("new"), b"bytes").unwrap();
    std::fs::create_dir(&fixed).unwrap();
    std::fs::set_permissions(&fixed, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::File::create(fixed.join("probe")).is_ok() {
        return;
    }
    for contents in [false, true] {
        let source = operand("push", "pull", &src, contents);
        let destination = operand("push", "push", &fixed.join("missing/dst"), true);
        for flags in [&["--dry-run"][..], &[][..]] {
            let output = run_copy(&source, &destination, flags, &search_path).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && stderr.contains("not writable"),
                "{stderr}"
            );
            assert!(!fixed.join("missing").exists());
        }
    }
}

#[tokio::test]
async fn empty_copied_root_checks_first_mkdir_before_apply() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let src = fixture.path().join("empty");
    let fixed = fixture.path().join("fixed");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&fixed).unwrap();
    std::fs::set_permissions(&fixed, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::File::create(fixed.join("probe")).is_ok() {
        return;
    }
    for direction in ["local", "push", "pull"] {
        let source = operand(direction, "pull", &src, false);
        let contents = operand(direction, "pull", &src, true);
        let destination = operand(direction, "push", &fixed.join("missing"), true);
        for flags in [&["--dry-run"][..], &[][..]] {
            let output = run_copy(&source, &destination, flags, &search_path).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && stderr.contains("not writable"),
                "{direction}: {stderr}"
            );
            assert!(!fixed.join("missing").exists());
        }
        super::copy(&source, &destination, &["--existing"], &search_path).await;
        super::copy(&contents, &destination, &[], &search_path).await;
        assert!(!fixed.join("missing").exists());
    }
}

#[tokio::test]
async fn unrelated_retained_directory_does_not_block_a_copy() {
    for direction in ["local", "push", "pull"] {
        let fixture = tempfile::tempdir().unwrap();
        let search_path = ssh_path(fixture.path());
        let src = fixture.path().join("source");
        let dst = fixture.path().join("destination");
        std::fs::create_dir_all(src.join("untouched")).unwrap();
        std::fs::create_dir_all(dst.join("untouched")).unwrap();
        std::fs::set_permissions(
            src.join("untouched"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::set_permissions(
            dst.join("untouched"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(src.join("sibling"), b"new file").unwrap();
        super::copy(
            &operand(direction, "pull", &src, true),
            &operand(direction, "push", &dst, false),
            &["-a", "--ignore-existing"],
            &search_path,
        )
        .await;
        assert_eq!(std::fs::read(dst.join("sibling")).unwrap(), b"new file");
        assert_eq!(
            std::fs::metadata(dst.join("untouched"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }
}

#[cfg(all(target_os = "linux", feature = "acl"))]
#[tokio::test]
async fn final_mode_does_not_reactivate_a_masked_inherited_access_acl() {
    let cases = ["local", "push", "pull"]
        .into_iter()
        .flat_map(|direction| ["rwx", "r-x"].map(|owner| (direction, owner)));
    for (direction, owner) in cases {
        for copied_root in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let search_path = ssh_path(fixture.path());
            let src = fixture.path().join("source");
            let dst = fixture.path().join("destination");
            let original = if copied_root {
                src.clone()
            } else {
                src.join("private")
            };
            std::fs::create_dir_all(&original).unwrap();
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o750)).unwrap();
            std::fs::write(original.join("file"), b"fixture").unwrap();
            std::fs::create_dir(&dst).unwrap();
            assert!(std::process::Command::new("setfacl")
                .arg("-m")
                .arg(format!(
                    "d:u::{owner},d:u:12345:r-x,d:g::r-x,d:m::r-x,d:o::---"
                ))
                .arg(&dst)
                .status()
                .unwrap()
                .success());
            let control = dst.join("inherited-control");
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&control)
                .unwrap();
            assert_eq!(
                std::fs::metadata(&control).unwrap().permissions().mode() & 0o777,
                if owner == "rwx" { 0o700 } else { 0o500 }
            );
            std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o750)).unwrap();
            assert!(xattr::get(&control, "system.posix_acl_access")
                .unwrap()
                .is_some());
            super::copy(
                &operand(direction, "pull", &src, !copied_root),
                &operand(direction, "push", &dst, false),
                &["-a"],
                &search_path,
            )
            .await;
            let copied = dst.join(original.file_name().unwrap());
            assert_eq!(
                std::fs::metadata(&copied).unwrap().permissions().mode() & 0o777,
                0o750
            );
            assert_eq!(std::fs::read(copied.join("file")).unwrap(), b"fixture");
            for attribute in ["system.posix_acl_access", "system.posix_acl_default"] {
                assert_eq!(
                    xattr::get(&copied, attribute).unwrap(),
                    None,
                    "{direction} copied_root={copied_root} owner={owner}: {attribute}"
                );
            }
        }
    }
}

#[cfg(all(target_os = "macos", feature = "acl"))]
#[tokio::test]
async fn new_children_drop_inherited_acls_and_existing_uncertain_access_is_refused() {
    let fixture = tempfile::tempdir().unwrap();
    let search_path = ssh_path(fixture.path());
    let src = fixture.path().join("source");
    let dst = fixture.path().join("destination");
    let child = src.join("private");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(child.join("file"), b"payload").unwrap();
    std::fs::create_dir(&dst).unwrap();
    // SAFETY: getuid only reads process credentials.
    let uid = unsafe { libc::getuid() };
    let inherited = exacl::AclEntry::allow_user(
        &uid.to_string(),
        exacl::Perm::READ | exacl::Perm::EXECUTE | exacl::Perm::READATTR,
        exacl::Flag::FILE_INHERIT | exacl::Flag::DIRECTORY_INHERIT,
    );
    exacl::setfacl(&[&dst], &[inherited], None).unwrap();
    let manual = dst.join("inheritance-control");
    std::fs::create_dir(&manual).unwrap();
    assert!(!exacl::getfacl(&manual, None).unwrap().is_empty());
    let source = operand("local", "pull", &src, true);
    super::copy(&source, dst.as_os_str(), &["-a"], &search_path).await;
    let destination = dst.join("private");
    assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"payload");
    assert!(exacl::getfacl(&destination, None).unwrap().is_empty());

    // An existing access ACL overrides POSIX mode checks on macOS. The run
    // must not accept 0700 alone as proof that writing children is safe.
    let acl = exacl::getfacl(&manual, None).unwrap();
    exacl::setfacl(&[&destination], &acl, None).unwrap();
    std::fs::write(child.join("next"), b"must not publish").unwrap();
    let error = run_copy(&source, dst.as_os_str(), &["-a"], &search_path).await;
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(
        !error.status.success() && stderr.contains("under its existing ACL"),
        "{stderr}"
    );
    assert!(!destination.join("next").exists());
    assert_eq!(exacl::getfacl(&destination, None).unwrap(), acl);
}
