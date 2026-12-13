//! Pull execution: SSH source root -> local destination root.
//!
//! Mirrors `push` with the roles inverted. The remote session is opened with
//! `Operation::Pull`, so the server serves scans, content hashes, and
//! whole/delta fetches, and the session router rejects every mutation request.
//! The local side owns reconciliation (the shared preflight controller),
//! transactional staging, metadata, and the delete journal.

use super::interrupt::SshRun;
use super::policy::*;
use crate::cli::SymlinkMode;
use crate::error::{Result, SyncError};
use crate::sync::scanner::ScanOptions;
use crate::sync::{SyncConfig, SyncStats};
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Instant;
use sy::engine::controller::{
    preflight_with_options, ControllerError, PreflightStop, SyncController, SyncSummary,
};
use sy::engine::executor::SyncExecutor;
use sy::engine::reconcile::OrderedReconciler;
use sy::engine::scan::ScanRequest;
use sy::engine::scheduler::{ResourceBudget, Scheduler};
use sy::remote::router::RouterConfig;
use sy::remote::runtime::ClientRemoteHandle;
use sy::remote::ssh::{SshLaunchOptions, SshRemoteSession};

/// Pull-specific option refusals.
///
/// Refuses operations not yet supported over pull (server-side source removal,
/// or follow-scans).
pub(super) fn pull_unsupported_reason(config: &SyncConfig) -> Option<&'static str> {
    if config.remove_source_files {
        return Some("pull --remove-source-files is not yet implemented (server-side source removal needs a confined mutation design)");
    }
    if config.preserve.symlink_mode == SymlinkMode::Follow {
        return Some("pull --copy-links is not yet implemented (remote follow-scans need a confined walk design)");
    }
    None
}

pub(super) async fn run(
    source_root: &Path,
    destination_root: &Path,
    host: &str,
    user: &Option<String>,
    config: &SyncConfig,
    scan_options: ScanOptions,
    contents: bool,
) -> Result<SyncStats> {
    use sy::endpoint::Endpoint;
    let intent = session_intent(config);
    let local = sy::endpoint::local::LocalEndpoint::new(destination_root.to_path_buf());
    intent
        .preservation
        .validate(local.capabilities())
        .map_err(map_io)?;
    let started = Instant::now();
    // OpenSSH resolves this alias with the user's own ssh_config; only an
    // explicit `user@` from the command line overrides it.
    let target = sy::ssh::SshTarget::new(host, user.clone());
    let router_config = RouterConfig {
        // --bwlimit paces the pull at the client's staging write (see
        // fetch_file); the router's outbound limiter stays off so control
        // frames never wait behind bulk data in the request direction.
        outbound_payload_limit: None,
        // --timeout bounds I/O stalls, not intentional payload pacing.
        idle_timeout: config.timeout.map(std::time::Duration::from_secs),
        ..RouterConfig::for_process()
    };
    let launch = SshLaunchOptions {
        connect_timeout: config.contimeout,
    };
    // The pull session root is the remote SOURCE root. The server refuses to
    // create a missing pull root, which is the data-safe direction: a typo'd
    // source path fails loudly instead of scanning an empty new tree.
    let mut ssh_run = SshRun::start(config)?;
    let session = SshRemoteSession::connect_until(
        &target,
        sy::remote::operand::SessionQuery::Source {
            path: source_root,
            contents,
            intent,
        },
        router_config,
        launch,
        ssh_run.interrupt.wait(),
    )
    .await
    .map_err(map_io)?;
    let remote = session.remote().request_handle();
    // The display source keeps the host qualifier so output surfaces match
    // what the user typed; the scan itself goes through the session root.
    let mut display_source = std::ffi::OsString::from(format!("{host}:"));
    display_source.push(source_root);
    let display_source = std::path::PathBuf::from(display_source);
    let result = async {
        let shape = remote
            .binding()
            .source_shape
            .clone()
            .ok_or_else(|| SyncError::Config("peer omitted source operand shape".into()))?;
        let shape = sy::remote::operand::decode_shape(shape).map_err(map_io)?;
        let source_name = match &shape {
            sy::rooted_fs::operand::SourceShape::Directory { .. } => None,
            sy::rooted_fs::operand::SourceShape::Leaf { name } => Some(name.clone()),
        };
        let destination =
            sy::rooted_fs::operand::BoundDestination::open(destination_root.to_path_buf(), shape)
                .await
                .map_err(map_io)?;
        let scope = match (source_name, &destination.name) {
            (None, None) => sy::engine::domain::SyncScope::Tree,
            (Some(source), Some(destination)) => sy::engine::domain::SyncScope::SelectedLeaf {
                source,
                destination: destination.clone(),
            },
            _ => {
                return Err(SyncError::Config(
                    "inconsistent local destination operand binding".into(),
                ))
            }
        };
        execute_bound(
            &display_source,
            destination,
            scope,
            remote,
            config,
            scan_options,
            &mut ssh_run,
        )
        .await
    }
    .await;
    let (mut stats, timings) = match result {
        Ok(completed) => {
            session
                .finish_until(ssh_run.interrupt.wait())
                .await
                .map_err(map_io)?;
            completed
        }
        Err(error) => {
            return Err(match session.abort().await {
                Ok(()) => error,
                Err(cleanup) => SyncError::OperationAndCleanup {
                    operation: Box::new(error),
                    cleanup,
                },
            });
        }
    };
    stats.duration = started.elapsed();
    finish_report(&ssh_run.reporter, &stats, timings.scan, timings.transfer)?;
    Ok(stats)
}

