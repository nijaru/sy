//! Metadata tests — permissions, symlinks, hardlinks, xattrs, archive mode.
//!
//! Consolidates: archive_mode_test.rs, hardlink_test.rs, symlink_overwrite_test.rs.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use tempfile::TempDir;

fn sy_bin() -> String {
    env!("CARGO_BIN_EXE_sy").to_string()
}

fn setup_test_dir() -> (TempDir, TempDir) {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    Command::new("git")
        .args(["init"])
        .current_dir(source.path())
        .output()
        .unwrap();
    (source, dest)
}

fn sync_args<'a>(source: &'a TempDir, dest: &'a TempDir, extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        format!("{}/", source.path().display()),
        dest.path().to_str().unwrap().to_string(),
        "--exclude-vcs".to_string(),
    ];
    for e in extra {
        args.push(e.to_string());
    }
    args
}

#[test]
fn metadata_update_isolates_an_excluded_source_alias() {
    use std::os::unix::fs::PermissionsExt;

    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    let selected = source.path().join("a");
    let excluded = source.path().join("b");
    let target = dest.path().join("a");
    fs::write(&selected, b"same").unwrap();
    fs::write(&excluded, b"same").unwrap();
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&excluded, fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(&excluded, &target).unwrap();
    let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(&selected, time).unwrap();
    filetime::set_file_mtime(&excluded, time).unwrap();
    let identity = fs::metadata(&excluded).unwrap().ino();

    let mut source_operand = source.path().as_os_str().to_os_string();
    source_operand.push("/");
    let output = Command::new(sy_bin())
        .arg(source_operand)
        .arg(dest.path())
        .args(["--preserve-permissions", "--exclude", "b"])
        .output()
        .unwrap();

    // Pairwise source/destination identity checks cannot protect this alias:
    // the destination aliases a different, excluded source entry.
    assert_eq!(fs::metadata(&excluded).unwrap().mode() & 0o7777, 0o644);
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(fs::metadata(&excluded).unwrap().ino(), identity);
    assert_ne!(fs::metadata(&target).unwrap().ino(), identity);
    assert_eq!(fs::read(&selected).unwrap(), b"same");
    assert_eq!(fs::read(&excluded).unwrap(), b"same");
    assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 1);
    assert!(
        output.status.success(),
        "metadata isolation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_archive_mode_preserves_permissions() {
    let (source, dest) = setup_test_dir();

    let file = source.path().join("file.txt");
    fs::write(&file, "content").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &["--archive"]))
            .output()
            .unwrap();

        assert!(output.status.success());

        let dest_file = dest.path().join("file.txt");
        let perms = fs::metadata(&dest_file).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o755);
    }
}

#[test]
fn test_symlink_preserve() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("target.txt"), "target").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &[]))
            .output()
            .unwrap();

        assert!(output.status.success());

        let dest_link = dest.path().join("link.txt");
        let meta = fs::symlink_metadata(&dest_link).unwrap();
        assert!(meta.is_symlink());
        assert_eq!(
            fs::read_link(&dest_link).unwrap().to_str().unwrap(),
            "target.txt"
        );
    }
}

#[test]
fn test_symlink_overwrite() {
    let (source, dest) = setup_test_dir();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("old_target.txt", dest.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink("new_target.txt", source.path().join("link.txt")).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &[]))
            .output()
            .unwrap();

        assert!(output.status.success());

        let dest_link = dest.path().join("link.txt");
        let meta = fs::symlink_metadata(&dest_link).unwrap();
        assert!(meta.is_symlink());
        assert_eq!(
            fs::read_link(&dest_link).unwrap().to_str().unwrap(),
            "new_target.txt"
        );
    }
}

#[test]
fn test_symlink_over_regular_file() {
    let (source, dest) = setup_test_dir();

    fs::write(dest.path().join("file.txt"), "old").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target.txt", source.path().join("file.txt")).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &["--ignore-times"]))
            .output()
            .unwrap();

        assert!(output.status.success());

        let dest_file = dest.path().join("file.txt");
        let meta = fs::symlink_metadata(&dest_file).unwrap();
        assert!(meta.is_symlink());
    }
}

