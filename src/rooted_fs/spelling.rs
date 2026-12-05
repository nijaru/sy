//! APFS spelling-only renames: no directory census and no intermediate name.
use super::staging::{same_observation, same_preserved_state};
use super::{
    component_cstring, identity_from_stat, rename_noreplace_at, stat_at_optional, stat_fd, Result,
    RootedFsError,
};
use crate::engine::domain::EntryIdentity;
use std::ffi::{CStr, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

/// Both names must resolve to the initially scanned single-link file and
/// APFS must report OLD, not the spelling passed to the lookup syscall.
pub(super) fn prove_native_spelling(
    parent: BorrowedFd<'_>,
    observed: &OsStr,
    desired: &OsStr,
    expected: EntryIdentity,
) -> Result<()> {
    Spelling::open(parent, observed, desired, expected).map(drop)
}

pub(super) fn respell_native<P>(
    parent: BorrowedFd<'_>,
    observed: &OsStr,
    desired: &OsStr,
    expected: EntryIdentity,
    admit: impl FnOnce() -> Result<P>,
) -> Result<()> {
    let spelling = Spelling::open(parent, observed, desired, expected)?;
    let _permit = admit()?;
    let fd = parent.as_raw_fd();
    if !rename_noreplace_at(fd, observed, fd, desired)? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "APFS no-replace rename unavailable",
        )
        .into());
    }
    if let Err(error) = spelling.verify(desired.as_bytes(), false) {
        return Err(RootedFsError::NamespaceMutationUncertain {
            operation: "APFS respelling",
            path: desired.into(),
            source: io::Error::other(error),
        });
    }
    Ok(())
}

struct Spelling<'a> {
    parent: BorrowedFd<'a>,
    observed: &'a OsStr,
    desired: &'a OsStr,
    file: OwnedFd,
    before: libc::stat,
}

