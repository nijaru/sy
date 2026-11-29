//! One ordinary-file coordinator. Endpoint adapters own I/O and byte strategies;
//! this owner orders backup, capture, preparation, publication and readless ACK.
#[cfg(all(test, unix))]
mod group_tests;
#[cfg(all(test, unix))]
mod tests;
use crate::endpoint::connected::SourceReceipt;
use crate::endpoint::destination::{Destination, DestinationError};
use crate::endpoint::io::{PreparedFile, Preservation, VerificationStatus};
use crate::endpoint::receipt::PublishedDestinationReceipt;
use crate::endpoint::source::Source;
use crate::endpoint::source_capture::{CaptureRequest, SourceCapture};
use crate::endpoint::transfer::{
    MetadataIntent, SourceExpectation, TransferIdentity, TransferOptions,
};
use crate::endpoint::{Endpoint, ExpectedDestination};
use crate::engine::backup::FileBackup;
use crate::engine::domain::{Entry, RelativePath};
use crate::engine::work::TransferSummary;
use crate::remote::fetch::{FetchPolicy, FetchPreservationRequest};
use crate::remote::transfer::{
    RemoteTransferError, TransferMetadata, TransferPreservationRequest, TransferStreamPolicy,
};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("{0}")]
    DestinationGroup(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Local(#[from] crate::error::SyncError),
    #[error("{0}")]
    Rooted(#[from] crate::rooted_fs::RootedFsError),
    #[error("{0}")]
    Transfer(#[from] RemoteTransferError),
    #[error("{0}")]
    Session(#[from] crate::remote::runtime::RemoteSessionError),
    #[error("file operation requires an observed destination identity for {0}")]
    MissingDestination(RelativePath),
    #[error("invalid backup location for {0}")]
    BackupPath(RelativePath),
    #[error("destination {path} committed, but the fetch acknowledgement failed: {reason}")]
    CommittedAckFailed { path: RelativePath, reason: String },
    #[error("file operation failed ({operation}); private staging abort also failed ({abort})")]
    AbortFailed {
        operation: Box<FileError>,
        abort: Box<FileError>,
    },
}

impl FileError {
    /// Classify source changes without treating cleanup, publication or
    /// transport uncertainty as a changed SOURCE capture.
    pub fn is_source_change(&self) -> bool {
        use super::source_change::{local, rooted, session, transfer};
        match self {
            Self::Local(error) => local(error),
            Self::Rooted(error) => rooted(error),
            Self::Transfer(error) => transfer(error),
            Self::Session(error) => session(error),
            _ => false,
        }
    }
}

impl From<DestinationError> for FileError {
    fn from(error: DestinationError) -> Self {
        match error {
            DestinationError::Group(error) => Self::DestinationGroup(error),
            DestinationError::Existing(error) => Self::DestinationGroup(Box::new(error)),
            DestinationError::Local(error) => Self::Local(error),
            DestinationError::Rooted(error) => Self::Rooted(error),
            DestinationError::Session(error) => Self::Session(error),
            DestinationError::BackupPath(path) => Self::BackupPath(path),
            DestinationError::Preservation(error) => Self::Transfer(error),
        }
    }
}

type Result<T> = std::result::Result<T, FileError>;

pub(crate) struct FilePlan<'a> {
    pub source: &'a Entry,
    pub destination_path: &'a RelativePath,
    pub old: Option<&'a Entry>,
    pub metadata: MetadataIntent,
}

/// Minimum existing destination size for unpaced connected delta transfers.
pub const DEFAULT_DELTA_MIN_SIZE: u64 = 10 * 1024 * 1024;

pub(super) const fn connected_delta_min_size(bandwidth_limit: Option<u64>) -> u64 {
    const LOW_BANDWIDTH_BYTES_PER_SEC: u64 = 4 * 1024 * 1024;
    const PACED_DELTA_MIN_SIZE: u64 = 4 * 1024 * 1024;
    // At this cap even a 4 MiB whole transfer uses a full second of the byte
    // budget. On fast links signature exchange and matching can cost more than
    // sending the file, so keep the default when the link speed is unknown.
    match bandwidth_limit {
        Some(rate) if rate > 0 && rate <= LOW_BANDWIDTH_BYTES_PER_SEC => PACED_DELTA_MIN_SIZE,
        _ => DEFAULT_DELTA_MIN_SIZE,
    }
}

pub(crate) struct FileOptions {
    pub run_admission: Arc<crate::endpoint::publication::PublicationAdmission>,
    pub capture: CaptureRequest,
    pub verify: bool,
    pub remove_source_files: bool,
    pub follow_symlinks: bool,
    pub hardlinks: bool,
    pub delta_min_size: u64,
    pub delta_limits: crate::transfer::delta::BasisIndexLimits,
    pub compression: Option<crate::engine::compression::CompressionPolicy>,
    pub rate_limiter: Option<Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
}

/// Every variant owns only destination preparation. A PULL receipt contains no
/// source reader or producer and is completed only after successful publication.
#[must_use = "prepared files must be published or aborted"]
pub(crate) struct PreparedFileOperation {
    admission: Arc<crate::endpoint::publication::PublicationAdmission>,
    stage: DestinationStage,
    source_receipt: Option<SourceReceipt>,
    source: Entry,
    destination: RelativePath,
    update: bool,
}

enum DestinationStage {
    Native {
        file: PreparedFile,
        summary: TransferSummary,
        input: Option<crate::endpoint::source_input::CopiedInput>,
    },
    Connected(crate::remote::transfer::PreparedRemoteFile),
}

pub(crate) struct CompletedFile {
    pub summary: TransferSummary,
    pub receipt: PublishedDestinationReceipt,
    update: bool,
    path: RelativePath,
}

impl CompletedFile {
    pub(crate) fn report(&self, reporter: Option<&crate::sync::output::SyncReporter>) {
        report_transfer(
            reporter,
            self.update,
            &self.path,
            self.summary.file_size,
            self.summary.literal_bytes,
            self.summary.reused_bytes != 0,
        );
    }
}

pub(crate) fn report_transfer(
    reporter: Option<&crate::sync::output::SyncReporter>,
    update: bool,
    path: &RelativePath,
    size: u64,
    literal: u64,
    reused: bool,
) {
    if let Some(reporter) = reporter {
        if update {
            reporter.updated(
                crate::sync::output::ItemizeKind::File,
                path.as_path(),
                size,
                literal,
                reused || literal < size,
            );
        } else {
            reporter.created(
                crate::sync::output::ItemizeKind::File,
                path.as_path(),
                size,
                literal,
            );
        }
    }
}

pub(crate) struct PreparedGroupInput {
    pub owner: crate::rooted_fs::RootedStagedGroup,
    pub flags: Option<u32>,
    pub summary: TransferSummary,
    pub verification: VerificationStatus,
    pub input: Option<crate::endpoint::source_input::CopiedInput>,
    pub source_receipt: Option<SourceReceipt>,
}

impl PreparedFileOperation {
    pub(crate) async fn into_connected_group(
        self,
    ) -> Result<(
        crate::remote::group::destination_client::DestinationGroup,
        TransferSummary,
        crate::endpoint::source_input::CopiedInput,
    )> {
        match self {
            Self {
                stage: DestinationStage::Connected(file),
                source_receipt: None,
                ..
            } => file
                .into_group()
                .await
                .map_err(|error| FileError::DestinationGroup(Box::new(error))),
            other => {
                let operation = FileError::Local(crate::error::SyncError::Config(
                    "connected group adoption requires a connected destination and native SOURCE"
                        .into(),
                ));
                match other.abort().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(FileError::AbortFailed {
                        operation: Box::new(operation),
                        abort: Box::new(abort),
                    }),
                }
            }
        }
    }

    /// Adopt the same private creator; no visible member or SOURCE is opened.
    pub(crate) async fn into_native_group(self) -> Result<PreparedGroupInput> {
        let converted = match self.stage {
            DestinationStage::Native {
                file,
                summary,
                input,
            } => {
                let verification = file.verification();
                file.into_native_group()
                    .await
                    .map(|(owner, flags)| (owner, flags, summary, verification, input))
                    .map_err(FileError::from)
            }
            DestinationStage::Connected(file) => {
                let operation = FileError::Local(crate::error::SyncError::Config(
                    "native group adoption requires a native destination".into(),
                ));
                match file.abort().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(FileError::AbortFailed {
                        operation: Box::new(operation),
                        abort: Box::new(abort.into()),
                    }),
                }
            }
        };
        match converted {
            Ok((owner, flags, summary, verification, input)) => Ok(PreparedGroupInput {
                owner,
                flags,
                summary,
                verification,
                input,
                source_receipt: self.source_receipt,
            }),
            Err(error) => {
                if let Some(receipt) = self.source_receipt {
                    receipt.cancel().await;
                }
                Err(error)
            }
        }
    }

    pub(crate) async fn publish(self) -> Result<CompletedFile> {
        let admission = Arc::clone(&self.admission);
        let _permit = match admission.admit() {
            Ok(permit) => permit,
            Err(_) => {
                let operation = FileError::Rooted(crate::rooted_fs::RootedFsError::CommitCancelled);
                return match self.abort().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(FileError::AbortFailed {
                        operation: Box::new(operation),
                        abort: Box::new(abort),
                    }),
                };
            }
        };
        let published: Result<_> = match self.stage {
            DestinationStage::Native {
                file,
                summary,
                input,
            } => file
                .publish()
                .await
                .map(|(verification, proof)| (summary, verification, proof, input))
                .map_err(Into::into),
            DestinationStage::Connected(file) => file
                .publish()
                .await
                .map(|(summary, proof, input)| {
                    (summary, VerificationStatus::Verified, proof, Some(input))
                })
                .map_err(Into::into),
        };
        let (summary, verification, proof, input) = match published {
            Ok(published) => published,
            Err(error) => {
                if let Some(receipt) = self.source_receipt {
                    receipt.cancel().await;
                }
                return Err(error);
            }
        };
        if let Some(receipt) = self.source_receipt {
            receipt
                .acknowledge()
                .await
                .map_err(|error| FileError::CommittedAckFailed {
                    path: self.destination.clone(),
                    reason: error.to_string(),
                })?;
        }
        Ok(CompletedFile {
            summary,
            receipt: PublishedDestinationReceipt::for_file(
                self.source.path,
                self.destination.clone(),
                self.source.identity,
                &verification,
                proof,
                input,
            ),
            update: self.update,
            path: self.destination,
        })
    }

    pub(crate) async fn abort(self) -> Result<()> {
        let aborted = match self.stage {
            DestinationStage::Native { file, .. } => file.abort().await.map_err(FileError::from),
            DestinationStage::Connected(file) => file.abort().await.map_err(Into::into),
        };
        if let Some(receipt) = self.source_receipt {
            receipt.cancel().await;
        }
        aborted
    }
}