#[test]
fn test_multiple_symlinks_same_target() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("target.txt"), "target").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target.txt", source.path().join("link1.txt")).unwrap();
        std::os::unix::fs::symlink("target.txt", source.path().join("link2.txt")).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &[]))
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(
            fs::read_link(dest.path().join("link1.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "target.txt"
        );
        assert_eq!(
            fs::read_link(dest.path().join("link2.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "target.txt"
        );
    }
}

#[test]
fn test_hardlink_preservation() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("original.txt"), "content").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::hard_link(
            source.path().join("original.txt"),
            source.path().join("hardlink.txt"),
        )
        .unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &["--preserve-hardlinks"]))
            .output()
            .unwrap();

        assert!(output.status.success());
        assert!(dest.path().join("original.txt").exists());
        assert!(dest.path().join("hardlink.txt").exists());
        assert_eq!(
            fs::read_to_string(dest.path().join("original.txt")).unwrap(),
            fs::read_to_string(dest.path().join("hardlink.txt")).unwrap()
        );

        let orig_meta = fs::metadata(dest.path().join("original.txt")).unwrap();
        let link_meta = fs::metadata(dest.path().join("hardlink.txt")).unwrap();
        assert_eq!(orig_meta.ino(), link_meta.ino());
    }
}

#[test]
fn test_hardlink_not_preserved_without_flag() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("original.txt"), "content").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::hard_link(
            source.path().join("original.txt"),
            source.path().join("hardlink.txt"),
        )
        .unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &[]))
            .output()
            .unwrap();

        assert!(output.status.success());
        assert!(dest.path().join("original.txt").exists());
        assert!(dest.path().join("hardlink.txt").exists());

        let orig_meta = fs::metadata(dest.path().join("original.txt")).unwrap();
        let link_meta = fs::metadata(dest.path().join("hardlink.txt")).unwrap();
        assert_ne!(orig_meta.ino(), link_meta.ino());
    }
}

#[test]
fn test_xattr_preservation() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    #[cfg(unix)]
    {
        if xattr::set(source.path().join("file.txt"), "user.test", b"value").is_ok() {
            let output = Command::new(sy_bin())
                .args(sync_args(&source, &dest, &["--preserve-xattrs"]))
                .output()
                .unwrap();

            assert!(output.status.success());
            let dest_xattr = xattr::get(dest.path().join("file.txt"), "user.test").unwrap();
            assert_eq!(dest_xattr, Some(b"value".to_vec()));
        }
    }
}

#[test]
fn test_xattr_not_preserved_without_flag() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    #[cfg(unix)]
    {
        if xattr::set(source.path().join("file.txt"), "user.test", b"value").is_ok() {
            let output = Command::new(sy_bin())
                .args(sync_args(&source, &dest, &[]))
                .output()
                .unwrap();

            assert!(output.status.success());
            let dest_xattr = xattr::get(dest.path().join("file.txt"), "user.test").unwrap();
            assert_eq!(dest_xattr, None);
        }
    }
}

#[test]
fn test_directory_permissions_preserved() {
    let (source, dest) = setup_test_dir();

    let dir = source.path().join("subdir");
    fs::create_dir(&dir).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &["--archive"]))
            .output()
            .unwrap();

        assert!(output.status.success());
        let dest_dir = dest.path().join("subdir");
        let perms = fs::metadata(&dest_dir).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o700);
    }
}

#[test]
fn test_archive_includes_git_directory() {
    let (source, dest) = setup_test_dir();

    // Create .git directory with content
    fs::create_dir_all(source.path().join(".git/objects")).unwrap();
    fs::write(source.path().join(".git/config"), "[core]").unwrap();
    fs::write(source.path().join(".git/objects/abc"), "data").unwrap();

    // Sync with --archive
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--archive",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join(".git/config").exists());
    assert!(dest.path().join(".git/objects/abc").exists());
}

#[test]
fn test_archive_includes_hidden_files() {
    let (source, dest) = setup_test_dir();

    // Create hidden files
    fs::write(source.path().join(".hidden"), "hidden content").unwrap();
    fs::write(source.path().join(".config"), "config content").unwrap();

    // Sync with --archive
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--archive",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join(".hidden").exists());
    assert!(dest.path().join(".config").exists());
}

#[test]
fn test_archive_syncs_gitignored_files() {
    let (source, dest) = setup_test_dir();

    // Create .gitignore and ignored file
    fs::write(source.path().join(".gitignore"), "*.log\n").unwrap();
    fs::write(source.path().join("file.txt"), "content").unwrap();
    fs::write(source.path().join("debug.log"), "log content").unwrap();

    // Sync with --archive (should include gitignored files)
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--archive",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert!(dest.path().join("debug.log").exists());
}

