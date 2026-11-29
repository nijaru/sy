//! Directory setup and postorder finalization share one SOURCE/DEST policy.
//! Neither operation is a subtree transaction or permission rollback.
use crate::endpoint::destination::{Destination, DestinationError, MetadataUpdate};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::source::{Source, SourceError};
use crate::endpoint::source_capture::CaptureRequest;
use crate::endpoint::transfer::ModeIntent;
use crate::engine::domain::{Entry, EntryIdentity, RelativePath, Timestamp};
use crate::engine::finalize_journal::{DirectoryTarget, FinalizeMetadata, TimeIntent};
use crate::error::SyncError;
use std::sync::Arc;

#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Destination(#[from] DestinationError),
    #[error(transparent)]
    Admission(#[from] crate::rooted_fs::RootedFsError),
    #[error(transparent)]
    Policy(#[from] SyncError),
    #[error("directory operation requires a bound directory candidate or prepared destination")]
    InvalidShape,
    #[error("connected-to-connected directory work is unsupported")]
    ConnectedToConnected,
}
type Result<T> = std::result::Result<T, DirectoryError>;

pub(crate) struct DirectoryOptions {
    pub admission: Arc<PublicationAdmission>,
    pub capture: CaptureRequest,
}

#[must_use = "prepared directory creation must be published or discarded"]
pub(crate) struct PreparedDirectory<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    private: bool,
    admission: Arc<PublicationAdmission>,
}

#[must_use = "captured directory metadata must be published or discarded"]
pub(crate) struct PreparedDirectoryMetadata<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    expected: EntryIdentity,
    update: MetadataUpdate,
    admission: Arc<PublicationAdmission>,
}

fn placement(source: &Source<'_>, destination: &Destination<'_>) -> Result<()> {
    if matches!(source, Source::Connected(_)) && destination.connected() {
        return Err(DirectoryError::ConnectedToConnected);
    }
    Ok(())
}

pub(crate) async fn prepare_create<'a>(
    source: Source<'_>,
    destination: Destination<'a>,
    candidate: &Entry,
    path: &RelativePath,
    private: bool,
    options: DirectoryOptions,
) -> Result<PreparedDirectory<'a>> {
    if !candidate.is_directory() || candidate.identity.is_none() {
        return Err(DirectoryError::InvalidShape);
    }
    placement(&source, &destination)?;
    let work = options
        .admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    // Refuse unsupported final preservation before exposing a new directory,
    // but acquire its actual requested metadata only at finalization.
    source.validate_metadata(options.capture)?;
    destination.validate_metadata(options.capture)?;
    destination.validate_mutation()?;
    let capture = source
        .capture_metadata(candidate, CaptureRequest::default())
        .await?;
    if !capture.metadata.is_dir {
        return Err(DirectoryError::InvalidShape);
    }
    drop(capture);
    drop(work);
    Ok(PreparedDirectory {
        destination,
        path: path.clone(),
        private,
        admission: options.admission,
    })
}

pub(crate) async fn prepare_finalize<'a>(
    source: Source<'_>,
    destination: Destination<'a>,
    metadata: FinalizeMetadata,
    options: DirectoryOptions,
) -> Result<PreparedDirectoryMetadata<'a>> {
    let expected = finalize_target(&metadata)?;
    placement(&source, &destination)?;
    let work = options
        .admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let request = if metadata.preserve_source {
        options.capture
    } else {
        CaptureRequest::default()
    };
    source.validate_metadata(request)?;
    destination.validate_metadata(request)?;
    let captured = if metadata.preserve_source {
        let mut candidate = Entry::directory(metadata.source_path.clone(), Timestamp::UNIX_EPOCH);
        candidate.identity = Some(metadata.source_identity);
        let captured = source.capture_metadata(&candidate, request).await?;
        if !captured.metadata.is_dir {
            return Err(DirectoryError::InvalidShape);
        }
        Some(captured)
    } else {
        None
    };
    let update = finalize_update(&metadata, captured)?;
    drop(work);
    Ok(PreparedDirectoryMetadata {
        destination,
        path: metadata.path,
        expected,
        update,
        admission: options.admission,
    })
}