pub(crate) fn validate_endpoints(
    source_endpoint: &Source<'_>,
    destination_endpoint: &Destination<'_>,
    options: &FileOptions,
) -> Result<()> {
    let preservation = crate::protocol::PreservationRequest {
        xattrs: options.capture.preservation.xattrs,
        acls: options.capture.preservation.acl,
        flags: options.capture.flags,
        ..Default::default()
    };
    if let Source::Native(root) = source_endpoint {
        preservation.validate(root.endpoint().capabilities())?;
    }
    if let Destination::Native(endpoint) = destination_endpoint {
        preservation.validate(endpoint.capabilities())?;
    }
    let stream_policy = TransferStreamPolicy {
        preservation: TransferPreservationRequest {
            xattrs: options.capture.preservation.xattrs,
            acls: options.capture.preservation.acl,
        },
        compression: options.compression,
        preserve_flags: options.capture.flags,
    };
    let fetch_preservation = FetchPreservationRequest {
        xattrs: options.capture.preservation.xattrs,
        acls: options.capture.preservation.acl,
        flags: options.capture.flags,
    };
    if let Destination::Connected(endpoint) = destination_endpoint {
        endpoint.validate(stream_policy)?;
    }
    if let Source::Connected(endpoint) = source_endpoint {
        endpoint.validate(&FetchPolicy {
            compression: options.compression,
            rate_limiter: options.rate_limiter.as_ref(),
            preservation: fetch_preservation,
            capabilities: endpoint.remote.capabilities(),
        })?;
        if matches!(destination_endpoint, Destination::Connected(_)) {
            return Err(crate::error::SyncError::Config(
                "connected-to-connected file transfer is unsupported".into(),
            )
            .into());
        }
    }
    Ok(())
}

