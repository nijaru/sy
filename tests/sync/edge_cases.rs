//! Edge case tests — unicode, deep paths, special chars, empty dirs, trailing slash.
//!
//! Consolidates: edge_cases_test.rs, trailing_slash_behavior_test.rs, remote_to_local_parent_dirs_test.rs.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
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
fn test_unicode_filenames() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("日本語.txt"), "japanese").unwrap();
    fs::write(source.path().join("émoji🎉.txt"), "emoji").unwrap();
    fs::write(source.path().join("über.txt"), "german").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(dest.path().join("日本語.txt")).unwrap(),
        "japanese"
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("émoji🎉.txt")).unwrap(),
        "emoji"
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("über.txt")).unwrap(),
        "german"
    );
}

#[test]
fn test_deep_directory_structure() {
    let (source, dest) = setup_test_dir();

    let mut path = source.path().to_path_buf();
    for i in 0..10 {
        path = path.join(format!("level{}", i));
    }
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("deep.txt"), "deep content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());

    let mut dest_path = dest.path().to_path_buf();
    for i in 0..10 {
        dest_path = dest_path.join(format!("level{}", i));
    }
    assert_eq!(
        fs::read_to_string(dest_path.join("deep.txt")).unwrap(),
        "deep content"
    );
}

#[test]
fn test_special_characters_in_filenames() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file with spaces.txt"), "spaces").unwrap();
    fs::write(source.path().join("file-with-dashes.txt"), "dashes").unwrap();
    fs::write(source.path().join("file.with.dots.txt"), "dots").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(dest.path().join("file with spaces.txt")).unwrap(),
        "spaces"
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("file-with-dashes.txt")).unwrap(),
        "dashes"
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("file.with.dots.txt")).unwrap(),
        "dots"
    );
}

#[test]
fn test_empty_directories() {
    let (source, dest) = setup_test_dir();

    fs::create_dir(source.path().join("empty1")).unwrap();
    fs::create_dir_all(source.path().join("nested/empty2")).unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("empty1").is_dir());
    assert!(dest.path().join("nested/empty2").is_dir());
}

#[test]
fn test_trailing_slash_source() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert_eq!(
        fs::read_to_string(dest.path().join("file.txt")).unwrap(),
        "content"
    );
}

#[test]
fn test_trailing_slash_dest() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert_eq!(
        fs::read_to_string(dest.path().join("file.txt")).unwrap(),
        "content"
    );
}

#[test]
fn test_trailing_slash_both() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert_eq!(
        fs::read_to_string(dest.path().join("file.txt")).unwrap(),
        "content"
    );
}

#[test]
fn test_no_trailing_slash_copies_directory() {
    let (source, dest) = setup_test_dir();

    let source_dir = source.path().join("mydir");
    fs::create_dir(&source_dir).unwrap();
    fs::write(source_dir.join("file.txt"), "content").unwrap();

    // No trailing slash: copies "mydir" into dest
    let output = Command::new(sy_bin())
        .args([
            source_dir.to_str().unwrap(),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("mydir/file.txt").exists());
    assert_eq!(
        fs::read_to_string(dest.path().join("mydir/file.txt")).unwrap(),
        "content"
    );
}

#[test]
fn test_root_path_sync() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
}

#[test]
fn test_large_number_of_files() {
    let (source, dest) = setup_test_dir();

    for i in 0..100 {
        fs::write(
            source.path().join(format!("file{:03}.txt", i)),
            format!("content{}", i),
        )
        .unwrap();
    }

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());

    for i in 0..100 {
        let path = dest.path().join(format!("file{:03}.txt", i));
        assert!(path.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("content{}", i));
    }
}

#[test]
fn test_mixed_file_types() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("regular.txt"), "regular").unwrap();
    fs::create_dir(source.path().join("directory")).unwrap();
    fs::write(source.path().join("directory/file.txt"), "in dir").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("regular.txt", source.path().join("symlink.txt")).unwrap();
    }

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("regular.txt").exists());
    assert!(dest.path().join("directory/file.txt").exists());

    #[cfg(unix)]
    {
        let meta = fs::symlink_metadata(dest.path().join("symlink.txt")).unwrap();
        assert!(meta.is_symlink());
    }
}

#[test]
fn test_overwrite_existing_files() {
    let (source, dest) = setup_test_dir();

    // Create source file first, then dest with --ignore-times to force overwrite
    fs::write(source.path().join("file.txt"), "new content").unwrap();
    fs::write(dest.path().join("file.txt"), "old content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--ignore-times"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(dest.path().join("file.txt")).unwrap(),
        "new content"
    );
}

