//! Directory-entry exclusion, not inode inequality or raw-path inequality.
use super::*;
use native_object::{effect_key, NativeObjectKey};

#[derive(Clone, Copy)]
pub(in crate::rooted_fs) struct NamespaceEffect<'a> {
    pub(in crate::rooted_fs) parent: NativeObjectKey,
    pub(in crate::rooted_fs) name: &'a OsStr,
}

impl NamespaceEffect<'_> {
    pub(in crate::rooted_fs) fn excludes_name(
        self,
        directory: RawFd,
        parent: NativeObjectKey,
        source: &OsStr,
    ) -> Result<bool> {
        if parent != self.parent {
            // A different mounted view is not a different physical parent.
            return Ok(!parent.may_alias(self.parent));
        }
        if source == self.name {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        {
            // Native casefold is per directory. Byte-exact qualification permits
            // arbitrary Unix names without a userspace Unicode approximation.
            // SAFETY: this synchronous call borrows the caller's held parent.
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(directory) };
            if crate::fs_util::namespace::directory_semantics(fd)?.is_byte_exact() {
                return Ok(true);
            }
        }
        let Some(source_before) = stat_at_optional(directory, source)? else {
            return Ok(false);
        };
        let source_object = effect_key(directory, Some(source))?;
        if source_object.is_none_or(|object| object.0[..24] != parent.0[..24]) {
            return Ok(false);
        }
        let destination_before = stat_at_optional(directory, self.name)?;
        let distinct = match destination_before {
            // A native lookup cannot find an existing SOURCE entry and report
            // its spelling alias absent in the same containing directory.
            None => true,
            Some(_) => {
                let destination_object = effect_key(directory, Some(self.name))?;
                if destination_object.is_none_or(|object| object.0[..24] != parent.0[..24]) {
                    return Ok(false);
                }
                if source_object != destination_object {
                    true
                } else {
                    distinct_links(directory, source, self.name)?
                }
            }
        };
        // These are observational brackets, not namespace CAS. Native OLD
        // retirement owns the run's retirement lock through this admission;
        // its own link bookkeeping cannot change a queried APFS sibling ID.
        Ok(distinct
            && stat_at_optional(directory, source)?
                .as_ref()
                .is_some_and(|after| staging::same_observation(&source_before, after))
            && match (destination_before, stat_at_optional(directory, self.name)?) {
                (None, None) => true,
                (Some(before), Some(after)) => staging::same_observation(&before, &after),
                _ => false,
            })
    }
}

#[cfg(target_os = "macos")]
fn distinct_links(directory: RawFd, source: &OsStr, destination: &OsStr) -> Result<bool> {
    fn link_id(directory: RawFd, name: &OsStr) -> Result<Option<u64>> {
        let name = component_cstring(name)?;
        let mut attrs = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: libc::ATTR_CMNEXT_LINKID,
        };
        // Length, returned attribute set, then one 64-bit link ID; native
        // attribute fields have four-byte alignment, including the u64.
        let mut bytes = [0u32; 8];
        // SAFETY: parent and component remain live; attrs and aligned bounded
        // output have their declared sizes. The named link is never followed.
        if unsafe {
            libc::getattrlistat(
                directory,
                name.as_ptr(),
                (&mut attrs as *mut libc::attrlist).cast(),
                bytes.as_mut_ptr().cast(),
                std::mem::size_of_val(&bytes),
                libc::c_ulong::from(libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        if bytes[..6]
            != [
                32,
                libc::ATTR_CMN_RETURNED_ATTRS,
                0,
                0,
                0,
                libc::ATTR_CMNEXT_LINKID,
            ]
        {
            return Ok(None);
        }
        let mut value = [0u8; 8];
        value[..4].copy_from_slice(&bytes[6].to_ne_bytes());
        value[4..].copy_from_slice(&bytes[7].to_ne_bytes());
        Ok(Some(u64::from_ne_bytes(value)).filter(|value| *value != 0))
    }
    // APFS FILEID identifies the inode; LINKID distinguishes its hardlinks and
    // resolves native case/normalization aliases. Query afresh: the remaining
    // link's sibling ID can change when another hardlink is created/retired.
    Ok(
        matches!((link_id(directory, source)?, link_id(directory, destination)?),
        (Some(source), Some(destination)) if source != destination),
    )
}

#[cfg(target_os = "linux")]
fn distinct_links(_directory: RawFd, source: &OsStr, destination: &OsStr) -> Result<bool> {
    // Recognized native Linux backends compare ASCII either bytewise or with
    // ASCII case folding. No Unicode-table/version inference certifies aliases.
    // Ambiguous same-inode names on folding/unknown parents remain unsupported.
    Ok(source.as_bytes().is_ascii()
        && destination.as_bytes().is_ascii()
        && !source
            .as_bytes()
            .eq_ignore_ascii_case(destination.as_bytes()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn distinct_links(_directory: RawFd, _source: &OsStr, _destination: &OsStr) -> Result<bool> {
    Ok(false)
}