pub(crate) fn can_use_direct_local_fast_path(
    source_endpoint: &Source<'_>,
    destination_endpoint: &Destination<'_>,
    source: &Entry,
    old: Option<&Entry>,
    options: &FileOptions,
    backup: Option<&FileBackup>,
) -> bool {
    #[cfg(unix)]
    {
        let (Source::Native(root), Destination::Native(destination)) =
            (source_endpoint, destination_endpoint)
        else {
            return false;
        };
        let reflink_candidate =
            cfg!(target_os = "linux") && old.is_some() && source.size >= 16 * 1024 * 1024;
        source.is_file()
            && source.identity.is_some()
            && root.rooted_ref().uses_direct_source_address()
            && destination.acquired_rooted_fs().is_some()
            && !options.verify
            && !options.remove_source_files
            && !options.follow_symlinks
            && options.rate_limiter.is_none()
            && backup.is_none()
            && !options.capture.preservation.xattrs
            && !options.capture.preservation.acl
            && !options.capture.flags
            && !(options.hardlinks && source.hardlink_group.is_some())
            && !reflink_candidate
    }
    #[cfg(not(unix))]
    {
        let _ = (
            source_endpoint,
            destination_endpoint,
            source,
            old,
            options,
            backup,
        );
        false
    }
}

