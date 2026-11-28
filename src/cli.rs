use crate::path::SyncPath;
use anyhow::Context as _;
use usage::ValueEnum;

mod args;
mod parser;
pub use args::PathError;
pub use parser::Arguments;
use std::path::PathBuf;

use crate::engine::compression::CompressionDetection;

use crate::sync::scanner::ScanOptions;

/// Verify mode for file integrity
#[derive(Debug, Clone, Copy, ValueEnum, Default, PartialEq, Eq)]
pub enum VerifyMode {
    /// Disable verification (default)
    #[default]
    No,
    /// Verify each file after writing
    After,
    /// Audit file integrity without modifying anything
    Only,
}

pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim().to_uppercase();

    // Try to extract number and unit
    let (num_str, unit) = if let Some(pos) = s.find(|c: char| c.is_alphabetic()) {
        (&s[..pos], &s[pos..])
    } else {
        // No unit, assume bytes
        return s.parse::<u64>().map_err(|e| format!("Invalid size: {}", e));
    };

    let num: f64 = num_str
        .trim()
        .parse()
        .map_err(|e| format!("Invalid number '{}': {}", num_str, e))?;

    if !num.is_finite() || num < 0.0 {
        return Err(format!(
            "Invalid number '{}': must be a finite non-negative number",
            num_str
        ));
    }

    let multiplier: u64 = match unit.trim() {
        "B" => 1,
        "KB" | "K" => 1024,
        "MB" | "M" => 1024 * 1024,
        "GB" | "G" => 1024 * 1024 * 1024,
        "TB" | "T" => 1024 * 1024 * 1024 * 1024,
        _ => return Err(format!("Unknown unit '{}'. Use B, KB, MB, GB, or TB", unit)),
    };

    let result = num * multiplier as f64;
    if !result.is_finite() || result < 0.0 || result >= u64::MAX as f64 {
        return Err(format!("Size '{}' exceeds maximum (~16 exabytes)", s));
    }
    Ok(result as u64)
}

/// Verification mode for file integrity
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerificationMode {
    /// No post-write verification (default, matches rsync behavior)
    #[default]
    None,

    /// Staged verification of written content (catches corruption)
    Verify,
}

impl VerificationMode {
    /// Whether --verify enables post-write verification of committed bytes.
    /// The local engine hashes staged bytes against the source before the
    /// rename commit; the v3 protocol always verifies unconditionally.
    pub fn verify_blocks(&self) -> bool {
        matches!(self, Self::Verify)
    }
}

/// Symlink handling mode
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SymlinkMode {
    /// Preserve symlinks as symlinks (default)
    #[default]
    Preserve,

    /// Follow symlinks and copy targets
    Follow,

    /// Skip all symlinks
    Skip,
}

#[derive(usage::Args, Debug)]
pub struct Cli {
    /// Source path (local: /path or remote: user@host:/path)
    /// Optional when using --profile
    #[usage(skip)]
    pub source: Option<SyncPath>,

    /// Destination path (local: /path or remote: user@host:/path)
    /// Optional when using --profile
    #[usage(skip)]
    pub destination: Option<SyncPath>,

    // Core sync
    /// Archive mode: recurse and preserve permissions, times, and symlinks (-rlpt)
    ///
    /// Copies all files by default, including .git directories.
    /// Owner, group, and device preservation are unsupported.
    ///
    /// Add -X (xattrs), -A (ACLs), and -H (hardlinks) separately.
    #[usage(display_order = 0, short = 'a', long)]
    pub archive: bool,

    /// Show changes without applying them (dry-run)
    #[usage(display_order = 10, short = 'n', long)]
    pub dry_run: bool,

    /// Show file sizes and byte changes (requires --dry-run)
    #[usage(display_order = 20, long)]
    pub diff: bool,

    /// Delete files in destination not present in source
    #[usage(display_order = 30, short, long)]
    pub delete: bool,

    /// Transfer directories without recursing (like rsync -d)
    #[usage(display_order = 40, long)]
    pub dirs: bool,

    /// Number of parallel file transfers
    #[usage(display_order = 50, short = 'j', long, default = "10")]
    pub parallel: usize,

    /// Maximum deletions allowed
    /// - Absolute count: --max-delete=1000
    /// - Percentage: --max-delete=50%
    /// - 0 = unlimited
    #[usage(verbatim_doc_comment, display_order = 60, long, default = "50%")]
    pub max_delete: String,

    /// Force deletion even if it exceeds safety threshold (use with --delete)
    #[usage(display_order = 70, long)]
    pub force_delete: bool,

