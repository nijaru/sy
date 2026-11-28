//! Local execution: local source root -> local destination root.
//!
//! Uses the shared controller pipeline — shared preflight (one reconcile pass,
//! single-pass `DeleteTracker`), bounded concurrent execution, reverse-order
//! deletes, journal-owned finalize — with `SyncExecutor` on both sides.
//! Native fast paths (clonefile, reflink+patch, sparse copy) live in the
//! transfer layer.

use super::policy::*;
use crate::cli::SymlinkMode;
use crate::error::{Result, SyncError};
use crate::sync::scanner::ScanOptions;
use crate::sync::{SyncConfig, SyncStats};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Instant;
use sy::engine::controller::{
    preflight_with_options, preview_sync, ControllerError, PlanOptions, SyncController, SyncSummary,
};
use sy::engine::domain::{Entry, SyncScope};
use sy::engine::executor::SyncExecutor;
use sy::engine::reconcile::OrderedReconciler;
use sy::engine::scheduler::{ResourceBudget, Scheduler};

#[cfg(test)]
async fn run(
    source_root: &Path,
    destination_root: &Path,
    config: &SyncConfig,
    scan_options: ScanOptions,
    scope: SyncScope,
) -> Result<SyncStats> {
    let source_authority = sy::endpoint::source_root::SourceRoot::open(source_root.to_path_buf())
        .await
        .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
    run_acquired(
        source_authority,
        destination_root,
        config,
        scan_options,
        scope,
    )
    .await
}

pub(super) async fn run_acquired(
    source_authority: sy::endpoint::source_root::SourceRoot,
    destination_root: &Path,
    config: &SyncConfig,
    scan_options: ScanOptions,
    scope: SyncScope,
) -> Result<SyncStats> {
    source_authority
        .validate()
        .await
        .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
    // Capture either the root or its original held ancestor before scanning.
    // Tree and selected work both defer missing parents until a completed
    // preflight selects a Create; absence never permits a fresh pathname open.
    let binding = sy::rooted_fs::operand::BoundDestination::open(
        destination_root.to_path_buf(),
        sy::rooted_fs::operand::SourceShape::Directory { basename: None },
    )
    .await
    .map_err(sy::endpoint::local::map_rooted_fs_error)?;
    let destination_endpoint =
        sy::endpoint::local::LocalEndpoint::new(destination_root.to_path_buf());
    let (destination_endpoint, pending) = match binding.root {
        sy::rooted_fs::operand::DestinationRoot::Present(rooted) => {
            (destination_endpoint.with_rooted_authority(rooted), None)
        }
        pending @ sy::rooted_fs::operand::DestinationRoot::Pending(_) => {
            (destination_endpoint, Some(pending))
        }
    };
    run_with_authorities(
        source_authority,
        destination_endpoint,
        pending,
        config,
        scan_options,
        scope,
    )
    .await
}