#[cfg(unix)]
type DirectLocalPrepared = (
    PreparedFile,
    TransferSummary,
    Option<crate::endpoint::source_input::CopiedInput>,
);

#[cfg(unix)]
async fn prepare_direct_local_file(
    root: &crate::endpoint::source_root::SourceRoot,
    destination: &crate::endpoint::local::LocalEndpoint,
    source: &Entry,
    destination_path: &RelativePath,
    expected: ExpectedDestination,
    metadata_intent: MetadataIntent,
) -> Result<Option<DirectLocalPrepared>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    let source_rooted = root.rooted();
    let dest_rooted = Arc::new(
        destination
            .acquired_rooted_fs()
            .expect("fast path requires acquired destination root")
            .clone(),
    );
    let source_path = source.path.clone();
    let expected_source_identity = source
        .identity
        .ok_or(RemoteTransferError::MissingSourceIdentity)?;
    let source_size = source.size;
    let dest_relative = destination_path.clone();
    let dest_full_path = destination.root().join(destination_path.as_path());
    let dest_capabilities = *destination.capabilities();
    let source_capabilities = *root.endpoint().capabilities();

    tokio::task::spawn_blocking(move || -> Result<Option<DirectLocalPrepared>> {
        // Validate destination root first, matching the general executor path.
        dest_rooted
            .verify_root_path_blocking()
            .map_err(crate::endpoint::local::map_rooted_fs_error)?;

        let file = source_rooted
            .open_source_input_blocking(&source_path)
            .map_err(crate::endpoint::local::map_source_rooted_fs_error)?;
        let metadata = file.metadata().map_err(crate::error::SyncError::Io)?;
        if !metadata.is_file()
            || metadata.len() != source_size
            || crate::endpoint::source_identity::metadata_identity(
                &metadata,
                crate::engine::domain::EntryKind::File,
            ) != Some(expected_source_identity)
        {
            return Err(crate::endpoint::local::map_source_rooted_fs_error(
                source_rooted.changed_source_read(&source_path),
            )
            .into());
        }
        let version = crate::endpoint::FileVersion::capture_from_metadata(&metadata)?;

        // Check sparseness using the metadata we just captured; only probe
        // SEEK_DATA/SEEK_HOLE when allocated blocks indicate potential holes.
        if source_capabilities.sparse && dest_capabilities.sparse {
            let allocated = metadata.blocks().saturating_mul(512);
            if source_size > 4096
                && allocated < source_size.saturating_sub(4096)
                && crate::endpoint::local::sparse_extent_map_has_holes(
                    file.as_raw_fd(),
                    source_size,
                )
                .unwrap_or(false)
            {
                return Ok(None);
            }
        }

        let resolved = metadata_intent.resolve(version.metadata())?;
        let read = source_rooted
            .begin_direct_source_input_read_blocking(&source_path, &file)
            .map_err(crate::endpoint::local::map_source_rooted_fs_error)?;

        let mut staged = dest_rooted
            .begin_fresh_local_file_blocking(
                &dest_relative,
                crate::endpoint::local::rooted_expected_destination(expected),
                &source_rooted,
                &source_path,
                read.file(),
                source_size,
            )
            .map_err(crate::endpoint::local::map_rooted_fs_error)?;

        let abort_fresh_stage = |staged: crate::rooted_fs::fresh_copy::FreshLocalFile,
                                 operation: crate::error::SyncError|
         -> FileError {
            match staged.abort() {
                Ok(()) => operation.into(),
                Err(abort) => crate::error::SyncError::StagingAbortFailed {
                    operation: operation.to_string(),
                    abort: abort.to_string(),
                }
                .into(),
            }
        };

        let bytes_written = match staged.copy_bytes(read.file(), source_size) {
            Ok(bytes) if bytes == source_size => bytes,
            Ok(_) => {
                let operation = crate::endpoint::local::map_source_rooted_fs_error(
                    source_rooted.changed_source_read(&source_path),
                );
                return Err(abort_fresh_stage(staged, operation));
            }
            Err(error) => {
                return Err(abort_fresh_stage(
                    staged,
                    crate::endpoint::local::map_rooted_fs_error(error),
                ));
            }
        };

        // Finish and verify the SOURCE read window, then close SOURCE before
        // applying metadata or sealing DESTINATION staging.
        let source_verified = read
            .finish()
            .map_err(crate::endpoint::local::map_source_rooted_fs_error)
            .and_then(|()| {
                version.verify(&file, &source_path).map_err(|error| {
                    if matches!(error, crate::error::SyncError::SourceChanged { .. }) {
                        crate::endpoint::local::map_source_rooted_fs_error(
                            source_rooted.changed_source_read(&source_path),
                        )
                    } else {
                        error
                    }
                })
            });
        if let Err(operation) = source_verified {
            return Err(abort_fresh_stage(staged, operation));
        }
        drop(file);

        let mut staged = staged
            .into_staged()
            .map_err(crate::endpoint::local::map_rooted_fs_error)?;
        let abort_stage = |staged: crate::rooted_fs::RootedStagedFile,
                           operation: crate::error::SyncError|
         -> FileError {
            match staged.abort() {
                Ok(()) => operation.into(),
                Err(abort) => crate::error::SyncError::StagingAbortFailed {
                    operation: operation.to_string(),
                    abort: abort.to_string(),
                }
                .into(),
            }
        };

        if let Err(error) = staged
            .apply_metadata_blocking(resolved.unix_mode, resolved.modified)
            .and_then(|()| staged.prepare_publication_blocking())
        {
            return Err(abort_stage(
                staged,
                crate::endpoint::local::map_rooted_fs_error(error),
            ));
        }

        let closed = crate::endpoint::source_input::ClosedInput {
            version: version.identity_bytes(),
            preservation: None,
        };
        let writer = crate::endpoint::local::LocalStagedWriter::from_prepared_staged(
            dest_rooted,
            dest_full_path,
            staged,
        );
        Ok(Some((
            PreparedFile::unverified(Box::new(writer), None),
            TransferSummary {
                file_size: source_size,
                digest: [0; 32],
                literal_bytes: bytes_written,
                reused_bytes: 0,
            },
            closed.with_integrity(None),
        )))
    })
    .await
    .map_err(|error| crate::error::SyncError::Io(std::io::Error::other(error.to_string())))?
}