    /// Remove source files after successful transfer (like mv)
    #[usage(display_order = 80, long)]
    pub remove_source_files: bool,

    // Preservation
    /// Preserve permissions
    #[usage(display_order = 90, short = 'p', long)]
    pub preserve_permissions: bool,

    /// Preserve modification times
    #[usage(display_order = 100, short = 't', long)]
    pub preserve_times: bool,

    /// Symlink handling mode (preserve, follow, skip)
    #[usage(display_order = 110, long, value_enum, default = "preserve")]
    pub links: SymlinkMode,

    /// Follow symlinks and copy targets (shortcut for --links follow)
    #[usage(display_order = 120, short = 'L', long)]
    pub copy_links: bool,

    /// Preserve extended attributes (xattrs)
    #[usage(display_order = 130, short = 'X', long)]
    pub preserve_xattrs: bool,

    /// Preserve hard links (treat multiple links to the same file as one copy)
    #[usage(display_order = 140, short = 'H', long)]
    pub preserve_hardlinks: bool,

    /// Preserve access control lists (ACLs)
    #[usage(display_order = 150, short = 'A', long)]
    pub preserve_acls: bool,

    /// Preserve BSD file flags (macOS only: hidden, immutable, nodump, etc.; refused on other platforms)
    #[usage(display_order = 160, short = 'F', long)]
    pub preserve_flags: bool,

    // Comparison and verification
    /// Skip files where destination is newer than source (rsync --update)
    #[usage(display_order = 170, short = 'u', long)]
    pub update: bool,

    /// Don't create new files on destination, only update existing
    #[usage(display_order = 180, long)]
    pub existing: bool,

    /// Skip files that already exist in destination (rsync --ignore-existing)
    #[usage(display_order = 190, long)]
    pub ignore_existing: bool,

    /// Ignore modification times, always compare checksums (rsync --ignore-times)
    #[usage(display_order = 200, long)]
    pub ignore_times: bool,

    /// Only compare file size, skip mtime checks (rsync --size-only)
    #[usage(display_order = 210, long)]
    pub size_only: bool,

    /// Always compare checksums instead of size+mtime (slow but thorough, rsync --checksum)
    #[usage(display_order = 220, short = 'c', long)]
    pub checksum: bool,