/// Discovery, comparison and execution all consume the initially acquired
/// destination. An uninitialized endpoint records initial absence, not permission
/// to reopen an existing observation; only completed preflight may admit
/// later creation.
async fn run_with_authorities(
    source_authority: sy::endpoint::source_root::SourceRoot,
    destination_endpoint: sy::endpoint::local::LocalEndpoint,
    pending: Option<sy::rooted_fs::operand::DestinationRoot>,
    config: &SyncConfig,
    scan_options: ScanOptions,
    scope: SyncScope,
) -> Result<SyncStats> {
    use sy::endpoint::Endpoint;
    let destination_endpoint = match pending {
        Some(authority) => destination_endpoint.with_destination_authority(authority),
        None => destination_endpoint,
    };
    #[cfg(unix)]
    let (destination_endpoint, source_authority, direct_tree) = if scope == SyncScope::Tree
        && config.backup.is_none()
        && !config.delete.is_enabled()
        && !config.remove_source_files
        && !config.preserve.hardlinks
        && config.preserve.symlink_mode != SymlinkMode::Follow
    {
        let authority = destination_endpoint
            .destination_authority()
            .await
            .map_err(map_io)?;
        match authority
            .qualify_local_tree_copy(&source_authority)
            .await
            .map_err(map_io)?
        {
            Some((qualified, source)) => (
                destination_endpoint.with_destination_authority(qualified),
                source,
                true,
            ),
            None => (destination_endpoint, source_authority, false),
        }
    } else {
        (destination_endpoint, source_authority, false)
    };
    let selected_destination = match &scope {
        SyncScope::SelectedLeaf { destination, .. } => Some(destination.clone()),
        SyncScope::Tree => None,
    };
    let source_root = source_authority.path();
    // The retained FD owns native destination authority. This operator address
    // must still name that root at local execution/completion boundaries.
    let destination_root_owned = destination_endpoint.root().to_path_buf();
    let destination_root = destination_root_owned.as_path();
    let reporter = sync_reporter(config);
    let scan_started = Instant::now();
    reporter.start(source_root, destination_root);

    // Complete fallible discovery before either scan producer is admitted.
    // Query only the stored observation, never retry the root pathname here.
    let (destination_endpoint, namespace) =
        destination_endpoint.with_namespace_qualification().await?;
    let destination_authority = destination_endpoint.acquired_rooted_fs();
    let backup_directory = backup_dir(config, destination_root);
    let backup_namespace = if config.backup.is_some() {
        Some(
            sy::engine::backup::BackupPolicy::capture_local(
                destination_root,
                backup_directory.as_deref(),
                config.suffix.clone(),
            )
            .await
            .map_err(map_io)?,
        )
    } else {
        None
    };
    let mut preflight = sy::engine::namespace::NamespacePreflight::new(namespace.as_ref());
    if let Some((policy, root)) = &backup_namespace {
        preflight = preflight.with_backup(sy::engine::namespace::BackupNamespace {
            policy,
            qualification: namespace.as_ref(),
            external: root.as_ref(),
            potential_hardlinks: config.preserve.hardlinks,
        });
    }

    // Both scans are local. The source walk honors the ignore rules where
    // the files live; the destination scan stays COMPLETE (gitignore never
    // narrows what reconciliation sees) — the same boundary as every other
    // direction.
    let (source, destination) = match &scope {
        SyncScope::Tree => (
            source_authority.entries(source_scan_request(config, scan_options)),
            destination_authority.as_ref().map_or_else(
                || sy::engine::reconcile::EntryStream::new(futures::stream::empty()),
                |rooted| rooted.entry_stream(destination_scan_request(config)),
            ),
        ),
        SyncScope::SelectedLeaf {
            source,
            destination,
        } => (
            source_authority.selected_entries(
                source.clone(),
                source_scan_request(config, scan_options),
                false,
            ),
            destination_authority.as_ref().map_or_else(
                || sy::engine::reconcile::EntryStream::new(futures::stream::empty()),
                |rooted| {
                    rooted.selected_entry_stream(
                        destination.clone(),
                        destination_scan_request(config),
                    )
                },
            ),
        ),
    };
    let source = filtered_source_stream(source, config.filter_engine.clone());
    let tree_scope = scope == SyncScope::Tree;

    let min_size = config.min_size;
    let max_size = config.max_size;
    let skip_symlinks = config.preserve.symlink_mode == SymlinkMode::Skip;
    let delete_filter = config.filter_engine.clone();
    let max_depth = selection_max_depth(config, scan_options);
    let include_git_dir = scan_options.include_git_dir;
    // Source-derived ignore scope: destination-only paths the source rules
    // would ignore are protected from deletion (see `engine::ignore_scope`).
    let ignore_scope = std::sync::Arc::new(std::sync::Mutex::new(
        sy::engine::ignore_scope::SourceIgnoreScope::with_rooted_authority(
            source_authority.rooted(),
            scan_options.respect_gitignore,
        ),
    ));

    #[cfg(not(unix))]
    let direct_tree = false;
    let mut plan = {
        let source_authority = source_authority.clone();
        let destination_endpoint = destination_endpoint.clone();
        preflight_with_options(
            OrderedReconciler::with_scope(source, destination, scope.clone())
                .with_local_metadata_streaming(direct_tree)
                .with_progress(reporter.planning_observer()),
            PlanOptions {
                comparison: comparison_policy(config),
                delete: delete_policy(&config.delete),
                retain_unchanged_leaves: !direct_tree
                    || config.dry_run
                    || config.preserve.xattrs
                    || config.preserve.acls
                    || config.preserve.flags,
            },
            preflight,
            move |entry| {
                entry_in_size_scope(entry, min_size, max_size)
                    && entry_selected_by_symlink_mode(entry, skip_symlinks)
            },
            move |entry| {
                futures::future::ready(Ok(tree_scope
                    && delete_filter.should_include(entry.path.as_path(), entry.is_directory())
                    && entry_in_depth_scope(entry, max_depth)
                    && entry_in_vcs_scope(entry, include_git_dir)
                    && entry_not_source_ignored(&ignore_scope, entry)))
            },
            move |source: Entry, destination: Entry| {
                let source_authority = source_authority.clone();
                let destination_endpoint = destination_endpoint.clone();
                async move {
                    let source_endpoint = source_authority.endpoint();
                    let source_hash = observed_hash(
                        &source_endpoint,
                        &source,
                        config.preserve.symlink_mode == SymlinkMode::Follow,
                    )
                    .await
                    .map_err(|error| ControllerError::backend("content comparison", error))?;
                    let destination_hash =
                        observed_hash(&destination_endpoint, &destination, false)
                            .await
                            .map_err(|error| {
                                ControllerError::backend("content comparison", error)
                            })?;
                    Ok(source_hash == destination_hash)
                }
            },
        )
        .await
        .map_err(map_controller_error)?
    };

    source_authority
        .validate()
        .await
        .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
    if let Some(rooted) = destination_authority.cloned() {
        tokio::task::spawn_blocking(move || rooted.verify_root_path_blocking())
            .await
            .map_err(map_io)?
            .map_err(map_io)?;
    }
    if config.remove_source_files {
        plan.validate_source_removal_support(&source_authority)
            .await
            .map_err(map_controller_error)?;
    }
    if config.preserve.hardlinks {
        plan.seal_hardlink_membership()
            .await
            .map_err(map_controller_error)?;
    }

    if config.dry_run {
        let diff_mode = config.diff_mode;
        let preview = preview_sync(plan, |item| {
            if diff_mode {
                emit_diff_line(item);
            }
        })
        .await
        .map_err(map_controller_error)?;
        let stats = preview_stats(preview)?;
        finish_report(
            &reporter,
            &stats,
            scan_started.elapsed(),
            std::time::Duration::ZERO,
        );
        return Ok(stats);
    }

    let max_in_flight = NonZeroUsize::new(config.max_concurrent).ok_or_else(|| {
        SyncError::Config("parallel transfer count must be greater than zero".to_string())
    })?;
    let active_files = u32::try_from(config.max_concurrent).map_err(|_| {
        SyncError::Config("parallel transfer count exceeds v3 scheduler range".to_string())
    })?;
    let scheduler = Scheduler::new(ResourceBudget {
        active_files,
        ..ResourceBudget::default()
    })
    .map_err(map_io)?;
    let rate_limiter = config.bwlimit.map(|limit| {
        std::sync::Arc::new(std::sync::Mutex::new(
            sy::sync::ratelimit::RateLimiter::new(limit),
        ))
    });
    #[cfg(unix)]
    let source_effects = if direct_tree {
        None
    } else {
        Some(
            sy::rooted_fs::local_source_effects::LocalSourceEffects::seal(&source_authority)
                .await
                .map_err(map_io)?,
        )
    };
    #[cfg(unix)]
    let destination_endpoint = match &source_effects {
        Some(effects) => {
            destination_endpoint
                .with_local_source_effects(effects.clone())
                .await?
        }
        None => destination_endpoint,
    };

    #[cfg(unix)]
    let effect_destination = if source_effects.is_some() {
        Some(
            destination_endpoint
                .destination_authority()
                .await
                .map_err(map_io)?
                .clone(),
        )
    } else {
        None
    };
    let executor = SyncExecutor::new(
        sy::endpoint::execution::EndpointPair::Local {
            source: source_authority,
            destination: sy::endpoint::execution::NativeDestination::new(
                destination_endpoint,
                selected_destination,
            ),
        },
        scheduler,
    )
    .with_backup(
        config
            .backup
            .is_some()
            .then(|| {
                sy::engine::backup::FileBackup::local(
                    destination_root,
                    backup_dir(config, destination_root).as_deref(),
                    config.suffix.clone(),
                    backup_namespace.as_ref().and_then(|(_, root)| root.clone()),
                )
            })
            .transpose()
            .map_err(map_io)?,
    )
    .with_follow_symlinks(config.preserve.symlink_mode == SymlinkMode::Follow)
    .map_err(map_io)?
    .with_rate_limiter(rate_limiter)
    .with_remove_source_files(config.remove_source_files)
    .map_err(map_io)?
    .with_verify_on_write(config.verify_on_write)
    .with_hardlinks(config.preserve.hardlinks)
    .with_xattrs(config.preserve.xattrs)
    .with_acls(config.preserve.acls)
    .with_bsd_flags(config.preserve.flags)
    .with_reporter(Some(reporter.clone()));

    #[cfg(unix)]
    if let (Some(source_effects), Some(effect_destination)) = (source_effects, effect_destination) {
        use sy::engine::controller::SyncPlanExecutor;
        plan.validate_local_source_effects(
            &source_effects,
            &effect_destination,
            backup_namespace.as_ref(),
            config.preserve.xattrs || config.preserve.acls || config.preserve.flags,
            |operation, policy| {
                executor
                    .lower(operation, policy)
                    .map(|work| work.is_some())
                    .map_err(|error| ControllerError::backend("LOCAL effect lowering", error))
            },
        )
        .await
        .map_err(map_controller_error)?;
    }

    let scan_elapsed = scan_started.elapsed();
    let transfer_started = Instant::now();
    let controller = SyncController::new(executor, max_in_flight);
    let summary: SyncSummary = controller
        .execute_until(plan, tokio::signal::ctrl_c())
        .await
        .map_err(map_controller_error)?;
    let mut stats = summary_stats(summary)?;
    // --verify's staged verification is fail-fast on this path: a successful
    // run verified every transferred file.
    if config.verify_on_write {
        stats.files_verified = usize::try_from(summary.files_transferred).map_err(|_| {
            SyncError::Config("v3 verified counter exceeds platform usize".to_string())
        })?;
    }
    stats.duration = scan_elapsed + transfer_started.elapsed();
    finish_report(&reporter, &stats, scan_elapsed, transfer_started.elapsed());
    Ok(stats)
}

