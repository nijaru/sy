//! Namespace publication, late validation, and owned staging cleanup.
use super::*;

impl RootedNamespaceTransaction {
    #[cfg(all(test, unix))]
    pub(super) fn pause_publication(&mut self, point: PublicationPausePoint) {
        if self
            .publication_pause
            .as_ref()
            .is_some_and(|pause| pause.point == point)
        {
            let pause = self.publication_pause.take().unwrap();
            let _ = pause.reached.send(());
            // Bound failed-test cleanup as well: never strand a native worker.
            let _ = pause
                .resume
                .recv_timeout(std::time::Duration::from_secs(15));
        }
    }

    #[cfg(unix)]
    pub(super) fn commit(self) -> Result<VerifiedObservation> {
        self.commit_prepared(None, || Ok(()))
    }

    #[cfg(unix)]
    pub(super) fn commit_checked(
        self,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        self.commit_prepared(None, validate_source)
    }

    #[cfg(unix)]
    pub(super) fn commit_prepared(
        mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        self.commit_prepared_in_place(admission, validate_source)
    }

    // Group publication keeps this owner until it has propagated verified own
    // namespace observations, including an abort's link-count decrement.
    #[cfg(unix)]
    pub(super) fn commit_prepared_in_place(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        #[cfg(unix)]
        if let Err(operation) = self.seal_staging() {
            return Err(self.abort_after(operation));
        }
        self.commit_sealed_in_place(admission, validate_source, None)
    }

