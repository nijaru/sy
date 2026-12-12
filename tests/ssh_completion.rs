//! Real process-pipe completion with the external SSH command substituted.
//! Exercise successful transfers, interruption while staging, and late exit failure.
#![cfg(all(unix, feature = "ssh"))]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

struct FakeSsh {
    root: tempfile::TempDir,
    path: OsString,
}

impl FakeSsh {
    fn new(script: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            format!("#!/bin/sh\nprintf '%s' \"$$\" > \"$SY_TEST_PID\"\n{script}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        Self {
            root,
            path: std::env::join_paths(paths).unwrap(),
        }
    }

    fn copy_command(
        &self,
        source: &Path,
        destination: &Path,
        pull: bool,
        flags: &[&str],
    ) -> Command {
        let mut remote = OsString::from("test-peer:");
        remote.push(if pull { source } else { destination });
        let (source, destination) = if pull {
            (remote, destination.as_os_str().to_owned())
        } else {
            (source.as_os_str().to_owned(), remote)
        };
        let mut source = source;
        source.push("/");
        let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .args([source, destination])
            .args(flags)
            .env("PATH", &self.path)
            .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
            .env("SY_TEST_PID", self.root.path().join("pid"))
            .env("SY_TEST_COMPLETED", self.root.path().join("completed"))
            .env("SY_TEST_RELEASE", self.root.path().join("release"))
            .kill_on_drop(true);
        command
    }

    async fn copy(
        &self,
        source: &Path,
        destination: &Path,
        pull: bool,
        flags: &[&str],
    ) -> std::process::Output {
        // Include process startup (a new shim can take seconds to start on
        // macOS) as well as the separately asserted completion deadline.
        tokio::time::timeout(
            Duration::from_secs(35),
            self.copy_command(source, destination, pull, flags).output(),
        )
        .await
        .expect("SSH completion or termination was not bounded")
        .unwrap()
    }

    async fn assert_reaped(&self) {
        let pid = std::fs::read_to_string(self.root.path().join("pid")).unwrap();
        let status = Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(
            !status.success(),
            "owned SSH process {pid} still exists after CLI return"
        );
    }
}