/// Positive, role-sensitive allowlist at the returned LOCAL drain boundary.
/// In particular, never recurse through OwnedDrain/PreflightDrain, committed
/// finalization, removal errors or arbitrary Error::source chains.
pub(super) fn is_drained_source_race(error: &SyncError) -> bool {
    use sy::rooted_fs::RootedFsError;
    fn rooted(error: &RootedFsError) -> bool {
        matches!(
            error,
            RootedFsError::SourceBindingChanged(_) | RootedFsError::SourceRaceCutoff
        )
    }
    let SyncError::Io(io) = error else {
        return false;
    };
    let Some(cause) = io.get_ref() else {
        return false;
    };
    if let Some(error) = cause.downcast_ref::<RootedFsError>() {
        return rooted(error);
    }
    let Some(error) = cause.downcast_ref::<ControllerError>() else {
        return false;
    };
    controller_source_race(error)
}

fn controller_source_race(error: &ControllerError) -> bool {
    // A completed sibling does not change the cause of failure. Drain errors,
    // committed failures and arbitrary source chains remain opaque and fatal.
    match error {
        ControllerError::JoinedOperations { operation, sibling } => {
            return controller_source_race(operation) && controller_source_race(sibling);
        }
        ControllerError::CompletedDuringDrain { operation, .. } => {
            return controller_source_race(operation);
        }
        _ => {}
    }
    use sy::engine::executor::ExecutionError;
    use sy::engine::reconcile::{EngineError, Side};
    use sy::rooted_fs::RootedFsError;
    let rooted = |error: &RootedFsError| {
        matches!(
            error,
            RootedFsError::SourceBindingChanged(_) | RootedFsError::SourceRaceCutoff
        )
    };
    match error {
        ControllerError::Reconcile(EngineError::Endpoint {
            side: Side::Source,
            source,
        }) => source.downcast_ref::<RootedFsError>().is_some_and(rooted),
        ControllerError::Backend {
            phase: "execution" | "hardlink group",
            source,
        } => match source.downcast_ref::<ExecutionError>() {
            Some(ExecutionError::Endpoint(SyncError::SourceChanged { .. })) => true,
            Some(ExecutionError::File(error)) => error.is_source_change(),
            Some(ExecutionError::GroupOperation(error)) => error.is_source_change(),
            Some(ExecutionError::Metadata(error)) => error.is_source_change(),
            Some(ExecutionError::Link(error)) => error.is_source_change(),
            Some(ExecutionError::Directory(error)) => error.is_source_change(),
            Some(ExecutionError::Delete(error)) => error.is_source_change(),
            Some(ExecutionError::Rooted(error)) => rooted(error),
            Some(ExecutionError::Endpoint(SyncError::Io(io))) => io
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<RootedFsError>())
                .is_some_and(rooted),
            _ => false,
        },
        ControllerError::Backend {
            phase:
                "LOCAL SOURCE effects"
                | "LOCAL SOURCE preflight"
                | "LOCAL SOURCE delete effects"
                | "LOCAL SOURCE directory effects"
                | "LOCAL SOURCE backup effects",
            source,
        } => source.downcast_ref::<RootedFsError>().is_some_and(rooted),
        _ => false,
    }
}