fn validate_file_plan(
    source_endpoint: &Source<'_>,
    destination_endpoint: &Destination<'_>,
    plan: &FilePlan<'_>,
    options: &FileOptions,
) -> Result<()> {
    let FilePlan {
        source,
        destination_path,
        old,
        ..
    } = *plan;
    if options.hardlinks && source.hardlink_group.is_some() {
        return Err(crate::error::SyncError::Config(
            "selected hardlink members require whole-group execution".into(),
        )
        .into());
    }
    if old.is_some_and(|old| old.path != *destination_path) {
        return Err(crate::error::SyncError::Config(
            "observed destination address differs from transfer target".into(),
        )
        .into());
    }
    if !source.is_file() {
        return Err(RemoteTransferError::InvalidSource.into());
    }
    validate_endpoints(source_endpoint, destination_endpoint, options)?;
    Ok(())
}

/// Immediate ordinary-file execution can pipeline publication after closed
/// SOURCE capture. Explicit preparation (including hardlink adoption) retains
/// its verified FileReady boundary.
pub(crate) async fn execute_file(
    source_endpoint: Source<'_>,
    destination_endpoint: Destination<'_>,
    plan: FilePlan<'_>,
    options: FileOptions,
    backup: Option<FileBackup>,
) -> Result<CompletedFile> {
    if backup.is_none() && !(options.hardlinks && plan.source.hardlink_group.is_some()) {
        if let (Source::Native(root), Destination::Connected(destination)) =
            (&source_endpoint, &destination_endpoint)
        {
            validate_file_plan(&source_endpoint, &destination_endpoint, &plan, &options)?;
            let _work = options
                .run_admission
                .admit()
                .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
            let target = destination
                .prepare_basis(
                    plan.destination_path.clone(),
                    plan.old,
                    options.delta_min_size,
                    options.delta_limits,
                )
                .await?;
            let sent = crate::remote::transfer::send_file_transfer(
                &destination.remote.sender(),
                (*root).clone(),
                plan.source.clone(),
                target,
                TransferMetadata {
                    intent: plan.metadata,
                    xattrs: None,
                    acls: None,
                },
                destination.remote.peer_platform(),
                TransferStreamPolicy {
                    preservation: TransferPreservationRequest {
                        xattrs: options.capture.preservation.xattrs,
                        acls: options.capture.preservation.acl,
                    },
                    compression: options.compression,
                    preserve_flags: options.capture.flags,
                },
            )
            .await?;
            let _publication = match options.run_admission.admit() {
                Ok(permit) => permit,
                Err(_) => {
                    let operation =
                        FileError::Rooted(crate::rooted_fs::RootedFsError::CommitCancelled);
                    return match sent.abort().await {
                        Ok(()) => Err(operation),
                        Err(abort) => Err(FileError::AbortFailed {
                            operation: Box::new(operation),
                            abort: Box::new(abort.into()),
                        }),
                    };
                }
            };
            let (summary, proof, input) = sent.publish().await?;
            return Ok(CompletedFile {
                summary,
                receipt: PublishedDestinationReceipt::for_file(
                    plan.source.path.clone(),
                    plan.destination_path.clone(),
                    plan.source.identity,
                    &VerificationStatus::Verified,
                    proof,
                    Some(input),
                ),
                update: plan.old.is_some(),
                path: plan.destination_path.clone(),
            });
        }
    }
    prepare_file(source_endpoint, destination_endpoint, plan, options, backup)
        .await?
        .publish()
        .await
}

