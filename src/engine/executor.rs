//! One execution policy for native and connected endpoint placement.
use crate::endpoint::execution::EndpointPair;
use crate::endpoint::existing::{self, ExistingDestinationError, FingerprintOptions};
use crate::endpoint::receipt::PublishedDestinationReceipt;
use crate::engine::action::{Action, ActionError, WorkLocation, FILE_WORKING_SET};
use crate::engine::backup::FileBackup;
use crate::engine::domain::{Entry, EntryIdentity, RelativePath};
use crate::engine::file::{FileOptions, FilePlan};
use crate::engine::planner::{CopiedRootPlan, CopiedRootPolicy, ExecutionPolicy};
use crate::engine::scheduler::{ResourceRequest, Scheduler};
use crate::engine::work::{WorkItem, WorkResult};
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(unix)]
mod batch;
#[cfg(all(test, unix))]
mod batch_tests;
#[cfg(test)]
mod delta_policy_tests;
mod group;
#[cfg(test)]
mod native_tests;
#[cfg(unix)]
mod page;
#[cfg(all(test, unix))]
mod publication_tests;
#[cfg(all(test, unix))]
mod pull_group_tests;
#[cfg(test)]
mod pull_link_tests;
#[cfg(all(test, unix))]
mod pull_mutation_tests;
#[cfg(all(test, unix))]
mod pull_root_tests;
#[cfg(all(test, unix))]
mod push_group_tests;

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error(transparent)]
    Delete(#[from] crate::engine::delete::DeleteError),
    #[error(transparent)]
    File(#[from] crate::engine::file::FileError),
    #[error(transparent)]
    GroupOperation(#[from] crate::engine::group::GroupOperationError),
    #[error("group completed, but SOURCE retirement verification failed: {0}")]
    GroupRetirement(#[source] Box<ExecutionError>),
    #[error("destination work completed, but SOURCE retirement failed: {source}")]
    RetirementAfterCompletion {
        confirmed: WorkResult,
        #[source]
        source: Box<ExecutionError>,
    },
    #[error(transparent)]
    Metadata(#[from] crate::engine::metadata::MetadataError),
    #[error(transparent)]
    Link(#[from] crate::engine::link::LinkError),
    #[error(transparent)]
    Directory(#[from] crate::engine::directory::DirectoryError),
    #[error(transparent)]
    Action(#[from] ActionError),
    #[error(transparent)]
    Group(#[from] crate::engine::hardlink_runtime::GroupError),
    #[error(transparent)]
    Existing(#[from] ExistingDestinationError),
    #[error(transparent)]
    Destination(#[from] crate::endpoint::destination::DestinationError),
    #[error(transparent)]
    Scheduler(#[from] crate::engine::scheduler::SchedulerError),
    #[error(transparent)]
    Rooted(#[from] crate::rooted_fs::RootedFsError),
    #[error(transparent)]
    Endpoint(#[from] crate::error::SyncError),
    #[error(transparent)]
    Remote(#[from] crate::remote::runtime::RemoteSessionError),
    #[error("SOURCE retirement failed for {0}: {1}")]
    SourceRemoval(PathBuf, #[source] std::io::Error),
    #[error("SOURCE removal journal failed: {0}")]
    RemovalJournal(#[source] std::io::Error),
    #[error("--backup location for {0} is not representable")]
    InvalidBackupPath(PathBuf),
    #[error("selected hardlinks require sealed whole-group execution")]
    UnsealedHardlinks,
    #[error("{0} requires a native SOURCE")]
    NativeSourceRequired(&'static str),
    #[error("operation requires a native destination")]
    NativeDestinationRequired,
    #[error("could not revalidate the source for a spelling change: {0}")]
    RespellSource(#[source] crate::endpoint::source::SourceError),
    #[error("Create address differs from the selected destination: {0}")]
    DestinationAddressMismatch(RelativePath),
    #[error("copied directory root does not yet support -X, -A or -F; use a trailing slash to copy only its contents")]
    CopiedRootExtendedMetadata,
    #[error("SOURCE copied directory permissions changed during synchronization")]
    CopiedRootModeChanged,
    #[error("{operation} chain stopped at '{path}' after {confirmed} confirmed operations; {detail}; later members did not run")]
    DirectoryChainStopped {
        operation: &'static str,
        path: RelativePath,
        confirmed: usize,
        detail: String,
    },
}

pub type Result<T> = std::result::Result<T, ExecutionError>;

pub struct SyncExecutor {
    endpoints: EndpointPair,
    run_admission: Arc<crate::endpoint::publication::PublicationAdmission>,
    scheduler: Scheduler,
    backup: Option<FileBackup>,
    follow_symlinks: bool,
    rate_limiter: Option<Arc<crate::sync::ratelimit::RateLimiter>>,
    remove_source_files: bool,
    hardlinks: bool,
    directory_chains: bool,
    directory_pages: bool,
    page_workers: Option<tokio::sync::Semaphore>,
    source_removals: crate::engine::source_removals::SourceRemovalJournal,
    xattrs: bool,
    acls: bool,
    bsd_flags: bool,
    verify_on_write: bool,
    delta_min_size: u64,
    delta_limits: crate::transfer::delta::BasisIndexLimits,
    compression: Option<crate::engine::compression::CompressionPolicy>,
    reporter: Option<Arc<crate::sync::output::SyncReporter>>,
}

impl SyncExecutor {
    pub fn new(endpoints: EndpointPair, scheduler: Scheduler) -> Self {
        let run_admission = Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        Self {
            endpoints: endpoints.bind_run(&run_admission),
            run_admission,
            scheduler,
            backup: None,
            follow_symlinks: false,
            rate_limiter: None,
            remove_source_files: false,
            hardlinks: false,
            directory_chains: false,
            directory_pages: false,
            page_workers: None,
            source_removals: Default::default(),
            xattrs: false,
            acls: false,
            bsd_flags: false,
            verify_on_write: false,
            delta_min_size: crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
            delta_limits: Default::default(),
            compression: None,
            reporter: None,
        }
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn with_scheduler(mut self, scheduler: Scheduler) -> Self {
        self.scheduler = scheduler;
        self
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn with_fetch_pages(mut self, updates: bool, directory_pages: bool) -> Self {
        self.directory_pages = directory_pages;
        // Replacement renames contend well before the fetch window fills.
        let writers = if updates { 6 } else { 8 };
        self.page_workers = Some(tokio::sync::Semaphore::new(writers));
        self
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn with_publish_pages(mut self, enabled: bool, directory_pages: bool) -> Self {
        if enabled {
            self.directory_pages = directory_pages;
            self.page_workers = Some(tokio::sync::Semaphore::new(4));
        }
        self
    }

    pub(crate) fn with_directory_chains(mut self, enabled: bool) -> Self {
        self.directory_chains = enabled;
        self
    }

    pub fn with_backup(mut self, backup: Option<FileBackup>) -> Self {
        self.backup = backup;
        self
    }
    pub fn with_follow_symlinks(mut self, enabled: bool) -> Result<Self> {
        if enabled {
            self.native_source("following SOURCE links")?;
        }
        self.follow_symlinks = enabled;
        Ok(self)
    }
    pub fn with_remove_source_files(mut self, enabled: bool) -> Result<Self> {
        if enabled {
            self.native_source("SOURCE removal")?;
        }
        self.remove_source_files = enabled;
        Ok(self)
    }
    pub fn with_rate_limiter(
        mut self,
        limiter: Option<Arc<crate::sync::ratelimit::RateLimiter>>,
    ) -> Self {
        self.rate_limiter = limiter;
        self
    }
    pub fn with_reporter(
        mut self,
        reporter: Option<Arc<crate::sync::output::SyncReporter>>,
    ) -> Self {
        self.reporter = reporter;
        self
    }
    pub const fn with_verify_on_write(mut self, enabled: bool) -> Self {
        self.verify_on_write = enabled;
        self
    }
    pub const fn with_hardlinks(mut self, enabled: bool) -> Self {
        self.hardlinks = enabled;
        self
    }
    pub const fn with_xattrs(mut self, enabled: bool) -> Self {
        self.xattrs = enabled;
        self
    }
    pub const fn with_acls(mut self, enabled: bool) -> Self {
        self.acls = enabled;
        self
    }
    pub const fn with_bsd_flags(mut self, enabled: bool) -> Self {
        self.bsd_flags = enabled;
        self
    }
    pub const fn with_delta_min_size(mut self, bytes: u64) -> Self {
        self.delta_min_size = bytes;
        self
    }
    /// Tune delta eligibility for a known cap; configure pacing separately.
    pub const fn with_delta_bandwidth_hint(
        self,
        bytes_per_second: Option<std::num::NonZeroU64>,
    ) -> Self {
        self.with_delta_min_size(super::file::connected_delta_min_size(bytes_per_second))
    }
    pub const fn with_delta_limits(
        mut self,
        limits: crate::transfer::delta::BasisIndexLimits,
    ) -> Self {
        self.delta_limits = limits;
        self
    }
    pub const fn with_compression(
        mut self,
        policy: Option<crate::engine::compression::CompressionPolicy>,
    ) -> Self {
        self.compression = policy;
        self
    }

    fn native_source(
        &self,
        operation: &'static str,
    ) -> Result<&crate::endpoint::source_root::SourceRoot> {
        self.endpoints
            .native_source()
            .ok_or(ExecutionError::NativeSourceRequired(operation))
    }
    fn capture(&self) -> crate::endpoint::source_capture::CaptureRequest {
        crate::endpoint::source_capture::CaptureRequest {
            preservation: crate::endpoint::io::PreservationRequest {
                xattrs: self.xattrs,
                acl: self.acls,
            },
            flags: self.bsd_flags,
        }
    }
    fn file_options(&self) -> FileOptions {
        FileOptions {
            run_admission: Arc::clone(&self.run_admission),
            capture: self.capture(),
            verify: self.verify_on_write || self.endpoints.remote().is_some(),
            remove_source_files: self.remove_source_files,
            follow_symlinks: self.follow_symlinks,
            hardlinks: self.hardlinks,
            delta_min_size: self.delta_min_size,
            delta_limits: self.delta_limits,
            compression: self.compression,
            rate_limiter: self.rate_limiter.clone(),
        }
    }
    async fn copied_source_metadata(
        &self,
    ) -> Result<crate::rooted_fs::operand::CopiedRootMetadata> {
        match &self.endpoints {
            EndpointPair::Local { source, .. } | EndpointPair::Push { source, .. } => {
                Ok(source.rooted().copied_source_metadata().await?)
            }
            EndpointPair::Pull { source, .. } => Ok(source.inspect_copied_source().await?),
        }
    }

    pub async fn acquire_destination_for_create(&self, create: &RelativePath) -> Result<()> {
        if let Some(native) = self.endpoints.native_destination() {
            if !native.accepts_create(create) {
                return Err(ExecutionError::DestinationAddressMismatch(create.clone()));
            }
            native.acquire().await?;
        } else if let EndpointPair::Push { destination, .. } = &self.endpoints {
            destination.acquire_root_for_create(create).await?;
        }
        Ok(())
    }

    pub async fn destination_entries(
        &mut self,
        request: crate::engine::scan::ScanRequest,
    ) -> Result<(
        Arc<dyn crate::engine::namespace::NamespaceQualification>,
        crate::engine::reconcile::EntryStream,
    )> {
        let native = self
            .endpoints
            .native_destination_mut()
            .ok_or(ExecutionError::NativeDestinationRequired)?;
        Ok(native.entries(request).await?)
    }
    pub async fn destination_content_hash(&self, entry: Entry) -> Result<[u8; 32]> {
        let native = self
            .endpoints
            .native_destination()
            .ok_or(ExecutionError::NativeDestinationRequired)?;
        Ok(native.content_hash(entry).await?)
    }

    pub async fn execute(&self, item: WorkItem<Action>) -> Result<WorkResult> {
        let (action, mut resources) = item.into_parts();
        if self.endpoints.remote().is_some()
            && !self.xattrs
            && !self.acls
            && self.compression.is_none()
        {
            if let Action::TransferFile {
                source,
                destination,
                ..
            } = &action
            {
                resources.buffered_bytes = crate::engine::action::connected_file_working_set(
                    source.size,
                    destination.as_ref(),
                    self.delta_min_size,
                );
            }
        }
        action.validate()?;
        if self.hardlinks
            && matches!(&action, Action::TransferFile { source, .. } | Action::ApplyMetadata { source, .. }
            if source.is_file() && source.hardlink_group.is_some())
        {
            return Err(ExecutionError::UnsealedHardlinks);
        }
        let permit = self.scheduler.acquire(resources).await?;
        let skip_pre_validate = match &action {
            Action::CreateDirectory { .. } => self.endpoints.remote().is_none(),
            Action::TransferFile {
                source,
                destination,
                ..
            } => crate::engine::file::can_use_direct_local_fast_path(
                &self.endpoints.source(),
                &self.endpoints.destination(),
                source,
                destination.as_ref(),
                &self.file_options(),
                self.backup.as_ref(),
            ),
            _ => false,
        };
        if !skip_pre_validate {
            self.endpoints.validate_destination().await?;
        }
        match action {
            Action::CreateDirectory {
                source,
                destination_path,
                private,
            } => {
                let identity = crate::engine::directory::create(
                    self.endpoints.source(),
                    self.endpoints.destination(),
                    &source,
                    &destination_path,
                    private,
                    crate::engine::directory::DirectoryOptions {
                        admission: Arc::clone(&self.run_admission),
                        capture: self.capture(),
                    },
                )
                .await?;
                if let Some(reporter) = &self.reporter {
                    reporter.created(
                        crate::sync::output::ItemizeKind::Directory,
                        destination_path.as_path(),
                        0,
                        0,
                    );
                }
                Ok(WorkResult::DirectoryPrepared(identity))
            }
            Action::TransferFile {
                source,
                destination_path,
                destination,
                metadata,
            } => {
                let completed = crate::engine::file::execute_file(
                    self.endpoints.source(),
                    self.endpoints.destination(),
                    FilePlan {
                        source: &source,
                        destination_path: &destination_path,
                        old: destination.as_ref(),
                        metadata,
                    },
                    self.file_options(),
                    self.backup.clone(),
                )
                .await?;
                self.finish_file(completed, &source).await
            }
            Action::ReplaceSymlink {
                source,
                destination_path,
                destination,
                modified,
            } => {
                let receipt = crate::engine::link::prepare(
                    self.endpoints.source(),
                    self.endpoints.destination(),
                    crate::engine::link::LinkPlan {
                        source: &source,
                        destination_path: &destination_path,
                        old: destination.as_ref(),
                        preserve_times: modified.is_some(),
                    },
                    Arc::clone(&self.run_admission),
                    self.backup.clone(),
                )
                .await?
                .publish()
                .await?;
                if let Some(reporter) = &self.reporter {
                    if destination.is_some() {
                        reporter.updated(
                            crate::sync::output::ItemizeKind::Symlink,
                            destination_path.as_path(),
                            0,
                            0,
                            false,
                        );
                    } else {
                        reporter.created(
                            crate::sync::output::ItemizeKind::Symlink,
                            destination_path.as_path(),
                            0,
                            0,
                        );
                    }
                }
                self.remove_committed_source(&receipt, &source)
                    .await
                    .map_err(|source| ExecutionError::RetirementAfterCompletion {
                        confirmed: WorkResult::Metadata,
                        source: Box::new(source),
                    })?;
                Ok(WorkResult::Metadata)
            }
            Action::Respell {
                source,
                old_path,
                expected,
            } => {
                let verify_source = self
                    .endpoints
                    .source()
                    .prepare_respelling(&source)
                    .await
                    .map_err(ExecutionError::RespellSource)?;
                self.endpoints
                    .destination()
                    .respell_file(&old_path, &source.path, expected, verify_source)
                    .await?;
                if let Some(reporter) = &self.reporter {
                    reporter.respelled(old_path.as_path(), source.path.as_path());
                }
                Ok(WorkResult::Metadata)
            }
            Action::ApplyMetadata {
                source,
                mut destination,
                policy,
            } => {
                let completed = crate::engine::metadata::prepare(
                    self.endpoints.source(),
                    self.endpoints.destination(),
                    &source,
                    &destination,
                    crate::engine::metadata::MetadataOptions {
                        admission: Arc::clone(&self.run_admission),
                        capture: self.capture(),
                        policy,
                    },
                )
                .await?
                .publish()
                .await?;
                destination.identity = Some(completed.identity);
                if let Some(mode) = completed.unix_mode {
                    destination.unix_mode = Some(mode);
                }
                if let Some(time) = completed.modified {
                    destination.modified = time;
                }
                // Independent parity verification owns a separate file/hash budget.
                drop(permit);
                if source.is_file() {
                    self.remove_unchanged_source(&source, &destination, policy)
                        .await
                        .map_err(|source| ExecutionError::RetirementAfterCompletion {
                            confirmed: WorkResult::Metadata,
                            source: Box::new(source),
                        })?;
                }
                Ok(WorkResult::Metadata)
            }
        }
    }

    async fn finish_file(
        &self,
        completed: crate::engine::file::CompletedFile,
        source: &Entry,
    ) -> Result<WorkResult> {
        // Publication is a fact even if later eligibility bookkeeping fails.
        completed.report(self.reporter.as_deref());
        self.remove_committed_source(&completed.receipt, source)
            .await
            .map_err(|source| ExecutionError::RetirementAfterCompletion {
                confirmed: WorkResult::Transfer(completed.summary),
                source: Box::new(source),
            })?;
        Ok(WorkResult::Transfer(completed.summary))
    }

    async fn remove_committed_source(
        &self,
        receipt: &PublishedDestinationReceipt,
        source: &Entry,
    ) -> Result<()> {
        if !self.remove_source_files {
            return Ok(());
        }
        let native = self.native_source("SOURCE removal")?;
        let path = native.path().join(source.path.as_path());
        receipt.validate_source_removal(source).map_err(|error| {
            ExecutionError::SourceRemoval(path.clone(), std::io::Error::other(error))
        })?;
        self.endpoints.revalidate_publication(receipt).await?;
        native.validate().await?;
        self.source_removals
            .append_published(source, receipt)
            .await
            .map_err(|error| ExecutionError::SourceRemoval(path, std::io::Error::other(error)))
    }

    pub async fn remove_unchanged_source(
        &self,
        source: &Entry,
        destination: &Entry,
        policy: ExecutionPolicy,
    ) -> Result<()> {
        if !self.remove_source_files {
            return Ok(());
        }
        let native = self.native_source("SOURCE removal")?;
        let options = self.fingerprint_options(policy);
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                active_files: 1,
                buffered_bytes: options.buffered_bytes(),
                metadata_ops: 1,
                cpu_tasks: 1,
                network_writes: self.endpoints.network_writes(),
            })
            .await?;
        let source_fingerprint =
            existing::fingerprint(native.rooted(), source.clone(), options).await?;
        let destination_fingerprint = self
            .endpoints
            .fingerprint_destination(destination, options)
            .await?;
        let receipt = existing::receipt(
            source,
            destination,
            source_fingerprint,
            destination_fingerprint,
        )?;
        self.endpoints
            .revalidate_existing(destination, receipt.destination_identity())
            .await?;
        self.source_removals
            .append_existing(source, &receipt)
            .await
            .map_err(|error| {
                ExecutionError::SourceRemoval(
                    native.path().join(source.path.as_path()),
                    std::io::Error::other(error),
                )
            })
    }

    fn fingerprint_options(&self, policy: ExecutionPolicy) -> FingerprintOptions {
        FingerprintOptions {
            permissions: policy.preserve_permissions,
            times: policy.preserve_times,
            xattrs: self.xattrs,
            acls: self.acls,
            bsd_flags: self.bsd_flags,
        }
    }

    async fn finish_deferred_source_removals(&self) -> Result<()> {
        self.endpoints.validate_completion().await?;
        if !self.remove_source_files {
            return Ok(());
        }
        let source = self.native_source("SOURCE removal")?;
        let removal = source
            .for_removal(self.endpoints.destination_admission())
            .with_run_admission(Arc::clone(&self.run_admission));
        self.source_removals
            .replay(removal, |proof| {
                self.endpoints.revalidate_removal(source, proof)
            })
            .await
            .map_err(|error| {
                ExecutionError::SourceRemoval(
                    source.path().to_path_buf(),
                    std::io::Error::other(error),
                )
            })?;
        Ok(())
    }

    pub async fn execute_delete(
        &self,
        action: crate::engine::delete_plan::DeleteAction,
    ) -> Result<crate::engine::domain::RemovalOutcome> {
        self.endpoints.validate_destination().await?;
        Ok(crate::engine::delete::execute_delete(
            self.endpoints.destination(),
            &action,
            self.backup.as_ref(),
            &self.run_admission,
            &self.scheduler,
            self.reporter.as_deref(),
        )
        .await?)
    }
    async fn finalize_chain(
        &self,
        items: Vec<crate::engine::finalize_journal::FinalizeMetadata>,
    ) -> Result<()> {
        use crate::engine::directory::{DirectoryError, DirectoryOptions};
        use crate::protocol::directory_chain::{
            ChainStop, FinalizeChainMember, MAX_DIRECTORY_CHAIN,
        };
        let EndpointPair::Push { destination, .. } = &self.endpoints else {
            return Err(DirectoryError::InvalidShape.into());
        };
        if !(2..=MAX_DIRECTORY_CHAIN).contains(&items.len())
            || !self.directory_pages
                && items
                    .windows(2)
                    .any(|pair| pair[0].path.as_path().parent() != Some(pair[1].path.as_path()))
        {
            return Err(DirectoryError::InvalidShape.into());
        }
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                metadata_ops: 1,
                network_writes: self.endpoints.network_writes(),
                ..Default::default()
            })
            .await?;
        self.endpoints.validate_destination().await?;
        let mut paths = Vec::with_capacity(items.len());
        let mut members = Vec::with_capacity(items.len());
        for metadata in items {
            paths.push(metadata.path.clone());
            let (identity, modified) = crate::engine::directory::prepare_finalize(
                self.endpoints.source(),
                self.endpoints.destination(),
                metadata,
                DirectoryOptions {
                    admission: Arc::clone(&self.run_admission),
                    capture: self.capture(),
                },
            )
            .await?
            .into_timestamp()?;
            members.push(FinalizeChainMember {
                identity: *identity.as_bytes(),
                modified,
            });
        }
        let _work = self
            .run_admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        let receipt = destination
            .finalize_directory_chain(&paths, self.directory_pages, members)
            .await?;
        if let Some(stop) = receipt.stop {
            let confirmed = usize::from(receipt.completed);
            let path = paths.swap_remove(confirmed);
            let detail = match stop {
                ChainStop::Cancelled => "finalizer was not admitted".to_owned(),
                ChainStop::Unconfirmed(reason) => format!("finalizer is unconfirmed: {reason}"),
            };
            return Err(ExecutionError::DirectoryChainStopped {
                operation: "directory finalization",
                path,
                confirmed,
                detail,
            });
        }
        Ok(())
    }

    pub async fn execute_finalize(
        &self,
        metadata: crate::engine::finalize_journal::FinalizeMetadata,
    ) -> Result<()> {
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                metadata_ops: 1,
                network_writes: self.endpoints.network_writes(),
                buffered_bytes: if metadata.preserve_source && (self.xattrs || self.acls) {
                    4 * crate::protocol::MAX_FRAME_PAYLOAD as u64
                } else {
                    0
                },
                ..Default::default()
            })
            .await?;
        if self.endpoints.remote().is_some() || self.xattrs || self.acls || self.bsd_flags {
            self.endpoints.validate_destination().await?;
        }
        crate::engine::directory::finalize(
            self.endpoints.source(),
            self.endpoints.destination(),
            metadata,
            crate::engine::directory::DirectoryOptions {
                admission: Arc::clone(&self.run_admission),
                capture: self.capture(),
            },
        )
        .await?;
        Ok(())
    }
}

impl crate::engine::controller::SyncPlanExecutor for SyncExecutor {
    type Action = Action;
    type Error = ExecutionError;
    fn lower(
        &self,
        op: crate::engine::domain::SyncOp,
        policy: ExecutionPolicy,
    ) -> Result<Option<WorkItem<Action>>> {
        let location = if self.endpoints.remote().is_some() {
            WorkLocation::Connected
        } else {
            WorkLocation::Native
        };
        Ok(location.lower(op, policy, self.xattrs || self.acls || self.bsd_flags)?)
    }
    fn directory_page_size(&self) -> Option<std::num::NonZeroUsize> {
        if !self.directory_pages {
            return None;
        }
        if matches!(self.endpoints, EndpointPair::Pull { .. }) {
            self.file_page_size()
        } else {
            std::num::NonZeroUsize::new(crate::protocol::directory_chain::MAX_DIRECTORY_CHAIN)
        }
    }

    fn nested_finalize_page_size(&self) -> Option<std::num::NonZeroUsize> {
        if !self.directory_pages && matches!(self.endpoints, EndpointPair::Pull { .. }) {
            self.file_page_size()
        } else {
            None
        }
    }

    fn file_page_size(&self) -> Option<std::num::NonZeroUsize> {
        self.page_workers
            .as_ref()
            .and_then(|_| std::num::NonZeroUsize::new(crate::protocol::fetch_page::RECORDS))
    }

    #[cfg(unix)]
    async fn execute_file_page(
        self: Arc<Self>,
        items: Vec<WorkItem<Action>>,
    ) -> Vec<Result<WorkResult>> {
        match self.run_page(items).await {
            Ok(results) => results,
            Err(error) => {
                self.cancel_mutations();
                vec![Err(error)]
            }
        }
    }

    fn supports_whole_hardlink_groups(&self) -> bool {
        self.hardlinks
    }
    fn directory_batch_key<'a>(
        &self,
        action: &'a Action,
    ) -> Option<(&'a std::path::Path, &'a std::path::Path)> {
        #[cfg(unix)]
        {
            self.batch_key(action)
        }
        #[cfg(not(unix))]
        {
            let _ = action;
            None
        }
    }
    fn directory_batch_workers(&self, window: usize) -> usize {
        // Every native file in a batch acquires one of these CPU permits.
        window.min(self.scheduler.budget().cpu_tasks as usize)
    }

    fn execute_directory_batch_blocking(
        &self,
        items: Vec<WorkItem<Action>>,
        runtime: &tokio::runtime::Handle,
    ) -> Vec<crate::engine::controller::DirectoryBatchResult<Action, ExecutionError>> {
        #[cfg(unix)]
        {
            self.batch_blocking(items, runtime)
        }
        #[cfg(not(unix))]
        {
            let _ = runtime;
            items
                .into_iter()
                .map(crate::engine::controller::DirectoryBatchResult::Fallback)
                .collect()
        }
    }
    fn is_directory_action(&self, action: &Action) -> bool {
        matches!(action, Action::CreateDirectory { .. })
    }

    fn uses_directory_chains(&self) -> bool {
        self.directory_chains
            && matches!(&self.endpoints, EndpointPair::Push { destination, .. }
            if destination.supports_directory_chains())
    }

    #[cfg(unix)]
    async fn execute_directory_page(
        &self,
        items: Vec<WorkItem<Action>>,
    ) -> Result<Vec<EntryIdentity>> {
        if matches!(self.endpoints, EndpointPair::Push { .. }) {
            return self.execute_directory_chain(items).await;
        }
        crate::engine::directory::create_page(
            &self.endpoints,
            items,
            Arc::clone(&self.run_admission),
            self.reporter.clone(),
        )
        .await
        .map_err(Into::into)
    }

    async fn execute_directory_chain(
        &self,
        items: Vec<WorkItem<Action>>,
    ) -> Result<Vec<EntryIdentity>> {
        use crate::engine::directory::{DirectoryError, DirectoryOptions};
        use crate::protocol::directory_chain::{ChainStop, MAX_DIRECTORY_CHAIN};
        let EndpointPair::Push { destination, .. } = &self.endpoints else {
            return Err(DirectoryError::InvalidShape.into());
        };
        if !(2..=MAX_DIRECTORY_CHAIN).contains(&items.len()) {
            return Err(DirectoryError::InvalidShape.into());
        }
        // One transport turn and one sequential native worker; all member
        // records and receipts are charged to the controller's lookahead.
        let resources = items[0].resources();
        let _permit = self.scheduler.acquire(resources).await?;
        self.endpoints.validate_destination().await?;
        let mut paths = Vec::with_capacity(items.len());
        for item in items {
            let action = item.into_action();
            action.validate()?;
            let Action::CreateDirectory {
                source,
                destination_path,
                private: false,
            } = action
            else {
                return Err(DirectoryError::InvalidShape.into());
            };
            if !self.directory_pages
                && paths
                    .last()
                    .is_some_and(|last| destination_path.parent().as_ref() != Some(last))
            {
                return Err(DirectoryError::InvalidShape.into());
            }
            let _prepared = crate::engine::directory::prepare_create(
                self.endpoints.source(),
                self.endpoints.destination(),
                &source,
                &destination_path,
                false,
                DirectoryOptions {
                    admission: Arc::clone(&self.run_admission),
                    capture: self.capture(),
                },
            )
            .await?;
            paths.push(destination_path);
        }
        let _work = self
            .run_admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        let receipt = destination
            .create_directory_chain(&paths, self.directory_pages)
            .await?;
        let count = receipt.confirmed().len();
        if let Some(reporter) = &self.reporter {
            for path in &paths[..count] {
                reporter.created(
                    crate::sync::output::ItemizeKind::Directory,
                    path.as_path(),
                    0,
                    0,
                );
            }
        }
        if let Some(stop) = receipt.stop {
            let path = paths.swap_remove(count);
            let detail = match stop {
                ChainStop::Cancelled => "mkdir was not admitted".to_owned(),
                ChainStop::Unconfirmed(reason) => format!("mkdir is unconfirmed: {reason}"),
            };
            return Err(ExecutionError::DirectoryChainStopped {
                operation: "mkdir",
                path,
                confirmed: count,
                detail,
            });
        }
        Ok(receipt
            .confirmed()
            .iter()
            .map(|id| EntryIdentity::from_bytes(*id))
            .collect())
    }
    async fn prepare_destination_for_create(&self, create: &RelativePath) -> Result<()> {
        self.acquire_destination_for_create(create).await
    }
    async fn prepare_copied_root(
        &self,
        policy: CopiedRootPolicy,
        has_create_or_delete: bool,
    ) -> Result<Option<CopiedRootPlan>> {
        let present = match &self.endpoints {
            EndpointPair::Local { destination, .. } | EndpointPair::Pull { destination, .. } => {
                destination.copied_root_presence().await?
            }
            EndpointPair::Push { destination, .. } => destination
                .binding()
                .copied_root
                .then(|| !destination.binding().pending),
        };
        let Some(present) = present else {
            return Ok(None);
        };
        if !policy.prepares(present) {
            return Ok(None);
        }
        if self.xattrs || self.acls || self.bsd_flags {
            return Err(ExecutionError::CopiedRootExtendedMetadata);
        }
        let preserve = policy.preserves(present);
        let final_preservation = policy.final_preservation(present);
        // --ignore-existing leaves the copied slot alone. No working access
        // check is needed unless a missing or destination-only child changes.
        if !preserve && !has_create_or_delete {
            return Ok(None);
        }
        let source_mode = if policy.preservation.preserve_permissions {
            Some(self.copied_source_metadata().await?.mode)
        } else {
            None
        };
        let access = source_mode.map(|source_mode| crate::rooted_fs::DirectoryAccess {
            source_mode,
            allow_narrow: preserve,
            source_acl: None,
        });
        match &self.endpoints {
            EndpointPair::Local { destination, .. } | EndpointPair::Pull { destination, .. } => {
                destination.prepare_copied_root(access).await?;
            }
            EndpointPair::Push { destination, .. } => {
                destination.prepare_copied_destination(access).await?;
            }
        }
        Ok(Some(CopiedRootPlan {
            mode: source_mode.filter(|_| final_preservation.preserve_permissions),
            preserve_time: final_preservation.preserve_times,
        }))
    }
    async fn finalize_copied_root(&self, root: CopiedRootPlan) -> Result<()> {
        let modified = if root.mode.is_some() || root.preserve_time {
            let current = self.copied_source_metadata().await?;
            if root.mode.is_some_and(|mode| mode != current.mode) {
                return Err(ExecutionError::CopiedRootModeChanged);
            }
            root.preserve_time.then_some(current.modified)
        } else {
            None
        };
        match &self.endpoints {
            EndpointPair::Local { destination, .. } | EndpointPair::Pull { destination, .. } => {
                destination
                    .rooted()
                    .await?
                    .finalize_copied_root(root.mode, modified)
                    .await?;
            }
            EndpointPair::Push { destination, .. } => {
                destination
                    .finalize_copied_destination(root.mode, modified)
                    .await?;
            }
        }
        if let Some(reporter) = &self.reporter {
            reporter.copied_root_preservation(
                root.mode.is_some(),
                root.preserve_time,
                false,
                false,
            );
        }
        Ok(())
    }
    async fn prepare_existing_directory(
        &self,
        source: &Entry,
        path: &RelativePath,
        expected: EntryIdentity,
        allow_narrow: bool,
    ) -> Result<EntryIdentity> {
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                metadata_ops: 1,
                network_writes: self.endpoints.network_writes(),
                ..Default::default()
            })
            .await?;
        self.endpoints.validate_destination().await?;
        Ok(crate::engine::directory::prepare_existing(
            self.endpoints.source(),
            self.endpoints.destination(),
            source,
            path,
            expected,
            allow_narrow,
            &self.run_admission,
        )
        .await?)
    }
    async fn execute(&self, item: WorkItem<Action>) -> Result<WorkResult> {
        Self::execute(self, item).await
    }
    async fn drain_staging(&self) -> Result<()> {
        if let Some(root) = self
            .endpoints
            .native_destination()
            .and_then(|dest| dest.endpoint().acquired_rooted_fs())
        {
            root.drain_staging().await?;
        }
        Ok(())
    }
    async fn execute_delete(
        &self,
        action: crate::engine::delete_plan::DeleteAction,
    ) -> Result<crate::engine::domain::RemovalOutcome> {
        Self::execute_delete(self, action).await
    }
    async fn execute_finalize(
        &self,
        metadata: crate::engine::finalize_journal::FinalizeMetadata,
    ) -> Result<()> {
        Self::execute_finalize(self, metadata).await
    }
    fn uses_finalize_chains(&self) -> bool {
        self.directory_chains
            && matches!(&self.endpoints, EndpointPair::Push { destination, .. }
            if destination.supports_finalize_chains())
    }
    #[cfg(unix)]
    async fn execute_finalize_page(
        &self,
        items: Vec<crate::engine::finalize_journal::FinalizeMetadata>,
    ) -> Result<()> {
        if matches!(self.endpoints, EndpointPair::Push { .. }) {
            return self.finalize_chain(items).await;
        }
        crate::engine::directory::finalize_page(
            &self.endpoints,
            items,
            Arc::clone(&self.run_admission),
        )
        .await
        .map_err(Into::into)
    }

    async fn execute_finalize_chain(
        &self,
        items: Vec<crate::engine::finalize_journal::FinalizeMetadata>,
    ) -> Result<()> {
        self.finalize_chain(items).await
    }
    async fn execute_hardlink_group(
        &self,
        group: &mut crate::engine::hardlink_runtime::HardlinkGroupPlan<'_>,
        policy: ExecutionPolicy,
    ) -> Result<Option<()>> {
        self.execute_whole_group(group, policy).await?;
        Ok(Some(()))
    }
    async fn finish_deferred_source_removals(&self) -> Result<()> {
        Self::finish_deferred_source_removals(self).await
    }
    async fn close_source_removals(&self) -> Result<u64> {
        self.source_removals
            .close()
            .await
            .map_err(|error| ExecutionError::RemovalJournal(std::io::Error::other(error)))
    }
    async fn remove_unchanged_source(
        &self,
        source: &Entry,
        destination: &Entry,
        policy: ExecutionPolicy,
    ) -> Result<()> {
        Self::remove_unchanged_source(self, source, destination, policy).await
    }
    fn close_mutation_admission(&self) {
        self.run_admission.close();
    }
    fn cancel_mutations(&self) {
        self.run_admission.close();
        if let Some(writers) = &self.page_workers {
            writers.close();
        }
        self.endpoints.destination_admission().close();
        if let Some(limiter) = &self.rate_limiter {
            limiter.close();
        }
        if let Some(remote) = self.endpoints.remote() {
            remote.cancel_requests();
        }
    }
}
