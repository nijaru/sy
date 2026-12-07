//! Native name rules from a held directory, never a descendant-wide profile.
use crate::engine::namespace::{Folding, NamespaceSemantics};
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd};

use std::io;

#[cfg(target_os = "linux")]
mod statmount;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum MountClass {
    Native,
    Fat32,
    Exfat,
    Ntfs3g,
    Ntfs3,
    Fuse,
    Nfs,
    Smb,
    MacFat32,
    MacExfat,
    MacNtfs,
}

impl MountClass {
    pub(crate) fn from_code(code: u8) -> Option<Self> {
        use MountClass::*;
        [
            Native, Fat32, Exfat, Ntfs3g, Ntfs3, Fuse, Nfs, Smb, MacFat32, MacExfat, MacNtfs,
        ]
        .get(usize::from(code))
        .copied()
    }

    #[cfg(any(target_os = "linux", test))]
    fn linux(magic: u32, subtype: &str) -> Self {
        match magic {
            0x4d44 => Self::Fat32,
            0x2011_bab0 => Self::Exfat,
            0x7366_746e => Self::Ntfs3,
            0x6573_5546 if matches!(subtype, "fuseblk" | "fuse.ntfs-3g" | "fuse.lowntfs-3g") => {
                Self::Ntfs3g
            }
            0x6573_5546 => Self::Fuse,
            0x6969 => Self::Nfs,
            0x517b | 0xff53_4d42 | 0xfe53_4d42 => Self::Smb,
            _ => Self::Native,
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn macos(name: &[u8]) -> Self {
        match name {
            b"msdos" => Self::MacFat32,
            b"exfat" => Self::MacExfat,
            b"ntfs" => Self::MacNtfs,
            b"smbfs" => Self::Smb,
            b"nfs" => Self::Nfs,
            name if name.starts_with(b"macfuse") || name.starts_with(b"osxfuse") => Self::Fuse,
            _ => Self::Native,
        }
    }
}

/// Effective destination behavior, based on the held mount and its driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MountCapabilities {
    pub class: MountClass,
    pub enforces_private_permissions: bool,
    pub provisional_inode_on_write: bool,
    pub supports_old_preserving_exchange: bool,
    pub supports_no_replace_or_link: bool,
    pub deferred_unlink_semantics: bool,
    pub requires_writeback_before_publish: bool,
    pub windows_name_rules: bool,
    pub max_file_size: Option<u64>,
    pub mtime_granularity_secs: u32,
    pub mount_id: Option<u64>,
}

impl MountCapabilities {
    pub(crate) const fn new(class: MountClass, permissions: bool, mount_id: Option<u64>) -> Self {
        use MountClass::*;
        let fat32 = matches!(class, Fat32 | MacFat32);
        let fat = fat32 || matches!(class, Exfat | MacExfat);
        let network = matches!(class, Nfs | Smb);
        Self {
            class,
            // SMB client mode bits alone cannot establish server-side privacy.
            enforces_private_permissions: permissions && !fat && !matches!(class, Smb),
            provisional_inode_on_write: matches!(class, MacFat32 | MacExfat),
            supports_old_preserving_exchange: permissions && matches!(class, Native),
            supports_no_replace_or_link: !matches!(class, MacExfat),
            deferred_unlink_semantics: network || matches!(class, Fuse | Ntfs3g),
            requires_writeback_before_publish: network,
            windows_name_rules: fat || matches!(class, Ntfs3 | Ntfs3g | MacNtfs),
            max_file_size: if fat32 { Some(u32::MAX as u64) } else { None },
            mtime_granularity_secs: if fat32 { 2 } else { 0 },
            mount_id,
        }
    }

    #[cfg(any(not(target_os = "macos"), test))]
    pub(crate) const NATIVE: Self = Self::new(MountClass::Native, true, None);

    pub(crate) fn ambiguous_mutation(self, error: &io::Error) -> bool {
        self.requires_writeback_before_publish
            && matches!(
                error.raw_os_error(),
                Some(libc::EIO | libc::ESTALE | libc::ETIMEDOUT)
            )
    }