fn assert_terminal_reports(
    output: &std::process::Output,
    completed: bool,
) -> Vec<serde_json::Value> {
    let events: Vec<serde_json::Value> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for kind in ["summary", "performance"] {
        assert_eq!(
            events.iter().filter(|event| event["type"] == kind).count(),
            usize::from(completed),
            "unexpected terminal {kind} events: {events:?}"
        );
    }
    if completed {
        assert_eq!(events.last().unwrap()["type"], "performance");
        let summary = events
            .iter()
            .find(|event| event["type"] == "summary")
            .unwrap();
        let performance = events
            .iter()
            .find(|event| event["type"] == "performance")
            .unwrap();
        assert_eq!(summary["duration_secs"], performance["total_duration_secs"]);
    }
    events
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pull_spelling_with_preview_protection_and_deletion_over_agent_pipes() {
    check_spelling_over_agent_pipes(true).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn push_spelling_with_preview_protection_and_deletion_over_agent_pipes() {
    check_spelling_over_agent_pipes(false).await;
}

#[cfg(target_os = "macos")]
fn write_spelling_match(source: &Path, old: &Path) {
    // A spelling-only change requires matching preserved metadata too.
    std::fs::write(source, std::fs::read(old).unwrap()).unwrap();
    let time = filetime::FileTime::from_last_modification_time(&std::fs::metadata(old).unwrap());
    filetime::set_file_mtime(source, time).unwrap();
}

#[cfg(target_os = "macos")]
async fn check_spelling_over_agent_pipes(pull: bool) {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    for path in [&source, &destination] {
        fs::create_dir_all(path.join("parent")).unwrap();
    }
    for (old, desired) in [("FILE", "file"), ("e\u{301}", "é")] {
        let old = destination.join("parent").join(old);
        let logical = destination.join("parent").join(desired);
        fs::write(&old, b"unchanged").unwrap();
        if !logical.exists() {
            fs::remove_file(old).unwrap();
            continue;
        }
        write_spelling_match(&source.join("parent").join(desired), &old);
    }
    let parent = destination.join("parent");
    let mut names: Vec<_> = fs::read_dir(&parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    if names.is_empty() {
        eprintln!("fixture volume has no spelling aliases");
        return;
    }
    let inodes: Vec<_> = names
        .iter()
        .map(|name| fs::metadata(parent.join(name)).unwrap().ino())
        .collect();

    if !pull {
        // Unlike pull, push ordinarily supports retiring local source files.
        // An alias must still be refused before either side is modified.
        for mode in ["-ni", "-i"] {
            let output = fake
                .copy(
                    &source,
                    &destination,
                    false,
                    &[mode, "--checksum", "--remove-source-files"],
                )
                .await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && stderr.contains("cannot respell"),
                "{stderr}"
            );
            assert_eq!(
                fs::read_dir(source.join("parent")).unwrap().count(),
                names.len()
            );
            let mut actual: Vec<_> = fs::read_dir(&parent)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            actual.sort();
            assert_eq!(actual, names);
        }
    }

    // Filter the OLD literal even when no deletion is requested. In a second
    // run both literals are excluded; neither needs a mutable alias proof.
    if parent.join("FILE").exists() {
        for mut flags in [
            vec!["--checksum", "--json", "--perf", "--exclude=FILE"],
            vec![
                "--checksum",
                "--json",
                "--perf",
                "--delete",
                "--exclude=FILE",
                "--exclude=file",
            ],
        ] {
            // Filter the Unicode pair as well, leaving this check focused on
            // retained OLD spelling rather than applying other renames.
            flags.push("--exclude=é");
            let output = fake.copy(&source, &destination, pull, &flags).await;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let events = assert_terminal_reports(&output, true);
            assert!(!events.iter().any(|event| event["type"] == "respell"));
            assert!(fs::read_dir(&parent)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == "FILE"));
        }
    }

    let preview = fake
        .copy(&source, &destination, pull, &["--checksum", "-ni"])
        .await;
    let itemized = String::from_utf8_lossy(&preview.stderr);
    assert!(preview.status.success(), "{itemized}");
    for name in &names {
        let desired = if name == "FILE" { "file" } else { "é" };
        assert!(
            itemized.contains(&format!(
                "parent/{} -> parent/{desired}",
                name.to_string_lossy()
            )),
            "{itemized}"
        );
    }

    let stale = parent.join("stale");
    fs::write(&stale, b"genuine extra").unwrap();
    for dry_run in [true, false] {
        let mut flags = vec![
            "--checksum",
            "--json",
            "--perf",
            "--delete",
            "--max-delete=1",
        ];
        if dry_run {
            flags.push("--dry-run");
        }
        let output = fake.copy(&source, &destination, pull, &flags).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events = assert_terminal_reports(&output, true);
        let respells: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "respell")
            .collect();
        assert_eq!(respells.len(), names.len());
        for old in &names {
            let desired = if old == "FILE" { "file" } else { "é" };
            assert!(
                respells.iter().any(|event| {
                    event["dry_run"] == dry_run
                        && event["old_path"] == format!("parent/{}", old.to_string_lossy())
                        && event["desired_path"] == format!("parent/{desired}")
                }),
                "{respells:?}"
            );
        }
        let summary = events
            .iter()
            .find(|event| event["type"] == "summary")
            .unwrap();
        assert_eq!(summary["files_deleted"], 1);
        assert_eq!(summary["bytes_transferred"], 0);
        assert_eq!(stale.exists(), dry_run);
        let mut actual = fs::read_dir(&parent)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name() != "stale")
            .map(|entry| (entry.file_name(), entry.metadata().unwrap().ino()))
            .collect::<Vec<_>>();
        actual.sort();
        for ((literal, inode), (old, expected_inode)) in
            actual.iter().zip(names.iter().zip(&inodes))
        {
            let desired = if old == "FILE" { "file" } else { "é" };
            assert_eq!(
                literal,
                if dry_run {
                    old.as_os_str()
                } else {
                    std::ffi::OsStr::new(desired)
                }
            );
            assert_eq!(inode, expected_inode);
        }
        fake.assert_reaped().await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn push_spelling_lookups_share_the_transport_with_bulk_additions() {
    use std::fs;
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("OLD"), b"retained").unwrap();
    if !destination.join("old").exists() {
        eprintln!("fixture volume is case-sensitive");
        return;
    }
    write_spelling_match(&source.join("old"), &destination.join("OLD"));
    for number in 0..65 {
        fs::write(source.join(format!("new-{number:02}")), b"new").unwrap();
    }
    for dry_run in [true, false] {
        let mut flags = vec!["--checksum", "--json", "--perf"];
        if dry_run {
            flags.push("--dry-run");
        }
        let output = fake.copy(&source, &destination, false, &flags).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events = assert_terminal_reports(&output, true);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "respell")
                .count(),
            1
        );
        assert_eq!(
            fs::read_dir(&destination).unwrap().count(),
            if dry_run { 1 } else { 66 }
        );
        assert_eq!(fs::metadata(destination.join("old")).unwrap().len(), 8);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn push_skipped_symlinks_and_directories_protect_destination_aliases() {
    use std::{fs, os::unix::fs::symlink};
    for (source_name, old_name) in [("link", "LINK"), ("LINK", "link")] {
        let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
        let source = fake.root.path().join("source");
        let destination = fake.root.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join(old_name), b"retained").unwrap();
        if !destination.join(source_name).exists() {
            eprintln!("fixture volume is case-sensitive");
            return;
        }
        let skipped = source.join(source_name);
        symlink("absent", &skipped).unwrap();
        let exclude_directory = format!("--exclude={source_name}/");
        for filter in ["--no-links", exclude_directory.as_str()] {
            if filter != "--no-links" {
                fs::remove_file(&skipped).unwrap();
                fs::create_dir(&skipped).unwrap();
                fs::write(skipped.join("pruned"), b"no copy").unwrap();
            }
            for dry_run in [true, false] {
                let mut flags = vec![filter, "--delete", "--max-delete=0", "--json", "--perf"];
                if dry_run {
                    flags.push("--dry-run");
                }
                let output = fake.copy(&source, &destination, false, &flags).await;
                assert!(
                    output.status.success(),
                    "{filter}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let events = assert_terminal_reports(&output, true);
                let summary = events
                    .iter()
                    .find(|event| event["type"] == "summary")
                    .unwrap();
                assert_eq!(summary["files_deleted"], 0);
                assert_eq!(fs::read(destination.join(old_name)).unwrap(), b"retained");
                assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
                assert_eq!(
                    fs::read_dir(&destination)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .file_name(),
                    old_name
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pruned_source_directories_protect_apfs_aliases_over_agent_pipes() {
    use std::{fs, os::unix::fs::MetadataExt};
    for (pull, pruned, old, filter) in [
        (false, ".git", ".GIT", "--exclude-vcs"),
        (true, ".git", ".GIT", "--exclude-vcs"),
        (true, "cache", "CACHE", "--gitignore"),
        (true, "CACHE", "cache", "--gitignore"),
        (true, "cache", "CACHE", "--exclude=cache/"),
    ] {
        let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
        let source = fake.root.path().join("source");
        let destination = fake.root.path().join("destination");
        fs::create_dir_all(source.join(pruned)).unwrap();
        fs::write(source.join(pruned).join("child"), b"excluded").unwrap();
        if filter == "--gitignore" {
            // The slash matters: the source is a directory, the destination a leaf.
            fs::write(source.join(".ignore"), format!("/{pruned}/\n")).unwrap();
        }
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join(old), b"protected").unwrap();
        if !destination.join(pruned).exists() {
            eprintln!("fixture volume is case-sensitive");
            return;
        }
        let before = fs::metadata(destination.join(old)).unwrap().ino();
        for mode in ["-ni", "-i"] {
            let output = fake
                .copy(
                    &source,
                    &destination,
                    pull,
                    &[
                        mode,
                        filter,
                        "--delete",
                        "--max-delete=0",
                        "--json",
                        "--perf",
                    ],
                )
                .await;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let events = assert_terminal_reports(&output, true);
            assert_eq!(
                events
                    .iter()
                    .find(|event| event["type"] == "summary")
                    .unwrap()["files_deleted"],
                0
            );
            assert!(fs::read_dir(&destination)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == old));
            assert_eq!(fs::metadata(destination.join(old)).unwrap().ino(), before);
            assert_eq!(fs::read(destination.join(old)).unwrap(), b"protected");
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn push_refuses_directory_spelling_alias_in_preview_and_apply() {
    use std::fs;
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    fs::create_dir_all(source.join("parent")).unwrap();
    fs::create_dir_all(destination.join("PARENT")).unwrap();
    if !destination.join("parent").exists() {
        eprintln!("fixture volume is case-sensitive");
        return;
    }
    fs::write(source.join("parent/file"), b"unchanged").unwrap();
    fs::write(destination.join("PARENT/FILE"), b"unchanged").unwrap();
    fs::write(source.join("a-new"), b"must not publish").unwrap();
    for mode in ["-ni", "-i"] {
        let output = fake
            .copy(
                &source,
                &destination,
                false,
                &[mode, "--checksum", "--delete", "--max-delete=10"],
            )
            .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("collision"),
            "{stderr}"
        );
        let names: Vec<_> = fs::read_dir(&destination)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["PARENT"]);
        let names: Vec<_> = fs::read_dir(destination.join("PARENT"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["FILE"]);
    }
}

#[tokio::test]
async fn terminal_reports_wait_for_clean_ssh_exit_in_push_pull_and_preview() {
    for (pull, preview) in [(false, false), (true, false), (false, true), (true, true)] {
        for code in [37, 0] {
            let fake = FakeSsh::new(&format!(
                "\"$SY_TEST_AGENT\" __serve || exit 91\nprintf completed > \"$SY_TEST_COMPLETED\"\nexit {code}"
            ));
            let source = fake.root.path().join("source");
            let destination = fake.root.path().join("destination");
            std::fs::create_dir(&source).unwrap();
            std::fs::write(source.join("file"), b"verified publication").unwrap();
            let mut flags = vec!["--json", "--perf"];
            if preview {
                flags.push("--dry-run");
            }
            let output = fake.copy(&source, &destination, pull, &flags).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), code == 0, "{stderr}");
            if code != 0 {
                assert!(stderr.contains("OpenSSH exited unsuccessfully"), "{stderr}");
                assert!(stderr.contains("37"), "{stderr}");
            }
            // The agent only exits after client EOF. This proves completion,
            // not an early peer failure that happened to produce nonzero status.
            assert_eq!(
                std::fs::read(fake.root.path().join("completed")).unwrap(),
                b"completed"
            );
            if preview {
                assert!(!destination.exists());
            } else {
                assert_eq!(
                    std::fs::read(destination.join("file")).unwrap(),
                    b"verified publication"
                );
            }
            assert_eq!(
                std::fs::read(source.join("file")).unwrap(),
                b"verified publication"
            );
            fake.assert_reaped().await;
            let events = assert_terminal_reports(&output, code == 0);
            if preview && code == 0 {
                let performance = events
                    .iter()
                    .find(|event| event["type"] == "performance")
                    .unwrap();
                assert_eq!(performance["transfer_duration_secs"].as_f64(), Some(0.0));
            }
            assert_eq!(
                events.iter().any(|event| event["type"] == "create"
                    && event["path"] == "file"
                    && event["bytes_transferred"] == b"verified publication".len()),
                !preview,
                "publication events must describe confirmed effects even after late failure"
            );
        }
    }
}

#[tokio::test]
async fn late_ssh_failure_does_not_undo_confirmed_source_unlinks_or_report_success() {
    for code in [37, 0] {
        let fake = FakeSsh::new(&format!(
            "\"$SY_TEST_AGENT\" __serve || exit 91\nprintf completed > \"$SY_TEST_COMPLETED\"\nexit {code}"
        ));
        let source = fake.root.path().join("source");
        let destination = fake.root.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), b"published and removed").unwrap();
        let output = fake
            .copy(
                &source,
                &destination,
                false,
                &["--json", "--perf", "--remove-source-files"],
            )
            .await;
        assert_eq!(
            output.status.success(),
            code == 0,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(fake.root.path().join("completed")).unwrap(),
            b"completed"
        );
        assert_eq!(
            std::fs::symlink_metadata(source.join("file"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(source.is_dir());
        assert_eq!(
            std::fs::read(destination.join("file")).unwrap(),
            b"published and removed"
        );
        fake.assert_reaped().await;
        let events = assert_terminal_reports(&output, code == 0);
        assert!(events
            .iter()
            .any(|event| event["type"] == "create" && event["path"] == "file"));
    }
}

#[tokio::test]
async fn human_performance_waits_for_clean_ssh_exit_in_push_and_pull() {
    for pull in [false, true] {
        for code in [37, 0] {
            let fake = FakeSsh::new(&format!(
                "\"$SY_TEST_AGENT\" __serve || exit 91\nprintf completed > \"$SY_TEST_COMPLETED\"\nexit {code}"
            ));
            let source = fake.root.path().join("source");
            let destination = fake.root.path().join("destination");
            std::fs::create_dir(&source).unwrap();
            std::fs::write(source.join("file"), b"human output").unwrap();
            let output = fake.copy(&source, &destination, pull, &["--perf"]).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), code == 0, "{stderr}");
            assert_eq!(
                std::fs::read(fake.root.path().join("completed")).unwrap(),
                b"completed"
            );
            assert_eq!(
                std::fs::read(destination.join("file")).unwrap(),
                b"human output"
            );
            assert_eq!(std::fs::read(source.join("file")).unwrap(), b"human output");
            fake.assert_reaped().await;
            assert_eq!(
                stderr
                    .lines()
                    .filter(|line| line.starts_with("Performance:"))
                    .count(),
                usize::from(code == 0),
                "unexpected terminal performance output: {stderr}"
            );
        }
    }
}

#[tokio::test]
async fn ordinary_error_reaps_ssh_without_replacing_operation_error() {
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"original source").unwrap();
    let output = fake
        .copy(
            &source,
            &destination,
            false,
            &["--backup", "--backup-dir=/outside-root"],
        )
        .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("--backup-dir must be relative"), "{stderr}");
    assert!(!destination.join("file").exists());
    assert_eq!(
        std::fs::read(source.join("file")).unwrap(),
        b"original source"
    );
    fake.assert_reaped().await;
}

