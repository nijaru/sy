use super::*;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

fn parse_cli(words: &[&str]) -> Cli {
    let words: Vec<_> = words.iter().map(std::ffi::OsStr::new).collect();
    Arguments::parse_from(&words).unwrap().into_cli().unwrap()
}

#[test]
fn test_validate_source_exists() {
    let temp = TempDir::new().unwrap();
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: temp.path().to_path_buf(),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        min_size: None,
        max_size: None,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        recursive: false,
    };
    assert!(cli.validate().is_ok());
}

#[test]
fn test_validate_source_not_exists() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/nonexistent/path"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        min_size: None,
        max_size: None,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        recursive: false,
    };
    let result = cli.validate();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("does not exist"));
}

#[test]
fn test_validate_source_is_file() {
    let temp = TempDir::new().unwrap();
    let file_path = temp.path().join("file.txt");
    fs::write(&file_path, "content").unwrap();

    let cli = Cli {
        source: Some(SyncPath::Local {
            path: file_path.clone(),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    // Single file sync is now supported
    assert!(cli.validate().is_ok());
}

#[test]
fn test_validate_pull_rejects_unimplemented_v3_flags() {
    for flag in ["--remove-source-files", "--copy-links"] {
        let cli = parse_cli(&["host:/src", "/tmp/dst", flag]);
        assert!(cli.validate().is_err(), "pull must reject {flag}");
    }
}

#[test]
fn test_validate_pull_accepts_v3_supported_flags() {
    // The v3 engine honors these on pulls now: backup, output options,
    // and timeouts are real (not silent no-ops) on the pull path.
    for flag in [
        "--delete",
        "--backup",
        "--backup-dir=/tmp/b",
        "--itemize-changes",
        "--json",
        "--perf",
        "--timeout=30",
        "--compress",
    ] {
        let cli = parse_cli(&["host:/src", "/tmp/dst", flag]);
        assert!(cli.validate().is_ok(), "pull must accept {flag}");
    }
}

#[test]
fn test_validate_pull_accepts_supported_flags() {
    // The same flags stay valid on local->local syncs and plain pulls.
    let cli = parse_cli(&["host:/src", "/tmp/dst"]);
    assert!(cli.validate().is_ok());
}

#[test]
fn test_validate_remote_source() {
    // Remote sources should not be validated locally
    let cli = Cli {
        source: Some(SyncPath::Remote {
            host: "server".to_string(),
            user: Some("user".to_string()),
            path: PathBuf::from("/remote/path"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert!(cli.validate().is_ok());
}

#[test]
fn test_log_level_quiet() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: true,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.log_level(), tracing::Level::ERROR);
}

#[test]
fn test_log_level_default() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.log_level(), tracing::Level::WARN);
}

#[test]
fn test_log_level_verbose() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 1,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.log_level(), tracing::Level::INFO);
}

#[test]
fn test_log_level_very_verbose() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 2,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.log_level(), tracing::Level::TRACE);
}

#[test]
fn test_parse_size() {
    assert_eq!(parse_size("1024").unwrap(), 1024);
    assert_eq!(parse_size("1KB").unwrap(), 1024);
    assert_eq!(parse_size("1MB").unwrap(), 1024 * 1024);
    assert_eq!(parse_size("1GB").unwrap(), 1024 * 1024 * 1024);
    assert_eq!(parse_size("1.5MB").unwrap(), (1.5 * 1024.0 * 1024.0) as u64);
    assert_eq!(parse_size("500KB").unwrap(), 500 * 1024);

    // Test case insensitivity
    assert_eq!(parse_size("1mb").unwrap(), 1024 * 1024);
    assert_eq!(parse_size("1Mb").unwrap(), 1024 * 1024);

    // Test short forms
    assert_eq!(parse_size("1K").unwrap(), 1024);
    assert_eq!(parse_size("1M").unwrap(), 1024 * 1024);
    assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);

    // Test non-finite and negative inputs
    assert!(parse_size("NaN").is_err());
    assert!(parse_size("inf").is_err());
    assert!(parse_size("-10MB").is_err());
    assert!(parse_size("unknown").is_err());
}

#[test]
fn test_size_filter_validation() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: Some(1024 * 1024), // 1MB
        max_size: Some(500 * 1024),  // 500KB (smaller than min)
        recursive: false,
    };

    let result = cli.validate();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("min-size"));
}

#[test]
fn test_diff_requires_dry_run() {
    // --diff without --dry-run previously did nothing silently; validation
    // must reject it so a mistaken invocation cannot read as success.
    let cli = parse_cli(&["/tmp/source/", "/tmp/dest", "--diff"]);
    assert!(cli
        .validate()
        .unwrap_err()
        .to_string()
        .contains("--diff requires --dry-run"));
}

#[test]
fn test_verification_mode_default() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.verification_mode(), VerificationMode::None);
}

#[test]
fn test_verification_mode_verify_flag_enabled() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::After, // But --verify flag should override
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    // verify flag should override mode to Verify
    assert_eq!(cli.verification_mode(), VerificationMode::Verify);
}

#[test]
fn test_verification_mode_verify_blocks() {
    assert!(!VerificationMode::None.verify_blocks());
    // --verify enables post-write verification; the 0.4 wiring hard-coded
    // this to false, silently ignoring the flag on every engine.
    assert!(VerificationMode::Verify.verify_blocks());
}

#[test]
fn test_symlink_mode_default() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.symlink_mode(), SymlinkMode::Preserve);
}

