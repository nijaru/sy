//! One observed inode owns every requested in-place preservation field.
use super::*;

#[derive(Debug, Default)]
pub(crate) struct MetadataPreservation<'a> {
    pub xattrs: Option<&'a [(OsString, Vec<u8>)]>,
    pub acl: Option<&'a str>,
    pub bsd_flags: Option<u32>,
}

impl MetadataPreservation<'_> {
    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(xattrs) = self.xattrs {
            if xattrs.len() > crate::protocol::MAX_XATTR_ENTRIES {
                return Err(RootedFsError::XattrTooManyEntries {
                    count: xattrs.len(),
                    max: crate::protocol::MAX_XATTR_ENTRIES,
                });
            }
            #[cfg(unix)]
            let total = xattrs.iter().try_fold(0_usize, |total, (name, value)| {
                total
                    .checked_add(name.as_bytes().len())?
                    .checked_add(value.len())
            });
            #[cfg(not(unix))]
            let total = xattrs.iter().try_fold(0_usize, |total, (name, value)| {
                total.checked_add(name.len())?.checked_add(value.len())
            });
            let total = total.unwrap_or(usize::MAX);
            if total > crate::protocol::MAX_XATTR_TOTAL_BYTES {
                return Err(RootedFsError::XattrSetTooLarge {
                    len: total,
                    max: crate::protocol::MAX_XATTR_TOTAL_BYTES,
                });
            }
        }
        if let Some(acl) = self.acl {
            if acl.len() > crate::protocol::MAX_ACL_TEXT_BYTES {
                return Err(RootedFsError::AclSetTooLarge {
                    len: acl.len(),
                    max: crate::protocol::MAX_ACL_TEXT_BYTES,
                });
            }
            #[cfg(all(feature = "acl", any(target_os = "linux", target_os = "macos")))]
            acl_state::validate_acl_entries(&exacl::from_str(acl)?)?;
            #[cfg(not(all(feature = "acl", any(target_os = "linux", target_os = "macos"))))]
            return Err(RootedFsError::AclUnsupported(
                "ACL preservation requires supported Unix and the acl feature",
            ));
        }
        #[cfg(not(target_os = "macos"))]
        if self.bsd_flags.is_some() {
            return Err(RootedFsError::UnsupportedPlatform);
        }
        Ok(())
    }

    pub(crate) const fn basic_only(&self) -> bool {
        self.xattrs.is_none() && self.acl.is_none() && self.bsd_flags.is_none()
    }

    /// Demand-read only requested fields. Unknown ACL read permission cannot
    /// establish an effect-free request, but does not forbid an exclusive SET.
    #[cfg(unix)]
    pub(super) fn matches(
        &self,
        file: &File,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<bool> {
        let current = stat_fd(file.as_raw_fd())?;
        if !basic_metadata_matches(&current, unix_mode, modified)? {
            return Ok(false);
        }
        if let Some(xattrs) = self.xattrs {
            use xattr::FileExt;
            for (name, value) in xattrs {
                // -X runs before mode. Linux chmod canonicalizes its native
                // access-ACL xattr; compare that resulting state so a satisfied
                // request does not rewrite the ACL and churn ctime every run.
                #[cfg(target_os = "linux")]
                let projected = if self.acl.is_none() && name == "system.posix_acl_access" {
                    unix_mode.and_then(|mode| access_acl_after_mode(value, mode))
                } else {
                    None
                };
                #[cfg(target_os = "linux")]
                let value = projected.as_deref().unwrap_or(value);
                if !bounded_xattrs::value_matches(file, name, value)? {
                    return Ok(false);
                }
            }
            for name in file.list_xattr()? {
                if !xattrs.iter().any(|(wanted, _)| wanted == &name) {
                    return Ok(false);
                }
            }
        }
        if let Some(acl) = self.acl {
            #[cfg(feature = "acl")]
            if !acl_matches_fd(file, &desired_acl_entries(file, acl)?)? {
                return Ok(false);
            }
            #[cfg(not(feature = "acl"))]
            {
                let _ = acl;
                return Err(RootedFsError::AclUnsupported(
                    "ACL preservation requires the acl feature",
                ));
            }
        }
        #[cfg(target_os = "macos")]
        return Ok(self.bsd_flags.is_none_or(|flags| flags == current.st_flags));
        #[cfg(not(target_os = "macos"))]
        Ok(true)
    }

    #[cfg(unix)]
    pub(super) fn apply(
        &self,
        file: &File,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        if let Some(xattrs) = self.xattrs {
            mirror_xattrs_fd(file, xattrs)?;
        }
        apply_fd_metadata(file.as_raw_fd(), unix_mode, modified)?;
        apply_acl_and_verify_mode(file, self.acl, unix_mode)?;
        // Immutable flags are last: they can prevent preceding required fields.
        if let Some(flags) = self.bsd_flags {
            #[cfg(target_os = "macos")]
            apply_bsd_flags_fd(file, flags)?;
            #[cfg(not(target_os = "macos"))]
            {
                let _ = flags;
                return Err(RootedFsError::UnsupportedPlatform);
            }
        }
        Ok(())
    }
}

