use crate::endpoint::{
    Capabilities, Endpoint, EndpointType, ExpectedDestination, FileMetadata, PendingPublication,
    StagedWriter,
};
use crate::error::{Result, SyncError};
use async_trait::async_trait;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tokio::io::AsyncWriteExt;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// Local filesystem endpoint. Clones share the acquired root and retirement
/// lineage, so scanning, comparison and execution retain one native authority.
/// Unlike a remote negotiated root, local completion also requires the original
/// operator pathname to still identify that held root.
#[derive(Clone)]
pub struct LocalEndpoint {
    root: PathBuf,
    capabilities: Capabilities,
    publication: std::sync::Arc<crate::endpoint::publication::PublicationAdmission>,
    run_admission: Option<std::sync::Arc<crate::endpoint::publication::PublicationAdmission>>,
    rooted: std::sync::Arc<tokio::sync::OnceCell<std::sync::Arc<sy::rooted_fs::RootedFs>>>,
    binding: std::sync::Arc<tokio::sync::OnceCell<sy::rooted_fs::operand::DestinationRoot>>,
}

enum ObservedAccess {
    Read,
    Effect,
}

impl LocalEndpoint {
    pub fn new(root: PathBuf) -> Self {
        let root = if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root
        };
        Self {
            root,
            capabilities: Capabilities::local(),
            publication: std::sync::Arc::new(
                crate::endpoint::publication::PublicationAdmission::default(),
            ),
            run_admission: None,
            rooted: std::sync::Arc::new(tokio::sync::OnceCell::new()),
            binding: std::sync::Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    pub(crate) fn with_publication_admission(
        mut self,
        admission: std::sync::Arc<crate::endpoint::publication::PublicationAdmission>,
    ) -> Self {
        self.publication = admission;
        if let Some(binding) = self.binding.get() {
            let mut binding = binding.clone();
            binding.bind_mutations(self.publication_admission(), false);
            self.binding = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(binding)));
        }
        if let Some(rooted) = self.rooted.get() {
            let mut rooted = (**rooted).clone();
            rooted.bind_session_mutations(
                self.publication_admission(),
                rooted.is_local_source_authority(),
            );
            self.rooted = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(
                std::sync::Arc::new(rooted),
            )));
        }
        self
    }

    pub(crate) fn with_run_admission(
        mut self,
        admission: std::sync::Arc<crate::endpoint::publication::PublicationAdmission>,
    ) -> Self {
        if let Some(binding) = self.binding.get() {
            let mut binding = binding.clone();
            binding.bind_run_mutations(std::sync::Arc::clone(&admission));
            self.binding = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(binding)));
        }
        if let Some(rooted) = self.rooted.get() {
            let mut rooted = (**rooted).clone();
            rooted.bind_run_mutations(std::sync::Arc::clone(&admission));
            self.rooted = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(
                std::sync::Arc::new(rooted),
            )));
        }
        self.run_admission = Some(admission);
        self
    }

    pub(crate) fn publication_admission(
        &self,
    ) -> std::sync::Arc<crate::endpoint::publication::PublicationAdmission> {
        std::sync::Arc::clone(&self.publication)
    }

    pub(crate) fn with_rooted_authority(mut self, mut rooted: sy::rooted_fs::RootedFs) -> Self {
        // A supplied native owner is authoritative (not a reason to create a
        // fresh open gate). The explicit builder above can bind a run/router.
        if let Some(admission) = rooted.mutation_admission() {
            self.publication = admission;
        }
        rooted.bind_session_mutations(
            self.publication_admission(),
            rooted.is_local_source_authority(),
        );
        if let Some(admission) = &self.run_admission {
            rooted.bind_run_mutations(std::sync::Arc::clone(admission));
        }
        self.binding = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(
            sy::rooted_fs::operand::DestinationRoot::Present(rooted.clone()),
        )));
        self.rooted = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(
            std::sync::Arc::new(rooted),
        )));
        self
    }

    pub(crate) fn with_destination_authority(
        mut self,
        mut authority: sy::rooted_fs::operand::DestinationRoot,
    ) -> Self {
        if let sy::rooted_fs::operand::DestinationRoot::Present(rooted) = authority {
            return self.with_rooted_authority(rooted);
        }
        authority.bind_mutations(self.publication_admission(), false);
        if let Some(admission) = &self.run_admission {
            authority.bind_run_mutations(std::sync::Arc::clone(admission));
        }
        self.binding = std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(authority)));
        self
    }

    /// Adopt a verified reconstruction into the same native publication owner
    /// as whole/sparse/reflink preparation. No separate delta commit path.
    pub(crate) async fn prepare_reconstruction(
        &self,
        relative: &sy::engine::domain::RelativePath,
        ready: crate::remote::transfer::population::ReadyReconstruction,
    ) -> crate::remote::transfer::Result<(
        super::io::PreparedFile,
        crate::engine::work::TransferSummary,
    )> {
        let rooted = self.rooted.get().cloned();
        let destination_path = self.resolve(relative.as_path());
        let admission = self.publication_admission();
        tokio::task::spawn_blocking(move || {
            let Some(rooted) = rooted else {
                let operation = crate::remote::transfer::RemoteTransferError::Local(
                    SyncError::Config("reconstruction lost its acquired destination root".into()),
                );
                return match ready.abort_blocking() {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(
                        crate::remote::transfer::RemoteTransferError::ReconstructionAbortFailed {
                            operation: Box::new(operation),
                            abort: Box::new(abort),
                        },
                    ),
                };
            };
            let (staged, summary, flags) = ready.into_staged_blocking()?;
            let writer = LocalStagedWriter {
                rooted,
                destination_path,
                staged: Some(staged),
                admission,
                file: None,
                #[cfg(test)]
                commit_queued: None,
            };
            Ok((
                super::io::PreparedFile::verified(Box::new(writer), flags),
                summary,
            ))
        })
        .await
        .map_err(|error| {
            crate::remote::transfer::RemoteTransferError::ReconstructionJoin(error.to_string())
        })?
    }

    /// The initial root observation, without retrying a missing pathname.
    pub(crate) fn acquired_rooted_fs(&self) -> Option<&sy::rooted_fs::RootedFs> {
        self.rooted.get().map(std::convert::AsRef::as_ref)
    }

    /// Check the completed native owner without opening or creating a root
    /// that this run did not need. Transport/run cutoff does not revoke the
    /// held descriptor needed for this final observation.
    pub(crate) async fn validate_completion(
        &self,
    ) -> std::result::Result<(), sy::rooted_fs::RootedFsError> {
        let Some(rooted) = self.acquired_rooted_fs().cloned() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || rooted.verify_root_path_blocking())
            .await
            .map_err(|error| sy::rooted_fs::RootedFsError::Worker(error.to_string()))?
    }

    pub(crate) async fn destination_authority(
        &self,
    ) -> sy::rooted_fs::Result<&sy::rooted_fs::operand::DestinationRoot> {
        // Cache initial absence through its held ancestor too. A later Create
        // must acquire that original pending authority, never classify a fresh
        // replacement of an ancestor after preflight.
        let binding = self
            .binding
            .get_or_try_init(|| async {
                let mut authority = sy::rooted_fs::operand::BoundDestination::open(
                    self.root.clone(),
                    sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                )
                .await?
                .root;
                authority.bind_mutations(self.publication_admission(), false);
                if let Some(admission) = &self.run_admission {
                    authority.bind_run_mutations(std::sync::Arc::clone(admission));
                }
                Ok::<_, sy::rooted_fs::RootedFsError>(authority)
            })
            .await?;
        Ok(binding)
    }

    pub(crate) async fn with_namespace_qualification(
        self,
    ) -> Result<(
        Self,
        std::sync::Arc<dyn sy::engine::namespace::NamespaceQualification>,
    )> {
        let original = match self.acquired_rooted_fs() {
            Some(rooted) => sy::rooted_fs::operand::DestinationRoot::Present(rooted.clone()),
            None => self
                .destination_authority()
                .await
                .map_err(map_rooted_fs_error)?
                .clone(),
        };
        let (bound, authority) = original
            .with_namespace_qualification()
            .await
            .map_err(map_rooted_fs_error)?;
        // Replace caches with the returned held owner, never a fresh pathname
        // lookup. Already prepared native clones retain their original run proof.
        Ok((
            self.with_destination_authority(bound),
            std::sync::Arc::new(authority),
        ))
    }

    #[cfg(unix)]
    pub(crate) async fn with_local_source_effects(
        self,
        effects: sy::rooted_fs::local_source_effects::LocalSourceEffects,
    ) -> Result<Self> {
        let bound = self
            .destination_authority()
            .await
            .map_err(map_rooted_fs_error)?
            .clone()
            .with_local_source_effects(effects);
        Ok(self.with_destination_authority(bound))
    }

    pub(crate) async fn rooted_fs(
        &self,
        create_root: bool,
    ) -> sy::rooted_fs::Result<std::sync::Arc<sy::rooted_fs::RootedFs>> {
        let binding = self.destination_authority().await?;
        let rooted = self
            .rooted
            .get_or_try_init(|| async {
                let rooted = if create_root {
                    binding.clone().acquire_local().await?
                } else {
                    match binding {
                        sy::rooted_fs::operand::DestinationRoot::Present(rooted) => rooted.clone(),
                        sy::rooted_fs::operand::DestinationRoot::Pending(_) => {
                            return Err(sy::rooted_fs::RootedFsError::Io(
                                std::io::ErrorKind::NotFound.into(),
                            ));
                        }
                    }
                };
                Ok::<_, sy::rooted_fs::RootedFsError>(std::sync::Arc::new(rooted))
            })
            .await?;
        Ok(std::sync::Arc::clone(rooted))
    }

    fn relative_path(&self, path: &Path) -> Result<sy::engine::domain::RelativePath> {
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .map_err(|error| SyncError::Config(error.to_string()))?
        } else {
            path
        };
        sy::engine::domain::RelativePath::new(relative.to_path_buf())
            .map_err(|error| SyncError::Config(error.to_string()))
    }

    async fn with_observed_entry<T: Send + 'static>(
        &self,
        path: &Path,
        access: ObservedAccess,
        operation: impl FnOnce(
                &sy::rooted_fs::RootedFs,
                &sy::engine::domain::RelativePath,
                sy::engine::domain::EntryKind,
                sy::engine::domain::EntryIdentity,
            ) -> sy::rooted_fs::Result<T>
            + Send
            + 'static,
    ) -> Result<T> {
        let relative = self.relative_path(path)?;
        let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
        let capture = if matches!(access, ObservedAccess::Read) {
            Some(
                rooted
                    .coordinate_source_observation()
                    .await
                    .map_err(map_rooted_fs_error)?,
            )
        } else {
            None
        };
        let effect = if matches!(access, ObservedAccess::Effect) {
            rooted
                .admit_visible_effect()
                .await
                .map_err(map_rooted_fs_error)?
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let _capture = capture;
            let _effect = effect;
            rooted
                .verify_root_path_blocking()
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            let (kind, identity) = rooted
                .path_identity_blocking(&relative)
                .map_err(|error| map_rooted_read_error(&rooted, error))?
                .ok_or_else(|| SyncError::Io(std::io::Error::from(std::io::ErrorKind::NotFound)))?;
            let value = operation(&rooted, &relative, kind, identity)
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            rooted
                .verify_root_path_blocking()
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            Ok(value)
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
    }

    fn resolve(&self, relative: &Path) -> PathBuf {
        if relative.is_absolute() {
            relative.to_path_buf()
        } else {
            self.root.join(relative)
        }
    }
}

