//! One symlink coordinator: OLD backup, closed SOURCE text/time, then DEST-only
//! publication. Captured link data is bounded; no reader or stage awaits discard.
#[cfg(all(test, unix))]
mod tests;
use super::backup::FileBackup;
use super::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::endpoint::destination::{Destination, DestinationError};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::receipt::PublishedDestinationReceipt;
use crate::endpoint::source::{Source, SourceError};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Destination(#[from] DestinationError),
    #[error(transparent)]
    Admission(#[from] crate::rooted_fs::RootedFsError),
    #[error("link operation requires a bound SOURCE symlink and matching observed DEST address")]
    InvalidShape,
    #[error("link operation requires an observed destination identity for {0}")]
    MissingDestination(RelativePath),
    #[error("cannot overwrite destination symlink '{0}' with --backup: symlink overwrite backups are unsupported")]
    SymlinkOverwriteBackup(RelativePath),
    #[error("connected-to-connected link operations are unsupported")]
    ConnectedToConnected,
}
type Result<T> = std::result::Result<T, LinkError>;

#[must_use = "publish the captured link or discard it without destination effects"]
pub(crate) struct PreparedLink<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    expected: Option<EntryIdentity>,
    target: std::path::PathBuf,
    modified: Option<Timestamp>,
    source: RelativePath,
    source_identity: EntryIdentity,
    admission: Arc<PublicationAdmission>,
}
impl PreparedLink<'_> {
    pub(crate) async fn publish(self) -> Result<PublishedDestinationReceipt> {
        let _publication = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        let proof = self
            .destination
            .publish_link(&self.path, &self.target, self.expected, self.modified)
            .await?;
        Ok(PublishedDestinationReceipt::for_symlink(
            self.source,
            self.path,
            Some(self.source_identity),
            proof,
        ))
    }
}

pub(crate) struct LinkPlan<'a> {
    pub source: &'a Entry,
    pub destination_path: &'a RelativePath,
    pub old: Option<&'a Entry>,
    pub preserve_times: bool,
}

pub(crate) async fn prepare<'a>(
    source: Source<'_>,
    destination: Destination<'a>,
    plan: LinkPlan<'_>,
    admission: Arc<PublicationAdmission>,
    backup: Option<FileBackup>,
) -> Result<PreparedLink<'a>> {
    let LinkPlan {
        source: candidate,
        destination_path: path,
        old,
        preserve_times,
    } = plan;
    if candidate.kind != EntryKind::Symlink || old.is_some_and(|old| old.path != *path) {
        return Err(LinkError::InvalidShape);
    }
    if backup.is_some() && old.is_some_and(Entry::is_symlink) {
        return Err(LinkError::SymlinkOverwriteBackup(path.clone()));
    }
    let source_identity = candidate.identity.ok_or(LinkError::InvalidShape)?;
    let expected = match old {
        None => None,
        Some(old) => Some(
            old.identity
                .ok_or_else(|| LinkError::MissingDestination(old.path.clone()))?,
        ),
    };
    if matches!(source, Source::Connected(_)) && destination.connected() {
        return Err(LinkError::ConnectedToConnected);
    }
    let work = admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    source.validate_link()?;
    destination.validate_mutation()?;
    if let (Some(backup), Some(old)) = (backup, old.filter(|entry| entry.is_file())) {
        backup
            .prepare(
                &destination,
                &old.path,
                old.identity
                    .ok_or_else(|| LinkError::MissingDestination(old.path.clone()))?,
            )
            .await?;
    }
    // A cutoff during backup must not acquire a new main SOURCE input.
    let capture_admission = admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let capture = source.capture_link(candidate).await?;
    drop(capture_admission);
    drop(work);
    Ok(PreparedLink {
        destination,
        path: path.clone(),
        expected,
        target: capture.target,
        modified: preserve_times.then_some(capture.modified),
        source: candidate.path.clone(),
        source_identity,
        admission,
    })
}
