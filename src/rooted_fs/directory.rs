//! Observation-bound directory metadata, applied only in journal finalization.
use super::*;

/// Bound the existing directory's working access by the captured SOURCE mode.
/// If comparison policy retains OLD metadata, refuse excess access rather than
/// narrowing it and then restoring permissions the operator asked us to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirectoryAccess {
    pub(crate) source_mode: u32,
    pub(crate) allow_narrow: bool,
    pub(crate) source_acl: Option<[u8; 32]>,
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // Native mode_t widths differ.
pub(super) fn mode_bits(stat: &libc::stat) -> u32 {
    (stat.st_mode as u32) & 0o7777
}

#[cfg(unix)]
pub(super) fn require_namespace_write_access(fd: RawFd, path: &Path) -> Result<()> {
    // SAFETY: the held descriptor is a directory and "." is a live C string.
    if unsafe { libc::faccessat(fd, c".".as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) } != 0
    {
        return Err(RootedFsError::DestinationDirectoryUnwritable {
            path: path.to_path_buf(),
            source: std::io::Error::last_os_error(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct DirectoryPreservation {
    pub xattrs: Option<Vec<(OsString, Vec<u8>)>>,
    pub acl: Option<String>,
    pub bsd_flags: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DirectoryPreservationRequest {
    pub xattrs: bool,
    pub acl: bool,
    pub bsd_flags: bool,
    pub(crate) acl_access: bool,
}

impl RootedFs {
    #[cfg(unix)]
    pub(super) fn protect_directory_access(
        &self,
        fd: RawFd,
        access: DirectoryAccess,
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let too_open = |mode| mode & 0o077 & !access.source_mode != 0;
        let check_acl = || -> Result<()> {
            #[cfg(target_os = "macos")]
            if access.source_mode & 0o077 != 0o077 && staging_directory::macos_acl_present(fd)? {
                #[cfg(feature = "acl")]
                if access
                    .source_acl
                    .is_some_and(|source| super::acl_macos::access_digest(fd).ok() == Some(source))
                {
                    return Ok(());
                }
                // Darwin allow ACEs are not masked by chmod. Do not remove an
                // existing ACL or write descendants when its access is unknown.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cannot verify destination directory access under its existing ACL",
                )
                .into());
            }
            Ok(())
        };
        verify()?;
        check_acl()?;
        if !too_open(mode_bits(&stat_fd(fd)?)) {
            return Ok(());
        }
        if !access.allow_narrow {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "destination directory is more permissive than SOURCE and its metadata must be left unchanged",
            )
            .into());
        }
        let _permit = self.admit_mutation_blocking()?;
        verify()?;
        let before = stat_fd(fd)?;
        let restricted = mode_bits(&before) & !(0o077 & !access.source_mode);
        apply_fd_metadata(fd, Some(restricted), None, false)?;
        verify()?;
        check_acl()?;
        let after = stat_fd(fd)?;
        if before.st_gid != after.st_gid || (before.st_mode ^ after.st_mode) & libc::S_ISGID != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "narrowing destination directory access changed its inherited group policy",
            )
            .into());
        }
        if too_open(mode_bits(&after)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "destination directory did not retain its restricted mode",
            )
            .into());
        }
        Ok(())
    }

    pub(crate) fn prepare_existing_directory_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        access: DirectoryAccess,
    ) -> Result<EntryIdentity> {
        #[cfg(unix)]
        {
            self.require_writable()?;
            let changed = || RootedFsError::DestinationChanged(path.as_path().to_path_buf());
            let (parent, leaf) = self.open_parent_blocking(path.as_path())?;
            let dir = open_dir_at(parent.as_raw_fd(), &leaf)?;
            let fd = dir.as_raw_fd();
            let held = stat_fd(fd)?;
            if identity_from_stat(&held) != Some(expected)
                || identity_from_stat(&stat_at_no_follow(parent.as_raw_fd(), &leaf)?)
                    != Some(expected)
            {
                return Err(changed());
            }
            self.verify_namespace_child(path.as_path(), fd)?;
            let verify = || {
                self.verify_parent_binding_blocking(path.as_path(), &parent)?;
                let named = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
                if named.st_mode & libc::S_IFMT != libc::S_IFDIR
                    || named.st_dev != held.st_dev
                    || named.st_ino != held.st_ino
                {
                    return Err(changed());
                }
                Ok(())
            };
            self.protect_directory_access(fd, access, verify)?;
            let current = identity_from_stat(&stat_fd(fd)?).ok_or_else(changed)?;
            if identity_from_stat(&stat_at_no_follow(parent.as_raw_fd(), &leaf)?) != Some(current) {
                return Err(changed());
            }
            Ok(current)
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected, access);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// In-place canonical finalization, not rollback-capable replacement.
    /// Admission covers this multi-field operation, not atomicity: after it
    /// starts, cancellation cannot interrupt it and failures may leave some
    /// fields applied. Directory link counts are not regular-file sharing.
    /// Mode precedes ACL application; conflicting effective modes fail rather
    /// than silently changing an ACL mask. Immutable flags are last, after
    /// children, deletion and every other required field.
    pub fn finalize_directory_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &DirectoryPreservation,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            self.finalize_directory_pinned_blocking(
                path,
                expected,
                unix_mode,
                modified,
                preservation,
                None,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected, unix_mode, modified, preservation);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
    #[cfg(unix)]
    pub(crate) fn finalize_directory_pinned_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &DirectoryPreservation,
        pins: Option<&super::dir_pins::DirPinCache>,
    ) -> Result<()> {
        self.with_directory_parent(path, pins, |parent, leaf| {
            self.require_writable()?;
            let preservation = MetadataPreservation {
                xattrs: preservation.xattrs.as_deref(),
                acl: preservation.acl.as_deref(),
                bsd_flags: preservation.bsd_flags,
            };
            preservation.validate()?;
            let changed = || RootedFsError::DestinationChanged(path.as_path().to_path_buf());
            let file = File::from(open_dir_at(parent.raw(), leaf)?);
            let held = stat_fd(file.as_raw_fd())?;
            let named = stat_at_no_follow(parent.raw(), leaf)?;
            if identity_from_stat(&held) != Some(expected)
                || identity_from_stat(&named) != Some(expected)
                || held.st_mode & libc::S_IFMT != libc::S_IFDIR
                || named.st_mode & libc::S_IFMT != libc::S_IFDIR
            {
                return Err(changed());
            }
            self.verify_namespace_child(path.as_path(), file.as_raw_fd())?;
            if preservation.basic_only() && unix_mode.is_none() && modified.is_none() {
                // Empty basic finalization is observation work, not permission
                // to mutate a directory or demand a full SOURCE data census.
                parent.verify(self, path.as_path())?;
                let _permit = self.admit_validated_observation_blocking(None)?;
                return Ok(());
            }
            // Mutation path: the parent was just verified by the sealed walk
            // that opened it, and the post-admission verify below runs before
            // any filesystem mutation. Only atomic admission sits between
            // that walk and the verify, so a second pre-admission walk would
            // repeat the same catalogue acquisition without new evidence.
            let timestamp_only = preservation.basic_only() && unix_mode.is_none();

            let _permit = self.admit_mutation_blocking()?;
            parent.verify(self, path.as_path())?;
            if identity_from_stat(&stat_at_no_follow(parent.raw(), leaf)?) != Some(expected) {
                return Err(changed());
            }

            if timestamp_only {
                // The native footprint is deliberately limited to the FD's
                // mtime/ctime; UTIME_OMIT preserves atime. Do not route this
                // admission through a broader preservation setter.
                apply_fd_metadata(
                    file.as_raw_fd(),
                    None,
                    modified,
                    self.mount_policy.assume_exclusive,
                )?;
            } else {
                preservation.apply(
                    &file,
                    unix_mode,
                    modified,
                    self.mount_policy.assume_exclusive,
                )?;
            }
            // chmod/ACL may change the mode included in directory tokens.
            // Revalidate the visible name against this held inode's new token,
            // never adopt the identity of a fresh pathname lookup.
            parent.verify(self, path.as_path())?;
            let current = identity_from_stat(&stat_fd(file.as_raw_fd())?)
                .ok_or_else(|| RootedFsError::DestinationChanged(path.as_path().to_path_buf()))?;
            let named = stat_at_no_follow(parent.raw(), leaf)?;
            if named.st_mode & libc::S_IFMT != libc::S_IFDIR
                || identity_from_stat(&named) != Some(current)
            {
                return Err(RootedFsError::DestinationChanged(
                    path.as_path().to_path_buf(),
                ));
            }
            Ok(())
        })
    }
}