fn file_metadata_from_fs(meta: &fs::Metadata) -> FileMetadata {
    FileMetadata {
        size: meta.len(),
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        is_dir: meta.is_dir(),
        is_symlink: meta.is_symlink(),
        #[cfg(unix)]
        mode: meta.mode(),
    }
}

pub(crate) fn rooted_expected_destination(
    expected: ExpectedDestination,
) -> sy::endpoint::ExpectedDestination {
    match expected {
        ExpectedDestination::Absent => sy::endpoint::ExpectedDestination::Absent,
        ExpectedDestination::Unchanged(identity) => sy::endpoint::ExpectedDestination::Unchanged(
            sy::engine::domain::EntryIdentity::from_bytes(*identity.as_bytes()),
        ),
        ExpectedDestination::SnapshotAtOpen => sy::endpoint::ExpectedDestination::SnapshotAtOpen,
        ExpectedDestination::Unverified => sy::endpoint::ExpectedDestination::Unverified,
    }
}

pub(crate) fn map_rooted_fs_error(error: sy::rooted_fs::RootedFsError) -> SyncError {
    match error {
        sy::rooted_fs::RootedFsError::Io(error) => SyncError::Io(error),
        sy::rooted_fs::RootedFsError::SourceBindingChanged(path) => {
            SyncError::SourceChanged { path }
        }
        sy::rooted_fs::RootedFsError::DestinationChanged(path)
        | sy::rooted_fs::RootedFsError::StagingEntryChanged(path) => {
            SyncError::DestinationChanged { path }
        }
        sy::rooted_fs::RootedFsError::CommittedCleanupPending { path, reason } => {
            SyncError::CommittedCleanupPending { path, reason }
        }
        sy::rooted_fs::RootedFsError::CommittedParentChanged { path, reason } => {
            SyncError::CommittedParentChanged { path, reason }
        }
        sy::rooted_fs::RootedFsError::CommittedFinalizationFailed { path, reason } => {
            SyncError::CommittedFinalizationFailed { path, reason }
        }
        sy::rooted_fs::RootedFsError::RootChanged(path) => SyncError::DestinationChanged { path },
        error => SyncError::Io(std::io::Error::other(error)),
    }
}

/// SOURCE root continuity is fatal and keeps its typed original-binding cause;
/// only CHILD binding/data changes are recoverable source races.
pub(crate) fn map_source_rooted_fs_error(error: sy::rooted_fs::RootedFsError) -> SyncError {
    match error {
        sy::rooted_fs::RootedFsError::Io(error) => SyncError::Io(error),
        sy::rooted_fs::RootedFsError::SourceBindingChanged(path) => {
            SyncError::SourceChanged { path }
        }
        error => SyncError::Io(std::io::Error::other(error)),
    }
}

pub(crate) fn verify_committed_root(
    rooted: &sy::rooted_fs::RootedFs,
    destination: &Path,
) -> Result<()> {
    rooted
        .verify_root_path_blocking()
        .map_err(|error| SyncError::CommittedRootChanged {
            destination: destination.to_path_buf(),
            root: rooted.root_path().to_path_buf(),
            reason: error.to_string(),
        })
}

fn map_rooted_read_error(
    rooted: &sy::rooted_fs::RootedFs,
    error: sy::rooted_fs::RootedFsError,
) -> SyncError {
    if rooted.is_local_source_authority() {
        map_source_rooted_fs_error(error)
    } else {
        map_rooted_fs_error(error)
    }
}

#[derive(Debug, Clone, Copy)]
enum DestinationObservation {
    Absent,
    Identified(sy::engine::domain::EntryIdentity),
    Unidentified,
}

async fn observe_destination(path: &Path) -> Result<DestinationObservation> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(
            match crate::endpoint::local_identity::identity_for_metadata(&metadata) {
                Some(identity) => DestinationObservation::Identified(identity),
                None => DestinationObservation::Unidentified,
            },
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(DestinationObservation::Absent)
        }
        Err(error) => Err(SyncError::Io(error)),
    }
}

fn expected_destination_at_open(
    path: &Path,
    expectation: ExpectedDestination,
    observed: DestinationObservation,
) -> Result<ExpectedDestination> {
    match (expectation, observed) {
        (ExpectedDestination::Absent, DestinationObservation::Absent) => {
            Ok(ExpectedDestination::Absent)
        }
        (ExpectedDestination::Absent, _) => Err(SyncError::DestinationChanged {
            path: path.to_path_buf(),
        }),
        (ExpectedDestination::Unchanged(expected), DestinationObservation::Identified(actual))
            if expected == actual =>
        {
            Ok(ExpectedDestination::Unchanged(expected))
        }
        (ExpectedDestination::Unchanged(_), _) => Err(SyncError::DestinationChanged {
            path: path.to_path_buf(),
        }),
        (ExpectedDestination::SnapshotAtOpen, DestinationObservation::Absent) => {
            Ok(ExpectedDestination::Absent)
        }
        (ExpectedDestination::SnapshotAtOpen, DestinationObservation::Identified(identity)) => {
            Ok(ExpectedDestination::Unchanged(identity))
        }
        (ExpectedDestination::SnapshotAtOpen, DestinationObservation::Unidentified)
        | (ExpectedDestination::Unverified, _) => Ok(ExpectedDestination::Unverified),
    }
}

pub(crate) async fn capture_destination_expectation(
    path: &Path,
    expectation: ExpectedDestination,
) -> Result<ExpectedDestination> {
    let observed = observe_destination(path).await?;
    expected_destination_at_open(path, expectation, observed)
}

pub(crate) async fn verify_destination_expectation(
    path: &Path,
    expectation: ExpectedDestination,
) -> Result<()> {
    let observed = observe_destination(path).await?;
    match (expectation, observed) {
        (ExpectedDestination::Absent, DestinationObservation::Absent)
        | (ExpectedDestination::Unverified, _) => Ok(()),
        (ExpectedDestination::Unchanged(expected), DestinationObservation::Identified(actual))
            if expected == actual =>
        {
            Ok(())
        }
        _ => Err(SyncError::DestinationChanged {
            path: path.to_path_buf(),
        }),
    }
}

/// Local staged writes share the rooted endpoint transaction owner.
pub(crate) struct LocalStagedWriter {
    rooted: std::sync::Arc<sy::rooted_fs::RootedFs>,
    destination_path: PathBuf,
    staged: Option<sy::rooted_fs::RootedStagedFile>,
    admission: std::sync::Arc<crate::endpoint::publication::PublicationAdmission>,
    // Only streaming writes need a Tokio duplicate. Whole, sparse and
    // reflink strategies populate the held native creator directly.
    file: Option<tokio::fs::File>,
    #[cfg(test)]
    commit_queued: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Debug)]
struct PublicationCancellationGuard {
    admission: Option<std::sync::Arc<crate::endpoint::publication::PublicationAdmission>>,
}

impl PublicationCancellationGuard {
    fn new(admission: std::sync::Arc<crate::endpoint::publication::PublicationAdmission>) -> Self {
        Self {
            admission: Some(admission),
        }
    }

    fn disarm(&mut self) {
        self.admission = None;
    }
}

impl Drop for PublicationCancellationGuard {
    fn drop(&mut self) {
        if let Some(admission) = &self.admission {
            admission.close();
        }
    }
}

/// Retains the original published descriptor and cancellation authority, not
/// just the name/identity in a finalized receipt.
#[derive(Debug)]
struct LocalPendingPublication {
    published: sy::rooted_fs::RootedPublishedFile,
    rooted: std::sync::Arc<sy::rooted_fs::RootedFs>,
    destination_path: PathBuf,
    cancellation_guard: PublicationCancellationGuard,
}

#[async_trait]
impl PendingPublication for LocalPendingPublication {
    async fn finalize(
        self: Box<Self>,
        flags: Option<u32>,
    ) -> Result<sy::rooted_fs::PublishedFileProof> {
        let Self {
            published,
            rooted,
            destination_path,
            mut cancellation_guard,
        } = *self;
        let finalization_path = destination_path.clone();
        let result = tokio::task::spawn_blocking(move || {
            verify_committed_root(&rooted, &destination_path)?;
            let proof = published
                .finalize_blocking(flags)
                .map_err(map_rooted_fs_error)?;
            // Admitted work stays on the original inode, but a lost operator
            // address is a committed failure, never a source-removal receipt.
            verify_committed_root(&rooted, &destination_path)?;
            Ok(proof)
        })
        .await
        .map_err(|error| SyncError::CommittedFinalizationFailed {
            path: finalization_path,
            reason: format!("finalization worker failed: {error}"),
        })?;
        cancellation_guard.disarm();
        result
    }
}

impl LocalStagedWriter {
    #[cfg(unix)]
    pub(crate) fn from_prepared_staged(
        rooted: std::sync::Arc<sy::rooted_fs::RootedFs>,
        destination_path: PathBuf,
        staged: sy::rooted_fs::RootedStagedFile,
    ) -> Self {
        Self {
            rooted,
            destination_path,
            staged: Some(staged),
            admission: std::sync::Arc::new(
                crate::endpoint::publication::PublicationAdmission::default(),
            ),
            file: None,
            #[cfg(test)]
            commit_queued: None,
        }
    }

    pub(crate) async fn new(
        rooted: std::sync::Arc<sy::rooted_fs::RootedFs>,
        relative: sy::engine::domain::RelativePath,
        expectation: ExpectedDestination,
        destination_path: PathBuf,
    ) -> Result<Self> {
        let rooted_for_staging = std::sync::Arc::clone(&rooted);
        let staged = tokio::task::spawn_blocking(move || {
            rooted_for_staging
                .begin_local_staged_file_blocking(
                    &relative,
                    rooted_expected_destination(expectation),
                )
                .map_err(map_rooted_fs_error)
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))??;

        Ok(Self {
            rooted,
            destination_path,
            staged: Some(staged),
            admission: std::sync::Arc::new(
                crate::endpoint::publication::PublicationAdmission::default(),
            ),
            file: None,
            #[cfg(test)]
            commit_queued: None,
        })
    }

    pub(crate) async fn with_staged<T, F>(&mut self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut sy::rooted_fs::RootedStagedFile) -> sy::rooted_fs::Result<T>
            + Send
            + 'static,
    {
        let mut staged = self
            .staged
            .take()
            .ok_or_else(|| SyncError::Config("staged writer is already closed".to_string()))?;
        let (staged, result) = tokio::task::spawn_blocking(move || {
            let result = operation(&mut staged);
            (staged, result)
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?;
        self.staged = Some(staged);
        result.map_err(map_rooted_fs_error)
    }

    async fn drain_async_writer(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            // write_all can return while Tokio's native write is still running.
            // Join it before ownership checks or cleanup inspect the inode.
            let duplicate = file.into_std().await;
            tokio::task::spawn_blocking(move || drop(duplicate))
                .await
                .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?;
        }
        Ok(())
    }

    /// Transfer the ORIGINAL creator and protected anchor to the native group
    /// owner. The async duplicate is drained and dropped, never reopened from a
    /// visible member; conversion itself does not authorize publication.
    pub(crate) async fn into_group(mut self) -> Result<sy::rooted_fs::RootedStagedGroup> {
        // A verified reconstruction already owns only its native creator; an
        // async-write stage still has a duplicate whose writes must be joined.
        if let Some(file) = self.file.as_mut() {
            if let Err(operation) = file.flush().await {
                return match Box::new(self).abort().await {
                    Ok(()) => Err(SyncError::Io(operation)),
                    Err(abort) => Err(SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }),
                };
            }
        }
        self.drain_async_writer().await?;
        let staged = self
            .staged
            .take()
            .ok_or_else(|| SyncError::Config("staged writer is already closed".to_string()))?;
        let rooted = self.rooted.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(operation) = rooted.verify_root_path_blocking() {
                return match staged.abort() {
                    Ok(()) => Err(map_rooted_fs_error(operation)),
                    Err(abort) => Err(SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }),
                };
            }
            staged.into_group_blocking().map_err(map_rooted_fs_error)
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?
    }

    fn streaming_file(&mut self) -> Result<&mut tokio::fs::File> {
        if self.file.is_none() {
            let staged = self
                .staged
                .as_ref()
                .ok_or_else(|| SyncError::Config("staged writer is already closed".to_string()))?;
            // This duplicates a descriptor, not a filesystem lookup or byte
            // I/O. Do not move staging across a new cancellable await just to
            // duplicate it: a failed or cancelled write still needs abort.
            let file = staged.try_clone_file().map_err(map_rooted_fs_error)?;
            self.file = Some(tokio::fs::File::from_std(file));
        }
        Ok(self
            .file
            .as_mut()
            .expect("streaming duplicate initialized above"))
    }

    async fn flush_streaming(&mut self) -> Result<()> {
        if let Some(file) = &mut self.file {
            file.flush().await?;
        }
        Ok(())
    }
}