#[cfg(test)]
pub(super) async fn execute_with_handle(
    source_root: &Path,
    destination_root: &Path,
    remote: ClientRemoteHandle,
    config: &SyncConfig,
    scan_options: ScanOptions,
) -> Result<SyncStats> {
    let destination = sy::rooted_fs::operand::BoundDestination::open(
        destination_root.to_path_buf(),
        sy::rooted_fs::operand::SourceShape::Directory { basename: None },
    )
    .await
    .map_err(map_io)?;
    execute_bound(
        source_root,
        destination,
        sy::engine::domain::SyncScope::Tree,
        remote,
        config,
        scan_options,
        &mut SshRun::for_test(config),
    )
    .await
    .map(|(stats, _)| stats)
}

#[derive(Default)]
struct PullScan {
    first_entry_delay: Option<std::time::Duration>,
    files: u64,
    largest: u64,
    largest_basis: u64,
    nested: bool,
    long_path: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PullSchedule {
    Ordinary,
    CompactStart,
    Wide,
    Pages,
}

fn wide_pull_budget(shared_staging: bool) -> ResourceBudget {
    // Per-file stage directories can exhaust a 1024-FD client at 256 files.
    let files = if shared_staging {
        sy::remote::WIDE_PULL_FILES
    } else {
        128
    };
    ResourceBudget {
        buffered_bytes: u64::from(files) * sy::engine::action::whole_file_working_set(0),
        ..ResourceBudget::remote(files)
    }
}

impl PullScan {
    fn schedule(
        &self,
        config: &SyncConfig,
        baseline: usize,
        (creates, updates): (u64, u64),
        operations: u64,
        headroom: bool,
        pages: bool,
    ) -> PullSchedule {
        use sy::engine::action::whole_file_working_set;
        // Count selected transfers for pages, but bound file sizes across both scans.
        let small = whole_file_working_set(self.largest) == whole_file_working_set(0);
        let fresh_shape = creates >= 512 && creates == self.files && small;
        if !headroom
            || !config.automatic_parallel
            || baseline < 64
            || config.timeout.is_some()
            || config.bwlimit.is_some()
            || compression_policy(config).is_some()
            || config.backup.is_some()
            || config.delete.is_enabled()
            || config.preserve.hardlinks
            || config.preserve.xattrs
            || config.preserve.acls
            || config.preserve.flags
        {
            return PullSchedule::Ordinary;
        }
        // Exclude large bases even when the source is tiny: these may need delta.
        let small_updates = self.files >= 512
            && creates < self.files
            && small
            && whole_file_working_set(self.largest_basis) == whole_file_working_set(0);
        if pages
            && !self.long_path
            && (!self.nested || updates > 0)
            && (fresh_shape || (small_updates && creates + updates >= 512))
        {
            return PullSchedule::Pages;
        }
        // A short burst can finish before the adaptive window takes its
        // first sample. On longer runs, extra fetch turns outweigh the
        // startup savings unless the first entry arrived very quickly.
        let compact_ms =
            if small_updates && creates + updates <= sy::engine::controller::COMPACT_SAMPLE_FILES {
                5
            } else {
                2
            };
        match self.first_entry_delay {
            Some(delay)
                if delay < std::time::Duration::from_millis(compact_ms)
                    && ((fresh_shape && operations == creates) || small_updates) =>
            {
                PullSchedule::CompactStart
            }
            // A slow first entry measures link latency for every shape.
            // Widening amortizes fetch and directory turns across the
            // plan; the byte budget still bounds resident file data.
            Some(delay)
                if delay >= std::time::Duration::from_millis(20)
                    && (fresh_shape || operations >= 512) =>
            {
                PullSchedule::Wide
            }
            _ => PullSchedule::Ordinary,
        }
    }
}

async fn execute_bound(
    source_root: &Path,
    destination: sy::rooted_fs::operand::BoundDestination,
    scope: sy::engine::domain::SyncScope,
    remote: ClientRemoteHandle,
    config: &SyncConfig,
    scan_options: ScanOptions,
    ssh_run: &mut SshRun,
) -> Result<(SyncStats, sy::sync::output::SyncTimings)> {
    use sy::endpoint::Endpoint;
    let reporter = &ssh_run.reporter;
    super::policy::validate_copied_root_preservation(config, destination.root.is_copied_root())?;
    let copied_root = destination.root.copied_root_presence();
    let destination_root = destination.root.path().to_path_buf();
    let local = sy::endpoint::local::LocalEndpoint::new(destination_root.clone());
    session_intent(config)
        .preservation
        .validate(local.capabilities())
        .map_err(map_io)?;
    let destination_root = destination_root.as_path();
    let scan_started = Instant::now();
    let max_in_flight = NonZeroUsize::new(remote.limit_file_window(config.file_window(true)))
        .ok_or_else(|| {
            SyncError::Config("parallel transfer count must be greater than zero".to_string())
        })?;
    let active_files = u32::try_from(max_in_flight.get()).map_err(|_| {
        SyncError::Config("parallel transfer count exceeds scheduler range".to_string())
    })?;
    let scheduler = Scheduler::new(ResourceBudget::remote(active_files)).map_err(map_io)?;
    let rate_limiter = config
        .bwlimit
        .map(sy::sync::ratelimit::RateLimiter::new)
        .map(std::sync::Arc::new);
    let backup_suffix = config.backup_suffix()?;
    let backup_directory = pull_backup_dir(config, destination_root);
    let backup_namespace = if config.backup.is_some() {
        Some(
            sy::engine::backup::BackupPolicy::capture_local(
                destination_root,
                backup_directory.as_deref(),
                backup_suffix.clone(),
            )
            .await
            .map_err(map_io)?,
        )
    } else {
        None
    };
    #[cfg(unix)]
    if let Some((_, Some(root))) = &backup_namespace {
        root.set_mount_policy(super::policy::destination_mount_policy(config))
            .map_err(map_io)?;
    }
    #[cfg(unix)]
    let mut destination = destination.with_mount_policy(destination_mount_policy(config));
    #[cfg(unix)]
    if scope == sy::engine::domain::SyncScope::Tree
        && !config.preserve.hardlinks
        && config.backup.is_none()
    {
        destination.root = destination
            .root
            .with_fresh_pull_staging()
            .await
            .map_err(map_io)?;
    }
    let shared_staging = destination.root.shares_staging_directory();
    let mut executor = SyncExecutor::new(
        sy::endpoint::execution::EndpointPair::Pull {
            source: remote.clone(),
            destination: (destination).into(),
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
                    backup_directory.as_deref(),
                    backup_suffix.clone(),
                    backup_namespace.as_ref().and_then(|(_, root)| root.clone()),
                )
            })
            .transpose()
            .map_err(map_io)?,
    )
    .with_reporter(Some(reporter.clone()))
    .with_compression(compression_policy(config))
    .with_hardlinks(config.preserve.hardlinks)
    .with_xattrs(config.preserve.xattrs)
    .with_acls(config.preserve.acls)
    .with_bsd_flags(config.preserve.flags)
    .with_delta_bandwidth_hint(config.bwlimit)
    .with_rate_limiter(rate_limiter);
    let (stop_scan, stop) = PreflightStop::channel();
    let stop_work = || {
        stop_scan.send_replace(true);
        remote.cancel_requests();
    };
    let mut scan = PullScan::default();
    let plan = ssh_run
        .interrupt
        .during_preflight(stop_work, async {
            reporter.start(source_root, destination_root, &scope, config.diff_mode);
            // Pin local destination authority before admitting the remote producer.
            // Its complete scan never inherits source selection rules.
            let (namespace, destination) = executor
                .destination_entries(destination_scan_request(config))
                .await
                .map_err(map_io)?;
            let mut preflight = sy::engine::namespace::NamespacePreflight::new(namespace.as_ref())
                .with_tree_spelling(allows_tree_spelling(config))
                .with_legacy_spelling_peer(!remote.supports_pruned_source_entries());
            if let Some((policy, root)) = &backup_namespace {
                preflight = preflight.with_backup(sy::engine::namespace::BackupNamespace {
                    policy,
                    qualification: namespace.as_ref(),
                    external: root.as_ref(),
                    potential_hardlinks: config.preserve.hardlinks,
                });
            }
            let selected = match &scope {
                sy::engine::domain::SyncScope::Tree => None,
                sy::engine::domain::SyncScope::SelectedLeaf { source, .. } => Some(source.clone()),
            };
            let mut progress = reporter.planning_observer();
            let batch_parents =
                shared_staging && config.filter_engine.is_empty() && namespace.wants_new_parents();
            let mut parents = if batch_parents {
                sy::engine::namespace::ScannedParents::collecting()
            } else {
                Default::default()
            };
            let request_started = Instant::now();
            // Capture the local destination stream concurrently with the
            // remote source scan, mirroring PUSH overlap. Reconciliation
            // then merges the captured destination against the live source
            // stream instead of paying both scans serially.
            let mut dest_progress = reporter.planning_observer();
            let dest_capture = async {
                let mut watched = stop.watch(destination);
                let result = watched
                    .capture(|entry| {
                        if entry.is_file() {
                            scan.largest_basis = scan.largest_basis.max(entry.size);
                        }
                        dest_progress(
                            sy::engine::reconcile::PlanningPhase::DestinationDiscovery,
                            entry.path.as_path(),
                        );
                    })
                    .await;
                (watched, result)
            };
            let source_scan_fut = async {
                remote
                    .scan_observed(
                        source_scan_request(config, scan_options),
                        selected,
                        |entry| {
                            // Time to first entry includes remote enumeration,
                            // but excludes SSH startup and the rest of the scan.
                            scan.first_entry_delay
                                .get_or_insert_with(|| request_started.elapsed());
                            // Nested directories require ordered preparation and replay,
                            // but the file phase starts only after all parents are ready.
                            let path = entry.path.as_path();
                            scan.long_path |= path.as_os_str().len() > 1024;
                            scan.nested |= path
                                .components()
                                .nth(if entry.is_directory() { 1 } else { 2 })
                                .is_some();
                            parents.observe_source_directory(entry);
                            if entry.is_file() {
                                scan.files += 1;
                                scan.largest = scan.largest.max(entry.size);
                            }
                            progress(
                                sy::engine::reconcile::PlanningPhase::SourceDiscovery,
                                entry.path.as_path(),
                            );
                        },
                    )
                    .await
            };
            let (source_scan, (mut destination, dest_result)) =
                tokio::join!(source_scan_fut, dest_capture);
            let source = match source_scan {
                Ok(source) => source,
                Err(error) => {
                    let operation = ControllerError::backend("source scan preparation", error);
                    let error = match destination.close().await {
                        Ok(()) => operation,
                        Err(source) => ControllerError::PreflightDrain {
                            operation: Box::new(operation),
                            drain: sy::engine::reconcile::EngineError::Endpoint {
                                side: sy::engine::reconcile::Side::Destination,
                                source,
                            },
                        },
                    };
                    return Err(map_controller_error(error));
                }
            };

            if let Err(error) = dest_result {
                let operation: ControllerError = sy::engine::reconcile::EngineError::Endpoint {
                    side: sy::engine::reconcile::Side::Destination,
                    source: error,
                }
                .into();
                let error = match destination.close().await {
                    Ok(()) => operation,
                    Err(source) => ControllerError::PreflightDrain {
                        operation: Box::new(operation),
                        drain: sy::engine::reconcile::EngineError::Endpoint {
                            side: sy::engine::reconcile::Side::Destination,
                            source,
                        },
                    },
                };
                return Err(map_controller_error(error));
            }

            let mut source_filter = SourceFilterSelection::new(config.filter_engine.clone());
            let source = source.filter_map(move |entry| {
                use sy::engine::domain::{Entry, EntryKind};
                // Apply client-side pruning to the remote enumeration too. The
                // boundary name protects the slot; its descendants must not
                // qualify parents that may be a regular file or link in OLD.
                let selected = match entry {
                    Ok(entry) => {
                        if source_filter.prunes_descendant(&entry.path) {
                            return std::future::ready(None);
                        }
                        if source_filter.includes(&entry) {
                            Ok(entry)
                        } else {
                            Ok(Entry::protected(entry.path, entry.kind))
                        }
                    }
                    Err(error) => match error.downcast::<sy::engine::scan::SpecialFile>() {
                        Ok(special) => {
                            if source_filter.prunes_descendant(&special.path) {
                                return std::future::ready(None);
                            }
                            let leaf = Entry::protected(special.path.clone(), EntryKind::File);
                            if source_filter.includes(&leaf) {
                                Err(special as sy::engine::reconcile::BoxError)
                            } else {
                                Ok(leaf)
                            }
                        }
                        Err(error) => Err(error),
                    },
                };
                std::future::ready(Some(selected))
            });
            let delete_selected = deletion_selection(config, scan_options);
            let tree_scope = scope == sy::engine::domain::SyncScope::Tree;
            let scope_remote = remote.clone();
            // Source ignore rules are evaluated by the same held remote root as its
            // scan, not by the local filesystem at a similarly spelled pathname.
            // Every reply belongs to no-mutation preflight; errors prevent all effects.
            let mut plan = preflight_with_options(
                OrderedReconciler::with_scope(stop.watch(source), stop.watch(destination), scope)
                    .with_source_parents(parents)
                    .with_preflight_window(remote.preflight_window(max_in_flight))
                    .with_progress(reporter.planning_observer()),
                plan_options(config, stop, true),
                preflight.with_new_parent_batch(batch_parents && !scan.nested && !scan.long_path),
                transfer_selection(config),
                move |entry| {
                    let eligible = tree_scope && delete_selected(entry);
                    let path = entry.path.clone();
                    let is_directory = entry.is_directory();
                    let remote = scope_remote.clone();
                    async move {
                        if !eligible {
                            return Ok(false);
                        }
                        let protected = remote
                            .source_ignored(&path, is_directory, scan_options.respect_gitignore)
                            .await
                            .map_err(|error| {
                                ControllerError::backend("source ignore protection", error)
                            })?;
                        Ok(!protected)
                    }
                },
                |source, destination| {
                    let remote = remote.clone();
                    let executor = &executor;
                    async move {
                        // Sequential awaits retain ordinary-error ownership of native
                        // hashing work instead of canceling one side of a try_join.
                        let source_hash = remote.content_hash(&source).await.map_err(|error| {
                            ControllerError::backend("source content comparison", error)
                        })?;
                        let sender = remote.sender();
                        let _slot = sender.reserve_preflight_read().await;
                        let destination_hash = executor
                            .destination_content_hash(destination)
                            .await
                            .map_err(|error| {
                                ControllerError::backend("destination content comparison", error)
                            })?;
                        Ok(source_hash == destination_hash)
                    }
                },
            )
            .await
            .map_err(map_controller_error)?;

            if config.preserve.hardlinks {
                plan.seal_hardlink_membership()
                    .await
                    .map_err(map_controller_error)?;
            }

            Ok(plan)
        })
        .await?;

    if config.dry_run {
        let mut stats = report_preview(plan, copied_root, reporter, config).await?;
        stats.duration = scan_started.elapsed();
        let timings = sy::sync::output::SyncTimings {
            scan: stats.duration,
            transfer: std::time::Duration::ZERO,
        };
        return Ok((stats, timings));
    }

    let scan_elapsed = scan_started.elapsed();
    let transfer_started = Instant::now();
    let schedule = scan.schedule(
        config,
        max_in_flight.get(),
        (plan.planned_file_creates(), plan.planned_file_updates()),
        plan.operations(),
        remote.supports_wide_transfers() && sy::resource::ProcessProfile::supports_wide_transfers(),
        cfg!(unix)
            // Existing trees keep ordinary parent-local staging. Each page
            // writer owns only one stage, regardless of request flight.
            && (shared_staging || plan.planned_file_updates() > 0)
            && plan.supports_file_pages(
                remote.binding().capabilities.contains(sy::protocol::CapabilitySet::DIRECTORY_PAGE),
            )
            && remote.binding().capabilities.contains(
                sy::protocol::CapabilitySet::FETCH_PAGE | sy::protocol::CapabilitySet::BLAKE3,
            ),
    );
    let max_in_flight = if schedule == PullSchedule::Pages {
        // 64 pages of at most 32 × 16 KiB, independent of native writers.
        executor = executor.with_fetch_pages(plan.planned_file_updates() > 0, !scan.nested);
        NonZeroUsize::new(crate::protocol::fetch_page::FLIGHT).unwrap()
    } else if schedule == PullSchedule::Wide {
        let budget = wide_pull_budget(shared_staging);
        executor = executor.with_scheduler(Scheduler::new(budget).map_err(map_io)?);
        NonZeroUsize::new(budget.active_files as usize).expect("validated scheduler budget")
    } else {
        max_in_flight
    };
    let controller = SyncController::new(executor, max_in_flight)
        .with_compact_start(schedule == PullSchedule::CompactStart);
    let summary: SyncSummary = controller
        .execute_until(plan, ssh_run.interrupt.controller_stop())
        .await
        .map_err(map_controller_error)?;
    let mut stats = summary_stats(summary)?;
    let timings = sy::sync::output::SyncTimings {
        scan: scan_elapsed,
        transfer: transfer_started.elapsed(),
    };
    stats.duration = timings.scan + timings.transfer;
    Ok((stats, timings))
}