#[test]
fn test_archive_is_complete_backup() {
    let (source, dest) = setup_test_dir();

    // Create various file types
    fs::write(source.path().join("file.txt"), "content").unwrap();
    fs::write(source.path().join(".hidden"), "hidden").unwrap();
    fs::create_dir_all(source.path().join("subdir")).unwrap();
    fs::write(source.path().join("subdir/nested.txt"), "nested").unwrap();

    // Sync with --archive
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--archive",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert!(dest.path().join(".hidden").exists());
    assert!(dest.path().join("subdir/nested.txt").exists());
}

#[test]
fn test_exclude_vcs_excludes_git() {
    let (source, dest) = setup_test_dir();

    // Create .git directory with content
    fs::create_dir_all(source.path().join(".git/objects")).unwrap();
    fs::write(source.path().join(".git/config"), "[core]").unwrap();
    fs::write(source.path().join("file.txt"), "content").unwrap();

    // Sync with --exclude-vcs
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert!(!dest.path().join(".git").exists());
}

#[test]
fn test_hardlink_creation() {
    let (source, dest) = setup_test_dir();

    // Create hard linked files
    fs::write(source.path().join("original.txt"), "content").unwrap();
    fs::hard_link(
        source.path().join("original.txt"),
        source.path().join("link.txt"),
    )
    .unwrap();

    // Sync with --preserve-hardlinks
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
            "--preserve-hardlinks",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("original.txt").exists());
    assert!(dest.path().join("link.txt").exists());
}

#[test]
fn test_hardlink_set() {
    let (source, dest) = setup_test_dir();

    // Create multiple hard linked files
    fs::write(source.path().join("file1.txt"), "content").unwrap();
    fs::hard_link(
        source.path().join("file1.txt"),
        source.path().join("file2.txt"),
    )
    .unwrap();
    fs::hard_link(
        source.path().join("file1.txt"),
        source.path().join("file3.txt"),
    )
    .unwrap();

    // Sync with --preserve-hardlinks
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
            "--preserve-hardlinks",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // All three files should be hard linked
    let meta1 = fs::metadata(dest.path().join("file1.txt")).unwrap();
    let meta2 = fs::metadata(dest.path().join("file2.txt")).unwrap();
    let meta3 = fs::metadata(dest.path().join("file3.txt")).unwrap();
    assert_eq!(meta1.ino(), meta2.ino());
    assert_eq!(meta2.ino(), meta3.ino());
}

#[test]
fn test_hardlinks_across_directories() {
    let (source, dest) = setup_test_dir();

    // Create hard links across directories
    fs::create_dir_all(source.path().join("dir1")).unwrap();
    fs::create_dir_all(source.path().join("dir2")).unwrap();
    fs::write(source.path().join("dir1/file.txt"), "content").unwrap();
    fs::hard_link(
        source.path().join("dir1/file.txt"),
        source.path().join("dir2/link.txt"),
    )
    .unwrap();

    // Sync with --preserve-hardlinks
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
            "--preserve-hardlinks",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("dir1/file.txt").exists());
    assert!(dest.path().join("dir2/link.txt").exists());
}

#[test]
fn test_sync_overwrites_existing_symlink() {
    let (source, dest) = setup_test_dir();

    // Create symlink in source
    std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();

    // Create different symlink in dest
    std::os::unix::fs::symlink("other.txt", dest.path().join("link.txt")).unwrap();

    // Sync should overwrite
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    let link_target = fs::read_link(dest.path().join("link.txt")).unwrap();
    assert_eq!(link_target, std::path::PathBuf::from("target.txt"));
}

#[test]
fn test_sync_symlink_to_empty_dest() {
    let (source, dest) = setup_test_dir();

    // Create symlink in source
    std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();

    // Sync to empty dest
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    // Use symlink_metadata since Path::exists() follows symlinks (returns false for dangling symlinks)
    assert!(fs::symlink_metadata(dest.path().join("link.txt")).is_ok());
    let link_target = fs::read_link(dest.path().join("link.txt")).unwrap();
    assert_eq!(link_target, std::path::PathBuf::from("target.txt"));
}

#[test]
fn test_sync_skips_identical_symlink() {
    let (source, dest) = setup_test_dir();

    // Create identical symlinks
    std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();
    std::os::unix::fs::symlink("target.txt", dest.path().join("link.txt")).unwrap();

    // Sync should skip (identical)
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
}