fn finalize_target(metadata: &FinalizeMetadata) -> Result<EntryIdentity> {
    let DirectoryTarget::Observed(expected) = metadata.target else {
        return Err(DirectoryError::InvalidShape);
    };
    if (!metadata.preserve_source
        && (metadata.unix_mode == Some(ModeIntent::Source)
            || metadata.modified == Some(TimeIntent::Source)))
        || matches!(metadata.unix_mode, Some(ModeIntent::Exact(value)) if value & !0o7777 != 0)
        || matches!(metadata.modified, Some(TimeIntent::Exact(value)) if value.to_system_time().is_none())
    {
        return Err(DirectoryError::InvalidShape);
    }
    Ok(expected)
}

fn finalize_update(
    metadata: &FinalizeMetadata,
    captured: Option<crate::endpoint::source_metadata::CapturedMetadata>,
) -> Result<MetadataUpdate> {
    let unix_mode = match metadata.unix_mode {
        None => None,
        Some(ModeIntent::Exact(value)) if value & !0o7777 == 0 => Some(value),
        Some(ModeIntent::Exact(_)) => return Err(DirectoryError::InvalidShape),
        Some(ModeIntent::Source) => {
            let Some(captured) = &captured else {
                return Err(DirectoryError::InvalidShape);
            };
            #[cfg(unix)]
            {
                Some(captured.metadata.mode & 0o7777)
            }
            #[cfg(not(unix))]
            {
                let _ = captured;
                return Err(DirectoryError::InvalidShape);
            }
        }
    };
    let modified = match metadata.modified {
        None => None,
        Some(TimeIntent::Exact(value)) => Some(value),
        Some(TimeIntent::Source) => {
            let Some(captured) = &captured else {
                return Err(DirectoryError::InvalidShape);
            };
            Some(
                Timestamp::from_system_time(captured.metadata.modified).ok_or_else(|| {
                    SyncError::Config("SOURCE directory timestamp is out of range".into())
                })?,
            )
        }
    };
    let (preservation, flags) = captured
        .map(|captured| (captured.preservation, captured.flags))
        .unwrap_or_default();
    Ok(MetadataUpdate {
        unix_mode,
        modified,
        preservation,
        flags,
    })
}

/// Local directory operations share a native worker for closed SOURCE capture
/// and destination publication. Connected roles retain the same phase helpers.
pub(crate) async fn create(
    source: Source<'_>,
    destination: Destination<'_>,
    candidate: &Entry,
    path: &RelativePath,
    private: bool,
    options: DirectoryOptions,
) -> Result<EntryIdentity> {
    if let (Source::Native(source), Destination::Native(destination)) = (&source, &destination) {
        if !candidate.is_directory() || candidate.identity.is_none() {
            return Err(DirectoryError::InvalidShape);
        }
        // Validate requested final preservation before exposing working mode.
        Source::Native(source).validate_metadata(options.capture)?;
        Destination::Native(destination).validate_metadata(options.capture)?;
        let source = source.rooted();
        let destination = destination.rooted_fs(false).await?.as_ref().clone();
        let candidate = candidate.clone();
        let path = path.clone();
        return tokio::task::spawn_blocking(move || {
            let _work = options
                .admission
                .admit()
                .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
            let capture = crate::endpoint::source_metadata::CapturedMetadata::capture_blocking(
                source,
                candidate,
                CaptureRequest::default().into(),
            )?;
            if !capture.metadata.is_dir {
                return Err(DirectoryError::InvalidShape);
            }
            destination.verify_root_path_blocking()?;
            let identity = destination.create_directory_with_access_blocking(&path, private)?;
            crate::endpoint::local::verify_committed_root(
                &destination,
                &destination.root_path().join(path.as_path()),
            )?;
            Ok(identity)
        })
        .await
        .map_err(|e| crate::rooted_fs::RootedFsError::Worker(e.to_string()))?;
    }
    prepare_create(source, destination, candidate, path, private, options)
        .await?
        .publish()
        .await
}