/// Mirror a preservation set onto a local path, removing stale values.
///
/// Blocking syscall API shared by the endpoint methods, staged-writer
/// preservation, and the native transfer strategies so every commit path
/// applies identical semantics.
#[cfg(unix)]
pub(crate) fn write_xattrs_blocking(
    full_path: &Path,
    xattrs: &[(OsString, Vec<u8>)],
) -> Result<()> {
    let existing: Vec<OsString> = xattr::list(full_path)?.collect();

    for (name, value) in xattrs {
        xattr::set(full_path, name, value)?;
    }

    for name in existing {
        if !xattrs.iter().any(|(desired, _)| desired == &name) {
            match xattr::remove(full_path, &name) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(libc::EPERM)
                        || error.raw_os_error() == Some(libc::EACCES) => {}
                Err(error) => return Err(SyncError::Io(error)),
            }
        }
    }
    Ok(())
}

/// Copy from a freshly opened source descriptor at offset 0 into a brand-new
/// 0-byte O_EXCL staging inode without redundant seek/truncate syscalls.
#[cfg(unix)]
pub(crate) fn copy_fresh_native_file_blocking(
    source: &std::fs::File,
    destination: &mut std::fs::File,
    expected_size: u64,
) -> std::io::Result<u64> {
    #[cfg(target_os = "macos")]
    {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;

        // Avoid fcopyfile's per-call fcntl/fstatfs/ftruncate setup overhead on
        // small files; a single stack buffer copies them in one read + write.
        const SMALL_COPY_THRESHOLD: u64 = 256 * 1024;
        if expected_size <= SMALL_COPY_THRESHOLD {
            let mut src = source;
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                match src.read(&mut buf) {
                    Ok(0) => return Ok(total),
                    Ok(n) => {
                        destination.write_all(&buf[..n])?;
                        total += n as u64;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        }

        // SAFETY: both descriptors refer to open regular files held for this
        // call. `state` must be null for fcopyfile; COPYFILE_DATA copies bytes
        // only, leaving requested metadata and preservation to finalization.
        let result = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                destination.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        destination.metadata().map(|metadata| metadata.len())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = expected_size;
        let mut source = source;
        std::io::copy(&mut source, destination)
    }
}

/// Copy from a held source descriptor into the still-private staging inode.
/// macOS `fcopyfile` keeps the operating system's native copy path available
/// without reopening a user-visible destination pathname.
pub(crate) fn copy_native_file_blocking(
    mut source: &std::fs::File,
    destination: &mut std::fs::File,
) -> std::io::Result<u64> {
    use std::io::{Seek, SeekFrom};

    source.seek(SeekFrom::Start(0))?;
    destination.set_len(0)?;
    destination.seek(SeekFrom::Start(0))?;

    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;

        // SAFETY: both descriptors refer to open regular files held for this
        // call. `state` must be null for the current fcopyfile implementation;
        // COPYFILE_DATA copies bytes only, leaving requested metadata and
        // preservation to the transaction finalizer.
        let result = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                destination.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        destination.metadata().map(|metadata| metadata.len())
    }

    #[cfg(not(target_os = "macos"))]
    {
        std::io::copy(&mut source, destination)
    }
}

#[cfg(unix)]
const SEEK_DATA: libc::c_int = libc::SEEK_DATA;
#[cfg(unix)]
const SEEK_HOLE: libc::c_int = libc::SEEK_HOLE;

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ExtentSeek {
    Position(u64),
    End,
    Unsupported,
}

#[cfg(unix)]
fn seek_extent(
    fd: std::os::fd::RawFd,
    offset: u64,
    whence: libc::c_int,
) -> std::io::Result<ExtentSeek> {
    let offset = libc::off_t::try_from(offset).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file offset exceeds platform range",
        )
    })?;
    // SAFETY: `fd` is borrowed from the live held source file and `lseek` only
    // reads or updates that descriptor's file position for this operation.
    let result = unsafe { libc::lseek(fd, offset, whence) };
    if result >= 0 {
        return Ok(ExtentSeek::Position(u64::try_from(result).map_err(
            |_| std::io::Error::new(std::io::ErrorKind::InvalidData, "negative sparse extent"),
        )?));
    }

    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENXIO) => Ok(ExtentSeek::End),
        Some(code) if code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP => {
            Ok(ExtentSeek::Unsupported)
        }
        _ => Err(error),
    }
}

/// Quickly identify at least one reported hole without walking a fragmented
/// file's entire extent map. Unsupported or conservative maps select whole copy.
#[cfg(unix)]
pub(crate) fn sparse_extent_map_has_holes(
    fd: std::os::fd::RawFd,
    file_len: u64,
) -> std::io::Result<bool> {
    if file_len == 0 {
        return Ok(false);
    }
    let data = match seek_extent(fd, 0, SEEK_DATA)? {
        ExtentSeek::Position(data) if data < file_len => data,
        ExtentSeek::Position(_) | ExtentSeek::End | ExtentSeek::Unsupported => return Ok(false),
    };
    if data > 0 {
        return Ok(true);
    }
    match seek_extent(fd, data, SEEK_HOLE)? {
        ExtentSeek::Position(hole) => Ok(hole < file_len),
        ExtentSeek::End | ExtentSeek::Unsupported => Ok(false),
    }
}

/// Visit sparse data ranges with constant memory. The callback is invoked in
/// ascending file-offset order; `None` reports that SEEK_DATA/SEEK_HOLE cannot
/// provide a trustworthy map on this filesystem.
#[cfg(unix)]
fn visit_sparse_extents(
    fd: std::os::fd::RawFd,
    file_len: u64,
    mut visit: impl FnMut(u64, u64) -> std::io::Result<()>,
) -> std::io::Result<Option<bool>> {
    if file_len == 0 {
        return Ok(Some(false));
    }
    let mut cursor = 0_u64;
    let mut saw_data = false;
    let mut has_holes = false;
    loop {
        let data = match seek_extent(fd, cursor, SEEK_DATA)? {
            ExtentSeek::Position(data) if data < file_len => data,
            ExtentSeek::Position(_) | ExtentSeek::Unsupported => return Ok(None),
            ExtentSeek::End if !saw_data => return Ok(None),
            ExtentSeek::End => break,
        };
        if data < cursor {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "sparse data extents are not ordered",
            ));
        }
        has_holes |= data > cursor;

        let end = match seek_extent(fd, data, SEEK_HOLE)? {
            ExtentSeek::Position(end) => end.min(file_len),
            ExtentSeek::End => file_len,
            ExtentSeek::Unsupported => return Ok(None),
        };
        if end <= data {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "sparse extent did not advance",
            ));
        }
        has_holes |= end < file_len;
        visit(data, end)?;
        saw_data = true;
        cursor = end;
        if cursor == file_len {
            break;
        }
    }
    Ok(Some(has_holes))
}

#[cfg(unix)]
pub(crate) fn copy_sparse_native_file_blocking(
    mut source: &std::fs::File,
    destination: &mut std::fs::File,
) -> std::io::Result<Option<u64>> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    let file_len = source.metadata()?.len();
    let fd = source.as_raw_fd();
    let sparse = visit_sparse_extents(fd, file_len, |_, _| Ok(()))?;
    if sparse != Some(true) {
        return Ok(None);
    }

    destination.set_len(0)?;
    destination.set_len(file_len)?;
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut bytes_written = 0_u64;
    let second_pass = visit_sparse_extents(fd, file_len, |start, end| {
        source.seek(SeekFrom::Start(start))?;
        destination.seek(SeekFrom::Start(start))?;
        let mut remaining = end - start;
        while remaining > 0 {
            let amount = remaining.min(buffer.len() as u64) as usize;
            let read = source.read(&mut buffer[..amount])?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "source changed while copying sparse extent",
                ));
            }
            destination.write_all(&buffer[..read])?;
            remaining -= read as u64;
            bytes_written += read as u64;
        }
        Ok(())
    })?;
    if second_pass != Some(true) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "source sparse extents changed during copy",
        ));
    }
    destination.flush()?;
    Ok(Some(bytes_written))
}

/// Clone the held destination basis into rooted staging, then patch changed
/// ranges from the held source. Linux FICLONE accepts file descriptors, so no
/// visible pathname is reopened by this optimization.
#[cfg(target_os = "linux")]
fn reflink_patch_native_files_blocking(
    source: &std::fs::File,
    destination_basis: &mut std::fs::File,
    staged: &mut std::fs::File,
    source_size: u64,
) -> std::io::Result<Option<u64>> {
    if !clone_native_file_blocking(destination_basis, staged)? {
        return Ok(None);
    }
    patch_native_reflink_ranges_blocking(source, destination_basis, staged, source_size).map(Some)
}

/// Clone a held OLD inode into an independent, writable private file. A failed
/// native clone resets staging before a bounded sparse/whole-copy fallback.
#[cfg(target_os = "linux")]
pub(crate) fn clone_native_file_blocking(
    source: &std::fs::File,
    staged: &mut std::fs::File,
) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsRawFd;

    // FICLONE is a fixed 32-bit request code; libc::Ioctl differs between
    // glibc and musl, while the kernel compares the low 32 bits.
    const FICLONE: libc::Ioctl = 0x4004_9409_u32 as libc::Ioctl;

    staged.set_len(0)?;
    let result = unsafe {
        // SAFETY: both descriptors are held regular files. `source` is open
        // for reading and `staged` is a distinct writable private inode, as
        // required by FICLONE.
        libc::ioctl(staged.as_raw_fd(), FICLONE, source.as_raw_fd())
    };
    if result < 0 {
        // A failed clone must leave staging ready for a different strategy.
        staged.set_len(0)?;
        staged.seek(SeekFrom::Start(0))?;
        return Ok(false);
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn patch_native_reflink_ranges_blocking(
    mut source: &std::fs::File,
    destination_basis: &mut std::fs::File,
    staged: &mut std::fs::File,
    source_size: u64,
) -> std::io::Result<u64> {
    use std::io::{Seek, SeekFrom, Write};

    source.seek(SeekFrom::Start(0))?;
    destination_basis.seek(SeekFrom::Start(0))?;
    let mut source_buffer = vec![0_u8; 1024 * 1024];
    let mut basis_buffer = vec![0_u8; 1024 * 1024];
    let mut offset = 0_u64;
    let mut bytes_written = 0_u64;
    loop {
        let source_read = read_up_to(source, &mut source_buffer)?;
        if source_read == 0 {
            break;
        }
        let basis_read = read_up_to(destination_basis, &mut basis_buffer)?;
        if source_read != basis_read || source_buffer[..source_read] != basis_buffer[..basis_read] {
            staged.seek(SeekFrom::Start(offset))?;
            staged.write_all(&source_buffer[..source_read])?;
            bytes_written = bytes_written
                .checked_add(u64::try_from(source_read).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "reflink patch byte count exceeds u64",
                    )
                })?)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "reflink patch byte count overflow",
                    )
                })?;
        }
        offset = offset
            .checked_add(u64::try_from(source_read).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "reflink source offset exceeds u64",
                )
            })?)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "reflink offset overflow")
            })?;
    }
    if offset != source_size || source.metadata()?.len() != source_size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "source changed while applying reflink patch",
        ));
    }

    staged.set_len(source_size)?;
    staged.flush()?;
    Ok(bytes_written)
}