    /// Verify file integrity against staged BLAKE3 verification
    ///
    /// Modes:
    /// - after: Verify staged content before committing each file
    /// - only: Audit file integrity without modifying anything
    /// - no: Disable verification
    #[usage(
        verbatim_doc_comment,
        display_order = 230,
        long,
        value_enum,
        default = "no"
    )]
    pub verify: VerifyMode,

    // Filtering
    /// Exclude files matching pattern (can be repeated)
    /// Examples: "*.log", "node_modules", "target/"
    #[usage(display_order = 240, long)]
    pub exclude: Vec<String>,

    /// Include files matching pattern (can be repeated, processed in order with --exclude)
    /// Examples: "*.rs", "important.log"
    #[usage(display_order = 250, long)]
    pub include: Vec<String>,

    /// Filter rules in rsync syntax (repeatable; first match wins)
    /// Examples:
    ///   "+ *.rs"     Include Rust files
    ///   "- *.log"    Exclude log files
    ///   "- target/*" Exclude target contents
    #[usage(verbatim_doc_comment, display_order = 260, long, allow_hyphen_values)]
    pub filter: Vec<String>,

    /// Read exclude patterns from file (one pattern per line)
    #[usage(display_order = 270, long, value_hint = usage::ValueHint::FilePath)]
    pub exclude_from: Option<std::path::PathBuf>,

    /// Read include patterns from file (one pattern per line)
    #[usage(display_order = 280, long, value_hint = usage::ValueHint::FilePath)]
    pub include_from: Option<std::path::PathBuf>,

    /// Apply exclude template from ~/.config/sy/templates/ (can be repeated)
    /// Examples: "rust", "node", "python"
    #[usage(display_order = 290, long)]
    pub exclude_template: Vec<String>,

    /// Filter files based on .gitignore rules (opt-in)
    ///
    /// By default, sy copies all files like rsync/cp.
    /// Use this flag to respect .gitignore rules for developer-friendly syncs.
    #[usage(display_order = 300, long)]
    pub gitignore: bool,

    /// Exclude .git directories from the sync (opt-in)
    ///
    /// By default, sy copies .git directories like rsync/cp.
    /// Use this flag to skip version control directories for faster syncs.
    #[usage(display_order = 310, long)]
    pub exclude_vcs: bool,

    /// Minimum file size to sync (e.g., "1MB", "500KB")
    #[usage(skip)]
    pub min_size: Option<u64>,

    /// Maximum file size to sync (e.g., "100MB", "1GB")
    #[usage(skip)]
    pub max_size: Option<u64>,

    // Backup
    /// Make backups of existing destination files
    /// Optional MODE: none, simple (default with -b)
    #[usage(display_order = 340, short = 'b', long, default_missing = "simple")]
    pub backup: Option<String>,

    /// Directory to store backup files (default: same as destination)
    #[usage(display_order = 350, long, value_hint = usage::ValueHint::DirPath)]
    pub backup_dir: Option<PathBuf>,

    /// Backup file suffix
    #[usage(display_order = 360, long, default = "~")]
    pub suffix: String,

    // Remote and transfer
    /// Compression mode for transfers
    /// - auto: Content-based detection with sampling (default when enabled)
    /// - extension: Extension-only detection (legacy)
    /// - always: Always compress (override detection)
    /// - never: Never compress (override detection)
    ///
    /// -z (no value) enables auto compression
    /// --compress=MODE for explicit control
    #[usage(
        verbatim_doc_comment,
        display_order = 370,
        short = 'z',
        long,
        value_enum,
        default = "never",
        default_missing = "auto"
    )]
    pub compress: CompressionDetection,

    /// Bandwidth limit in bytes per second (e.g., "1MB", "500KB")
    #[usage(skip)]
    pub bwlimit: Option<u64>,

    /// I/O timeout in seconds (for SSH connections)
    #[usage(display_order = 390, long)]
    pub timeout: Option<u64>,

    /// Connection timeout in seconds (for SSH connections)
    #[usage(display_order = 400, long)]
    pub contimeout: Option<u64>,

    // Output and profiles
    /// Verbosity level (can be repeated: -v, -vv, -vvv)
    #[usage(display_order = 410, short, long, count)]
    pub verbose: u8,

    /// Quiet mode (only show errors)
    #[usage(display_order = 420, short, long)]
    pub quiet: bool,

    /// Show what changed for each file (like rsync -i)
    #[usage(display_order = 430, long, short = 'i')]
    pub itemize_changes: bool,

    /// Show file transfer statistics after sync completes
    #[usage(display_order = 440, long)]
    pub stats: bool,

    /// Show detailed performance summary at the end
    #[usage(display_order = 450, long)]
    pub perf: bool,

    /// Show file sizes in human-readable format (e.g., 1K, 234M, 2G)
    #[usage(display_order = 460, long)]
    pub human_readable: bool,

    /// Output JSON (newline-delimited JSON for scripting)
    #[usage(display_order = 470, long)]
    pub json: bool,

    /// Use named profile from config file
    #[usage(display_order = 480, long)]
    pub profile: Option<String>,

    /// List all available profiles
    #[usage(display_order = 490, long)]
    pub list_profiles: bool,

    /// Show details of a specific profile
    #[usage(display_order = 500, long)]
    pub show_profile: Option<String>,

    // rsync compatibility (hidden, no-op)
    /// Recursive (no-op: sy is always recursive, for rsync compatibility)
    #[usage(short = 'r', hide)]
    pub recursive: bool,
}