pub(crate) async fn prepare_existing(
    source: Source<'_>,
    destination: Destination<'_>,
    candidate: &Entry,
    path: &RelativePath,
    expected: EntryIdentity,
    allow_narrow: bool,
    admission: &PublicationAdmission,
) -> Result<EntryIdentity> {
    if !candidate.is_directory() || candidate.identity.is_none() {
        return Err(DirectoryError::InvalidShape);
    }
    placement(&source, &destination)?;
    let _work = admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let capture = source.capture_directory_access(candidate).await?;
    if !capture.metadata.is_dir {
        return Err(DirectoryError::InvalidShape);
    }
    #[cfg(unix)]
    {
        let access = crate::rooted_fs::DirectoryAccess {
            source_mode: capture.metadata.mode & 0o7777,
            allow_narrow,
            source_acl: capture.directory_acl,
        };
        Ok(destination
            .prepare_existing_directory(path, expected, access)
            .await?)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, expected, allow_narrow);
        Err(crate::rooted_fs::RootedFsError::UnsupportedPlatform.into())
    }
}

pub(crate) async fn finalize(
    source: Source<'_>,
    destination: Destination<'_>,
    metadata: FinalizeMetadata,
    options: DirectoryOptions,
) -> Result<()> {
    if let (Source::Native(source), Destination::Native(destination)) = (&source, &destination) {
        if !options.capture.preservation.xattrs
            && !options.capture.preservation.acl
            && !options.capture.flags
        {
            let expected = finalize_target(&metadata)?;
            let source = source.rooted();
            let destination = destination.rooted_fs(false).await?.as_ref().clone();
            return tokio::task::spawn_blocking(move || {
                let _work = options
                    .admission
                    .admit()
                    .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
                let captured = if metadata.preserve_source {
                    let mut candidate =
                        Entry::directory(metadata.source_path.clone(), Timestamp::UNIX_EPOCH);
                    candidate.identity = Some(metadata.source_identity);
                    let captured =
                        crate::endpoint::source_metadata::CapturedMetadata::capture_blocking(
                            source,
                            candidate,
                            CaptureRequest::default().into(),
                        )?;
                    if !captured.metadata.is_dir {
                        return Err(DirectoryError::InvalidShape);
                    }
                    Some(captured)
                } else {
                    None
                };
                let update = finalize_update(&metadata, captured)?;
                destination.verify_root_path_blocking()?;
                destination.finalize_directory_blocking(
                    &metadata.path,
                    expected,
                    update.unix_mode,
                    update.modified,
                    &crate::rooted_fs::DirectoryPreservation::default(),
                )?;
                crate::endpoint::local::verify_committed_root(
                    &destination,
                    &destination.root_path().join(metadata.path.as_path()),
                )?;
                Ok(())
            })
            .await
            .map_err(|e| crate::rooted_fs::RootedFsError::Worker(e.to_string()))?;
        }
    }
    prepare_finalize(source, destination, metadata, options)
        .await?
        .publish()
        .await
}

impl PreparedDirectory<'_> {
    pub(crate) async fn publish(self) -> Result<EntryIdentity> {
        let _work = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        Ok(self
            .destination
            .create_directory(&self.path, self.private)
            .await?)
    }
}
impl PreparedDirectoryMetadata<'_> {
    pub(crate) async fn publish(self) -> Result<()> {
        let _work = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        Ok(self
            .destination
            .finalize_directory(&self.path, self.expected, self.update)
            .await?)
    }
}
