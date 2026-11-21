//! One deletion policy for native and connected destinations. Discovery and
//! main-work success gates belong to the run coordinator; this operation owns
//! backup-before-remove ordering and fresh destructive admission.
use crate::endpoint::destination::{Destination, DestinationError};
use crate::endpoint::publication::PublicationAdmission;
use crate::engine::backup::FileBackup;
use crate::engine::delete_plan::DeleteAction;
use crate::engine::domain::{EntryKind, RelativePath, RemovalOutcome};
use crate::engine::scheduler::{ResourceRequest, Scheduler, SchedulerError};

#[cfg(all(test, unix))]
mod outcome_tests;
#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum DeleteError {
    #[error("{0}")]
    Destination(#[from] DestinationError),
    #[error("{0}")]
    Scheduler(#[from] SchedulerError),
    #[error("deletion requires an observed destination identity for {0}")]
    MissingIdentity(RelativePath),
    #[error("unexpected nonempty destination directory: {0}")]
    UnexpectedNonempty(RelativePath),
    #[error("{0}")]
    Cancelled(#[source] crate::rooted_fs::RootedFsError),
}

impl DeleteError {
    pub fn is_source_change(&self) -> bool {
        match self {
            Self::Destination(error) => error.is_source_change(),
            _ => false,
        }
    }
}

pub(crate) async fn execute_delete(
    destination: Destination<'_>,
    action: &DeleteAction,
    backup: Option<&FileBackup>,
    admission: &PublicationAdmission,
    scheduler: &Scheduler,
    reporter: Option<&crate::sync::output::SyncReporter>,
) -> Result<RemovalOutcome, DeleteError> {
    let _resources = scheduler
        .acquire(ResourceRequest {
            metadata_ops: 1,
            network_writes: u32::from(destination.connected()),
            ..Default::default()
        })
        .await?;
    let expected = action
        .identity
        .ok_or_else(|| DeleteError::MissingIdentity(action.path.clone()))?;
    destination.validate_mutation()?;
    {
        let _work = admission.admit().map_err(|_| {
            DeleteError::Cancelled(crate::rooted_fs::RootedFsError::CommitCancelled)
        })?;
        if action.kind == EntryKind::File {
            if let Some(backup) = backup {
                backup.prepare(&destination, &action.path, expected).await?;
            }
        }
    }
    // Backup is a separately completed publication. Cancellation can retain
    // that backup while refusing a not-yet-admitted removal of OLD.
    let _removal = admission
        .admit()
        .map_err(|_| DeleteError::Cancelled(crate::rooted_fs::RootedFsError::CommitCancelled))?;
    let outcome = destination
        .remove(&action.path, action.kind, expected)
        .await?;
    if outcome == RemovalOutcome::RetainedNonempty {
        return Err(DeleteError::UnexpectedNonempty(action.path.clone()));
    }
    if let Some(reporter) = reporter.filter(|_| outcome == RemovalOutcome::Removed) {
        reporter.deleted(
            match action.kind {
                EntryKind::Directory => crate::sync::output::ItemizeKind::Directory,
                EntryKind::File => crate::sync::output::ItemizeKind::File,
                EntryKind::Symlink => crate::sync::output::ItemizeKind::Symlink,
            },
            action.path.as_path(),
        );
    }
    Ok(outcome)
}
