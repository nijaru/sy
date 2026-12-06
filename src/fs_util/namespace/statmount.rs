//! Fresh mount-level evidence for Linux FUSE, without scanning mountinfo.
use super::{AsRawFd, BorrowedFd, MountCapabilities, MountClass};
use linux_raw_sys::general::{
    __NR_statmount, mnt_id_req, statmount, STATMOUNT_FS_SUBTYPE, STATMOUNT_FS_TYPE,
    STATMOUNT_MNT_BASIC, STATMOUNT_MNT_OPTS, STATMOUNT_MNT_POINT, STATMOUNT_SB_BASIC,
};

// Linux 7.0 UAPI. Older kernels and restricted callers use mountinfo instead.
const STATMOUNT_BY_FD: libc::c_uint = 1;
const REQUIRED: u64 = (STATMOUNT_SB_BASIC
    | STATMOUNT_MNT_BASIC
    | STATMOUNT_MNT_POINT
    | STATMOUNT_FS_TYPE
    | STATMOUNT_MNT_OPTS) as u64;

#[repr(C)]
struct Reply {
    info: statmount,
    strings: [u8; 2048],
}

impl Reply {
    fn string(&self, offset: u32) -> Option<&str> {
        let size = usize::try_from(self.info.size).ok()?;
        let length = size.checked_sub(std::mem::size_of::<statmount>())?;
        let tail = self.strings.get(..length)?.get(offset as usize..)?;
        std::ffi::CStr::from_bytes_until_nul(tail)
            .ok()?
            .to_str()
            .ok()
    }

    fn fuse_without_private_permissions(&self, magic: u32) -> Option<MountCapabilities> {
        let info = &self.info;
        if info.mask & REQUIRED != REQUIRED
            || info.sb_magic != u64::from(magic)
            || info.mnt_id_old == 0
            || !self.string(info.mnt_point)?.starts_with('/')
        {
            return None;
        }
        let options = self.string(info.mnt_opts)?;
        if options
            .split(',')
            .any(|option| option == "default_permissions")
        {
            // Keep the existing qualification for any mount that might enforce
            // privacy, including the per-directory NTFS ownership and ACL check.
            return None;
        }
        let subtype = if info.mask & u64::from(STATMOUNT_FS_SUBTYPE) != 0 {
            self.string(info.fs_subtype)?
        } else {
            ""
        };
        let mount_type = match (self.string(info.fs_type)?, subtype) {
            ("fuseblk", "") => "fuseblk",
            ("fuseblk", _) => "fuse",
            ("fuse", "ntfs-3g") => "fuse.ntfs-3g",
            ("fuse", "lowntfs-3g") => "fuse.lowntfs-3g",
            ("fuse", _) => "fuse",
            _ => return None,
        };
        // STATMOUNT_BY_FD names the held mount. Its legacy ID is the same
        // kernel mount ID reported by STATX_MNT_ID and mountinfo.
        Some(MountCapabilities::new(
            MountClass::linux(magic, mount_type),
            false,
            Some(u64::from(info.mnt_id_old)),
        ))
    }
}

pub(super) fn fuse_without_private_permissions(
    fd: BorrowedFd<'_>,
    magic: u32,
) -> Option<MountCapabilities> {
    let request = mnt_id_req {
        size: std::mem::size_of::<mnt_id_req>() as u32,
        spare: fd.as_raw_fd() as u32, // mnt_fd in STATMOUNT_BY_FD mode
        mnt_id: 0,
        param: REQUIRED | u64::from(STATMOUNT_FS_SUBTYPE),
        mnt_ns_id: 0,
    };
    // SAFETY: Reply consists of integer fields and a byte buffer; zero is valid.
    // The kernel sets a validity mask and writes at most the supplied capacity.
    let mut reply: Reply = unsafe { std::mem::zeroed() };
    // SAFETY: the synchronous syscall receives live input/output structs and a
    // live directory FD. Both structs use the native UAPI layout.
    if unsafe {
        libc::syscall(
            __NR_statmount as libc::c_long,
            &request as *const mnt_id_req,
            &mut reply as *mut Reply,
            std::mem::size_of::<Reply>(),
            STATMOUNT_BY_FD,
        )
    } != 0
    {
        return None;
    }
    reply.fuse_without_private_permissions(magic)
}

#[cfg(test)]
mod tests {
    use super::*;
    const FUSE_MAGIC: u32 = 0x6573_5546;

    #[test]
    fn only_complete_mount_evidence_can_bypass_mountinfo() {
        // SAFETY: all fields are integers or arrays of integers.
        let mut reply: Reply = unsafe { std::mem::zeroed() };
        let strings =
            b"/mnt/volume\0fuseblk\0user_id=0,allow_other\0default_permissions\0fuse\0ntfs-3g\0";
        reply.strings[..strings.len()].copy_from_slice(strings);
        reply.info.size = (std::mem::size_of::<statmount>() + strings.len()) as u32;
        reply.info.mask = REQUIRED;
        reply.info.sb_magic = u64::from(FUSE_MAGIC);
        reply.info.mnt_id_old = 52;
        reply.info.fs_type = 12;
        reply.info.mnt_opts = 20;
        assert_eq!(
            reply.fuse_without_private_permissions(FUSE_MAGIC),
            Some(MountCapabilities::new(MountClass::Ntfs3g, false, Some(52)))
        );
        assert_eq!(reply.fuse_without_private_permissions(0x9123_683e), None);
        reply.info.mnt_id_old = 0;
        assert_eq!(reply.fuse_without_private_permissions(FUSE_MAGIC), None);
        reply.info.mnt_id_old = 52;
        reply.info.mnt_opts = 42;
        assert_eq!(reply.fuse_without_private_permissions(FUSE_MAGIC), None);
        reply.info.mnt_opts = 20;
        reply.info.mask &= !u64::from(STATMOUNT_MNT_POINT);
        assert_eq!(reply.fuse_without_private_permissions(FUSE_MAGIC), None);
        reply.info.mask = REQUIRED;
        reply.info.fs_type = 5120;
        assert_eq!(reply.fuse_without_private_permissions(FUSE_MAGIC), None);
    }
}
