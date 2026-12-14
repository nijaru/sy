//! v0.5 sync session orchestration.
//!
//! Local, push, and pull entry points use the shared ordered controller;
//! remote sessions carry endpoint operations over the v3 protocol.

use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::Endpoint;
use crate::error::{Result, SyncError};
use crate::sync::config::SyncConfig;
use crate::sync::scanner::ScanOptions;
use crate::sync::stats::SyncStats;
use crate::sync::verification::{Difference, VerificationResult};
use std::path::{Path, PathBuf};
use std::time::Instant;
use sy::engine::domain::{Entry, EntryKind, SyncScope};
use sy::engine::reconcile::{EngineError, OrderedReconciler, ReconcileItem};

/// Endpoint description used for top-level strategy dispatch.
pub enum EndpointPair {
    Local(Box<dyn Endpoint>),
    Ssh {
        host: String,
        user: Option<String>,
        operand: PathBuf,
    },
}

impl EndpointPair {
    pub fn from_sync_path(path: &crate::path::SyncPath) -> Result<Self> {
        match path {
            crate::path::SyncPath::Local { path, .. } => {
                Ok(Self::Local(Box::new(LocalEndpoint::new(path.clone()))))
            }
            crate::path::SyncPath::Remote {
                host, user, path, ..
            } => Ok(Self::Ssh {
                host: host.clone(),
                user: user.clone(),
                operand: path.clone(),
            }),
            crate::path::SyncPath::S3 { .. } | crate::path::SyncPath::Gcs { .. } => Err(
                SyncError::Config("S3/GCS endpoints not yet supported".to_string()),
            ),
        }
    }

