//! Native name rules from a held directory, never a descendant-wide profile.
use crate::engine::namespace::{Folding, NamespaceSemantics};
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd};

/// Only qualified ordinary-mkdir inheritance permits a precise prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryNamespace {
    pub semantics: NamespaceSemantics,
    pub filesystem: [u64; 3],
    pub inherits: bool,
}

impl DirectoryNamespace {
    /// True when this filesystem's directory name rules are volume-wide and
    /// cannot be toggled per-directory while `(st_dev, st_ino)` is unchanged.
    pub(crate) const fn has_static_directory_profile(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            // macOS qualify_directory inspects volume-level statfs and
            // ATTR_VOL_CAPABILITIES only; there is no per-directory flag.
            true
        }
        #[cfg(target_os = "linux")]
        {
            // Btrfs, tmpfs/ext4/F2FS: ext4 (0xEF53), F2FS (0xF2F5_2010), and
            // tmpfs (0x0102_1994) support per-directory FS_IOC_SETFLAGS casefold.
            // Btrfs and these fixed-rule filesystems do not.
            matches!(
                self.filesystem[0],
                0x9123_683E | 0x8584_58f6 | 0xE0F5_E1E2 | 0x3434 | 0x7371_7368
            )
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DirectoryUse {
    Observe,
    Destination,
}

#[cfg(unix)]
pub(crate) fn directory_semantics(fd: BorrowedFd<'_>) -> std::io::Result<NamespaceSemantics> {
    Ok(qualify_directory(fd, DirectoryUse::Observe)?.semantics)
}

#[cfg(target_os = "linux")]
pub(crate) fn qualify_directory(
    fd: BorrowedFd<'_>,
    _usage: DirectoryUse,
) -> std::io::Result<DirectoryNamespace> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: live FD and writable native output buffer.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: reserved fields were zeroed; fstatfs initialized the result fields.
    let stat = unsafe { stat.assume_init() };
    let mut fsid = [0u8; 8];
    // SAFETY: fsid is an initialized native fixed-size value; copy only its bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&stat.f_fsid as *const libc::fsid_t).cast::<u8>(),
            fsid.as_mut_ptr(),
            8,
        )
    };
    let (semantics, inherits) = match stat.f_type {
        // ext4, F2FS and tmpfs have per-directory casefold flags inherited by mkdir.
        0xEF53 | 0xF2F5_2010 | 0x0102_1994 => match linux_casefolded(fd)? {
            Some(false) => (NamespaceSemantics::BYTE_EXACT, true),
            Some(true) => (NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED, true),
            None => (NamespaceSemantics::UNSPECIFIED, false),
        },
        // Native Btrfs dir-item comparison is bytewise. These other ordinary
        // directory formats also have no per-directory folding switch.
        0x9123_683E | 0x8584_58f6 | 0xE0F5_E1E2 | 0x3434 | 0x7371_7368 => {
            (NamespaceSemantics::BYTE_EXACT, true)
        }
        0x4D44 | 0x2011_BAB0 => (
            NamespaceSemantics {
                case: Folding::Folded,
                normalization: Folding::Unspecified,
            },
            true,
        ),
        // XFS ascii-ci geometry is not queried here. Magic is not proof.
        _ => (NamespaceSemantics::UNSPECIFIED, false),
    };
    Ok(DirectoryNamespace {
        semantics,
        // GNU and musl disagree on f_type signedness; retain the same bits.
        filesystem: [i128::from(stat.f_type) as u64, u64::from_ne_bytes(fsid), 0],
        inherits,
    })
}

#[cfg(target_os = "linux")]
fn linux_casefolded(fd: BorrowedFd<'_>) -> std::io::Result<Option<bool>> {
    // O_PATH supports namespace observation but cannot issue this ioctl. Do
    // not reopen it for data access or mistake unknown folding for byte-exact
    // names. Distinguish this mode from a genuinely bad descriptor first.
    // SAFETY: F_GETFL reads flags from the held FD without pointer arguments.
    let mode = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if mode < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if mode & libc::O_PATH != 0 {
        return Ok(None);
    }
    let mut flags: libc::c_uint = 0;
    // SAFETY: live FD and the unsigned-int output used by FS_IOC_GETFLAGS.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } == 0 {
        return Ok(Some(flags & 0x4000_0000 != 0));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS) => Ok(None),
        _ => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn directory_statfs(fd: BorrowedFd<'_>) -> std::io::Result<libc::statfs> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: live FD and writable native output buffer.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: reserved fields were zeroed; fstatfs initialized the result fields.
    Ok(unsafe { stat.assume_init() })
}

