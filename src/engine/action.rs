//! Direction-independent preparation actions and their bounded work admission.

use super::domain::{Entry, EntryIdentity, EntryKind, RelativePath, SyncOp, Timestamp};
use super::planner::ExecutionPolicy;
use super::scheduler::ResourceRequest;
use super::work::WorkItem;
use crate::endpoint::transfer::{MetadataIntent, ModeIntent};
use std::path::PathBuf;

pub const FILE_WORKING_SET: u64 = 8 * 1024 * 1024;

/// Whole transfers without optional preservation/compression have size-bound
/// producers. Reserve room for queued chunks, reconstruction and fixed scratch.
pub const fn whole_file_working_set(size: u64) -> u64 {
    if size <= 16 * 1024 {
        256 * 1024
    } else {
        FILE_WORKING_SET
    }
}

/// A small SOURCE can still retain a large OLD signature index. Only shrink
/// admission when the same basis-size threshold guarantees whole transfer.
pub(crate) fn connected_file_working_set(
    source_size: u64,
    old: Option<&Entry>,
    delta_min_size: u64,
) -> u64 {
    if old.is_some_and(|old| old.is_file() && old.size >= delta_min_size) {
        FILE_WORKING_SET
    } else {
        whole_file_working_set(source_size)
    }
}