/// --backup on v3 pull: the destination is local, so backups follow the
/// local engine's rules — beside the file (suffix) or under a
/// `--backup-dir` (absolute or destination-anchored, tree shape
/// preserved).
fn pull_backup_dir(config: &SyncConfig, destination_root: &Path) -> Option<std::path::PathBuf> {
    config.backup.as_ref()?;
    let dir = config.backup_dir.as_ref()?;
    // The destination is local: an absolute --backup-dir is honored as-is
    // (no root confinement to break, mirroring the local engine's rule);
    // a relative one is anchored to the destination root.
    if dir.is_absolute() {
        Some(dir.clone())
    } else {
        Some(destination_root.join(dir))
    }
}

fn destination_scan_request(config: &SyncConfig) -> ScanRequest {
    ScanRequest {
        // The local destination walk ignores nothing by default: every
        // destination entry must reach reconciliation so --delete (once
        // authorized) and skip semantics see the true tree.
        respect_gitignore: false,
        include_git_dir: true,
        follow_symlinks: false,
        max_depth: None,
        metadata: metadata_request(config),
    }
}

#[cfg(all(test, unix))]
#[path = "pull_delete_tests.rs"]
mod delete_tests;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(all(unix, any(not(feature = "acl"), not(target_os = "macos"))))]
    #[tokio::test]
    async fn local_required_preservation_is_checked_before_ssh_launch() {
        let fixture = tempfile::tempdir().unwrap();
        let destination = fixture.path().join("missing-destination");
        let mut config = SyncConfig::test_default();
        let expected = if cfg!(feature = "acl") {
            config.preserve.flags = true;
            "BSD flags"
        } else {
            config.preserve.acls = true;
            "ACLs"
        };
        for preview in [false, true] {
            config.dry_run = preview;
            let error = run(
                Path::new("/not-accessed"),
                &destination,
                "invalid\0host",
                &None,
                &config,
                ScanOptions::default(),
                true,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!error.to_string().contains("spawn"), "{error}");
            assert!(!destination.exists());
        }
    }

    #[tokio::test]
    async fn hardlink_pull_repairs_quick_equal_topology() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("first"), b"source").unwrap();
        std::fs::hard_link(source.path().join("first"), source.path().join("second")).unwrap();
        for name in ["first", "second"] {
            std::fs::write(destination.path().join(name), b"target").unwrap();
            for root in [source.path(), destination.path()] {
                let path = root.join(name);
                let mode = if root == source.path() { 0o640 } else { 0o600 };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                filetime::set_file_mtime(
                    &path,
                    filetime::FileTime::from_unix_time(1_600_000_000, 123),
                )
                .unwrap();
            }
        }
        let (client, server) =
            super::super::hardlink_tests::remote_session(Operation::Pull, source.path()).await;
        let mut config = supported_config();
        config.preserve.hardlinks = true;
        let result = execute_with_handle(
            source.path(),
            destination.path(),
            client.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await;
        super::super::hardlink_tests::finish_session(client, server).await;
        let stats = result.unwrap();
        assert_eq!(stats.files_updated, 2);
        assert_eq!(stats.bytes_transferred, 6);
        for name in ["first", "second"] {
            assert_eq!(
                std::fs::read(destination.path().join(name)).unwrap(),
                b"source"
            );
            assert_eq!(
                std::fs::metadata(destination.path().join(name))
                    .unwrap()
                    .mode()
                    & 0o7777,
                0o640
            );
        }
        assert_eq!(
            std::fs::metadata(destination.path().join("first"))
                .unwrap()
                .ino(),
            std::fs::metadata(destination.path().join("second"))
                .unwrap()
                .ino()
        );
    }
    use crate::sync::scanner::ScanOptions;
    use sy::protocol::Operation;
    use sy::remote::runtime::{IncomingRequest, ServerRemoteSession};
    use tempfile::TempDir;

    fn supported_config() -> crate::sync::SyncConfig {
        let mut config = crate::sync::SyncConfig::test_default();
        config.max_concurrent = 2;
        config
    }

    #[test]
    fn pull_tuning_requires_automatic_admission_and_headroom() {
        use std::time::Duration;
        use PullSchedule::{CompactStart, Ordinary, Pages, Wide};
        let mut config = supported_config();
        config.automatic_parallel = true;
        let mut scan = PullScan {
            first_entry_delay: Some(Duration::from_millis(20)),
            files: 512,
            largest: 16 * 1024,
            largest_basis: 16 * 1024,
            nested: false,
            long_path: false,
        };
        let fresh = (512, 0);
        let schedule = |scan: &PullScan, files| scan.schedule(&config, 64, files, 512, true, false);
        assert_eq!(schedule(&scan, fresh), Wide);
        for (shared, files, mib) in [(true, 256, 64), (false, 128, 32)] {
            let budget = wide_pull_budget(shared);
            assert_eq!(budget.active_files, files);
            assert_eq!(budget.buffered_bytes, mib << 20);
        }
        assert_eq!(
            scan.schedule(&config, 64, fresh, 512, false, false),
            Ordinary
        );
        assert_eq!(scan.schedule(&config, 1, fresh, 512, true, false), Ordinary);
        assert_eq!(
            scan.schedule(&config, 64, (511, 0), 511, true, false),
            Ordinary
        );
        // On a slow link, a large existing-destination plan also widens;
        // the byte budget, not the create shape, bounds resident data.
        scan.files += 1;
        assert_eq!(schedule(&scan, fresh), Wide);
        scan.files -= 1;
        scan.largest += 1;
        assert_eq!(schedule(&scan, fresh), Wide);
        scan.largest -= 1;
        scan.first_entry_delay = Some(Duration::from_millis(19));
        assert_eq!(schedule(&scan, fresh), Ordinary);
        scan.first_entry_delay = Some(Duration::from_millis(2));
        assert_eq!(schedule(&scan, fresh), Ordinary);
        assert_eq!(schedule(&scan, (0, 128)), CompactStart);
        assert_eq!(schedule(&scan, (1, 128)), Ordinary);
        scan.first_entry_delay = Some(Duration::from_millis(4));
        assert_eq!(schedule(&scan, (64, 64)), CompactStart);
        scan.first_entry_delay = Some(Duration::from_millis(5));
        assert_eq!(schedule(&scan, (0, 70)), Ordinary);
        scan.first_entry_delay = Some(Duration::from_millis(1));
        assert_eq!(schedule(&scan, (0, 512)), CompactStart);
        assert_eq!(
            scan.schedule(&config, 64, (0, 512), 512, true, true),
            PullSchedule::Pages
        );
        assert_eq!(
            scan.schedule(&config, 64, (1, 510), 512, true, true),
            CompactStart
        );
        assert_eq!(schedule(&scan, fresh), CompactStart);
        assert_eq!(
            scan.schedule(&config, 64, fresh, 512, true, true),
            PullSchedule::Pages
        );
        assert_eq!(
            scan.schedule(&config, 64, fresh, 513, true, false),
            Ordinary
        );
        assert_eq!(
            scan.schedule(&config, 64, (0, 70), 512, true, true),
            CompactStart
        );
        scan.largest_basis += 1;
        assert_eq!(
            scan.schedule(&config, 64, (0, 512), 512, true, true),
            Ordinary
        );
        assert_eq!(schedule(&scan, (0, 70)), Ordinary);
        scan.largest_basis -= 1;
        scan.nested = true;
        assert_eq!(scan.schedule(&config, 64, (1, 511), 512, true, true), Pages);
        scan.long_path = true;
        assert_ne!(scan.schedule(&config, 64, (0, 512), 512, true, true), Pages);
        scan.long_path = false;
        assert_eq!(
            scan.schedule(&config, 64, fresh, 512, true, true),
            CompactStart
        );
        scan.nested = false;
        config.automatic_parallel = false;
        assert_eq!(
            scan.schedule(&config, 64, fresh, 512, true, false),
            Ordinary
        );
        config.automatic_parallel = true;
        config.preserve.hardlinks = true;
        assert_eq!(
            scan.schedule(&config, 64, fresh, 512, true, false),
            Ordinary
        );
        config.preserve.hardlinks = false;
        scan.first_entry_delay = Some(Duration::from_millis(20));
        scan.files = 2800;
        assert_eq!(
            scan.schedule(&config, 64, (70, 0), 511, true, false),
            Ordinary
        );
        assert_eq!(scan.schedule(&config, 64, (70, 0), 512, true, false), Wide);
    }

    /// The full pull pipeline over an in-memory duplex: remote scan + whole-
    /// file fetch streams reconstruct the source tree into the local
    /// destination with staged, verified, atomic commits.
    #[tokio::test]
    async fn pull_executes_real_v3_runtime_and_maps_stats() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("new"), b"new").unwrap();
        std::fs::create_dir(source_root.path().join("sub")).unwrap();
        std::fs::write(source_root.path().join("sub/deep.txt"), b"deep").unwrap();
        for root in [source_root.path(), destination_root.path()] {
            let clean = root.join("clean");
            std::fs::create_dir(&clean).unwrap();
            let file = clean.join("keep");
            std::fs::write(&file, b"keep").unwrap();
            for path in [file, clean] {
                filetime::set_file_mtime(
                    path,
                    filetime::FileTime::from_unix_time(1_600_000_000, 0),
                )
                .unwrap();
            }
        }

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            // Scan, two fetches, and preparation/final read for sub only.
            // The unchanged sibling must not need a metadata request.
            for _ in 0..5 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => {
                        scan.serve(incoming).await.unwrap();
                    }
                    IncomingRequest::FileFetch(incoming) => {
                        sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await
                        .unwrap();
                    }
                    IncomingRequest::Metadata(incoming) => {
                        session
                            .metadata_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
            // Keep transport owned in the join result until local finalization
            // completes. Returning the last response is not session completion.
            session
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.preserve.times = true;
        let stats = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_with_handle(
                source_root.path(),
                destination_root.path(),
                session.request_handle(),
                &config,
                ScanOptions::default(),
            ),
        )
        .await
        .expect("PULL exceeded the five expected requests")
        .unwrap();

        server.await.unwrap();
        assert_eq!(stats.files_skipped, 2);
        assert_eq!(stats.files_created, 2);
        assert_eq!(stats.bytes_transferred, 3 + 4);
        assert_eq!(
            std::fs::read_dir(destination_root.path()).unwrap().count(),
            3
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("new")).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("sub/deep.txt")).unwrap(),
            b"deep"
        );
    }

    #[tokio::test]
    async fn pull_preserves_a_concurrent_destination_edit() {
        race_pull_destination(true).await;
    }

    #[tokio::test]
    async fn fresh_pull_drains_staging_after_a_late_arrival() {
        race_pull_destination(false).await;
    }

    async fn race_pull_destination(existing: bool) {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("file"), b"source content").unwrap();
        let raced_destination = destination_root.path().join("file");
        if existing {
            std::fs::write(&raced_destination, b"old").unwrap();
        }
        let server_raced_destination = raced_destination.clone();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                    IncomingRequest::FileFetch(incoming) => {
                        // The client has already opened staging and pinned the
                        // scanned destination expectation before requesting bytes.
                        std::fs::write(&server_raced_destination, b"concurrent edit").unwrap();
                        let result = sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await;
                        assert!(matches!(
                            result,
                            Err(sy::remote::transfer::RemoteTransferError::FetchCancelled { .. })
                        ));
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let error = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &supported_config(),
            ScanOptions::default(),
        )
        .await
        .unwrap_err();

        server.await.unwrap();
        assert!(error
            .to_string()
            .contains("Destination changed during transfer"));
        assert_eq!(
            std::fs::read(&raced_destination).unwrap(),
            b"concurrent edit"
        );
        assert_eq!(
            std::fs::read_dir(destination_root.path()).unwrap().count(),
            1
        );
    }

    /// -X/--preserve-xattrs over v3 pull: the remote source's attributes are
    /// read through the same held source file as its bytes, then applied to
    /// local staging before commit.
    #[tokio::test]
    async fn xattrs_are_read_from_remote_source_and_mirrored_over_pull() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-e2e";
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"pull-bytes").unwrap();
        xattr::set(&source_file, name, b"from-remote").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            // Remote scan, then one fetch carrying both file bytes and the
            // requested xattrs on the same stream.
            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                    IncomingRequest::FileFetch(incoming) => {
                        sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await
                        .unwrap();
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.preserve.xattrs = true;
        execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        server.await.unwrap();
        assert_eq!(
            xattr::get(destination_root.path().join("file"), name).unwrap(),
            Some(b"from-remote".to_vec())
        );
    }

    #[tokio::test]
    async fn xattrs_are_reconciled_for_quick_unchanged_files_and_directories_over_pull() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-unchanged-pull";
        let stale = "user.sy-stale-pull";
        std::fs::create_dir(source_root.path().join("dir")).unwrap();
        std::fs::write(source_root.path().join("file"), b"same").unwrap();
        xattr::set(source_root.path().join("file"), name, b"source-file").unwrap();
        xattr::set(source_root.path().join("dir"), name, b"source-dir").unwrap();

        // Each production PULL run opens a new SOURCE session. Reusing one
        // captured SOURCE owner would correctly reject the later xattr edit.
        let (session, server) =
            super::super::hardlink_tests::remote_session(Operation::Pull, source_root.path()).await;
        let mut config = supported_config();
        config.preserve.xattrs = true;
        execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        super::super::hardlink_tests::finish_session(session, server).await;
        let destination_file = destination_root.path().join("file");
        let destination_dir = destination_root.path().join("dir");
        xattr::set(&destination_file, name, b"wrong").unwrap();
        xattr::set(&destination_file, stale, b"remove").unwrap();
        xattr::remove(source_root.path().join("dir"), name).unwrap();
        xattr::set(&destination_dir, name, b"remove-dir").unwrap();
        let (session, server) =
            super::super::hardlink_tests::remote_session(Operation::Pull, source_root.path()).await;
        execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        super::super::hardlink_tests::finish_session(session, server).await;
        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"source-file".to_vec())
        );
        assert!(xattr::get(&destination_file, stale).unwrap().is_none());
        assert!(xattr::get(&destination_dir, name).unwrap().is_none());
    }

    /// -A/--preserve-acls over v3 pull: the remote source's ACL is read
    /// through the same held source file as its bytes, then applied to local
    /// staging before commit.
    #[cfg(all(unix, feature = "acl"))]
    #[tokio::test]
    async fn acls_are_read_from_remote_source_and_mirrored_over_pull() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"pull-bytes").unwrap();
        let uid = unsafe { libc::getuid() };
        let mut planted = exacl::getfacl(&source_file, None).unwrap();
        planted.push(exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(&[&source_file], &planted, None).unwrap();
        let source_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        assert!(!source_text.is_empty());

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            // Remote scan, then one fetch carrying both file bytes and the
            // requested ACL on the same stream.
            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                    IncomingRequest::FileFetch(incoming) => {
                        sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await
                        .unwrap();
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.preserve.acls = true;
        execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        server.await.unwrap();
        let mirrored =
            exacl::to_string(&exacl::getfacl(destination_root.path().join("file"), None).unwrap())
                .unwrap();
        assert_eq!(mirrored, source_text);
    }

    /// Flags come from the byte-producing capture, without an independent
    /// metadata request, and are applied after publication (macOS only).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn bsd_flags_are_read_from_remote_source_and_mirrored_over_pull() {
        use std::ffi::CString;
        use std::os::macos::fs::MetadataExt;
        use std::os::unix::ffi::OsStrExt;

        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"pull-bytes").unwrap();
        let cpath = CString::new(source_file.as_os_str().as_bytes()).unwrap();
        // SAFETY: `cpath` is a live NUL-terminated pathname borrowed for
        // the duration of the call. UF_NODUMP is inert for the test itself.
        assert_eq!(unsafe { libc::chflags(cpath.as_ptr(), 0x1) }, 0);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            // One scan and one capture; a separate flags request must fail.
            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                    IncomingRequest::FileFetch(incoming) => {
                        sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await
                        .unwrap();
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.preserve.flags = true;
        execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        server.await.unwrap();
        assert_eq!(
            std::fs::metadata(destination_root.path().join("file"))
                .unwrap()
                .st_flags(),
            0x1
        );
    }

    /// --compress pulls compressed chunks end-to-end: the fetch request sets
    /// the compression bit, the server streams zstd frames, and the staged
    /// bytes still verify against the server-reported digest.
    #[tokio::test]
    async fn compressed_pull_round_trips_over_v3() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        // Repetitive content compresses well; several chunks exercise the
        // per-chunk decision more than a single small block would.
        let content = "sy v3 pull compression round trip\n".repeat(2048);
        std::fs::write(source_root.path().join("bulk.txt"), content.as_bytes()).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                    IncomingRequest::FileFetch(incoming) => {
                        sy::remote::fetch::serve_incoming_file_fetch(
                            rooted.clone(),
                            incoming,
                            &sender,
                            peer,
                        )
                        .await
                        .unwrap();
                    }
                    _other => panic!("unexpected v3 pull request variant"),
                }
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.compression_detection = crate::engine::compression::CompressionDetection::Always;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        server.await.unwrap();
        assert_eq!(stats.files_created, 1);
        assert_eq!(
            std::fs::read(destination_root.path().join("bulk.txt")).unwrap(),
            content.as_bytes()
        );
    }

    /// -H fetches canonical bytes once under one source lease, then publishes
    /// all local aliases before exact completion of that lease.
    #[tokio::test]
    async fn hardlink_group_fetches_once_and_links_locally() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("first"), b"shared-bytes").unwrap();
        std::fs::hard_link(
            source_root.path().join("first"),
            source_root.path().join("second"),
        )
        .unwrap();

        let (session, server) =
            super::super::hardlink_tests::remote_session(Operation::Pull, source_root.path()).await;
        let mut config = supported_config();
        config.preserve.hardlinks = true;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        super::super::hardlink_tests::finish_session(session, server).await;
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let first = std::fs::metadata(destination_root.path().join("first")).unwrap();
            let second = std::fs::metadata(destination_root.path().join("second")).unwrap();
            assert_eq!(first.ino(), second.ino());
        }
    }

    /// Every CLI-accepted pull maps onto v3 without legacy fallback; the
    /// remaining refusals (delete, remove-source, copy-links, preservation)
    /// are rejected at validation before a connection opens, so the legacy
    /// stack is unreachable from the CLI pull surface.
    #[test]
    fn accepted_pull_maps_to_v3_without_fallback() {
        let mut config = supported_config();
        assert_eq!(pull_unsupported_reason(&config), None);
        config.itemize_changes = true;
        config.json = true;
        config.perf = true;
        config.backup = Some(sy::engine::backup::BackupMode::Simple);
        config.timeout = Some(30);
        assert_eq!(pull_unsupported_reason(&config), None);

        // -X/-A/-F route to v3; only pull-specific refusals remain.
        config.preserve.xattrs = true;
        assert_eq!(pull_unsupported_reason(&config), None);
        config.preserve.acls = true;
        assert_eq!(pull_unsupported_reason(&config), None);
        config.preserve.acls = false;
        config.preserve.flags = true;
        assert_eq!(pull_unsupported_reason(&config), None);
        config.preserve.flags = false;

        // The refused cluster keeps its reasons for defense-in-depth: if
        // validation ever leaks one through, the session still refuses.
        config.delete = crate::sync::DeleteMode::Enabled {
            limit: sy::engine::delete_plan::DeleteLimit::Unlimited,
            force: false,
        };
        assert_eq!(pull_unsupported_reason(&config), None);
    }

    /// A source modified between the scan and the fetch must fail loudly:
    /// the server validates the scanned identity before streaming, so mixed
    /// bytes can never commit. The pull aborts rather than staging garbage.
    #[tokio::test]
    async fn changed_source_fails_fetch_instead_of_committing() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("raced"), b"before-scan").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let source_root_path = source_root.path().to_path_buf();
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, Default::default())
                    .await
                    .unwrap();
            let scan = session.scan_handler();
            let rooted = session.scan_handler_rooted().unwrap();
            let sender = session.sender();
            let peer = session.client().platform.os;
            match session.next_request().await.unwrap().unwrap() {
                IncomingRequest::Scan(incoming) => scan.serve(incoming).await.unwrap(),
                _other => panic!("unexpected v3 pull request variant"),
            }
            // Replace the source after the scan: the next fetch must be
            // rejected with SourceChanged by identity validation.
            std::fs::write(source_root_path.join("raced"), b"after-scan-contents").unwrap();
            match session.next_request().await.unwrap().unwrap() {
                IncomingRequest::FileFetch(incoming) => {
                    let error = sy::remote::fetch::serve_incoming_file_fetch(
                        rooted.clone(),
                        incoming,
                        &sender,
                        peer,
                    )
                    .await
                    .unwrap_err();
                    assert!(
                        matches!(&error, sy::remote::transfer::RemoteTransferError::RootedFs(
                            sy::rooted_fs::RootedFsError::SourceBindingChanged(path)
                        ) if path == Path::new("raced")),
                        "expected typed original SOURCE change, got: {error}"
                    );
                }
                _other => panic!("unexpected v3 pull request variant"),
            }
        });

        let session = sy::remote::runtime::ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Source {
                path: source_root.path(),
                contents: true,
                intent: Default::default(),
            },
            Default::default(),
        )
        .await
        .unwrap();
        let config = supported_config();
        let result = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await;

        assert!(result.is_err(), "pull must abort on changed source");
        // Nothing committed: the destination stays empty.
        assert!(std::fs::read_dir(destination_root.path())
            .unwrap()
            .next()
            .is_none());
        server.await.unwrap();
    }
}