impl<'a> Spelling<'a> {
    fn open(
        parent: BorrowedFd<'a>,
        observed: &'a OsStr,
        desired: &'a OsStr,
        expected: EntryIdentity,
    ) -> Result<Self> {
        if observed == desired {
            return Err(RootedFsError::InvalidRelativePath);
        }
        for name in [observed, desired] {
            if matches!(name.as_bytes(), b"" | b"." | b"..") || name.as_bytes().contains(&b'/') {
                return Err(RootedFsError::InvalidRelativePath);
            }
            if name.as_bytes().contains(&0) {
                return Err(RootedFsError::PathContainsNul);
            }
        }
        let fd = parent.as_raw_fd();
        let component = component_cstring(observed)?;
        // SAFETY: we hold parent, and component is a validated C string.
        // O_EVTONLY pins the inode without opening file data or following links.
        let file = unsafe {
            libc::openat(
                fd,
                component.as_ptr(),
                libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if file < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: openat returned a new file descriptor owned by this call.
        let file = unsafe { OwnedFd::from_raw_fd(file) };
        let before = stat_fd(file.as_raw_fd())?;
        if before.st_mode & libc::S_IFMT != libc::S_IFREG
            || before.st_nlink != 1
            || before.st_dev != stat_fd(fd)?.st_dev
            || identity_from_stat(&before) != Some(expected)
        {
            return Err(RootedFsError::DestinationChanged(observed.into()));
        }
        let proof = Self {
            parent,
            observed,
            desired,
            file,
            before,
        };
        proof.verify(observed.as_bytes(), true)?;
        Ok(proof)
    }

    fn verify(&self, literal: &[u8], before_rename: bool) -> Result<()> {
        let parent = self.parent.as_raw_fd();
        let fd = self.file.as_raw_fd();
        let held = stat_fd(fd)?;
        let changed = || RootedFsError::DestinationChanged(self.observed.into());
        if held.st_nlink != 1
            || !(if before_rename {
                same_observation
            } else {
                same_preserved_state
            })(&self.before, &held)
        {
            return Err(changed());
        }
        for name in [self.observed, self.desired] {
            let named = stat_at_optional(parent, name)?.ok_or_else(changed)?;
            if !same_observation(&held, &named) {
                return Err(changed());
            }
        }
        let mut reply = [0_u8; 1024];
        let name = component_cstring(self.desired)?;
        if physical_name(self.parent, &name, &mut reply)? != literal {
            return Err(changed());
        }
        // Bracket the literal-name read with fresh named/held observations.
        for name in [self.observed, self.desired] {
            let named = stat_at_optional(parent, name)?.ok_or_else(changed)?;
            if !same_observation(&held, &named) {
                return Err(changed());
            }
        }
        if !same_observation(&held, &stat_fd(fd)?) {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) fn native_spelling(parent: BorrowedFd<'_>, name: &OsStr) -> Result<std::ffi::OsString> {
    let mut reply = [0_u8; 1024];
    let component = component_cstring(name)?;
    let literal = physical_name(parent, &component, &mut reply)?;
    if matches!(literal, b"." | b"..") || literal.contains(&b'/') {
        return Err(RootedFsError::InvalidRelativePath);
    }
    Ok(OsStr::from_bytes(literal).to_owned())
}

fn physical_name<'a>(
    parent: BorrowedFd<'_>,
    component: &CStr,
    reply: &'a mut [u8; 1024],
) -> io::Result<&'a [u8]> {
    let mut attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // SAFETY: parent is borrowed for the call; component is a live NUL-terminated
    // name. Both output records are writable and reply is sized for the documented
    // maximum UTF-8 name and fixed headers. Parse bytes to avoid unaligned loads.
    let rc = unsafe {
        libc::getattrlistat(
            parent.as_raw_fd(),
            component.as_ptr(),
            (&mut attributes as *mut libc::attrlist).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            libc::FSOPT_NOFOLLOW.into(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    parse_name(reply)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid APFS name attribute"))
}

fn parse_name(reply: &[u8]) -> Option<&[u8]> {
    let extent = u32::from_ne_bytes(reply.get(..4)?.try_into().ok()?) as usize;
    let offset = usize::try_from(i32::from_ne_bytes(reply.get(4..8)?.try_into().ok()?)).ok()?;
    let len = u32::from_ne_bytes(reply.get(8..12)?.try_into().ok()?) as usize;
    // The offset is relative to the beginning of attrreference, not the buffer.
    let start = 4_usize.checked_add(offset)?;
    if start < 12 || !start.is_multiple_of(4) {
        return None;
    }
    let name = CStr::from_bytes_with_nul(reply.get(..extent)?.get(start..start.checked_add(len)?)?)
        .ok()?
        .to_bytes();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::fd::AsFd;

    #[test]
    fn name_record_has_checked_relative_offset_and_extent() {
        let mut reply = [0; 20];
        reply[..4].copy_from_slice(&20_u32.to_ne_bytes());
        reply[4..8].copy_from_slice(&8_i32.to_ne_bytes());
        reply[8..12].copy_from_slice(&5_u32.to_ne_bytes());
        reply[12..17].copy_from_slice(b"FILE\0");
        assert_eq!(parse_name(&reply), Some(b"FILE".as_slice()));
        assert!(parse_name(&reply[..16]).is_none());
        reply[4..8].copy_from_slice(&(-1_i32).to_ne_bytes());
        assert!(parse_name(&reply).is_none());
    }

    #[test]
    fn native_spelling_refuses_distinct_slots_and_hardlinks() {
        let temp = tempfile::tempdir().unwrap();
        let parent = File::open(temp.path()).unwrap();
        let old = OsStr::new("FILE");
        let new = OsStr::new("unrelated");
        fs::write(temp.path().join(old), b"a").unwrap();
        fs::write(temp.path().join(new), b"b").unwrap();
        let observed = || {
            identity_from_stat(&stat_at_optional(parent.as_raw_fd(), old).unwrap().unwrap())
                .unwrap()
        };
        assert!(prove_native_spelling(parent.as_fd(), old, new, observed()).is_err());
        fs::remove_file(temp.path().join(new)).unwrap();
        fs::hard_link(temp.path().join(old), temp.path().join(new)).unwrap();
        assert!(
            prove_native_spelling(parent.as_fd(), old, OsStr::new("file"), observed()).is_err()
        );
        assert_eq!(fs::read(temp.path().join(old)).unwrap(), b"a");
    }
}