#[tokio::test]
async fn fresh_push_reports_every_create_across_a_short_publication_page() {
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    // Fill four directory pages plus a scalar tail, and sixteen file pages
    // plus an empty file. Each full file page is larger than the pipe.
    let bytes = |i: usize| vec![i as u8; if i == 512 { 0 } else { 16 * 1024 }];
    let file = |i: usize| format!("d{:02}/f{i:03}", i / 8);
    let stamp = |i: u64| std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i);
    for i in 0..65 {
        std::fs::create_dir(source.join(format!("d{i:02}"))).unwrap();
    }
    for i in 0..513 {
        std::fs::write(source.join(file(i)), bytes(i)).unwrap();
    }
    for i in 0..65 {
        std::fs::File::open(source.join(format!("d{i:02}")))
            .unwrap()
            .set_modified(stamp(i))
            .unwrap();
    }
    let output = fake
        .copy(&source, &destination, false, &["--json", "--perf"])
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = assert_terminal_reports(&output, true);
    let summary = events.iter().find(|e| e["type"] == "summary").unwrap();
    assert_eq!(summary["files_created"], 513);
    assert_eq!(summary["bytes_transferred"], 512 * 16 * 1024);
    let names: std::collections::HashSet<_> = events
        .iter()
        .filter(|e| e["type"] == "create")
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 65);
    for i in 0..65 {
        let name = format!("d{i:02}");
        assert!(names.contains(name.as_str()));
        let dir = destination.join(name);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            if i == 64 { 1 } else { 8 }
        );
        assert_eq!(
            std::fs::metadata(dir).unwrap().modified().unwrap(),
            stamp(i)
        );
    }
    for i in 0..513 {
        let name = file(i);
        assert!(names.contains(name.as_str()));
        assert_eq!(std::fs::read(destination.join(name)).unwrap(), bytes(i));
    }
    fake.assert_reaped().await;
}

