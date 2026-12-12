//! Descriptor-relative Unix syscall wrappers and native metadata setters.
use super::{Result, RootedFsError};
use crate::engine::domain::{EntryKind, Timestamp};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[cfg(unix)]
pub(super) fn component_cstring(component: &OsStr) -> Result<CString> {
    CString::new(component.as_bytes()).map_err(|_| RootedFsError::PathContainsNul)
}

fn with_cstr<T>(bytes: &[u8], f: impl FnOnce(&CStr) -> io::Result<T>) -> io::Result<T> {
    const STACK_BYTES: usize = 256;
    if bytes.len() >= STACK_BYTES {
        return f(&CString::new(bytes)?);
    }
    let mut buf = [0; STACK_BYTES];
    buf[..bytes.len()].copy_from_slice(bytes);
    let name = CStr::from_bytes_with_nul(&buf[..=bytes.len()]).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "data provided contains a nul byte",
        )
    })?;
    f(name)
}

pub(super) fn with_component<T>(
    component: &OsStr,
    f: impl FnOnce(&CStr) -> Result<T>,
) -> Result<T> {
    // Keep the rooted path error for invalid names and propagate syscall errors.
    with_cstr(component.as_bytes(), |name| Ok(f(name)))
        .map_err(|_| RootedFsError::PathContainsNul)?
}

#[cfg(unix)]
pub(super) fn open_dir_at(parent: RawFd, component: &OsStr) -> Result<OwnedFd> {
    open_dir_at_with_access(parent, component, libc::O_RDONLY)
}

#[cfg(target_os = "linux")]
pub(super) fn open_directory_binding_at(parent: RawFd, component: &OsStr) -> Result<OwnedFd> {
    open_dir_at_with_access(parent, component, libc::O_PATH)
}