    pub(crate) fn defers_name(self, name: &[u8]) -> bool {
        match self.class {
            MountClass::Nfs => name.starts_with(b".nfs"),
            MountClass::Fuse | MountClass::Ntfs3g => name.starts_with(b".fuse_hidden"),
            MountClass::Smb => name.starts_with(b".nfs") || name.starts_with(b".fuse_hidden"),
            _ => false,
        }
    }

    pub(crate) fn validate_component(self, name: &std::ffi::OsStr) -> io::Result<()> {
        let bytes = name.as_encoded_bytes();
        if self.windows_name_rules
            && (bytes
                .iter()
                .any(|&byte| byte < 0x20 || b":*?<>|\"\\".contains(&byte))
                || bytes.last().is_some_and(|byte| matches!(byte, b'.' | b' '))
                || reserved_windows_device(bytes))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("destination mount cannot represent Windows-illegal filename {name:?}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_size(self, path: &std::path::Path, size: u64) -> io::Result<()> {
        if let Some(limit) = self.max_file_size {
            if size > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is {size} bytes, exceeding the FAT32 file limit of {limit} bytes",
                        path.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    pub(crate) const fn is_fat(self) -> bool {
        matches!(
            self.class,
            MountClass::Fat32 | MountClass::MacFat32 | MountClass::Exfat | MountClass::MacExfat
        )
    }

    pub(crate) const fn mtime_granularity_nanos(self) -> u32 {
        match self.class {
            // exFAT stores the finer mtime field in 10 ms increments.
            MountClass::Exfat | MountClass::MacExfat => 10_000_000,
            MountClass::Ntfs3 | MountClass::Ntfs3g | MountClass::MacNtfs => 100,
            _ => 1,
        }
    }
}

/// The operator assertion only affects mounts that cannot enforce privacy.
fn reserved_windows_device(name: &[u8]) -> bool {
    let mut stem = name.split(|&byte| byte == b'.').next().unwrap_or_default();
    while let Some(trimmed) = stem.strip_suffix(b" ") {
        stem = trimmed;
    }
    [b"CON", b"PRN", b"AUX", b"NUL"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(*device))
        || matches!(stem.split_last(), Some((b'1'..=b'9', prefix))
            if prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DestinationMountPolicy {
    pub assume_exclusive: bool,
    pub preserve_posix_metadata: bool,
    pub preserve_hardlinks: bool,
}

impl DestinationMountPolicy {
    pub(crate) fn protects_name(self, mount: MountCapabilities, name: &[u8]) -> bool {
        mount.defers_name(name)
            || (self.assume_exclusive
                && mount.provisional_inode_on_write
                && name.strip_prefix(b".sy-stage-").is_some_and(|rest| {
                    let mut fields = rest.splitn(2, |&byte| byte == b'-');
                    matches!((fields.next(), fields.next()), (Some(pid), Some(id))
                        if [pid, id].into_iter().all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit)))
                }))
    }

    pub(crate) fn validate_name(
        self,
        mount: MountCapabilities,
        name: &std::ffi::OsStr,
    ) -> io::Result<()> {
        mount.validate_component(name)?;
        if self.protects_name(mount, name.as_encoded_bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("destination name is reserved for filesystem or staging cleanup: {name:?}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_output(
        self,
        mount: MountCapabilities,
        path: &crate::engine::domain::RelativePath,
        kind: crate::engine::domain::EntryKind,
        size: u64,
    ) -> io::Result<()> {
        use crate::engine::domain::EntryKind;
        let name = path.as_path().file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid destination name")
        })?;
        self.validate_name(mount, name)?;
        match kind {
            EntryKind::File => mount.validate_size(path.as_path(), size),
            EntryKind::Symlink if mount.is_fat() => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("destination mount cannot represent symlink {path}; use --no-links to skip symlinks"),
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn validate(
        self,
        mount: MountCapabilities,
        path: &std::path::Path,
    ) -> io::Result<()> {
        if !mount.enforces_private_permissions {
            let message = if !self.assume_exclusive {
                "destination mount cannot enforce private 0700 staging. On Linux, use a permission-enforcing mount (ntfs3 or ntfs-3g -o permissions for NTFS). Use --assume-exclusive-destination only if you exclusively control all access to the volume; to preview first, run: sy --dry-run -a --no-perms --assume-exclusive-destination SOURCE DESTINATION"
            } else if self.preserve_posix_metadata {
                "destination mount cannot preserve permissions, ACLs, xattrs, or flags as requested. Use -a --no-perms and remove any explicit -p/-A/-X/-F preservation that still applies; to preview, run: sy --dry-run -a --no-perms --assume-exclusive-destination SOURCE DESTINATION"
            } else {
                ""
            };
            if !message.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("{}: {message}", path.display()),
                ));
            }
        }
        if mount.is_fat() && self.preserve_hardlinks {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{}: FAT destinations cannot preserve hardlinks; omit --hard-links",
                    path.display()
                ),
            ));
        }
        Ok(())
    }
}