#[tokio::test]
async fn parallel_bulk_transfers_drain_real_pipes_before_mirror_deletion() {
    // The payload is larger than the router's aggregate 16 MiB budget;
    // the whole workload cannot fit in queues. Leave compression off.
    const FILE_BYTES: usize = 5 * 1024 * 1024;
    for pull in [false, true] {
        let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
        let source = fake.root.path().join("source");
        let destination = fake.root.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join("stale"), b"delete only after transfer").unwrap();
        // Keep the requested deletion within the normal 50% threshold.
        std::fs::write(source.join("keep"), b"keep").unwrap();
        std::fs::copy(source.join("keep"), destination.join("keep")).unwrap();
        let modified = std::fs::metadata(source.join("keep"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::File::open(destination.join("keep"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        for index in 0..4 {
            std::fs::write(
                source.join(format!("file-{index}")),
                vec![index; FILE_BYTES],
            )
            .unwrap();
        }
        let output = fake
            .copy(
                &source,
                &destination,
                pull,
                &["--json", "--perf", "--delete", "--parallel=4"],
            )
            .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events = assert_terminal_reports(&output, true);
        let summary = events
            .iter()
            .find(|event| event["type"] == "summary")
            .unwrap();
        assert_eq!(summary["files_created"], 4);
        assert_eq!(summary["bytes_transferred"], 4 * FILE_BYTES);
        assert_eq!(summary["files_deleted"], 1);
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 5);
        assert!(!destination.join("stale").exists());
        assert_eq!(std::fs::read(destination.join("keep")).unwrap(), b"keep");
        for index in 0..4 {
            assert_eq!(
                std::fs::read(destination.join(format!("file-{index}"))).unwrap(),
                vec![index; FILE_BYTES]
            );
        }
        fake.assert_reaped().await;
    }
}

#[tokio::test]
async fn interrupted_staging_preserves_old_and_suppresses_delete_and_source_removal() {
    const FILE_BYTES: usize = 8 * 1024 * 1024;
    for (pull, peer_loss) in [(false, true), (true, true), (false, false), (true, false)] {
        let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
        let source = fake.root.path().join("source");
        let destination = fake.root.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        // One earlier file must publish before the failure. Its confirmed
        // progress should still be visible, but SOURCE removal must not run.
        std::fs::write(source.join("a-first"), b"committed before interruption").unwrap();
        let new = vec![b'n'; FILE_BYTES];
        std::fs::write(source.join("file"), &new).unwrap();
        std::fs::write(destination.join("file"), b"OLD").unwrap();
        std::fs::write(destination.join("stale"), b"keep on failure").unwrap();

        let mut flags = vec![
            "--json",
            "--perf",
            "--delete",
            "--parallel=1",
            // The pull cannot finish reserving a payload chunk before the
            // test deadline. Failure must wake pacing, not wait for tokens.
            if pull {
                "--bwlimit=1KB"
            } else {
                "--bwlimit=512KB"
            },
        ];
        if !pull {
            flags.push("--remove-source-files");
        }
        let child = fake
            .copy_command(&source, &destination, pull, &flags)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let cli_pid = child.id().unwrap();
        let copy = child.wait_with_output();
        tokio::pin!(copy);
        let interrupt = async {
            loop {
                let partial = destination.join("a-first").is_file()
                    && std::fs::read_dir(&destination).unwrap().any(|entry| {
                        let entry = entry.unwrap();
                        entry
                            .file_name()
                            .as_encoded_bytes()
                            .starts_with(b".sy-stage-")
                            && std::fs::metadata(entry.path().join("contents")).is_ok_and(
                                |metadata| {
                                    metadata.len() < FILE_BYTES as u64
                                        && (pull || metadata.len() > 0)
                                },
                            )
                    });
                if partial {
                    if pull {
                        // Let the process pipe deliver the chunk so PULL
                        // waits inside pacing before we interrupt it.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (signal, pid) = if peer_loss {
                (
                    "-KILL",
                    std::fs::read_to_string(fake.root.path().join("pid")).unwrap(),
                )
            } else {
                ("-INT", cli_pid.to_string())
            };
            assert!(Command::new("/bin/kill")
                .args([signal, &pid])
                .status()
                .await
                .unwrap()
                .success());
        };
        tokio::select! {
            output = &mut copy => panic!("copy exited before interruption: {}", String::from_utf8_lossy(&output.unwrap().stderr)),
            result = tokio::time::timeout(Duration::from_secs(25), interrupt) => {
                assert!(result.is_ok(), "no active stage: pull={pull}, peer_loss={peer_loss}");
            },
        }
        let output = tokio::time::timeout(Duration::from_secs(20), copy)
            .await
            .expect("interrupted transfer did not drain")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        if !peer_loss {
            assert!(stderr.contains("sync cancelled"), "{stderr}");
        }
        let events = assert_terminal_reports(&output, false);
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "create" && event["path"] == "a-first"),
            "missing confirmed publication: {events:?}"
        );
        for root in [&source, &destination] {
            assert_eq!(
                std::fs::read(root.join("a-first")).unwrap(),
                b"committed before interruption"
            );
        }
        assert!(!events
            .iter()
            .any(|event| matches!(event["type"].as_str(), Some("update" | "delete"))));
        assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"OLD");
        assert_eq!(
            std::fs::read(destination.join("stale")).unwrap(),
            b"keep on failure"
        );
        assert_eq!(std::fs::read(source.join("file")).unwrap(), new);
        if pull || !peer_loss {
            // Local and cooperating remote cleanup is joined. An agent killed
            // outright cannot clean its stage.
            assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 3);
        }
        fake.assert_reaped().await;
    }
}