#[cfg(target_os = "macos")]
fn check_staging_filesystem(
    stat: &libc::statfs,
    capabilities: Option<&libc::vol_capabilities_attr_t>,
) -> std::io::Result<()> {
    let name = stat.f_fstypename.map(|byte| byte as u8);
    let name = &name[..name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len())];
    let no_permissions = libc::VOL_CAP_FMT_NO_PERMISSIONS;
    let reason = match capabilities.filter(|caps| caps.valid[0] & no_permissions != 0) {
        Some(caps) if caps.capabilities[0] & no_permissions != 0 => {
            "the volume does not support setting file permissions"
        }
        // Retain the safe refusal for older FAT drivers that do not advertise
        // this bit. Mode 0700 can be synthetic on these filesystems.
        None if matches!(name, b"exfat" | b"msdos") => "the driver may synthesize file permissions",
        _ => return Ok(()),
    };
    let filesystem = String::from_utf8_lossy(name);
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("{filesystem} destinations on macOS do not support safe private staging: {reason}"),
    ))
}

#[cfg(target_os = "macos")]
pub(crate) fn require_staging_filesystem(fd: BorrowedFd<'_>) -> std::io::Result<()> {
    check_staging_filesystem(&directory_statfs(fd)?, directory_capabilities(fd)?.as_ref())
}

#[cfg(target_os = "macos")]
fn directory_capabilities(
    fd: BorrowedFd<'_>,
) -> std::io::Result<Option<libc::vol_capabilities_attr_t>> {
    #[repr(C)]
    struct Buffer {
        length: u32,
        capabilities: libc::vol_capabilities_attr_t,
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_CAPABILITIES,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buffer = Buffer {
        length: 0,
        capabilities: libc::vol_capabilities_attr_t {
            capabilities: [0; 4],
            valid: [0; 4],
        },
    };
    // SAFETY: fixed native attribute request and bounded correctly laid-out buffer.
    let status = unsafe {
        libc::fgetattrlist(
            fd.as_raw_fd(),
            (&mut attrs as *mut libc::attrlist).cast(),
            (&mut buffer as *mut Buffer).cast(),
            std::mem::size_of::<Buffer>(),
            0,
        )
    };
    if status != 0 {
        let error = std::io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS)) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    if buffer.length as usize != std::mem::size_of::<Buffer>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid native volume-capabilities response",
        ));
    }
    Ok(Some(buffer.capabilities))
}

#[cfg(target_os = "macos")]
pub(crate) fn qualify_directory(
    fd: BorrowedFd<'_>,
    usage: DirectoryUse,
) -> std::io::Result<DirectoryNamespace> {
    let stat = directory_statfs(fd)?;
    let capabilities = directory_capabilities(fd)?;
    if matches!(usage, DirectoryUse::Destination) {
        check_staging_filesystem(&stat, capabilities.as_ref())?;
    }
    let case_sensitive = libc::VOL_CAP_FMT_CASE_SENSITIVE;
    let case = match capabilities.filter(|caps| caps.valid[0] & case_sensitive != 0) {
        Some(caps) if caps.capabilities[0] & case_sensitive != 0 => Folding::Exact,
        Some(_) => Folding::Folded,
        None => Folding::Unspecified,
    };
    let hfs = stat
        .f_fstypename
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .eq(b"hfs".iter().copied())
        || stat
            .f_fstypename
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| b as u8)
            .eq(b"hfsx".iter().copied());
    let mut fsid = [0u8; 8];
    // SAFETY: initialized fixed-size native fsid, copied as bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&stat.f_fsid as *const libc::fsid_t).cast::<u8>(),
            fsid.as_mut_ptr(),
            8,
        )
    };
    Ok(DirectoryNamespace {
        semantics: NamespaceSemantics {
            case,
            normalization: if hfs {
                Folding::Folded
            } else {
                Folding::Unspecified
            },
        },
        filesystem: [
            stat.f_type as u64,
            u64::from_ne_bytes(fsid),
            stat.f_fssubtype as u64,
        ],
        // APFS logical parent does not establish a new child's physical volume
        // or its independent normalization features. Predict conservatively.
        inherits: hfs,
    })
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub(crate) fn qualify_directory(
    _fd: BorrowedFd<'_>,
    _usage: DirectoryUse,
) -> std::io::Result<DirectoryNamespace> {
    Ok(DirectoryNamespace {
        semantics: NamespaceSemantics::UNSPECIFIED,
        filesystem: [0; 3],
        inherits: false,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    #[test]
    fn opath_casefold_query_is_unknown_not_a_bad_descriptor() {
        use std::os::unix::fs::OpenOptionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(fixture.path())
            .unwrap();
        assert_eq!(linux_casefolded(fd.as_fd()).unwrap(), None);
    }

    #[test]
    fn unsupported_flags_do_not_certify_exact_names() {
        let file = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(linux_casefolded(file.as_fd()).unwrap(), None);
    }
}