/// Read a full buffer unless EOF arrives. Regular files can still return short
/// reads, and patch comparison must keep source and basis offsets aligned.
#[cfg(target_os = "linux")]
fn read_up_to(mut file: &std::fs::File, buffer: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;

    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

#[async_trait]
impl StagedWriter for LocalStagedWriter {
    async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.streaming_file()?.write_all(data).await?;
        Ok(())
    }

    async fn prepare_metadata(
        &mut self,
        metadata: &super::io::StagedMetadata,
        preservation: &crate::endpoint::io::Preservation,
    ) -> Result<()> {
        self.flush_streaming().await?;
        let modified = metadata
            .modified
            .map(|modified| {
                let time = filetime::FileTime::from_system_time(modified);
                sy::engine::domain::Timestamp::new(time.seconds(), time.nanoseconds())
                    .map_err(|error| SyncError::Config(error.to_string()))
            })
            .transpose()?;
        let unix_mode = metadata.unix_mode;
        let preservation = preservation.clone();
        self.with_staged(move |staged| {
            staged.apply_preservation_blocking(
                unix_mode,
                modified,
                preservation.xattrs.as_deref(),
                preservation.acl.as_deref(),
            )
        })
        .await
    }

    async fn staged_hash(&mut self) -> Result<Option<blake3::Hash>> {
        self.flush_streaming().await?;
        self.with_staged(|staged| staged.staged_hash_blocking())
            .await
            .map(Some)
    }

    async fn copy_from_native_file(
        &mut self,
        source: crate::endpoint::io::NativeSource,
    ) -> Result<(crate::endpoint::io::NativeSource, u64)> {
        self.flush_streaming().await?;
        // SOURCE errors keep their own role mapping; the outer worker still
        // owns destination/root errors and the private staged transaction.
        self.with_staged(move |staged| {
            Ok(source.read(|file| copy_native_file_blocking(file, staged.file_mut())))
        })
        .await?
    }

    async fn copy_sparse_from_native_file(
        &mut self,
        source: crate::endpoint::io::NativeSource,
    ) -> Result<(crate::endpoint::io::NativeSource, Option<u64>)> {
        #[cfg(unix)]
        {
            self.flush_streaming().await?;
            self.with_staged(move |staged| {
                Ok(source.read(|file| copy_sparse_native_file_blocking(file, staged.file_mut())))
            })
            .await?
        }
        #[cfg(not(unix))]
        {
            Ok((source, None))
        }
    }

    #[cfg(target_os = "linux")]
    async fn reflink_patch_from_native_files(
        &mut self,
        source: crate::endpoint::io::NativeSource,
        mut destination_basis: std::fs::File,
        source_size: u64,
    ) -> Result<(
        crate::endpoint::io::NativeSource,
        std::fs::File,
        Option<u64>,
    )> {
        self.flush_streaming().await?;
        self.with_staged(move |staged| {
            let copied = source.read(|file| {
                reflink_patch_native_files_blocking(
                    file,
                    &mut destination_basis,
                    staged.file_mut(),
                    source_size,
                )
            });
            Ok(copied.map(|(file, bytes)| (file, destination_basis, bytes)))
        })
        .await?
    }

    async fn prepare_publication(&mut self) -> Result<()> {
        self.flush_streaming().await?;
        self.with_staged(|staged| staged.prepare_publication_blocking())
            .await
    }

    async fn into_native_group(self: Box<Self>) -> Result<super::io::NativeGroupStage> {
        Ok(super::io::NativeGroupStage((*self).into_group().await?))
    }

    async fn commit(mut self: Box<Self>) -> Result<Box<dyn PendingPublication>> {
        let (published, cancellation_guard) = self
            .run_publication(|staged, admission| staged.commit_with_admission(admission))
            .await?;
        // Transfer the guard without closing/reopening admission. Dropping the
        // pending owner closes it too; publication itself is not rolled back.
        Ok(Box::new(LocalPendingPublication {
            published,
            rooted: self.rooted,
            destination_path: self.destination_path,
            cancellation_guard,
        }))
    }

    async fn commit_and_finalize(
        self: Box<Self>,
        flags: Option<u32>,
    ) -> Result<sy::rooted_fs::PublishedFileProof> {
        #[cfg(unix)]
        if flags.is_none() {
            let mut writer = self;
            let (proof, mut guard) = writer
                .run_publication(|staged, admission| staged.commit_finalized_blocking(admission))
                .await?;
            guard.disarm();
            return Ok(proof);
        }
        self.commit().await?.finalize(flags).await
    }

    async fn abort(mut self: Box<Self>) -> Result<()> {
        self.abort_staged().await
    }
}

impl LocalStagedWriter {
    async fn run_publication<T: Send + 'static>(
        &mut self,
        publish: impl FnOnce(
                sy::rooted_fs::RootedStagedFile,
                &std::sync::Arc<crate::endpoint::publication::PublicationAdmission>,
            ) -> sy::rooted_fs::Result<T>
            + Send
            + 'static,
    ) -> Result<(T, PublicationCancellationGuard)> {
        if let Some(mut file) = self.file.take() {
            if let Err(operation) = file.flush().await {
                drop(file);
                return match self.abort_staged().await {
                    Ok(()) => Err(SyncError::Io(operation)),
                    Err(abort) => Err(SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }),
                };
            }
            drop(file);
        }
        let effect = match self.rooted.admit_visible_effect().await {
            Ok(effect) => effect,
            Err(operation) => {
                let operation = map_rooted_fs_error(operation);
                return match self.abort_staged().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }),
                };
            }
        };
        let staged = self
            .staged
            .take()
            .ok_or_else(|| SyncError::Config("staged writer is already closed".to_string()))?;
        let worker_admission = std::sync::Arc::clone(&self.admission);
        let rooted = std::sync::Arc::clone(&self.rooted);
        let destination_path = self.destination_path.clone();
        let cancellation_guard =
            PublicationCancellationGuard::new(std::sync::Arc::clone(&self.admission));
        let worker = tokio::task::spawn_blocking(move || -> Result<T> {
            let _effect = effect;
            if let Err(operation) = rooted.verify_root_path_blocking() {
                let operation = map_rooted_fs_error(operation);
                return match staged.abort() {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }),
                };
            }
            let published = publish(staged, &worker_admission).map_err(map_rooted_fs_error)?;
            verify_committed_root(&rooted, &destination_path)?;
            Ok(published)
        });
        #[cfg(test)]
        if let Some(queued) = self.commit_queued.take() {
            let _ = queued.send(());
        }
        let result = worker
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?;
        Ok((result?, cancellation_guard))
    }

    async fn abort_staged(&mut self) -> Result<()> {
        self.drain_async_writer().await?;
        let staged = self.staged.take().ok_or_else(|| {
            SyncError::Io(std::io::Error::other(
                "staged writer lost its transaction before explicit abort",
            ))
        })?;
        tokio::task::spawn_blocking(move || staged.abort())
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?
            .map_err(map_rooted_fs_error)
    }
}

#[async_trait]
impl Endpoint for LocalEndpoint {
    fn endpoint_type(&self) -> EndpointType {
        EndpointType::Local
    }

    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn native_path(&self, path: &Path) -> Option<PathBuf> {
        Some(self.resolve(path))
    }

    async fn exists(&self, path: &Path) -> Result<bool> {
        match self.metadata(path).await {
            Ok(_) => Ok(true),
            Err(SyncError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn metadata(&self, path: &Path) -> Result<FileMetadata> {
        #[cfg(unix)]
        {
            let relative = self.relative_path(path)?;
            let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
            tokio::task::spawn_blocking(move || {
                rooted
                    .verify_root_path_blocking()
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                let metadata = rooted
                    .file_metadata_blocking(&relative)
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                rooted
                    .verify_root_path_blocking()
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                Ok(metadata)
            })
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
        }
        #[cfg(not(unix))]
        {
            let meta = tokio::fs::symlink_metadata(self.resolve(path)).await?;
            Ok(file_metadata_from_fs(&meta))
        }
    }

    async fn metadata_following(&self, path: &Path) -> Result<FileMetadata> {
        // Following requires original SOURCE provenance, not a lexical path.
        let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
        let relative = self.relative_path(path)?;
        tokio::task::spawn_blocking(move || {
            rooted
                .source_metadata_following_blocking(&relative)
                .map_err(|error| map_rooted_read_error(&rooted, error))
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
    }

    async fn read_xattrs(&self, path: &Path) -> Result<Vec<(OsString, Vec<u8>)>> {
        #[cfg(unix)]
        {
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Read,
                    sy::rooted_fs::RootedFs::read_observed_xattrs_blocking,
                )
                .await;
        }

        #[cfg(not(unix))]
        {
            let _ = path;
            Err(SyncError::Config(
                "local extended attributes are unsupported on this platform".to_string(),
            ))
        }
    }

    async fn write_xattrs(&self, path: &Path, xattrs: &[(OsString, Vec<u8>)]) -> Result<()> {
        #[cfg(unix)]
        {
            let xattrs = xattrs.to_vec();
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Effect,
                    move |rooted, path, kind, identity| {
                        if kind == sy::engine::domain::EntryKind::Directory {
                            return Err(sy::rooted_fs::RootedFsError::UnobservedDirectoryMutation);
                        }
                        rooted
                            .apply_observed_preservation_blocking(
                                path,
                                kind,
                                identity,
                                None,
                                None,
                                &sy::rooted_fs::MetadataPreservation {
                                    xattrs: Some(&xattrs),
                                    ..Default::default()
                                },
                            )
                            .map(|_| ())
                    },
                )
                .await;
        }

        #[cfg(not(unix))]
        {
            let _ = (path, xattrs);
            Err(SyncError::Config(
                "local extended attributes are unsupported on this platform".to_string(),
            ))
        }
    }

    async fn read_acl(&self, path: &Path) -> Result<Option<String>> {
        #[cfg(all(unix, feature = "acl"))]
        {
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Read,
                    sy::rooted_fs::RootedFs::read_observed_acl_blocking,
                )
                .await;
        }

        #[cfg(not(all(unix, feature = "acl")))]
        {
            let _ = path;
            Err(SyncError::Config(
                "local ACL preservation requires the acl feature on Unix".to_string(),
            ))
        }
    }

    async fn write_acl(&self, path: &Path, acl: &str) -> Result<()> {
        #[cfg(all(unix, feature = "acl"))]
        {
            let acl = acl.to_string();
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Effect,
                    move |rooted, path, kind, identity| {
                        if kind == sy::engine::domain::EntryKind::Directory {
                            return Err(sy::rooted_fs::RootedFsError::UnobservedDirectoryMutation);
                        }
                        rooted
                            .apply_observed_preservation_blocking(
                                path,
                                kind,
                                identity,
                                None,
                                None,
                                &sy::rooted_fs::MetadataPreservation {
                                    acl: Some(&acl),
                                    ..Default::default()
                                },
                            )
                            .map(|_| ())
                    },
                )
                .await;
        }

        #[cfg(not(all(unix, feature = "acl")))]
        {
            let _ = (path, acl);
            Err(SyncError::Config(
                "local ACL preservation requires the acl feature on Unix".to_string(),
            ))
        }
    }

    async fn read_bsd_flags(&self, path: &Path) -> Result<Option<u32>> {
        #[cfg(target_os = "macos")]
        {
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Read,
                    sy::rooted_fs::RootedFs::read_observed_bsd_flags_blocking,
                )
                .await
                .map(Some);
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Err(SyncError::Config(
                "BSD flags are only supported on macOS".to_string(),
            ))
        }
    }