/// Linux UAPI v2 (posix_acl_xattr.h), following __posix_acl_chmod_masq:
/// owner/other and mask (or owning group without a mask) follow mode. Named
/// permissions/IDs remain untouched. This projects comparison, not validation;
/// malformed requests still reach the kernel setter and cannot become NoOps.
#[cfg(target_os = "linux")]
fn access_acl_after_mode(value: &[u8], mode: u32) -> Option<Vec<u8>> {
    let (entries, remainder) = value.strip_prefix(&2_u32.to_le_bytes())?.as_chunks::<8>();
    if entries.is_empty() || !remainder.is_empty() {
        return None;
    }
    let tag = |entry: &[u8; 8]| u16::from_le_bytes([entry[0], entry[1]]);
    if entries.iter().any(|entry| {
        !matches!(tag(entry), 1 | 2 | 4 | 8 | 16 | 32)
            || u16::from_le_bytes([entry[2], entry[3]]) > 7
    }) {
        // In particular, never erase invalid permission bits while projecting.
        return None;
    }
    let has_mask = entries.iter().any(|entry| tag(entry) == 16);
    let mut projected = value.to_vec();
    for entry in projected[4..].as_chunks_mut::<8>().0 {
        let permissions = match tag(entry) {
            1 => (mode >> 6) & 7,
            16 => (mode >> 3) & 7,
            4 if !has_mask => (mode >> 3) & 7,
            32 => mode & 7,
            _ => continue,
        };
        entry[2..4].copy_from_slice(&(permissions as u16).to_le_bytes());
    }
    Some(projected)
}

/// Apply a validated exact set through the held inode. Required removals are
/// not best-effort: failure may leave earlier effects, but must never report
/// successful preservation while a stale attribute survives.
#[cfg(unix)]
pub(super) fn mirror_xattrs_fd(file: &File, xattrs: &[(OsString, Vec<u8>)]) -> Result<()> {
    use xattr::FileExt;
    for (name, value) in xattrs {
        // Preservation is a state contract, not a requirement to rewrite an
        // identical attribute (which needlessly changes ctime).
        if !bounded_xattrs::value_matches(file, name, value)? {
            file.set_xattr(name, value)?;
        }
    }
    for name in file.list_xattr()? {
        if !xattrs.iter().any(|(wanted, _)| wanted == &name) {
            file.remove_xattr(&name)?;
        }
    }
    Ok(())
}

