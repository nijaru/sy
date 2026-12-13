use super::interrupt::SshRun;
use super::policy::*;
#[cfg(test)]
use crate::cli::SymlinkMode;
use crate::error::{Result, SyncError};
use crate::sync::scanner::ScanOptions;
use crate::sync::{SyncConfig, SyncStats};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Instant;
use sy::engine::controller::{
    capture_push_source, preflight_with_options, CapturedSource, ControllerError, PreflightStop,
    SyncController,
};
use sy::engine::executor::SyncExecutor;
use sy::engine::reconcile::{OrderedReconciler, PlanningPhase};
use sy::engine::scheduler::{ResourceBudget, Scheduler};
use sy::remote::hash::{hash_rooted_file, RemoteHashError};
use sy::remote::router::RouterConfig;
use sy::remote::runtime::ClientRemoteHandle;
use sy::remote::ssh::{SshLaunchOptions, SshRemoteSession};

pub(super) async fn run_acquired(
    bound: sy::rooted_fs::operand::BoundSource,
    destination_root: &Path,
    host: &str,
    user: &Option<String>,
    config: &SyncConfig,
    scan_options: ScanOptions,
) -> Result<SyncStats> {
    validate_source_removal(
        config,
        matches!(
            &bound.shape,
            sy::rooted_fs::operand::SourceShape::Directory { .. }
        ),
    )?;
    super::policy::validate_copied_root_preservation(
        config,
        matches!(
            &bound.shape,
            sy::rooted_fs::operand::SourceShape::Directory { basename: Some(_) }
        ),
    )?;
    let source_authority =
        sy::endpoint::source_root::SourceRoot::from_rooted(bound.rooted).map_err(map_io)?;
    // Validate original operator provenance before even connecting: the peer
    // must never receive a replacement SOURCE's shape or deletion authority.
    source_authority.validate().await.map_err(map_io)?;
    // Refuse before connecting or allocating controller/session journals.
    sy::endpoint::local_entry_scan::validate_scratch_location(
        source_authority.path().to_path_buf(),
    )
    .await
    .map_err(map_io)?;
    use sy::endpoint::Endpoint;
    let intent = session_intent(config);
    intent
        .preservation
        .validate(source_authority.endpoint().capabilities())
        .map_err(map_io)?;
    let started = Instant::now();
    // OpenSSH resolves this alias with the user's own ssh_config; only an
    // explicit `user@` from the command line overrides it.
    let target = sy::ssh::SshTarget::new(host, user.clone());
    let router_config = RouterConfig {
        // --bwlimit paces outbound file-content bytes in the router writer; all
        // other frame kinds incur no additional delay but keep queue order.
        outbound_payload_limit: config.bwlimit,
        // --timeout bounds I/O stalls, not intentional payload pacing.
        idle_timeout: config.timeout.map(std::time::Duration::from_secs),
        ..RouterConfig::for_process()
    };
    let launch = SshLaunchOptions {
        // --contimeout bounds the OpenSSH connection establishment.
        connect_timeout: config.contimeout,
    };
    let mut ssh_run = SshRun::start(config)?;
    let session = SshRemoteSession::connect_until(
        &target,
        sy::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: config.assume_exclusive_destination,
            path: destination_root,
            source: bound.shape.clone(),
            preview: config.dry_run,
            intent,
        },
        router_config,
        launch,
        ssh_run.interrupt.wait(),
    )
    .await
    .map_err(map_io)?;
    let remote = session.remote().request_handle();
    let result = async {
        let scope = match (&bound.shape, &remote.binding().resolved) {
            (
                sy::rooted_fs::operand::SourceShape::Directory { .. },
                sy::protocol::ResolvedOperand::Tree,
            ) => sy::engine::domain::SyncScope::Tree,
            (
                sy::rooted_fs::operand::SourceShape::Leaf { name },
                sy::protocol::ResolvedOperand::Entry { name: destination },
            ) => sy::engine::domain::SyncScope::SelectedLeaf {
                source: name.clone(),
                destination: sy::remote::operand::decode_name(destination.clone())
                    .map_err(map_io)?,
            },
            _ => {
                return Err(SyncError::Config(
                    "peer returned inconsistent destination operand binding".into(),
                ))
            }
        };
        // This is the display root only. The peer still owns the held
        // destination binding established by the original operand query.
        let effective_destination = match &bound.shape {
            sy::rooted_fs::operand::SourceShape::Directory {
                basename: Some(name),
            } => std::borrow::Cow::Owned(destination_root.join(name.as_path())),
            _ => std::borrow::Cow::Borrowed(destination_root),
        };
        execute_bound(
            source_authority,
            &effective_destination,
            remote,
            config,
            scan_options,
            scope,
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
    let source_authority = sy::endpoint::source_root::SourceRoot::open(source_root.to_path_buf())
        .await
        .map_err(map_io)?;
    execute_bound(
        source_authority,
        destination_root,
        remote,
        config,
        scan_options,
        sy::engine::domain::SyncScope::Tree,
        &mut SshRun::for_test(config),
    )
    .await
    .map(|(stats, _)| stats)
}

struct PushCapabilities {
    wide_push: bool,
    wide_file_window: bool,
    directory_chains: bool,
}

struct PushSchedule {
    budget: ResourceBudget,
    directory_chains: bool,
}

#[derive(Default)]
enum PushBasis {
    #[default]
    Empty,
    Small,
    Other,
}

impl PushBasis {
    fn observe(&mut self, entry: &sy::engine::domain::Entry) {
        if !matches!(self, Self::Other) {
            *self = if entry.is_directory()
                || (entry.is_file() && entry.size <= crate::protocol::fetch_page::FILE_BYTES)
            {
                Self::Small
            } else {
                Self::Other
            };
        }
    }

    fn compact_start(&self, begin_elapsed: std::time::Duration) -> bool {
        matches!(self, Self::Small) && begin_elapsed < std::time::Duration::from_millis(2)
    }
}

fn delayed_empty_destination(delay: Option<std::time::Duration>) -> bool {
    delay.is_some_and(|delay| delay >= std::time::Duration::from_millis(20))
}

fn push_schedule(
    config: &SyncConfig,
    baseline: usize,
    wide_work: u64,
    deep_creates: bool,
    empty_destination_delay: Option<std::time::Duration>,
    turn_delay: Option<std::time::Duration>,
    capabilities: PushCapabilities,
) -> Result<PushSchedule> {
    let active_files = u32::try_from(baseline).map_err(|_| {
        SyncError::Config("parallel transfer count exceeds scheduler range".to_string())
    })?;
    let simple_exclusions = config.timeout.is_none()
        && config.backup.is_none()
        && !config.remove_source_files
        && !config.preserve.hardlinks
        && !config.preserve.xattrs
        && !config.preserve.acls
        && !config.preserve.flags;
    let delayed_auto = config.automatic_parallel
        && delayed_empty_destination(empty_destination_delay)
        && simple_exclusions;
    // A slow namespace-begin turn measures link latency for every shape,
    // not just an empty destination. Widening the window then amortizes
    // per-operation turns across directory and file work alike.
    let wide_delayed = delayed_auto
        || (config.automatic_parallel
            && turn_delay.is_some_and(|delay| delay >= std::time::Duration::from_millis(20))
            && simple_exclusions);
    let simple_tree = delayed_auto && !config.delete.is_enabled() && !config.preserve.permissions;
    // Chains are independent of file count, compression and bandwidth limits.
    let directory_chains = simple_tree && deep_creates && capabilities.directory_chains;
    let budget = if wide_delayed
        && capabilities.wide_push
        && active_files >= 64
        && wide_work >= 512
        && config.bwlimit.is_none()
        && compression_policy(config).is_none()
    {
        // At 256 KiB per admitted small whole-file copy, 16 MiB caps the
        // effective window at 64 even when the item count permits more.
        // Keep half of the standard router's stream slots unallocated. The
        // deep lane widens both sides of retirement (FileReady and ACK
        // credit) together: a file retires only when both have arrived, so
        // loosening one loop alone gains nothing. 256 files reserve at most
        // 64 MiB at 256 KiB each; negotiated routers raise the active-stream
        // cap to 512, leaving headroom for control work and closing streams.
        let files = if simple_tree && capabilities.wide_file_window {
            256
        } else {
            128
        };
        ResourceBudget {
            buffered_bytes: u64::from(files) * 256 * 1024,
            ..ResourceBudget::remote(files)
        }
    } else {
        ResourceBudget::remote(active_files)
    };
    Ok(PushSchedule {
        budget,
        directory_chains,
    })
}

async fn discover_push_inputs<T>(
    source: impl Future<Output = std::result::Result<CapturedSource, ControllerError>>,
    destination: impl Future<Output = Result<T>>,
    stop_scan: &tokio::sync::watch::Sender<bool>,
) -> Result<(CapturedSource, T)> {
    // A destination failure wakes the watched SOURCE stream. Keep polling
    // both owners: a short-circuiting join can drop an admitted scanner or
    // abandon a remote capture before it retires its stream.
    let (source, destination) = tokio::join!(source, async {
        let result = destination.await;
        if result.is_err() {
            stop_scan.send_replace(true);
        }
        result
    });
    match (source, destination) {
        (Ok(source), Ok(destination)) => Ok((source, destination)),
        (Err(source), Ok(_)) => Err(map_controller_error(source)),
        (Ok(_), Err(destination)) => Err(destination),
        (Err(source), Err(destination)) => Err(map_controller_error(ControllerError::OwnedDrain {
            operation: Box::new(ControllerError::Backend {
                phase: "destination discovery",
                source: Box::new(destination),
            }),
            source: Box::new(source),
        })),
    }
}

async fn execute_bound(
    source_authority: sy::endpoint::source_root::SourceRoot,
    destination_root: &Path,
    remote: ClientRemoteHandle,
    config: &SyncConfig,
    scan_options: ScanOptions,
    scope: sy::engine::domain::SyncScope,
    ssh_run: &mut SshRun,
) -> Result<(SyncStats, sy::sync::output::SyncTimings)> {
    use sy::endpoint::Endpoint;
    let reporter = &ssh_run.reporter;
    validate_source_removal(config, scope == sy::engine::domain::SyncScope::Tree)?;
    source_authority.validate().await.map_err(map_io)?;
    session_intent(config)
        .preservation
        .validate(source_authority.endpoint().capabilities())
        .map_err(map_io)?;
    let source_root = source_authority.path();
    let scan_started = std::time::Instant::now();
    let source_request = source_scan_request(config, scan_options);
    let source_rooted = source_authority.rooted();
    let backup_suffix = config.backup_suffix()?;
    let backup_plan = if config.backup.is_some() {
        let dir = match &config.backup_dir {
            Some(dir) => {
                if dir.is_absolute() {
                    return Err(SyncError::Config(format!(
                        "--backup-dir must be relative to the remote destination root for SSH push, got {}",
                        dir.display()
                    )));
                }
                Some(sy::engine::domain::RelativePath::new(dir.clone()).map_err(map_io)?)
            }
            None => None,
        };
        Some(sy::engine::backup::FileBackup::connected(
            sy::engine::backup::BackupPolicy::in_root(dir, backup_suffix.clone()),
        ))
    } else {
        None
    };
    let backup_policy = backup_plan
        .as_ref()
        .map(sy::engine::backup::FileBackup::policy);
    let (stop_scan, stop) = PreflightStop::channel();
    let stop_work = || {
        stop_scan.send_replace(true);
        remote.cancel_requests();
    };
    let (plan, empty_destination_delay, page_shape, compact_candidate, begin_turn_delay) = ssh_run
        .interrupt
        .during_preflight(stop_work, async {
            let overlap = sy::resource::ProcessProfile::current()
                == sy::resource::ProcessProfile::Normal
                && matches!(scope, sy::engine::domain::SyncScope::Tree);
            reporter.start(source_root, destination_root, &scope, config.diff_mode);
            let start_source = || match &scope {
                sy::engine::domain::SyncScope::Tree => {
                    source_authority.filtered_entries(source_request, config.filter_engine.clone())
                }
                sy::engine::domain::SyncScope::SelectedLeaf { source, .. } => {
                    source_authority.selected_entries(source.clone(), source_request, false)
                }
            };
            let scan_destination = async {
                let begin_started = Instant::now();
                let namespace = remote
                    .begin_namespace_qualification()
                    .await
                    .map_err(map_io)?;
                let begin_elapsed = begin_started.elapsed();
                let backup_namespace = remote.backup_namespace_qualification().map_err(map_io)?;
                let selected = match &scope {
                    sy::engine::domain::SyncScope::Tree => None,
                    sy::engine::domain::SyncScope::SelectedLeaf { destination, .. } => {
                        Some(destination.clone())
                    }
                };
                let mut progress = reporter.planning_observer();
                let mut parents = sy::engine::namespace::ScannedParents::new(namespace.as_ref());
                let mut basis = PushBasis::default();
                let scan_request_started = Instant::now();
                let destination = remote
                    .scan_for_planning(
                        destination_scan_request(config),
                        selected,
                        namespace.as_ref(),
                        |entry| {
                            basis.observe(entry);
                            parents.observe(&entry.path);
                            progress(
                                sy::engine::reconcile::PlanningPhase::DestinationDiscovery,
                                entry.path.as_path(),
                            );
                        },
                    )
                    .await
                    .map_err(map_io)?;
                // Use the faster of two small completed requests on this session.
                // This is observed request delay, not SSH startup or a link RTT.
                let empty_destination_delay = matches!(basis, PushBasis::Empty)
                    .then(|| begin_elapsed.min(scan_request_started.elapsed()));
                Ok((
                    destination,
                    namespace,
                    backup_namespace,
                    parents,
                    empty_destination_delay,
                    basis.compact_start(begin_elapsed),
                    begin_elapsed,
                ))
            };
            let mut page_shape = overlap;
            let (source, old) = if overlap {
                let mut progress = reporter.planning_observer();
                let capture = capture_push_source(
                    stop.watch(start_source()),
                    config.filter_engine.is_empty(),
                    |entry| {
                        let path = entry.path.as_path();
                        page_shape &= path.as_os_str().as_encoded_bytes().len() <= 1024
                            && if entry.is_directory() {
                                path.components().count() == 1
                            } else {
                                entry.is_file()
                                    && entry.size <= crate::protocol::fetch_page::FILE_BYTES
                                    && path.components().count() <= 2
                            };
                        progress(PlanningPhase::SourceDiscovery, path)
                    },
                );
                let (source, old) =
                    discover_push_inputs(capture, scan_destination, &stop_scan).await?;
                (Some(source), old)
            } else {
                (None, scan_destination.await?)
            };
            let (
                destination,
                namespace,
                backup_namespace,
                parents,
                empty_destination_delay,
                compact_candidate,
                begin_turn_delay,
            ) = old;
            let mut preflight = sy::engine::namespace::NamespacePreflight::new(namespace.as_ref())
                .with_tree_spelling(allows_tree_spelling(config))
                .with_legacy_spelling_peer(!remote.supports_tree_spelling());
            if let Some(policy) = &backup_policy {
                preflight = preflight.with_backup(sy::engine::namespace::BackupNamespace {
                    policy,
                    qualification: backup_namespace.as_ref(),
                    external: None,
                    potential_hardlinks: config.preserve.hardlinks,
                });
            }

            let hash_remote = remote.clone();
            let destination = stop.watch(destination);
            let reconciler = match source {
                Some(source) => source.with_destination(destination, scope),
                None => {
                    OrderedReconciler::with_scope(stop.watch(start_source()), destination, scope)
                }
            };
            let mut plan = preflight_with_options(
                reconciler.with_progress(reporter.planning_observer()),
                plan_options(config, stop, true),
                preflight
                    .with_scanned_parents(parents)
                    .with_new_parent_batch(
                        empty_destination_delay.is_some() && config.filter_engine.is_empty(),
                    ),
                native_source_selection(config),
                native_deletion_selection(config, scan_options, source_authority.rooted()),
                move |source, destination| {
                    let source_rooted = source_rooted.clone();
                    let hash_remote = hash_remote.clone();
                    async move {
                        let source_identity = source
                            .identity
                            .ok_or(RemoteHashError::MissingBasisIdentity)?;
                        // Finish admitted native hashing before starting the peer
                        // request; sibling failure must not drop an owned job.
                        let source_hash = hash_rooted_file(
                            source_rooted,
                            source.path.clone(),
                            source.size,
                            source_identity,
                        )
                        .await?;
                        let destination_hash = hash_remote.content_hash(&destination).await?;
                        Ok(source_hash == destination_hash)
                    }
                },
            )
            .await
            .map_err(map_controller_error)?;

            source_authority.validate().await.map_err(map_io)?;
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

            Ok((
                plan,
                empty_destination_delay,
                page_shape,
                compact_candidate,
                begin_turn_delay,
            ))
        })
        .await?;

    if config.dry_run {
        let binding = remote.binding();
        let copied_root = binding.copied_root.then_some(!binding.pending);
        let mut stats = report_preview(plan, copied_root, reporter, config).await?;
        stats.duration = scan_started.elapsed();
        let timings = sy::sync::output::SyncTimings {
            scan: stats.duration,
            transfer: std::time::Duration::ZERO,
        };
        return Ok((stats, timings));
    }

    let headroom = sy::resource::ProcessProfile::supports_wide_transfers();
    let binding = remote.binding();
    let simple_files = page_shape
        && headroom
        && config.automatic_parallel
        && !binding.pending
        && !binding.copied_root
        && remote.supports_wide_transfers()
        && config.timeout.is_none()
        && config.backup.is_none()
        && !config.remove_source_files
        && !config.preserve.hardlinks
        && !config.preserve.xattrs
        && !config.preserve.acls
        && !config.preserve.flags
        && !config.delete.is_enabled()
        && config.bwlimit.is_none()
        && compression_policy(config).is_none();
    let pages = simple_files
        && empty_destination_delay.is_some()
        && binding.capabilities.contains(
            crate::protocol::CapabilitySet::PUBLISH_PAGE | crate::protocol::CapabilitySet::BLAKE3,
        )
        && plan.planned_file_creates() >= 512
        && plan.operations() == plan.planned_file_creates() + plan.planned_directory_creates();
    let directory_pages = pages
        && config.preserve.times
        && !config.preserve.permissions
        && remote.supports_directory_pages();
    let PushSchedule {
        mut budget,
        directory_chains,
    } = push_schedule(
        config,
        remote.limit_file_window(config.file_window(true)),
        plan.planned_file_creates().max(plan.operations()),
        plan.has_deep_directory_creates(),
        empty_destination_delay,
        Some(begin_turn_delay),
        PushCapabilities {
            wide_push: headroom && remote.supports_wide_push(),
            wide_file_window: headroom && remote.supports_wide_file_window(),
            directory_chains: headroom && remote.supports_directory_chains(),
        },
    )?;
    if directory_pages && !delayed_empty_destination(empty_destination_delay) {
        // Siblings share one native creation lock. Keep a few pages ready
        // without queuing a worker per stream behind the same parent.
        budget.metadata_ops = budget.metadata_ops.min(4);
    }
    let max_in_flight = NonZeroUsize::new(budget.active_files as usize).ok_or_else(|| {
        SyncError::Config("parallel transfer count must be greater than zero".to_string())
    })?;
    let scheduler = Scheduler::new(budget).map_err(map_io)?;
    let executor = SyncExecutor::new(
        sy::endpoint::execution::EndpointPair::Push {
            source: source_authority,
            destination: remote,
        },
        scheduler,
    )
    .with_remove_source_files(config.remove_source_files)
    .map_err(map_io)?
    .with_delta_bandwidth_hint(config.bwlimit)
    .with_backup(backup_plan)
    .with_compression(compression_policy(config))
    .with_publish_pages(pages, directory_pages)
    .with_directory_chains(directory_chains)
    .with_hardlinks(config.preserve.hardlinks)
    .with_xattrs(config.preserve.xattrs)
    .with_acls(config.preserve.acls)
    .with_bsd_flags(config.preserve.flags)
    .with_reporter(Some(reporter.clone()));
    let scan_elapsed = scan_started.elapsed();
    let transfer_started = std::time::Instant::now();
    // Short namespace turns and small files on both sides leave little
    // latency to hide. Reuse the adaptive PULL window, not a permanent cap.
    let controller = SyncController::new(executor, max_in_flight)
        .with_compact_start(simple_files && compact_candidate);
    let summary = controller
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn destination_discovery_failure_stops_the_overlapping_source_scan() {
        use futures::StreamExt;
        let (stop_scan, stop) = PreflightStop::channel();
        let (seen, observed) = tokio::sync::oneshot::channel();
        let mut seen = Some(seen);
        let entries = sy::engine::reconcile::EntryStream::new(
            futures::stream::iter([Ok(sy::engine::domain::Entry::file(
                sy::engine::domain::RelativePath::new("file").unwrap(),
                1,
                sy::engine::domain::Timestamp::UNIX_EPOCH,
            ))])
            .chain(futures::stream::pending()),
        );
        let source = capture_push_source(stop.watch(entries), false, |_| {
            seen.take().unwrap().send(()).unwrap();
        });
        let destination = async {
            observed.await.unwrap();
            Err::<(), _>(SyncError::Config("destination discovery refused".into()))
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            discover_push_inputs(source, destination, &stop_scan),
        )
        .await
        .unwrap();
        let Err(error) = result else {
            panic!("destination failure must stop both discovery inputs");
        };
        assert!(*stop_scan.borrow());
        assert!(error.to_string().contains("destination discovery refused"));
    }

    #[test]
    fn compact_push_requires_a_fast_nonempty_small_basis() {
        use std::time::Duration;
        let mut basis = PushBasis::default();
        assert!(!basis.compact_start(Duration::ZERO));
        let limit = crate::protocol::fetch_page::FILE_BYTES;
        basis.observe(&sized_file_entry("small", limit));
        assert!(basis.compact_start(Duration::from_millis(1)));
        assert!(!basis.compact_start(Duration::from_millis(2)));
        basis.observe(&sized_file_entry("large", limit + 1));
        basis.observe(&file_entry("last"));
        assert!(!basis.compact_start(Duration::ZERO));
    }

    #[test]
    fn larger_push_budget_requires_a_delayed_empty_tree_and_automatic_admission() {
        use std::time::Duration;

        let delay = Some(Duration::from_millis(30));
        let mut config = SyncConfig::test_default();
        config.automatic_parallel = true;
        let schedule = |config: &SyncConfig, baseline, creates, delay, wide_file_window| {
            push_schedule(
                config,
                baseline,
                creates,
                true,
                delay,
                None,
                PushCapabilities {
                    wide_push: true,
                    wide_file_window,
                    directory_chains: true,
                },
            )
            .unwrap()
        };
        // A slow begin turn widens existing-destination plans by operation
        // count, without enabling the empty-destination-only chains.
        let by_turn = |turn_delay: Duration, operations: u64, wide_file_window: bool| {
            push_schedule(
                &config,
                64,
                operations,
                true,
                None,
                Some(turn_delay),
                PushCapabilities {
                    wide_push: true,
                    wide_file_window,
                    directory_chains: true,
                },
            )
            .unwrap()
        };
        let widened = by_turn(Duration::from_millis(30), 700, false);
        assert_eq!(widened.budget.active_files, 128);
        assert_eq!(widened.budget.buffered_bytes, 32 << 20);
        assert!(!widened.directory_chains);
        assert_eq!(
            by_turn(Duration::from_millis(30), 700, true)
                .budget
                .active_files,
            128
        );
        assert_eq!(
            by_turn(Duration::from_millis(30), 511, false).budget,
            ResourceBudget::remote(64)
        );
        assert_eq!(
            by_turn(Duration::from_millis(19), 700, false).budget,
            ResourceBudget::remote(64)
        );
        for automatic in [false, true] {
            config.automatic_parallel = automatic;
            let profile = schedule(&config, 64, 512, delay, false);
            assert_eq!(profile.directory_chains, automatic);
            let budget = profile.budget;
            assert_eq!(budget.active_files, if automatic { 128 } else { 64 });
            assert_eq!(
                budget.buffered_bytes,
                (if automatic { 32 } else { 16 }) << 20
            );
        }
        for (baseline, creates, delay) in [
            (1, 512, delay),
            (8, 512, delay),
            (64, 512, None),
            (64, 512, Some(Duration::from_millis(19))),
            (64, 511, delay),
        ] {
            assert_eq!(
                schedule(&config, baseline, creates, delay, false).budget,
                ResourceBudget::remote(baseline as u32),
            );
        }
        let wide = schedule(&config, 64, 512, delay, true).budget;
        assert_eq!(wide.active_files, 256);
        assert_eq!(wide.buffered_bytes, 64 << 20);
        assert!(schedule(&config, 64, 511, delay, true).directory_chains);
        config.preserve.permissions = true;
        let ordinary = schedule(&config, 64, 512, delay, true);
        assert!(!ordinary.directory_chains);
        assert_eq!(ordinary.budget.active_files, 128);
        config.preserve.permissions = false;
        config.timeout = Some(1);
        let limited = schedule(&config, 64, 512, delay, true);
        assert!(!limited.directory_chains);
        assert_eq!(limited.budget, ResourceBudget::remote(64));
    }

    #[cfg(all(unix, any(not(feature = "acl"), not(target_os = "macos"))))]
    #[tokio::test]
    async fn local_required_preservation_is_checked_before_ssh_launch() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        std::fs::create_dir(&source).unwrap();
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
            let bound = sy::rooted_fs::operand::BoundSource::open_local(source.clone(), true)
                .await
                .unwrap();
            // This native launch argument cannot reach an SSH process. A
            // missing local admission check would instead fail at spawn.
            let error = run_acquired(
                bound,
                &destination,
                "invalid\0host",
                &None,
                &config,
                ScanOptions::default(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!error.to_string().contains("spawn"), "{error}");
            assert!(!destination.exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn source_root_swap_preserves_original_and_out_of_scope_aliases() {
        use super::super::hardlink_tests::{
            is_original_root_change, SourceRootSwap, SwapBeforeSourceRemovals,
        };
        for (preserve_hardlinks, after_publication) in [(false, false), (true, false), (true, true)]
        {
            let mut fixture = SourceRootSwap::new().await;
            let (client, server) = super::super::hardlink_tests::remote_session(
                sy::protocol::Operation::Push,
                fixture.destination.path(),
            )
            .await;
            let namespace = client
                .request_handle()
                .begin_namespace_qualification()
                .await
                .unwrap();
            namespace
                .qualify(crate::engine::namespace::NamespaceParent::Root)
                .await
                .unwrap();
            namespace.seal().await.unwrap();
            drop(namespace);
            let inner = SyncExecutor::new(
                sy::endpoint::execution::EndpointPair::Push {
                    source: fixture.source.clone(),
                    destination: client.request_handle(),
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
            let result = SyncController::new(executor, NonZeroUsize::new(2).unwrap())
                .execute(fixture.plan.take().unwrap())
                .await;
            super::super::hardlink_tests::finish_session(client, server).await;
            let error = result.unwrap_err();
            assert!(is_original_root_change(&error), "{error:?}");
            fixture.assert_sources_intact();
            fixture.assert_publications(after_publication);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn followed_source_removal_acquires_remote_parent_and_retires_only_selected_link() {
        use std::os::unix::fs::MetadataExt;
        let fixture = TempDir::new().unwrap();
        let target = fixture.path().join("target");
        let selected = fixture.path().join("selected");
        let destination = fixture.path().join("missing/output");
        std::fs::write(&target, b"SOURCE DATA").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        let identity = |path: &Path| {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            (
                metadata.dev(),
                metadata.ino(),
                metadata.nlink(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        };
        let originals = [identity(&selected), identity(&target)];
        let bound =
            sy::rooted_fs::operand::BoundSource::open_local_following(selected.clone(), false)
                .await
                .unwrap();
        let sy::rooted_fs::operand::SourceShape::Leaf { name } = bound.shape.clone() else {
            panic!("expected selected FILE shape");
        };
        let source = sy::endpoint::source_root::SourceRoot::from_rooted(bound.rooted).unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(server_io);
        let server = tokio::spawn(sy::remote::serve::serve_transport(
            reader,
            writer,
            Default::default(),
        ));
        let (reader, writer) = tokio::io::split(client_io);
        let client = ClientRemoteSession::connect(
            reader,
            writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &destination,
                preview: false,
                intent: Default::default(),
                source: bound.shape,
            },
            Default::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.remove_source_files = true;
        config.preserve.symlink_mode = SymlinkMode::Follow;
        let result = execute_bound(
            source,
            &destination,
            client.request_handle(),
            &config,
            ScanOptions::default(),
            sy::engine::domain::SyncScope::SelectedLeaf {
                source: name,
                destination: RelativePath::new("output").unwrap(),
            },
            &mut SshRun::for_test(&config),
        )
        .await;
        super::super::hardlink_tests::finish_session(client, server).await;
        result.unwrap();
        assert!(destination.parent().unwrap().is_dir());
        assert!(std::fs::symlink_metadata(&selected).is_err());
        assert_eq!(identity(&target), originals[1]);
        assert_eq!(std::fs::read(&target).unwrap(), b"SOURCE DATA");
        assert_eq!(std::fs::read(&destination).unwrap(), b"SOURCE DATA");
    }

    #[cfg(unix)]
    async fn execute_hardlink_fixture(
        source: std::path::PathBuf,
        destination: std::path::PathBuf,
        config: SyncConfig,
    ) -> Result<SyncStats> {
        let operation = if config.dry_run {
            sy::protocol::Operation::PreviewPush
        } else {
            sy::protocol::Operation::Push
        };
        let (client, server) =
            super::super::hardlink_tests::remote_session(operation, &destination).await;
        let result = execute_with_handle(
            &source,
            &destination,
            client.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await;
        super::super::hardlink_tests::finish_session(client, server).await;
        result
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_create_and_quick_equal_repair_use_new_file_metadata() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        for (missing, permissions) in [("a", false), ("b", false), ("b", true)] {
            let source = TempDir::new().unwrap();
            let destination = TempDir::new().unwrap();
            std::fs::write(source.path().join("a"), b"SOURCE").unwrap();
            std::fs::set_permissions(
                source.path().join("a"),
                std::fs::Permissions::from_mode(0o640),
            )
            .unwrap();
            std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
            let existing = if missing == "a" { "b" } else { "a" };
            std::fs::write(destination.path().join(existing), b"OLDOLD").unwrap();
            std::fs::set_permissions(
                destination.path().join(existing),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            let time = filetime::FileTime::from_last_modification_time(
                &std::fs::metadata(source.path().join(existing)).unwrap(),
            );
            filetime::set_file_mtime(destination.path().join(existing), time).unwrap();
            let mut config = supported_config();
            config.preserve.hardlinks = true;
            config.preserve.permissions = permissions;
            let stats = execute_hardlink_fixture(
                source.path().to_path_buf(),
                destination.path().to_path_buf(),
                config,
            )
            .await
            .unwrap();
            assert_eq!(stats.bytes_transferred, 6);
            assert_eq!(stats.files_created, 1);
            assert_eq!(stats.files_updated, 1);
            let a = std::fs::metadata(destination.path().join("a")).unwrap();
            let b = std::fs::metadata(destination.path().join("b")).unwrap();
            assert_eq!(a.ino(), b.ino());
            assert_eq!(a.mode() & 0o777, 0o640);
            assert_eq!(
                std::fs::read(destination.path().join("b")).unwrap(),
                b"SOURCE"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn destination_alias_deletion() {
        super::super::hardlink_tests::assert_destination_alias_deletion(execute_hardlink_fixture)
            .await;
    }
    use crate::engine::compression::CompressionDetection;
    use crate::filter::FilterEngine;
    use crate::sync::DeleteMode;
    use futures::stream;
    use std::path::PathBuf;
    use sy::engine::controller::{preflight_sync, ControllerError};
    use sy::engine::delete_plan::{DeleteLimit, DeletePolicy};
    use sy::engine::domain::{Entry, RelativePath, Timestamp};
    use sy::engine::planner::ComparisonPolicy;
    use sy::engine::reconcile::{BoxError, EngineError, EntryStream, Side};
    use sy::remote::runtime::{ClientRemoteSession, IncomingRequest, ServerRemoteSession};
    use tempfile::TempDir;

    fn supported_config() -> SyncConfig {
        let mut config = SyncConfig::test_default();
        config.max_concurrent = 2;
        config
    }

    fn sized_file_entry(value: &str, size: u64) -> Entry {
        let mut entry = Entry::file(
            RelativePath::new(PathBuf::from(value)).unwrap(),
            size,
            Timestamp::UNIX_EPOCH,
        );
        entry.unix_mode = Some(0o644);
        entry
    }

    fn file_entry(value: &str) -> Entry {
        sized_file_entry(value, 1)
    }

    /// --remove-source-files over v3: transferred files move; quick-check
    /// unchanged files stay at source because quick-check parity alone cannot
    /// authorize source removal without strong content verification.
    /// The destination keeps every byte and directories stay.
    #[tokio::test]
    async fn remove_source_files_moves_committed_and_unchanged_entries() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::create_dir(source_root.path().join("keep-dir")).unwrap();
        std::fs::write(source_root.path().join("keep-dir/inner"), b"inner").unwrap();
        std::fs::write(source_root.path().join("created"), b"new").unwrap();
        // Different lengths force an Update under the quick check on any
        // filesystem mtime granularity.
        std::fs::write(source_root.path().join("updated"), b"updated-new-value").unwrap();
        // Unchanged file: identical size and mtime means quick comparison skips.
        let unchanged = source_root.path().join("unchanged");
        std::fs::write(&unchanged, b"same").unwrap();
        let dest_unchanged = destination_root.path().join("unchanged");
        std::fs::write(&dest_unchanged, b"same").unwrap();
        let metadata = std::fs::metadata(&unchanged).unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(&metadata);
        filetime::set_file_times(&dest_unchanged, mtime, mtime).unwrap();
        std::fs::write(destination_root.path().join("updated"), b"old").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.remove_source_files = true;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        server.await.unwrap().unwrap();
        assert_eq!(stats.files_created, 2, "created + inner");
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_skipped, 1);
        // Every moved byte is present at the destination.
        assert_eq!(
            std::fs::read(destination_root.path().join("created")).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("updated")).unwrap(),
            b"updated-new-value"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("unchanged")).unwrap(),
            b"same"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("keep-dir/inner")).unwrap(),
            b"inner"
        );
        // Transferred sources moved; quick-check unchanged file kept; empty directory remains.
        assert!(!source_root.path().join("created").exists());
        assert!(!source_root.path().join("updated").exists());
        assert!(
            source_root.path().join("unchanged").exists(),
            "quick-check equality alone must not authorize source removal"
        );
        assert!(!source_root.path().join("keep-dir/inner").exists());
        assert!(source_root.path().join("keep-dir").is_dir());
    }

    /// --remove-source-files with --checksum: unchanged files WITH verified content
    /// parity produce a VerifiedExistingDestinationReceipt and move.
    #[tokio::test]
    async fn remove_source_files_with_checksum_moves_content_verified_unchanged_entries() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::create_dir(source_root.path().join("keep-dir")).unwrap();
        std::fs::write(source_root.path().join("keep-dir/inner"), b"inner").unwrap();
        std::fs::write(source_root.path().join("created"), b"new").unwrap();
        std::fs::write(source_root.path().join("updated"), b"updated-new-value").unwrap();
        let unchanged = source_root.path().join("unchanged");
        std::fs::write(&unchanged, b"same").unwrap();
        let dest_unchanged = destination_root.path().join("unchanged");
        std::fs::write(&dest_unchanged, b"same").unwrap();
        let metadata = std::fs::metadata(&unchanged).unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(&metadata);
        filetime::set_file_times(&dest_unchanged, mtime, mtime).unwrap();
        std::fs::write(destination_root.path().join("updated"), b"old").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.remove_source_files = true;
        config.comparison.checksum = true;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        server.await.unwrap().unwrap();
        assert_eq!(stats.files_created, 2, "created + inner");
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_skipped, 1);

        assert_eq!(
            std::fs::read(destination_root.path().join("created")).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("updated")).unwrap(),
            b"updated-new-value"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("unchanged")).unwrap(),
            b"same"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("keep-dir/inner")).unwrap(),
            b"inner"
        );

        // Sources moved: content-verified unchanged file moved because it had a verified receipt.
        assert!(!source_root.path().join("created").exists());
        assert!(!source_root.path().join("updated").exists());
        assert!(!source_root.path().join("unchanged").exists());
        assert!(!source_root.path().join("keep-dir/inner").exists());
        assert!(source_root.path().join("keep-dir").is_dir());
    }

    /// --backup over v3: replaced and deleted destination files are preserved
    /// through server-side copies beneath the destination root; the suffixed
    /// backup replaces nothing (an existing backup is overwritten) and
    /// directory structure is preserved under --backup-dir.
    #[cfg(unix)]
    #[tokio::test]
    async fn backup_preserves_replaced_and_deleted_files_over_v3() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        // Different lengths force an Update under the quick check even on
        // filesystems whose mtime granularity could match the pair.
        std::fs::write(source_root.path().join("updated"), b"new-value-longer").unwrap();
        std::fs::write(destination_root.path().join("updated"), b"old-value").unwrap();
        std::fs::create_dir(destination_root.path().join("sub")).unwrap();
        std::fs::write(destination_root.path().join("sub/gone"), b"gone-content").unwrap();
        std::fs::write(source_root.path().join("fresh"), b"fresh").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.backup = Some(sy::engine::backup::BackupMode::Simple);
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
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
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.files_updated, 1);
        // Only sub/gone was removed. Its backup retains sub, so an issued
        // directory-removal request must not inflate confirmed deletions.
        assert_eq!(stats.files_deleted, 1);
        // New destination contents.
        assert_eq!(
            std::fs::read(destination_root.path().join("updated")).unwrap(),
            b"new-value-longer"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("fresh")).unwrap(),
            b"fresh"
        );
        assert!(!destination_root.path().join("sub/gone").exists());
        // Backups preserved the old bytes with the suffix. The directory
        // holding a deletion's backup survives (it is no longer empty).
        assert_eq!(
            std::fs::read(destination_root.path().join("updated~")).unwrap(),
            b"old-value"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("sub/gone~")).unwrap(),
            b"gone-content"
        );
        assert!(destination_root.path().join("sub").is_dir());
    }

    /// Exercise the CLI adapter through the compiled whole-group server:
    /// population occurs once and removals follow exact final group proof.
    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_group_shares_one_transfer_and_removes_sources_over_v3() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("first"), b"shared-bytes").unwrap();
        std::fs::hard_link(
            source_root.path().join("first"),
            source_root.path().join("second"),
        )
        .unwrap();

        let (session, server) = super::super::hardlink_tests::remote_session(
            sy::protocol::Operation::Push,
            destination_root.path(),
        )
        .await;
        let mut config = supported_config();
        config.preserve.hardlinks = true;
        config.remove_source_files = true;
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
        assert!(!source_root.path().join("first").exists());
        assert!(!source_root.path().join("second").exists());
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

    /// -X/--preserve-xattrs over v3: the local source's attributes are mirrored
    /// onto the remote destination after each committed mutation, and a second
    /// pass removes destination attributes the source no longer carries.
    #[cfg(unix)]
    #[tokio::test]
    async fn xattrs_are_mirrored_and_stale_values_removed_over_push() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-e2e";
        let stale = "user.sy-stale";
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"one").unwrap();
        xattr::set(&source_file, name, b"first").unwrap();
        xattr::set(&source_file, stale, b"gone").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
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
        let destination_file = destination_root.path().join("file");
        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"first".to_vec())
        );
        assert_eq!(
            xattr::get(&destination_file, stale).unwrap(),
            Some(b"gone".to_vec())
        );

        // Second pass: the source drops the stale attribute and changes
        // content, so the mirror must clear the destination's stale value.
        std::fs::write(&source_file, b"one-two").unwrap();
        xattr::remove(&source_file, stale).unwrap();
        xattr::set(&source_file, name, b"second").unwrap();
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
            Some(b"second".to_vec())
        );
        assert!(xattr::get(&destination_file, stale).unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quick_unchanged_push_xattrs_retain_unequal_destination_payload_and_finalize_directories(
    ) {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let name = "user.sy-unchanged-push";
        let stale = "user.sy-stale-push";
        std::fs::create_dir(source_root.path().join("dir")).unwrap();
        std::fs::write(source_root.path().join("file"), b"same").unwrap();
        xattr::set(source_root.path().join("file"), name, b"source-file").unwrap();
        xattr::set(source_root.path().join("dir"), name, b"source-dir").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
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

        let destination_file = destination_root.path().join("file");
        let destination_dir = destination_root.path().join("dir");
        xattr::set(&destination_file, name, b"wrong").unwrap();
        xattr::set(&destination_file, stale, b"remove").unwrap();
        // Quick equality is deliberately weaker than byte equality. This
        // preservation pass must not replace the remote payload from source.
        std::fs::write(&destination_file, b"DEST").unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(
            &std::fs::metadata(source_root.path().join("file")).unwrap(),
        );
        filetime::set_file_mtime(&destination_file, mtime).unwrap();
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(&destination_file).unwrap().ino();
        xattr::remove(source_root.path().join("dir"), name).unwrap();
        xattr::set(&destination_dir, name, b"remove-dir").unwrap();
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
        assert_eq!(
            xattr::get(&destination_file, name).unwrap(),
            Some(b"source-file".to_vec())
        );
        assert!(xattr::get(&destination_file, stale).unwrap().is_none());
        assert!(xattr::get(&destination_dir, name).unwrap().is_none());
        assert_eq!(std::fs::read(&destination_file).unwrap(), b"DEST");
        assert_eq!(std::fs::metadata(&destination_file).unwrap().ino(), inode);
        assert_eq!(stats.bytes_transferred, 0);
        assert_eq!(stats.files_updated, 0);
    }

    /// -A/--preserve-acls over v3: the local source's list is mirrored onto
    /// the remote destination after each committed mutation, and dropping the
    /// source list clears the destination.
    #[cfg(all(unix, feature = "acl"))]
    #[tokio::test]
    async fn acls_are_mirrored_and_cleared_over_push() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let source_file = source_root.path().join("file");
        std::fs::write(&source_file, b"one").unwrap();
        // Capture the untouched base list first so the second pass can
        // restore it exactly (empty on macOS, mode entries on Linux).
        let base_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        // Plant one named entry on top of the file's current list (on Linux
        // that keeps the required base entries, so one shape works on both
        // data-plane platforms).
        let uid = unsafe { libc::getuid() };
        let mut planted = exacl::getfacl(&source_file, None).unwrap();
        planted.push(exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(&[&source_file], &planted, None).unwrap();
        let first_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        assert!(!first_text.is_empty());

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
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
        let destination_file = destination_root.path().join("file");
        let mirrored = exacl::to_string(&exacl::getfacl(&destination_file, None).unwrap()).unwrap();
        assert_eq!(mirrored, first_text);

        // Second pass: the source drops the named entry and changes content,
        // so the mirror must clear the destination back to the base list.
        std::fs::write(&source_file, b"one-two").unwrap();
        let base = exacl::from_str(&base_text).unwrap();
        exacl::setfacl(&[&source_file], &base, None).unwrap();
        let second_text = exacl::to_string(&exacl::getfacl(&source_file, None).unwrap()).unwrap();
        assert_eq!(second_text, base_text);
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
        let cleared = exacl::to_string(&exacl::getfacl(&destination_file, None).unwrap()).unwrap();
        assert_eq!(cleared, second_text);
        assert_ne!(cleared, first_text);
    }

    /// -F/--preserve-flags over v3: the local source's flag word is mirrored
    /// onto the remote destination after each committed mutation, and
    /// clearing the source word clears the destination (macOS only; other
    /// platforms refuse `-F` up front).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn bsd_flags_are_mirrored_and_cleared_over_push() {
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
        // UF_NODUMP is visible in st_flags and inert for the test itself.
        set_flags(&source_file, 0x1);
        assert_eq!(std::fs::metadata(&source_file).unwrap().st_flags(), 0x1);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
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
        let destination_file = destination_root.path().join("file");
        assert_eq!(
            std::fs::metadata(&destination_file).unwrap().st_flags(),
            0x1
        );

        // Second pass: content change plus cleared flags must clear the
        // destination word.
        std::fs::write(&source_file, b"one-two").unwrap();
        set_flags(&source_file, 0);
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
        assert_eq!(std::fs::metadata(&destination_file).unwrap().st_flags(), 0);
    }

    /// -z/--compress transfers compressible file bytes as zstd-compressed
    /// Data chunks; the server decompresses, reconstructs, BLAKE3-verifies,
    /// and commits identical bytes.
    #[cfg(unix)]
    #[tokio::test]
    async fn compressed_transfer_round_trips_over_v3() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        // Highly compressible content spanning several chunks.
        let mut payload = Vec::new();
        for i in 0..4 {
            payload.extend_from_slice(format!("chunk {i}: ").repeat(20_000).as_bytes());
        }
        std::fs::write(source_root.path().join("compressible"), &payload).unwrap();

        // Destination scan, source scan (local), one file transfer.
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.compression_detection = CompressionDetection::Always;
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
        assert_eq!(stats.files_created, 1);
        assert_eq!(
            std::fs::read(destination_root.path().join("compressible")).unwrap(),
            payload
        );
    }

    #[tokio::test]
    async fn filtered_source_error_aborts_preflight_before_delete_plan() {
        let mut filter = FilterEngine::new();
        filter.add_exclude("*.tmp").unwrap();
        let source_items: Vec<std::result::Result<Entry, BoxError>> = vec![
            Ok(file_entry("skip.tmp")),
            Err(Box::new(std::io::Error::other("source scan failed"))),
        ];
        let source = EntryStream::new(stream::iter(source_items));
        let destination = EntryStream::new(stream::iter(vec![Ok::<Entry, BoxError>(file_entry(
            "remove",
        ))]));
        let delete_filter = filter.clone();
        let fixture = tempfile::tempdir().unwrap();
        let rooted = sy::rooted_fs::RootedFs::open(fixture.path().into())
            .await
            .unwrap();
        let (_bound, namespace) = sy::rooted_fs::operand::DestinationRoot::Present(rooted)
            .with_namespace_qualification()
            .await
            .unwrap();

        let result = preflight_sync(
            filtered_source_stream(source, filter),
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&namespace),
            move |entry| delete_filter.should_include(entry.path.as_path(), entry.is_directory()),
        )
        .await;

        assert!(matches!(
            result,
            Err(ControllerError::Reconcile(EngineError::Endpoint {
                side: Side::Source,
                ..
            }))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn absolute_delete_limit_rejects_before_mutation_requests() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(destination_root.path().join("first"), b"first").unwrap();
        std::fs::write(destination_root.path().join("second"), b"second").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move { scan.serve(incoming).await.map_err(|error| error.to_string()) });
                    }
                    _ => panic!("absolute delete limit emitted a mutation-capable request before preflight rejection"),
                }
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Count(1),
            force: false,
        };
        let error = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap_err();

        drop(session);
        server.await.unwrap();
        assert!(matches!(
            error,
            SyncError::DeletionCountExceeded {
                delete_candidates: 2,
                limit: 1,
            }
        ));
        assert!(destination_root.path().join("first").exists());
        assert!(destination_root.path().join("second").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn absolute_delete_limit_allows_exact_boundary() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(destination_root.path().join("first"), b"first").unwrap();
        std::fs::write(destination_root.path().join("second"), b"second").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let mut mutations = 0_usize;
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::Mutation(incoming) => {
                        mutations += 1;
                        session
                            .mutation_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    _ => panic!("unexpected absolute delete limit request"),
                }
            }
            mutations
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Count(2),
            force: false,
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        assert_eq!(server.await.unwrap(), 2);
        assert_eq!(stats.files_deleted, 2);
        assert!(!destination_root.path().join("first").exists());
        assert!(!destination_root.path().join("second").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gitignore_scoped_delete_protects_ignored_destination_entries() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        // Source is a repository whose rules ignore build artifacts. `.git`
        // is a worktree pointer file: repository detection sees it, the
        // walker's `.git` name filter excludes it, and no repository
        // internals enter the transfer plan.
        std::fs::create_dir(source_root.path().join(".git")).unwrap();
        std::fs::write(source_root.path().join(".gitignore"), b"*.log\n").unwrap();
        std::fs::write(source_root.path().join("keep.txt"), b"keep").unwrap();

        let ignored_dir = destination_root.path().join("cache");
        std::fs::create_dir(&ignored_dir).unwrap();
        std::fs::write(ignored_dir.join("stale.log"), b"log").unwrap();
        std::fs::write(destination_root.path().join("stray.log"), b"log").unwrap();
        std::fs::write(destination_root.path().join("remove-me.txt"), b"x").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let mut mutations = 0_usize;
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::File(incoming) => {
                        session
                            .file_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    IncomingRequest::Mutation(incoming) => {
                        mutations += 1;
                        session
                            .mutation_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    _ => panic!("unexpected gitignore-scoped v3 adapter request kind"),
                }
            }
            mutations
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
        let scan_options = ScanOptions {
            respect_gitignore: true,
            include_git_dir: false,
            ..ScanOptions::default()
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            scan_options,
        )
        .await
        .unwrap();

        // One deletion (remove-me.txt) plus creates (.gitignore, keep.txt).
        drop(session);
        assert_eq!(server.await.unwrap(), 1);
        assert_eq!(stats.files_deleted, 1);
        assert!(
            ignored_dir.join("stale.log").exists(),
            "ignored destination subtree must survive deletion"
        );
        assert!(
            destination_root.path().join("stray.log").exists(),
            "ignored destination file must survive deletion"
        );
        assert!(!destination_root.path().join("remove-me.txt").exists());
        assert_eq!(stats.files_created, 2, ".gitignore and keep.txt");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gitignore_delete_limit_denominator_excludes_ignored_entries() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::create_dir(source_root.path().join(".git")).unwrap();
        std::fs::write(source_root.path().join(".gitignore"), b"*.log\n").unwrap();

        // A matched pair (eligible but never a candidate), two ignored
        // strays, and one deletable file. With ignored entries excluded,
        // one candidate over two eligible entries is 50% and passes; without
        // exclusion three candidates over four eligible entries is 75% and
        // the same limit rejects. The matched entry makes the denominator
        // observable.
        std::fs::write(source_root.path().join("keep.txt"), b"keep").unwrap();
        std::fs::write(destination_root.path().join("keep.txt"), b"keep").unwrap();
        // Identical mtimes make the matched pair a quick-compare skip, so
        // the request sequence stays deterministic: scan, create, delete.
        let matched_mtime = std::time::SystemTime::UNIX_EPOCH;
        let times = std::fs::FileTimes::new().set_modified(matched_mtime);
        std::fs::File::options()
            .write(true)
            .open(source_root.path().join("keep.txt"))
            .unwrap()
            .set_times(times)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(destination_root.path().join("keep.txt"))
            .unwrap()
            .set_times(times)
            .unwrap();
        std::fs::write(destination_root.path().join("a.log"), b"a").unwrap();
        std::fs::write(destination_root.path().join("b.log"), b"b").unwrap();
        std::fs::write(destination_root.path().join("c.txt"), b"c").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let mut mutations = 0_usize;
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::File(incoming) => {
                        session
                            .file_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    IncomingRequest::Mutation(incoming) => {
                        mutations += 1;
                        session
                            .mutation_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    _ => panic!("unexpected gitignore limit v3 adapter request"),
                }
            }
            mutations
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.delete = DeleteMode::Enabled {
            // 50% of 1 eligible candidate: the lone deletable file passes;
            // without ignored-entry exclusion the denominator would be 3
            // and the same deletion would exceed the threshold.
            limit: DeleteLimit::Percentage(50),
            force: false,
        };
        let scan_options = ScanOptions {
            respect_gitignore: true,
            include_git_dir: false,
            ..ScanOptions::default()
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            scan_options,
        )
        .await
        .unwrap();

        // Only delete c.txt is a mutation request; file population is separate.
        drop(session);
        assert_eq!(server.await.unwrap(), 1);
        assert_eq!(stats.files_deleted, 1);
        assert!(!destination_root.path().join("c.txt").exists());
        assert!(destination_root.path().join("a.log").exists());
        assert!(destination_root.path().join("b.log").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filtered_delete_preserves_excluded_subtree_and_removes_in_scope_entry() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let excluded = destination_root.path().join("excluded");
        std::fs::create_dir(&excluded).unwrap();
        std::fs::write(excluded.join("keep"), b"keep").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"remove").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.filter_engine.add_exclude("excluded/").unwrap();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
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
        assert_eq!(stats.files_deleted, 1);
        assert!(excluded.join("keep").exists());
        assert!(!destination_root.path().join("remove").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dirs_delete_preserves_deeper_destination_subtree() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let protected = destination_root.path().join("protected");
        std::fs::create_dir(&protected).unwrap();
        std::fs::write(protected.join("keep"), b"keep").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"remove").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.dirs = true;
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
        let scan_options = ScanOptions {
            dirs_only: true,
            ..ScanOptions::default()
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            scan_options,
        )
        .await
        .unwrap();

        super::super::hardlink_tests::finish_session(session, server).await;
        assert_eq!(stats.files_deleted, 1);
        assert!(protected.join("keep").exists());
        assert!(!destination_root.path().join("remove").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exclude_vcs_delete_preserves_git_subtree() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        let git_dir = destination_root.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::write(git_dir.join("config"), b"keep").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"remove").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
        let scan_options = ScanOptions {
            include_git_dir: false,
            ..ScanOptions::default()
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            scan_options,
        )
        .await
        .unwrap();

        super::super::hardlink_tests::finish_session(session, server).await;
        assert_eq!(stats.files_deleted, 1);
        assert!(git_dir.join("config").exists());
        assert!(!destination_root.path().join("remove").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn size_selection_skips_semantic_work_without_hiding_source_from_delete() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("large"), b"hello world!").unwrap();
        std::fs::write(source_root.path().join("small"), b"hi").unwrap();
        std::fs::write(destination_root.path().join("small"), b"OLD!").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"x").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.min_size = Some(10);
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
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
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.files_deleted, 1);
        assert_eq!(
            std::fs::read(destination_root.path().join("large")).unwrap(),
            b"hello world!"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("small")).unwrap(),
            b"OLD!"
        );
        assert!(!destination_root.path().join("remove").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_only_skips_missing_source_entries_and_updates_matches() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("matched"), b"new").unwrap();
        std::fs::write(source_root.path().join("missing"), b"missing").unwrap();
        std::fs::write(destination_root.path().join("matched"), b"older").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.existing = true;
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
        assert_eq!(stats.files_created, 0);
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_skipped, 1);
        assert!(!destination_root.path().join("missing").exists());
        assert_eq!(
            std::fs::read(destination_root.path().join("matched")).unwrap(),
            b"new"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dry_run_previews_remote_push_without_mutation_requests() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("create"), b"create").unwrap();
        std::fs::write(source_root.path().join("update"), b"new-value").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"remove").unwrap();
        std::fs::write(destination_root.path().join("update"), b"old").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    _ => panic!("dry-run emitted a mutation-capable v3 request"),
                }
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.dry_run = true;
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        server.await.unwrap();
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_deleted, 1);
        assert_eq!(stats.bytes_would_add, 6);
        assert_eq!(stats.bytes_would_change, 9);
        assert!(!destination_root.path().join("create").exists());
        assert_eq!(
            std::fs::read(destination_root.path().join("update")).unwrap(),
            b"old"
        );
        assert!(destination_root.path().join("remove").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checksum_mode_hashes_matches_and_transfers_only_changed_content() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("equal"), b"same").unwrap();
        std::fs::write(destination_root.path().join("equal"), b"same").unwrap();
        std::fs::write(source_root.path().join("changed"), b"new!").unwrap();
        std::fs::write(destination_root.path().join("changed"), b"old!").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let mut hashes = 0;
            let mut files = 0;
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::Hash(incoming) => {
                        hashes += 1;
                        let hash = session.hash_handler().unwrap();
                        tasks.spawn(async move {
                            hash.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::File(incoming) => {
                        files += 1;
                        let file = session.file_handler().unwrap();
                        tasks.spawn(async move {
                            file.serve(incoming)
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        });
                    }
                    _ => panic!("unexpected checksum v3 adapter request"),
                }
            }
            while let Some(joined) = tasks.join_next().await {
                joined.unwrap().unwrap();
            }
            (hashes, files)
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.comparison.checksum = true;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        assert_eq!(server.await.unwrap(), (2, 1));
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_skipped, 1);
        assert_eq!(
            std::fs::read(destination_root.path().join("equal")).unwrap(),
            b"same"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("changed")).unwrap(),
            b"new!"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checksum_dry_run_hashes_but_emits_no_mutation_request() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("changed"), b"new!").unwrap();
        std::fs::write(destination_root.path().join("changed"), b"old!").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::Hash(incoming) => {
                        let hash = session.hash_handler().unwrap();
                        tasks.spawn(async move {
                            hash.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    _ => panic!("checksum dry-run emitted a mutation-capable request"),
                }
            }
            while let Some(joined) = tasks.join_next().await {
                joined.unwrap().unwrap();
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.comparison.checksum = true;
        config.dry_run = true;
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        server.await.unwrap();
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.bytes_would_change, 4);
        assert_eq!(
            std::fs::read(destination_root.path().join("changed")).unwrap(),
            b"old!"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn adapter_executes_real_v3_runtime_and_maps_stats() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("new"), b"new").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let config = supported_config();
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
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.files_updated, 0);
        assert_eq!(stats.bytes_transferred, 3);
        assert_eq!(
            std::fs::read(destination_root.path().join("new")).unwrap(),
            b"new"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn diff_mode_dry_run_emits_per_operation_detail() {
        let source_root = TempDir::new().unwrap();
        let destination_root = TempDir::new().unwrap();
        std::fs::write(source_root.path().join("create"), b"create-me").unwrap();
        std::fs::write(source_root.path().join("update"), b"new-value").unwrap();
        std::fs::write(destination_root.path().join("remove"), b"remove-me").unwrap();
        std::fs::write(destination_root.path().join("update"), b"old").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    _ => panic!("diff-mode dry-run must not emit mutation requests"),
                }
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            sy::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let mut config = supported_config();
        config.dry_run = true;
        config.diff_mode = true;
        config.delete = DeleteMode::Enabled {
            limit: DeleteLimit::Percentage(100),
            force: false,
        };

        // Diff detail lines go through tracing::info!; the structured preview
        // stats are asserted directly, and the emitted lines are covered by
        // the CLI dry-run diff end-to-end test where a real subscriber is
        // initialized from CLI flags.
        let stats = execute_with_handle(
            source_root.path(),
            destination_root.path(),
            session.request_handle(),
            &config,
            ScanOptions::default(),
        )
        .await
        .unwrap();

        drop(session);
        server.await.unwrap();
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.files_updated, 1);
        assert_eq!(stats.files_deleted, 1);
        assert_eq!(stats.bytes_would_add, 9);
        assert_eq!(stats.bytes_would_change, 9);
        assert!(!destination_root.path().join("create").exists());
        assert!(destination_root.path().join("remove").exists());
    }
}