#[cfg(unix)]
fn open_dir_at_with_access(
    parent: RawFd,
    component: &OsStr,
    access: libc::c_int,
) -> Result<OwnedFd> {
    with_component(component, |component| {
        let fd = unsafe {
            // SAFETY: `parent` remains open for this call and `component` is a live
            // NUL-terminated single component. O_DIRECTORY|O_NOFOLLOW prevents a
            // raced symlink from redirecting traversal, also with O_PATH.
            libc::openat(
                parent,
                component.as_ptr(),
                access | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe {
            // SAFETY: successful `openat` returned a fresh owned descriptor.
            OwnedFd::from_raw_fd(fd)
        })
    })
}

#[cfg(unix)]
pub(super) fn stat_at_optional(parent: RawFd, component: &OsStr) -> Result<Option<libc::stat>> {
    with_component(component, |component| {
        // Native stat calls need not write reserved integer fields.
        let mut metadata = MaybeUninit::<libc::stat>::zeroed();
        let result = unsafe {
            // SAFETY: `parent` is held, `component` is a live single component,
            // and AT_SYMLINK_NOFOLLOW inspects the entry without following it.
            libc::fstatat(
                parent,
                component.as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(error.into());
        }
        Ok(Some(unsafe {
            // SAFETY: reserved fields were zeroed; fstatat initialized the result fields.
            metadata.assume_init()
        }))
    })
}

#[cfg(unix)]
pub(super) fn stat_at_no_follow(parent: RawFd, component: &OsStr) -> Result<libc::stat> {
    stat_at(parent, component, libc::AT_SYMLINK_NOFOLLOW)
}

#[cfg(unix)]
fn stat_at(parent: RawFd, component: &OsStr, flags: libc::c_int) -> Result<libc::stat> {
    with_component(component, |component| {
        let mut metadata = MaybeUninit::<libc::stat>::zeroed();
        let result = unsafe {
            // SAFETY: `parent` is held, `component` is a live single component,
            // and metadata is writable for one stat structure. Callers select
            // no-follow inspection or read-only local alias observation explicitly.
            libc::fstatat(parent, component.as_ptr(), metadata.as_mut_ptr(), flags)
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe {
            // SAFETY: reserved fields were zeroed; fstatat initialized the result fields.
            metadata.assume_init()
        })
    })
}

#[cfg(unix)]
pub(super) fn stat_fd(fd: RawFd) -> Result<libc::stat> {
    let mut metadata = MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe {
        // SAFETY: `fd` is live and `metadata` is writable stat storage.
        libc::fstat(fd, metadata.as_mut_ptr())
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe {
        // SAFETY: reserved fields were zeroed; fstat initialized the result fields.
        metadata.assume_init()
    })
}

#[cfg(unix)]
pub(super) fn open_file_at(parent: RawFd, component: &OsStr) -> Result<File> {
    with_component(component, |component| {
        let fd = unsafe {
            // SAFETY: parent/name remain live; no-follow prevents leaf escapes.
            // Nonblocking open prevents a raced FIFO from pinning this worker.
            // Regular files ignore O_NONBLOCK; callers validate descriptor type.
            libc::openat(
                parent,
                component.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let owned = unsafe {
            // SAFETY: successful openat returned a fresh owned descriptor.
            OwnedFd::from_raw_fd(fd)
        };
        Ok(File::from(owned))
    })
}

#[cfg(target_os = "linux")]
pub(super) fn open_unnamed_stage(directory: &OwnedFd) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    // SAFETY: directory is held and "." is a terminated path. O_TMPFILE
    // creates a new inode; O_EXCL here would prohibit linking it later.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDWR | libc::O_TMPFILE | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
pub(super) fn link_unnamed_stage(file: &File, parent: &OwnedFd, leaf: &OsStr) -> Result<()> {
    use std::os::fd::AsRawFd;
    with_component(leaf, |name| {
        // SAFETY: both descriptors and C strings live through linkat.
        // AT_EMPTY_PATH selects the held inode, never a procfs pathname.
        let rc = unsafe {
            libc::linkat(
                file.as_raw_fd(),
                c"".as_ptr(),
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::AT_EMPTY_PATH,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    })
}

#[cfg(unix)]
pub(super) fn create_staging_file_at(parent: RawFd, component: &OsStr) -> Result<File> {
    with_component(component, |component| {
        let fd = unsafe {
            // SAFETY: `parent` remains open for this call and `component` is a live
            // NUL-terminated single component. O_EXCL prevents reuse of an attacker-
            // supplied leaf, while O_NOFOLLOW is defense in depth for that invariant.
            libc::openat(
                parent,
                component.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let owned = unsafe {
            // SAFETY: successful `openat` returned a fresh owned descriptor.
            OwnedFd::from_raw_fd(fd)
        };
        Ok(File::from(owned))
    })
}

#[cfg(unix)]
pub(super) fn apply_fd_metadata(
    fd: RawFd,
    unix_mode: Option<u32>,
    modified: Option<Timestamp>,
    assume_exclusive: bool,
) -> Result<()> {
    if unix_mode.is_none() && modified.is_none() {
        return Ok(());
    }
    let times = modified.map(modified_timespecs).transpose()?;
    let current = stat_fd(fd)?;
    #[cfg(target_os = "linux")]
    let path_only = {
        // SAFETY: F_GETFL reads flags from the held FD without pointer arguments.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        flags & libc::O_PATH != 0
    };
    if let Some(mode) =
        unix_mode.filter(|mode| current.st_mode & 0o7777 != (mode & 0o7777) as libc::mode_t)
    {
        // Retain only permission/special bits, independently of stat type bits.
        let mode = (mode & 0o7777) as libc::mode_t;
        #[cfg(target_os = "linux")]
        let result = if path_only {
            // SAFETY: fd pins the observed leaf; EMPTY_PATH never reopens its
            // mutable name. Linux 6.6+ fchmodat2 accepts an O_PATH descriptor.
            unsafe {
                libc::syscall(
                    linux_raw_sys::general::__NR_fchmodat2 as libc::c_long,
                    fd,
                    c"".as_ptr(),
                    mode,
                    libc::AT_EMPTY_PATH,
                )
            }
        } else {
            // SAFETY: fd is a held ordinary descriptor; mode contains only bits
            // accepted by fchmod. Keep this path for older-kernel compatibility.
            libc::c_long::from(unsafe { libc::fchmod(fd, mode) })
        };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: fd is live and mode contains only permission/special bits.
        let result = unsafe { libc::fchmod(fd, mode) };
        if result < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    if let Some(times) = times.filter(|times| {
        current.st_mtime != times[1].tv_sec || current.st_mtime_nsec != times[1].tv_nsec
    }) {
        #[cfg(target_os = "linux")]
        let result = unsafe {
            // SAFETY: fd is held and times owns two initialized timespecs.
            // O_PATH metadata and symlink FDs need utimensat EMPTY_PATH,
            // not futimens or a mutable name. Neither call follows a link;
            // UTIME_OMIT preserves the existing access time.
            if path_only {
                libc::utimensat(
                    fd,
                    c"".as_ptr(),
                    times.as_ptr(),
                    libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                )
            } else {
                libc::futimens(fd, times.as_ptr())
            }
        };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: fd is held and times owns two initialized timespecs.
        let result = unsafe { libc::futimens(fd, times.as_ptr()) };
        if result < 0 {
            let error = io::Error::last_os_error();
            return Err(explicit_mtime_error(error, || {
                assume_exclusive
                    && super::RootedFs::mount_for_fd(fd)
                        .is_ok_and(|mount| !mount.enforces_private_permissions)
            })
            .into());
        }
    }
    Ok(())
}

fn explicit_mtime_error(
    error: io::Error,
    exclusive_permissionless: impl FnOnce() -> bool,
) -> io::Error {
    if error.raw_os_error() == Some(libc::EPERM) && exclusive_permissionless() {
        return io::Error::new(
            error.kind(),
            format!(
                "cannot set an explicit modification time on the destination mount: {error}. Use --no-times or mount it with your user ID (uid=...)"
            ),
        );
    }
    error
}

#[cfg(unix)]
pub(super) fn ensure_symlink_at(parent: RawFd, component: &OsStr, relative: &Path) -> Result<()> {
    let stat = stat_at_no_follow(parent, component)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
        return Err(RootedFsError::EntryKindMismatch {
            path: relative.to_path_buf(),
            expected: EntryKind::Symlink,
        });
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub(super) fn set_symlink_mtime_at(
    parent: RawFd,
    component: &OsStr,
    modified: Timestamp,
) -> Result<()> {
    with_component(component, |component| {
        let times = modified_timespecs(modified)?;
        let result = unsafe {
            // SAFETY: `parent` is live, `component` is one live relative leaf, and
            // AT_SYMLINK_NOFOLLOW applies the timestamp to the link itself.
            libc::utimensat(
                parent,
                component.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    })
}

#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "retain checked conversion to the native timespec field across Unix ABIs"
)]
pub(super) fn modified_timespecs(modified: Timestamp) -> Result<[libc::timespec; 2]> {
    Ok([
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT as _,
        },
        libc::timespec {
            // Infer the native field type, not libc's deprecated musl time_t alias.
            tv_sec: TryFrom::try_from(modified.seconds())
                .map_err(|_| RootedFsError::TimestampOutOfRange)?,
            tv_nsec: modified.nanoseconds().into(),
        },
    ])
}

#[cfg(unix)]
pub(super) fn link_at(
    source_parent: RawFd,
    source_leaf: &OsStr,
    dest_parent: RawFd,
    dest_leaf: &OsStr,
) -> Result<()> {
    with_component(source_leaf, |source| {
        with_component(dest_leaf, |dest| {
            let result = unsafe {
                // SAFETY: both descriptors remain open and both names are live
                // NUL-terminated single components. Flags are zero so a symlink
                // source is linked itself rather than followed.
                libc::linkat(
                    source_parent,
                    source.as_ptr(),
                    dest_parent,
                    dest.as_ptr(),
                    0,
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })
    })
}

#[cfg(unix)]
pub(super) fn rename_between_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    with_component(source, |source| {
        with_component(destination, |destination| {
            let result = unsafe {
                // SAFETY: both directory descriptors remain open and both names are
                // live NUL-terminated single components. renameat moves only the leaf
                // between these held parents and cannot follow a symlink component.
                libc::renameat(
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })
    })
}

#[cfg(target_os = "linux")]
pub(super) fn rename_noreplace_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<bool> {
    with_component(source, |source| {
        with_component(destination, |destination| {
            const RENAME_NOREPLACE: libc::c_uint = 1;
            let result = unsafe {
                // SAFETY: both directory descriptors remain open and both names are
                // live NUL-terminated single components. RENAME_NOREPLACE atomically
                // moves the leaf without following symlinks or replacing an existing name.
                libc::syscall(
                    libc::SYS_renameat2,
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    RENAME_NOREPLACE,
                )
            };
            if result == 0 {
                return Ok(true);
            }
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                // Linux defines ENOTSUP as EOPNOTSUPP.
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) {
                return Ok(false);
            }
            Err(error.into())
        })
    })
}

#[cfg(target_os = "macos")]
pub(super) fn rename_noreplace_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<bool> {
    with_component(source, |source| {
        with_component(destination, |destination| {
            const RENAME_EXCL: libc::c_uint = 4;
            extern "C" {
                fn renameatx_np(
                    fromfd: libc::c_int,
                    from: *const libc::c_char,
                    tofd: libc::c_int,
                    to: *const libc::c_char,
                    flags: libc::c_uint,
                ) -> libc::c_int;
            }
            let result = unsafe {
                // SAFETY: both directory descriptors remain open and both names are
                // live NUL-terminated single components. RENAME_EXCL atomically moves
                // the leaf without following symlinks or replacing an existing name.
                renameatx_np(
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    RENAME_EXCL,
                )
            };
            if result == 0 {
                return Ok(true);
            }
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::ENOTSUP)
            ) {
                return Ok(false);
            }
            Err(error.into())
        })
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(super) fn rename_noreplace_at(
    _source_parent: RawFd,
    _source: &OsStr,
    _destination_parent: RawFd,
    _destination: &OsStr,
) -> Result<bool> {
    Ok(false)
}

#[cfg(target_os = "linux")]
pub(super) fn rename_exchange_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    with_component(source, |source| {
        with_component(destination, |destination| {
            const RENAME_EXCHANGE: libc::c_uint = 2;
            let result = unsafe {
                // SAFETY: both directory descriptors remain open and both names are
                // live NUL-terminated single components. The Linux renameat2 syscall with
                // RENAME_EXCHANGE atomically swaps the two entries without following symlinks.
                libc::syscall(
                    libc::SYS_renameat2,
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    RENAME_EXCHANGE,
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })
    })
}

#[cfg(target_os = "macos")]
pub(super) fn rename_exchange_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    with_component(source, |source| {
        with_component(destination, |destination| {
            const RENAME_SWAP: libc::c_uint = 2;
            extern "C" {
                fn renameatx_np(
                    fromfd: libc::c_int,
                    from: *const libc::c_char,
                    tofd: libc::c_int,
                    to: *const libc::c_char,
                    flags: libc::c_uint,
                ) -> libc::c_int;
            }
            let result = unsafe {
                // SAFETY: both directory descriptors remain open and both names are
                // live NUL-terminated single components. renameatx_np with RENAME_SWAP
                // atomically swaps the two filesystem entries without following symlinks.
                renameatx_np(
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    RENAME_SWAP,
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(super) fn rename_exchange_at(
    _source_parent: RawFd,
    _source: &OsStr,
    _destination_parent: RawFd,
    _destination: &OsStr,
) -> Result<()> {
    Err(RootedFsError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn unlink_at(parent: RawFd, component: &OsStr, is_directory: bool) -> Result<()> {
    with_component(component, |component| {
        let flags = if is_directory { libc::AT_REMOVEDIR } else { 0 };
        let result = unsafe {
            // SAFETY: `parent` remains open and `component` is one live
            // NUL-terminated leaf. unlinkat removes the directory entry itself and
            // does not follow a symlink leaf.
            libc::unlinkat(parent, component.as_ptr(), flags)
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_cstr_preserves_exact_native_bytes() {
        for bytes in [
            b"".as_slice(),
            b"file.txt",
            b"raw\xff",
            &[b'a'; 255],
            &[b'b'; 256],
            &[b'c'; 300],
        ] {
            with_cstr(bytes, |name| {
                assert_eq!(name.to_bytes(), bytes);
                assert_eq!(name.to_bytes_with_nul().last(), Some(&0));
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn scoped_cstr_rejects_nul_like_cstring() {
        for len in [3, 255, 256, 300] {
            for index in [0, len / 2, len - 1] {
                let mut bytes = vec![b'x'; len];
                bytes[index] = 0;
                let expected = io::Error::from(CString::new(bytes.as_slice()).unwrap_err());
                let actual =
                    with_cstr::<()>(&bytes, |_| panic!("NUL reached callback")).unwrap_err();
                assert_eq!(actual.kind(), expected.kind());
                assert_eq!(actual.to_string(), expected.to_string());
            }
        }
    }
}

#[cfg(test)]
mod mtime_tests {
    use super::*;

    #[test]
    fn explicit_mtime_eperm_on_exclusive_permissionless_mount_has_hint() {
        let error = explicit_mtime_error(io::Error::from_raw_os_error(libc::EPERM), || true);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("--no-times"));
        assert!(error.to_string().contains("uid=..."));

        for (errno, permissionless) in [(libc::EPERM, false), (libc::EACCES, true)] {
            let error =
                explicit_mtime_error(io::Error::from_raw_os_error(errno), || permissionless);
            assert_eq!(error.raw_os_error(), Some(errno));
        }
    }
}
