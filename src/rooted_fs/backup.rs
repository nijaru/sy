//! Original authority for the one operator-selected external backup root.
use super::operand::{BoundDestination, DestinationRoot, SourceShape};
use super::*;
use std::sync::Mutex;

#[derive(Clone)]
pub struct BackupRoot {
    state: Arc<Mutex<BackupState>>,
}
#[cfg(all(test, unix))]
mod tests;

#[cfg(unix)]
pub(super) fn appledouble_conflict(
    path: &Path,
    error: RootedFsError,
    mount: impl FnOnce() -> Result<crate::fs_util::namespace::MountCapabilities>,
) -> RootedFsError {
    if matches!(
        error,
        RootedFsError::DestinationChanged(_) | RootedFsError::CopySourceChanged(_)
    ) && path
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(b"._"))
        && mount().is_ok_and(|mount| mount.provisional_inode_on_write || mount.is_fat())
    {
        return RootedFsError::AppleDoubleChanged {
            source: Box::new(error),
        };
    }
    error
}

struct BackupState {
    original: std::result::Result<DestinationRoot, Arc<RootedFsError>>,
    prepared: bool,
}
impl BackupRoot {
    /// Capture before the main scans. An error is retained, not retried: an
    /// effect-free plan does not need unrelated backup-parent read authority.
    pub async fn capture(path: PathBuf) -> Self {
        let original = BoundDestination::open(path, SourceShape::Directory { basename: None })
            .await
            .map(|bound| bound.root)
            .map_err(Arc::new);
        Self {
            state: Arc::new(Mutex::new(BackupState {
                original,
                prepared: false,
            })),
        }
    }

    /// Check the exact external root captured for this backup policy. Never
    /// reacquire a pathname between overlap refusal and backup preflight.
    #[cfg(unix)]
    pub async fn reject_local_source_overlap(
        &self,
        source: &crate::endpoint::source_root::SourceRoot,
        selected: Option<RelativePath>,
        follow: bool,
    ) -> Result<()> {
        match self.original() {
            Ok(root) => {
                root.reject_local_backup_overlap(source, selected, follow)
                    .await
            }
            // No comparable root was captured. Keep that original error for
            // backup preflight if the plan actually needs backup work.
            Err(RootedFsError::BackupRootCapture(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[cfg(unix)]
    pub fn set_mount_policy(&self, policy: DestinationMountPolicy) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        if state.prepared {
            return Err(RootedFsError::NamespaceCatalogueTerminal);
        }
        if let Ok(root) = &mut state.original {
            *root = root.clone().with_mount_policy(policy);
        }
        Ok(())
    }

    pub(in crate::rooted_fs) fn original(&self) -> Result<DestinationRoot> {
        let state = self
            .state
            .lock()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        state
            .original
            .as_ref()
            .cloned()
            .map_err(|error| RootedFsError::BackupRootCapture(Arc::clone(error)))
    }

    #[cfg(unix)]
    pub(super) fn original_path(&self) -> Result<PathBuf> {
        Ok(self.original()?.path().to_path_buf())
    }

    /// Called only once backup candidates exist, before collision proof/seal.
    pub async fn prepare(
        &self,
    ) -> Result<(DestinationNamespace, crate::engine::reconcile::EntryStream)> {
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
            if state.prepared {
                return Err(RootedFsError::NamespaceCatalogueTerminal);
            }
            state.prepared = true;
        }
        let (root, qualification) = self.original()?.with_namespace_qualification().await?;
        let entries = match &root {
            DestinationRoot::Present(rooted) => {
                rooted.entry_stream(crate::engine::scan::ScanRequest::default())
            }
            DestinationRoot::Pending(_) => {
                crate::engine::reconcile::EntryStream::new(futures::stream::empty())
            }
        };
        self.state
            .lock()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?
            .original = Ok(root);
        Ok((qualification, entries))
    }

    #[cfg(unix)]
    pub(super) fn copy_blocking(
        &self,
        main: &RootedFs,
        source: RootedCopySource<'_>,
        relative: &RelativePath,
    ) -> Result<()> {
        main.verify_root_path_blocking()?;
        // Serialize only original pending acquisition, not whole-file copies.
        let rooted = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
            if !state.prepared {
                return Err(RootedFsError::NamespaceUnqualified(
                    relative.as_path().to_path_buf(),
                ));
            }
            let mut original = state
                .original
                .as_ref()
                .cloned()
                .map_err(|error| RootedFsError::BackupRootCapture(Arc::clone(error)))?;
            original.inherit_backup_ownership(main);
            let rooted = original.acquire_backup_blocking(true, relative)?;
            rooted.require_namespace_sealed()?;
            state.original = Ok(DestinationRoot::Present(rooted.clone()));
            rooted
        };
        rooted.verify_root_path_blocking()?;
        source.copy_to(&rooted, relative.as_path())?;
        for authority in [main, &rooted] {
            authority.verify_root_path_blocking().map_err(|error| {
                RootedFsError::CommittedFinalizationFailed {
                    path: relative.as_path().to_path_buf(),
                    reason: error.to_string(),
                }
            })?;
        }
        Ok(())
    }
}