#[tokio::test]
async fn io_timeout_allows_healthy_bandwidth_limited_push_and_pull() {
    let fake = FakeSsh::new("exec \"$SY_TEST_AGENT\" __serve");
    let source = fake.root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let bytes = vec![b'x'; 4 * 1024 * 1024];
    std::fs::write(source.join("payload"), &bytes).unwrap();
    // Warm the launcher before applying a short application handshake deadline.
    let preview = fake
        .copy(
            &source,
            &fake.root.path().join("preview"),
            false,
            &["--dry-run"],
        )
        .await;
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let copies = [false, true].map(|pull| {
        let (fake, source) = (&fake, &source);
        let destination = fake.root.path().join(if pull { "pull" } else { "push" });
        let started = std::time::Instant::now();
        async move {
            let output = fake
                .copy(
                    source,
                    &destination,
                    pull,
                    &["--timeout=2", "--bwlimit=512KB", "--parallel=1"],
                )
                .await;
            (pull, destination, output, started.elapsed())
        }
    });
    let [push, pull] = copies;
    let (push, pull) = tokio::join!(push, pull);
    for (pull, destination, output, elapsed) in [push, pull] {
        assert!(
            output.status.success(),
            "pull={pull}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            elapsed >= Duration::from_secs(6),
            "pacing was bypassed: {elapsed:?}"
        );
        assert_eq!(std::fs::read(destination.join("payload")).unwrap(), bytes);
    }
}

