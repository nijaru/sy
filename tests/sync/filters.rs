//! Filter tests — include, exclude, filter rules, gitignore, size filters.
//!
//! Consolidates: filter_cli_test.rs, size_filter_test.rs, gitignore tests.

use std::fs;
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

fn setup_git_repo(dir: &TempDir) {
    Command::new("git")
        .args(["init"])
        .current_dir(dir.path())
        .output()
        .unwrap();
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
fn test_exclude_flag_basic() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--exclude", "*.log"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("keep.txt").exists());
    assert!(!dest.path().join("exclude.log").exists());
}

#[test]
fn test_exclude_flag_multiple() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(source.path().join("file.log"), "log").unwrap();
    fs::write(source.path().join("file.tmp"), "tmp").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--exclude", "*.log", "--exclude", "*.tmp"],
        ))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("keep.txt").exists());
    assert!(!dest.path().join("file.log").exists());
    assert!(!dest.path().join("file.tmp").exists());
}

#[test]
fn test_exclude_directory() {
    let (source, dest) = setup_test_dir();

    fs::create_dir(source.path().join("node_modules")).unwrap();
    fs::write(source.path().join("node_modules/package"), "dep").unwrap();
    fs::write(source.path().join("file.txt"), "content").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--exclude", "node_modules/"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert!(!dest.path().join("node_modules").exists());
}

#[test]
fn test_include_flag_basic() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("include.txt"), "include").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--include", "*.txt", "--exclude", "*"],
        ))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("include.txt").exists());
    assert!(!dest.path().join("exclude.log").exists());
}

#[test]
fn test_include_exclude_order_matters() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("file.txt"), "content").unwrap();
    fs::write(source.path().join("file.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--include", "*.txt", "--exclude", "*"],
        ))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("file.txt").exists());
    assert!(!dest.path().join("file.log").exists());
}

#[test]
fn test_filter_flag_include_syntax() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("include.txt"), "include").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--filter", "+ *.txt", "--filter", "- *"],
        ))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("include.txt").exists());
    assert!(!dest.path().join("exclude.log").exists());
}

#[test]
fn test_filter_flag_exclude_syntax() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--filter", "- *.log"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("keep.txt").exists());
    assert!(!dest.path().join("exclude.log").exists());
}

#[test]
fn test_exclude_from_file() {
    let (source, dest) = setup_test_dir();
    let filter_dir = TempDir::new().unwrap();
    let filter_file = filter_dir.path().join("exclude.txt");

    fs::write(&filter_file, "*.log\n*.tmp").unwrap();
    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(source.path().join("file.log"), "log").unwrap();
    fs::write(source.path().join("file.tmp"), "tmp").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--exclude-from"]))
        .arg(&filter_file)
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("keep.txt").exists());
    assert!(!dest.path().join("file.log").exists());
    assert!(!dest.path().join("file.tmp").exists());
}

#[test]
fn test_include_from_file() {
    let (source, dest) = setup_test_dir();
    let filter_dir = TempDir::new().unwrap();
    let filter_file = filter_dir.path().join("include.txt");

    fs::write(&filter_file, "*.txt").unwrap();
    fs::write(source.path().join("include.txt"), "include").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--include-from"]))
        .arg(&filter_file)
        .args(["--exclude", "*"])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("include.txt").exists());
    assert!(!dest.path().join("exclude.log").exists());
}

#[test]
fn test_nested_directory_exclusion() {
    let (source, dest) = setup_test_dir();

    fs::create_dir_all(source.path().join("a/b/c")).unwrap();
    fs::write(source.path().join("a/b/c/file.txt"), "nested").unwrap();
    fs::write(source.path().join("a/b/c/exclude.log"), "log").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--exclude", "*.log"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("a/b/c/file.txt").exists());
    assert!(!dest.path().join("a/b/c/exclude.log").exists());
}

