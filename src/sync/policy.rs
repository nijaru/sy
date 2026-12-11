//! Synchronization policy translations and controller mappings.
//!
//! Converts high-level CLI and `SyncConfig` options into engine-level requests
//! (`ScanRequest`, `EntryMetadataRequest`, `ComparisonPolicy`, `DeletePolicy`,
//! `CompressionPolicy`), evaluates filtering and deletion scopes, and maps
//! controller results and errors back into `SyncStats` and `SyncError`.

use crate::cli::SymlinkMode;
#[cfg(feature = "ssh")]
use crate::engine::compression::CompressionDetection;
use crate::error::{Result, SyncError};
use crate::filter::FilterEngine;
use crate::sync::config::{DeleteMode, SyncConfig};
use crate::sync::scanner::ScanOptions;
use crate::sync::stats::SyncStats;
use futures::future;
#[cfg(feature = "ssh")]
use sy::engine::compression::CompressionPolicy;
use sy::engine::controller::{
    preview_sync, ControllerError, PlanOptions, PreflightStop, PreviewOp, SyncPlan, SyncPreview,
    SyncSummary,
};
use sy::engine::delete_plan::{DeletePlanError, DeletePolicy};
use sy::engine::domain::{Entry, EntryKind, RelativePath, SyncOp};
use sy::engine::namespace::NamespacePreflightError;
use sy::engine::planner::{ComparisonMode, ComparisonPolicy};
use sy::engine::reconcile::EntryStream;
use sy::engine::scan::{EntryMetadataRequest, ScanRequest};

#[cfg(feature = "ssh")]
pub(super) fn session_intent(config: &SyncConfig) -> sy::protocol::SessionIntent {
    sy::protocol::SessionIntent {
        preservation: sy::protocol::PreservationRequest {
            permissions: config.preserve.permissions,
            xattrs: config.preserve.xattrs,
            acls: config.preserve.acls,
            hardlinks: config.preserve.hardlinks,
            flags: config.preserve.flags,
        },
        follow_source_symlinks: config.preserve.symlink_mode == SymlinkMode::Follow,
    }
}

pub(crate) fn sync_reporter(config: &SyncConfig) -> std::sync::Arc<sy::sync::output::SyncReporter> {
    std::sync::Arc::new(sy::sync::output::SyncReporter::new(
        config.itemize_changes,
        config.json,
        config.quiet,
        config.perf,
    ))
}

/// Emit terminal success only after required filesystem and transport completion.
pub(crate) fn finish_report(
    reporter: &sy::sync::output::SyncReporter,
    stats: &SyncStats,
    scan: std::time::Duration,
    transfer: std::time::Duration,
) -> Result<()> {
    reporter.finish(
        &sy::sync::output::SummaryCounts {
            files_created: stats.files_created,
            files_updated: stats.files_updated,
            files_skipped: stats.files_skipped,
            files_deleted: stats.files_deleted,
            bytes_transferred: stats.bytes_transferred,
            duration_secs: stats.duration.as_secs_f64(),
            files_verified: stats.files_verified as u64,
            verification_failures: stats.verification_failures,
        },
        sy::sync::output::SyncTimings { scan, transfer },
    )?;
    Ok(())
}

pub(crate) struct SourceFilterSelection {
    filter: FilterEngine,
    excluded_subtree: Option<RelativePath>,
}

