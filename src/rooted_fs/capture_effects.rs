//! Schedule co-located SOURCE captures and visible DEST effects before native
//! dispatch. This is temporal coordination, not filesystem mutation authority.
use super::*;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard};

#[cfg(all(test, unix))]
mod tests;

impl RootedFs {
    /// Acquire after the whole work budget, before opening an actual input.
    /// Move this permit into the executing worker and then the input owner.
    pub(crate) async fn admit_source_capture(&self) -> Result<OwnedRwLockReadGuard<()>> {
        #[cfg(unix)]
        {
            self.await_native_admission(self.coordinate_source_observation())
                .await?
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Read-only inspection remains valid after work/publication cutoff. It
    /// shares temporal exclusion but is not admission of a new sync capture.
    pub(crate) async fn coordinate_source_observation(&self) -> Result<OwnedRwLockReadGuard<()>> {
        #[cfg(unix)]
        {
            Ok(self.source_activity.captures.clone().read_owned().await)
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Private staging I/O must NOT use this gate: an active capture needs its
    /// future chunks and staging writes to finish. No shared-to-exclusive upgrade.
    pub(crate) async fn admit_visible_effect(&self) -> Result<Option<OwnedRwLockWriteGuard<()>>> {
        #[cfg(unix)]
        if let Some(effects) = &self.local_source_effects {
            return self
                .await_native_admission(effects.activity.captures.clone().write_owned())
                .await
                .map(Some);
        }
        Ok(None)
    }

    #[cfg(unix)]
    async fn await_native_admission<T>(
        &self,
        acquire: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        // Cancellation wakes pending admission, but never revokes permits held
        // by executing native work. Mandatory late mutation admission remains.
        tokio::select! {
            biased;
            _ = self.native_admission_closed() => Err(RootedFsError::CommitCancelled),
            permit = acquire => Ok(permit),
        }
    }

    #[cfg(unix)]
    async fn native_admission_closed(&self) {
        let run = async {
            match &self.run_admission {
                Some(admission) => admission.closed().await,
                None => std::future::pending().await,
            }
        };
        let session = async {
            match &self.mutation_admission {
                RootedMutationAdmission::Session(admission) => admission.closed().await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = run => {},
            _ = session => {},
        }
    }
}
