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
    /// A changed input can dirty a watch run. Cleanup/publication/transport
    /// uncertainty is not a reason to blindly retry a SOURCE capture.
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

/// Initial connected delta policy; tune only with representative desktop measurements.
pub const DEFAULT_DELTA_MIN_SIZE: u64 = 10 * 1024 * 1024;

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
    validate_endpoints(&source_endpoint, &destination_endpoint, &options)?;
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
            let source_endpoint = root.endpoint();
            let capture =
                SourceCapture::open_candidate(root.clone(), source.clone(), options.capture)
                    .await?;
            let expected = match expected {
                ExpectedDestination::Unchanged(identity) => {
                    let rooted = destination.rooted_fs(false).await?.as_ref().clone();
                    ExpectedDestination::Unchanged(
                        tokio::task::spawn_blocking(move || {
                            rooted.retired_destination_identity_blocking(identity)
                        })
                        .await
                        .map_err(|error| {
                            crate::rooted_fs::RootedFsError::Worker(error.to_string())
                        })??,
                    )
                }
                expected => expected,
            };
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
