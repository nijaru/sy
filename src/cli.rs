//! Command-line declaration. The derive generates the parser, help
//! text, completions, and the KDL spec consumed by the manpage
//! generator (`examples/man-gen.rs`). Filter rule ordering
//! (first match wins across `--include`/`--exclude`) is not
//! expressible as two independent vectors, so `main` re-derives
//! the ordered rule list from argv; the vectors here exist for
//! spec completeness.

use std::path::PathBuf;

/// Fast one-way file synchronization with an rsync-like CLI.
#[derive(usage_rs::Cli, Debug)]
#[usage(
    bin = "sy",
    version,
    about = "Fast one-way file synchronization",
    completion,
    long_about = "Copy SOURCE... to DEST. Use src/ for the contents or src for the directory itself. Use -a to preserve permissions and modification times. A late error can leave earlier changes in place. Remote sync takes one source and one destination, with one remote operand ([user@]host:path). Run the same sy revision on both hosts.",
    unknown_flags = "error",
    args_override_self = false
)]
pub struct Arguments {
    /// Source and destination operands: SOURCE... DEST. The last
    /// operand is the destination; all preceding ones are sources.
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub operands: Vec<PathBuf>,

    /// Archive mode: preserve permissions and times (-pt)
    #[usage(display_order = 0, short = 'a', long)]
    pub archive: bool,

    /// Preserve modification times
    #[usage(display_order = 10, short = 't', long)]
    pub times: bool,

    /// Preserve permissions
    #[usage(display_order = 20, short = 'p', long)]
    pub perms: bool,

    /// Preserve hardlink groups
    #[usage(display_order = 30, short = 'H', long = "hard-links")]
    pub hard_links: bool,

    /// Preserve extended attributes
    #[usage(display_order = 40, short = 'X', long)]
    pub xattrs: bool,

    /// Preserve Linux POSIX access and default ACLs
    #[usage(display_order = 45, short = 'A', long = "acls")]
    pub acls: bool,

    /// Preview changes without modifying either tree
    #[usage(display_order = 50, short = 'n', long = "dry-run")]
    pub dry_run: bool,

    /// Print file and link changes on local copies and pulls
    #[usage(display_order = 60, short = 'v', long)]
    pub verbose: bool,

    /// Copy symlinks as symlinks (the default)
    #[usage(display_order = 70, short = 'l', long)]
    pub links: bool,

    /// Skip files that are newer at the destination
    #[usage(display_order = 80, short = 'u', long)]
    pub update: bool,

    /// Compress remote whole-file data with zstd, not deltas
    #[usage(display_order = 90, short = 'z', long)]
    pub compress: bool,

    /// Back up replaced or deleted files
    #[usage(display_order = 100, short = 'b', long)]
    pub backup: bool,

    /// Store backups in DIR; relative paths start at DEST. Implies --backup
    #[usage(display_order = 110, long = "backup-dir")]
    pub backup_dir: Option<PathBuf>,

    /// Backup suffix (default: tilde)
    #[usage(display_order = 120, long)]
    pub suffix: Option<String>,

    /// Bypass the size and time quick check for regular files
    #[usage(display_order = 130, short = 'I', long = "ignore-times")]
    pub ignore_times: bool,

    /// Skip data transfer when regular file sizes match
    #[usage(display_order = 140, long = "size-only")]
    pub size_only: bool,

    /// Never overwrite existing files
    #[usage(display_order = 150, long = "ignore-existing")]
    pub ignore_existing: bool,

    /// Skip missing files and links; still merge directories
    #[usage(display_order = 160, long = "existing-only")]
    pub existing_only: bool,

    /// Tolerate timestamps within SEC seconds
    #[usage(display_order = 170, long = "modify-window")]
    pub modify_window: Option<u64>,

    /// Remove destination-only entries (mirror)
    #[usage(display_order = 180, long)]
    pub delete: bool,

    /// With --delete, remove excluded destination entries too
    #[usage(display_order = 190, long = "delete-excluded")]
    pub delete_excluded: bool,

    /// With --delete, refuse before writing if deletions exceed N
    #[usage(display_order = 200, long = "max-delete")]
    pub max_delete: Option<u64>,

    /// Send whole files instead of remote deltas
    #[usage(display_order = 210, long = "no-delta")]
    pub no_delta: bool,

    /// Remove verified source files after destination work succeeds
    #[usage(display_order = 220, long = "remove-source-files")]
    pub remove_source_files: bool,

    /// Exclude matching paths (first match wins; repeatable)
    #[usage(display_order = 230, long)]
    pub exclude: Vec<String>,

    /// Include matching paths (first match wins; repeatable)
    #[usage(display_order = 240, long)]
    pub include: Vec<String>,

    /// Read exclude patterns from FILE, one per line (repeatable)
    #[usage(display_order = 250, long = "exclude-from")]
    pub exclude_from: Vec<PathBuf>,

    /// Read include patterns from FILE, one per line (repeatable)
    #[usage(display_order = 260, long = "include-from")]
    pub include_from: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn spec_covers_public_flags_and_completions() {
        let kdl = super::Arguments::to_kdl();
        for flag in [
            "--archive",
            "--dry-run",
            "--delete",
            "--delete-excluded",
            "--max-delete",
            "--exclude",
            "--include",
            "--backup-dir",
            "--remove-source-files",
            "--no-delta",
            "--exclude-from",
            "--include-from",
        ] {
            assert!(kdl.contains(flag), "{flag} missing from generated spec");
        }
        let script = super::Arguments::completion_script(usage_rs::complete::Shell::Bash);
        assert!(
            script.contains("sy"),
            "completion script should name the binary"
        );
    }
}
