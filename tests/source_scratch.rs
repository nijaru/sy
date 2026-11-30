//! Exercise the real session entrypoint: controller journals must not touch the
//! source before a scanner reports an unsafe temporary-directory configuration.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn snapshot(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    fn visit(path: &Path, entries: &mut Vec<(PathBuf, SystemTime)>) {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        entries.push((path.to_path_buf(), metadata.modified().unwrap()));
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = Vec::new();
    visit(root, &mut entries);
    entries.sort();
    entries
}

#[test]
fn cli_refuses_source_side_scratch_before_session_journals() {
    let source = tempfile::TempDir::new().unwrap();
    let dest = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(source.path().join("nested")).unwrap();
    std::fs::write(source.path().join("file"), b"source").unwrap();
    std::fs::write(dest.path().join("extra"), b"must survive").unwrap();
    let before = snapshot(source.path());
    for scratch in [source.path().to_path_buf(), source.path().join("nested")] {
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .args(["--delete", "--max-delete", "100%"])
            .arg(format!("{}/", source.path().display()))
            .arg(dest.path())
            .env("TMPDIR", &scratch)
            .env("TMP", &scratch)
            .env("TEMP", &scratch)
            .output()
            .unwrap();
        assert_eq!(
            snapshot(source.path()),
            before,
            "source names/mtimes changed"
        );
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("temporary directory is inside scanned root"),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(source.path().join("file")).unwrap(),
            b"source"
        );
        assert_eq!(
            std::fs::read(dest.path().join("extra")).unwrap(),
            b"must survive"
        );
        assert!(!dest.path().join("file").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_interrupt_during_discovery_joins_scan_scratch_owners() {
    use std::process::Stdio;
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let dest = root.path().join("dest");
    let scratch = root.path().join("scratch");
    for directory in [&source, &dest, &scratch] {
        std::fs::create_dir(directory).unwrap();
    }
    for index in 0..16384 {
        std::fs::File::create(source.join(format!("ordinary-file-{index:06}"))).unwrap();
    }
    for flags in [&["--dry-run"][..], &["--checksum"][..]] {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"))
            .args(flags)
            .arg(format!("{}/", source.display()))
            .arg(&dest)
            .env("TMPDIR", &scratch)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "sync exited before scan"
                );
                if std::fs::read_dir(&scratch).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("sy-scan-")
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let pid = i32::try_from(child.id().unwrap()).unwrap();
        // SAFETY: the still-owned child cannot have its PID reused before wait.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("local sync interrupted"),
            "{output:?}"
        );
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn cli_resolves_scratch_and_source_aliases_but_accepts_temp_ancestor() {
    use std::os::unix::fs::symlink;
    let parent = tempfile::TempDir::new().unwrap();
    let source = parent.path().join("source");
    let scratch_alias = parent.path().join("scratch-alias");
    let source_alias = parent.path().join("source-alias");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"source").unwrap();
    symlink(&source, &scratch_alias).unwrap();
    symlink(&source, &source_alias).unwrap();
    let dest = tempfile::TempDir::new().unwrap();
    let before = snapshot(&source);
    let parent_path = parent.path().to_path_buf();
    for (root, scratch, succeeds) in [
        (&source, &scratch_alias, false),
        (&source_alias, &source, false),
        (&source, &parent_path, true),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg(format!("{}/", root.display()))
            .arg(dest.path())
            .env("TMPDIR", scratch)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            succeeds,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(snapshot(&source), before);
    }
    assert_eq!(std::fs::read(dest.path().join("file")).unwrap(), b"source");
}