#[test]
fn test_min_size_filter() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("small.txt"), "hi").unwrap();
    fs::write(source.path().join("large.txt"), "hello world!").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--min-size", "10"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(!dest.path().join("small.txt").exists());
    assert!(dest.path().join("large.txt").exists());
}

#[test]
fn test_max_size_filter() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("small.txt"), "hi").unwrap();
    fs::write(source.path().join("large.txt"), "hello world!").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(&source, &dest, &["--max-size", "5"]))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("small.txt").exists());
    assert!(!dest.path().join("large.txt").exists());
}

#[test]
fn test_min_max_size_filter_combined() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("tiny.txt"), "a").unwrap();
    fs::write(source.path().join("medium.txt"), "hello").unwrap();
    fs::write(source.path().join("large.txt"), "hello world!").unwrap();

    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--min-size", "3", "--max-size", "10"],
        ))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(!dest.path().join("tiny.txt").exists());
    assert!(dest.path().join("medium.txt").exists());
    assert!(!dest.path().join("large.txt").exists());
}

#[test]
fn test_gitignore_basic() {
    let (source, dest) = setup_test_dir();

    // Initialize git repo for gitignore to work
    Command::new("git")
        .args(["init"])
        .current_dir(source.path())
        .output()
        .unwrap();

    fs::write(source.path().join(".gitignore"), "*.log\nbuild/").unwrap();
    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(source.path().join("exclude.log"), "log").unwrap();
    fs::create_dir(source.path().join("build")).unwrap();
    fs::write(source.path().join("build/output"), "output").unwrap();

    // Use --gitignore to respect .gitignore rules
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--gitignore",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(dest.path().join("keep.txt").exists());
    assert!(dest.path().join(".gitignore").exists());
    assert!(!dest.path().join("exclude.log").exists());
    assert!(!dest.path().join("build").exists());
}

#[test]
fn test_basename_vs_path_matching() {
    let (source, dest) = setup_test_dir();

    // Create files with similar names in different directories
    fs::create_dir_all(source.path().join("dir1")).unwrap();
    fs::create_dir_all(source.path().join("dir2")).unwrap();
    fs::write(source.path().join("dir1/test.txt"), "content1").unwrap();
    fs::write(source.path().join("dir2/test.txt"), "content2").unwrap();
    fs::write(source.path().join("dir1/other.txt"), "other").unwrap();

    // Exclude by basename (should match in any directory)
    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--exclude-vcs",
            "--exclude",
            "test.txt",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(!dest.path().join("dir1/test.txt").exists());
    assert!(!dest.path().join("dir2/test.txt").exists());
    assert!(dest.path().join("dir1/other.txt").exists());
}

/// Size filter tests — min-size, max-size, boundary conditions

// =============================================================================
// --min-size Tests
// =============================================================================

#[test]
fn test_min_size_filters_small_files() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create files of different sizes
    fs::write(source.path().join("tiny.txt"), "x").unwrap(); // 1 byte
    fs::write(source.path().join("small.txt"), "x".repeat(500)).unwrap(); // 500 bytes
    fs::write(source.path().join("medium.txt"), "x".repeat(2000)).unwrap(); // 2KB

    // Only sync files >= 1KB
    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "sy --min-size failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Only medium.txt should be synced
    assert!(
        !dest.path().join("tiny.txt").exists(),
        "tiny.txt should be filtered out by --min-size 1KB"
    );
    assert!(
        !dest.path().join("small.txt").exists(),
        "small.txt should be filtered out by --min-size 1KB"
    );
    assert!(
        dest.path().join("medium.txt").exists(),
        "medium.txt should be synced (>= 1KB)"
    );
}

#[test]
fn test_min_size_exact_boundary() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create file exactly at boundary (1024 bytes = 1KB)
    fs::write(source.path().join("exact.txt"), "x".repeat(1024)).unwrap();
    fs::write(source.path().join("under.txt"), "x".repeat(1023)).unwrap();

    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Exact boundary should be included
    assert!(
        dest.path().join("exact.txt").exists(),
        "exact.txt (exactly 1KB) should be synced"
    );
    assert!(
        !dest.path().join("under.txt").exists(),
        "under.txt (1023 bytes) should be filtered out"
    );
}