/// ACL application can change mode bits. A requested mode is an independent
/// contract to verify, not permission to rewrite the requested ACL with chmod.
#[cfg(unix)]
pub(super) fn apply_acl_and_verify_mode(
    file: &File,
    acl: Option<&str>,
    unix_mode: Option<u32>,
) -> Result<()> {
    if let Some(acl) = acl {
        #[cfg(feature = "acl")]
        apply_acl_fd(file, acl)?;
        #[cfg(not(feature = "acl"))]
        {
            let _ = acl;
            return Err(RootedFsError::AclUnsupported(
                "ACL preservation requires the acl feature",
            ));
        }
    }
    if let Some(expected) = unix_mode.map(|mode| mode & 0o7777) {
        use std::os::unix::fs::PermissionsExt;
        let actual = file.metadata()?.permissions().mode() & 0o7777;
        if actual != expected {
            return Err(RootedFsError::PreservationModeConflict { expected, actual });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn basic_metadata_matches(
    current: &libc::stat,
    unix_mode: Option<u32>,
    modified: Option<Timestamp>,
) -> Result<bool> {
    if unix_mode.is_some_and(|mode| current.st_mode & 0o7777 != (mode & 0o7777) as libc::mode_t) {
        return Ok(false);
    }
    if let Some(times) = modified.map(modified_timespecs).transpose()? {
        if current.st_mtime != times[1].tv_sec || current.st_mtime_nsec != times[1].tv_nsec {
            return Ok(false);
        }
    }
    Ok(true)
}

impl RootedFs {
    /// A mode/time-only NoOp needs no data descriptor. Its authority is the
    /// original expected identity and one held no-follow parent, not a held
    /// leaf, content parity, or an inode-bound permission to apply setters.
    #[cfg(unix)]
    fn observed_basic_metadata_matches_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<bool> {
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let observe = || {
            stat_at_optional(parent.as_raw_fd(), &leaf)?
                .filter(|current| {
                    matches!(
                        (kind, current.st_mode & libc::S_IFMT),
                        (EntryKind::File, libc::S_IFREG) | (EntryKind::Symlink, libc::S_IFLNK)
                    ) && identity_from_stat(current) == Some(expected)
                })
                .ok_or_else(|| RootedFsError::DestinationChanged(relative.as_path().to_path_buf()))
        };
        let before = observe()?;
        if !basic_metadata_matches(&before, unix_mode, modified)? {
            return Ok(false);
        }
        self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
        let _permit = self.admit_validated_observation_blocking(None)?;
        if !basic_metadata_matches(&observe()?, unix_mode, modified)? {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
        if self.path_identity_blocking(relative)? != Some((kind, expected)) {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        Ok(true)
    }

    /// Compare without setters before deciding whether a shared group needs
    /// isolation. The original expected identity remains authoritative.
    pub(crate) fn observed_destination_preservation_matches_blocking(
        &self,
        relative: &RelativePath,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &MetadataPreservation<'_>,
    ) -> Result<bool> {
        #[cfg(unix)]
        {
            self.require_writable()?;
            preservation.validate()?;
            modified.map(modified_timespecs).transpose()?;
            if preservation.basic_only() {
                let mut lineage = self
                    .retirement
                    .lock()
                    .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                let expected = lineage.resolve(expected)?;
                return self.observed_basic_metadata_matches_blocking(
                    relative,
                    EntryKind::File,
                    expected,
                    unix_mode,
                    modified,
                );
            }
            self.read_observed_destination_metadata_blocking(
                relative,
                EntryKind::File,
                expected,
                |file| {
                    if !preservation.matches(file, unix_mode, modified)? {
                        return Ok(false);
                    }
                    // Matching state is an admitted no-effect operation. Compare
                    // again through the SAME original descriptor after admission.
                    let _permits = self.admit_validated_observation_blocking(None)?;
                    preservation.matches(file, unix_mode, modified)
                },
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, expected, unix_mode, modified, preservation);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    #[cfg(target_os = "linux")]
    fn open_basic_metadata_observation_blocking(&self, relative: &Path) -> Result<File> {
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let leaf = component_cstring(&leaf)?;
        // SAFETY: parent is held and leaf is one live NUL-terminated component.
        // O_PATH acquires no payload reader; O_NOFOLLOW pins the actual leaf.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful openat returned one new owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        if !file.metadata()?.is_file() {
            return Err(RootedFsError::NotRegularFile(relative.to_path_buf()));
        }
        Ok(file)
    }

    /// Validate the scanned destination and apply every requested field through
    /// that single no-follow FD. Shared regular files are refused before the
    /// first field unless the entire request is already fulfilled. This is an
    /// admitted in-place operation, not rollback or compare-and-swap: later
    /// hardlink creation and concurrent inode writers cannot be excluded by a
    /// link-count observation.
    pub(crate) fn apply_observed_preservation_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &MetadataPreservation<'_>,
    ) -> Result<EntryIdentity> {
        #[cfg(unix)]
        {
            self.require_writable()?;
            preservation.validate()?;
            // Validate even requests that turn out to have no effects.
            modified.map(modified_timespecs).transpose()?;
            // Serialize validation and effects with own old-inode retirements.
            // Translation cannot adopt a fresh stat or an unrelated ctime edit.
            let mut lineage = self
                .retirement
                .lock()
                .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
            let expected = lineage.resolve(expected)?;
            if kind == EntryKind::Symlink {
                if preservation.xattrs.is_some() {
                    return Err(RootedFsError::UnsupportedSymlinkXattrs);
                }
                if preservation.acl.is_some() {
                    return Err(RootedFsError::UnsupportedSymlinkAcls);
                }
                if preservation.bsd_flags.is_some() {
                    return Err(RootedFsError::UnsupportedSymlinkBsdFlags);
                }
                if unix_mode.is_some() {
                    return Err(RootedFsError::UnsupportedSymlinkMode);
                }
                if self.observed_basic_metadata_matches_blocking(
                    relative, kind, expected, None, modified,
                )? {
                    return Ok(expected);
                }
                let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
                ensure_symlink_at(parent.as_raw_fd(), &leaf, relative.as_path())?;
                if stat_at_optional(parent.as_raw_fd(), &leaf)?
                    .as_ref()
                    .and_then(identity_from_stat)
                    != Some(expected)
                {
                    return Err(RootedFsError::DestinationChanged(
                        relative.as_path().to_path_buf(),
                    ));
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let held = modified
                    .map(|_| open_symlink_at(parent.as_raw_fd(), &leaf))
                    .transpose()?;
                let current = if let Some(modified) = modified {
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    let file = held.as_ref().ok_or_else(|| {
                        RootedFsError::DestinationChanged(relative.as_path().to_path_buf())
                    })?;
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    if identity_from_stat(&stat_fd(file.as_raw_fd())?) != Some(expected) {
                        return Err(RootedFsError::DestinationChanged(
                            relative.as_path().to_path_buf(),
                        ));
                    }
                    self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
                    let _permit = self.admit_mutation_blocking(SourceEffect {
                        kind: SourceEffectKind::SymlinkMetadata,
                        parent: parent.as_raw_fd(),
                        name: &leaf,
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        object: Some(file.as_raw_fd()),
                        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                        object: None,
                        path: relative.as_path(),
                    })?;
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        // Census/admission can outlive the observed name or
                        // its parent. Neither is a lease on SOURCE independence.
                        if self.local_source_effects.is_some() {
                            self.verify_root_path_blocking()?;
                        }
                        self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
                        if identity_from_stat(&stat_fd(file.as_raw_fd())?) != Some(expected)
                            || stat_at_optional(parent.as_raw_fd(), &leaf)?
                                .as_ref()
                                .and_then(identity_from_stat)
                                != Some(expected)
                        {
                            return Err(RootedFsError::DestinationChanged(
                                relative.as_path().to_path_buf(),
                            ));
                        }
                        if self.verify_destination_address
                            && stat_fd(file.as_raw_fd())?.st_nlink != 1
                        {
                            return Err(RootedFsError::SourceEffectUnqualified(
                                relative.as_path().to_path_buf(),
                            ));
                        }
                        apply_fd_metadata(file.as_raw_fd(), None, Some(modified))?;
                        identity_from_stat(&stat_fd(file.as_raw_fd())?).ok_or_else(|| {
                            RootedFsError::DestinationChanged(relative.as_path().to_path_buf())
                        })?
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    {
                        // Other Unix backends retain their no-follow, name-based
                        // operation; this is not qualified LOCAL SOURCE admission.
                        set_symlink_mtime_at(parent.as_raw_fd(), &leaf, modified)?;
                        stat_at_optional(parent.as_raw_fd(), &leaf)?
                            .as_ref()
                            .and_then(identity_from_stat)
                            .ok_or_else(|| {
                                RootedFsError::DestinationChanged(relative.as_path().to_path_buf())
                            })?
                    }
                } else {
                    expected
                };
                self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
                if self.path_identity_blocking(relative)? != Some((kind, current)) {
                    return Err(RootedFsError::DestinationChanged(
                        relative.as_path().to_path_buf(),
                    ));
                }
                return Ok(current);
            }
            if kind == EntryKind::File
                && preservation.basic_only()
                && self.observed_basic_metadata_matches_blocking(
                    relative, kind, expected, unix_mode, modified,
                )?
            {
                return Ok(expected);
            }
            let file = match self.open_xattr_entry_blocking(relative.as_path(), kind) {
                #[cfg(target_os = "linux")]
                Err(RootedFsError::Io(error))
                    if error.kind() == std::io::ErrorKind::PermissionDenied
                        && kind == EntryKind::File
                        && preservation.basic_only() =>
                {
                    // An owner's basic setters need metadata authority, not
                    // OLD payload read permission. Keep the same expected OLD
                    // identity and all admission/binding checks below.
                    self.open_basic_metadata_observation_blocking(relative.as_path())?
                }
                result => result?,
            };
            if identity_from_stat(&stat_fd(file.as_raw_fd())?) != Some(expected) {
                return Err(RootedFsError::DestinationChanged(
                    relative.as_path().to_path_buf(),
                ));
            }
            // Guard the entire request before any write. Advisory ACL read
            // denial means effects are unknown, not that exclusive SET is denied.
            let effect_free = preservation.matches(&file, unix_mode, modified)?;
            if !effect_free {
                require_exclusive_file_metadata(&file, relative.as_path())?;
            }
            self.verify_metadata_binding_blocking(relative.as_path(), &file, kind)?;
            // Keep the session closure guard even for effect-free completion.
            let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
            let _permit = self.admit_mutation_blocking(SourceEffect {
                kind: SourceEffectKind::InodeMetadata,
                parent: parent.as_raw_fd(),
                name: &leaf,
                object: Some(file.as_raw_fd()),
                path: relative.as_path(),
            })?;
            if effect_free {
                if identity_from_stat(&stat_fd(file.as_raw_fd())?) != Some(expected)
                    || !preservation.matches(&file, unix_mode, modified)?
                {
                    return Err(RootedFsError::DestinationChanged(
                        relative.as_path().to_path_buf(),
                    ));
                }
            } else {
                if self.local_source_effects.is_some() {
                    // SOURCE census can block after the earlier observations.
                    // It cannot advance OLD identity or preserve exclusivity.
                    if identity_from_stat(&stat_fd(file.as_raw_fd())?) != Some(expected) {
                        return Err(RootedFsError::DestinationChanged(
                            relative.as_path().to_path_buf(),
                        ));
                    }
                    self.verify_metadata_binding_blocking(relative.as_path(), &file, kind)?;
                    require_exclusive_file_metadata(&file, relative.as_path())?;
                }
                preservation.apply(&file, unix_mode, modified)?;
            }
            let current = identity_from_stat(&stat_fd(file.as_raw_fd())?).ok_or_else(|| {
                RootedFsError::DestinationChanged(relative.as_path().to_path_buf())
            })?;
            self.verify_metadata_binding_blocking(relative.as_path(), &file, kind)?;
            if (effect_free && current != expected)
                || self.path_identity_blocking(relative)? != Some((kind, current))
            {
                return Err(RootedFsError::DestinationChanged(
                    relative.as_path().to_path_buf(),
                ));
            }
            Ok(current)
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, kind, expected, unix_mode, modified, preservation);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}
