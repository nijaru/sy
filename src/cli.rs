//! Command-line declaration. The derive generates the parser, help
//! text, completions, and the KDL spec consumed by the manpage
//! generator (`examples/man-gen.rs`). Filter rule ordering
//! (first match wins across `--include`/`--exclude`) is not
//! expressible as two independent vectors, so `main` re-derives
//! the ordered rule list from argv; the vectors here exist for
//! spec completeness.

use std::path::PathBuf;

/// Fast one-way file synchronization with an rsync-like CLI.
#[derive(usage::Cli, Debug)]
#[usage(
    bin = "sy",
    version,
    about = "Fast file synchronization in Rust",
    completion,
    long_about = "Fast one-way file synchronization. With a trailing slash on a source directory, its contents are copied into the destination; otherwise the destination gains a child named after the source. One operand may be remote: [user@]host:path",
    unknown_flags = "error",
    args_override_self = false
)]
pub struct Arguments {
    /// Source and destination operands: SOURCE... DEST. The last
    /// operand is the destination; all preceding ones are sources.
    #[usage(value_hint = usage::ValueHint::FilePath)]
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

    /// Preserve POSIX ACLs (access and default)
    #[usage(display_order = 45, short = 'A', long = "acls")]
    pub acls: bool,

    /// Report what would change; write nothing
    #[usage(display_order = 50, short = 'n', long = "dry-run")]
    pub dry_run: bool,

    /// Print each published file
    #[usage(display_order = 60, short = 'v', long)]
    pub verbose: bool,

    /// Copy symlinks as symlinks (the default)
    #[usage(display_order = 70, short = 'l', long)]
    pub links: bool,

    /// Skip files that are newer at the destination
    #[usage(display_order = 80, short = 'u', long)]
    pub update: bool,

    /// Compress file data on remote transfers
    #[usage(display_order = 90, short = 'z', long)]
    pub compress: bool,

    /// Back up replaced or deleted files
    #[usage(display_order = 100, short = 'b', long)]
    pub backup: bool,

    /// Put backups under DIR (relative to DEST); implies --backup
    #[usage(display_order = 110, long = "backup-dir")]
    pub backup_dir: Option<PathBuf>,

    /// Backup suffix (default: tilde)
    #[usage(display_order = 120, long)]
    pub suffix: Option<String>,

    /// Always copy regular files
    #[usage(display_order = 130, short = 'I', long = "ignore-times")]
    pub ignore_times: bool,

    /// Skip files of equal size
    #[usage(display_order = 140, long = "size-only")]
    pub size_only: bool,

    /// Never overwrite existing files
    #[usage(display_order = 150, long = "ignore-existing")]
    pub ignore_existing: bool,

    /// Never create new files
    #[usage(display_order = 160, long = "existing-only")]
    pub existing_only: bool,

    /// Tolerate timestamps within SEC seconds
    #[usage(display_order = 170, long = "modify-window")]
    pub modify_window: Option<u64>,

    /// Remove destination-only entries (mirror)
    #[usage(display_order = 180, long)]
    pub delete: bool,

    /// Delete even filter-excluded entries
    #[usage(display_order = 190, long = "delete-excluded")]
    pub delete_excluded: bool,

    /// Refuse to delete more than N entries
    #[usage(display_order = 200, long = "max-delete")]
    pub max_delete: Option<u64>,

    /// Never use delta transfer for large files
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
        let script = super::Arguments::completion_script(usage::complete::Shell::Bash);
        assert!(
            script.contains("sy"),
            "completion script should name the binary"
        );
    }
}