#[tokio::test]
async fn io_timeout_bounds_a_silent_application_handshake() {
    let fake = FakeSsh::new("exec /bin/sleep 60");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"keep").unwrap();
    let started = tokio::time::Instant::now();
    let output = fake
        .copy(
            &source,
            &destination,
            false,
            // Allow macOS to validate the freshly written launcher before
            // enforcing the application deadline on its silent transport.
            &["--timeout=6", "--contimeout=1", "--json"],
        )
        .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("application handshake timed out"),
        "{stderr}"
    );
    assert!(started.elapsed() < Duration::from_secs(18));
    assert!(!destination.exists());
    fake.assert_reaped().await;
    assert_terminal_reports(&output, false);
}

#[tokio::test]
async fn sigint_during_silent_application_handshake_reaps_connector() {
    signal_during_silent_handshake("-INT").await;
}

#[tokio::test]
async fn sigterm_during_silent_application_handshake_reaps_connector() {
    signal_during_silent_handshake("-TERM").await;
}

async fn signal_during_silent_handshake(signal: &str) {
    // No --timeout. Keep the silent connector alive longer than the wait
    // below, but bound its lifetime even if the test fails.
    let fake = FakeSsh::new("exec /bin/sleep 8");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"not sent").unwrap();
    let child = fake
        .copy_command(&source, &destination, false, &["--json", "--perf"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let cli_pid = child.id().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !fake.root.path().join("pid").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connector never started");
    assert!(Command::new("/bin/kill")
        .args([signal, &cli_pid])
        .status()
        .await
        .unwrap()
        .success());
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("silent handshake cancellation was not bounded")
        .unwrap();
    fake.assert_reaped().await;
    assert!(!destination.exists());
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("sync cancelled"),
        "{output:?}"
    );
    assert_terminal_reports(&output, false);
}