/// Prepare one planned ordinary file. Pair selection below is byte strategy,
/// not directional synchronization policy; no branch may publish.
pub(crate) async fn prepare_file(
    source_endpoint: Source<'_>,
    destination_endpoint: Destination<'_>,
    plan: FilePlan<'_>,
    options: FileOptions,
    backup: Option<FileBackup>,
) -> Result<PreparedFileOperation> {
    let FilePlan {
        source,
        destination_path,
        old,
        metadata,
    } = plan;
    let admission = Arc::clone(&options.run_admission);
    let _work = admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    validate_file_plan(
        &source_endpoint,
        &destination_endpoint,
        &FilePlan {
            source,
            destination_path,
            old,
            metadata,
        },
        &options,
    )?;
    let stream_policy = TransferStreamPolicy {
        preservation: TransferPreservationRequest {
            xattrs: options.capture.preservation.xattrs,
            acls: options.capture.preservation.acl,
        },
        compression: options.compression,
        preserve_flags: options.capture.flags,
    };
    let fetch_preservation = FetchPreservationRequest {
        xattrs: options.capture.preservation.xattrs,
        acls: options.capture.preservation.acl,
        flags: options.capture.flags,
    };
    let expected = match old {
        Some(old) => ExpectedDestination::Unchanged(
            old.identity
                .ok_or_else(|| FileError::MissingDestination(old.path.clone()))?,
        ),
        None => ExpectedDestination::Absent,
    };
    // Complete destination backups before any actual main SOURCE acquisition.
    if let (Some(backup), Some(old)) = (backup, old.filter(|old| old.is_file())) {
        backup
            .prepare(
                &destination_endpoint,
                &old.path,
                old.identity
                    .ok_or_else(|| FileError::MissingDestination(old.path.clone()))?,
            )
            .await?;
    }
    let (stage, source_receipt) = match (source_endpoint, destination_endpoint) {
        (Source::Native(root), Destination::Native(destination)) => {
            #[cfg(unix)]
            if can_use_direct_local_fast_path(
                &Source::Native(root),
                &Destination::Native(destination),
                source,
                old,
                &options,
                None,
            ) {
                if let Some((file, summary, input)) = prepare_direct_local_file(
                    root,
                    destination,
                    source,
                    destination_path,
                    expected,
                    metadata,
                )
                .await?
                {
                    return Ok(PreparedFileOperation {
                        admission: options.run_admission,
                        stage: DestinationStage::Native {
                            file,
                            summary,
                            input,
                        },
                        source_receipt: None,
                        source: source.clone(),
                        destination: destination_path.clone(),
                        update: old.is_some(),
                    });
                }
            }
            let source_endpoint = root.endpoint();
            let capture =
                SourceCapture::open_candidate(root.clone(), source.clone(), options.capture)
                    .await?;
            let prepared = crate::endpoint::transfer::prepare_captured_file(
                &source_endpoint,
                source.path.as_path(),
                destination,
                destination_path.as_path(),
                TransferOptions {
                    update: old.is_some(),
                    // Optional SOURCE retirement requires strong equality even
                    // when ordinary --verify was not requested.
                    verify: options.verify || options.remove_source_files,
                    follow_symlinks: options.follow_symlinks,
                    rate_limiter: options.rate_limiter,
                    identity: TransferIdentity {
                        source: SourceExpectation::Scanned(
                            source
                                .identity
                                .ok_or(RemoteTransferError::MissingSourceIdentity)?,
                        ),
                        destination: expected,
                    },
                    preservation: Preservation::default(),
                    preservation_request: options.capture.preservation,
                    preserve_flags: options.capture.flags,
                    metadata,
                },
                capture,
            )
            .await?;
            let (file, summary, input) = prepared.into_prepared();
            (
                DestinationStage::Native {
                    file,
                    summary,
                    input,
                },
                None,
            )
        }
        (Source::Native(root), Destination::Connected(destination)) => {
            let target = destination
                .prepare_basis(
                    destination_path.clone(),
                    old,
                    options.delta_min_size,
                    options.delta_limits,
                )
                .await?;
            let capture =
                SourceCapture::open_candidate(root.clone(), source.clone(), options.capture)
                    .await?;
            let prepared = destination
                .prepare(
                    capture,
                    target,
                    TransferMetadata {
                        intent: metadata,
                        xattrs: None,
                        acls: None,
                    },
                    stream_policy,
                )
                .await?;
            (DestinationStage::Connected(prepared), None)
        }
        (Source::Connected(source_endpoint), Destination::Native(destination)) => {
            let policy = FetchPolicy {
                compression: options.compression,
                rate_limiter: options.rate_limiter.as_ref(),
                preservation: fetch_preservation,
                capabilities: source_endpoint.remote.capabilities(),
            };
            if let Some(old) = old.filter(|old| {
                crate::remote::delta_pull::candidate(
                    old,
                    options.delta_min_size,
                    policy.capabilities,
                )
            }) {
                let (file, summary, receipt) = crate::remote::delta_pull::prepare_delta(
                    &source_endpoint.remote.sender(),
                    source,
                    source_endpoint.remote.peer_platform(),
                    crate::remote::delta_pull::PullTarget {
                        endpoint: destination.clone(),
                        path: destination_path.clone(),
                        old: old.clone(),
                        metadata,
                    },
                    policy,
                )
                .await?;
                (
                    DestinationStage::Native {
                        file,
                        summary,
                        input: None,
                    },
                    Some(receipt),
                )
            } else {
                let staged = destination
                    .begin_write(destination_path.as_path(), expected)
                    .await?;
                let (capture, staged, receipt) =
                    source_endpoint.capture_into(source, staged, policy).await?;
                let result = async {
                    let resolved = metadata
                        .resolve(&capture.metadata)
                        .and_then(|resolved| resolved.staged());
                    let resolved = match resolved {
                        Ok(resolved) => resolved,
                        Err(operation) => {
                            crate::endpoint::io::abort_staged_writer(staged, &operation).await?;
                            return Err(operation);
                        }
                    };
                    crate::endpoint::io::prepare_staged_file(
                        staged,
                        &resolved,
                        &capture.payload.preservation,
                        Some(blake3::Hash::from_bytes(capture.payload.summary.digest)),
                        capture.flags,
                    )
                    .await?
                    .into_prepared()
                }
                .await;
                let file = match result {
                    Ok(file) => file,
                    Err(error) => {
                        receipt.cancel().await;
                        return Err(error.into());
                    }
                };
                (
                    DestinationStage::Native {
                        file,
                        summary: capture.payload.summary,
                        input: None,
                    },
                    Some(receipt),
                )
            }
        }
        (Source::Connected(_), Destination::Connected(_)) => {
            unreachable!("rejected before effects")
        }
    };
    Ok(PreparedFileOperation {
        admission: options.run_admission,
        stage,
        source_receipt,
        source: source.clone(),
        destination: destination_path.clone(),
        update: old.is_some(),
    })
}