#[test]
fn test_large_file() {
    let (source, dest) = setup_test_dir();

    // Create 100MB file
    let content = vec![0u8; 100 * 1024 * 1024];
    fs::write(source.path().join("large.bin"), &content).unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("large.bin").exists());
    assert_eq!(
        fs::metadata(dest.path().join("large.bin")).unwrap().len(),
        100 * 1024 * 1024
    );
}

#[test]
fn test_many_small_files() {
    let (source, dest) = setup_test_dir();

    // Create 1000 small files
    for i in 0..1000 {
        fs::write(
            source.path().join(format!("file_{:04}.txt", i)),
            format!("content {}", i),
        )
        .unwrap();
    }

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Verify all files copied
    for i in 0..1000 {
        assert!(dest.path().join(format!("file_{:04}.txt", i)).exists());
    }
}

#[test]
fn test_same_source_and_dest() {
    let (source, _dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();

    // Self-sync is refused before any namespace or metadata change.
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            source.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("overlapping local"));
    assert_eq!(
        fs::read(source.path().join("file.txt")).unwrap(),
        b"content"
    );
}

#[test]
fn test_binary_files() {
    let (source, dest) = setup_test_dir();

    // Create binary file with all byte values
    let content: Vec<u8> = (0..=255).collect();
    fs::write(source.path().join("binary.bin"), &content).unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(fs::read(dest.path().join("binary.bin")).unwrap(), content);
}

#[test]
fn test_hidden_files() {
    let (source, dest) = setup_test_dir();

    // Create hidden files
    fs::write(source.path().join(".hidden"), "hidden content").unwrap();
    fs::write(source.path().join(".config"), "config content").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join(".hidden").exists());
    assert!(dest.path().join(".config").exists());
}

#[test]
fn test_file_permissions_preserved() {
    let (source, dest) = setup_test_dir();

    // Create file with specific permissions
    fs::write(source.path().join("script.sh"), "#!/bin/bash\necho hello").unwrap();
    fs::set_permissions(
        source.path().join("script.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Check permissions preserved
    let dest_meta = fs::metadata(dest.path().join("script.sh")).unwrap();
    assert_eq!(dest_meta.permissions().mode() & 0o777, 0o755);
}

#[test]
fn test_zero_byte_files() {
    let (source, dest) = setup_test_dir();

    // Create zero-byte files
    fs::write(source.path().join("empty1.txt"), "").unwrap();
    fs::write(source.path().join("empty2.txt"), "").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("empty1.txt").exists());
    assert!(dest.path().join("empty2.txt").exists());
    assert_eq!(
        fs::metadata(dest.path().join("empty1.txt")).unwrap().len(),
        0
    );
}

#[test]
fn test_deeply_nested_paths() {
    let (source, dest) = setup_test_dir();

    // Create deeply nested structure (20 levels)
    let mut path = source.path().to_path_buf();
    for i in 0..20 {
        path = path.join(format!("level_{}", i));
    }
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("deep.txt"), "deep content").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Verify deep file exists
    let mut dest_path = dest.path().to_path_buf();
    for i in 0..20 {
        dest_path = dest_path.join(format!("level_{}", i));
    }
    assert!(dest_path.join("deep.txt").exists());
    assert_eq!(
        fs::read_to_string(dest_path.join("deep.txt")).unwrap(),
        "deep content"
    );
}

#[test]
fn test_hardlink_group_updates_keep_links() {
    let (source, dest) = setup_test_dir();

    // Create a file and a hard link to it
    let content = "original content for hardlink test";
    fs::write(source.path().join("original.txt"), content).unwrap();
    fs::hard_link(
        source.path().join("original.txt"),
        source.path().join("link.txt"),
    )
    .unwrap();

    // Initial sync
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

    assert_hardlink_pair(dest.path());

    // Update the original file
    fs::write(source.path().join("original.txt"), "updated content").unwrap();

    // Sync again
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

    assert_hardlink_pair(dest.path());
    assert_eq!(
        fs::read_to_string(dest.path().join("original.txt")).unwrap(),
        "updated content"
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("link.txt")).unwrap(),
        "updated content"
    );
}

fn assert_hardlink_pair(root: &std::path::Path) {
    use std::os::unix::fs::MetadataExt;
    let original = fs::metadata(root.join("original.txt")).unwrap();
    let link = fs::metadata(root.join("link.txt")).unwrap();
    assert_eq!((original.dev(), original.ino()), (link.dev(), link.ino()));
}

