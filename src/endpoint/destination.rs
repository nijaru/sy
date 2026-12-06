//! Destination operations shared by native and connected placement. These
//! adapters perform I/O; the engine decides backup and deletion ordering.
use super::connected::ConnectedDestination;
use super::local::LocalEndpoint;
use super::Endpoint;
use crate::engine::backup::BackupAddress;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, RemovalOutcome, Timestamp};
use crate::protocol::FrameKind;
use std::path::Path;

pub(crate) enum Destination<'a> {
    Native(&'a LocalEndpoint),
    Connected(ConnectedDestination<'a>),
}

/// Resolved metadata values. This contains no SOURCE handle or scan authority.
pub(crate) struct MetadataUpdate {
    pub unix_mode: Option<u32>,
    pub modified: Option<Timestamp>,
    pub preservation: super::io::Preservation,
    pub flags: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum DestinationError {
    #[error(transparent)]
    Existing(#[from] super::existing::ExistingDestinationError),
    #[error("{0}")]
    Group(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Local(#[from] crate::error::SyncError),
    #[error("{0}")]
    Rooted(#[from] crate::rooted_fs::RootedFsError),
    #[error("{0}")]
    Session(#[from] crate::remote::runtime::RemoteSessionError),
    #[error(transparent)]
    Preservation(#[from] crate::remote::transfer::RemoteTransferError),
    #[error("invalid backup location for {0}")]
    BackupPath(RelativePath),
}

type Result<T> = std::result::Result<T, DestinationError>;

impl Destination<'_> {
    pub(crate) fn connected(&self) -> bool {
        matches!(self, Self::Connected(_))
    }

    pub(crate) fn validate_mutation(&self) -> Result<()> {
        if let Self::Connected(endpoint) = self {
            endpoint.remote.require_push(FrameKind::Mutation)?;
        }
        Ok(())
    }

    pub(crate) fn validate_metadata(
        &self,
        request: super::source_capture::CaptureRequest,
    ) -> Result<()> {
        let capabilities = match self {
            Self::Native(endpoint) => endpoint.capabilities(),
            Self::Connected(endpoint) => {
                endpoint.remote.require_push(FrameKind::Metadata)?;
                endpoint.remote.capabilities()
            }
        };
        crate::protocol::PreservationRequest {
            xattrs: request.preservation.xattrs,
            acls: request.preservation.acl,
            flags: request.flags,
            ..Default::default()
        }
        .validate(capabilities)?;
        Ok(())
    }

    pub(crate) async fn apply_metadata(
        &self,
        path: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        update: MetadataUpdate,
    ) -> Result<EntryIdentity> {
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    let identity = rooted.apply_metadata_action_blocking(
                        &path,
                        kind,
                        expected,
                        update.unix_mode,
                        update.modified,
                        &crate::rooted_fs::MetadataPreservation {
                            xattrs: update.preservation.xattrs.as_deref(),
                            acl: update.preservation.acl.as_deref(),
                            bsd_flags: update.flags,
                        },
                    )?;
                    super::local::verify_committed_root(
                        &rooted,
                        &rooted.root_path().join(path.as_path()),
                    )?;
                    Ok::<_, DestinationError>(identity)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))?
            }
            Self::Connected(endpoint) => {
                endpoint.remote.require_push(FrameKind::Metadata)?;
                let metadata = crate::remote::runtime::metadata::observed_metadata(
                    path,
                    kind,
                    expected,
                    update.unix_mode,
                    update.modified,
                    &crate::rooted_fs::MetadataPreservation {
                        xattrs: update.preservation.xattrs.as_deref(),
                        acl: update.preservation.acl.as_deref(),
                        bsd_flags: update.flags,
                    },
                )
                .map_err(crate::remote::runtime::RemoteSessionError::from)?;
                Ok(endpoint.remote.apply_metadata(metadata).await?)
            }
        }
    }

    pub(crate) async fn create_directory(
        &self,
        path: &RelativePath,
        private: bool,
    ) -> Result<EntryIdentity> {
        self.validate_mutation()?;
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    let identity = rooted.create_directory_with_access_blocking(&path, private)?;
                    super::local::verify_committed_root(
                        &rooted,
                        &rooted.root_path().join(path.as_path()),
                    )?;
                    Ok::<_, DestinationError>(identity)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))?
            }
            Self::Connected(endpoint) => Ok(endpoint
                .remote
                .create_directory_with_access(path, private)
                .await?),
        }
    }

    pub(crate) async fn prepare_existing_directory(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        access: crate::rooted_fs::DirectoryAccess,
    ) -> Result<EntryIdentity> {
        self.validate_mutation()?;
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    let identity =
                        rooted.prepare_existing_directory_blocking(&path, expected, access)?;
                    super::local::verify_committed_root(
                        &rooted,
                        &rooted.root_path().join(path.as_path()),
                    )?;
                    Ok::<_, DestinationError>(identity)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))?
            }
            Self::Connected(endpoint) => Ok(endpoint
                .remote
                .prepare_existing_directory(path, expected, access)
                .await?),
        }
    }

    pub(crate) async fn finalize_directory(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        update: MetadataUpdate,
    ) -> Result<()> {
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    rooted.finalize_directory_blocking(
                        &path,
                        expected,
                        update.unix_mode,
                        update.modified,
                        &crate::rooted_fs::DirectoryPreservation {
                            xattrs: update.preservation.xattrs,
                            acl: update.preservation.acl,
                            bsd_flags: update.flags,
                        },
                    )?;
                    super::local::verify_committed_root(
                        &rooted,
                        &rooted.root_path().join(path.as_path()),
                    )?;
                    Ok::<_, DestinationError>(())
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))?
            }
            Self::Connected(endpoint) => {
                endpoint
                    .remote
                    .finalize_directory_metadata(
                        path,
                        expected,
                        update.unix_mode,
                        update.modified,
                        &crate::rooted_fs::DirectoryPreservation {
                            xattrs: update.preservation.xattrs,
                            acl: update.preservation.acl,
                            bsd_flags: update.flags,
                        },
                    )
                    .await?;
                Ok(())
            }
        }
    }

    pub(crate) async fn publish_link(
        &self,
        path: &RelativePath,
        target: &Path,
        expected: Option<EntryIdentity>,
        modified: Option<Timestamp>,
    ) -> Result<crate::rooted_fs::PublishedEntryProof> {
        self.validate_mutation()?;
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                let target = target.to_path_buf();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    let expected = expected.map_or(
                        super::ExpectedDestination::Absent,
                        super::ExpectedDestination::Unchanged,
                    );
                    let proof =
                        rooted.publish_symlink_blocking(&path, &target, expected, modified)?;
                    super::local::verify_committed_root(
                        &rooted,
                        &rooted.root_path().join(path.as_path()),
                    )?;
                    Ok::<_, DestinationError>(proof)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))?
            }
            Self::Connected(endpoint) => Ok(endpoint
                .remote
                .replace_symlink(path, target, expected, modified)
                .await?),
        }
    }

    pub(crate) async fn respell_file(
        &self,
        old_path: &RelativePath,
        desired_path: &RelativePath,
        expected: EntryIdentity,
        verify_source: impl FnOnce() -> crate::rooted_fs::Result<()> + Send + 'static,
    ) -> Result<()> {
        let worker_error = |error: tokio::task::JoinError| {
            crate::rooted_fs::RootedFsError::Worker(error.to_string())
        };
        match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let old_path = old_path.clone();
                let desired_path = desired_path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.respell_file_blocking(&old_path, &desired_path, expected, verify_source)
                })
                .await
                .map_err(worker_error)??;
            }
            Self::Connected(endpoint) => {
                // Never send mutation authority based only on the local scan.
                tokio::task::spawn_blocking(verify_source)
                    .await
                    .map_err(worker_error)??;
                endpoint
                    .remote
                    .respell_file(old_path, desired_path, expected)
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn backup_file(
        &self,
        source: &RelativePath,
        expected: EntryIdentity,
        address: BackupAddress,
        directory: Option<&Path>,
        root: Option<&crate::rooted_fs::backup::BackupRoot>,
    ) -> Result<()> {
        self.validate_mutation()?;
        match self {
            Self::Native(endpoint) => {
                let path = match address {
                    BackupAddress::Main(path) => endpoint.root().join(path.as_path()),
                    BackupAddress::FixedRoot(path) => directory
                        .ok_or_else(|| DestinationError::BackupPath(source.clone()))?
                        .join(path.as_path()),
                };
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let source = source.clone();
                let root = root.cloned();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    rooted.backup_file_with_root_blocking(
                        &source,
                        &path,
                        expected,
                        root.as_ref(),
                    )?;
                    super::local::verify_committed_root(&rooted, &path)?;
                    Ok::<_, DestinationError>(())
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))??;
            }
            Self::Connected(endpoint) => {
                let BackupAddress::Main(path) = address else {
                    return Err(DestinationError::BackupPath(source.clone()));
                };
                endpoint.remote.copy_file(source, &path, expected).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn remove(
        &self,
        path: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<RemovalOutcome> {
        self.validate_mutation()?;
        let outcome = match self {
            Self::Native(endpoint) => {
                let rooted = endpoint.rooted_fs(false).await?.as_ref().clone();
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.verify_root_path_blocking()?;
                    let outcome = rooted.remove_destination_blocking(
                        &path,
                        kind == EntryKind::Directory,
                        Some(expected),
                    )?;
                    outcome.verify_local_root(&rooted, &path)?;
                    Ok::<_, crate::rooted_fs::RootedFsError>(outcome)
                })
                .await
                .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))??
            }
            Self::Connected(endpoint) => {
                endpoint
                    .remote
                    .remove(path, kind == EntryKind::Directory, Some(expected))
                    .await?
            }
        };
        Ok(outcome)
    }
}