#[cfg(all(test, unix))]
mod fresh_tests {
    use super::*;
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    use futures::TryStreamExt;

    #[tokio::test]
    async fn single_file_direct_copy_checks_source_after_native_copy() {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let content = vec![17; 256 * 1024];
        std::fs::write(source_dir.path().join("file"), &content).unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(source_dir.path().into())
            .await
            .unwrap()
            .with_direct_address();
        let entries: Vec<_> = source
            .entries(Default::default())
            .try_collect()
            .await
            .unwrap();
        let destination = crate::endpoint::local::LocalEndpoint::new(destination_dir.path().into());
        let rooted = destination.rooted_fs(false).await.unwrap();
        let (reached, ready) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        rooted.pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::AfterFreshCopy,
                reached,
                resume: wait,
            },
        );
        let entry = entries.into_iter().next().unwrap();
        let task = tokio::spawn(async move {
            prepare_direct_local_file(
                &source,
                &destination,
                &entry,
                &entry.path,
                ExpectedDestination::Absent,
                MetadataIntent::default(),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        std::fs::write(source_dir.path().join("file"), vec![19; content.len()]).unwrap();
        resume.send(()).unwrap();
        let error = match task.await.unwrap() {
            Err(error) => error,
            Ok(_) => panic!("changed direct SOURCE was accepted"),
        };
        assert!(error.is_source_change(), "{error:?}");
        assert!(!destination_dir.path().join("file").exists());
        assert_eq!(
            std::fs::read_dir(destination_dir.path()).unwrap().count(),
            0
        );
    }
}
