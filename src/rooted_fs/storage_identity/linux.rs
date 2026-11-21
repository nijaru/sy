//! Linux v6.12 UAPI: include/uapi/linux/{fs,btrfs}.h and fs/ioctl.c.
//! Btrfs fs_info returns fs_devices->fsid, including a live temporary FSID for
//! clone collision handling; statfs FSID and metadata_uuid are NOT substitutes.
use super::{PhysicalStorageKey, StorageFamily};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, BorrowedFd};

#[repr(C)]
struct FsUuid {
    len: u8,
    uuid: [u8; 16],
}

impl FsUuid {
    fn storage_key(&self, family: StorageFamily) -> Option<PhysicalStorageKey> {
        if self.len != 16 {
            return None;
        }
        PhysicalStorageKey::new(family, self.uuid)
    }
}

#[repr(C)]
struct FsInfo {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    nodesize: u32,
    sectorsize: u32,
    clone_alignment: u32,
    csum_type: u16,
    csum_size: u16,
    flags: u64,
    generation: u64,
    metadata_uuid: [u8; 16],
    reserved: [u8; 944],
}

impl FsInfo {
    fn storage_key(&self) -> Option<PhysicalStorageKey> {
        PhysicalStorageKey::new(StorageFamily::Btrfs, self.fsid)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn storage_key(fd: BorrowedFd<'_>) -> super::Result<Option<PhysicalStorageKey>> {
    let fd = fd.as_raw_fd();
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the caller holds fd; fs is writable statfs storage.
    if unsafe { libc::fstatfs(fd, fs.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful fstatfs initialized fs.
    let fs = unsafe { fs.assume_init() };
    let family = match i128::from(fs.f_type) {
        value if value == i128::from(libc::EXT4_SUPER_MAGIC) => StorageFamily::Ext,
        value if value == i128::from(libc::XFS_SUPER_MAGIC) => StorageFamily::Xfs,
        value if value == i128::from(libc::BTRFS_SUPER_MAGIC) => StorageFamily::Btrfs,
        _ => return Ok(None),
    };
    // O_PATH ioctl returns EBADF even for a valid FD. Do not swallow EBADF
    // generally: distinguish that unsupported descriptor mode explicitly.
    // SAFETY: F_GETFL reads descriptor flags, with no pointer argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    if flags & libc::O_PATH != 0 {
        return Ok(None);
    }
    let (result, key) = if family == StorageFamily::Btrfs {
        // SAFETY: the UAPI struct consists entirely of integers and byte arrays;
        // all-zero is valid and requests no optional input flags.
        let mut info: FsInfo = unsafe { std::mem::zeroed() };
        // SAFETY: _IOR encodes the exact 1024-byte UAPI layout, info is writable
        // for its full size, and fd is a genuine held Btrfs descriptor.
        let result = unsafe { libc::ioctl(fd, libc::_IOR::<FsInfo>(0x94, 31), &mut info) };
        (result, info.storage_key())
    } else {
        let mut uuid = FsUuid {
            len: 0,
            uuid: [0; 16],
        };
        // SAFETY: _IOR encodes the exact 17-byte fsuuid2 UAPI layout; uuid is
        // writable for its full size and fd belongs to a recognized backend.
        let result = unsafe { libc::ioctl(fd, libc::_IOR::<FsUuid>(0x15, 0), &mut uuid) };
        (result, uuid.storage_key(family))
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if super::unsupported(&error) {
            return Ok(None);
        }
        return Err(error.into());
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uapi_layout_and_uuid_ranges() {
        assert_eq!(std::mem::size_of::<FsUuid>(), 17);
        assert_eq!(std::mem::offset_of!(FsUuid, uuid), 1);
        assert_eq!(std::mem::size_of::<FsInfo>(), 1024);
        assert_eq!(std::mem::offset_of!(FsInfo, fsid), 16);
        assert_eq!(std::mem::offset_of!(FsInfo, flags), 48);
        assert_eq!(std::mem::offset_of!(FsInfo, metadata_uuid), 64);
        assert_eq!(std::mem::offset_of!(FsInfo, reserved), 80);
        let mut uuid = FsUuid {
            len: 16,
            uuid: [0x81; 16],
        };
        let key = uuid.storage_key(StorageFamily::Ext).unwrap();
        assert_eq!(key.family(), StorageFamily::Ext);
        assert_eq!(key.uuid(), &[0x81; 16]);
        for len in [0, 1, 15, 17, 255] {
            uuid.len = len;
            assert!(uuid.storage_key(StorageFamily::Ext).is_none());
        }
        uuid.len = 16;
        uuid.uuid = [0; 16];
        assert!(uuid.storage_key(StorageFamily::Xfs).is_none());
    }

    #[test]
    fn btrfs_uses_live_fsid_not_metadata_uuid() {
        // SAFETY: all fields are integers/byte arrays; all-zero is valid.
        let mut info: FsInfo = unsafe { std::mem::zeroed() };
        info.metadata_uuid = [0x11; 16];
        assert!(info.storage_key().is_none());
        info.fsid = [0x22; 16];
        let key = info.storage_key().unwrap();
        assert_eq!(key.family(), StorageFamily::Btrfs);
        assert_eq!(key.uuid(), &[0x22; 16]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ioctl_request_numbers() {
        // asm-generic _IOR values on the CI x86_64/aarch64 platforms.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            // musl exposes ioctl requests as signed i32, GNU as unsigned long.
            // Compare the 32-bit UAPI bit patterns, not inferred signed literals.
            assert_eq!(libc::_IOR::<FsUuid>(0x15, 0) as u32, 0x8011_1500);
            assert_eq!(libc::_IOR::<FsInfo>(0x94, 31) as u32, 0x8400_941f);
        }
    }
}
