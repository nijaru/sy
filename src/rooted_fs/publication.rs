//! Original-descriptor publication authority and finalized observational proofs.
use super::{staging::VerifiedObservation, Result, RootedFs, RootedFsError};
use crate::endpoint::publication::PublicationAdmission;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath};
use std::fs::File;
use std::sync::Arc;
#[cfg(unix)]
use {
    super::{identity_from_stat, stat_fd},
    std::os::fd::AsRawFd,
};

/// Original staging descriptor and its verification/preparation observation,
/// advanced only by our native namespace bookkeeping. A held descriptor alone
/// must not adopt foreign edits to that same inode.
pub struct RootedPublishedFile {
    file: File,
    rooted: RootedFs,
    path: RelativePath,
    #[cfg(target_os = "macos")]
    admission: Option<Arc<PublicationAdmission>>,
    #[cfg(unix)]
    observed: libc::stat,
    #[cfg(unix)]
    pub(super) group_links: Option<Arc<std::sync::Mutex<super::group_links::GroupLinks>>>,
}

impl std::fmt::Debug for RootedPublishedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootedPublishedFile")
            .field("file", &self.file)
            .field("rooted", &self.rooted)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl RootedPublishedFile {
    pub(super) fn from_committed(
        file: File,
        rooted: RootedFs,
        path: RelativePath,
        _admission: Option<Arc<PublicationAdmission>>,
        observation: VerifiedObservation,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            let observed = observation.stat;
            let published = Self {
                file,
                rooted,
                path,
                #[cfg(target_os = "macos")]
                admission: _admission,
                observed,
                group_links: None,
            };
            published
                .verify_binding()
                .map_err(|error| Self::finalization_error(&published.path, error))?;
            Ok(published)
        }
        #[cfg(not(unix))]
        {
            let _ = (file, rooted, _admission, observation);
            Err(Self::finalization_error(
                &path,
                RootedFsError::UnsupportedPlatform,
            ))
        }
    }

    pub fn finalize_blocking(mut self, flags: Option<u32>) -> Result<PublishedFileProof> {
        let identity = self
            .finalize_in_place(flags)
            .map_err(|error| Self::finalization_error(&self.path, error))?;
        Ok(PublishedFileProof {
            path: self.path,
            identity,
        })
    }

    /// Groups retain the creator FD after flags for their bounded catalogue
    /// binding pass. No visible member is reopened to acquire authority.
    pub(super) fn finalize_owned_blocking(mut self, flags: Option<u32>) -> Result<Self> {
        self.finalize_in_place(flags)
            .map_err(|error| Self::finalization_error(&self.path, error))?;
        Ok(self)
    }

    fn finalize_in_place(&mut self, flags: Option<u32>) -> Result<EntryIdentity> {
        let identity = if let Some(flags) = flags {
            self.verify_binding()?;
            #[cfg(target_os = "macos")]
            {
                // Namespace admission ended with cleanup. This distinct
                // metadata mutation needs late admission of its own.
                let (parent, leaf) = self.rooted.open_parent_blocking(self.path.as_path())?;
                let _permits = self.rooted.admit_mutation_with_transaction_blocking(
                    self.admission.as_deref(),
                    super::SourceEffect {
                        kind: super::SourceEffectKind::PrivateLeafMetadata,
                        parent: parent.as_raw_fd(),
                        name: &leaf,
                        object: Some(self.file.as_raw_fd()),
                        path: self.path.as_path(),
                    },
                )?;
                self.verify_binding()?;
                if !super::apply_bsd_flags_fd(&self.file, flags)? {
                    // No native effect can justify advancing ctime. Retain
                    // the original creator-FD observation for completion.
                    return self.verify_binding();
                }
                let after = stat_fd(self.file.as_raw_fd())?;
                let before = &self.observed;
                // Advance only the requested flags and their native ctime
                // bookkeeping. This is observational, not syscall isolation
                // from a foreign ctime-only edit during our own mutation.
                if after.st_flags != flags
                    || before.st_dev != after.st_dev
                    || before.st_ino != after.st_ino
                    || before.st_mode != after.st_mode
                    || before.st_uid != after.st_uid
                    || before.st_gid != after.st_gid
                    || before.st_rdev != after.st_rdev
                    || before.st_size != after.st_size
                    || before.st_nlink != after.st_nlink
                    || before.st_mtime != after.st_mtime
                    || before.st_mtime_nsec != after.st_mtime_nsec
                {
                    return Err(RootedFsError::DestinationChanged(
                        self.path.as_path().to_path_buf(),
                    ));
                }
                let identity = self.verify_observation_binding(&after)?;
                self.observed = after;
                identity
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = flags;
                return Err(RootedFsError::UnsupportedPlatform);
            }
        } else {
            self.verify_binding()?
        };
        Ok(identity)
    }

    fn finalization_error(path: &RelativePath, error: RootedFsError) -> RootedFsError {
        RootedFsError::CommittedFinalizationFailed {
            path: path.as_path().to_path_buf(),
            reason: error.to_string(),
        }
    }

    fn verify_binding(&self) -> Result<EntryIdentity> {
        #[cfg(unix)]
        {
            if let Some(links) = &self.group_links {
                links
                    .lock()
                    .map_err(|_| RootedFsError::IncompleteStagedGroup)?
                    .verify(&self.file, &self.observed)?;
            }
            self.verify_observation_binding(&self.observed)
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    pub(super) fn proof_for_member_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<PublishedFileProof> {
        #[cfg(unix)]
        {
            let identity = verify_file_binding(&self.file, &self.rooted, path, &self.observed)?;
            Ok(PublishedFileProof {
                path: path.clone(),
                identity,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    #[cfg(unix)]
    fn verify_observation_binding(&self, observation: &libc::stat) -> Result<EntryIdentity> {
        verify_file_binding(&self.file, &self.rooted, &self.path, observation)
    }
}

/// Check a namespace binding against an original descriptor's sealed state.
/// This is observational stat, not a source snapshot or namespace CAS.
#[cfg(unix)]
pub(super) fn verify_file_binding(
    file: &File,
    rooted: &RootedFs,
    path: &RelativePath,
    observation: &libc::stat,
) -> Result<EntryIdentity> {
    let (parent, leaf) = rooted.open_parent_blocking(path.as_path())?;
    verify_file_binding_at(file, &parent, &leaf, path, observation)
}

/// The caller must have just verified that `parent` is the current rooted
/// parent of `path`, and `leaf` is its exact final component.
#[cfg(unix)]
pub(super) fn verify_file_binding_at(
    file: &File,
    parent: &std::os::fd::OwnedFd,
    leaf: &std::ffi::OsStr,
    path: &RelativePath,
    observation: &libc::stat,
) -> Result<EntryIdentity> {
    let identity = identity_from_stat(observation)
        .ok_or_else(|| RootedFsError::NotRegularFile(path.as_path().to_path_buf()))?;
    let named = super::stat_at_optional(parent.as_raw_fd(), leaf)?;
    if !super::staging::same_observation(observation, &stat_fd(file.as_raw_fd())?)
        || !named
            .as_ref()
            .is_some_and(|named| super::staging::same_observation(observation, named))
    {
        return Err(RootedFsError::DestinationChanged(
            path.as_path().to_path_buf(),
        ));
    }
    Ok(identity)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedFileProof {
    pub path: RelativePath,
    pub identity: EntryIdentity,
}

/// Finalized publication of an entry, bound to the original staging authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedEntryProof {
    pub path: RelativePath,
    pub kind: EntryKind,
    pub identity: EntryIdentity,
}

impl From<PublishedFileProof> for PublishedEntryProof {
    fn from(proof: PublishedFileProof) -> Self {
        Self {
            path: proof.path,
            kind: EntryKind::File,
            identity: proof.identity,
        }
    }
}

impl PublishedEntryProof {
    pub fn revalidate_blocking(&self, rooted: &RootedFs) -> Result<()> {
        if rooted.path_identity_blocking(&self.path)? != Some((self.kind, self.identity)) {
            return Err(RootedFsError::DestinationChanged(
                self.path.as_path().to_path_buf(),
            ));
        }
        Ok(())
    }
}

impl PublishedFileProof {
    /// Observational revalidation, not compare-and-swap. Exclusive access is
    /// required to exclude the residual interval before later source unlink.
    pub fn revalidate_blocking(&self, rooted: &RootedFs) -> Result<()> {
        if rooted.path_identity_blocking(&self.path)? != Some((EntryKind::File, self.identity)) {
            return Err(RootedFsError::DestinationChanged(
                self.path.as_path().to_path_buf(),
            ));
        }
        Ok(())
    }
}
