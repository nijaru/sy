//! Rooted entry observations and descriptor-based metadata I/O.
use super::*;

impl RootedFs {
    /// Read bounded metadata from the scanned observation on a blocking worker,
    /// never minting source authority from a fresh pathname lookup.
    pub(crate) fn read_observed_xattrs_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Vec<(OsString, Vec<u8>)>> {
        self.read_observed_metadata_blocking(relative, kind, expected, read_xattrs_from_file)
    }

    pub(crate) fn read_observed_acl_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Option<String>> {
        self.read_observed_metadata_blocking(relative, kind, expected, |file| {
            self.read_acl_from_file(file)
        })
    }

    #[cfg(unix)]
    pub(super) fn read_observed_metadata_blocking<T>(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        if self.is_source_authority() {
            if self.uses_direct_source_address() {
                self.verify_source_root_path_blocking()?;
                if kind == EntryKind::File {
                    let file = self.open_source_input_blocking(relative)?;
                    let window = self.begin_source_input_read_blocking(relative, &file)?;
                    if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                        != Some(expected)
                    {
                        return Err(self.changed_source_read(relative));
                    }
                    let value = read(window.file())?;
                    window.finish()?;
                    return Ok(value);
                }
                let file = self.open_xattr_entry_blocking(relative.as_path(), kind)?;
                if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                    != Some(expected)
                {
                    return Err(self.changed_source_read(relative));
                }
                let value = read(&file)?;
                if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                    != Some(expected)
                    || self.path_identity_blocking(relative)? != Some((kind, expected))
                {
                    return Err(self.changed_source_read(relative));
                }
                self.verify_source_root_path_blocking()?;
                return Ok(value);
            }
            let file = if kind == EntryKind::File {
                self.open_observed_regular_blocking(relative)?
            } else {
                self.open_xattr_entry_blocking(relative.as_path(), kind)?
            };
            let window = self.begin_source_input_read_blocking(relative, &file)?;
            if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                != Some(expected)
            {
                return Err(self.changed_source_read(relative));
            }
            let value = read(window.file())?;
            window.finish()?;
            return Ok(value);
        }
        self.read_observed_destination_metadata_blocking(relative, kind, expected, read)
            .map_err(|error| match error {
                RootedFsError::DestinationChanged(path) => {
                    RootedFsError::SourceMetadataChanged(path)
                }
                error => error,
            })
    }

    /// Retained OLD metadata has destination identity and lineage, never a
    /// SOURCE read window or a source-change/retry classification.
    #[cfg(unix)]
    pub(super) fn read_observed_destination_metadata_blocking<T>(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.verify_root_path_blocking()?;
        let expected = lineage.resolve(expected)?;
        let file = self.open_xattr_entry_blocking(relative.as_path(), kind)?;
        let changed = || RootedFsError::DestinationChanged(relative.as_path().to_path_buf());
        let validate = || -> Result<()> {
            if crate::endpoint::local_identity::metadata_identity(&file.metadata()?, kind)
                != Some(expected)
            {
                return Err(changed());
            }
            Ok(())
        };
        validate()?;
        let value = read(&file)?;
        validate()?;
        // Resolve only to compare with the required observation, not to grant
        // a new identity. The value came from the same held FD at both checks.
        if self.path_identity_blocking(relative)? != Some((kind, expected)) {
            return Err(changed());
        }
        Ok(value)
    }