/// Only qualified ordinary-mkdir inheritance permits a precise prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryNamespace {
    pub semantics: NamespaceSemantics,
    pub filesystem: [u64; 3],
    pub inherits: bool,
    pub mount: MountCapabilities,
}

impl DirectoryNamespace {
    /// True when this filesystem's directory name rules are volume-wide and
    /// cannot be toggled per-directory while `(st_dev, st_ino)` is unchanged.
    pub(crate) const fn has_static_directory_profile(self) -> bool {
        if self.mount.requires_writeback_before_publish || self.mount.deferred_unlink_semantics {
            return false;
        }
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn directory_statfs(fd: BorrowedFd<'_>) -> io::Result<libc::statfs> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: live FD and writable native output buffer.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: reserved fields were zeroed; fstatfs initialized the result fields.
    Ok(unsafe { stat.assume_init() })
}

#[cfg(target_os = "linux")]
pub(crate) fn qualify_directory(
    fd: BorrowedFd<'_>,
    usage: DirectoryUse,
) -> io::Result<DirectoryNamespace> {
    let stat = directory_statfs(fd)?;
    let mount = if matches!(usage, DirectoryUse::Destination) {
        linux_mount(fd, stat.f_type as u32)?
    } else {
        MountCapabilities::NATIVE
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
        mount,
        semantics,
        filesystem: linux_filesystem_key(&stat),
        inherits,
    })
}

#[cfg(target_os = "linux")]
fn linux_filesystem_key(stat: &libc::statfs) -> [u64; 3] {
    let mut fsid = [0u8; 8];
    // SAFETY: fstatfs initialized this native fixed-size value.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&stat.f_fsid as *const libc::fsid_t).cast::<u8>(),
            fsid.as_mut_ptr(),
            8,
        )
    };
    // GNU and musl disagree on f_type signedness; retain the same bits.
    [i128::from(stat.f_type) as u64, u64::from_ne_bytes(fsid), 0]
}