#[test]
fn test_symlink_mode_copy_links_override() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Skip, // Should be overridden
        copy_links: true,         // Override to Follow
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.symlink_mode(), SymlinkMode::Follow);
}

#[test]
fn test_symlink_mode_skip() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Skip,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };
    assert_eq!(cli.symlink_mode(), SymlinkMode::Skip);
}

#[test]
fn test_archive_mode_enables_all_flags() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: true, // Archive mode enabled
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    // Archive mode should enable all these flags
    assert!(cli.should_preserve_permissions());
    assert!(cli.should_preserve_times());
    assert!(cli.should_preserve_symlinks());
}

#[test]
fn test_individual_preserve_flags() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: true, // Only permissions enabled
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    // Only permissions should be enabled
    assert!(cli.should_preserve_permissions());
    assert!(!cli.should_preserve_times());
}

#[test]
fn test_explicit_flag_overrides_with_archive() {
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: true, // Explicit flag also enabled
        preserve_times: false,
        archive: true, // Archive mode also enabled
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    // All should be enabled (archive mode OR individual flags)
    assert!(cli.should_preserve_permissions());
    assert!(cli.should_preserve_times());
}

#[test]
fn test_comparison_flags_mutually_exclusive() {
    // Test that --ignore-times and --size-only are mutually exclusive
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: true, // Both enabled - should fail
        size_only: true,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    let result = cli.validate();
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("mutually exclusive"));
}

#[test]
fn test_ignore_times_flag_alone() {
    let temp = TempDir::new().unwrap();
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: temp.path().to_path_buf(),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: true, // Only this flag enabled
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    // Should be valid - only one comparison flag
    assert!(cli.validate().is_ok());
    assert!(cli.ignore_times);
}

#[test]
fn test_checksum_flag_alone() {
    let temp = TempDir::new().unwrap();
    let cli = Cli {
        source: Some(SyncPath::Local {
            path: temp.path().to_path_buf(),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: true, // Only this flag enabled
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    };

    // Should be valid - only one comparison flag
    assert!(cli.validate().is_ok());
    assert!(cli.checksum);
}

#[test]
fn test_scan_options_default() {
    // Default: copy all files including .git (rsync-compatible)
    let cli = create_test_cli();
    let options = cli.scan_options();
    assert!(!options.respect_gitignore); // Don't respect .gitignore by default
    assert!(options.include_git_dir); // Include .git by default
}

#[test]
fn test_scan_options_archive_mode() {
    // Archive mode: same as defaults (rsync-compatible)
    let mut cli = create_test_cli();
    cli.archive = true;
    let options = cli.scan_options();
    assert!(!options.respect_gitignore);
    assert!(options.include_git_dir);
}

#[test]
fn test_scan_options_explicit_flags() {
    // --gitignore flag enables .gitignore filtering
    let mut cli = create_test_cli();
    cli.gitignore = true;
    let options = cli.scan_options();
    assert!(options.respect_gitignore);
    assert!(options.include_git_dir); // Still includes .git unless --exclude-vcs

    // --exclude-vcs flag excludes .git directories
    let mut cli = create_test_cli();
    cli.exclude_vcs = true;
    let options = cli.scan_options();
    assert!(!options.respect_gitignore); // Still copies .gitignore files
    assert!(!options.include_git_dir);

    // Both flags for developer workflow
    let mut cli = create_test_cli();
    cli.gitignore = true;
    cli.exclude_vcs = true;
    let options = cli.scan_options();
    assert!(options.respect_gitignore);
    assert!(!options.include_git_dir);
}

// Helper to create a minimal test CLI
fn create_test_cli() -> Cli {
    Cli {
        source: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/src"),
            has_trailing_slash: false,
        }),
        destination: Some(SyncPath::Local {
            path: PathBuf::from("/tmp/dest"),
            has_trailing_slash: false,
        }),
        dry_run: false,
        diff: false,
        delete: false,
        force_delete: false,
        verbose: 0,
        quiet: false,
        perf: false,
        stats: false,
        human_readable: false,
        backup: false,
        backup_mode: None,
        no_perms: false,
        no_times: false,
        no_links: false,
        preserve_links: false,
        modify_window: 0,
        assume_exclusive_destination: false,
        backup_dir: None,
        suffix: "~".to_string(),
        remove_source_files: false,
        existing: false,
        dirs: false,
        timeout: None,
        contimeout: None,
        itemize_changes: false,
        parallel: 10,
        exclude: vec![],
        include: vec![],
        filter: vec![],
        exclude_from: None,
        include_from: None,
        exclude_template: vec![],
        bwlimit: None,
        compress: CompressionDetection::Never,
        verify: VerifyMode::No,
        links: SymlinkMode::Preserve,
        copy_links: false,
        preserve_xattrs: false,
        preserve_hardlinks: false,
        preserve_acls: false,
        preserve_flags: false,
        preserve_permissions: false,
        preserve_times: false,
        archive: false,
        gitignore: false,
        exclude_vcs: false,
        update: false,
        ignore_existing: false,
        ignore_times: false,
        size_only: false,
        checksum: false,
        json: false,
        profile: None,
        list_profiles: false,
        show_profile: None,
        max_delete: "50%".to_string(),
        min_size: None,
        max_size: None,
        recursive: false,
    }
}

#[cfg(feature = "ssh")]
#[test]
fn pull_validation_uses_effective_symlink_mode() {
    let cli = parse_cli(&["--dry-run", "--no-links", "-L", "host:/a", "/foo"]);
    assert_eq!(cli.symlink_mode(), SymlinkMode::Skip);
    cli.validate().unwrap();
}