    #[cfg(not(unix))]
    fn read_observed_metadata_blocking<T>(
        &self,
        _relative: &RelativePath,
        _kind: EntryKind,
        _expected: EntryIdentity,
        _read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Read preservation xattrs through a regular file handle opened beneath
    /// this root. The caller must pass the handle whose identity was validated
    /// for the in-flight transfer; this keeps metadata bound to those bytes.
    pub fn read_open_file_xattrs_blocking(
        &self,
        file: &File,
        relative: &RelativePath,
    ) -> Result<Vec<(OsString, Vec<u8>)>> {
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(
                relative.as_path().to_path_buf(),
            ));
        }
        if let Some(read) = self.begin_source_read_if_source_blocking(relative, file)? {
            let value = read.xattrs()?;
            read.finish()?;
            return Ok(value);
        }
        read_xattrs_from_file(file)
    }

    /// Mirror an extended-attribute set onto a regular file beneath the
    /// pinned root: every requested attribute is set and every existing
    /// attribute absent from the request is removed. The leaf is opened without
    /// following a symlink and every mutation goes through that held
    /// descriptor. Directories require observed journal finalization;
    /// symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_xattrs_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        xattrs: &[(OsString, Vec<u8>)],
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                xattrs: Some(xattrs),
                ..Default::default()
            },
        )
    }

    /// Read a file's ACL through the already-open handle for its in-flight
    /// transfer, rather than reopening the visible path for a metadata RPC.
    pub fn read_open_file_acl_blocking(
        &self,
        file: &File,
        relative: &RelativePath,
    ) -> Result<Option<String>> {
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(
                relative.as_path().to_path_buf(),
            ));
        }
        if let Some(read) = self.begin_source_read_if_source_blocking(relative, file)? {
            let value = read.acl()?;
            read.finish()?;
            return Ok(value);
        }
        self.read_acl_from_file(file)
    }

    /// Mirror an access-control list, as exacl unified-entries text, onto one
    /// regular file beneath the pinned root. An empty string clears the
    /// list (on Linux the mode-derived base entries are restored, matching
    /// `LocalEndpoint::write_acl`). The leaf is opened without following a
    /// symlink and every mutation goes through that held descriptor.
    /// Directories require observed journal finalization; symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_acl_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        acl: &str,
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        if kind == EntryKind::Symlink {
            return Err(RootedFsError::UnsupportedSymlinkAcls);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                acl: Some(acl),
                ..Default::default()
            },
        )
    }

    /// Demand-driven flags bound to the scanned inode, not an unchecked pathname.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_observed_bsd_flags_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<u32> {
        use std::os::macos::fs::MetadataExt;
        self.read_observed_metadata_blocking(relative, kind, expected, |file| {
            Ok(file.metadata()?.st_flags())
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read_observed_bsd_flags_blocking(
        &self,
        _relative: &RelativePath,
        _kind: EntryKind,
        _expected: EntryIdentity,
    ) -> Result<u32> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Read demand-driven flags from the ORIGINAL held content descriptor.
    /// The source carrier owns identity/name validation around this read.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_open_file_bsd_flags_blocking(&self, file: &File) -> Result<u32> {
        use std::os::macos::fs::MetadataExt;
        Ok(file.metadata()?.st_flags())
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read_open_file_bsd_flags_blocking(&self, _file: &File) -> Result<u32> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Mirror BSD file flags onto one regular file beneath the pinned
    /// root (macOS only): 0 clears every flag. The leaf is opened without
    /// following a symlink and the mutation goes through that held
    /// descriptor. Directories require observed journal finalization;
    /// symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_bsd_flags_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        flags: u32,
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        if kind == EntryKind::Symlink {
            return Err(RootedFsError::UnsupportedSymlinkBsdFlags);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                bsd_flags: Some(flags),
                ..Default::default()
            },
        )
    }

    /// Apply requested metadata to an existing entry beneath the pinned root.
    /// Regular files and directories are identity-checked through the same held
    /// no-follow descriptor used for mutation. Later namespace substitution
    /// cannot redirect chmod/timestamps to a different inode. This is an
    /// in-place update, not an atomic multi-field transaction.
    ///
    /// Symlink timestamps use a held parent and AT_SYMLINK_NOFOLLOW. Their
    /// identity check and timestamp syscall are separate: they detect observed
    /// substitution but do not provide compare-and-swap on the symlink inode.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn apply_metadata_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        self.apply_observed_preservation_blocking(
            relative,
            kind,
            expected,
            unix_mode,
            modified,
            &MetadataPreservation::default(),
        )
        .map(|_| ())
    }

    /// Unobserved single-field APIs capture an expectation, then use the same
    /// held-FD validation/effect guard as an observed multi-field request.
    fn write_preservation_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        preservation: &MetadataPreservation<'_>,
    ) -> Result<()> {
        preservation.validate()?;
        let expected = self
            .path_identity_blocking(relative)?
            .filter(|(actual, _)| *actual == kind)
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.as_path().to_path_buf()))?
            .1;
        self.apply_observed_preservation_blocking(
            relative,
            kind,
            expected,
            None,
            None,
            preservation,
        )
        .map(|_| ())
    }

    #[cfg(all(unix, feature = "acl"))]
    pub(super) fn read_acl_from_file(&self, file: &File) -> Result<Option<String>> {
        let entries = read_acl_entries_fd(file)?;
        if entries.is_empty() {
            return Ok(None);
        }
        check_acl_text_bounded(exacl::to_string(&entries)?)
    }

    #[cfg(all(unix, not(feature = "acl")))]
    pub(super) fn read_acl_from_file(&self, _file: &File) -> Result<Option<String>> {
        Err(RootedFsError::AclUnsupported(
            "ACL preservation requires the acl feature; rebuild with --features acl",
        ))
    }

    #[cfg(not(unix))]
    pub(super) fn read_acl_from_file(&self, _file: &File) -> Result<Option<String>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Open one file or directory leaf for descriptor-based attribute access.
    /// The parent is resolved without following peer-controlled symlinks and
    /// the leaf is opened without following a symlink, so both reading and
    /// writing attributes stay confined to the held root.
    #[cfg(unix)]
    pub(super) fn open_xattr_entry_blocking(
        &self,
        relative: &Path,
        kind: EntryKind,
    ) -> Result<File> {
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let file = match kind {
            EntryKind::File => {
                let file = open_file_at(parent.as_raw_fd(), &leaf)?;
                if !file.metadata()?.file_type().is_file() {
                    return Err(RootedFsError::NotRegularFile(relative.to_path_buf()));
                }
                file
            }
            EntryKind::Directory => {
                let directory = open_dir_at(parent.as_raw_fd(), &leaf)?;
                self.verify_namespace_directory(relative, directory.as_raw_fd())?;
                File::from(directory)
            }
            EntryKind::Symlink => return Err(RootedFsError::UnsupportedSymlinkXattrs),
        };
        Ok(file)
    }

    #[cfg(unix)]
    pub(super) fn verify_metadata_binding_blocking(
        &self,
        relative: &Path,
        file: &File,
        kind: EntryKind,
    ) -> Result<()> {
        let path = RelativePath::new(relative.to_path_buf())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        if kind == EntryKind::Directory {
            self.verify_namespace_directory(relative, file.as_raw_fd())?;
        }
        let held = identity_from_stat(&stat_fd(file.as_raw_fd())?)
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
        if self.path_identity_blocking(&path)? != Some((kind, held)) {
            return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
        }
        Ok(())
    }
}

#[cfg(all(unix, feature = "acl"))]
fn check_acl_text_bounded(text: String) -> Result<Option<String>> {
    if text.len() > crate::protocol::MAX_ACL_TEXT_BYTES {
        return Err(RootedFsError::AclSetTooLarge {
            len: text.len(),
            max: crate::protocol::MAX_ACL_TEXT_BYTES,
        });
    }
    Ok(Some(text))
}