    async fn write_bsd_flags(&self, path: &Path, flags: u32) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            return self
                .with_observed_entry(
                    path,
                    ObservedAccess::Effect,
                    move |rooted, path, kind, identity| {
                        if kind == sy::engine::domain::EntryKind::Directory {
                            return Err(sy::rooted_fs::RootedFsError::UnobservedDirectoryMutation);
                        }
                        rooted
                            .apply_observed_preservation_blocking(
                                path,
                                kind,
                                identity,
                                None,
                                None,
                                &sy::rooted_fs::MetadataPreservation {
                                    bsd_flags: Some(flags),
                                    ..Default::default()
                                },
                            )
                            .map(|_| ())
                    },
                )
                .await;
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (path, flags);
            Err(SyncError::Config(
                "BSD flags are only supported on macOS".to_string(),
            ))
        }
    }

    async fn open_native_file(&self, path: &Path) -> Result<Option<super::io::NativeSource>> {
        #[cfg(unix)]
        {
            let relative = sy::engine::domain::RelativePath::new(path.to_path_buf())
                .map_err(|error| SyncError::Config(error.to_string()))?;
            // Unlike destination preparation, opening a source must not create
            // a missing root as a side effect.
            let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
            let capture = rooted
                .admit_source_capture()
                .await
                .map_err(map_rooted_fs_error)?;
            return tokio::task::spawn_blocking(move || {
                rooted
                    .verify_root_path_blocking()
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                let file = rooted
                    .open_regular_blocking(&relative)
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                let input =
                    super::io::NativeSource::new(file, Some(rooted.as_ref().clone()), relative)?
                        .hold_capture(capture);
                rooted
                    .verify_root_path_blocking()
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                Ok(Some(input))
            })
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?;
        }

        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
    }

    async fn source_rooted_authority(&self) -> Result<Option<crate::rooted_fs::RootedFs>> {
        let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
        tokio::task::spawn_blocking(move || {
            rooted
                .verify_root_path_blocking()
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            Ok(Some(rooted.as_ref().clone()))
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
    }

    async fn open_native_file_following(
        &self,
        path: &Path,
    ) -> Result<Option<super::io::NativeSource>> {
        #[cfg(unix)]
        {
            let relative = sy::engine::domain::RelativePath::new(path.to_path_buf())
                .map_err(|error| SyncError::Config(error.to_string()))?;
            let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
            let capture = rooted
                .admit_source_capture()
                .await
                .map_err(map_rooted_fs_error)?;
            return tokio::task::spawn_blocking(move || {
                let file = rooted
                    .open_source_following_blocking(&relative)
                    .map_err(|error| map_rooted_read_error(&rooted, error))?;
                super::io::NativeSource::new(file, Some(rooted.as_ref().clone()), relative)
                    .map(|input| Some(input.hold_capture(capture)))
            })
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?;
        }

        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
    }

    #[cfg(target_os = "linux")]
    async fn open_native_basis(
        &self,
        path: &Path,
        expected: crate::engine::domain::EntryIdentity,
    ) -> Result<Option<(std::fs::File, crate::engine::domain::EntryIdentity)>> {
        let relative = self.relative_path(path)?;
        let rooted = self.rooted_fs(false).await.map_err(map_rooted_fs_error)?;
        tokio::task::spawn_blocking(move || {
            rooted
                .verify_root_path_blocking()
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            let file = rooted
                .open_regular_blocking(&relative)
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            let expected = rooted
                .retired_destination_identity_blocking(expected)
                .map_err(map_rooted_fs_error)?;
            rooted
                .verify_root_path_blocking()
                .map_err(|error| map_rooted_read_error(&rooted, error))?;
            Ok(Some((file, expected)))
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
    }

    async fn native_file_has_sparse_holes(&self, file: &std::fs::File) -> Result<bool> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let file = file.try_clone()?;
            let has_holes = tokio::task::spawn_blocking(move || {
                let file_len = file.metadata()?.len();
                sparse_extent_map_has_holes(file.as_raw_fd(), file_len)
            })
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?
            .map_err(SyncError::Io)?;
            return Ok(has_holes);
        }

        #[cfg(not(unix))]
        {
            let _ = file;
            Ok(false)
        }
    }

    async fn begin_write(
        &self,
        path: &Path,
        expected_destination: ExpectedDestination,
    ) -> Result<Box<dyn StagedWriter>> {
        let relative = sy::engine::domain::RelativePath::new(path.to_path_buf())
            .map_err(|error| SyncError::Config(error.to_string()))?;
        let rooted = self.rooted_fs(true).await.map_err(map_rooted_fs_error)?;
        let destination_path = self.root.join(relative.as_path());
        let writer =
            LocalStagedWriter::new(rooted, relative, expected_destination, destination_path)
                .await?;
        Ok(Box::new(writer))
    }

    async fn remove(&self, path: &Path, recursive: bool) -> Result<()> {
        if recursive {
            return Err(SyncError::Config(
                "recursive removal requires exact controller deletion authority".to_string(),
            ));
        }
        self.with_observed_entry(
            path,
            ObservedAccess::Effect,
            |rooted, path, kind, identity| {
                let outcome = rooted.remove_destination_blocking(
                    path,
                    kind == sy::engine::domain::EntryKind::Directory,
                    Some(identity),
                )?;
                outcome.verify_local_root(rooted, path)?;
                if matches!(
                    outcome,
                    sy::engine::domain::RemovalOutcome::RetainedNonempty
                ) {
                    return Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty).into());
                }
                Ok(())
            },
        )
        .await
    }

    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        let relative = self.relative_path(path)?;
        let rooted = self.rooted_fs(true).await.map_err(map_rooted_fs_error)?;
        let effect = rooted
            .admit_visible_effect()
            .await
            .map_err(map_rooted_fs_error)?;
        tokio::task::spawn_blocking(move || {
            let _effect = effect;
            rooted.verify_root_path_blocking()?;
            rooted.create_directories_blocking(&relative)?;
            rooted.verify_root_path_blocking()
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
        .map_err(map_rooted_fs_error)
    }

    async fn replace_symlink(
        &self,
        target: &Path,
        dest: &Path,
        expected: ExpectedDestination,
        modified: Option<crate::engine::domain::Timestamp>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            let rel = sy::engine::domain::RelativePath::new(dest.to_path_buf())
                .map_err(|error| SyncError::Config(error.to_string()))?;

            let rooted = self.rooted_fs(true).await.map_err(map_rooted_fs_error)?;
            let target = target.to_path_buf();
            let effect = rooted
                .admit_visible_effect()
                .await
                .map_err(map_rooted_fs_error)?;
            tokio::task::spawn_blocking(move || {
                let _effect = effect;
                if let Some(parent) = rel.parent() {
                    rooted
                        .create_directories_blocking(&parent)
                        .map_err(map_rooted_fs_error)?;
                }
                rooted
                    .replace_symlink_blocking(
                        &rel,
                        &target,
                        rooted_expected_destination(expected),
                        modified,
                    )
                    .map_err(map_rooted_fs_error)
            })
            .await
            .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))?
        }
        #[cfg(not(unix))]
        {
            let _ = (target, dest, expected, modified);
            Err(SyncError::Config(
                "symlink creation is not implemented for this platform".to_string(),
            ))
        }
    }

    async fn create_hardlink(&self, source: &Path, dest: &Path) -> Result<()> {
        let source = self.relative_path(source)?;
        let dest = self.relative_path(dest)?;
        let rooted = self.rooted_fs(true).await.map_err(map_rooted_fs_error)?;
        let effect = rooted
            .admit_visible_effect()
            .await
            .map_err(map_rooted_fs_error)?;
        tokio::task::spawn_blocking(move || {
            let _effect = effect;
            rooted.verify_root_path_blocking()?;
            rooted.create_hardlink_blocking(&source, &dest)?;
            verify_committed_root(&rooted, dest.as_path()).map_err(|error| {
                sy::rooted_fs::RootedFsError::CommittedFinalizationFailed {
                    path: dest.as_path().to_path_buf(),
                    reason: error.to_string(),
                }
            })
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
        .map_err(map_rooted_fs_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[tokio::test]
    async fn staging_source_exclusion_keeps_original_root_error_role() {
        use futures::TryStreamExt;
        use sy::endpoint::source_root::SourceRoot;
        use sy::rooted_fs::{local_source_effects::LocalSourceEffects, RootedFsError};
        let fixture = TempDir::new().unwrap();
        let ancestor = fixture.path().join("ancestor");
        let parent = ancestor.join("parent");
        let source_path = parent.join("source");
        std::fs::create_dir_all(&source_path).unwrap();
        std::fs::write(source_path.join("file"), b"original").unwrap();
        let source = SourceRoot::open(source_path.clone()).await.unwrap();
        source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let effects = LocalSourceEffects::seal(&source).await.unwrap();
        let dest = TempDir::new().unwrap();
        let (endpoint, namespace) = LocalEndpoint::new(dest.path().to_path_buf())
            .with_namespace_qualification()
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let endpoint = endpoint.with_local_source_effects(effects).await.unwrap();
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"private").await.unwrap();
        let held = fixture.path().join("held");
        std::fs::rename(&ancestor, &held).unwrap();
        std::fs::create_dir(&ancestor).unwrap();
        std::fs::rename(held.join("parent"), &parent).unwrap();
        writer.prepare_publication().await.unwrap();
        let error = match writer.commit().await {
            Err(error) => error,
            Ok(_) => panic!("SOURCE ancestor replacement permitted publication"),
        };
        assert!(
            matches!(error, SyncError::Io(ref error)
            if matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<RootedFsError>()),
                Some(RootedFsError::RootChanged(path)) if path == &source_path)),
            "{error:?}"
        );
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(source_path.join("file")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn source_error_mapping_preserves_native_io_kind_and_destination_role() {
        use sy::rooted_fs::RootedFsError;
        let error = map_source_rooted_fs_error(RootedFsError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "SOURCE read denied",
        )));
        assert!(matches!(error, SyncError::Io(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied));
        let path = PathBuf::from("root");
        assert!(
            matches!(map_source_rooted_fs_error(RootedFsError::RootChanged(path.clone())),
            SyncError::Io(error) if matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<RootedFsError>()),
                Some(RootedFsError::RootChanged(changed)) if changed == &path))
        );
        assert!(
            matches!(map_rooted_fs_error(RootedFsError::RootChanged(path.clone())),
            SyncError::DestinationChanged { path: changed } if changed == path)
        );
    }

    #[tokio::test]
    async fn absent_staged_timestamp_does_not_replace_native_observation() {
        let root = tempfile::tempdir().unwrap();
        let endpoint = LocalEndpoint::new(root.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"private bytes").await.unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(123);
        writer
            .prepare_metadata(
                &crate::endpoint::io::StagedMetadata {
                    modified: Some(old),
                    unix_mode: Some(0o600),
                },
                &crate::endpoint::io::Preservation::default(),
            )
            .await
            .unwrap();
        let metadata = crate::endpoint::io::StagedMetadata {
            modified: None,
            unix_mode: Some(0o640),
        };
        crate::endpoint::io::prepare_staged_file(
            writer,
            &metadata,
            &crate::endpoint::io::Preservation::default(),
            None,
            None,
        )
        .await
        .unwrap()
        .into_prepared()
        .unwrap()
        .publish()
        .await
        .unwrap();
        let observed = std::fs::metadata(root.path().join("file")).unwrap();
        assert_eq!(observed.modified().unwrap(), old);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(observed.permissions().mode() & 0o7777, 0o640);
        }
    }

    fn make_meta() -> FileMetadata {
        FileMetadata {
            size: 7,
            modified: SystemTime::now(),
            is_dir: false,
            is_symlink: false,
            #[cfg(unix)]
            mode: 0o644,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reflink_clone_uses_held_files_or_leaves_staging_empty() {
        const BUFFER: usize = 1024 * 1024;

        let dir = TempDir::new().unwrap();
        let source_path = dir.path().join("source");
        let basis_path = dir.path().join("basis");
        let staged_path = dir.path().join("staged");
        let mut source = vec![b'a'; BUFFER + 1];
        source[BUFFER] = b'b';
        let basis = vec![b'a'; source.len()];
        fs::write(&source_path, &source).unwrap();
        fs::write(&basis_path, &basis).unwrap();
        fs::write(&staged_path, b"stale staging bytes").unwrap();

        let source_file = fs::File::open(source_path).unwrap();
        let mut basis_file = fs::File::open(basis_path).unwrap();
        let mut staged_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staged_path)
            .unwrap();
        let result = reflink_patch_native_files_blocking(
            &source_file,
            &mut basis_file,
            &mut staged_file,
            source.len() as u64,
        )
        .unwrap();
        drop(staged_file);

        match result {
            Some(bytes_written) => {
                assert_eq!(bytes_written, 1);
                assert_eq!(fs::read(staged_path).unwrap(), source);
            }
            None => assert_eq!(fs::metadata(staged_path).unwrap().len(), 0),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn held_reflink_patch_matches_source_across_changed_and_equal_blocks() {
        const BUFFER: usize = 1024 * 1024;

        let dir = TempDir::new().unwrap();
        let source_path = dir.path().join("source");
        let basis_path = dir.path().join("basis");
        let staged_path = dir.path().join("staged");
        let mut source = vec![b'a'; 2 * BUFFER + 11];
        source[7] = b'b';
        source[2 * BUFFER + 10] = b'c';
        let basis = vec![b'a'; source.len()];
        fs::write(&source_path, &source).unwrap();
        fs::write(&basis_path, &basis).unwrap();
        fs::write(&staged_path, &basis).unwrap();

        let source_file = fs::File::open(source_path).unwrap();
        let mut basis_file = fs::File::open(basis_path).unwrap();
        let mut staged_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staged_path)
            .unwrap();
        let bytes_written = patch_native_reflink_ranges_blocking(
            &source_file,
            &mut basis_file,
            &mut staged_file,
            source.len() as u64,
        )
        .unwrap();
        drop(staged_file);

        assert_eq!(bytes_written, (BUFFER + 11) as u64);
        assert_eq!(fs::read(staged_path).unwrap(), source);
    }

    #[test]
    fn rooted_io_error_keeps_its_kind_when_mapped() {
        let operation = sy::rooted_fs::RootedFsError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "source changed during sparse copy",
        ));
        let SyncError::Io(error) = map_rooted_fs_error(operation) else {
            panic!("rooted I/O error was mapped to the wrong error kind");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_source_open_is_rooted_and_does_not_create_roots() {
        let dir = TempDir::new().unwrap();
        let missing_root = dir.path().join("missing");
        let missing_endpoint = LocalEndpoint::new(missing_root.clone());
        assert!(missing_endpoint
            .open_native_file(Path::new("file"))
            .await
            .is_err());
        assert!(!missing_root.exists());

        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let outside_dir = dir.path().join("outside-dir");
        fs::create_dir(&outside_dir).unwrap();
        fs::write(outside_dir.join("file"), b"outside").unwrap();
        std::os::unix::fs::symlink(&outside_dir, root.join("ancestor")).unwrap();
        let endpoint = LocalEndpoint::new(root);
        for path in ["link", "ancestor/file"] {
            assert!(endpoint.open_native_file(Path::new(path)).await.is_err());
        }
    }

    #[tokio::test]
    async fn staged_write_creates_missing_root_and_parent_directories_confined() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("new-root");
        let endpoint = LocalEndpoint::new(root.clone());
        let mut writer = endpoint
            .begin_write(Path::new("nested/dir/file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        writer.commit().await.unwrap().finalize(None).await.unwrap();

        assert_eq!(fs::read(root.join("nested/dir/file")).unwrap(), b"content");
    }

    #[test]
    fn cancelling_root_bound_queued_commit_preserves_destination_and_session() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
            let session =
                std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
            let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
            rooted.bind_session_mutations(session, false);
            let rooted = std::sync::Arc::new(rooted);
            let relative = sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap();
            let mut writer = LocalStagedWriter::new(
                std::sync::Arc::clone(&rooted),
                relative,
                ExpectedDestination::SnapshotAtOpen,
                dir.path().join("file"),
            )
            .await
            .unwrap();
            writer.write(b"new").await.unwrap();
            let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
            writer.commit_queued = Some(queued_tx);

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();

            let commit = tokio::spawn(async move { Box::new(writer).commit().await });
            queued_rx.await.unwrap();
            commit.abort();
            assert!(commit.await.unwrap_err().is_cancelled());
            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if fs::read_dir(dir.path()).unwrap().count() == 1 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");

            // Cancellation belongs to this writer, not the shared session.
            let mut independent = LocalStagedWriter::new(
                rooted,
                sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
                ExpectedDestination::Absent,
                dir.path().join("independent"),
            )
            .await
            .unwrap();
            independent.write(b"independent").await.unwrap();
            Box::new(independent)
                .commit()
                .await
                .unwrap()
                .finalize(None)
                .await
                .unwrap();
            assert_eq!(
                fs::read(dir.path().join("independent")).unwrap(),
                b"independent"
            );
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn qualification_keeps_acquired_pending_owner_without_readopting_root() {
        for replace in [false, true] {
            let fixture = TempDir::new().unwrap();
            let destination = fixture.path().join("missing/root");
            let endpoint = LocalEndpoint::new(destination.clone());
            assert!(matches!(
                endpoint.destination_authority().await.unwrap(),
                sy::rooted_fs::operand::DestinationRoot::Pending(_)
            ));
            endpoint.rooted_fs(true).await.unwrap();
            fs::write(destination.join("file"), b"acquired").unwrap();
            if replace {
                fs::rename(&destination, fixture.path().join("held")).unwrap();
                fs::create_dir(&destination).unwrap();
                fs::write(destination.join("foreign"), b"foreign").unwrap();
            }
            let (endpoint, namespace) = endpoint.with_namespace_qualification().await.unwrap();
            assert!(matches!(
                endpoint.destination_authority().await.unwrap(),
                sy::rooted_fs::operand::DestinationRoot::Present(_)
            ));
            // Qualification binds the held directory; operator-path continuity
            // is checked by native operations and completion, not this builder.
            if replace {
                assert!(matches!(
                    endpoint.validate_completion().await,
                    Err(sy::rooted_fs::RootedFsError::RootChanged(path)) if path == destination
                ));
                assert_eq!(fs::read(destination.join("foreign")).unwrap(), b"foreign");
                assert_eq!(
                    fs::read(fixture.path().join("held/file")).unwrap(),
                    b"acquired"
                );
            } else {
                namespace
                    .qualify(sy::engine::namespace::NamespaceParent::Root)
                    .await
                    .unwrap();
                namespace.seal().await.unwrap();
                endpoint.validate_completion().await.unwrap();
                assert_eq!(fs::read(destination.join("file")).unwrap(), b"acquired");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_acquisition_keeps_original_ancestor_and_admission() {
        for replace_ancestor in [false, true] {
            let dir = TempDir::new().unwrap();
            let ancestor = dir.path().join("ancestor");
            fs::create_dir(&ancestor).unwrap();
            let endpoint = LocalEndpoint::new(ancestor.join("missing/root"));
            assert!(
                matches!(endpoint.rooted_fs(false).await, Err(sy::rooted_fs::RootedFsError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
            );
            if replace_ancestor {
                fs::rename(&ancestor, dir.path().join("held")).unwrap();
                fs::create_dir(&ancestor).unwrap();
            } else {
                // Explicit rebinding must cover the captured pending ancestor
                // as well as an already acquired root and staged writer.
                let admission = std::sync::Arc::new(
                    crate::endpoint::publication::PublicationAdmission::default(),
                );
                let endpoint =
                    endpoint.with_publication_admission(std::sync::Arc::clone(&admission));
                admission.close();
                assert!(endpoint.rooted_fs(true).await.is_err());
                assert!(!ancestor.join("missing").exists());
                continue;
            }
            assert!(endpoint.rooted_fs(true).await.is_err());
            assert!(!ancestor.join("missing").exists());
            assert!(!dir.path().join("held/missing").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_and_router_cutoffs_cover_acquired_endpoint_effects() {
        use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
        for supplied in [false, true] {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("file"), b"old").unwrap();
            let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
            // Rebinding must reach an ALREADY acquired root, not just writers
            // or roots opened by a later get_or_init.
            endpoint.rooted_fs(false).await.unwrap();
            let (io, _peer) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(io);
            let mut router =
                FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                    .unwrap();
            let endpoint = if supplied {
                endpoint.with_publication_admission(router.sender().publication_admission())
            } else {
                endpoint
            };
            let admission = endpoint.publication_admission();
            let inherited = LocalEndpoint::new(dir.path().to_path_buf())
                .with_rooted_authority(endpoint.acquired_rooted_fs().unwrap().clone());
            assert!(std::sync::Arc::ptr_eq(
                &inherited.publication_admission(),
                &admission
            ));
            admission.close();
            assert!(endpoint.create_dir_all(Path::new("newdir")).await.is_err());
            assert!(endpoint
                .replace_symlink(
                    Path::new("target"),
                    Path::new("link"),
                    ExpectedDestination::Absent,
                    None
                )
                .await
                .is_err());
            assert!(endpoint
                .create_hardlink(Path::new("file"), Path::new("alias"))
                .await
                .is_err());
            assert!(endpoint.remove(Path::new("file"), false).await.is_err());
            assert!(endpoint
                .write_xattrs(
                    Path::new("file"),
                    &[(OsString::from("user.sy-lifecycle"), b"new".to_vec())]
                )
                .await
                .is_err());
            let mut staged = endpoint
                .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
                .await
                .unwrap();
            staged.write(b"new").await.unwrap();
            assert!(staged.commit().await.is_err());
            assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            assert!(!endpoint
                .read_xattrs(Path::new("file"))
                .await
                .unwrap()
                .iter()
                .any(|(name, _)| name == "user.sy-lifecycle"));
            router.shutdown().await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn binding_endpoint_admission_never_upgrades_readonly_source() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"source").unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(dir.path().to_path_buf())
            .await
            .unwrap();
        // SOURCE reads require the original catalogue record, not a fresh
        // observation after binding/cutoff.
        use futures::TryStreamExt;
        let _: Vec<_> = source
            .entries(Default::default())
            .try_collect()
            .await
            .unwrap();
        let admission =
            std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        let endpoint = source
            .endpoint()
            .with_publication_admission(std::sync::Arc::clone(&admission));
        assert!(endpoint.create_dir_all(Path::new("foreign")).await.is_err());
        admission.close();
        assert_eq!(endpoint.metadata(Path::new("file")).await.unwrap().size, 6);
        assert!(endpoint.remove(Path::new("file"), false).await.is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_closure_prevents_local_staged_writer_publication() {
        use crate::remote::router::{FrameRouter, RouterConfig, RouterError, RouterRole};
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let (router_io, _peer) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(router_io);
        let mut router =
            FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                .unwrap();
        let sender = router.sender();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf())
            .with_publication_admission(sender.publication_admission());
        let mut staged = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        staged.write(b"new").await.unwrap();
        sender.fail(std::sync::Arc::new(RouterError::WriterClosed));
        sender.closed().await;
        let result = staged.commit().await;
        router.shutdown().await.unwrap();
        assert!(matches!(result, Err(SyncError::Io(error))
            if matches!(error.get_ref().and_then(|e| e.downcast_ref()),
                Some(sy::rooted_fs::RootedFsError::CommitCancelled))));
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_admitted_commit_does_not_block_or_revoke_native_work() {
        use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
        rooted.bind_session_mutations(
            std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default()),
            false,
        );
        let rooted = std::sync::Arc::new(rooted);
        let mut writer = LocalStagedWriter::new(
            std::sync::Arc::clone(&rooted),
            sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
            ExpectedDestination::SnapshotAtOpen,
            dir.path().join("file"),
        )
        .await
        .unwrap();
        writer.write(b"new").await.unwrap();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        writer
            .staged
            .as_mut()
            .unwrap()
            .pause_publication(PublicationPause {
                point: PublicationPausePoint::AfterAdmission,
                reached: reached_tx,
                resume: resume_rx,
            });
        let mut commit = tokio::spawn(async move { Box::new(writer).commit().await });
        let paused = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
        commit.abort();
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), &mut commit).await;
        let still_private = fs::read(dir.path().join("file")).unwrap() == b"old";
        // Cancellation must finish before releasing the admitted native commit.
        let _ = resume_tx.send(());
        if cancelled.is_err() {
            let _ = commit.await;
        }
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if fs::read_dir(dir.path()).unwrap().count() == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(matches!(paused, Ok(Ok(()))));
        assert!(matches!(cancelled, Ok(Err(error)) if error.is_cancelled()));
        assert!(still_private);
        assert!(completed.is_ok());
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"new");

        let mut independent = LocalStagedWriter::new(
            rooted,
            sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
            ExpectedDestination::Absent,
            dir.path().join("independent"),
        )
        .await
        .unwrap();
        independent.write(b"independent").await.unwrap();
        Box::new(independent)
            .commit()
            .await
            .unwrap()
            .finalize(None)
            .await
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("independent")).unwrap(),
            b"independent"
        );
    }

    #[tokio::test]
    async fn rooted_local_writer_refuses_root_replacement_during_transaction() {
        let parent = TempDir::new().unwrap();
        let root = parent.path().join("root");
        let moved = parent.path().join("moved-root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(root.clone());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"new").await.unwrap();

        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(matches!(
            writer.commit().await,
            Err(SyncError::DestinationChanged { .. })
        ));
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"old");
        assert!(!root.join("file").exists());
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
        assert!(matches!(
            endpoint
                .begin_write(Path::new("another"), ExpectedDestination::Absent)
                .await,
            Err(SyncError::DestinationChanged { .. })
        ));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_publication_retains_original_inode_observation() {
        for race in [0, 1, 2] {
            let dir = TempDir::new().unwrap();
            let retained = TempDir::new().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
            let mut writer = endpoint
                .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
                .await
                .unwrap();
            writer.write(b"published").await.unwrap();
            let pending = writer.commit().await.unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"published");

            if race == 2 {
                fs::rename(dir.path(), retained.path().join("held")).unwrap();
                fs::create_dir(dir.path()).unwrap();
                fs::write(&path, b"foreign").unwrap();
            } else if race == 1 {
                fs::rename(&path, dir.path().join("owned")).unwrap();
                fs::write(&path, b"foreign").unwrap();
            } else {
                // Same original inode, but no longer the publication's exact
                // observation. Retaining an FD must not adopt this new state.
                xattr::set(&path, "user.sy-foreign", b"changed").unwrap();
            }
            let result = pending.finalize(None).await;
            if race == 2 {
                assert!(matches!(
                    result,
                    Err(SyncError::CommittedRootChanged { .. })
                ));
                assert_eq!(fs::read(&path).unwrap(), b"foreign");
                assert_eq!(
                    fs::read(retained.path().join("held/file")).unwrap(),
                    b"published"
                );
            } else {
                assert!(matches!(
                    result,
                    Err(SyncError::CommittedFinalizationFailed { .. })
                ));
            }
            if race == 1 {
                assert_eq!(fs::read(&path).unwrap(), b"foreign");
                assert_eq!(fs::read(dir.path().join("owned")).unwrap(), b"published");
            } else if race == 0 {
                assert_eq!(fs::read(&path).unwrap(), b"published");
                assert_eq!(
                    xattr::get(&path, "user.sy-foreign").unwrap(),
                    Some(b"changed".to_vec())
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cancelling_pending_flags_respects_native_admission() {
        use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
        use std::os::macos::fs::MetadataExt;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for (session_bound, point, expected_flags) in [
                (false, PublicationPausePoint::BeforeAdmission, 0),
                (
                    false,
                    PublicationPausePoint::AfterAdmission,
                    libc::UF_NODUMP,
                ),
                (true, PublicationPausePoint::BeforeAdmission, 0),
                (true, PublicationPausePoint::AfterAdmission, libc::UF_NODUMP),
            ] {
                let dir = TempDir::new().unwrap();
                let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
                let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
                if session_bound {
                    rooted.bind_session_mutations(
                        std::sync::Arc::new(
                            crate::endpoint::publication::PublicationAdmission::default(),
                        ),
                        false,
                    );
                }
                let rooted = std::sync::Arc::new(rooted);
                let mut writer = LocalStagedWriter::new(
                    std::sync::Arc::clone(&rooted),
                    sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
                    ExpectedDestination::Absent,
                    dir.path().join("file"),
                )
                .await
                .unwrap();
                writer.write(b"published").await.unwrap();
                let pending = Box::new(writer).commit().await.unwrap();
                let (reached, paused) = tokio::sync::oneshot::channel();
                let (resume, wait) = std::sync::mpsc::channel();
                rooted.pause_mutation_at(
                    0,
                    PublicationPause {
                        point,
                        reached,
                        resume: wait,
                    },
                );
                let mut completion =
                    tokio::spawn(async move { pending.finalize(Some(libc::UF_NODUMP)).await });
                let reached = tokio::time::timeout(std::time::Duration::from_secs(5), paused).await;
                completion.abort();
                // The awaiting future must cancel while native work is paused,
                // without waiting for the syscall or claiming its revocation.
                let cancelled =
                    tokio::time::timeout(std::time::Duration::from_secs(5), &mut completion).await;
                let _ = resume.send(());
                if cancelled.is_err() {
                    let _ = completion.await;
                }
                // The sole blocking worker finishes finalization before this
                // queued barrier, including work whose awaiting future vanished.
                tokio::task::spawn_blocking(|| {}).await.unwrap();
                assert!(matches!(reached, Ok(Ok(()))));
                assert!(matches!(cancelled, Ok(Err(error)) if error.is_cancelled()));
                assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"published");
                assert_eq!(
                    fs::metadata(dir.path().join("file")).unwrap().st_flags(),
                    expected_flags
                );
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

                let mut independent = LocalStagedWriter::new(
                    rooted,
                    sy::engine::domain::RelativePath::new(PathBuf::from("independent")).unwrap(),
                    ExpectedDestination::Absent,
                    dir.path().join("independent"),
                )
                .await
                .unwrap();
                independent.write(b"independent").await.unwrap();
                Box::new(independent)
                    .commit()
                    .await
                    .unwrap()
                    .finalize(Some(libc::UF_NODUMP))
                    .await
                    .unwrap();
                assert_eq!(
                    fs::read(dir.path().join("independent")).unwrap(),
                    b"independent"
                );
                assert_eq!(
                    fs::metadata(dir.path().join("independent"))
                        .unwrap()
                        .st_flags(),
                    libc::UF_NODUMP
                );
            }
        });
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn closed_session_refuses_pending_flags_without_rollback() {
        use std::os::macos::fs::MetadataExt;

        let dir = TempDir::new().unwrap();
        let admission =
            std::sync::Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut rooted = (*endpoint.rooted_fs(true).await.unwrap()).clone();
        rooted.bind_session_mutations(std::sync::Arc::clone(&admission), false);
        let mut writer = LocalStagedWriter::new(
            std::sync::Arc::new(rooted),
            sy::engine::domain::RelativePath::new(PathBuf::from("file")).unwrap(),
            ExpectedDestination::Absent,
            dir.path().join("file"),
        )
        .await
        .unwrap();
        writer.write(b"published").await.unwrap();
        let pending = Box::new(writer).commit().await.unwrap();
        admission.close();

        assert!(matches!(
            pending.finalize(Some(libc::UF_NODUMP)).await,
            Err(SyncError::CommittedFinalizationFailed { .. })
        ));
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"published");
        assert_eq!(fs::metadata(dir.path().join("file")).unwrap().st_flags(), 0);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn finalization_rechecks_root_after_admitted_flags() {
        use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
        use std::os::macos::fs::MetadataExt;

        let parent = TempDir::new().unwrap();
        let root = parent.path().join("root");
        let moved = parent.path().join("moved");
        fs::create_dir(&root).unwrap();
        let endpoint = LocalEndpoint::new(root.clone());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        let rooted = endpoint.rooted_fs(false).await.unwrap();
        let (reached, paused) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        // Skip namespace admission; hold the subsequent native flag mutation.
        rooted.pause_mutation_at(
            1,
            PublicationPause {
                point: PublicationPausePoint::AfterAdmission,
                reached,
                resume: wait,
            },
        );
        let completion = tokio::spawn(async move {
            crate::endpoint::io::prepare_staged_file(
                writer,
                &crate::endpoint::io::StagedMetadata::from(&make_meta()),
                &crate::endpoint::io::Preservation::default(),
                Some(blake3::hash(b"content")),
                Some(libc::UF_NODUMP),
            )
            .await?
            .into_prepared()?
            .publish()
            .await
        });
        let reached = tokio::time::timeout(std::time::Duration::from_secs(5), paused).await;
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"foreign").unwrap();
        let _ = resume.send(());
        let result = completion.await.unwrap();

        assert!(matches!(reached, Ok(Ok(()))));
        assert!(matches!(
            result,
            Err(SyncError::CommittedRootChanged { .. })
        ));
        // Admitted native work may finish on the original inode. The error is
        // a committed failure, not rollback or authority over the new root.
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"content");
        assert_eq!(
            fs::metadata(moved.join("file")).unwrap().st_flags(),
            libc::UF_NODUMP
        );
        assert_eq!(fs::read(root.join("file")).unwrap(), b"foreign");
        assert_eq!(fs::metadata(root.join("file")).unwrap().st_flags(), 0);
    }

    #[tokio::test]
    async fn staged_abort_preserves_destination() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"new").await.unwrap();
        writer.abort().await.unwrap();
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn native_stage_needs_no_async_writer_and_streaming_can_follow_native_copy() {
        use crate::engine::domain::RelativePath;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::write(&source, b"native").unwrap();
        let rooted = std::sync::Arc::new(
            sy::rooted_fs::RootedFs::open(root.path().into())
                .await
                .unwrap(),
        );
        let target = root.path().join("target");
        let mut writer = LocalStagedWriter::new(
            rooted,
            RelativePath::new("target").unwrap(),
            ExpectedDestination::Absent,
            target.clone(),
        )
        .await
        .unwrap();
        let input = super::super::io::NativeSource::new(
            std::fs::File::open(source).unwrap(),
            None,
            RelativePath::new("source").unwrap(),
        )
        .unwrap();
        let (input, bytes) = writer.copy_from_native_file(input).await.unwrap();
        assert_eq!(bytes, 6);
        input.finish().unwrap();
        assert!(writer.file.is_none());
        assert!(!target.exists());
        writer.write(b" and streamed").await.unwrap();
        assert!(writer.file.is_some());
        writer.prepare_publication().await.unwrap();
        Box::new(writer).commit_and_finalize(None).await.unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"native and streamed");
    }

    #[tokio::test]
    async fn staged_hash_reads_uncommitted_bytes() {
        let dir = TempDir::new().unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        let hash = writer.staged_hash().await.unwrap().unwrap();
        assert_eq!(hash, blake3::hash(b"content"));
        writer.abort().await.unwrap();
        assert!(!dir.path().join("file").exists());
    }

    #[tokio::test]
    async fn common_preparation_verifies_staging_without_publication() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("existing"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let metadata = make_meta();
        let preservation = crate::endpoint::io::Preservation::default();

        let mut writer = endpoint
            .begin_write(Path::new("existing"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        let mismatch = crate::endpoint::io::prepare_staged_file(
            writer,
            &crate::endpoint::io::StagedMetadata::from(&metadata),
            &preservation,
            Some(blake3::hash(b"different")),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            mismatch,
            crate::endpoint::io::PreparationOutcome::VerificationFailed { .. }
        ));
        assert_eq!(fs::read(dir.path().join("existing")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut writer = endpoint
            .begin_write(Path::new("created"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        let verified = crate::endpoint::io::prepare_staged_file(
            writer,
            &crate::endpoint::io::StagedMetadata::from(&metadata),
            &preservation,
            Some(blake3::hash(b"content")),
            None,
        )
        .await
        .unwrap()
        .into_prepared()
        .unwrap();
        assert_eq!(
            verified.verification(),
            crate::endpoint::io::VerificationStatus::Verified
        );
        assert!(!dir.path().join("created").exists());
        verified.publish().await.unwrap();
        assert_eq!(fs::read(dir.path().join("created")).unwrap(), b"content");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepared_file_rejects_changed_staging_before_publication() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("source"), b"content").unwrap();
        fs::write(dir.path().join("target"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("target"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer
            .write(&fs::read(dir.path().join("source")).unwrap())
            .await
            .unwrap();
        let private = fs::read_dir(dir.path())
            .unwrap()
            .find_map(|entry| {
                let entry = entry.unwrap();
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".sy-stage-")
                    .then(|| entry.path())
            })
            .unwrap();
        let mut duplicate = fs::OpenOptions::new()
            .write(true)
            .open(private.join("contents"))
            .unwrap();
        let prepared = crate::endpoint::io::prepare_staged_file(
            writer,
            &crate::endpoint::io::StagedMetadata::from(&make_meta()),
            &crate::endpoint::io::Preservation::default(),
            Some(blake3::hash(b"content")),
            None,
        )
        .await
        .unwrap()
        .into_prepared()
        .unwrap();
        duplicate.seek(SeekFrom::Start(0)).unwrap();
        duplicate.write_all(b"changed").unwrap();
        let result = prepared.publish().await;
        assert!(matches!(result, Err(SyncError::DestinationChanged { .. })));
        assert_eq!(fs::read(dir.path().join("source")).unwrap(), b"content");
        assert_eq!(fs::read(dir.path().join("target")).unwrap(), b"old");
        assert!(!private.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_hashes_staging_with_restrictive_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("private"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"private bytes").await.unwrap();
        let mut metadata = make_meta();
        metadata.mode = 0;

        let prepared = crate::endpoint::io::prepare_staged_file(
            writer,
            &crate::endpoint::io::StagedMetadata::from(&metadata),
            &crate::endpoint::io::Preservation::default(),
            Some(blake3::hash(b"private bytes")),
            None,
        )
        .await
        .unwrap()
        .into_prepared()
        .unwrap();
        assert_eq!(
            prepared.verification(),
            crate::endpoint::io::VerificationStatus::Verified
        );
        prepared.publish().await.unwrap();
        let path = dir.path().join("private");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"private bytes");
    }

    #[tokio::test]
    async fn staged_commit_replaces_destination() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"content").await.unwrap();
        writer
            .prepare_metadata(
                &crate::endpoint::io::StagedMetadata::from(&make_meta()),
                &crate::endpoint::io::Preservation::default(),
            )
            .await
            .unwrap();
        writer.commit().await.unwrap().finalize(None).await.unwrap();
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"content");
    }

    #[tokio::test]
    async fn staged_commit_preserves_a_concurrent_destination_replacement() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"scanned").unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let identity = crate::endpoint::local_identity::identity_for_metadata(&metadata).unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Unchanged(identity))
            .await
            .unwrap();
        writer.write(b"replacement").await.unwrap();

        fs::remove_file(&path).unwrap();
        fs::write(&path, b"concurrent edit").unwrap();
        let error = match writer.commit().await {
            Ok(_) => panic!("concurrent destination replacement must abort"),
            Err(error) => error,
        };

        assert!(matches!(error, SyncError::DestinationChanged { .. }));
        assert_eq!(fs::read(&path).unwrap(), b"concurrent edit");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn staged_create_refuses_a_destination_appearing_before_commit() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::Absent)
            .await
            .unwrap();
        writer.write(b"staged").await.unwrap();

        fs::write(&path, b"concurrent create").unwrap();
        let error = match writer.commit().await {
            Ok(_) => panic!("a path appearing after scan must abort"),
            Err(error) => error,
        };

        assert!(matches!(error, SyncError::DestinationChanged { .. }));
        assert_eq!(fs::read(&path).unwrap(), b"concurrent create");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn followed_native_open_rejects_a_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::time::Duration;

        let dir = TempDir::new().unwrap();
        let fifo = dir.path().join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is NUL-terminated and points to a valid temporary
        // pathname; mkfifo only reads it for the duration of this call.
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(result, 0);
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            endpoint.open_native_file_following(Path::new("fifo")),
        )
        .await
        .expect("opening a FIFO must not block")
        .unwrap_err();
        let SyncError::Io(error) = result else {
            panic!("lost typed unqualified SOURCE cause")
        };
        assert!(matches!(
            error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<crate::rooted_fs::RootedFsError>()),
            Some(crate::rooted_fs::RootedFsError::SourceFollowUnsupported(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn source_preservation_rejects_a_replaced_original_name_without_touching_either_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"original").unwrap();
        xattr::set(&path, "user.sy-bound", b"original").unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(dir.path().to_path_buf())
            .await
            .unwrap();
        crate::rooted_fs::test_source::scan(&source.rooted()).await;
        let source_endpoint = source.endpoint();
        let opened = source_endpoint
            .open_native_file(Path::new("file"))
            .await
            .unwrap()
            .unwrap();

        fs::rename(&path, dir.path().join("original-file")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        xattr::set(&path, "user.sy-bound", b"replacement").unwrap();

        let error = tokio::task::spawn_blocking(move || {
            super::super::source_capture::SourceCapture::capture_blocking(
                opened,
                super::super::source_capture::CaptureRequest {
                    preservation: crate::endpoint::io::PreservationRequest {
                        xattrs: true,
                        acl: false,
                    },
                    flags: false,
                },
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(error, SyncError::SourceChanged { .. }));
        assert_eq!(
            xattr::get(dir.path().join("original-file"), "user.sy-bound").unwrap(),
            Some(b"original".to_vec())
        );
        assert_eq!(
            xattr::get(&path, "user.sy-bound").unwrap(),
            Some(b"replacement".to_vec())
        );
        assert_eq!(
            fs::read(dir.path().join("original-file")).unwrap(),
            b"original"
        );
        assert_eq!(fs::read(path).unwrap(), b"replacement");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_xattrs_round_trip_and_remove_stale_values() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file"), b"content").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        // The API mirrors an exact set, including native labels such as
        // security.selinux. Do not request their privileged removal.
        let native = endpoint.read_xattrs(Path::new("file")).await.unwrap();
        let mut requested = native.clone();
        requested.push((OsString::from("user.sy-test"), b"first".to_vec()));
        let as_map = |attrs: Vec<(OsString, Vec<u8>)>| {
            attrs
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        endpoint
            .write_xattrs(Path::new("file"), &requested)
            .await
            .unwrap();
        assert_eq!(
            as_map(endpoint.read_xattrs(Path::new("file")).await.unwrap()),
            as_map(requested)
        );

        endpoint
            .write_xattrs(Path::new("file"), &native)
            .await
            .unwrap();
        assert_eq!(
            as_map(endpoint.read_xattrs(Path::new("file")).await.unwrap()),
            as_map(native)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_update_is_atomic_at_endpoint_boundary() {
        let dir = TempDir::new().unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        endpoint
            .replace_symlink(
                Path::new("first"),
                Path::new("link"),
                ExpectedDestination::Absent,
                None,
            )
            .await
            .unwrap();
        let identity = crate::endpoint::local_identity::metadata_identity(
            &fs::symlink_metadata(dir.path().join("link")).unwrap(),
            crate::engine::domain::EntryKind::Symlink,
        )
        .unwrap();
        endpoint
            .replace_symlink(
                Path::new("second"),
                Path::new("link"),
                ExpectedDestination::Unchanged(identity),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read_link(dir.path().join("link")).unwrap(),
            Path::new("second")
        );
    }

    #[tokio::test]
    async fn hardlink_update_is_atomic_at_endpoint_boundary() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("first"), b"one").unwrap();
        fs::write(dir.path().join("second"), b"two").unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        endpoint
            .create_hardlink(Path::new("first"), Path::new("link"))
            .await
            .unwrap();
        endpoint
            .create_hardlink(Path::new("second"), Path::new("link"))
            .await
            .unwrap();
        assert_eq!(fs::read(dir.path().join("link")).unwrap(), b"two");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exists_sees_dangling_symlink() {
        let dir = TempDir::new().unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join("link")).unwrap();
        let endpoint = LocalEndpoint::new(dir.path().to_path_buf());
        assert!(endpoint.exists(Path::new("link")).await.unwrap());
        assert!(
            endpoint
                .metadata(Path::new("link"))
                .await
                .unwrap()
                .is_symlink
        );
    }

    #[test]
    fn empty_endpoint_root_means_current_directory() {
        let endpoint = LocalEndpoint::new(PathBuf::new());
        assert_eq!(endpoint.root(), Path::new("."));
        assert_eq!(
            endpoint.native_path(Path::new("dest")),
            Some(PathBuf::from("./dest"))
        );
    }

    #[test]
    fn exposes_native_path() {
        let endpoint = LocalEndpoint::new(PathBuf::from("/tmp/root"));
        assert_eq!(
            endpoint.native_path(Path::new("file")),
            Some(PathBuf::from("/tmp/root/file"))
        );
    }
}