/// Connected work needs network admission whether SOURCE or DESTINATION is remote.
#[derive(Debug, Clone, Copy)]
pub enum WorkLocation {
    Native,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    CreateDirectory {
        source: Entry,
        destination_path: RelativePath,
        private: bool,
    },
    TransferFile {
        source: Entry,
        destination_path: RelativePath,
        destination: Option<Entry>,
        metadata: MetadataIntent,
    },
    ReplaceSymlink {
        source: Entry,
        destination_path: RelativePath,
        destination: Option<Entry>,
        modified: Option<Timestamp>,
    },
    ApplyMetadata {
        source: Entry,
        destination: Entry,
        policy: ExecutionPolicy,
    },
    Respell {
        source: Entry,
        old_path: RelativePath,
        expected: EntryIdentity,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    #[error("scanned destination address does not match transfer target {0}")]
    DestinationAddressMismatch(RelativePath),

    #[error("regular-file preparation requires Unix mode metadata for {0}")]
    MissingFileMode(PathBuf),
    #[error("metadata preservation requires Unix mode metadata for {0}")]
    MissingPreservedMode(PathBuf),
    #[error("transactional directory replacement is not implemented at {0}")]
    TransactionalDirectoryReplace(PathBuf),
    #[error("mutation requires scanned destination identity for {0}")]
    MissingDestinationIdentity(PathBuf),
    #[error("respelling requires scanned source identity for {0}")]
    RespellSourceUnobserved(RelativePath),
    #[error("respelling requires a regular file at {0}")]
    RespellRequiresFile(RelativePath),
    #[error("respelling requires distinct sibling paths: {old} -> {desired}")]
    InvalidRespellPaths {
        old: RelativePath,
        desired: RelativePath,
    },
}

pub type Result<T> = std::result::Result<T, ActionError>;

impl Action {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::TransferFile {
                destination_path,
                destination: Some(observed),
                ..
            }
            | Self::ReplaceSymlink {
                destination_path,
                destination: Some(observed),
                ..
            } if destination_path != &observed.path => Err(
                ActionError::DestinationAddressMismatch(destination_path.clone()),
            ),
            Self::Respell {
                source, old_path, ..
            } => {
                if !source.is_file() {
                    return Err(ActionError::RespellRequiresFile(source.path.clone()));
                }
                if source.identity.is_none() {
                    return Err(ActionError::RespellSourceUnobserved(source.path.clone()));
                }
                if old_path == &source.path
                    || old_path.as_path().parent() != source.path.as_path().parent()
                {
                    return Err(ActionError::InvalidRespellPaths {
                        old: old_path.clone(),
                        desired: source.path.clone(),
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl WorkLocation {
    pub fn resources(self, action: &Action) -> ResourceRequest {
        let network_writes = u32::from(matches!(self, Self::Connected));
        match action {
            Action::TransferFile { .. } => ResourceRequest {
                active_files: 1,
                buffered_bytes: FILE_WORKING_SET,
                metadata_ops: 0,
                cpu_tasks: 1,
                network_writes,
            },
            Action::ApplyMetadata { source, .. } => ResourceRequest {
                // Shared OLD may need a bounded native copy before setters.
                active_files: u32::from(source.is_file()),
                buffered_bytes: if source.is_file() {
                    FILE_WORKING_SET
                } else {
                    4 * crate::protocol::MAX_FRAME_PAYLOAD as u64
                },
                metadata_ops: 1,
                cpu_tasks: 1,
                network_writes,
            },
            _ => ResourceRequest {
                metadata_ops: 1,
                network_writes,
                ..ResourceRequest::default()
            },
        }
    }

    pub fn work(self, action: Action) -> WorkItem<Action> {
        let resources = self.resources(&action);
        WorkItem::new(action, resources)
    }

    /// Lower semantic work once; byte strategy and endpoint operations are absent.
    pub fn lower(
        self,
        op: SyncOp,
        policy: ExecutionPolicy,
        reconcile_file_preservation: bool,
    ) -> Result<Option<WorkItem<Action>>> {
        let (source, destination_path, destination, replace) = match op {
            SyncOp::Create {
                source,
                destination_path,
            } => (source, destination_path, None, false),
            SyncOp::Update {
                source,
                destination,
            } => (source, destination.path.clone(), Some(destination), false),
            SyncOp::Replace {
                source,
                destination,
            } => (source, destination.path.clone(), Some(destination), true),
            SyncOp::Metadata {
                source,
                destination,
            } => {
                if source.is_directory() {
                    return Ok(None);
                }
                if !metadata_requested(&source, &destination, policy)? {
                    return Ok(None);
                }
                return metadata_work(source, destination, policy, self).map(Some);
            }
            SyncOp::Respell {
                source,
                destination,
                desired_path,
            } => {
                if !source.is_file() || !destination.is_file() {
                    return Err(ActionError::RespellRequiresFile(destination.path));
                }
                let expected = destination.identity.ok_or_else(|| {
                    ActionError::MissingDestinationIdentity(
                        destination.path.as_path().to_path_buf(),
                    )
                })?;
                if source.path != desired_path {
                    return Err(ActionError::DestinationAddressMismatch(desired_path));
                }
                let action = Action::Respell {
                    source,
                    old_path: destination.path,
                    expected,
                };
                return Ok(Some(self.work(action)));
            }
            SyncOp::Unchanged {
                source,
                destination,
                ..
            } if reconcile_file_preservation && source.is_file() => {
                metadata_requested(&source, &destination, policy)?;
                return metadata_work(source, destination, policy, self).map(Some);
            }
            SyncOp::Skip { .. } | SyncOp::Unchanged { .. } => return Ok(None),
        };
        let action = match source.kind {
            EntryKind::Directory if replace => {
                return Err(ActionError::TransactionalDirectoryReplace(
                    source.path.as_path().to_path_buf(),
                ));
            }
            EntryKind::Directory if destination.is_some() => return Ok(None),
            EntryKind::Directory => Action::CreateDirectory {
                source,
                destination_path,
                private: policy.preserve_permissions,
            },
            EntryKind::File => {
                let mode = match destination.as_ref() {
                    Some(destination) if !replace && !policy.preserve_permissions => {
                        ModeIntent::Exact(destination.unix_mode.ok_or_else(|| {
                            ActionError::MissingFileMode(destination.path.as_path().to_path_buf())
                        })?)
                    }
                    _ => ModeIntent::Source,
                };
                Action::TransferFile {
                    metadata: MetadataIntent {
                        mode,
                        preserve_times: policy.preserve_times,
                    },
                    source,
                    destination_path,
                    destination,
                }
            }
            EntryKind::Symlink => Action::ReplaceSymlink {
                modified: policy.preserve_times.then_some(source.modified),
                source,
                destination_path,
                destination,
            },
        };
        Ok(Some(self.work(action)))
    }
}

fn metadata_requested(
    source: &Entry,
    destination: &Entry,
    policy: ExecutionPolicy,
) -> Result<bool> {
    let mode = policy.preserve_permissions && !source.is_symlink();
    if mode && source.unix_mode.is_none() {
        return Err(ActionError::MissingPreservedMode(
            source.path.as_path().to_path_buf(),
        ));
    }
    // Discovery decides whether to schedule work, never the setter values.
    Ok(mode || (policy.preserve_times && destination.modified != source.modified))
}

fn metadata_work(
    source: Entry,
    destination: Entry,
    policy: ExecutionPolicy,
    location: WorkLocation,
) -> Result<WorkItem<Action>> {
    if destination.identity.is_none() {
        return Err(ActionError::MissingDestinationIdentity(
            destination.path.as_path().to_path_buf(),
        ));
    }
    Ok(location.work(Action::ApplyMetadata {
        source,
        destination,
        policy,
    }))
}

#[cfg(test)]
mod tests;