/// Full directory profile from queries that also work on an O_PATH binding.
/// An unavailable proof requires a normal readable directory, never the
/// mountinfo/ACL fallback on a descriptor that cannot query ACLs.
#[cfg(target_os = "linux")]
pub(crate) fn fixed_mode_fuse_directory(
    fd: BorrowedFd<'_>,
) -> io::Result<Option<DirectoryNamespace>> {
    const FUSE_MAGIC: u32 = 0x6573_5546;
    let Some(mount) = statmount::fuse_without_private_permissions(fd, FUSE_MAGIC) else {
        return Ok(None);
    };
    let stat = directory_statfs(fd)?;
    Ok(
        (stat.f_type as u32 == FUSE_MAGIC).then(|| DirectoryNamespace {
            mount,
            semantics: NamespaceSemantics::UNSPECIFIED,
            inherits: false,
            filesystem: linux_filesystem_key(&stat),
        }),
    )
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

#[cfg(target_os = "linux")]
pub(crate) fn mount_id(fd: BorrowedFd<'_>) -> io::Result<Option<u64>> {
    statx_mount_id(fd.as_raw_fd(), c"", libc::AT_EMPTY_PATH)
}

#[cfg(target_os = "linux")]
pub(crate) fn named_mount_id(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
) -> io::Result<Option<u64>> {
    statx_mount_id(
        parent,
        name,
        libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
    )
}

#[cfg(target_os = "linux")]
fn statx_mount_id(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> io::Result<Option<u64>> {
    Ok(read_statx(
        parent,
        name,
        flags | libc::AT_STATX_DONT_SYNC,
        libc::STATX_MNT_ID,
    )?
    .filter(|stat| stat.stx_mask & libc::STATX_MNT_ID != 0)
    .map(|stat| stat.stx_mnt_id))
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxDirectoryBinding {
    pub(crate) inode: (u64, u64),
    pub(crate) mount_id: u64,
    pub(crate) is_directory: bool,
}

#[cfg(target_os = "linux")]
pub(crate) fn directory_binding(fd: BorrowedFd<'_>) -> io::Result<Option<LinuxDirectoryBinding>> {
    statx_directory_binding(fd.as_raw_fd(), c"", libc::AT_EMPTY_PATH)
}

#[cfg(target_os = "linux")]
pub(crate) fn named_directory_binding(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
) -> io::Result<Option<LinuxDirectoryBinding>> {
    // Like fstatat on Linux, inspect the terminal binding without triggering
    // an automount that may have replaced the originally observed directory.
    statx_directory_binding(
        parent,
        name,
        libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
    )
}

#[cfg(target_os = "linux")]
fn statx_directory_binding(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> io::Result<Option<LinuxDirectoryBinding>> {
    const REQUIRED: libc::c_uint = libc::STATX_TYPE | libc::STATX_INO | libc::STATX_MNT_ID;
    // Use the normal stat synchronization policy to replace both the inode
    // observation and the mount-ID lookup with one no-follow observation.
    Ok(read_statx(parent, name, flags, REQUIRED)?
        .filter(|stat| stat.stx_mask & REQUIRED == REQUIRED)
        .map(|stat| LinuxDirectoryBinding {
            inode: (
                libc::makedev(stat.stx_dev_major, stat.stx_dev_minor),
                stat.stx_ino,
            ),
            mount_id: stat.stx_mnt_id,
            is_directory: libc::mode_t::from(stat.stx_mode) & libc::S_IFMT == libc::S_IFDIR,
        }))
}

#[cfg(target_os = "linux")]
fn read_statx(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    mask: libc::c_uint,
) -> io::Result<Option<libc::statx>> {
    let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the path and output buffer are valid for the duration of statx.
    if unsafe {
        libc::syscall(
            libc::SYS_statx,
            parent,
            name.as_ptr(),
            flags,
            mask,
            stat.as_mut_ptr(),
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::EPERM) => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: successful statx initialized the result.
    Ok(Some(unsafe { stat.assume_init() }))
}

#[cfg(target_os = "linux")]
pub(crate) fn has_deferred_unlink_semantics(fd: BorrowedFd<'_>) -> io::Result<bool> {
    Ok(MountCapabilities::new(
        MountClass::linux(directory_statfs(fd)?.f_type as u32, ""),
        true,
        None,
    )
    .deferred_unlink_semantics)
}

#[cfg(target_os = "linux")]
fn linux_mount(fd: BorrowedFd<'_>, magic: u32) -> io::Result<MountCapabilities> {
    let mut class = MountClass::linux(magic, "");
    if class == MountClass::Fuse {
        // One fresh FD query supplies both the mount ID and the negative
        // permission evidence. Neither statx nor mountinfo is needed after it.
        if let Some(mount) = statmount::fuse_without_private_permissions(fd, magic) {
            return Ok(mount);
        }
    }
    let id = mount_id(fd)?;
    let mut permissions = true;
    if matches!(class, MountClass::Fuse | MountClass::Nfs) {
        use std::io::{BufRead, BufReader};
        // FUSE flags qualify kernel mode enforcement; NFSv4 server ACLs
        // cannot be proved from mode bits alone.
        permissions = false;
        if let (Some(id), Ok(table)) = (id, std::fs::File::open("/proc/self/mountinfo")) {
            for line in BufReader::new(table).lines() {
                let line = line?;
                let Some((mount, fs)) = line.split_once(" - ") else {
                    continue;
                };
                if mount.split_whitespace().next().and_then(|s| s.parse().ok()) != Some(id) {
                    continue;
                }
                let mut fields = fs.split_whitespace();
                class = MountClass::linux(magic, fields.next().unwrap_or(""));
                permissions = fields.nth(1).is_some_and(|options| {
                    options.split(',').any(|option| match class {
                        MountClass::Nfs => matches!(option, "vers=2" | "vers=3"),
                        _ => option == "default_permissions",
                    })
                });
                break;
            }
        }
    }
    if permissions && class == MountClass::Ntfs3g {
        // Fixed uid/gid/masks can also set FUSE's default_permissions bit.
        // An ACL reply alone cannot distinguish synthesized ownership and
        // modes from real POSIX permissions. Reject fixed-mode evidence
        // before relying on the later staging chmod probe.
        // SAFETY: the FD is live and successful fstat initializes the output.
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstat succeeded and geteuid takes no pointer arguments.
        let (stat, euid) = unsafe { (stat.assume_init(), libc::geteuid()) };
        // SAFETY: live descriptor/name; a zero-sized query writes no buffer.
        let queried = unsafe {
            libc::fgetxattr(
                fd.as_raw_fd(),
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        let acl = if queried >= 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
        permissions = ntfs3g_private_permissions(stat.st_uid, stat.st_mode, euid, acl);
    }
    Ok(MountCapabilities::new(class, permissions, id))
}

#[cfg(any(target_os = "linux", all(target_os = "macos", test)))]
fn ntfs3g_private_permissions(
    owner: libc::uid_t,
    mode: libc::mode_t,
    euid: libc::uid_t,
    acl: io::Result<()>,
) -> bool {
    (euid == 0 || owner == euid)
        && mode & 0o777 != 0o777
        && !acl.is_err_and(|error| error.raw_os_error() != Some(libc::ENODATA))
}

#[cfg(target_os = "macos")]
pub(crate) fn is_apfs(fd: BorrowedFd<'_>) -> io::Result<bool> {
    Ok(directory_statfs(fd)?
        .f_fstypename
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .eq(b"apfs".iter().copied()))
}

#[cfg(target_os = "macos")]
fn macos_mount(
    stat: &libc::statfs,
    caps: Option<&libc::vol_capabilities_attr_t>,
) -> MountCapabilities {
    let name = stat.f_fstypename.map(|byte| byte as u8);
    let length = name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len());
    let class = MountClass::macos(&name[..length]);
    let no_permissions = libc::VOL_CAP_FMT_NO_PERMISSIONS;
    MountCapabilities::new(
        class,
        !matches!(class, MountClass::Nfs | MountClass::Fuse)
            && !caps.is_some_and(|caps| caps.valid[0] & caps.capabilities[0] & no_permissions != 0),
        None,
    )
}

pub(crate) fn mount_capabilities(fd: BorrowedFd<'_>) -> io::Result<MountCapabilities> {
    #[cfg(target_os = "linux")]
    return linux_mount(fd, directory_statfs(fd)?.f_type as u32);
    #[cfg(target_os = "macos")]
    return Ok(macos_mount(
        &directory_statfs(fd)?,
        directory_capabilities(fd)?.as_ref(),
    ));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fd;
        Ok(MountCapabilities::NATIVE)
    }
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
        return if matches!(
            error.raw_os_error(),
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::ENOSYS)
        ) {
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
    _usage: DirectoryUse,
) -> std::io::Result<DirectoryNamespace> {
    let stat = directory_statfs(fd)?;
    let capabilities = directory_capabilities(fd)?;
    let mount = macos_mount(&stat, capabilities.as_ref());
    let case_sensitive = libc::VOL_CAP_FMT_CASE_SENSITIVE;
    let case = match capabilities.filter(|caps| caps.valid[0] & case_sensitive != 0) {
        Some(caps) if caps.capabilities[0] & case_sensitive != 0 => Folding::Exact,
        Some(_) => Folding::Folded,
        None if mount.is_fat() => Folding::Folded,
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
        mount,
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
        inherits: hfs || mount.is_fat(),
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
        mount: MountCapabilities::NATIVE,
        inherits: false,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn combined_directory_binding_matches_stat_and_mount() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("file");
        std::fs::File::create(&path).unwrap();
        for (path, is_directory) in [(fixture.path(), true), (path.as_path(), false)] {
            let file = std::fs::File::open(path).unwrap();
            let stat = file.metadata().unwrap();
            let separate_mount = mount_id(file.as_fd()).unwrap();
            // An older kernel or restrictive syscall filter may omit fields.
            if let Some(binding) = directory_binding(file.as_fd()).unwrap() {
                assert_eq!(binding.inode, (stat.dev(), stat.ino()));
                assert_eq!(Some(binding.mount_id), separate_mount);
                assert_eq!(binding.is_directory, is_directory);
            }
        }
    }
    #[test]
    #[ignore = "requires Linux 7+ fixed-mode FUSE scratch in SY_TEST_FIXED_MODE_FUSE_ROOT"]
    fn fixed_mode_fuse_binding_matches_readable_directory() {
        use std::os::unix::fs::OpenOptionsExt;
        let root = std::env::var_os("SY_TEST_FIXED_MODE_FUSE_ROOT").expect("scratch FUSE root");
        let fixture = tempfile::tempdir_in(root).unwrap();
        let directory = std::fs::File::open(fixture.path()).unwrap();
        let binding = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(fixture.path())
            .unwrap();
        let full = qualify_directory(directory.as_fd(), DirectoryUse::Destination).unwrap();
        assert!(!full.mount.enforces_private_permissions);
        assert_eq!(full.mount.mount_id, mount_id(directory.as_fd()).unwrap());
        assert_eq!(
            fixed_mode_fuse_directory(binding.as_fd()).unwrap(),
            Some(full)
        );
    }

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

#[cfg(test)]
mod mounted_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn mounted_filesystem_classes() {
        use MountClass::*;
        for (magic, subtype, class, private, deferred, writeback, windows) in [
            (0xef53, "", Native, true, false, false, false),
            (0x4d44, "", Fat32, false, false, false, true),
            (0x2011_bab0, "", Exfat, false, false, false, true),
            (0x6573_5546, "fuseblk", Ntfs3g, false, true, false, true),
            (0x6573_5546, "fuse.sshfs", Fuse, false, true, false, false),
            (0x7366_746e, "", Ntfs3, true, false, false, true),
            (0x6969, "", Nfs, true, true, true, false),
            (0x517b, "", Smb, false, true, true, false),
            (0xff53_4d42, "", Smb, false, true, true, false),
            (0xfe53_4d42, "", Smb, false, true, true, false),
        ] {
            assert_eq!(MountClass::linux(magic, subtype), class);
            let caps = MountCapabilities::new(class, private, Some(17));
            assert_eq!(caps.enforces_private_permissions, private);
            assert_eq!(caps.deferred_unlink_semantics, deferred);
            assert_eq!(caps.requires_writeback_before_publish, writeback);
            assert_eq!(caps.windows_name_rules, windows);
            assert_eq!(caps.supports_old_preserving_exchange, class == Native);
            assert_eq!(caps.mount_id, Some(17));
            assert_eq!(MountClass::from_code(class as u8), Some(class));
        }
        assert!(MountCapabilities::new(Ntfs3g, true, None).enforces_private_permissions);
        assert!(!MountCapabilities::new(Native, false, None).supports_old_preserving_exchange);
        for (name, class) in [(b"msdos".as_slice(), MacFat32), (b"exfat", MacExfat)] {
            assert_eq!(MountClass::macos(name), class);
            let caps = MountCapabilities::new(class, true, None);
            assert!(caps.provisional_inode_on_write);
            assert!(!caps.enforces_private_permissions);
            assert!(!caps.supports_old_preserving_exchange);
            assert_eq!(caps.supports_no_replace_or_link, class == MacFat32);
        }
        assert!(
            MountCapabilities::new(MountClass::macos(b"apfs"), true, None)
                .supports_old_preserving_exchange
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn fuseblk_fixed_modes_do_not_prove_private_permissions() {
        let class = MountClass::linux(0x6573_5546, "fuseblk");
        for (owner, mode, euid, expected) in [
            (0, 0o777, 501, false),
            (0, 0o755, 501, false),
            (501, 0o777, 501, false),
            (0, 0o777, 0, false),
            (501, 0o755, 501, true),
        ] {
            for acl in [Ok(()), Err(io::Error::from_raw_os_error(libc::ENODATA))] {
                let private = ntfs3g_private_permissions(owner, mode, euid, acl);
                assert_eq!(
                    MountCapabilities::new(class, private, None).enforces_private_permissions,
                    expected
                );
            }
        }
        assert!(!ntfs3g_private_permissions(
            501,
            0o755,
            501,
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        ));
    }

    #[test]
    fn windows_device_names_are_reserved_even_with_extensions() {
        for class in [MountClass::Fat32, MountClass::Exfat, MountClass::Ntfs3g] {
            let mount = MountCapabilities::new(class, false, None);
            for name in [
                "con",
                "pRn",
                "AUX",
                "NUL.txt",
                "nul  .txt",
                "COM1.log",
                "com9.a.b",
                "LpT1",
                "LPT9.txt",
            ] {
                assert!(
                    mount.validate_component(OsStr::new(name)).is_err(),
                    "{name}"
                );
                assert!(MountCapabilities::NATIVE
                    .validate_component(OsStr::new(name))
                    .is_ok());
            }
            for name in ["NULs.txt", "COM0", "COM10", "LPT10.log", ".NUL", "data.CON"] {
                assert!(mount.validate_component(OsStr::new(name)).is_ok(), "{name}");
            }
        }
    }

    #[test]
    fn windows_component_rules_and_fat32_limit() {
        let fat = MountCapabilities::new(MountClass::Fat32, true, None);
        for forbidden in [
            "bad:name",
            "bad*name",
            "bad?name",
            "bad<name",
            "bad>name",
            "bad|name",
            "bad\"name",
            "bad\\name",
            "bad\u{1f}name",
            "bad.",
            "bad ",
        ] {
            assert!(
                fat.validate_component(OsStr::new(forbidden)).is_err(),
                "{forbidden:?}"
            );
            assert!(MountCapabilities::NATIVE
                .validate_component(OsStr::new(forbidden))
                .is_ok());
        }
        assert!(fat
            .validate_component(OsStr::new(".normal name.ext"))
            .is_ok());
        assert_eq!(fat.max_file_size, Some(4_294_967_295));
        assert!(fat.validate_size(Path::new("large"), 4_294_967_295).is_ok());
        assert!(fat
            .validate_size(Path::new("large"), 4_294_967_296)
            .is_err());
        let exfat = MountCapabilities::new(MountClass::Exfat, true, None);
        assert!(exfat
            .validate_size(Path::new("large"), 4_294_967_296)
            .is_ok());
    }

    #[test]
    fn permissionless_destination_requires_assertion_and_compatible_metadata() {
        let caps = MountCapabilities::new(MountClass::Ntfs3g, false, None);
        let path = Path::new("/mnt/windows");
        let mut policy = DestinationMountPolicy::default();
        let error = policy.validate(caps, path).unwrap_err().to_string();
        assert!(error.contains("private 0700 staging") && error.contains("ntfs-3g -o permissions"));
        assert!(error.contains("--assume-exclusive-destination"));
        policy.assume_exclusive = true;
        assert!(policy.validate(caps, path).is_ok());
        policy.preserve_posix_metadata = true;
        let error = policy.validate(caps, path).unwrap_err().to_string();
        assert!(error.contains("-a --no-perms") && error.contains("-p/-A/-X/-F"));
        assert!(policy.validate(MountCapabilities::NATIVE, path).is_ok());
    }

    #[test]
    fn only_network_ambiguity_shuts_down_admission() {
        for class in [
            MountClass::Native,
            MountClass::Ntfs3g,
            MountClass::Nfs,
            MountClass::Smb,
        ] {
            let caps = MountCapabilities::new(class, true, None);
            for code in [
                libc::EIO,
                libc::ESTALE,
                libc::ETIMEDOUT,
                libc::EEXIST,
                libc::ENOENT,
            ] {
                assert_eq!(
                    caps.ambiguous_mutation(&io::Error::from_raw_os_error(code)),
                    matches!(class, MountClass::Nfs | MountClass::Smb)
                        && matches!(code, libc::EIO | libc::ESTALE | libc::ETIMEDOUT)
                );
            }
        }
    }
}
