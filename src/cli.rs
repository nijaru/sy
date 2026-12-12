use crate::path::SyncPath;
use anyhow::Context as _;
use usage::ValueEnum;

mod args;
mod parser;
pub use args::PathError;
pub use parser::Arguments;
use std::path::PathBuf;

use crate::engine::backup::BackupMode;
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

pub fn parse_bandwidth_limit(s: &str) -> Result<std::num::NonZeroU64, String> {
    std::num::NonZeroU64::new(parse_size(s)?)
        .ok_or_else(|| "--bwlimit must be greater than zero".to_owned())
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

    /// Follow symlinks to regular files within the source tree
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
    #[usage(display_order = 30, long)]
    pub delete: bool,

    /// Transfer directories without recursing (like rsync -d)
    #[usage(display_order = 40, long)]
    pub dirs: bool,

    /// Cap parallel file transfers; resource limits may lower this
    #[usage(display_order = 50, short = 'j', long, default = "10")]
    pub parallel: usize,

    /// Maximum deletions allowed
    /// - Absolute count: --max-delete=1000
    /// - Percentage: --max-delete=50%
    /// - 0 refuses any deletion; unlimited removes the ceiling
    #[usage(verbatim_doc_comment, display_order = 60, long, default = "50%")]
    pub max_delete: String,

    /// Bypass the delete safety threshold except for an explicit zero count
    #[usage(display_order = 70, long)]
    pub force_delete: bool,

    /// Remove source files after successful transfer (like mv)
    #[usage(display_order = 80, long)]
    pub remove_source_files: bool,

    // Preservation
    /// Preserve permissions
    #[usage(display_order = 90, short = 'p', long)]
    pub preserve_permissions: bool,

    /// Preserve modification times (default except for size-only or relaxed quick checks)
    #[usage(display_order = 100, short = 't', long)]
    pub preserve_times: bool,

    /// Symlink handling mode (preserve, follow, skip). Within a source tree,
    /// follow accepts only regular-file targets and rejects directory symlinks.
    #[usage(display_order = 110, long, value_enum, default = "preserve")]
    pub links: SymlinkMode,

    /// Follow symlinks to regular files within the source tree (shortcut for --links=follow).
    /// Directory symlinks inside the tree are rejected.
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

    /// Disable permission preservation (-a or -p)
    #[usage(display_order = 161, long)]
    pub no_perms: bool,

    /// Do not preserve modification times, even with -a or -t
    #[usage(display_order = 162, long)]
    pub no_times: bool,

    /// Preserve symlinks as symlinks (the default)
    #[usage(display_order = 163, short = 'l')]
    pub preserve_links: bool,

    /// Skip symlinks, overriding symlink preservation or following
    #[usage(display_order = 164, long)]
    pub no_links: bool,

    /// Assert exclusive control of all access to the destination mount for the entire run.
    ///
    /// This operator assertion admits mounts that cannot enforce private POSIX staging, such as
    /// removable FAT32/exFAT or fixed-mode NTFS-3G. Applies to local copies and SSH pushes and pulls.
    /// The destination mount is qualified during both preview and apply.
    #[usage(display_order = 164, long)]
    pub assume_exclusive_destination: bool,

    // Comparison and verification
    /// Allow this many seconds of mtime difference in the size-plus-mtime quick check
    #[usage(display_order = 165, long, value_name = "SECS", default = "0")]
    pub modify_window: u64,

    /// Skip regular files if the destination is a newer regular file
    #[usage(display_order = 170, short = 'u', long)]
    pub update: bool,

    /// Don't create new files on destination, only update existing
    #[usage(display_order = 180, long)]
    pub existing: bool,

    /// Skip files that already exist in destination (rsync --ignore-existing)
    #[usage(display_order = 190, long)]
    pub ignore_existing: bool,

    /// Ignore size and modification times, always transfer files (rsync --ignore-times)
    #[usage(display_order = 200, long)]
    pub ignore_times: bool,

    /// Only compare file size, skip mtime checks (rsync --size-only)
    #[usage(display_order = 210, long)]
    pub size_only: bool,

    /// Always compare checksums instead of size+mtime (slow but thorough, rsync --checksum)
    #[usage(display_order = 220, short = 'c', long)]
    pub checksum: bool,

    /// Verify file integrity with staged BLAKE3 hashing
    ///
    /// Modes:
    /// - after: Verify staged content before committing each file
    /// - only: Audit local file integrity without modifying anything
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
    /// Exclude files matching pattern (repeatable; e.g., "*.log", "node_modules", "target/")
    #[usage(display_order = 240, long)]
    pub exclude: Vec<String>,

    /// Include files matching pattern (repeatable; evaluated before --exclude; use --filter for mixed order)
    #[usage(display_order = 250, long)]
    pub include: Vec<String>,

    /// Include and exclude filter rules (repeatable; first match wins)
    /// Examples:
    /// - "+ *.rs": include Rust files
    /// - "- *.log": exclude log files
    /// - "- target/*": exclude target contents
    /// - "!": clear the current rule list
    #[usage(verbatim_doc_comment, display_order = 260, long, allow_hyphen_values)]
    pub filter: Vec<String>,

    /// Read exclude patterns from file (one pattern per line)
    #[usage(display_order = 270, long, value_hint = usage::ValueHint::FilePath)]
    pub exclude_from: Option<std::path::PathBuf>,

    /// Read include patterns from file (one pattern per line)
    #[usage(display_order = 280, long, value_hint = usage::ValueHint::FilePath)]
    pub include_from: Option<std::path::PathBuf>,

    /// Apply exclude template from config templates dir (repeatable; e.g., "rust", "node", "python")
    #[usage(display_order = 290, long)]
    pub exclude_template: Vec<String>,

    /// Filter files using .gitignore and .ignore rules (opt-in)
    #[usage(display_order = 300, long)]
    pub gitignore: bool,

    /// Exclude version control directories (.git, .svn, .hg, .bzr)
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
    #[usage(display_order = 340, short = 'b', long)]
    pub backup: bool,

    /// Backup naming (simple or numbered, defaults to simple when backups are enabled)
    #[usage(display_order = 345, long, value_name = "MODE", value_enum)]
    pub backup_mode: Option<BackupMode>,

    /// Directory to store backup files (default: same as destination)
    #[usage(display_order = 350, long, value_hint = usage::ValueHint::DirPath)]
    pub backup_dir: Option<PathBuf>,

    /// Suffix for simple backups
    #[usage(display_order = 360, long, default = "~")]
    pub suffix: String,

    // Remote and transfer
    /// Compression mode for transfers
    /// - auto: Content-based detection with sampling (default when enabled)
    /// - extension: Legacy alias for auto (content sampling)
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
    pub bwlimit: Option<std::num::NonZeroU64>,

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

    /// Show file sizes in human-readable units (default; accepted for rsync compatibility)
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
        Self::parse_with_parallel_origin().0
    }

    pub fn parse_with_parallel_origin() -> (Self, bool) {
        let arguments = Arguments::parse();
        let parallel_explicit = arguments.parallel_is_explicit();
        match arguments.into_cli() {
            Ok(cli) => (cli, parallel_explicit),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(2);
            }
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.backup_mode.is_some() && !(self.backup || self.backup_dir.is_some()) {
            anyhow::bail!("--backup-mode requires --backup or --backup-dir");
        }

        // --diff is a dry-run display variant; without --dry-run it silently
        // showed nothing, which reads as success while doing nothing at all.
        if self.diff && !self.dry_run {
            anyhow::bail!("--diff requires --dry-run (it details planned changes only)");
        }

        if let (Some(source), Some(dest)) = (&self.source, &self.destination) {
            if source.is_remote() && dest.is_remote() {
                anyhow::bail!("Remote-to-remote sync is not supported");
            }
            if source.is_remote() && dest.is_local() {
                let unsupported = [
                    (self.remove_source_files, "--remove-source-files"),
                    // Both routes into Follow mode need the confined remote
                    // follow-walk design.
                    (
                        self.symlink_mode() == SymlinkMode::Follow,
                        "--copy-links/--links=follow",
                    ),
                ];
                for (enabled, flag) in unsupported {
                    if enabled {
                        anyhow::bail!("{flag} is not supported for remote-to-local pulls");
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

        // --verify=only conflicts with modification flags
        if self.verify == VerifyMode::Only {
            if self.delete {
                anyhow::bail!("--verify=only cannot be used with --delete (read-only mode)");
            }
            if self.remove_source_files {
                anyhow::bail!(
                    "--verify=only cannot be used with --remove-source-files (read-only mode)"
                );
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
            anyhow::bail!(
                "Source and destination are required (or use --profile). Run 'sy --help' for usage."
            );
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
        if self.no_links {
            SymlinkMode::Skip
        } else if self.copy_links {
            SymlinkMode::Follow
        } else if self.preserve_links {
            SymlinkMode::Preserve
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
        !self.no_perms && (self.archive || self.preserve_permissions)
    }

    /// Preserve mtimes by default so the next quick check can skip unchanged files.
    pub fn should_preserve_times(&self) -> bool {
        // A relaxed match can leave different bytes in place. Giving them
        // the source mtime would hide the difference from later quick checks.
        let relaxed =
            self.size_only || (self.modify_window > 0 && !self.checksum && !self.ignore_times);
        !self.no_times && (self.archive || self.preserve_times || !relaxed)
    }

    /// Check if symlinks should be preserved (archive mode enables by default)
    pub fn should_preserve_symlinks(&self) -> bool {
        self.symlink_mode() == SymlinkMode::Preserve
    }
}

#[cfg(test)]
mod tests;