// =============================================================================
// --max-size Tests
// =============================================================================

#[test]
fn test_max_size_filters_large_files() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create files of different sizes
    fs::write(source.path().join("small.txt"), "x".repeat(500)).unwrap(); // 500 bytes
    fs::write(source.path().join("medium.txt"), "x".repeat(2000)).unwrap(); // ~2KB
    fs::write(source.path().join("large.txt"), "x".repeat(5000)).unwrap(); // ~5KB

    // Only sync files <= 1KB
    let output = Command::new(sy_bin())
        .args([
            "--max-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "sy --max-size failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Only small.txt should be synced
    assert!(
        dest.path().join("small.txt").exists(),
        "small.txt should be synced (<= 1KB)"
    );
    assert!(
        !dest.path().join("medium.txt").exists(),
        "medium.txt should be filtered out by --max-size 1KB"
    );
    assert!(
        !dest.path().join("large.txt").exists(),
        "large.txt should be filtered out by --max-size 1KB"
    );
}

#[test]
fn test_max_size_exact_boundary() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create file exactly at boundary
    fs::write(source.path().join("exact.txt"), "x".repeat(1024)).unwrap();
    fs::write(source.path().join("over.txt"), "x".repeat(1025)).unwrap();

    let output = Command::new(sy_bin())
        .args([
            "--max-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Exact boundary should be included
    assert!(
        dest.path().join("exact.txt").exists(),
        "exact.txt (exactly 1KB) should be synced"
    );
    assert!(
        !dest.path().join("over.txt").exists(),
        "over.txt (1025 bytes) should be filtered out"
    );
}

// =============================================================================
// Combined min/max Tests
// =============================================================================

#[test]
fn test_min_max_size_combined() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create files of various sizes
    fs::write(source.path().join("tiny.txt"), "x".repeat(100)).unwrap(); // 100 bytes
    fs::write(source.path().join("small.txt"), "x".repeat(600)).unwrap(); // 600 bytes
    fs::write(source.path().join("medium.txt"), "x".repeat(1500)).unwrap(); // 1.5KB
    fs::write(source.path().join("large.txt"), "x".repeat(3000)).unwrap(); // 3KB

    // Only sync files between 500 bytes and 2KB
    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "500",
            "--max-size",
            "2KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "sy --min-size --max-size failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Only small and medium should be synced
    assert!(
        !dest.path().join("tiny.txt").exists(),
        "tiny.txt should be filtered (< 500)"
    );
    assert!(
        dest.path().join("small.txt").exists(),
        "small.txt should be synced (500-2KB)"
    );
    assert!(
        dest.path().join("medium.txt").exists(),
        "medium.txt should be synced (500-2KB)"
    );
    assert!(
        !dest.path().join("large.txt").exists(),
        "large.txt should be filtered (> 2KB)"
    );
}

#[test]
fn test_min_size_greater_than_max_size_fails() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    fs::write(source.path().join("file.txt"), "content").unwrap();

    // Should fail: min > max
    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "10KB",
            "--max-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "Should fail when --min-size > --max-size"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be greater") || stderr.contains("greater than"),
        "Error message should mention min > max: {}",
        stderr
    );
}

// =============================================================================
// Human-Readable Size Tests
// =============================================================================

