//! Separate private-entry cleanup ownership from its prepared publication seal.
#[cfg(unix)]
use super::local_source_effects::LocalSourceEffects;
use super::*;

#[derive(Clone, Copy)]
pub(super) struct VerifiedObservation {
    #[cfg(unix)]
    pub(super) stat: libc::stat,
}

#[cfg(unix)]
pub(super) struct OwnedStagingEntry {
    pub(super) file: Arc<File>,
    pub(super) created: libc::stat,
    pub(super) origin: StagingObjectOrigin,
}

/// Only the allocation-owning helper can mint this fact. In particular,
/// registration and a private hardlink do not establish exclusive allocation.
#[cfg(unix)]
pub(super) enum StagingObjectOrigin {
    Allocated { source: Option<LocalSourceEffects> },
    Borrowed,
}

#[cfg(unix)]
pub(super) fn same_inode(before: &libc::stat, after: &libc::stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_mode & libc::S_IFMT == after.st_mode & libc::S_IFMT
}

/// All properties except atime (our reads), ctime and nlink (native namespace
/// bookkeeping). Callers must check the exact expected nlink delta separately.
#[cfg(unix)]
pub(super) fn same_preserved_state(before: &libc::stat, after: &libc::stat) -> bool {
    let same = same_inode(before, after)
        && before.st_mode == after.st_mode
        && before.st_uid == after.st_uid
        && before.st_gid == after.st_gid
        && before.st_rdev == after.st_rdev
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec;
    #[cfg(target_os = "macos")]
    let same = same && before.st_flags == after.st_flags;
    same
}

#[cfg(unix)]
pub(super) fn same_observation(before: &libc::stat, after: &libc::stat) -> bool {
    same_preserved_state(before, after)
        && before.st_nlink == after.st_nlink
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
}

impl RootedStagedFile {
    #[cfg(unix)]
    pub(super) fn validate_private_source_effect_blocking(&self) -> Result<()> {
        let Some(effects) = &self.namespace.rooted.local_source_effects else {
            return Ok(());
        };
        let observed = self.observe_original_file()?;
        let owned = self
            .namespace
            .staged
            .as_ref()
            .ok_or_else(|| self.namespace.staging_changed())?;
        let independent = match &owned.origin {
            StagingObjectOrigin::Allocated {
                source: Some(birth),
            } if birth.same_source(effects) && self.namespace.group_links.is_none() => {
                effects.validate_lifetime_blocking()?;
                self.verify_private_link_topology(&observed)?;
                #[cfg(test)]
                self.namespace
                    .rooted
                    .pause_mutation(PublicationPausePoint::AfterSourceValidation);
                effects
                    .excludes_private_creator_blocking(self.namespace.staging_dir_fd.as_raw_fd())?
            }
            _ => false,
        };
        if !independent {
            self.namespace
                .rooted
                .require_source_effect_blocking(SourceEffect {
                    kind: if self.namespace.group_links.is_some() {
                        // The group owner accounts for every retained link.
                        SourceEffectKind::PrivateLeafMetadata
                    } else {
                        // Registration or another SOURCE owner is not creator
                        // evidence. Ordinary inode admission requires nlink=1.
                        SourceEffectKind::InodeMetadata
                    },
                    parent: self.namespace.staging_dir_fd.as_raw_fd(),
                    name: &self.namespace.temp_name,
                    object: Some(self.file.as_raw_fd()),
                    path: &self.namespace.destination_path,
                })?;
        }
        // Either SOURCE proof can outlive the original private-DIR binding.
        self.namespace.verify_group_links_blocking()?;
        self.namespace.verify_private_cleanup_directory_blocking()?;
        self.verify_private_link_topology(&self.observe_original_file()?)
    }

    #[cfg(unix)]
    fn verify_private_link_topology(&self, observed: &VerifiedObservation) -> Result<()> {
        let owned = self
            .namespace
            .staged
            .as_ref()
            .ok_or_else(|| self.namespace.staging_changed())?;
        if self.namespace.group_links.is_none()
            && (owned.created.st_nlink != 1
                || observed.stat.st_nlink != 1
                || observed.stat.st_mode & libc::S_IFMT != libc::S_IFREG)
        {
            return Err(self.namespace.staging_changed());
        }
        Ok(())
    }
}