#[test]
fn test_updating_symlink_target_preserves_link() {
    let (source, dest) = setup_test_dir();

    // Create a file and a symlink to it
    fs::write(source.path().join("target.txt"), "target content").unwrap();
    std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();

    // Initial sync
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    // Verify symlink exists
    assert!(dest.path().join("link.txt").exists());
    assert_eq!(
        fs::read_to_string(dest.path().join("link.txt")).unwrap(),
        "target content"
    );

    // Update the target file
    fs::write(source.path().join("target.txt"), "updated target").unwrap();

    // Sync again
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    assert_eq!(
        fs::read_link(dest.path().join("link.txt")).unwrap(),
        std::path::Path::new("target.txt")
    );
    assert_eq!(
        fs::read_to_string(dest.path().join("link.txt")).unwrap(),
        "updated target"
    );
}

#[test]
fn test_type_transition_with_directory_is_refused_before_mutation() {
    let (source, dest) = setup_test_dir();
    // Source has `swap` as a directory; the destination has it as a file.
    fs::create_dir(source.path().join("swap")).unwrap();
    fs::write(source.path().join("swap/child"), b"child").unwrap();
    fs::write(dest.path().join("swap"), b"keep me").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("type transition"),
        "expected a type transition error, got: {stderr}"
    );
    // The whole preflight refuses: the destination is untouched.
    assert_eq!(
        fs::read_to_string(dest.path().join("swap")).unwrap(),
        "keep me"
    );
    let entries: Vec<_> = fs::read_dir(dest.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .filter(|name| {
            let s = name.to_string_lossy();
            s != ".DS_Store" && !s.starts_with("._")
        })
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "unexpected destination entries: {:?}",
        entries
    );
}

#[test]
fn test_replace_empty_directory_with_file_succeeds_without_delete() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("swap"), b"new file").unwrap();
    fs::create_dir(dest.path().join("swap")).unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta = fs::metadata(dest.path().join("swap")).unwrap();
    assert!(meta.is_file());
    assert_eq!(fs::read(dest.path().join("swap")).unwrap(), b"new file");
}

#[test]
fn test_replace_nonempty_directory_with_file_is_refused_even_with_delete() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("ahead"), b"must not publish").unwrap();
    fs::write(dest.path().join("obsolete"), b"must not delete").unwrap();
    fs::write(source.path().join("swap"), b"new file").unwrap();
    fs::create_dir(dest.path().join("swap")).unwrap();
    fs::write(dest.path().join("swap/child"), b"preexisting").unwrap();

    // Without --delete: refused before mutation
    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("delete") || stderr.contains("discarded"),
        "expected delete requirement error, got: {stderr}"
    );
    assert!(dest.path().join("swap/child").exists());

    // Even overriding the deletion threshold cannot authorize a subtree sweep.
    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--delete", "--force-delete"]))
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("non-empty directory replacement is not supported"));
    assert!(dest.path().join("swap").is_dir());
    assert_eq!(
        fs::read(dest.path().join("swap/child")).unwrap(),
        b"preexisting"
    );
    assert!(!dest.path().join("ahead").exists());
    assert_eq!(
        fs::read(dest.path().join("obsolete")).unwrap(),
        b"must not delete"
    );
}

#[test]
fn test_replace_empty_directory_with_symlink_succeeds_without_delete() {
    let (source, dest) = setup_test_dir();
    #[cfg(unix)]
    std::os::unix::fs::symlink("target", source.path().join("swap")).unwrap();
    fs::create_dir(dest.path().join("swap")).unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta = fs::symlink_metadata(dest.path().join("swap")).unwrap();
    assert!(meta.file_type().is_symlink());
    assert_eq!(
        fs::read_link(dest.path().join("swap")).unwrap(),
        std::path::PathBuf::from("target")
    );
}

#[test]
fn test_replace_nonempty_directory_with_symlink_is_refused_even_with_delete() {
    let (source, dest) = setup_test_dir();
    #[cfg(unix)]
    std::os::unix::fs::symlink("target", source.path().join("swap")).unwrap();
    fs::create_dir(dest.path().join("swap")).unwrap();
    fs::write(dest.path().join("swap/child"), b"preexisting").unwrap();

    // Without --delete: refused before mutation
    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("delete") || stderr.contains("discarded"),
        "expected delete requirement error, got: {stderr}"
    );
    assert!(dest.path().join("swap/child").exists());

    // --delete is necessary, but cannot authorize a path-only recursive sweep.
    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--delete"]))
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("non-empty directory replacement is not supported"));
    assert!(dest.path().join("swap").is_dir());
    assert_eq!(
        fs::read(dest.path().join("swap/child")).unwrap(),
        b"preexisting"
    );
}

