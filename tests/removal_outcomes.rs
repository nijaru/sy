//! Confirmed deletion results through the actual CLI and output surfaces.
#![cfg(unix)]

#[test]
fn depth_safe_directory_deletion_does_not_require_empty_directories_at_preflight() {
    for backup in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        std::fs::create_dir(destination.path().join("obsolete")).unwrap();
        std::fs::write(destination.path().join("obsolete/file"), b"old").unwrap();
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_sy"));
        command
            .arg(format!("{}/", source.path().display()))
            .arg(destination.path())
            .args(["--delete", "--max-delete=100%", "--json", "--no-hooks"]);
        if backup {
            command.arg("--backup");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "backup={backup}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(source.path().is_dir());
        assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 0);
        assert!(!destination.path().join("obsolete/file").exists());
        if backup {
            assert_eq!(
                std::fs::read(destination.path().join("obsolete/file~")).unwrap(),
                b"old"
            );
            assert_eq!(
                std::fs::read_dir(destination.path().join("obsolete"))
                    .unwrap()
                    .count(),
                1
            );
        } else {
            assert!(!destination.path().join("obsolete").exists());
        }
        let events = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let summary = events
            .iter()
            .find(|event| event["type"] == "summary")
            .unwrap();
        assert_eq!(summary["files_deleted"], if backup { 1 } else { 2 });
        let mut deleted = events
            .iter()
            .filter(|event| event["type"] == "delete")
            .map(|event| event["path"].as_str().unwrap())
            .collect::<Vec<_>>();
        deleted.sort_unstable();
        assert_eq!(
            deleted,
            if backup {
                vec!["obsolete/file"]
            } else {
                vec!["obsolete", "obsolete/file"]
            }
        );
    }
}

#[test]
fn deletion_events_report_confirmed_file_and_link_removals_with_backups() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target");
    std::fs::write(&target, b"outside").unwrap();
    std::fs::write(destination.path().join("gone"), b"old").unwrap();
    std::os::unix::fs::symlink(&target, destination.path().join("old-link")).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(format!("{}/", source.path().display()))
        .arg(destination.path())
        .args([
            "--delete",
            "--max-delete=100%",
            "--backup",
            "--json",
            "--no-hooks",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(destination.path().join("gone~")).unwrap(),
        b"old"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"outside");
    assert!(!destination.path().join("gone").exists());
    assert!(std::fs::symlink_metadata(destination.path().join("old-link")).is_err());
    assert!(!destination.path().join("old-link~").exists());
    let events = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let summary = events
        .iter()
        .find(|event| event["type"] == "summary")
        .unwrap();
    assert_eq!(summary["files_deleted"], 2);
    let mut deleted = events
        .iter()
        .filter(|event| event["type"] == "delete")
        .map(|event| event["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    deleted.sort_unstable();
    assert_eq!(deleted, ["gone", "old-link"]);
}
