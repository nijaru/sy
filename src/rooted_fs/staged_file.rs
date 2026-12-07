//! Regular-file preparation and the public staged-file publication facade.
use super::*;

impl std::fmt::Debug for RootedStagedFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RootedStagedFile")
            .field("disposition", &self.namespace.disposition)
            .finish_non_exhaustive()
    }
}

impl RootedStagedFile {
    #[cfg(all(test, unix))]
    pub(crate) fn pause_publication(&mut self, pause: PublicationPause) {
        self.namespace.publication_pause = Some(pause);
    }

    pub fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    /// Scheduling hint from the actual held stage, not the root's mount or
    /// new authority for a native operation.
    pub(crate) fn uses_fixed_mode_ntfs_stage(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let mount = self.namespace.mount;
            mount.class == crate::fs_util::namespace::MountClass::Ntfs3g
                && !mount.enforces_private_permissions
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Check only the original held parent before ordinary remote publication.
    /// The native commit still rewalks the sealed ancestry and refuses any
    /// arrival at the destination before it publishes.
    #[cfg(unix)]
    pub(crate) fn verify_held_absence_blocking(&self) -> Result<()> {
        if !matches!(
            self.namespace.expected_destination,
            HeldDestinationExpectation::Absent
        ) {
            return Err(RootedFsError::DestinationChanged(
                self.namespace.destination_path.clone(),
            ));
        }
        verify_absent_at(
            self.namespace.parent_fd.as_raw_fd(),
            &self.namespace.destination_name,
            &self.namespace.destination_path,
        )
    }

    /// Duplicate the held descriptor for the async writer adapter. The
    /// duplicate refers to the same inode and open-file description; this
    /// transaction owner remains responsible for metadata and publication.
    pub fn try_clone_file(&self) -> Result<File> {
        Ok(self.file.try_clone()?)
    }

    #[cfg(unix)]
    pub(super) fn observe_original_file(&self) -> Result<VerifiedObservation> {
        let observed = self.namespace.observe_staging()?;
        if !staging::same_observation(&observed.stat, &stat_fd(self.file.as_raw_fd())?) {
            return Err(RootedFsError::StagingEntryChanged(
                self.namespace.destination_path.clone(),
            ));
        }
        Ok(observed)
    }

    #[cfg(unix)]
    fn flush_provisional_stage_before_sealing(&self) -> Result<()> {
        if self.namespace.sealed.is_none()
            && self
                .namespace
                .staged
                .as_ref()
                .is_some_and(|owned| self.namespace.allows_provisional_stage(owned))
        {
            self.file.sync_all()?;
        }
        Ok(())
    }

    /// Hash staged bytes through the already-open descriptor so restrictive
    /// final permissions do not prevent verification before commit.
    pub fn staged_hash_blocking(&mut self) -> Result<blake3::Hash> {
        #[cfg(unix)]
        {
            use std::io::{Seek, SeekFrom};
            self.flush_provisional_stage_before_sealing()?;
            let before = self.observe_original_file()?;
            let size = u64::try_from(before.stat.st_size).map_err(|_| {
                RootedFsError::StagingEntryChanged(self.namespace.destination_path.clone())
            })?;
            let path = RelativePath::new(self.namespace.destination_path.clone())
                .map_err(|_| RootedFsError::InvalidRelativePath)?;
            self.file.seek(SeekFrom::Start(0))?;
            let hash = crate::endpoint::existing::hash_observed_bytes(&mut self.file, size, &path)
                .map_err(|error| match error {
                    crate::endpoint::existing::ExistingDestinationError::Io(error) => {
                        RootedFsError::Io(error)
                    }
                    _ => {
                        RootedFsError::StagingEntryChanged(self.namespace.destination_path.clone())
                    }
                })?;
            self.namespace.sealed = Some(before);
            self.observe_original_file()?;
            self.file.seek(SeekFrom::End(0))?;
            Ok(blake3::Hash::from_bytes(hash))
        }
        #[cfg(not(unix))]
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Retain the original FD/name observation after preparation, even when no
    /// content hash was requested. A prior verification seal cannot be refreshed.
    pub fn prepare_publication_blocking(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            self.flush_provisional_stage_before_sealing()?;
            let observed = self.observe_original_file()?;
            self.namespace.sealed.get_or_insert(observed);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Apply requested regular-file metadata to the still-private staging inode.
    /// This is intentionally performed before `commit`, so a metadata failure
    /// cannot expose a newly reconstructed file with temporary permissions.
    pub fn apply_metadata_blocking(
        &mut self,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            self.validate_private_staging_blocking()?;
            apply_fd_metadata(
                self.file.as_raw_fd(),
                self.namespace.staged_mode(unix_mode),
                modified,
                self.namespace.rooted.mount_policy.assume_exclusive,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (unix_mode, modified);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Prepare native metadata on the original private inode in one order:
    /// xattrs -> mode/time -> ACL -> explicit mode proof. Xattrs can contain a
    /// native ACL, so they must not run after the intended mode is established.
    /// Never repair an ACL/mode conflict by chmod after applying the ACL.
    pub(crate) fn apply_preservation_blocking(
        &mut self,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        xattrs: Option<&[(OsString, Vec<u8>)]>,
        acl: Option<&str>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            let preservation = MetadataPreservation {
                xattrs,
                acl,
                bsd_flags: None,
            };
            preservation.validate()?;
            self.validate_private_staging_blocking()?;
            preservation.apply(
                &self.file,
                self.namespace.staged_mode(unix_mode),
                modified,
                self.namespace.rooted.mount_policy.assume_exclusive,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (unix_mode, modified, xattrs, acl);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Publish atomically through the namespace owner. This is not a power-loss
    /// durability guarantee: no parent-directory persistence ordering is provided.
    pub fn commit(self) -> Result<RootedPublishedFile> {
        self.commit_prepared(None, || Ok(()))
    }

    /// Cancellation may reject admission, but cannot revoke a native commit
    /// already admitted. The namespace owner acquires admission after validation.
    pub(crate) fn commit_with_admission(
        self,
        admission: &Arc<PublicationAdmission>,
    ) -> Result<RootedPublishedFile> {
        self.commit_prepared(Some(Arc::clone(admission)), || Ok(()))
    }

    pub(super) fn commit_prepared(
        mut self,
        admission: Option<Arc<PublicationAdmission>>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<RootedPublishedFile> {
        let path = RelativePath::new(self.namespace.destination_path.clone())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        let observed = self.publish_prepared_blocking(admission.as_deref(), validate_source)?;
        RootedPublishedFile::from_committed(
            self.file,
            self.namespace.rooted.clone(),
            path,
            admission,
            observed,
        )
    }

    pub(super) fn publish_prepared_blocking(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        #[cfg(unix)]
        if self.namespace.sealed.is_none() {
            if let Err(operation) = self.prepare_publication_blocking() {
                return Err(self.namespace.abort_file_after(&mut self.file, operation));
            }
        }
        // Preparation just checked both descriptors and the private binding.
        // The namespace owner checks the same seal again after admission.
        self.namespace
            .commit_sealed_in_place(admission, validate_source, Some(&mut self.file))
    }

    /// Publish and return the completion proof when no post-publication setters
    /// are needed. The successful commit's closing walk has just revalidated
    /// the exact held parent; verify the leaf there without reopening ancestry.
    #[cfg(unix)]
    pub(crate) fn commit_finalized_blocking(
        mut self,
        admission: &PublicationAdmission,
    ) -> Result<PublishedFileProof> {
        let path = RelativePath::new(self.namespace.destination_path.clone())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        let observed = self.publish_prepared_blocking(Some(admission), || Ok(()))?;
        let identity = publication::verify_file_binding_at(
            &self.file,
            &self.namespace.parent_fd,
            &self.namespace.destination_name,
            &path,
            &observed.stat,
        )
        .map_err(|error| RootedFsError::CommittedFinalizationFailed {
            path: path.as_path().to_path_buf(),
            reason: error.to_string(),
        })?;
        Ok(PublishedFileProof { path, identity })
    }

    /// Explicitly abort and report cleanup failures rather than relying on Drop.
    pub fn abort(mut self) -> Result<()> {
        self.namespace.abort_file_blocking(&mut self.file)
    }
}