#[test]
fn test_size_human_readable_formats() {
    let source = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create a 1.5MB file (1536000 bytes = 1500 * 1024 = 1500KB exactly)
    fs::write(source.path().join("large.bin"), vec![0u8; 1_536_000]).unwrap();

    // Test various human-readable formats
    // Note: 1KB = 1024 bytes, 1MB = 1048576 bytes
    let formats = vec![
        ("1MB", true),    // Should sync (1.5MB > 1MB)
        ("2MB", false),   // Should not sync (1.5MB < 2MB)
        ("1500KB", true), // Should sync (exactly at boundary)
    ];

    for (size_str, should_exist) in formats {
        let dest_test = TempDir::new().unwrap();

        let output = Command::new(sy_bin())
            .args([
                "--min-size",
                size_str,
                &format!("{}/", source.path().display()),
                dest_test.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "sy --min-size {} failed: {}",
            size_str,
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(
            dest_test.path().join("large.bin").exists(),
            should_exist,
            "--min-size {} should {} large.bin",
            size_str,
            if should_exist { "include" } else { "exclude" }
        );
    }
}

// =============================================================================
// Edge Cases
// =============================================================================

#[test]
fn test_min_size_zero_byte_files() {
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create empty file
    fs::write(source.path().join("empty.txt"), "").unwrap();
    fs::write(source.path().join("nonempty.txt"), "content").unwrap();

    // Min size > 0 should exclude empty files
    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "1",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    assert!(
        !dest.path().join("empty.txt").exists(),
        "Empty file should be filtered by --min-size 1"
    );
    assert!(dest.path().join("nonempty.txt").exists());
}

#[test]
fn test_size_filter_with_directories() {
    // Size filters should only affect files, not directories
    let source = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    setup_git_repo(&source);

    // Create directory with small file inside
    fs::create_dir(source.path().join("subdir")).unwrap();
    fs::write(source.path().join("subdir/small.txt"), "x").unwrap();
    fs::write(source.path().join("subdir/large.txt"), "x".repeat(2000)).unwrap();

    let output = Command::new(sy_bin())
        .args([
            "--min-size",
            "1KB",
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    // Directory should exist (directories are always synced)
    assert!(
        dest.path().join("subdir").exists(),
        "Directories should be synced regardless of --min-size"
    );
    // Small file should be filtered, large file should be synced
    assert!(!dest.path().join("subdir/small.txt").exists());
    assert!(dest.path().join("subdir/large.txt").exists());
}

/// Source gitignore rules protect destination-only entries from deletion.
#[test]
fn test_gitignore_delete_protects_ignored_dest_entries() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join(".gitignore"), "*.log\ntarget/\n").unwrap();
    fs::write(source.path().join("keep.txt"), "keep").unwrap();

    // Destination strays: ignored file, ignored subtree, and deletable file.
    fs::write(dest.path().join("stray.log"), "log").unwrap();
    fs::create_dir_all(dest.path().join("target/debug")).unwrap();
    fs::write(dest.path().join("target/debug/stale"), "stale").unwrap();
    fs::write(dest.path().join("remove.txt"), "x").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--gitignore",
            "--delete",
            // The only eligible candidate is remove.txt: a 100% change ratio,
            // which the default 50% safety limit rightly rejects.
            "--max-delete=100%",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(
        dest.path().join("stray.log").exists(),
        "ignored dest-only file must survive --delete"
    );
    assert!(
        dest.path().join("target/debug/stale").exists(),
        "ignored dest-only subtree must survive --delete"
    );
    assert!(
        !dest.path().join("remove.txt").exists(),
        "non-ignored dest-only file must be deleted"
    );
    assert!(dest.path().join("keep.txt").exists());
}

/// The destination's own .gitignore must not influence deletion scope: only
/// source-derived rules protect. This pins the architecture contract that the
/// destination scan is never ignore-filtered.
#[test]
fn test_destination_gitignore_does_not_protect_from_delete() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    // Destination-only rules claiming to ignore the stray: irrelevant, the
    // source has no rule for it.
    fs::write(dest.path().join(".gitignore"), "stray.txt\n").unwrap();
    fs::write(dest.path().join("stray.txt"), "stray").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--gitignore",
            "--delete",
            "--max-delete=100%",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(
        !dest.path().join("stray.txt").exists(),
        "dest-only gitignore rules must not protect entries from deletion"
    );
    assert!(
        !dest.path().join(".gitignore").exists(),
        "dest .gitignore is itself dest-only and deletable"
    );
    assert!(dest.path().join("keep.txt").exists());
}

/// Ignored destination entries must not inflate the eligible denominator of
/// delete-limit accounting.
#[test]
fn test_gitignore_delete_limit_denominator_excludes_ignored() {
    let (source, dest) = setup_test_dir();

    fs::write(source.path().join(".gitignore"), "*.log\n").unwrap();
    fs::write(source.path().join("keep.txt"), "keep").unwrap();
    fs::write(dest.path().join("keep.txt"), "keep").unwrap();

    // Two ignored strays plus one deletable file: with correct accounting
    // one candidate over two eligible entries is 50%; without exclusion the
    // plan is three candidates over four eligible (75%) and 50% rejects.
    fs::write(dest.path().join("a.log"), "a").unwrap();
    fs::write(dest.path().join("b.log"), "b").unwrap();
    fs::write(dest.path().join("c.txt"), "c").unwrap();

    let output = Command::new(sy_bin())
        .args([
            &format!("{}/", source.path().display()),
            dest.path().to_str().unwrap(),
            "--gitignore",
            "--delete",
            "--max-delete=50%",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "ignored entries must not count toward the delete-limit denominator"
    );
    assert!(!dest.path().join("c.txt").exists());
    assert!(dest.path().join("a.log").exists());
    assert!(dest.path().join("b.log").exists());
}

#[test]
fn unsupported_rsync_filters_fail_before_changes() {
    let (source, dest) = setup_test_dir();
    fs::write(source.path().join("new"), b"new").unwrap();
    for rule in [
        "P cache",
        "R cache",
        "H cache",
        "S cache",
        "C cache",
        "p cache",
        "r cache",
        "h cache",
        "s cache",
        "merge rules",
        "dir-merge rules",
        ". rules",
        ": rules",
        "-s cache",
        "Z cache",
    ] {
        let output = Command::new(sy_bin())
            .args(sync_args(&source, &dest, &["--filter", rule]))
            .output()
            .unwrap();
        assert!(!output.status.success(), "{rule}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Unsupported rsync filter prefix"),
            "{rule}: {output:?}"
        );
        assert!(!dest.path().join("new").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn special_filter_inputs_fail_promptly_but_excluded_source_fifo_is_safe() {
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    let (source, dest) = setup_test_dir();
    let run = |extra: &[&str]| {
        let mut command = tokio::process::Command::new(sy_bin());
        command
            .args(sync_args(&source, &dest, extra))
            .kill_on_drop(true);
        async move {
            tokio::time::timeout(Duration::from_secs(5), command.output())
                .await
                .expect("filter file opening blocked")
                .unwrap()
        }
    };
    let fifo = source.path().join("pipe");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    fs::write(source.path().join("keep"), b"source").unwrap();
    let old = dest.path().join("pipe");
    fs::create_dir(&old).unwrap();
    fs::write(old.join("child"), b"old").unwrap();

    // The source FIFO is excluded, but a directory of the same name matches
    // the earlier include. Its child still must not be deleted.
    let output = run(&[
        "--filter",
        "+ pipe/",
        "--exclude=pipe",
        "--delete",
        "--max-delete=unlimited",
    ])
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(dest.path().join("keep")).unwrap(), b"source");
    assert_eq!(fs::read(old.join("child")).unwrap(), b"old");

    let ignore = source.path().join(".syignore");
    assert!(Command::new("mkfifo")
        .arg(&ignore)
        .status()
        .unwrap()
        .success());
    for extra in [&["--exclude=pipe"][..], &["--dry-run", "--exclude=pipe"]] {
        let output = run(extra).await;
        assert!(!output.status.success(), "{output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains(".syignore") && error.contains("regular file"),
            "{error}"
        );
    }
    fs::remove_file(&ignore).unwrap();
    symlink(source.path().join("missing-rules"), &ignore).unwrap();
    let output = run(&["--exclude=pipe"]).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("non-symlink"),
        "{output:?}"
    );
    fs::remove_file(&ignore).unwrap();
    for flag in ["--exclude-from", "--include-from"] {
        let output = run(&[flag, fifo.to_str().unwrap()]).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("regular file"),
            "{output:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn wildcard_exclude_protects_destination_only_non_utf8_name_from_delete() {
    use std::os::unix::ffi::OsStrExt;

    let (source, dest) = setup_test_dir();
    let log = dest.path().join(std::ffi::OsStr::from_bytes(b"\xff.log"));
    let other = dest.path().join(std::ffi::OsStr::from_bytes(b"\xff.txt"));
    fs::write(&log, b"protected").unwrap();
    fs::write(&other, b"delete").unwrap();
    let output = Command::new(sy_bin())
        .args(sync_args(
            &source,
            &dest,
            &["--delete", "--max-delete=unlimited", "--exclude=*.log"],
        ))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(log).unwrap(), b"protected");
    assert!(!other.exists());
}

#[test]
fn ignored_source_directory_protects_a_destination_file_in_preview_and_apply() {
    for ignore in [".ignore", ".gitignore"] {
        let (source, dest) = setup_test_dir();
        fs::write(source.path().join(ignore), "cache/\n").unwrap();
        fs::create_dir(source.path().join("cache")).unwrap();
        fs::write(dest.path().join("cache"), "keep").unwrap();
        fs::write(dest.path().join("obsolete"), "delete").unwrap();

        let run = |preview| {
            let mut command = Command::new(sy_bin());
            command.arg(source.path().join("")).arg(dest.path()).args([
                "--delete",
                "--max-delete=unlimited",
                "--itemize-changes",
                "--gitignore",
            ]);
            if preview {
                command.arg("--dry-run");
            }
            let output = command.output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{ignore}: {stderr}");
            assert!(!stderr.contains("*deleting   cache"), "{stderr}");
            assert!(stderr.contains("*deleting   obsolete"), "{stderr}");
            assert_eq!(fs::read(dest.path().join("cache")).unwrap(), b"keep");
        };
        run(true);
        assert!(dest.path().join("obsolete").exists());
        run(false);
        assert!(!dest.path().join("obsolete").exists());
    }
}

#[test]
fn archive_respects_dot_ignore_only_with_gitignore() {
    let source = TempDir::new().unwrap();
    fs::write(source.path().join(".ignore"), "notes\n").unwrap();
    fs::write(source.path().join("notes"), "copy me").unwrap();
    for respect_ignore in [false, true] {
        let dest = TempDir::new().unwrap();
        let mut command = Command::new(sy_bin());
        command
            .arg("-a")
            .arg(source.path().join(""))
            .arg(dest.path());
        if respect_ignore {
            command.arg("--gitignore");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(dest.path().join("notes").exists(), !respect_ignore);
    }
}

#[cfg(unix)]
#[test]
fn excluded_destination_git_directory_protects_fifo_from_scan_and_delete() {
    use std::os::unix::fs::FileTypeExt;

    let source = TempDir::new().unwrap();
    fs::write(source.path().join("file"), "new data").unwrap();
    for exclude in ["--exclude-vcs", "--exclude=.git"] {
        let dest = TempDir::new().unwrap();
        fs::create_dir(dest.path().join(".git")).unwrap();
        let fifo = dest.path().join(".git/watch");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        fs::write(dest.path().join("obsolete"), "delete me").unwrap();

        let output = Command::new(sy_bin())
            .args(["-a", exclude, "--delete", "--max-delete=unlimited"])
            .arg(source.path().join(""))
            .arg(dest.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{exclude}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(dest.path().join("file")).unwrap(), b"new data");
        assert!(!dest.path().join("obsolete").exists());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    }
}