/// --backup-dir is local: absolute honored as-is (the local engine's rule);
/// relative anchored to the destination root.
pub(super) fn backup_dir(config: &SyncConfig, destination_root: &Path) -> Option<PathBuf> {
    let dir = config.backup_dir.as_ref()?;
    if dir.is_absolute() {
        Some(dir.clone())
    } else {
        Some(destination_root.join(dir))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn source_retry_allowlist_accepts_only_pure_joined_races_and_source_roles() {
        use sy::engine::executor::ExecutionError;
        use sy::engine::reconcile::{EngineError, Side};
        use sy::rooted_fs::RootedFsError;
        let race = || {
            ControllerError::backend(
                "execution",
                ExecutionError::Endpoint(SyncError::SourceChanged {
                    path: "file".into(),
                }),
            )
        };
        assert!(is_drained_source_race(&map_controller_error(race())));
        let failed_cleanup = SyncError::OperationAndCleanup {
            operation: Box::new(map_controller_error(race())),
            cleanup: std::io::Error::other("SSH drain failure").into(),
        };
        assert!(!is_drained_source_race(&failed_cleanup));
        let rendered = failed_cleanup.to_string();
        assert!(
            rendered.contains("Source changed during transfer"),
            "{rendered}"
        );
        assert!(rendered.contains("SSH drain failure"), "{rendered}");
        let scan = |side| {
            ControllerError::Reconcile(EngineError::Endpoint {
                side,
                source: Box::new(RootedFsError::SourceBindingChanged("file".into())),
            })
        };
        assert!(is_drained_source_race(&map_controller_error(scan(
            Side::Source
        ))));
        for error in [
            RootedFsError::SourceBindingChanged("file".into()),
            RootedFsError::SourceRaceCutoff,
        ] {
            assert!(is_drained_source_race(&map_controller_error(
                ControllerError::backend("LOCAL SOURCE preflight", error)
            )));
        }
        for error in [
            RootedFsError::SourceBindingChanged("file".into()),
            RootedFsError::SourceRaceCutoff,
        ] {
            assert!(is_drained_source_race(&map_controller_error(
                ControllerError::backend(
                    "execution",
                    ExecutionError::Delete(sy::engine::delete::DeleteError::Destination(
                        sy::endpoint::destination::DestinationError::Rooted(error)
                    ))
                )
            )));
        }
        let cutoff = || {
            ControllerError::backend(
                "execution",
                ExecutionError::Rooted(RootedFsError::SourceRaceCutoff),
            )
        };
        for (operation, sibling) in [(race(), cutoff()), (cutoff(), race())] {
            assert!(is_drained_source_race(&map_controller_error(
                ControllerError::JoinedOperations {
                    operation: Box::new(operation),
                    sibling: Box::new(sibling),
                }
            )));
        }
        let fatal = [
            scan(Side::Destination),
            ControllerError::backend(
                "execution",
                ExecutionError::RetirementAfterCompletion {
                    confirmed: sy::engine::work::WorkResult::Metadata,
                    source: Box::new(ExecutionError::Rooted(RootedFsError::SourceRaceCutoff)),
                },
            ),
            ControllerError::backend(
                "hardlink group",
                ExecutionError::GroupRetirement(Box::new(ExecutionError::Rooted(
                    RootedFsError::SourceBindingChanged("file".into()),
                ))),
            ),
            ControllerError::backend(
                "LOCAL SOURCE preflight",
                RootedFsError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "scratch authentication",
                )),
            ),
            ControllerError::backend(
                "LOCAL SOURCE preflight",
                RootedFsError::SourceCatalogueTerminal,
            ),
            ControllerError::backend(
                "LOCAL SOURCE preflight",
                RootedFsError::Worker("native worker".into()),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Rooted(RootedFsError::SourceCatalogueTerminal),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Delete(sy::engine::delete::DeleteError::Destination(
                    sy::endpoint::destination::DestinationError::Rooted(
                        RootedFsError::RootChanged("root".into()),
                    ),
                )),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Delete(sy::engine::delete::DeleteError::Destination(
                    sy::endpoint::destination::DestinationError::Local(
                        SyncError::StagingAbortFailed {
                            operation: "source race".into(),
                            abort: "native abort".into(),
                        },
                    ),
                )),
            ),
            ControllerError::Cancelled { removed_sources: 0 },
            ControllerError::OwnedDrain {
                operation: Box::new(race()),
                source: Box::new(std::io::Error::other("native drain")),
            },
            ControllerError::PreflightDrain {
                operation: Box::new(race()),
                drain: EngineError::Invariant("failed join"),
            },
            ControllerError::backend(
                "source-removal drain",
                ExecutionError::Endpoint(SyncError::SourceChanged {
                    path: "file".into(),
                }),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Endpoint(SyncError::StagingAbortFailed {
                    operation: "source race".into(),
                    abort: "native abort".into(),
                }),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Endpoint(SyncError::CommittedFinalizationFailed {
                    path: "file".into(),
                    reason: "source race".into(),
                }),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Rooted(RootedFsError::RootChanged("root".into())),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Rooted(RootedFsError::Io(
                    std::io::ErrorKind::PermissionDenied.into(),
                )),
            ),
            ControllerError::backend(
                "execution",
                ExecutionError::Existing(
                    sy::endpoint::existing::ExistingDestinationError::ObservationChanged(
                        sy::engine::domain::RelativePath::new("file").unwrap(),
                    ),
                ),
            ),
            ControllerError::Worker("native panic".into()),
        ];
        for error in fatal {
            assert!(!controller_source_race(&error), "{error:?}");
            // A genuine failed effect/drain must veto a race in either order.
            let joined = ControllerError::JoinedOperations {
                operation: Box::new(race()),
                sibling: Box::new(error),
            };
            assert!(!controller_source_race(&joined), "{joined:?}");
            let ControllerError::JoinedOperations { operation, sibling } = joined else {
                unreachable!()
            };
            let reversed = ControllerError::JoinedOperations {
                operation: sibling,
                sibling: operation,
            };
            assert!(!controller_source_race(&reversed), "{reversed:?}");
            let joined = ControllerError::JoinedOperations {
                operation: Box::new(reversed),
                sibling: Box::new(cutoff()),
            };
            assert!(!is_drained_source_race(&map_controller_error(joined)));
        }
    }

    #[tokio::test]
    async fn mode000_preflight_plans_skip_replace_and_scoped_delete_without_payload_reads() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no pointer arguments or side effects.
        assert_ne!(
            unsafe { libc::geteuid() },
            0,
            "native mode000 proof requires an unprivileged UID"
        );
        for tree in [true, false] {
            for skip in [true, false] {
                let source = tempfile::tempdir().unwrap();
                let destination = tempfile::tempdir().unwrap();
                let source_file = source.path().join("file");
                let destination_file = destination.path().join("file");
                let stale = destination.path().join("stale");
                std::fs::write(&source_file, b"replacement payload").unwrap();
                std::fs::write(&destination_file, b"old").unwrap();
                std::fs::write(&stale, b"stale").unwrap();
                for path in [&destination_file, &stale] {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o0)).unwrap();
                    assert_eq!(
                        std::fs::File::open(path).unwrap_err().kind(),
                        std::io::ErrorKind::PermissionDenied,
                        "fixture must deny payload reads"
                    );
                }
                if skip {
                    std::fs::set_permissions(&source_file, std::fs::Permissions::from_mode(0o0))
                        .unwrap();
                }
                let source_before = crate::endpoint::local_identity::identity_for_metadata(
                    &std::fs::metadata(&source_file).unwrap(),
                );
                let before = crate::endpoint::local_identity::identity_for_metadata(
                    &std::fs::metadata(&destination_file).unwrap(),
                );
                let mut config = SyncConfig::test_default();
                // Replacement deliberately requests the readable source mode;
                // without -p, Update retains the old destination's mode 000.
                config.preserve.permissions = true;
                config.comparison.ignore_existing = skip;
                config.dry_run = true;
                config.delete = crate::sync::DeleteMode::Enabled {
                    limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
                    force: true,
                };
                let scope = if tree {
                    SyncScope::Tree
                } else {
                    SyncScope::SelectedLeaf {
                        source: sy::engine::domain::RelativePath::new("file").unwrap(),
                        destination: sy::engine::domain::RelativePath::new("file").unwrap(),
                    }
                };
                let stats = run(
                    source.path(),
                    destination.path(),
                    &config,
                    ScanOptions::default(),
                    scope.clone(),
                )
                .await
                .unwrap_or_else(|error| panic!("tree={tree} skip={skip}: {error:?}"));
                assert_eq!(stats.files_updated, u64::from(!skip));
                assert_eq!(
                    stats.files_deleted,
                    usize::from(tree),
                    "selected deletion must not expand to siblings"
                );
                assert_eq!(
                    crate::endpoint::local_identity::identity_for_metadata(
                        &std::fs::metadata(&destination_file).unwrap()
                    ),
                    before
                );
                assert!(stale.exists(), "preflight must not mutate the namespace");
                config.dry_run = false;
                let actual = run(
                    source.path(),
                    destination.path(),
                    &config,
                    ScanOptions::default(),
                    scope,
                )
                .await
                .unwrap();
                assert_eq!(actual.files_updated, u64::from(!skip));
                if skip {
                    assert_eq!(
                        crate::endpoint::local_identity::identity_for_metadata(
                            &std::fs::metadata(&destination_file).unwrap()
                        ),
                        before
                    );
                } else {
                    assert_eq!(
                        std::fs::read(&destination_file).unwrap(),
                        b"replacement payload"
                    );
                }
                assert_eq!(stale.exists(), !tree);
                assert_eq!(
                    crate::endpoint::local_identity::identity_for_metadata(
                        &std::fs::metadata(&source_file).unwrap()
                    ),
                    source_before,
                    "source metadata and lineage must remain read-only"
                );
                if !skip {
                    assert_eq!(std::fs::read(&source_file).unwrap(), b"replacement payload");
                }
            }
        }
    }

    #[tokio::test]
    async fn destination_root_authority_rejects_identical_leaf_alias_swap() {
        use futures::TryStreamExt;
        use sy::endpoint::existing::{fingerprint, FingerprintOptions};
        use sy::endpoint::local::LocalEndpoint;
        use sy::endpoint::source_root::SourceRoot;

        for scope in [
            SyncScope::Tree,
            SyncScope::SelectedLeaf {
                source: sy::engine::domain::RelativePath::new("file").unwrap(),
                destination: sy::engine::domain::RelativePath::new("file").unwrap(),
            },
        ] {
            let parent = tempfile::tempdir().unwrap();
            let source_path = parent.path().join("source");
            let original = parent.path().join("destination");
            let foreign = parent.path().join("foreign");
            let held = parent.path().join("held");
            for root in [&source_path, &original, &foreign] {
                std::fs::create_dir(root).unwrap();
            }
            std::fs::write(source_path.join("file"), b"new").unwrap();
            std::fs::hard_link(source_path.join("file"), source_path.join("retained")).unwrap();
            std::fs::write(original.join("file"), b"old").unwrap();
            std::fs::write(original.join("retained"), b"new").unwrap();
            // Establish all leaf aliases BEFORE observations: ctime/nlink remain
            // identical across the root swap, defeating a path-reopening executor.
            for name in ["file", "retained"] {
                std::fs::hard_link(original.join(name), foreign.join(name)).unwrap();
            }
            std::fs::write(foreign.join("sibling"), b"foreign sibling").unwrap();
            let source = SourceRoot::open(source_path.clone()).await.unwrap();
            let destination = LocalEndpoint::new(original.clone());
            let rooted = destination.rooted_fs(false).await.unwrap();
            let mut config = SyncConfig::test_default();
            config.comparison.checksum = true;
            config.preserve.hardlinks = true;
            config.remove_source_files = true;
            let entries = rooted
                .entry_stream(destination_scan_request(&config))
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let before = fingerprint(
                rooted.as_ref().clone(),
                entries[0].clone(),
                FingerprintOptions::default(),
            )
            .await
            .unwrap();
            std::fs::rename(&original, &held).unwrap();
            std::fs::rename(&foreign, &original).unwrap();
            let after = fingerprint(
                rooted.as_ref().clone(),
                entries[0].clone(),
                FingerprintOptions::default(),
            )
            .await
            .unwrap();
            assert_eq!(
                before, after,
                "hash and namespace binding must use the original root"
            );
            assert!(observed_hash(&destination, &entries[0], false)
                .await
                .is_err());

            // Exercise the production discovery/scan/checksum/hardlink-preflight/
            // execution path with the run's originally acquired authorities.
            assert!(run_with_authorities(
                source,
                destination,
                None,
                &config,
                ScanOptions::default(),
                scope
            )
            .await
            .is_err());
            assert_eq!(std::fs::read(held.join("file")).unwrap(), b"old");
            assert_eq!(std::fs::read(original.join("file")).unwrap(), b"old");
            assert_eq!(std::fs::read(held.join("retained")).unwrap(), b"new");
            assert_eq!(std::fs::read(original.join("retained")).unwrap(), b"new");
            assert_eq!(std::fs::read_dir(&original).unwrap().count(), 3);
            assert_eq!(std::fs::read_dir(&held).unwrap().count(), 2);
            for name in ["file", "retained"] {
                assert_eq!(std::fs::read(source_path.join(name)).unwrap(), b"new");
            }
        }
    }

    #[tokio::test]
    async fn pending_local_acquisition_never_adopts_a_foreign_root_or_ancestor() {
        use sy::rooted_fs::operand::{BoundDestination, SourceShape};
        for swap_ancestor in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let source_path = fixture.path().join("source");
            let ancestor = fixture.path().join("ancestor");
            let held = fixture.path().join("held");
            let destination = ancestor.join("missing/parents");
            std::fs::create_dir(&source_path).unwrap();
            std::fs::create_dir(&ancestor).unwrap();
            std::fs::write(source_path.join("file"), b"SOURCE").unwrap();
            let source = sy::endpoint::source_root::SourceRoot::open(source_path)
                .await
                .unwrap();
            let binding = BoundDestination::open(
                destination.clone(),
                SourceShape::Directory { basename: None },
            )
            .await
            .unwrap();
            if swap_ancestor {
                std::fs::rename(&ancestor, &held).unwrap();
                std::fs::create_dir(&ancestor).unwrap();
            } else {
                std::fs::create_dir_all(&destination).unwrap();
                std::fs::write(destination.join("foreign"), b"KEEP").unwrap();
            }
            let result = run_with_authorities(
                source,
                sy::endpoint::local::LocalEndpoint::new(destination.clone()),
                Some(binding.root),
                &SyncConfig::test_default(),
                ScanOptions::default(),
                SyncScope::Tree,
            )
            .await;
            assert!(result.is_err());
            if swap_ancestor {
                assert!(!ancestor.join("missing").exists());
                assert!(!held.join("missing").exists());
            } else {
                assert_eq!(std::fs::read(destination.join("foreign")).unwrap(), b"KEEP");
                assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn destination_discovery_refuses_wrong_types_and_preserves_preview_absence() {
        let parent = tempfile::tempdir().unwrap();
        let source = parent.path().join("source");
        let destination = parent.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), b"source bytes").unwrap();
        std::fs::write(&destination, b"not a directory").unwrap();
        let mut config = SyncConfig::test_default();
        config.remove_source_files = true;
        for dry_run in [false, true] {
            config.dry_run = dry_run;
            let error = run(
                &source,
                &destination,
                &config,
                ScanOptions::default(),
                SyncScope::Tree,
            )
            .await
            .unwrap_err();
            assert!(matches!(error, SyncError::Io(error)
                if error.kind() == std::io::ErrorKind::NotADirectory));
            assert_eq!(std::fs::read(source.join("file")).unwrap(), b"source bytes");
            assert_eq!(std::fs::read(&destination).unwrap(), b"not a directory");
        }
        std::fs::remove_file(&destination).unwrap();
        let stats = run(
            &source,
            &destination,
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();
        assert_eq!(stats.files_created, 1);
        assert!(!destination.exists());
        assert_eq!(std::fs::read(source.join("file")).unwrap(), b"source bytes");
    }

    #[tokio::test]
    async fn source_root_swap_preserves_original_and_out_of_scope_aliases() {
        use super::super::hardlink_tests::{
            is_original_root_change, SourceRootSwap, SwapBeforeSourceRemovals,
        };
        for (preserve_hardlinks, after_publication) in [(false, false), (true, false), (true, true)]
        {
            let mut fixture = SourceRootSwap::new().await;
            let inner = SyncExecutor::new(
                sy::endpoint::execution::EndpointPair::Local {
                    source: fixture.source.clone(),
                    destination: (sy::endpoint::local::LocalEndpoint::new(
                        fixture.destination.path().into(),
                    ))
                    .into(),
                },
                Scheduler::new(ResourceBudget::default()).unwrap(),
            )
            .with_hardlinks(preserve_hardlinks)
            .with_remove_source_files(true)
            .unwrap();
            if !after_publication {
                fixture.swap();
            }
            let executor = SwapBeforeSourceRemovals {
                inner,
                paths: after_publication.then(|| fixture.paths()),
            };
            let error = SyncController::new(executor, NonZeroUsize::new(2).unwrap())
                .execute(fixture.plan.take().unwrap())
                .await
                .unwrap_err();
            assert!(is_original_root_change(&error), "{error:?}");
            fixture.assert_sources_intact();
            fixture.assert_publications(after_publication);
        }
    }

    async fn execute_hardlink_fixture(
        source: std::path::PathBuf,
        destination: std::path::PathBuf,
        config: SyncConfig,
    ) -> Result<SyncStats> {
        run(
            &source,
            &destination,
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
    }

    #[tokio::test]
    async fn destination_alias_deletion() {
        super::super::hardlink_tests::assert_destination_alias_deletion(execute_hardlink_fixture)
            .await;
    }
    use crate::sync::scanner::ScanOptions;
    use tempfile::TempDir;

    /// -H/--preserve-hardlinks locally: one transfer moves the
    /// representative's bytes; the other member links to it. Both
    /// destination paths share one inode.
    #[tokio::test]
    async fn hardlink_group_shares_one_transfer_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("first"), b"shared-bytes").unwrap();
        std::fs::hard_link(
            source_root.path().join("first"),
            source_root.path().join("second"),
        )
        .unwrap();

        let mut config = SyncConfig::test_default();
        config.preserve.hardlinks = true;
        let stats = run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(stats.files_created, 2);
        assert_eq!(stats.bytes_transferred, b"shared-bytes".len() as u64);
        assert_eq!(
            std::fs::read(destination_root.path().join("first")).unwrap(),
            b"shared-bytes"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("second")).unwrap(),
            b"shared-bytes"
        );
        use std::os::unix::fs::MetadataExt;
        let first = std::fs::metadata(destination_root.path().join("first")).unwrap();
        let second = std::fs::metadata(destination_root.path().join("second")).unwrap();
        assert_eq!(first.ino(), second.ino());
    }

    #[tokio::test]
    async fn hardlink_remove_source_files_removes_group_after_publication_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("first"), b"shared-bytes").unwrap();
        std::fs::hard_link(
            source_root.path().join("first"),
            source_root.path().join("second"),
        )
        .unwrap();
        std::fs::hard_link(
            source_root.path().join("first"),
            source_root.path().join("third"),
        )
        .unwrap();

        let mut config = SyncConfig::test_default();
        config.preserve.hardlinks = true;
        config.remove_source_files = true;
        let stats = run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(stats.files_created, 3);
        assert!(!source_root.path().join("first").exists());
        assert!(!source_root.path().join("second").exists());
        assert!(!source_root.path().join("third").exists());
        assert_eq!(
            std::fs::read(destination_root.path().join("first")).unwrap(),
            b"shared-bytes"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("second")).unwrap(),
            b"shared-bytes"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("third")).unwrap(),
            b"shared-bytes"
        );
    }

    /// -X/--preserve-xattrs locally: source attributes are mirrored onto the
    /// destination after the transfer, and a later pass clears values the
    /// source dropped.
    #[cfg(unix)]
    #[tokio::test]
    async fn xattrs_are_mirrored_and_stale_values_removed_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-e2e";
        let stale = "user.sy-stale";
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"one").unwrap();
        xattr::set(&source_file, name, b"first").unwrap();
        xattr::set(&source_file, stale, b"gone").unwrap();

        let mut config = SyncConfig::test_default();
        config.preserve.xattrs = true;
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let destination_file = destination_root.path().join("file");
        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"first".to_vec())
        );
        assert_eq!(
            xattr::get(&destination_file, stale).unwrap(),
            Some(b"gone".to_vec())
        );

        std::fs::write(&source_file, b"one-two").unwrap();
        xattr::remove(&source_file, stale).unwrap();
        xattr::set(&source_file, name, b"second").unwrap();
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"second".to_vec())
        );
        assert!(xattr::get(&destination_file, stale).unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn xattrs_are_reconciled_for_quick_unchanged_files_and_directories_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-unchanged";
        let stale = "user.sy-stale";
        std::fs::create_dir(source_root.path().join("dir")).unwrap();
        std::fs::write(source_root.path().join("file"), b"same").unwrap();
        xattr::set(source_root.path().join("file"), name, b"source-file").unwrap();
        xattr::set(source_root.path().join("dir"), name, b"source-dir").unwrap();

        let mut config = SyncConfig::test_default();
        config.preserve.xattrs = true;
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let destination_file = destination_root.path().join("file");
        let destination_dir = destination_root.path().join("dir");
        xattr::set(&destination_file, name, b"wrong").unwrap();
        xattr::set(&destination_file, stale, b"remove").unwrap();
        xattr::remove(source_root.path().join("dir"), name).unwrap();
        xattr::set(&destination_dir, name, b"remove-dir").unwrap();

        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"source-file".to_vec())
        );
        assert!(xattr::get(&destination_file, stale).unwrap().is_none());
        assert!(xattr::get(&destination_dir, name).unwrap().is_none());
    }

    #[cfg(all(unix, feature = "acl"))]
    #[tokio::test]
    async fn acls_are_reconciled_for_quick_unchanged_files_and_directories_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::create_dir(source_root.path().join("dir")).unwrap();
        std::fs::write(source_root.path().join("file"), b"same").unwrap();

        let source_file = source_root.path().join("file");
        let source_dir = source_root.path().join("dir");
        let base_file_acl = exacl::getfacl(&source_file, None).unwrap();
        let base_dir_acl = exacl::getfacl(&source_dir, None).unwrap();
        // SAFETY: `getuid` has no pointer arguments or other preconditions.
        let uid = unsafe { libc::getuid() };
        let add_acl = |path: &std::path::Path| {
            let mut acl = exacl::getfacl(path, None).unwrap();
            acl.push(exacl::AclEntry::allow_user(
                &uid.to_string(),
                exacl::Perm::READ,
                exacl::Flag::empty(),
            ));
            exacl::setfacl(&[path], &acl, None).unwrap();
            exacl::to_string(&exacl::getfacl(path, None).unwrap()).unwrap()
        };
        let source_file_acl = add_acl(&source_file);
        let source_dir_acl = add_acl(&source_dir);

        let mut config = SyncConfig::test_default();
        config.preserve.acls = true;
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let destination_file = destination_root.path().join("file");
        let destination_dir = destination_root.path().join("dir");
        exacl::setfacl(&[destination_file.as_path()], &base_file_acl, None).unwrap();
        exacl::setfacl(&[destination_dir.as_path()], &base_dir_acl, None).unwrap();

        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(
            exacl::to_string(&exacl::getfacl(&destination_file, None).unwrap()).unwrap(),
            source_file_acl
        );
        assert_eq!(
            exacl::to_string(&exacl::getfacl(&destination_dir, None).unwrap()).unwrap(),
            source_dir_acl
        );
    }

    #[tokio::test]
    async fn copy_links_descendant_rejects_before_outside_metadata_and_destination_effects() {
        let source = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let destination = TempDir::new().unwrap();
        let link = source.path().join("file");
        let target = outside.path().join("missing");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::write(destination.path().join("kept"), b"OLD").unwrap();
        let mut config = SyncConfig::test_default();
        config.preserve.symlink_mode = SymlinkMode::Follow;
        config.preserve.xattrs = true;
        let error = run(
            source.path(),
            destination.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap_err();
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut unsupported = false;
        while let Some(error) = cause {
            if matches!(
                error.downcast_ref::<sy::rooted_fs::RootedFsError>(),
                Some(sy::rooted_fs::RootedFsError::SourceFollowUnsupported(_))
            ) {
                unsupported = true;
                break;
            }
            cause = if let Some(io) = error.downcast_ref::<std::io::Error>() {
                io.get_ref().map(|error| error as &dyn std::error::Error)
            } else {
                error.source()
            };
        }
        assert!(
            unsupported,
            "lost typed pre-target qualification failure: {error:?}"
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(destination.path().join("kept")).unwrap(),
            b"OLD"
        );
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    }

    /// -A/--preserve-acls locally: the source list is mirrored onto the
    /// destination after the transfer, and a later pass clears entries the
    /// source dropped.
    #[cfg(all(unix, feature = "acl"))]
    #[tokio::test]
    async fn acls_are_mirrored_and_cleared_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"one").unwrap();
        let base_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        let uid = unsafe { libc::getuid() };
        let mut planted = exacl::getfacl(&source_file, None).unwrap();
        planted.push(exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(&[&source_file], &planted, None).unwrap();
        let first_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        assert_ne!(first_text, base_text);

        let mut config = SyncConfig::test_default();
        config.preserve.acls = true;
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let destination_file = destination_root.path().join("file");
        let mirrored = exacl::to_string(&exacl::getfacl(&destination_file, None).unwrap()).unwrap();
        assert_eq!(mirrored, first_text);

        std::fs::write(&source_file, b"one-two").unwrap();
        let base = exacl::from_str(&base_text).unwrap();
        exacl::setfacl(&[&source_file], &base, None).unwrap();
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let cleared = exacl::to_string(&exacl::getfacl(&destination_file, None).unwrap()).unwrap();
        assert_eq!(cleared, base_text);
    }

    /// -F/--preserve-flags locally: the source flag word is mirrored onto
    /// the destination after the transfer, and a later pass clears flags
    /// the source dropped (macOS only).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn bsd_flags_are_mirrored_and_cleared_locally() {
        use std::ffi::CString;
        use std::os::macos::fs::MetadataExt;
        use std::os::unix::ffi::OsStrExt;

        fn set_flags(path: &std::path::Path, flags: u32) {
            let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `cpath` is a live NUL-terminated pathname borrowed for
            // the duration of the call.
            let ret = unsafe { libc::chflags(cpath.as_ptr(), flags) };
            assert_eq!(ret, 0);
        }

        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"one").unwrap();
        set_flags(&source_file, 0x1);

        let mut config = SyncConfig::test_default();
        config.preserve.flags = true;
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        let destination_file = destination_root.path().join("file");
        assert_eq!(
            std::fs::metadata(&destination_file).unwrap().st_flags(),
            0x1
        );

        std::fs::write(&source_file, b"one-two").unwrap();
        set_flags(&source_file, 0);
        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::metadata(&destination_file).unwrap().st_flags(), 0);
    }

    #[tokio::test]
    async fn remove_source_files_moves_committed_and_retains_quick_check_unchanged() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();

        let created = source_root.path().join("created.txt");
        std::fs::write(&created, b"new-content").unwrap();

        let unchanged_src = source_root.path().join("unchanged.txt");
        let unchanged_dst = destination_root.path().join("unchanged.txt");
        std::fs::write(&unchanged_src, b"same-content").unwrap();
        std::fs::write(&unchanged_dst, b"same-content").unwrap();

        let meta = std::fs::metadata(&unchanged_src).unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(&meta);
        filetime::set_file_times(&unchanged_dst, mtime, mtime).unwrap();

        let mut config = SyncConfig::test_default();
        config.remove_source_files = true;

        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        // Created file was transferred and committed, so source is removed.
        assert!(!created.exists());
        assert_eq!(
            std::fs::read(destination_root.path().join("created.txt")).unwrap(),
            b"new-content"
        );

        // Unchanged file under quick check was not content-verified, so source MUST be retained.
        assert!(
            unchanged_src.exists(),
            "quick-check equality alone must not authorize source removal"
        );
        assert_eq!(std::fs::read(&unchanged_dst).unwrap(), b"same-content");
    }

    #[tokio::test]
    async fn remove_source_files_with_checksum_moves_content_verified_unchanged() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();

        let unchanged_src = source_root.path().join("unchanged.txt");
        let unchanged_dst = destination_root.path().join("unchanged.txt");
        std::fs::write(&unchanged_src, b"same-content").unwrap();
        std::fs::write(&unchanged_dst, b"same-content").unwrap();

        let meta = std::fs::metadata(&unchanged_src).unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(&meta);
        filetime::set_file_times(&unchanged_dst, mtime, mtime).unwrap();

        let mut config = SyncConfig::test_default();
        config.remove_source_files = true;
        config.comparison.checksum = true;

        run(
            source_root.path(),
            destination_root.path(),
            &config,
            ScanOptions::default(),
            SyncScope::Tree,
        )
        .await
        .unwrap();

        // With --checksum, strong content parity authorizes a VerifiedExistingDestinationReceipt.
        assert!(
            !unchanged_src.exists(),
            "checksum-verified unchanged file must be removed"
        );
        assert_eq!(std::fs::read(&unchanged_dst).unwrap(), b"same-content");
    }
}