impl Cli {
    pub fn parse() -> Self {
        match Arguments::parse().into_cli() {
            Ok(cli) => cli,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(2);
            }
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        // --diff is a dry-run display variant; without --dry-run it silently
        // showed nothing, which reads as success while doing nothing at all.
        if self.diff && !self.dry_run {
            anyhow::bail!("--diff requires --dry-run (it details planned changes only)");
        }

        // Pull (remote source -> local destination) runs on the v3 engine.
        // Flags the v3 pull path does not implement yet are rejected up
        // front rather than silently ignored mid-sync. Each of these has a
        // concrete remaining design, not a legacy-transport excuse:
        // - --remove-source-files needs confined server-side source removal;
        // - --copy-links needs a confined remote follow-walk.
        if let (Some(source), Some(dest)) = (&self.source, &self.destination) {
            if source.is_remote() && dest.is_local() {
                let unsupported = [
                    (self.remove_source_files, "--remove-source-files"),
                    // Both routes into Follow mode need the confined remote
                    // follow-walk design.
                    (
                        self.copy_links || self.links == SymlinkMode::Follow,
                        "--copy-links/--links=follow",
                    ),
                ];
                for (enabled, flag) in unsupported {
                    if enabled {
                        anyhow::bail!(
                            "{flag} is not yet supported for remote->local pulls on the v3 \
                             engine; it would be silently ignored, so it is rejected \
                             instead."
                        );
                    }
                }
            }
        }

        // Validate size filters first (independent of source path)
        if let (Some(min), Some(max)) = (self.min_size, self.max_size) {
            if min > max {
                anyhow::bail!(
                    "--min-size ({}) cannot be greater than --max-size ({})",
                    min,
                    max
                );
            }
        }

        // Validate comparison flags (mutually exclusive)
        let comparison_flags = [self.ignore_times, self.size_only, self.checksum];
        let enabled_count = comparison_flags.iter().filter(|&&x| x).count();
        if enabled_count > 1 {
            anyhow::bail!("--ignore-times, --size-only, and --checksum are mutually exclusive");
        }

        // Validate deletion threshold (0-100)

        // --verify=only conflicts with modification flags
        if self.verify == VerifyMode::Only {
            if self.delete {
                anyhow::bail!("--verify=only cannot be used with --delete (read-only mode)");
            }
            if self.dry_run {
                anyhow::bail!("--verify=only is already read-only, --dry-run is redundant");
            }
        }

        // --list-profiles and --show-profile don't need source/destination
        if self.list_profiles || self.show_profile.is_some() {
            return Ok(());
        }

        // If using --profile, source/destination come from profile (validated later)
        // Otherwise, source and destination must be provided
        if self.profile.is_none() && (self.source.is_none() || self.destination.is_none()) {
            anyhow::bail!("Source and destination are required (or use --profile)");
        }

        // Only validate local source paths (remote paths are validated during connection)
        if let Some(source) = &self.source {
            if source.is_local() {
                let path = source.path();
                // Preserved/skipped dangling links are valid selected leaves.
                // Copy-links target validation belongs to the scoped scanner.
                let observation = std::fs::symlink_metadata(path);
                if observation
                    .as_ref()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    anyhow::bail!("Source path does not exist: {}", source);
                }
                observation.with_context(|| format!("Cannot inspect source path: {source}"))?;
            }
        }

        Ok(())
    }

    /// Get the verification mode based on --verify flag
    pub fn verification_mode(&self) -> VerificationMode {
        match self.verify {
            VerifyMode::No => VerificationMode::None,
            VerifyMode::After | VerifyMode::Only => VerificationMode::Verify,
        }
    }

    /// Get the effective symlink mode (applying --copy-links flag override)
    pub fn symlink_mode(&self) -> SymlinkMode {
        if self.copy_links {
            SymlinkMode::Follow
        } else {
            self.links
        }
    }

    /// Get scan options based on CLI flags
    ///
    /// Default behavior (rsync-compatible): Copy all files including .git
    /// Explicit flags for developer workflows:
    /// - --gitignore: Opt-in to respect .gitignore rules
    /// - --exclude-vcs: Opt-in to exclude .git directories
    pub fn scan_options(&self) -> ScanOptions {
        // respect_gitignore: true only if --gitignore flag is set (opt-in)
        let respect_gitignore = self.gitignore;

        // include_git_dir: false only if --exclude-vcs flag is set (opt-out)
        let include_git_dir = !self.exclude_vcs;

        ScanOptions {
            respect_gitignore,
            include_git_dir,
            dirs_only: self.dirs,
        }
    }

    pub fn log_level(&self) -> tracing::Level {
        if self.quiet || self.json {
            return tracing::Level::ERROR;
        }

        match self.verbose {
            0 => tracing::Level::WARN,
            1 => tracing::Level::INFO,
            _ => tracing::Level::TRACE,
        }
    }

    /// Check if permissions should be preserved (archive mode or explicit flag)
    pub fn should_preserve_permissions(&self) -> bool {
        self.archive || self.preserve_permissions
    }

    /// Check if modification times should be preserved (archive mode or explicit flag)
    pub fn should_preserve_times(&self) -> bool {
        self.archive || self.preserve_times
    }

    /// Check if symlinks should be preserved (archive mode enables by default)
    #[allow(dead_code)] // Public API for symlink preservation (planned feature)
    pub fn should_preserve_symlinks(&self) -> bool {
        // Archive mode implies -l (preserve symlinks)
        // Unless user explicitly set --links to something else or used -L
        if self.archive && !self.copy_links {
            true
        } else {
            self.symlink_mode() == SymlinkMode::Preserve
        }
    }
}

#[cfg(test)]
mod tests {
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
            backup: None,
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
}
