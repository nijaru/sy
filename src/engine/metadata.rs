//! Ordinary file/link metadata policy: capture actual SOURCE state, close its
//! input, then publish through the destination role. Directory finalization has
//! its own postorder lifecycle.
#[cfg(all(test, unix))]
#[path = "metadata/boundary_tests.rs"]
mod boundary_tests;
#[cfg(all(test, unix))]
mod link_tests;
#[cfg(all(test, unix))]
mod tests;

use crate::endpoint::destination::{Destination, DestinationError, MetadataUpdate};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::source::{Source, SourceError};
use crate::endpoint::source_capture::CaptureRequest;
use crate::endpoint::source_metadata::CapturedMetadata;
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::planner::ExecutionPolicy;
use crate::error::SyncError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Destination(#[from] DestinationError),
    #[error(transparent)]
    Policy(#[from] SyncError),
    #[error("metadata requires matching regular-file or symlink SOURCE and DEST entries")]
    InvalidShape,
    #[error("metadata requires an observed destination identity for {0}")]
    MissingDestination(RelativePath),
    #[error("connected-to-connected metadata is unsupported")]
    ConnectedToConnected,
    #[error(transparent)]
    Admission(#[from] crate::rooted_fs::RootedFsError),
}

impl MetadataError {
    pub(crate) fn is_source_change(&self) -> bool {
        match self {
            Self::Source(error) => error.is_source_change(),
            Self::Destination(error) => error.is_source_change(),
            _ => false,
        }
    }
}

type Result<T> = std::result::Result<T, MetadataError>;

pub(crate) struct MetadataOptions {
    pub admission: Arc<PublicationAdmission>,
    pub capture: CaptureRequest,
    pub policy: ExecutionPolicy,
}

/// Only destination placement, resolved values and observations remain. Dropping
/// this before publication is harmless: no destination stage or setter exists.
#[must_use = "captured metadata must be published or explicitly discarded"]
pub(crate) struct PreparedMetadata<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    kind: EntryKind,
    expected: EntryIdentity,
    update: MetadataUpdate,
    admission: Arc<PublicationAdmission>,
}

pub(crate) struct CompletedMetadata {
    pub identity: EntryIdentity,
    pub unix_mode: Option<u32>,
    pub modified: Option<Timestamp>,
}

pub(crate) async fn prepare<'a>(
    source_endpoint: Source<'_>,
    destination_endpoint: Destination<'a>,
    source: &Entry,
    destination: &Entry,
    options: MetadataOptions,
) -> Result<PreparedMetadata<'a>> {
    if source.kind != destination.kind || !(source.is_file() || source.is_symlink()) {
        return Err(MetadataError::InvalidShape);
    }
    let expected = destination
        .identity
        .ok_or_else(|| MetadataError::MissingDestination(destination.path.clone()))?;
    if matches!(source_endpoint, Source::Connected(_)) && destination_endpoint.connected() {
        return Err(MetadataError::ConnectedToConnected);
    }
    let work = options
        .admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let update = if source.is_symlink() {
        // Portable link preservation is time-only. Capturing its literal text
        // never authorizes copying that payload during metadata-only work.
        source_endpoint.validate_link()?;
        destination_endpoint.validate_metadata(CaptureRequest::default())?;
        let captured = source_endpoint.capture_link(source).await?;
        MetadataUpdate {
            unix_mode: None,
            modified: options.policy.preserve_times.then_some(captured.modified),
            preservation: Default::default(),
            flags: None,
        }
    } else {
        source_endpoint.validate_metadata(options.capture)?;
        destination_endpoint.validate_metadata(options.capture)?;
        let captured = source_endpoint
            .capture_metadata(source, options.capture)
            .await?;
        resolve(captured, options.policy)?
    };
    drop(work);
    Ok(PreparedMetadata {
        destination: destination_endpoint,
        path: destination.path.clone(),
        kind: destination.kind,
        expected,
        update,
        admission: options.admission,
    })
}

impl PreparedMetadata<'_> {
    pub(crate) async fn publish(self) -> Result<CompletedMetadata> {
        let _work = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        let unix_mode = self.update.unix_mode;
        let modified = self.update.modified;
        let identity = self
            .destination
            .apply_metadata(&self.path, self.kind, self.expected, self.update)
            .await?;
        Ok(CompletedMetadata {
            identity,
            unix_mode,
            modified,
        })
    }
}

pub(crate) fn resolve(
    captured: CapturedMetadata,
    policy: ExecutionPolicy,
) -> std::result::Result<MetadataUpdate, SyncError> {
    #[cfg(unix)]
    let unix_mode = policy
        .preserve_permissions
        .then_some(captured.metadata.mode & 0o7777);
    #[cfg(not(unix))]
    let unix_mode = None;
    let modified = if policy.preserve_times {
        Some(
            Timestamp::from_system_time(captured.metadata.modified).ok_or_else(|| {
                SyncError::Config("SOURCE metadata timestamp is out of range".into())
            })?,
        )
    } else {
        None
    };
    Ok(MetadataUpdate {
        unix_mode,
        modified,
        preservation: captured.preservation,
        flags: captured.flags,
    })
}