    pub(super) fn commit_sealed_in_place(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
        mut data: Option<&mut File>,
    ) -> Result<VerifiedObservation> {
        match self.commit_blocking(admission, validate_source, data.as_deref_mut()) {
            Err(operation) if self.disposition == NamespaceDisposition::Owned => Err(match data {
                Some(data) => self.abort_file_after(data, operation),
                None => self.abort_after(operation),
            }),
            Err(operation) => Err(operation),
            Ok(()) => self
                .sealed
                .ok_or_else(|| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: "publication lost its prepared staging observation".into(),
                }),
        }
    }

    pub(super) fn abort(mut self) -> Result<()> {
        self.abort_blocking()
    }

    pub(super) fn abort_after(&mut self, operation: RootedFsError) -> RootedFsError {
        Self::abort_error(operation, self.abort_blocking())
    }

    pub(super) fn abort_file_after(
        &mut self,
        data: &mut File,
        operation: RootedFsError,
    ) -> RootedFsError {
        Self::abort_error(operation, self.abort_file_blocking(data))
    }

    fn abort_error(operation: RootedFsError, cleanup: Result<()>) -> RootedFsError {
        match cleanup {
            Ok(()) => operation,
            Err(abort) => RootedFsError::StagingOperationAbortFailed {
                operation: operation.to_string(),
                abort: abort.to_string(),
            },
        }
    }

    #[cfg(unix)]
    pub(super) fn abort_blocking(&mut self) -> Result<()> {
        self.abort_staging(true)
    }

    #[cfg(unix)]
    pub(super) fn abort_file_blocking(&mut self, _data: &mut File) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.staged.is_some() && self.staging_is_on_fuse()? {
            self.close_private_data_before_abort(Some(_data))?;
        }
        // Unlike an alias abort or group finalization, this owner is being
        // consumed. A post-unlink seal cannot be used by another operation.
        self.abort_staging(false)
    }

    #[cfg(unix)]
    fn abort_staging(&mut self, advance_seal: bool) -> Result<()> {
        let remove_file = self
            .remove_owned_contents()
            .and_then(|removed| {
                if removed && self.strict_cleanup && advance_seal {
                    self.advance_staging(-1)?;
                }
                Ok(())
            })
            .err();
        let remove_dir = if remove_file.is_none() {
            self.release_private_directory_blocking().err()
        } else {
            self.remove_private_directory_blocking().err()
        };
        if remove_file.is_none() && remove_dir.is_none() {
            if self.disposition != NamespaceDisposition::Published {
                self.disposition = NamespaceDisposition::Released;
            }
            return Ok(());
        }
        Err(RootedFsError::StagingAbortFailed {
            file: remove_file.map(|error| error.to_string()),
            directory: remove_dir.map(|error| error.to_string()),
        })
    }

    #[cfg(unix)]
    pub(super) fn remove_private_directory_blocking(&self) -> Result<()> {
        if self.shared_staging_directory {
            // The shared root staging directory is removed once in drain_staging.
            return Ok(());
        }
        self.verify_private_cleanup_parent_blocking()?;
        remove_owned_staging_dir_at(
            self.staging_parent_fd.as_raw_fd(),
            self.staging_dir_fd.as_raw_fd(),
            &self.staging_dir_name,
        )
    }

    #[cfg(not(unix))]
    pub(super) fn abort_blocking(&mut self) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(super) fn abort_file_blocking(&mut self, _data: &mut File) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn commit_blocking(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
        _data: Option<&mut File>,
    ) -> Result<()> {
        self.rooted.require_writable()?;
        // Own the session reference outside `self`: the permit covers cleanup
        // too, without borrowing the transaction that native publication mutates.
        let session_admission = match &self.rooted.mutation_admission {
            RootedMutationAdmission::Session(admission) => Some(Arc::clone(admission)),
            _ => None,
        };
        let run_admission = self.rooted.run_admission.clone();
        let retirement = Arc::clone(&self.rooted.retirement);
        // Only blocking workers acquire this lock; cancellation closes its
        // independent atomic admission state without waiting for native I/O.
        // Ordinary single-link regular-file updates on a clean lineage neither
        // consult nor record alias ancestry and can publish concurrently.
        let ordinary_update = self.rooted.verify_destination_address
            && self.group_links.is_none()
            && !self.backup_address
            && !self.strict_cleanup
            && matches!(
                self.expected_destination,
                HeldDestinationExpectation::Unchanged(_)
            );
        let mut lineage =
            if self.independent_publication {
                None
            } else if ordinary_update {
                let clean = {
                    let guard = retirement
                        .lock()
                        .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                    guard.is_clean()
                };
                if clean {
                    if let (
                        HeldDestinationExpectation::Unchanged(expected),
                        Some(dest_stat),
                        Some(staged_stat),
                    ) = (
                        self.expected_destination,
                        stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?,
                        stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?,
                    ) {
                        if dest_stat.st_mode & libc::S_IFMT == libc::S_IFREG
                            && dest_stat.st_nlink == 1
                            && staged_stat.st_mode & libc::S_IFMT == libc::S_IFREG
                            && identity_from_stat(&dest_stat) == Some(expected)
                        {
                            None
                        } else {
                            Some(retirement.lock().map_err(|_| {
                                std::io::Error::other("retirement authority lock poisoned")
                            })?)
                        }
                    } else {
                        Some(retirement.lock().map_err(|_| {
                            std::io::Error::other("retirement authority lock poisoned")
                        })?)
                    }
                } else {
                    Some(
                        retirement.lock().map_err(|_| {
                            std::io::Error::other("retirement authority lock poisoned")
                        })?,
                    )
                }
            } else {
                Some(
                    retirement
                        .lock()
                        .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?,
                )
            };
        let _permits = self.publish_blocking(
            session_admission.as_deref(),
            run_admission.as_deref(),
            admission,
            lineage.as_deref_mut(),
            validate_source,
        )?;
        #[cfg(target_os = "linux")]
        self.pin_linked_publication(_data).map_err(|error| {
            RootedFsError::CommittedFinalizationFailed {
                path: self.destination_path.clone(),
                reason: error.to_string(),
            }
        })?;
        self.finish_commit_blocking(lineage.as_deref_mut())
    }

    #[cfg(unix)]
    pub(super) fn publish_blocking<'a>(
        &mut self,
        session_admission: Option<&'a PublicationAdmission>,
        run_admission: Option<&'a PublicationAdmission>,
        transaction_admission: Option<&'a PublicationAdmission>,
        mut lineage: Option<&mut RetirementLineage>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        let ordinary_create = self.rooted.verify_destination_address
            && self.independent_publication
            && lineage.is_none()
            && self.group_links.is_none()
            && !self.backup_address;
        let ordinary_single_link_update = self.rooted.verify_destination_address
            && lineage.is_none()
            && self.group_links.is_none()
            && !self.backup_address
            && !self.strict_cleanup
            && matches!(
                self.expected_destination,
                HeldDestinationExpectation::Unchanged(_)
            );
        let (permits, is_type_transition) = if ordinary_create {
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            validate_source()?;
            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            validate_source()?;
            self.verify_parent_binding()?;
            if self.reuse_staging_directory || self.shared_staging_directory {
                self.verify_private_directory_name_blocking()?;
            }
            self.observe_staging()?;
            // The no-replace link/rename below is the absence check, including
            // for arrivals after admission. There is no OLD or group to observe.
            (permits, false)
        } else if ordinary_single_link_update {
            let HeldDestinationExpectation::Unchanged(expected) = self.expected_destination else {
                unreachable!("matched Unchanged above");
            };
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            validate_source()?;
            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            validate_source()?;
            self.verify_parent_binding()?;
            let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                .ok_or_else(|| RootedFsError::DestinationChanged(self.destination_path.clone()))?;
            if named.st_mode & libc::S_IFMT != libc::S_IFREG
                || named.st_nlink != 1
                || identity_from_stat(&named) != Some(expected)
            {
                return Err(RootedFsError::DestinationChanged(
                    self.destination_path.clone(),
                ));
            }
            if self.reuse_staging_directory || self.shared_staging_directory {
                self.verify_private_directory_name_blocking()?;
            }
            self.observe_staging()?;
            (permits, false)
        } else {
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);

            let dest_stat = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?;
            let staged_stat = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
            // Original absence authorizes no-replace publication only. A transient
            // foreign kind must not upgrade it to exchange after an absence ABA.
            let is_type_transition = !matches!(
                self.expected_destination,
                HeldDestinationExpectation::Absent
            ) && match (dest_stat, staged_stat) {
                (Some(dest), Some(staged)) => {
                    let dest_is_dir = (dest.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                    let staged_is_dir = (staged.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                    dest_is_dir != staged_is_dir
                }
                _ => false,
            };

            if dest_stat.is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFDIR) {
                let directory = open_dir_at(self.parent_fd.as_raw_fd(), &self.destination_name)?;
                if !scan::directory_is_empty(directory.as_raw_fd())
                    .map_err(|error| std::io::Error::other(error.to_string()))?
                {
                    return Err(RootedFsError::NonEmptyDirectoryReplacement(
                        self.destination_path.clone(),
                    ));
                }
            }
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            // These checks detect observed races, not an atomic compare-and-swap.
            // A child arriving after the empty check must never be recursively removed.
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;

            // Admission is the beginning of native publication, after potentially
            // blocking validation. A later close cannot interrupt or roll it back.
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            let staging_check = self.observe_staging();
            // Capture OLD after preparation waits, before late admission; retain it
            // only for native publication/cleanup. This is still not portable CAS.
            self.retired_destination = match lineage.as_deref_mut() {
                Some(lineage) => OldDestinationObservation::capture(
                    &self.rooted,
                    &self.parent_fd,
                    &self.destination_name,
                    &self.destination_path,
                    self.expected_destination,
                    lineage,
                    if is_type_transition {
                        RetirementStep::Exchange
                    } else {
                        RetirementStep::Unlink
                    },
                )?,
                None => {
                    // Preserve capture's last native absence check. There can be
                    // no OLD observation or retirement effect on this path.
                    self.verify_expected_destination_with_lineage(None)?;
                    None
                }
            };
            // Check the hardlink's exact post-preparation source last, after all
            // blocking namespace/lineage checks, never by adopting a fresh identity.
            validate_source()?;
            staging_check?;

            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            if let Some(old) = &self.retired_destination {
                let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .ok_or_else(|| {
                    RootedFsError::DestinationChanged(self.destination_path.clone())
                })?;
                old.verify(&named, &self.destination_path)?;
            }
            let staging_check = self.observe_staging();
            validate_source()?;
            staging_check?;

            // Recheck creator custody and the current name after the callback.
            self.verify_group_creator_blocking()?;
            // Creator validation may perform I/O. Recheck OLD before retirement.
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            if let Some(old) = &self.retired_destination {
                let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .ok_or_else(|| {
                    RootedFsError::DestinationChanged(self.destination_path.clone())
                })?;
                old.verify(&named, &self.destination_path)?;
            }
            if self.reuse_staging_directory || self.shared_staging_directory {
                // Directory renames preserve the staged FILE seal and link count.
                self.verify_private_cleanup_directory_blocking()?;
            }
            self.observe_staging()?;
            (permits, is_type_transition)
        };
        let mut published_via_link = false;
        if is_type_transition {
            rename_exchange_at(
                self.staging_dir_fd.as_raw_fd(),
                &self.temp_name,
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
            )?;
            self.disposition = NamespaceDisposition::Published;
        } else if matches!(
            self.expected_destination,
            HeldDestinationExpectation::Absent
        ) {
            let renamed = if self.group_links.is_none() && !self.strict_cleanup {
                rename_noreplace_at(
                    self.staging_dir_fd.as_raw_fd(),
                    &self.temp_name,
                    self.parent_fd.as_raw_fd(),
                    &self.destination_name,
                )
                .map_err(|error| match error {
                    RootedFsError::Io(ref io) if io.raw_os_error() == Some(libc::EEXIST) => {
                        RootedFsError::DestinationChanged(self.destination_path.clone())
                    }
                    other => other,
                })?
            } else {
                false
            };
            if !renamed {
                // linkat does not replace a name that appeared after validation, and
                // does not follow the staged symlink. Staging is on this filesystem.
                link_at(
                    self.staging_dir_fd.as_raw_fd(),
                    &self.temp_name,
                    self.parent_fd.as_raw_fd(),
                    &self.destination_name,
                )
                .map_err(|error| match error {
                    RootedFsError::Io(ref io) if io.raw_os_error() == Some(libc::EEXIST) => {
                        RootedFsError::DestinationChanged(self.destination_path.clone())
                    }
                    other => other,
                })?;
                published_via_link = true;
            }
            self.disposition = NamespaceDisposition::Published;
        } else {
            rename_between_at(
                self.staging_dir_fd.as_raw_fd(),
                &self.temp_name,
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
            )?;
            self.disposition = NamespaceDisposition::Published;
        }

        #[cfg(test)]
        self.rooted
            .pause_mutation(PublicationPausePoint::AfterPublication);
        if let Some(links) = &self.group_links {
            links
                .lock()
                .map_err(|_| RootedFsError::IncompleteStagedGroup)?
                .record_publication(&self.destination_path)
                .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                })?;
            if !matches!(
                self.expected_destination,
                HeldDestinationExpectation::Absent
            ) {
                self.group_private_link = None;
            }
        }
        self.cleanup_owned = if is_type_transition {
            self.retired_destination
                .as_ref()
                .and_then(|old| old.cleanup_identity())
        } else if published_via_link {
            self.cleanup_owned
        } else {
            None
        };
        self.advance_staging(if published_via_link { 1 } else { 0 })
            .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                path: self.destination_path.clone(),
                reason: error.to_string(),
            })?;
        if let Some(observation) = self.retired_destination.as_mut() {
            observation
                .record(
                    lineage.ok_or_else(|| {
                        std::io::Error::other("missing original retirement authority")
                    })?,
                    if is_type_transition {
                        RetirementStep::Exchange
                    } else {
                        RetirementStep::Unlink
                    },
                    &self.destination_path,
                )
                .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                })?;
        }
        if !is_type_transition {
            // Never retain old inode descriptors across file work or tree lifetime.
            self.retired_destination = None;
        }
        Ok(permits)
    }

    #[cfg(unix)]
    #[cfg(unix)]
    pub(super) fn finish_commit_blocking(
        &mut self,
        mut lineage: Option<&mut RetirementLineage>,
    ) -> Result<()> {
        let mut staged_link_removed = false;
        let mut cleanup = || -> Result<()> {
            let removed = self.remove_owned_contents()?;
            if removed {
                staged_link_removed = matches!(
                    self.expected_destination,
                    HeldDestinationExpectation::Absent
                );
                if let Some(observation) = self.retired_destination.as_mut() {
                    observation.record(
                        lineage.as_deref_mut().ok_or_else(|| {
                            std::io::Error::other("missing original retirement authority")
                        })?,
                        RetirementStep::Unlink,
                        &self.destination_path,
                    )?;
                }
            } else if self.retired_destination.is_some() {
                // A missing OLD binding is not proof of completed retirement:
                // a foreign rename may have retained the original inode elsewhere.
                return Err(RootedFsError::DestinationChanged(
                    self.destination_path.clone(),
                ));
            }
            self.retired_destination = None;
            if self.shared_staging_directory {
                Ok(())
            } else {
                self.release_private_directory_blocking()
            }
        };
        let cleanup_result = cleanup();
        if staged_link_removed {
            self.advance_staging(-1).map_err(|error| {
                RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                }
            })?;
        }
        cleanup_result.map_err(|error| RootedFsError::CommittedCleanupPending {
            path: self.destination_path.clone(),
            reason: format!(
                "{error}; private staging entry: {}",
                self.destination_path
                    .with_file_name(&self.staging_dir_name)
                    .display(),
            ),
        })?;
        self.verify_parent_binding()
            .map_err(|error| RootedFsError::CommittedParentChanged {
                path: self.destination_path.clone(),
                reason: error.to_string(),
            })
    }

    #[cfg(not(unix))]
    fn commit_blocking(
        &mut self,
        _admission: Option<&PublicationAdmission>,
        _validate_source: impl Fn() -> Result<()>,
        _data: Option<&mut File>,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    pub(super) fn verify_parent_binding(&self) -> Result<()> {
        if self.backup_address {
            self.rooted
                .verify_backup_address_blocking(&self.destination_path)?;
        }
        if self.destination_path.file_name() != Some(&self.destination_name) {
            return Err(RootedFsError::DestinationChanged(
                self.destination_path.clone(),
            ));
        }
        if let Some(parent) = &self.batch_parent {
            return parent.verify(&self.rooted);
        }
        self.rooted
            .verify_parent_binding_blocking(&self.destination_path, &self.parent_fd)
            .map_err(|_| RootedFsError::DestinationChanged(self.destination_path.clone()))
    }

    #[cfg(unix)]
    pub(super) fn verify_expected_destination(&self) -> Result<()> {
        if matches!(
            self.expected_destination,
            HeldDestinationExpectation::Absent
        ) {
            return self.verify_expected_destination_with_lineage(None);
        }
        let mut lineage = self
            .rooted
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.verify_expected_destination_with_lineage(Some(&mut lineage))
    }

    #[cfg(unix)]
    pub(super) fn verify_expected_destination_with_lineage(
        &self,
        lineage: Option<&mut RetirementLineage>,
    ) -> Result<()> {
        match self.expected_destination {
            HeldDestinationExpectation::Absent => verify_absent_at(
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
                &self.destination_path,
            ),
            expected => {
                let lineage = lineage.ok_or_else(|| {
                    std::io::Error::other("missing original retirement authority")
                })?;
                let HeldDestinationExpectation::Unchanged(expected) = expected else {
                    return Ok(());
                };
                let actual = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .and_then(|stat| identity_from_stat(&stat));
                if actual == Some(lineage.resolve(expected)?) {
                    Ok(())
                } else {
                    Err(RootedFsError::DestinationChanged(
                        self.destination_path.clone(),
                    ))
                }
            }
        }
    }
}

impl Drop for RootedNamespaceTransaction {
    fn drop(&mut self) {
        if self.disposition != NamespaceDisposition::Owned {
            return;
        }
        #[cfg(unix)]
        {
            // Drop cannot report failure; explicit abort reports retained artifacts.
            #[cfg(target_os = "linux")]
            if self.staged.is_some() && self.staging_is_on_fuse().is_ok_and(|fuse| fuse) {
                let _ = self.close_private_data_before_abort(None);
            }
            let _ = self.abort_staging(false);
        }
    }
}