impl SourceFilterSelection {
    pub(crate) fn new(filter: FilterEngine) -> Self {
        Self {
            filter,
            excluded_subtree: None,
        }
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn prunes_descendant(&self, path: &RelativePath) -> bool {
        self.excluded_subtree
            .as_ref()
            .is_some_and(|parent| path.as_path().starts_with(parent.as_path()))
    }

    pub(crate) fn includes(&mut self, entry: &Entry) -> bool {
        if let Some(excluded) = self.excluded_subtree.as_ref() {
            if entry.path.as_path().starts_with(excluded.as_path()) {
                return false;
            }
            self.excluded_subtree = None;
        }

        let included = self
            .filter
            .should_include(entry.path.as_path(), entry.is_directory());
        if !included && entry.is_directory() {
            self.excluded_subtree = Some(entry.path.clone());
        }
        included
    }
}

pub(crate) fn filtered_source_stream(source: EntryStream, filter: FilterEngine) -> EntryStream {
    if filter.is_empty() {
        return source;
    }

    let mut selection = SourceFilterSelection::new(filter);
    source.filter_map(move |item| {
        let keep = match item.as_ref() {
            Ok(entry) => selection.includes(entry),
            Err(_) => true,
        };
        future::ready(keep.then_some(item))
    })
}

/// Content comparisons retain the scanned physical address and opened-file
/// identity, including explicit copy-links observations.
pub(crate) async fn observed_hash(
    endpoint: &dyn crate::endpoint::Endpoint,
    entry: &Entry,
    follow: bool,
) -> Result<[u8; 32]> {
    let rooted = endpoint
        .source_rooted_authority()
        .await?
        .ok_or_else(|| SyncError::Config("endpoint cannot bind an observed source hash".into()))?;
    if !follow {
        let fingerprint =
            sy::endpoint::existing::fingerprint(rooted.clone(), entry.clone(), Default::default())
                .await
                .map_err(map_io)?;
        // This helper compares local operator operands. Remote fingerprint RPCs
        // retain the peer's held-root semantics without this pathname contract.
        tokio::task::spawn_blocking(move || rooted.verify_root_path_blocking())
            .await
            .map_err(map_io)?
            .map_err(map_io)?;
        return Ok(fingerprint.content);
    }
    let file = endpoint
        .open_native_file_following(entry.path.as_path())
        .await?
        .ok_or_else(|| {
            SyncError::Config("endpoint cannot hash a followed source observation".into())
        })?;
    let entry = entry.clone();
    let expected = entry.identity.ok_or_else(|| SyncError::SourceChanged {
        path: entry.path.as_path().to_path_buf(),
    })?;
    let path = entry.path.clone();
    let hashing_root = rooted.clone();
    let digest = tokio::task::spawn_blocking(move || {
        let validate = |file: &std::fs::File| -> Result<()> {
            hashing_root.verify_root_path_blocking().map_err(map_io)?;
            if hashing_root
                .source_file_identity_blocking(file)
                .map_err(map_io)?
                != Some(expected)
            {
                return Err(SyncError::SourceChanged {
                    path: entry.path.as_path().to_path_buf(),
                });
            }
            Ok(())
        };
        file.verify()?;
        let read = hashing_root
            .begin_source_read_if_source_blocking(&entry.path, file.file())
            .map_err(map_io)?;
        validate(file.file())?;
        let digest = crate::endpoint::existing::hash_observed_bytes(
            &mut file.file(),
            entry.size,
            &entry.path,
        )
        .map_err(|error| match error {
            crate::endpoint::existing::ExistingDestinationError::ObservationChanged(path) => {
                SyncError::SourceChanged {
                    path: path.into_path_buf(),
                }
            }
            crate::endpoint::existing::ExistingDestinationError::Io(error) => SyncError::Io(error),
            error => map_io(error),
        })?;
        validate(file.file())?;
        if let Some(read) = read {
            read.finish().map_err(map_io)?;
        }
        file.finish()?;
        Ok::<_, SyncError>(digest)
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error)))??;
    // Check the followed name still identifies the held observation; a retarget
    // during comparison must not authorize an unchanged-file decision.
    let reopened = endpoint
        .open_native_file_following(path.as_path())
        .await?
        .ok_or_else(|| SyncError::SourceChanged {
            path: path.as_path().to_path_buf(),
        })?;
    tokio::task::spawn_blocking(move || {
        rooted.verify_root_path_blocking().map_err(map_io)?;
        if rooted
            .source_file_identity_blocking(reopened.file())
            .map_err(map_io)?
            != Some(expected)
        {
            return Err(SyncError::SourceChanged {
                path: path.into_path_buf(),
            });
        }
        Ok::<_, SyncError>(digest)
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
}

pub(super) fn validate_copied_root_preservation(config: &SyncConfig, copied: bool) -> Result<()> {
    if copied && (config.preserve.xattrs || config.preserve.acls || config.preserve.flags) {
        return Err(SyncError::Config(
            sy::engine::executor::ExecutionError::CopiedRootExtendedMetadata.to_string(),
        ));
    }
    Ok(())
}

pub(super) fn validate_source_removal(config: &SyncConfig, tree: bool) -> Result<()> {
    if tree && config.remove_source_files && config.preserve.symlink_mode == SymlinkMode::Follow {
        // A tree may select both a referent and a link to it for retirement.
        // Neither replay order nor revalidation can assume those inputs independent.
        return Err(SyncError::Config(
            "--remove-source-files cannot be combined with --copy-links or --links=follow for directories".into(),
        ));
    }
    Ok(())
}

pub(crate) fn source_scan_request(config: &SyncConfig, scan_options: ScanOptions) -> ScanRequest {
    ScanRequest {
        respect_gitignore: scan_options.respect_gitignore,
        include_git_dir: scan_options.include_git_dir,
        // --copy-links: the walk yields target kinds.
        follow_symlinks: config.preserve.symlink_mode == SymlinkMode::Follow,
        max_depth: selection_max_depth(config, scan_options),
        metadata: metadata_request(config),
    }
}

pub(crate) fn destination_scan_request(config: &SyncConfig) -> ScanRequest {
    ScanRequest {
        respect_gitignore: false,
        include_git_dir: true,
        follow_symlinks: false,
        max_depth: None,
        metadata: metadata_request(config),
    }
}

pub(crate) fn metadata_request(config: &SyncConfig) -> EntryMetadataRequest {
    EntryMetadataRequest {
        unix_mode: true,
        symlink_target: true,
        identity: true,
        hardlink_group: config.preserve.hardlinks,
    }
}

pub(crate) fn selection_max_depth(config: &SyncConfig, scan_options: ScanOptions) -> Option<usize> {
    (config.dirs || scan_options.dirs_only).then_some(1)
}

pub(crate) fn entry_in_depth_scope(entry: &Entry, max_depth: Option<usize>) -> bool {
    max_depth.is_none_or(|depth| entry.path.as_path().components().count() <= depth)
}

pub(crate) fn entry_in_vcs_scope(entry: &Entry, include_git_dir: bool) -> bool {
    include_git_dir
        || !entry
            .path
            .as_path()
            .components()
            .any(|component| component.as_os_str() == std::ffi::OsStr::new(".git"))
}

pub(super) fn transfer_selection(config: &SyncConfig) -> impl Fn(&Entry) -> bool + Copy {
    let min = config.min_size;
    let max = config.max_size;
    let skip_links = config.preserve.symlink_mode == SymlinkMode::Skip;
    move |entry| {
        entry_in_size_scope(entry, min, max) && entry_selected_by_symlink_mode(entry, skip_links)
    }
}

pub(super) fn native_source_selection(config: &SyncConfig) -> impl FnMut(&Entry) -> bool {
    let mut filter = SourceFilterSelection::new(config.filter_engine.clone());
    let selected = transfer_selection(config);
    move |entry| filter.includes(entry) && selected(entry)
}

/// Apply client-side protections before asking the held SOURCE about ignore rules.
/// Size and link selection must never narrow the deletion scope.
pub(super) fn deletion_selection(
    config: &SyncConfig,
    scan: ScanOptions,
) -> impl Fn(&Entry) -> bool {
    let filter = config.filter_engine.clone();
    let retain_numbered = config.backup == Some(sy::engine::backup::BackupMode::Numbered);
    let depth = selection_max_depth(config, scan);
    move |entry| {
        filter.should_include(entry.path.as_path(), entry.is_directory())
            && !(retain_numbered && entry_is_numbered_backup(entry))
            && entry_in_depth_scope(entry, depth)
            && entry_in_vcs_scope(entry, scan.include_git_dir)
    }
}

/// --links=skip: symlinks are excluded from transfer selection but remain
/// in the reconciliation stream, so their destination counterparts keep
/// delete protection (selection must never narrow deletion scope).
pub(crate) fn entry_selected_by_symlink_mode(entry: &Entry, skip_symlinks: bool) -> bool {
    !(skip_symlinks && entry.kind == sy::engine::domain::EntryKind::Symlink)
}

pub(super) fn native_deletion_selection(
    config: &SyncConfig,
    scan: ScanOptions,
    rooted: sy::rooted_fs::RootedFs,
) -> impl FnMut(&Entry) -> future::Ready<std::result::Result<bool, ControllerError>> {
    let eligible = deletion_selection(config, scan);
    // Preflight owns this FnMut and evaluates entries in reconciliation order.
    let mut ignores = sy::engine::ignore_scope::SourceIgnoreScope::with_rooted_authority(
        rooted,
        scan.respect_gitignore,
    );
    move |entry| future::ready(Ok(eligible(entry) && !ignores.protects(entry)))
}

pub(crate) fn entry_is_numbered_backup(entry: &Entry) -> bool {
    entry
        .path
        .as_path()
        .file_name()
        .is_some_and(sy::engine::backup::BackupMode::is_numbered_name)
}

pub(crate) fn entry_in_size_scope(
    entry: &Entry,
    min_size: Option<u64>,
    max_size: Option<u64>,
) -> bool {
    if entry.is_directory() {
        return true;
    }

    min_size.is_none_or(|min| entry.size >= min) && max_size.is_none_or(|max| entry.size <= max)
}

/// Map CLI compression flags onto the per-transfer policy.
#[cfg(feature = "ssh")]
pub(crate) fn compression_policy(config: &SyncConfig) -> Option<CompressionPolicy> {
    match config.compression_detection {
        CompressionDetection::Never => None,
        CompressionDetection::Auto | CompressionDetection::Extension => {
            Some(CompressionPolicy::Auto)
        }
        CompressionDetection::Always => Some(CompressionPolicy::Always),
    }
}

#[cfg(unix)]
pub(super) fn destination_mount_policy(
    config: &SyncConfig,
) -> sy::rooted_fs::DestinationMountPolicy {
    sy::rooted_fs::DestinationMountPolicy {
        assume_exclusive: config.assume_exclusive_destination,
        preserve_posix_metadata: config.preserve.permissions
            || config.preserve.xattrs
            || config.preserve.acls
            || config.preserve.flags,
        preserve_hardlinks: config.preserve.hardlinks,
    }
}

pub(crate) fn comparison_policy(config: &SyncConfig) -> ComparisonPolicy {
    let mode = if config.comparison.checksum {
        ComparisonMode::Checksum
    } else if config.comparison.ignore_times {
        ComparisonMode::Always
    } else if config.comparison.size_only {
        ComparisonMode::SizeOnly
    } else {
        ComparisonMode::Quick
    };
    ComparisonPolicy {
        mode,
        modify_window: config.comparison.modify_window,
        destination_mtime: Default::default(),
        ignore_existing: config.comparison.ignore_existing,
        existing_only: config.existing,
        update_only: config.comparison.update_only,
        // Linux POSIX ACLs include the native permission bits. Treat -A as
        // permission preservation (including special bits), rather than pair
        // a SOURCE ACL with an implicit OLD-mode constraint. macOS ACLs are
        // independent of mode; raw -X does not select this policy.
        preserve_permissions: config.preserve.permissions
            || (cfg!(target_os = "linux") && config.preserve.acls),
        preserve_times: config.preserve.times,
    }
}

pub(super) fn allows_tree_spelling(config: &SyncConfig) -> bool {
    !config.remove_source_files
        && !config.preserve.hardlinks
        && !config.preserve.xattrs
        && !config.preserve.acls
        && !config.preserve.flags
}

pub(super) fn plan_options(
    config: &SyncConfig,
    stop: PreflightStop,
    can_elide_unchanged: bool,
) -> PlanOptions {
    PlanOptions {
        comparison: comparison_policy(config),
        delete: delete_policy(&config.delete),
        retain_unchanged_leaves: !can_elide_unchanged
            || config.dry_run
            || config.remove_source_files
            || config.preserve.hardlinks
            || config.preserve.xattrs
            || config.preserve.acls
            || config.preserve.flags,
        stop,
    }
}

pub(crate) fn delete_policy(mode: &DeleteMode) -> Option<DeletePolicy> {
    match mode {
        DeleteMode::Disabled => None,
        DeleteMode::Enabled { limit, force } => Some(DeletePolicy {
            limit: *limit,
            force: *force,
        }),
    }
}

/// Render the completed plan without preparing or mutating either endpoint.
pub(crate) async fn report_preview(
    plan: SyncPlan,
    copied_root: Option<bool>,
    reporter: &sy::sync::output::SyncReporter,
    config: &SyncConfig,
) -> Result<SyncStats> {
    let root = plan.copied_root_preservation(copied_root);
    let preview = preview_sync(plan, |item| {
        emit_preview_item(
            item,
            reporter,
            config.diff_mode,
            config.quiet || config.json,
        );
    })
    .await
    .map_err(map_controller_error)?;
    reporter.copied_root_preservation(
        root.preserve_permissions,
        root.preserve_times,
        true,
        config.diff_mode,
    );
    preview_stats(preview)
}

/// Emit one dry-run preview item for `--diff` and `--itemize-changes`.
fn emit_preview_item(
    item: PreviewOp<'_>,
    reporter: &sy::sync::output::SyncReporter,
    diff_mode: bool,
    quiet_human: bool,
) {
    use sy::sync::output::{ItemizeKind, ItemizeOp};

    let itemize_kind = |kind: EntryKind| match kind {
        EntryKind::File => ItemizeKind::File,
        EntryKind::Directory => ItemizeKind::Directory,
        EntryKind::Symlink => ItemizeKind::Symlink,
    };

    match item {
        PreviewOp::Operation(operation) => {
            let (itemize, description, has_payload) = match operation {
                SyncOp::Create { .. } => (Some(ItemizeOp::Create), "create", true),
                SyncOp::Update { .. } => (Some(ItemizeOp::Update), "update", true),
                SyncOp::Replace { .. } => (Some(ItemizeOp::Update), "replace", false),
                SyncOp::Metadata { .. } => (Some(ItemizeOp::Update), "update metadata", false),
                SyncOp::Respell {
                    destination,
                    desired_path,
                    ..
                } => {
                    reporter.preview_respell(
                        destination.path.as_path(),
                        desired_path.as_path(),
                        diff_mode,
                    );
                    return;
                }
                SyncOp::Skip { .. } | SyncOp::Unchanged { .. } => (None, "skip", false),
            };
            let source = operation.source();
            let path = operation.path();
            if let Some(itemize) = itemize {
                reporter.operation(itemize, itemize_kind(source.kind), path.as_path());
            }
            if diff_mode && !quiet_human {
                if has_payload && source.kind == EntryKind::File {
                    println!(
                        "Would {description}: {path} ({})",
                        crate::resource::format_bytes(source.size)
                    );
                } else {
                    println!("Would {description}: {path}");
                }
            }
        }
        PreviewOp::RepairHardlink(path) => {
            reporter.operation(ItemizeOp::Update, ItemizeKind::File, path.as_path());
            if diff_mode && !quiet_human {
                println!("Would repair hardlink: {path}");
            }
        }
        PreviewOp::Delete(delete) => {
            reporter.operation(
                ItemizeOp::Delete,
                if delete.is_directory {
                    ItemizeKind::Directory
                } else {
                    ItemizeKind::File
                },
                delete.path.as_path(),
            );
            if diff_mode && !quiet_human {
                println!(
                    "Would delete: {}{}",
                    delete.path,
                    if delete.is_directory {
                        " (directory)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
}

pub(crate) fn preview_stats(preview: SyncPreview) -> Result<SyncStats> {
    Ok(SyncStats {
        files_scanned: preview.planned_operations,
        files_created: preview.files_created,
        files_updated: preview.files_updated,
        files_skipped: to_usize(preview.files_skipped, "preview skipped entries")?,
        files_deleted: to_usize(preview.delete_candidates, "preview deleted entries")?,
        bytes_would_add: preview.bytes_to_create,
        bytes_would_change: preview.bytes_to_update,
        dirs_created: preview.dirs_created,
        symlinks_created: preview.symlinks_created,
        ..SyncStats::default()
    })
}

pub(crate) fn summary_stats(summary: SyncSummary) -> Result<SyncStats> {
    Ok(SyncStats {
        files_scanned: summary.planned_operations,
        files_created: summary.files_created,
        files_updated: summary.files_updated,
        files_skipped: to_usize(summary.files_skipped, "skipped entries")?,
        files_deleted: to_usize(summary.deleted_entries, "deleted entries")?,
        bytes_transferred: summary.literal_bytes,
        files_delta_synced: to_usize(summary.delta_files, "delta files")?,
        delta_bytes_saved: summary.reused_bytes,
        dirs_created: summary.dirs_created,
        symlinks_created: summary.symlinks_created,
        ..SyncStats::default()
    })
}

pub(crate) fn to_usize(value: u64, counter: &'static str) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| SyncError::Config(format!("{counter} counter exceeds platform usize range")))
}

pub(crate) fn map_controller_error(error: ControllerError) -> SyncError {
    if let ControllerError::DeletePlan(DeletePlanError::ThresholdExceeded {
        eligible_destination_entries,
        delete_candidates,
        threshold,
    }) = &error
    {
        let percentage = if *eligible_destination_entries == 0 {
            0.0
        } else {
            (*delete_candidates as f64 * 100.0) / *eligible_destination_entries as f64
        };
        return SyncError::DeletionThresholdExceeded {
            percentage,
            threshold: *threshold,
        };
    }
    if let ControllerError::DeletePlan(DeletePlanError::CountExceeded {
        delete_candidates,
        limit,
    }) = &error
    {
        return SyncError::DeletionCountExceeded {
            delete_candidates: *delete_candidates,
            limit: *limit,
        };
    }
    if let ControllerError::Namespace(error) = &error {
        match error {
            NamespacePreflightError::Collision(collision) => {
                return SyncError::NamespaceCollision {
                    existing: collision.existing.as_path().to_path_buf(),
                    colliding: collision.colliding.as_path().to_path_buf(),
                };
            }
            NamespacePreflightError::Ambiguity(ambiguity) => {
                return SyncError::NamespaceAmbiguity {
                    existing: ambiguity.existing.as_path().to_path_buf(),
                    colliding: ambiguity.colliding.as_path().to_path_buf(),
                };
            }
            // Scratch I/O and corrupt records stay contextual I/O errors.
            _ => {}
        }
    }
    if let ControllerError::UnsupportedTypeTransition {
        path,
        source_kind,
        destination_kind,
    } = &error
    {
        return SyncError::UnsupportedTypeTransition {
            path: path.as_path().to_path_buf(),
            source_kind: format!("{source_kind:?}"),
            destination_kind: format!("{destination_kind:?}"),
        };
    }
    if let ControllerError::NonEmptyDirectoryReplacementRequiresDelete {
        path,
        discarded_entries,
    } = &error
    {
        return SyncError::NonEmptyDirectoryReplacementRequiresDelete {
            path: path.as_path().to_path_buf(),
            discarded_entries: *discarded_entries,
        };
    }
    if let ControllerError::CannotReplaceDirectoryWithProtectedDescendant { path, descendant } =
        &error
    {
        return SyncError::CannotReplaceDirectoryWithProtectedDescendant {
            path: path.as_path().to_path_buf(),
            descendant: descendant.as_path().to_path_buf(),
        };
    }
    map_io(error)
}

pub(crate) fn map_io(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> SyncError {
    SyncError::Io(std::io::Error::other(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use sy::engine::delete_plan::DeleteLimit;
    use sy::engine::domain::Timestamp;

    fn test_config() -> SyncConfig {
        let mut config = SyncConfig::test_default();
        config.max_concurrent = 2;
        config
    }

    fn sized_file_entry(value: &str, size: u64) -> Entry {
        let mut entry = Entry::file(
            RelativePath::new(PathBuf::from(value)).expect("valid path"),
            size,
            Timestamp::UNIX_EPOCH,
        );
        entry.unix_mode = Some(0o644);
        entry
    }

    fn file_entry(value: &str) -> Entry {
        sized_file_entry(value, 1)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observed_hash_keeps_original_source_root_despite_identical_aliases() {
        use futures::StreamExt;
        use sy::endpoint::source_root::SourceRoot;
        use sy::rooted_fs::RootedFsError;
        let parent = tempfile::tempdir().unwrap();
        let original = parent.path().join("source");
        let replacement = parent.path().join("replacement");
        let held = parent.path().join("held");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(original.join("file"), b"same inode and bytes").unwrap();
        std::fs::hard_link(original.join("file"), replacement.join("file")).unwrap();
        let source = SourceRoot::open(original.clone()).await.unwrap();
        let endpoint = source.endpoint();
        let entries: Vec<_> = source.entries(Default::default()).collect().await;
        let entry = entries.into_iter().next().unwrap().unwrap();
        std::fs::rename(&original, &held).unwrap();
        std::fs::rename(&replacement, &original).unwrap();
        for follow in [false, true] {
            let error = observed_hash(&endpoint, &entry, follow).await.unwrap_err();
            let SyncError::Io(error) = error else {
                panic!("unexpected hash failure: {error:?}")
            };
            let cause = error.get_ref().unwrap();
            assert!(
                matches!(
                    cause.downcast_ref::<RootedFsError>(),
                    Some(RootedFsError::RootChanged(_))
                ) || matches!(
                    cause.downcast_ref::<sy::endpoint::existing::ExistingDestinationError>(),
                    Some(sy::endpoint::existing::ExistingDestinationError::Rooted(
                        RootedFsError::RootChanged(_)
                    ))
                )
            );
        }
        for path in [original.join("file"), held.join("file")] {
            assert_eq!(std::fs::read(&path).unwrap(), b"same inode and bytes");
            assert_eq!(
                crate::endpoint::source_identity::metadata_identity(
                    &std::fs::metadata(path).unwrap(),
                    EntryKind::File
                ),
                entry.identity
            );
        }
    }

    #[test]
    fn supported_policy_maps_to_comparison_policy() {
        let mut config = test_config();
        config.comparison.size_only = true;
        config.comparison.update_only = true;
        config.preserve.permissions = true;
        config.preserve.times = true;

        let policy = comparison_policy(&config);
        assert_eq!(policy.mode, ComparisonMode::SizeOnly);
        assert!(policy.update_only);
        assert!(policy.preserve_permissions);
        assert!(policy.preserve_times);
    }

    #[test]
    fn acl_preservation_selects_permissions_only_for_posix_acl_platforms() {
        let mut config = test_config();
        config.preserve.acls = true;
        assert_eq!(
            comparison_policy(&config).preserve_permissions,
            cfg!(target_os = "linux")
        );
        config.preserve.acls = false;
        config.preserve.xattrs = true;
        assert!(!comparison_policy(&config).preserve_permissions);
        config.preserve.permissions = true;
        assert!(comparison_policy(&config).preserve_permissions);
    }

    #[test]
    fn absolute_delete_limit_maps_to_policy() {
        let mut config = test_config();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Count(1),
            force: false,
        };
        assert_eq!(
            delete_policy(&config.delete),
            Some(DeletePolicy {
                limit: DeleteLimit::Count(1),
                force: false,
            })
        );
    }

    #[test]
    fn dirs_selection_uses_shallow_source_and_complete_destination_scan() {
        let mut config = test_config();
        config.dirs = true;
        let scan_options = ScanOptions {
            dirs_only: true,
            ..ScanOptions::default()
        };

        assert_eq!(
            source_scan_request(&config, scan_options).max_depth,
            Some(1)
        );
        assert_eq!(destination_scan_request(&config).max_depth, None);
    }

    #[test]
    fn exclude_vcs_selection_maps_to_policy() {
        assert!(!entry_in_vcs_scope(&file_entry(".git/config"), false));
        assert!(entry_in_vcs_scope(&file_entry("src/.gitkeep"), false));
    }

    #[test]
    fn size_selection_maps_to_policy() {
        let mut config = test_config();
        config.min_size = Some(3);
        config.max_size = Some(10);

        assert!(!entry_in_size_scope(
            &sized_file_entry("small", 2),
            config.min_size,
            config.max_size
        ));
        assert!(entry_in_size_scope(
            &sized_file_entry("kept", 5),
            config.min_size,
            config.max_size
        ));
        assert!(!entry_in_size_scope(
            &sized_file_entry("large", 11),
            config.min_size,
            config.max_size
        ));
    }

    #[test]
    fn checksum_comparison_maps_to_policy() {
        let mut config = test_config();
        config.comparison.checksum = true;

        assert_eq!(comparison_policy(&config).mode, ComparisonMode::Checksum);
    }

    #[test]
    fn existing_only_selection_maps_to_policy() {
        let mut config = test_config();
        config.existing = true;

        assert!(comparison_policy(&config).existing_only);
    }
}