#[test]
#[cfg(unix)]
fn test_archive_short_flag_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let (source, dest) = setup_test_dir();

    // Create file with specific permissions
    let file_path = source.path().join("script.sh");
    fs::write(&file_path, "#!/bin/bash\necho hello").unwrap();

    // Set executable permission (755)
    let mut perms = fs::metadata(&file_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&file_path, perms).unwrap();

    // Run with -a
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
            "-a",
        ])
        .output()
        .unwrap();

    assert!(output.status.success(), "sy -a failed");

    // Verify permissions preserved
    let dest_perms = fs::metadata(dest.path().join("script.sh"))
        .unwrap()
        .permissions();
    assert_eq!(
        dest_perms.mode() & 0o777,
        0o755,
        "Permissions should be preserved"
    );
}

#[cfg(unix)]
#[test]
fn archive_preservation_overrides_leave_mode_time_and_skipped_links_alone() {
    use filetime::{set_file_mtime, FileTime};
    use std::os::unix::fs::{symlink, PermissionsExt};

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let from = source.join("file");
    let to = destination.join("file");
    fs::write(&from, b"same").unwrap();
    fs::write(&to, b"same").unwrap();
    fs::set_permissions(&from, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&to, fs::Permissions::from_mode(0o644)).unwrap();
    set_file_mtime(&from, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
    let old_time = FileTime::from_unix_time(1_700_000_005, 0);
    set_file_mtime(&to, old_time).unwrap();
    symlink("missing target", source.join("link")).unwrap();
    fs::write(destination.join("link"), b"protected").unwrap();

    let output = Command::new(sy_bin())
        .arg(format!("{}/", source.display()))
        .arg(&destination)
        .args([
            "-alpt",
            "--no-perms",
            "--no-times",
            "--no-links",
            "--checksum",
            "--delete",
            "--max-delete=0",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let metadata = fs::metadata(&to).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
    assert_eq!(FileTime::from_last_modification_time(&metadata), old_time);
    assert_eq!(fs::read(destination.join("link")).unwrap(), b"protected");
}

#[test]
fn read_only_destination_directory_refuses_planned_child_mutations() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid takes no arguments. Root can write to a 0555 directory.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    for change in ["create", "update", "delete"] {
        let source = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        let source_sub = source.path().join("sub");
        let dest_sub = dest.path().join("sub");
        let source_file = source_sub.join("file");
        let dest_file = dest_sub.join("file");
        fs::create_dir(&source_sub).unwrap();
        fs::write(&source_file, b"old").unwrap();
        fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o555)).unwrap();

        let run = |flags: &[&str]| {
            Command::new(sy_bin())
                .args(["-a", "--delete", "--max-delete=unlimited"])
                .args(flags)
                .arg(source.path().join(""))
                .arg(dest.path())
                .output()
                .unwrap()
        };
        for flag in [&[][..], &["--dry-run"], &[]] {
            let output = run(flag);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o755)).unwrap();
        match change {
            "create" => fs::write(source_sub.join("new"), b"new").unwrap(),
            "update" => fs::write(&source_file, b"updated data").unwrap(),
            "delete" => fs::remove_file(&source_file).unwrap(),
            _ => unreachable!(),
        }
        fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o555)).unwrap();
        let previews = [run(&["--dry-run"]), run(&[])];
        let final_mode = fs::metadata(&dest_sub).unwrap().permissions().mode() & 0o777;
        // Restore access for fixture cleanup even if a diagnostic assertion fails.
        fs::set_permissions(&source_sub, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&dest_sub, fs::Permissions::from_mode(0o755)).unwrap();
        for output in previews {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{change} unexpectedly succeeded");
            assert!(
                stderr.contains(
                    "destination directory sub is not writable for planned child changes"
                ),
                "{change}: {stderr}"
            );
        }
        assert_eq!(final_mode, 0o555);
        assert_eq!(fs::read(&dest_file).unwrap(), b"old");
        assert!(!dest_sub.join("new").exists());
    }
}

#[test]
fn follow_mode_identifies_directory_symlinks_inside_source_tree() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    fs::create_dir(source.path().join("real")).unwrap();
    std::os::unix::fs::symlink("real", source.path().join("alias")).unwrap();
    for follow in ["-L", "--links=follow"] {
        let output = Command::new(sy_bin())
            .args(["-a", follow])
            .arg(source.path().join(""))
            .arg(dest.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot follow directory symlink alias"),
            "{stderr}"
        );
        assert!(
            stderr.contains("only regular-file targets are supported"),
            "{stderr}"
        );
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
    }
}