    /// Operator operand until direction-specific binding captures its root FD.
    pub fn path(&self) -> &Path {
        match self {
            Self::Local(endpoint) => endpoint.root(),
            Self::Ssh { operand, .. } => operand,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    pub fn as_endpoint(&self) -> Option<&dyn Endpoint> {
        match self {
            Self::Local(endpoint) => Some(endpoint.as_ref()),
            Self::Ssh { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStrategy {
    DirectLocal,
    StreamingPush,
    StreamingPull,
    RemoteToRemote,
    ObjectStore,
}

impl std::fmt::Display for SyncStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DirectLocal => f.write_str("local"),
            Self::StreamingPush => f.write_str("SSH push"),
            Self::StreamingPull => f.write_str("SSH pull"),
            Self::RemoteToRemote => f.write_str("remote-to-remote"),
            Self::ObjectStore => f.write_str("object store"),
        }
    }
}

/// PUSH retains classification and operator provenance separately from each
/// run's child observations. Failed acquisition never retries a new pathname.
#[cfg(any(feature = "ssh", all(test, unix)))]
enum PushSource {
    Unacquired,
    Captured(sy::rooted_fs::operand::BoundSource),
    Terminal,
}

/// Acquisition failure/cancellation is terminal: another call must never
/// recapture a replacement at the operator spelling.
enum LocalSource {
    Unacquired,
    Captured(sy::endpoint::source_root::SourceRoot),
    Terminal,
}

pub struct SyncSession {
    source: EndpointPair,
    dest: EndpointPair,
    config: SyncConfig,
    scan_options: ScanOptions,
    scope: SyncScope,
    copied_directory: Option<super::selected::CopiedDirectory>,
    source_contents: bool,
    local_source: tokio::sync::Mutex<LocalSource>,
    #[cfg(any(feature = "ssh", all(test, unix)))]
    push_source: tokio::sync::Mutex<PushSource>,
}

#[cfg(unix)]
fn destination_driven_requested() -> bool {
    std::env::var("SY_DESTINATION_DRIVEN").is_ok_and(|value| value == "1")
}

impl SyncSession {
    pub fn new(source: EndpointPair, dest: EndpointPair, config: SyncConfig) -> Self {
        Self {
            source,
            dest,
            config,
            scan_options: ScanOptions::default(),
            scope: SyncScope::Tree,
            copied_directory: None,
            source_contents: true,
            local_source: tokio::sync::Mutex::new(LocalSource::Unacquired),
            #[cfg(any(feature = "ssh", all(test, unix)))]
            push_source: tokio::sync::Mutex::new(PushSource::Unacquired),
        }
    }

    /// Bind user operands once for both synchronization and verification.
    pub async fn for_local_paths(
        source: &Path,
        destination: &Path,
        contents: bool,
        config: SyncConfig,
    ) -> Result<Self> {
        let (source, destination, scope, copied) = super::selected::resolve(
            source.to_path_buf(),
            destination.to_path_buf(),
            contents,
            config.preserve.symlink_mode,
        )
        .await?;
        let mut session = Self::new(
            EndpointPair::Local(Box::new(LocalEndpoint::new(source.path().to_path_buf()))),
            EndpointPair::Local(Box::new(LocalEndpoint::new(destination))),
            config,
        );
        session.scope = scope;
        session.copied_directory = copied;
        session.local_source = tokio::sync::Mutex::new(LocalSource::Captured(source));
        Ok(session)
    }

    pub fn with_source_contents(mut self, contents: bool) -> Self {
        self.source_contents = contents;
        self
    }

    pub fn with_scan_options(mut self, scan_options: ScanOptions) -> Self {
        self.scan_options = scan_options;
        self
    }

    pub fn select_strategy(&self) -> SyncStrategy {
        match (&self.source, &self.dest) {
            (EndpointPair::Local(_), EndpointPair::Local(_)) => SyncStrategy::DirectLocal,
            (EndpointPair::Local(_), EndpointPair::Ssh { .. }) => SyncStrategy::StreamingPush,
            (EndpointPair::Ssh { .. }, EndpointPair::Local(_)) => SyncStrategy::StreamingPull,
            (EndpointPair::Ssh { .. }, EndpointPair::Ssh { .. }) => SyncStrategy::RemoteToRemote,
        }
    }

    pub async fn sync(&self) -> Result<SyncStats> {
        self.config.validate_execution_options()?;
        let strategy = self.select_strategy();
        tracing::info!(?strategy, "selected sync strategy");
        #[cfg(unix)]
        if destination_driven_requested() {
            match strategy {
                SyncStrategy::StreamingPull => return self.destination_driven_pull().await,
                SyncStrategy::StreamingPush => return self.destination_driven_push().await,
                _ => {}
            }
        }
        match strategy {
            SyncStrategy::DirectLocal => self.direct_local().await,
            SyncStrategy::StreamingPush => self.streaming_push().await,
            SyncStrategy::StreamingPull => self.streaming_pull().await,
            SyncStrategy::RemoteToRemote => Err(SyncError::Config(
                "remote-to-remote SSH sync is not supported".to_string(),
            )),
            SyncStrategy::ObjectStore => Err(SyncError::Config(
                "object-store sync is not implemented".to_string(),
            )),
        }
    }

    async fn acquire_local_source(
        &self,
        owner: &mut LocalSource,
    ) -> Result<(
        sy::endpoint::source_root::SourceRoot,
        sy::endpoint::source_root::SourceRunAttempt,
    )> {
        use sy::endpoint::local::map_source_rooted_fs_error;
        use sy::endpoint::source_root::SourceRoot;
        let retained_attempt = match &*owner {
            LocalSource::Captured(original) => {
                Some(original.attempt().map_err(map_source_rooted_fs_error)?)
            }
            LocalSource::Unacquired => None,
            LocalSource::Terminal => {
                return Err(super::policy::map_io(
                    sy::rooted_fs::RootedFsError::SourceRunTerminal,
                ))
            }
        };
        // Set the irreversible state and arm the old owner's nonblocking
        // cutoff BEFORE any acquisition/replay await. Drop cannot join native
        // work; it denies reuse of an interrupted acquisition.
        let previous = std::mem::replace(owner, LocalSource::Terminal);
        let source = match previous {
            LocalSource::Captured(original) => original.begin_run().await,
            LocalSource::Unacquired => SourceRoot::open(self.source.path().to_path_buf()).await,
            LocalSource::Terminal => unreachable!("terminal source rejected before acquisition"),
        }
        .map_err(map_source_rooted_fs_error)?;
        let attempt = source.attempt().map_err(map_source_rooted_fs_error)?;
        *owner = LocalSource::Captured(source.clone());
        if let Some(retained_attempt) = retained_attempt {
            retained_attempt.finish();
        }
        Ok((source, attempt))
    }

    #[cfg(test)]
    async fn local_source(&self) -> Result<sy::endpoint::source_root::SourceRoot> {
        let mut owner = self.local_source.lock().await;
        let (source, attempt) = self.acquire_local_source(&mut owner).await?;
        attempt.finish();
        Ok(source)
    }

    async fn direct_local(&self) -> Result<SyncStats> {
        // Serialize acquisition, execution and drain.
        let mut owner = self.local_source.lock().await;
        let (source, attempt) = self.acquire_local_source(&mut owner).await?;
        #[cfg(unix)]
        if destination_driven_requested() {
            let result = self.destination_driven_local(source.clone()).await;
            if result.is_err() {
                let _ = source.retire_failed_run(false).await;
            }
            attempt.finish();
            return result;
        }
        // Preflight closes both producers; execute_until joins the controller,
        // native workers and removal owner. Composite errors remain intact.
        let result = super::local::run_acquired(
            source.clone(),
            self.dest.path(),
            self.copied_directory.as_ref(),
            &self.config,
            self.scan_options,
            self.scope.clone(),
        )
        .await;
        if result.is_err() {
            // A failed one-shot run never authorizes reuse of its observations.
            let _ = source.retire_failed_run(false).await;
        }
        attempt.finish();
        result
    }

    #[cfg(unix)]
    fn validate_destination_driven(&self) -> Result<()> {
        use crate::cli::SymlinkMode;
        if self.scope != SyncScope::Tree {
            return Err(SyncError::Config(
                "destination-driven slice currently supports directory trees only".into(),
            ));
        }
        let unsupported = |label: &str| {
            SyncError::Config(format!("destination-driven slice does not support {label}"))
        };
        if self.config.delete.is_enabled() {
            return Err(unsupported("--delete"));
        }
        if self.config.backup.is_some() || self.config.backup_dir.is_some() {
            return Err(unsupported("backups"));
        }
        if self.config.remove_source_files {
            return Err(unsupported("--remove-source-files"));
        }
        if self.config.preserve.xattrs
            || self.config.preserve.hardlinks
            || self.config.preserve.acls
            || self.config.preserve.flags
        {
            return Err(unsupported("extended preservation"));
        }
        if self.config.preserve.symlink_mode != SymlinkMode::Preserve {
            return Err(unsupported("symlink following/skipping"));
        }
        if self.config.comparison.checksum {
            return Err(unsupported("--checksum comparison"));
        }
        if self.config.bwlimit.is_some() || self.config.timeout.is_some() {
            return Err(unsupported("bandwidth/time limits"));
        }
        if self.config.min_size.is_some() || self.config.max_size.is_some() {
            return Err(unsupported("size filters"));
        }
        if !self.config.filter_engine.is_empty() {
            return Err(unsupported("filter rules"));
        }
        if self.scan_options.respect_gitignore {
            return Err(unsupported("--gitignore"));
        }
        if self.config.dirs || self.scan_options.dirs_only {
            return Err(unsupported("--dirs-only"));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn destination_driven_options(
        &self,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> sy::rooted_fs::destination_driven::DestinationDrivenOptions {
        sy::rooted_fs::destination_driven::DestinationDrivenOptions {
            dry_run: self.config.dry_run,
            preserve_times: self.config.preserve.times,
            preserve_permissions: self.config.preserve.permissions,
            ignore_times: self.config.comparison.ignore_times,
            size_only: self.config.comparison.size_only,
            modify_window: self.config.comparison.modify_window,
            ignore_existing: self.config.comparison.ignore_existing,
            existing_only: self.config.existing,
            update_only: self.config.comparison.update_only,
            cancelled,
        }
    }

    #[cfg(unix)]
    fn destination_driven_stats(
        outcome: sy::rooted_fs::destination_driven::DestinationDrivenOutcome,
        started: Instant,
    ) -> Result<SyncStats> {
        let stats = SyncStats {
            files_scanned: outcome.stats.files_scanned,
            files_created: outcome.stats.files_created,
            files_updated: outcome.stats.files_updated,
            files_skipped: outcome.stats.files_skipped,
            bytes_transferred: outcome.stats.bytes_transferred,
            bytes_would_add: outcome.stats.bytes_would_add,
            bytes_would_change: outcome.stats.bytes_would_change,
            dirs_created: outcome.stats.dirs_created,
            duration: started.elapsed(),
            ..SyncStats::default()
        };
        if let Some(error) = outcome.error {
            let message = if error.path.as_os_str().is_empty() {
                error.message
            } else {
                format!("{}: {}", error.path.display(), error.message)
            };
            return Err(SyncError::Io(std::io::Error::other(message)));
        }
        Ok(stats)
    }

    #[cfg(unix)]
    async fn destination_driven_local(
        &self,
        source: sy::endpoint::source_root::SourceRoot,
    ) -> Result<SyncStats> {
        let started = Instant::now();
        self.validate_destination_driven()?;
        source
            .validate()
            .await
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        let binding =
            super::selected::bind_destination(self.dest.path(), self.copied_directory.as_ref())
                .await
                .map_err(sy::endpoint::local::map_rooted_fs_error)?;
        super::policy::validate_copied_root_preservation(&self.config, binding.is_copied_root())?;
        let (qualified, source) = binding
            .qualify_local_copy(&source, &self.scope, false)
            .await
            .map_err(super::policy::map_io)?;
        let qualified =
            qualified.with_mount_policy(super::policy::destination_mount_policy(&self.config));
        let destination_rooted = if qualified.is_copied_root() {
            qualified
                .prepare_copied_root(true, None)
                .await
                .map_err(super::policy::map_io)?
        } else {
            qualified
                .acquire_local()
                .await
                .map_err(super::policy::map_io)?
        };
        let source_rooted = source.rooted();
        let cancelled = source_rooted
            .source_run_cancellation()
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        let options = self.destination_driven_options(cancelled);
        let outcome = tokio::task::spawn_blocking(move || {
            sy::rooted_fs::destination_driven::run_local(
                &source_rooted,
                &destination_rooted,
                options,
            )
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?;
        Self::destination_driven_stats(outcome, started)
    }

    #[cfg(unix)]
    async fn destination_driven_pull(&self) -> Result<SyncStats> {
        let started = Instant::now();
        self.validate_destination_driven()?;
        if !self.source_contents {
            return Err(SyncError::Config("destination-driven remote slice requires a contents source operand (trailing slash)".into()));
        }
        let EndpointPair::Ssh {
            host,
            user,
            operand,
        } = &self.source
        else {
            return Err(SyncError::Config(
                "destination-driven pull requires an SSH source".into(),
            ));
        };
        let binding = super::selected::bind_destination(self.dest.path(), None)
            .await
            .map_err(sy::endpoint::local::map_rooted_fs_error)?;
        let mut destination_rooted = binding
            .acquire_local()
            .await
            .map_err(super::policy::map_io)?;
        sy::rooted_fs::destination_driven::enable_shared_staging(&mut destination_rooted);
        let alias = host.clone();
        let user = user.clone();
        let remote_root = operand.clone();
        let options = self.destination_driven_options(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(false),
        ));
        let connect_timeout = self.config.contimeout;
        let outcome = tokio::task::spawn_blocking(move || {
            sy::remote::destination_slice::run_pull_blocking(
                &alias,
                &user,
                connect_timeout,
                &remote_root,
                &destination_rooted,
                options,
            )
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?;
        Self::destination_driven_stats(outcome, started)
    }

    #[cfg(unix)]
    async fn destination_driven_push(&self) -> Result<SyncStats> {
        let mut owner = self.local_source.lock().await;
        let (source, attempt) = self.acquire_local_source(&mut owner).await?;
        let result = self.destination_driven_push_acquired(source.clone()).await;
        if result.is_err() {
            let _ = source.retire_failed_run(false).await;
        }
        attempt.finish();
        result
    }

    #[cfg(unix)]
    async fn destination_driven_push_acquired(
        &self,
        source: sy::endpoint::source_root::SourceRoot,
    ) -> Result<SyncStats> {
        use std::os::unix::ffi::OsStrExt;
        let started = Instant::now();
        self.validate_destination_driven()?;
        if !self.source_contents {
            return Err(SyncError::Config("destination-driven remote slice requires a contents source operand (trailing slash)".into()));
        }
        let EndpointPair::Ssh {
            host,
            user,
            operand,
        } = &self.dest
        else {
            return Err(SyncError::Config(
                "destination-driven push requires an SSH destination".into(),
            ));
        };
        if !operand.as_os_str().as_bytes().ends_with(b"/") {
            return Err(SyncError::Config("destination-driven remote slice requires a contents destination operand (trailing slash)".into()));
        }
        source
            .validate()
            .await
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        let source_rooted = source.rooted();
        let cancelled = source_rooted
            .source_run_cancellation()
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        let alias = host.clone();
        let user = user.clone();
        let remote_root = operand.clone();
        let options = self.destination_driven_options(cancelled);
        let connect_timeout = self.config.contimeout;
        let outcome = tokio::task::spawn_blocking(move || {
            sy::remote::destination_slice::run_push_blocking(
                &alias,
                &user,
                connect_timeout,
                &remote_root,
                &source_rooted,
                options,
            )
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?;
        Self::destination_driven_stats(outcome, started)
    }

    /// Verify local source and destination trees through the same strict,
    /// bounded ordered merge used by synchronization. Regular files are
    /// compared with streaming BLAKE3 only after cheap kind/size checks.
    pub async fn verify(&self) -> Result<VerificationResult> {
        self.config.validate_execution_options()?;
        self.source.as_endpoint().ok_or_else(|| {
            SyncError::Config("source must be local for verification".to_string())
        })?;
        if !self.dest.is_local() {
            return Err(SyncError::Config(
                "destination must be local for verification".into(),
            ));
        }

        let mut owner = self.local_source.lock().await;
        let (source_authority, attempt) = self.acquire_local_source(&mut owner).await?;
        source_authority
            .validate()
            .await
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        let source_endpoint = source_authority.endpoint();
        let source = source_endpoint.root();
        let dest = self.dest.path();
        let started = Instant::now();
        let mut result = VerificationResult::default();
        let source_request = super::policy::source_scan_request(&self.config, self.scan_options);
        let mut destination_request = super::policy::destination_scan_request(&self.config);
        destination_request.max_depth = source_request.max_depth;
        destination_request.include_git_dir = source_request.include_git_dir;
        let binding = super::selected::bind_destination(dest, self.copied_directory.as_ref())
            .await
            .map_err(sy::endpoint::local::map_rooted_fs_error)?;
        let dest_endpoint =
            LocalEndpoint::new(dest.to_path_buf()).with_destination_authority(binding);
        let source_stream = match &self.scope {
            SyncScope::Tree => {
                source_authority.filtered_entries(source_request, self.config.filter_engine.clone())
            }
            SyncScope::SelectedLeaf { source, .. } => {
                source_authority.selected_entries(source.clone(), source_request, false)
            }
        };
        let dest_stream = match (dest_endpoint.acquired_rooted_fs(), &self.scope) {
            (Some(rooted), SyncScope::Tree) => rooted
                .protected_entry_stream(destination_request, self.config.filter_engine.clone()),
            (Some(rooted), SyncScope::SelectedLeaf { destination, .. }) => {
                rooted.selected_entry_stream(destination.clone(), destination_request)
            }
            (None, _) => sy::engine::reconcile::EntryStream::new(futures::stream::empty()),
        };
        let source_stream =
            super::policy::filtered_source_stream(source_stream, self.config.filter_engine.clone());
        let dest_stream =
            super::policy::filtered_source_stream(dest_stream, self.config.filter_engine.clone());
        let selected = super::policy::transfer_selection(&self.config);
        let filter = move |entry: std::result::Result<_, sy::engine::reconcile::BoxError>| {
            let keep = entry.as_ref().map_or(true, selected);
            futures::future::ready(keep.then_some(entry))
        };
        let source_stream = source_stream.filter_map(filter);
        let dest_stream = dest_stream.filter_map(filter);
        let mut reconciler =
            OrderedReconciler::with_scope(source_stream, dest_stream, self.scope.clone());

        let scanned = async {
            // Do not let DEST's ignore files hide selected differences. Only
            // unmatched DEST entries need a policy query against the held SOURCE.
            let mut source_ignore =
                sy::engine::ignore_scope::SourceIgnoreScope::with_rooted_authority(
                    source_authority.rooted(),
                    source_request.respect_gitignore,
                );
            while let Some(item) = reconciler.next().await? {
                match item {
                    ReconcileItem::SourceOnly { source: entry, .. } => {
                        if entry.is_protected() {
                            continue;
                        }
                        result.record_difference(
                            Difference::SourceOnly,
                            source,
                            entry.path.as_path(),
                        );
                    }
                    ReconcileItem::DestinationOnly(entry) => {
                        if entry.is_protected() || self.scope != SyncScope::Tree {
                            continue;
                        }
                        let source = source_authority.clone();
                        let path = entry.path.clone();
                        let is_dir = entry.is_directory();
                        let ignored;
                        (source_ignore, ignored) = tokio::task::spawn_blocking(move || {
                            let ignored = source
                                .validate_blocking()
                                .map_err(std::io::Error::other)
                                .and_then(|()| source_ignore.prunes(path.as_path(), is_dir));
                            (source_ignore, ignored)
                        })
                        .await
                        .map_err(|error| EngineError::Endpoint {
                            side: sy::engine::reconcile::Side::Source,
                            source: Box::new(error),
                        })?;
                        if ignored.map_err(|error| EngineError::Endpoint {
                            side: sy::engine::reconcile::Side::Source,
                            source: Box::new(error),
                        })? {
                            continue;
                        }
                        result.record_difference(
                            Difference::DestinationOnly,
                            dest,
                            entry.path.as_path(),
                        );
                    }
                    ReconcileItem::Matched {
                        source: source_entry,
                        destination: dest_entry,
                        ..
                    } => {
                        if source_entry.is_protected() || dest_entry.is_protected() {
                            continue;
                        }
                        let relative = source_entry.path.as_path();
                        match entries_match(
                            &source_endpoint,
                            &dest_endpoint,
                            &source_entry,
                            &dest_entry,
                            self.config.preserve.symlink_mode == crate::cli::SymlinkMode::Follow,
                        )
                        .await
                        {
                            Ok(true) => result.files_matched += 1,
                            Ok(false) => {
                                result.record_difference(Difference::Mismatch, source, relative)
                            }
                            Err(error) => result.record_error(source, relative, &error),
                        }
                    }
                }
            }

            Ok::<(), EngineError>(())
        }
        .await;
        let drained = reconciler.close().await;
        match (scanned, drained) {
            (Err(operation), Err(drain)) => {
                return Err(SyncError::Io(std::io::Error::other(format!(
                    "verification failed ({operation}) and scan draining failed ({drain})"
                ))))
            }
            (Err(error), _) | (_, Err(error)) => return Err(map_engine_error(error)),
            (Ok(()), Ok(())) => {}
        }
        source_authority
            .validate()
            .await
            .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
        dest_endpoint
            .validate_completion()
            .await
            .map_err(sy::endpoint::local::map_rooted_fs_error)?;
        result.duration = started.elapsed();
        attempt.finish();
        Ok(result)
    }

    #[cfg(any(feature = "ssh", all(test, unix)))]
    async fn push_source(&self) -> Result<sy::rooted_fs::operand::BoundSource> {
        use sy::endpoint::source_root::SourceRoot;
        use sy::rooted_fs::operand::BoundSource;
        let mut owner = self.push_source.lock().await;
        match &mut *owner {
            PushSource::Unacquired => {
                // Cancellation or failure during first acquisition cannot
                // cause a later run to select a replacement SOURCE.
                *owner = PushSource::Terminal;
                let bound = if self.config.preserve.symlink_mode == crate::cli::SymlinkMode::Follow
                {
                    BoundSource::open_local_following(
                        self.source.path().to_path_buf(),
                        self.source_contents,
                    )
                    .await
                } else {
                    BoundSource::open_local(self.source.path().to_path_buf(), self.source_contents)
                        .await
                }
                .map_err(super::policy::map_io)?;
                *owner = PushSource::Captured(bound.clone());
                Ok(bound)
            }
            PushSource::Captured(bound) => {
                let source = SourceRoot::from_rooted(bound.rooted.clone())
                    .map_err(super::policy::map_io)?
                    .begin_run()
                    .await
                    .map_err(super::policy::map_io)?;
                bound.rooted = source.rooted();
                Ok(bound.clone())
            }
            PushSource::Terminal => Err(super::policy::map_io(
                sy::rooted_fs::RootedFsError::SourceRunTerminal,
            )),
        }
    }

    #[cfg(feature = "ssh")]
    async fn streaming_push(&self) -> Result<SyncStats> {
        let (host, user, dest_root) = match &self.dest {
            EndpointPair::Ssh {
                host,
                user,
                operand,
            } => (host, user, operand),
            _ => {
                return Err(SyncError::Config(
                    "destination must be SSH for push".to_string(),
                ))
            }
        };
        let bound = self.push_source().await?;
        let source = sy::endpoint::source_root::SourceRoot::from_rooted(bound.rooted.clone())
            .map_err(super::policy::map_io)?;
        let attempt = source.attempt().map_err(super::policy::map_io)?;
        let result = super::push::run_acquired(
            bound,
            dest_root,
            host,
            user,
            &self.config,
            self.scan_options,
        )
        .await;
        if result.is_err() {
            // A failed push permanently retires this source owner.
            let _ = source.retire_failed_run(false).await;
        }
        attempt.finish();
        result
    }

    #[cfg(not(feature = "ssh"))]
    async fn streaming_push(&self) -> Result<SyncStats> {
        Err(SyncError::Config("SSH support is disabled".to_string()))
    }

    async fn streaming_pull(&self) -> Result<SyncStats> {
        let (host, user, source_root) = match &self.source {
            EndpointPair::Ssh {
                host,
                user,
                operand,
            } => (host, user, operand),
            _ => return Err(SyncError::Config("source must be SSH for pull".to_string())),
        };
        #[cfg(feature = "ssh")]
        {
            if let Some(reason) = super::pull::pull_unsupported_reason(&self.config) {
                return Err(SyncError::Config(reason.to_string()));
            }
            super::pull::run(
                source_root,
                self.dest.path(),
                host,
                user,
                &self.config,
                self.scan_options,
                self.source_contents,
            )
            .await
        }
        #[cfg(not(feature = "ssh"))]
        {
            let _ = (host, user, source_root);
            Err(SyncError::Config("SSH support is disabled".to_string()))
        }
    }
}

async fn entries_match(
    source_endpoint: &dyn Endpoint,
    dest_endpoint: &dyn Endpoint,
    source: &Entry,
    dest: &Entry,
    follow: bool,
) -> Result<bool> {
    if source.kind != dest.kind {
        return Ok(false);
    }
    if source.kind == EntryKind::Directory {
        return Ok(true);
    }
    if source.kind == EntryKind::Symlink {
        return Ok(source.symlink_target == dest.symlink_target);
    }
    if source.size != dest.size {
        return Ok(false);
    }
    let source_hash = super::policy::observed_hash(source_endpoint, source, follow).await?;
    let dest_hash = super::policy::observed_hash(dest_endpoint, dest, false).await?;
    Ok(source_hash == dest_hash)
}

fn map_engine_error(error: EngineError) -> SyncError {
    SyncError::Io(std::io::Error::other(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::config::{ComparisonConfig, DeleteMode};
    use tempfile::TempDir;

    fn test_config() -> SyncConfig {
        SyncConfig {
            dry_run: false,
            delete: DeleteMode::Disabled,
            comparison: ComparisonConfig::default(),
            filter_engine: crate::filter::FilterEngine::new(),
            ..SyncConfig::test_default()
        }
    }

    fn local_session(source: &TempDir, dest: &TempDir, config: SyncConfig) -> SyncSession {
        SyncSession::new(
            EndpointPair::Local(Box::new(LocalEndpoint::new(source.path().to_path_buf()))),
            EndpointPair::Local(Box::new(LocalEndpoint::new(dest.path().to_path_buf()))),
            config,
        )
    }

    fn push_session(source: &Path, config: SyncConfig) -> SyncSession {
        SyncSession::new(
            EndpointPair::Local(Box::new(LocalEndpoint::new(source.to_path_buf()))),
            EndpointPair::Ssh {
                host: "must-not-connect.invalid".into(),
                user: None,
                operand: PathBuf::from("/must-not-create"),
            },
            config,
        )
    }

    #[cfg(not(feature = "ssh"))]
    #[tokio::test]
    async fn disabled_ssh_refuses_both_directions_before_operand_access() {
        let fixture = TempDir::new().unwrap();
        let missing = fixture.path().join("missing");
        let push = push_session(&missing, test_config());
        let pull = SyncSession::new(
            EndpointPair::Ssh {
                host: "must-not-connect.invalid".into(),
                user: None,
                operand: missing.clone(),
            },
            EndpointPair::Local(Box::new(LocalEndpoint::new(missing.clone()))),
            test_config(),
        );
        for session in [push, pull] {
            let error = session.sync().await.unwrap_err();
            assert!(
                matches!(error, SyncError::Config(message) if message == "SSH support is disabled")
            );
        }
        assert!(!missing.exists());
    }

    #[cfg(all(unix, feature = "ssh"))]
    fn assert_source_root_changed(error: SyncError, path: &Path) {
        let SyncError::Io(error) = error else {
            panic!("expected typed original SOURCE error, got {error:?}")
        };
        assert!(
            matches!(
                error.get_ref().and_then(|cause| cause.downcast_ref::<sy::rooted_fs::RootedFsError>()),
                Some(sy::rooted_fs::RootedFsError::RootChanged(changed)) if changed == path
            ),
            "wrong SOURCE failure: {error:?}"
        );
    }

    #[cfg(all(unix, feature = "ssh"))]
    #[tokio::test]
    async fn repeated_push_rejects_replaced_root_before_connection() {
        use futures::TryStreamExt;
        use sy::endpoint::source_root::SourceRoot;
        let fixture = TempDir::new().unwrap();
        let root = fixture.path().join("tree");
        let held = fixture.path().join("held");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"original").unwrap();
        let mut config = test_config();
        config.delete = DeleteMode::Enabled {
            limit: crate::sync::config::DeleteLimit::Unlimited,
            force: false,
        };
        let session = push_session(&root, config);
        let bound = session.push_source().await.unwrap();
        let source = SourceRoot::from_rooted(bound.rooted).unwrap();
        source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        std::fs::rename(&root, &held).unwrap();
        std::fs::create_dir(&root).unwrap();
        // A substituted empty tree must not authorize deletion or reach SSH.
        assert_source_root_changed(session.push_source().await.unwrap_err(), source.path());
        assert_source_root_changed(session.sync().await.unwrap_err(), source.path());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        assert_eq!(std::fs::read(held.join("file")).unwrap(), b"original");
    }

    #[tokio::test]
    async fn repeated_push_refreshes_children_through_original_shape_and_root() {
        use futures::TryStreamExt;
        use sy::endpoint::source_root::SourceRoot;
        let fixture = TempDir::new().unwrap();
        std::fs::write(fixture.path().join("first"), b"original").unwrap();
        let session = push_session(fixture.path(), test_config()).with_source_contents(false);
        let first = session.push_source().await.unwrap();
        assert!(matches!(&first.shape,
            sy::rooted_fs::operand::SourceShape::Directory { basename: Some(name) }
            if name.as_path() == Path::new(fixture.path().file_name().unwrap())));
        let original = SourceRoot::from_rooted(first.rooted).unwrap();
        original
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        std::fs::write(fixture.path().join("second"), b"fresh child").unwrap();
        let next = session.push_source().await.unwrap();
        assert!(matches!(&next.shape,
            sy::rooted_fs::operand::SourceShape::Directory { basename: Some(name) }
            if name.as_path() == Path::new(fixture.path().file_name().unwrap())));
        let next = SourceRoot::from_rooted(next.rooted).unwrap();
        let entries: Vec<_> = next
            .entries(Default::default())
            .try_collect()
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        next.validate().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn source_race_waits_for_native_work_and_retires_failed_owner() {
        use sy::rooted_fs::{PublicationPause, PublicationPausePoint};
        let source = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(source.path().join("file"), b"old").unwrap();
        let session = std::sync::Arc::new(local_session(&source, &dest, test_config()));
        let authority = session.local_source().await.unwrap();
        let (reached, wait) = tokio::sync::oneshot::channel();
        let (resume, receive) = std::sync::mpsc::channel();
        authority.rooted().pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::AfterSourceValidation,
                reached,
                resume: receive,
            },
        );
        let running = session.clone();
        let mut attempt = tokio::spawn(async move { running.sync().await });
        wait.await.unwrap();
        std::fs::write(source.path().join("file"), b"new source data").unwrap();
        assert!(
            futures::poll!(&mut attempt).is_pending(),
            "drained outcome cannot precede native completion"
        );
        assert!(!dest.path().join("file").exists());
        resume.send(()).unwrap();
        assert!(attempt.await.unwrap().is_err());
        assert!(
            session.sync().await.is_err(),
            "failed source owner is terminal"
        );
        assert!(!dest.path().join("file").exists());
        assert!(authority.validate().await.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_local_acquisition_never_recaptures_or_revives_source() {
        use sy::endpoint::source_root::SourceRoot;
        use sy::rooted_fs::RootedFsError;
        // Occupy the only blocking worker: acquisition/replay is genuinely
        // queued at its native boundary, without adding production test hooks.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for case in ["initial-sync", "initial-verify", "completed"] {
                let source = TempDir::new().unwrap();
                let dest = TempDir::new().unwrap();
                std::fs::write(source.path().join("file"), b"original").unwrap();
                let session = local_session(&source, &dest, test_config());
                let original: Option<SourceRoot> = match case {
                    "completed" => {
                        session.sync().await.unwrap();
                        let owner = session.local_source.lock().await;
                        let LocalSource::Captured(original) = &*owner else { panic!("missing owner") };
                        Some(original.clone())
                    }
                    _ => None,
                };
                let (reached, wait) = tokio::sync::oneshot::channel();
                let (resume, receive) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    reached.send(()).unwrap();
                    receive.recv().unwrap();
                });
                wait.await.unwrap();
                let mut attempt: std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>>>> =
                    match case {
                        "initial-verify" => Box::pin(async { session.verify().await.map(|_| ()) }),
                        _ => Box::pin(async { session.sync().await.map(|_| ()) }),
                    };
                assert!(futures::poll!(&mut attempt).is_pending());
                drop(attempt);
                // Prove cutoff while the ORIGINAL spelling is still intact,
                // before queued replay can detect our later root replacement.
                if let Some(original) = &original {
                    assert!(matches!(original.validate_blocking(),
                        Err(RootedFsError::SourceRunTerminal)), "completed owner remained usable");
                }
                let held = source.path().with_extension("held");
                std::fs::rename(source.path(), &held).unwrap();
                std::fs::create_dir(source.path()).unwrap();
                std::fs::write(source.path().join("file"), b"replacement").unwrap();
                resume.send(()).unwrap();
                blocker.await.unwrap();
                for error in [session.sync().await.unwrap_err(), session.verify().await.unwrap_err()] {
                    assert!(matches!(error, SyncError::Io(ref error)
                        if matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<RootedFsError>()),
                            Some(RootedFsError::SourceRunTerminal))), "{case}: {error:?}");
                }
                if let Some(original) = original {
                    assert!(original.validate().await.is_err(), "{case}: old owner revived");
                    assert!(original.begin_run().await.is_err());
                    assert!(original.retry_after_source_change().await.is_err());
                }
                assert_eq!(std::fs::read(held.join("file")).unwrap(),
                    b"original");
                assert_eq!(std::fs::read(source.path().join("file")).unwrap(), b"replacement");
                assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), usize::from(case == "completed"));
                std::fs::remove_dir_all(held).unwrap();
            }
        });
    }

    #[tokio::test]
    async fn direct_local_uses_incremental_reconciler() {
        let source = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(source.path().join("file"), b"content").unwrap();

        // Match the CLI default so the first transfer preserves quick equality.
        let mut config = test_config();
        config.preserve.times = true;
        let first = local_session(&source, &dest, config.clone())
            .sync()
            .await
            .unwrap();
        assert_eq!(first.files_created, 1);
        let second = local_session(&source, &dest, config).sync().await.unwrap();
        assert_eq!(second.files_skipped, 1);
    }

    #[tokio::test]
    async fn checksum_detects_same_size_content_change() {
        let source = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(source.path().join("file"), b"aaaa").unwrap();
        std::fs::write(dest.path().join("file"), b"bbbb").unwrap();
        let mut config = test_config();
        config.comparison.checksum = true;

        let stats = local_session(&source, &dest, config).sync().await.unwrap();
        assert_eq!(stats.files_updated, 1);
        assert_eq!(std::fs::read(dest.path().join("file")).unwrap(), b"aaaa");
    }

    #[tokio::test]
    async fn verify_compares_content() {
        let source = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(source.path().join("file"), b"same").unwrap();
        std::fs::write(dest.path().join("file"), b"same").unwrap();
        let session = local_session(&source, &dest, test_config());
        let result = session.verify().await.unwrap();
        assert_eq!(result.files_matched, 1);

        std::fs::write(dest.path().join("file"), b"diff").unwrap();
        let result = session.verify().await.unwrap();
        assert_eq!(result.files_mismatched.len(), 1);
    }
}
