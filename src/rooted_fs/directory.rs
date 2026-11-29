//! Observation-bound directory metadata, applied only in journal finalization.
use super::*;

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
}

impl RootedFs {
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
            self.require_writable()?;
            let preservation = MetadataPreservation {
                xattrs: preservation.xattrs.as_deref(),
                acl: preservation.acl.as_deref(),
                bsd_flags: preservation.bsd_flags,
            };
            preservation.validate()?;
            let changed = || RootedFsError::DestinationChanged(path.as_path().to_path_buf());
            let (parent, leaf) = self.open_parent_blocking(path.as_path())?;
            let file = File::from(open_dir_at(parent.as_raw_fd(), &leaf)?);
            let held = stat_fd(file.as_raw_fd())?;
            let named = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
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
                let _permit = self.admit_validated_observation_blocking(None)?;
                return Ok(());
            }
            let timestamp_only = preservation.basic_only() && unix_mode.is_none();

            let _permit = self.admit_mutation_blocking()?;

            if timestamp_only {
                // The native footprint is deliberately limited to the FD's
                // mtime/ctime; UTIME_OMIT preserves atime. Do not route this
                // admission through a broader preservation setter.
                apply_fd_metadata(file.as_raw_fd(), None, modified)?;
            } else {
                preservation.apply(&file, unix_mode, modified)?;
            }
            // chmod/ACL may change the mode included in directory tokens.
            // Revalidate the visible name against this held inode's new token,
            // never adopt the identity of a fresh pathname lookup.
            let current = identity_from_stat(&stat_fd(file.as_raw_fd())?)
                .ok_or_else(|| RootedFsError::DestinationChanged(path.as_path().to_path_buf()))?;
            let named = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
            if named.st_mode & libc::S_IFMT != libc::S_IFDIR
                || identity_from_stat(&named) != Some(current)
            {
                return Err(RootedFsError::DestinationChanged(
                    path.as_path().to_path_buf(),
                ));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected, unix_mode, modified, preservation);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}