// At most a small fixed number of idle directories survive between files.
// A checked-out directory belongs exclusively to one namespace transaction.
const MAX_IDLE_DIRECTORIES: usize = 16;

#[derive(Default)]
pub(super) struct Pool(std::sync::Mutex<Vec<IdleDirectory>>);

struct IdleDirectory {
    parent: Arc<OwnedFd>,
    // Any child path of the original parent can verify that parent's binding.
    destination: PathBuf,
    name: OsString,
    directory: Arc<OwnedFd>,
}

impl IdleDirectory {
    fn remove(&self, rooted: &RootedFs) -> Result<()> {
        rooted.verify_parent_binding_blocking(&self.destination, &self.parent)?;
        remove_owned_staging_dir_at(
            self.parent.as_raw_fd(),
            self.directory.as_raw_fd(),
            &self.name,
        )
    }

    fn cleanup_error(&self, error: RootedFsError) -> RootedFsError {
        RootedFsError::StagingAbortFailed {
            file: None,
            directory: Some(format!(
                "{}: {error}",
                self.destination.with_file_name(&self.name).display()
            )),
        }
    }
}

impl Pool {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<IdleDirectory>> {
        // The lock protects only Vec moves, not filesystem operations.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl RootedFs {
    pub(super) fn checkout_staging_directory(
        &self,
        relative: &Path,
        parent: &Arc<OwnedFd>,
        pool: Option<&Arc<Pool>>,
    ) -> Result<(OsString, Arc<OwnedFd>)> {
        if let Some(pool) = pool {
            let (idle, evicted) = {
                let mut idle = pool.lock();
                match idle
                    .iter()
                    .rposition(|entry| entry.destination.parent() == relative.parent())
                {
                    Some(slot) => (Some(idle.remove(slot)), None),
                    // A copy can traverse far more directories than fit in the
                    // pool. Let the new working set displace old idle stages.
                    None if idle.len() == MAX_IDLE_DIRECTORIES => (None, Some(idle.remove(0))),
                    None => (None, None),
                }
            };
            if let Some(evicted) = evicted {
                evicted
                    .remove(self)
                    .map_err(|error| evicted.cleanup_error(error))?;
            }
            if let Some(idle) = idle {
                let valid: Result<bool> = (|| {
                    let current = stat_fd(parent.as_raw_fd())?;
                    let original = stat_fd(idle.parent.as_raw_fd())?;
                    let directory = stat_fd(idle.directory.as_raw_fd())?;
                    let named = stat_at_optional(parent.as_raw_fd(), &idle.name)?;
                    Ok(same_inode(&current, &original)
                        && named.is_some_and(|named| same_inode(&named, &directory)))
                })();
                match valid {
                    Ok(true) => return Ok((idle.name, idle.directory)),
                    result => {
                        let operation = result
                            .err()
                            .unwrap_or(RootedFsError::StagingDirectoryChanged);
                        return Err(match idle.remove(self) {
                            Ok(()) => operation,
                            Err(error) => RootedFsError::StagingOperationAbortFailed {
                                operation: operation.to_string(),
                                abort: idle.cleanup_error(error).to_string(),
                            },
                        });
                    }
                }
            }
        }
        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let name = next_temp_name();
            match create_private_staging_dir_at(self, parent.as_raw_fd(), &name) {
                Ok(directory) => return Ok((name, Arc::new(directory))),
                Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::EEXIST) => {}
                Err(error) => return Err(error),
            }
        }
        Err(RootedFsError::StagingNameExhausted(TEMP_CREATE_ATTEMPTS))
    }

    pub(crate) async fn drain_staging(&self) -> Result<()> {
        let Some(pool) = self.staging_pool.clone() else {
            return Ok(());
        };
        let rooted = self.clone();
        tokio::task::spawn_blocking(move || {
            let idle = std::mem::take(&mut *pool.lock());
            let mut failure = None;
            for entry in idle {
                if let Err(error) = entry.remove(&rooted) {
                    failure.get_or_insert_with(|| entry.cleanup_error(error));
                }
            }
            failure.map_or(Ok(()), Err)
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_full_pool_rotates_parents_and_does_not_remove_foreign_staging_names() {
    let fixture = tempfile::tempdir().unwrap();
    let mut root = RootedFs::open(fixture.path().to_path_buf()).await.unwrap();
    root.verify_destination_address = true;
    root.staging_pool = Some(Arc::default());
    let stage = |i| {
        let relative = RelativePath::new(format!("d{i}/new")).unwrap();
        root.begin_staged_file_with_expectation_blocking(&relative, ExpectedDestination::Absent)
    };
    for i in 0..=MAX_IDLE_DIRECTORIES {
        std::fs::create_dir(fixture.path().join(format!("d{i}"))).unwrap();
        stage(i).unwrap().abort().unwrap();
    }
    assert_eq!(
        std::fs::read_dir(fixture.path().join("d0"))
            .unwrap()
            .count(),
        0
    );
    let active = stage(MAX_IDLE_DIRECTORIES).unwrap();
    let named = fixture
        .path()
        .join(format!("d{MAX_IDLE_DIRECTORIES}"))
        .join(&active.namespace.staging_dir_name);
    active.abort().unwrap();
    let moved = fixture.path().join("moved");
    std::fs::rename(&named, &moved).unwrap();
    std::fs::create_dir(&named).unwrap();
    std::fs::write(named.join("foreign"), b"keep").unwrap();
    assert!(matches!(
        stage(MAX_IDLE_DIRECTORIES),
        Err(RootedFsError::StagingOperationAbortFailed { .. })
    ));
    root.drain_staging().await.unwrap();
    assert!(moved.is_dir());
    assert_eq!(std::fs::read(named.join("foreign")).unwrap(), b"keep");
    for i in 0..MAX_IDLE_DIRECTORIES {
        assert_eq!(
            std::fs::read_dir(fixture.path().join(format!("d{i}")))
                .unwrap()
                .count(),
            0
        );
    }
}

impl RootedNamespaceTransaction {
    pub(super) fn release_private_directory_blocking(&mut self) -> Result<()> {
        if self.reuse_staging_directory {
            self.verify_private_cleanup_directory_blocking()?;
            let pool = self
                .rooted
                .staging_pool
                .as_ref()
                .expect("reusable stage requires a pool");
            let mut idle = pool.lock();
            if idle.len() < MAX_IDLE_DIRECTORIES {
                idle.push(IdleDirectory {
                    parent: Arc::clone(&self.parent_fd),
                    destination: self.destination_path.clone(),
                    name: self.staging_dir_name.clone(),
                    directory: Arc::clone(&self.staging_dir_fd),
                });
                return Ok(());
            }
        }
        self.remove_private_directory_blocking()
    }

    #[cfg(unix)]
    fn staging_changed(&self) -> RootedFsError {
        RootedFsError::StagingEntryChanged(self.destination_path.clone())
    }

    /// Register immediately after creation, before fallible metadata preparation.
    /// An absent owner is never a wildcard permitting cleanup of a named entry.
    #[cfg(unix)]
    pub(super) fn register_staging(&mut self, file: &File) -> Result<()> {
        self.register_observed_staging(file, stat_fd(file.as_raw_fd())?)
    }

    /// Preserve a checked creation observation rather than adopting later
    /// link-count changes while retaining the genuine descriptor pin.
    #[cfg(unix)]
    pub(super) fn register_observed_staging(
        &mut self,
        file: &File,
        created: libc::stat,
    ) -> Result<()> {
        // Cached inode numbers authorize cleanup only while a descriptor pins
        // that inode against reuse, including descriptor-exhaustion failures.
        let retained = file.try_clone()?;
        self.staged = Some(OwnedStagingEntry {
            file: Arc::new(retained),
            created,
            origin: StagingObjectOrigin::Borrowed,
        });
        self.cleanup_owned = Some(created);
        self.observe_staging()?;
        Ok(())
    }

    /// Mint allocation evidence at O_EXCL, under the current sealed SOURCE
    /// owner. Retain the genuine FD before a fallible writer-FD duplication.
    #[cfg(unix)]
    pub(super) fn create_regular_staging_file_blocking(&mut self) -> Result<File> {
        let source = self.rooted.local_source_effects.clone();
        if let Some(source) = &source {
            source.validate_lifetime_blocking()?;
        }
        let file = create_staging_file_at(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
        #[cfg(test)]
        self.rooted
            .pause_mutation(PublicationPausePoint::AfterPrivateFileCreation);
        let created = stat_fd(file.as_raw_fd())?;
        self.staged = Some(OwnedStagingEntry {
            file: Arc::new(file),
            created,
            origin: StagingObjectOrigin::Allocated { source },
        });
        self.cleanup_owned = Some(created);
        let named = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
        if created.st_nlink != 1 || !named.is_some_and(|named| same_observation(&created, &named)) {
            return Err(self.staging_changed());
        }
        Ok(self
            .staged
            .as_ref()
            .ok_or_else(|| self.staging_changed())?
            .file
            .try_clone()?)
    }

    #[cfg(unix)]
    pub(super) fn observe_staging(&self) -> Result<VerifiedObservation> {
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        let held = stat_fd(owned.file.as_raw_fd())?;
        let named = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?
            .ok_or_else(|| self.staging_changed())?;
        if !same_inode(&owned.created, &held) || !same_observation(&held, &named) {
            return Err(self.staging_changed());
        }
        if let Some(sealed) = self.sealed {
            if !same_observation(&sealed.stat, &held) {
                return Err(self.staging_changed());
            }
        }
        Ok(VerifiedObservation { stat: held })
    }

    #[cfg(unix)]
    pub(super) fn seal_staging(&mut self) -> Result<()> {
        let observed = self.observe_staging()?;
        self.sealed.get_or_insert(observed);
        Ok(())
    }

    /// Advance only our exact namespace link-count transition. Stat checks do
    /// not isolate a foreign ctime-only edit during our syscall; this is not CAS.
    #[cfg(unix)]
    pub(super) fn advance_staging(&mut self, link_delta: i8) -> Result<()> {
        let before = self.sealed.ok_or_else(|| self.staging_changed())?.stat;
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        let after = stat_fd(owned.file.as_raw_fd())?;
        let links = match link_delta {
            1 => before.st_nlink.checked_add(1),
            -1 => before.st_nlink.checked_sub(1),
            0 => Some(before.st_nlink),
            _ => None,
        };
        if !same_preserved_state(&before, &after) || links != Some(after.st_nlink) {
            return Err(self.staging_changed());
        }
        self.sealed = Some(VerifiedObservation { stat: after });
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn verify_private_cleanup_parent_blocking(&self) -> Result<()> {
        let qualified = matches!(
            self.private_creation,
            local_source_effects::PrivateCreationAdmission::Qualified(_)
        );
        if !qualified && !self.rooted.verify_destination_address {
            // Without a SOURCE scope, retained private ownership survives parent
            // relocation. The private directory's own named binding is still
            // checked before touching its contents.
            return Ok(());
        }
        // SOURCE health is irrelevant, but every original DST ancestor still
        // matters: a foreign SOURCE directory could now enclose the same parent.
        if qualified {
            self.rooted.require_namespace_sealed()?;
            if !self.rooted.verify_destination_address {
                self.rooted.verify_root_path_blocking()?;
            }
        }
        self.rooted
            .verify_parent_binding_blocking(&self.destination_path, &self.parent_fd)?;
        self.private_creation
            .verify_parent_blocking(self.parent_fd.as_raw_fd(), &self.destination_path)
    }

    /// A held creator directory alone is insufficient: it may have been moved
    /// into SOURCE. Check its original DST parent/name before touching children.
    #[cfg(unix)]
    pub(super) fn verify_private_cleanup_directory_blocking(&self) -> Result<()> {
        self.verify_private_cleanup_parent_blocking()?;
        self.verify_private_directory_name_blocking()
    }

    /// Check the private name after the caller has just verified the parent.
    #[cfg(unix)]
    pub(super) fn verify_private_directory_name_blocking(&self) -> Result<()> {
        let held = stat_fd(self.staging_dir_fd.as_raw_fd())?;
        let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.staging_dir_name)?;
        if named.as_ref().is_some_and(|named| same_inode(&held, named))
            || (named.is_none() && held.st_nlink == 0)
        {
            Ok(())
        } else {
            Err(RootedFsError::StagingDirectoryChanged)
        }
    }

    #[cfg(unix)]
    pub(super) fn remove_owned_contents(&mut self) -> Result<bool> {
        if self.disposition == NamespaceDisposition::Published && self.cleanup_owned.is_none() {
            // A replacement rename consumed our private file. Do not walk
            // the parent to acquire unlink authority we cannot use; release
            // of the private directory still validates its binding.
            return if stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?.is_none()
            {
                Ok(false)
            } else {
                Err(self.staging_changed())
            };
        }
        self.verify_private_cleanup_directory_blocking()?;
        let Some(named) = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?
        else {
            return Ok(false);
        };
        if !self
            .cleanup_owned
            .as_ref()
            .is_some_and(|owned| same_inode(owned, &named))
        {
            return Err(self.staging_changed());
        }
        // Exchange parks OLD here. Verify its exact retirement version
        // against the name just observed under the checked directory.
        if self.disposition == NamespaceDisposition::Published {
            if let Some(observation) = self.retired_destination.as_ref() {
                observation.verify(&named, &self.destination_path)?;
            }
        }
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        if same_inode(&owned.created, &named) {
            let held = stat_fd(owned.file.as_raw_fd())?;
            let require_seal =
                self.strict_cleanup || self.disposition != NamespaceDisposition::Owned;
            // Groups and completed publications may share a visible inode.
            // Their full seal includes each proven own link transition. Compare
            // it with the same stat used to check the current private name.
            if !same_inode(&owned.created, &held)
                || !same_observation(&held, &named)
                || (require_seal
                    && !self
                        .sealed
                        .is_some_and(|seal| same_observation(&seal.stat, &held)))
                || (!self.strict_cleanup
                    && self.disposition == NamespaceDisposition::Owned
                    && held.st_nlink
                        != match owned.origin {
                            StagingObjectOrigin::Allocated { .. } => 1,
                            StagingObjectOrigin::Borrowed => owned.created.st_nlink,
                        })
            {
                // An unexpected outside alias can be in SOURCE; unlink would
                // change its nlink/ctime. Groups instead use their full seal
                // and the exact owned -1 transition in abort_blocking.
                return Err(self.staging_changed());
            }
        } else {
            // Creation does not authorize retirement, even when the private
            // container is genuinely ours.
            self.rooted.require_source_effect_blocking(SourceEffect {
                kind: SourceEffectKind::NamespaceRetirement,
                parent: self.staging_dir_fd.as_raw_fd(),
                name: &self.temp_name,
                object: None,
                path: &self.destination_path,
            })?;
        }
        // Retiring the original creator ends the group's custody and needs
        // the all-member check. Removing this member's own private alias (or
        // retired OLD) changes no published binding or preservation metadata.
        if matches!(
            self.group_private_link,
            Some(group_links::PrivateLink::Anchor)
        ) {
            self.verify_group_links_blocking()?;
        } else {
            self.verify_group_creator_blocking()?;
        }
        if self.group_links.is_some() {
            self.verify_private_cleanup_directory_blocking()?;
            self.observe_staging()?;
        }
        // Mutable private directory children do not invalidate inode ownership.
        // Never recursively delete them: rmdir retains a nonempty artifact.
        unlink_at(
            self.staging_dir_fd.as_raw_fd(),
            &self.temp_name,
            named.st_mode & libc::S_IFMT == libc::S_IFDIR,
        )?;
        if let Some(link) = self.group_private_link.take() {
            if let (group_links::PrivateLink::Anchor, Some(links)) = (link, &self.group_links) {
                links
                    .lock()
                    .map_err(|_| RootedFsError::IncompleteStagedGroup)?
                    .retire_anchor();
            }
        }
        Ok(true)
    }
}