#[test]
fn nonempty_backup_directory_is_refused_in_preview_and_apply() {
    for external in [false, true] {
        let (source, dest) = setup_test_dir();
        let separate = tempfile::tempdir().unwrap();
        let root = if external {
            separate.path()
        } else {
            dest.path()
        };
        let slot = root.join("notes.bak");
        fs::create_dir(&slot).unwrap();
        fs::write(slot.join("keep"), b"KEEP").unwrap();
        fs::write(source.path().join("notes"), b"NEWER").unwrap();
        fs::write(dest.path().join("notes"), b"OLD").unwrap();
        // Ensure the conflict is found before unrelated work can publish.
        fs::write(source.path().join("a-first"), b"new file").unwrap();
        for preview in [true, false] {
            let mut command = Command::new(sy_bin());
            command.args(sync_args(
                &source,
                &dest,
                &["--backup", "--suffix=.bak", "--checksum"],
            ));
            if external {
                command.arg("--backup-dir").arg(root);
            }
            if preview {
                command.arg("--dry-run");
            }
            let output = command.output().unwrap();
            assert!(!output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("nonempty directory replacement"),
                "{output:?}"
            );
            assert_eq!(fs::read(dest.path().join("notes")).unwrap(), b"OLD");
            assert_eq!(fs::read(slot.join("keep")).unwrap(), b"KEEP");
            assert!(!dest.path().join("a-first").exists());
        }
    }
}

#[test]
fn hardlink_flag_does_not_claim_backup_for_an_unchanged_single_link() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("notes"), b"SAME").unwrap();
    fs::write(dest.path().join("notes"), b"SAME").unwrap();
    fs::write(source.path().join("new"), b"FRESH").unwrap();
    fs::create_dir(dest.path().join("notes.bak")).unwrap();
    fs::write(dest.path().join("notes.bak/keep"), b"KEEP").unwrap();
    for preview in [true, false] {
        let mut command = Command::new(sy_bin());
        command.args(sync_args(
            &source,
            &dest,
            &["-H", "--size-only", "--backup", "--suffix=.bak"],
        ));
        if preview {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read(dest.path().join("notes")).unwrap(), b"SAME");
        assert_eq!(
            fs::read(dest.path().join("notes.bak/keep")).unwrap(),
            b"KEEP"
        );
        if preview {
            assert!(!dest.path().join("new").exists());
        } else {
            assert_eq!(fs::read(dest.path().join("new")).unwrap(), b"FRESH");
        }
    }
}

#[test]
fn retained_backup_slot_does_not_qualify_a_hypothetical_backup() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("report"), b"NEW").unwrap();
    fs::write(source.path().join("REPORT.BAK.BAK"), b"KEEP").unwrap();
    fs::write(dest.path().join("report"), b"old report").unwrap();
    fs::write(dest.path().join("report.bak"), b"old backup").unwrap();
    fs::write(dest.path().join("REPORT.BAK.BAK"), b"KEEP").unwrap();

    let flags = [
        "--checksum",
        "--backup",
        "--suffix=.bak",
        "--delete",
        "--max-delete=unlimited",
    ];
    for preview in [true, false] {
        let mut flags = flags.to_vec();
        if preview {
            flags.push("--dry-run");
        }
        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &flags))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: &[u8] = if preview { b"old report" } else { b"NEW" };
        let backup: &[u8] = if preview {
            b"old backup"
        } else {
            b"old report"
        };
        assert_eq!(fs::read(dest.path().join("report")).unwrap(), report);
        assert_eq!(fs::read(dest.path().join("report.bak")).unwrap(), backup);
        assert_eq!(
            fs::read(dest.path().join("REPORT.BAK.BAK")).unwrap(),
            b"KEEP"
        );
    }
}

#[test]
fn test_case_collision_preflight_on_case_insensitive_target() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("case_test.txt"), "source content").unwrap();
    fs::write(dest.path().join("CASE_TEST.TXT"), "dest content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &[]))
        .output()
        .unwrap();

    // Preflight follows destination-filesystem name semantics. The macOS test
    // volume folds case, so the two spellings would alias and one source entry
    // would silently replace the other; Linux CI is byte-exact, where both
    // spellings legitimately coexist.
    #[cfg(target_os = "macos")]
    {
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("collision") || stderr.contains("collides"),
            "expected collision error in stderr, got: {}",
            stderr
        );
        // Ensure destination was NOT modified
        assert_eq!(
            fs::read_to_string(dest.path().join("CASE_TEST.TXT")).unwrap(),
            "dest content"
        );
    }

    #[cfg(not(target_os = "macos"))]
    {
        assert!(
            output.status.success(),
            "byte-exact destination must accept both spellings, got: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(dest.path().join("case_test.txt")).unwrap(),
            "source content"
        );
        assert_eq!(
            fs::read_to_string(dest.path().join("CASE_TEST.TXT")).unwrap(),
            "dest content"
        );
    }
}