#[tokio::test]
async fn interrupt_during_successful_connector_exit_is_not_reported_as_success() {
    let fake = FakeSsh::new(
        "\"$SY_TEST_AGENT\" __serve || exit 91\nexec 1>&-\nprintf completed > \"$SY_TEST_COMPLETED\"\ni=0\nwhile [ ! -f \"$SY_TEST_RELEASE\" ]; do\n    [ \"$i\" -lt 120 ] || exit 92\n    i=$((i + 1))\n    /bin/sleep 0.05\ndone",
    );
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"published").unwrap();
    let child = fake
        .copy_command(&source, &destination, false, &["--json", "--perf"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let cli_pid = child.id().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !fake.root.path().join("completed").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the peer must finish before SIGINT");
    assert!(Command::new("/bin/kill")
        .args(["-INT", &cli_pid])
        .status()
        .await
        .unwrap()
        .success());
    // Give the CLI time to observe the signal while its SSH child is still
    // alive, then let the child exit successfully.
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(fake.root.path().join("release"), b"exit").unwrap();
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("connector cancellation was not bounded")
        .unwrap();
    fake.assert_reaped().await;
    assert_eq!(
        std::fs::read(destination.join("file")).unwrap(),
        b"published"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("sync cancelled"),
        "{output:?}"
    );
    assert_terminal_reports(&output, false);
}

#[tokio::test]
async fn completed_responses_do_not_allow_forever_hanging_ssh() {
    let fake = FakeSsh::new("\"$SY_TEST_AGENT\" __serve || exit 91\nprintf completed > \"$SY_TEST_COMPLETED\"\nexec /bin/sleep 60");
    let source = fake.root.path().join("source");
    let destination = fake.root.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"published before timeout").unwrap();
    let output = fake
        .copy(&source, &destination, false, &["--json", "--perf"])
        .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("completion exceeded its shutdown deadline"),
        "{stderr}"
    );
    assert!(fake.root.path().join("completed").exists());
    assert_eq!(
        std::fs::read(destination.join("file")).unwrap(),
        b"published before timeout"
    );
    assert_eq!(
        std::fs::read(source.join("file")).unwrap(),
        b"published before timeout"
    );
    fake.assert_reaped().await;
    let events = assert_terminal_reports(&output, false);
    assert!(events
        .iter()
        .any(|event| event["type"] == "create" && event["path"] == "file"));
}
