//! XNU bsd/sys/attr.h, getattrlist(2): attributes packed on 4-byte boundaries.
use super::{PhysicalStorageKey, StorageFamily};
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, BorrowedFd};

// Kept platform-independent so packed-response rejection runs on both hosts.
const RETURNED_ATTRS: u32 = 0x8000_0000;
const VOL_UUID: u32 = 0x0004_0000;

fn decode_uuid(words: &[u32; 10]) -> Option<PhysicalStorageKey> {
    // ATTR_VOL_INFO selects volume attributes but is NOT a returned attribute.
    // Length + attribute_set_t + uuid_t = 4 + 20 + 16, with no padding.
    if words[0] != 40 || words[1] != RETURNED_ATTRS || words[2] != VOL_UUID || words[3..6] != [0; 3]
    {
        return None;
    }
    let mut uuid = [0; 16];
    for (output, word) in uuid.as_chunks_mut::<4>().0.iter_mut().zip(&words[6..]) {
        output.copy_from_slice(&word.to_ne_bytes());
    }
    PhysicalStorageKey::new(StorageFamily::Apfs, uuid)
}

#[cfg(target_os = "macos")]
pub(super) fn storage_key(fd: BorrowedFd<'_>) -> super::Result<Option<PhysicalStorageKey>> {
    let fd = fd.as_raw_fd();
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the caller holds fd; fs is writable statfs storage.
    if unsafe { libc::fstatfs(fd, fs.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful fstatfs initialized fs.
    let fs = unsafe { fs.assume_init() };
    if fs.f_fstypename[..5] != [b'a' as i8, b'p' as i8, b'f' as i8, b's' as i8, 0] {
        return Ok(None);
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut words = [0u32; 10];
    // XNU getvolattrlist uses the held vnode's v_mount for ATTR_VOL_UUID, not
    // the logical DEVID/FSID projection used by common object attributes.
    // This qualifies physical volume membership, not a UUID/FILEID mapping;
    // QualifiedLocalView separately checks physical versus mounted FSIDs.
    // SAFETY: attrs describes exactly the aligned writable 40-byte output on
    // the genuine held APFS descriptor.
    let result = unsafe {
        libc::fgetattrlist(
            fd,
            (&mut attrs as *mut libc::attrlist).cast(),
            words.as_mut_ptr().cast(),
            std::mem::size_of_val(&words),
            libc::FSOPT_RETURN_REALDEV,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if super::unsupported(&error) {
            return Ok(None);
        }
        return Err(error.into());
    }
    Ok(decode_uuid(&words))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_uuid_masks_length_and_nonzero() {
        let words = [
            40,
            RETURNED_ATTRS,
            VOL_UUID,
            0,
            0,
            0,
            0x1234_5678,
            0x90ab_cdef,
            0xfedc_ba09,
            0x8765_4321,
        ];
        let key = decode_uuid(&words).unwrap();
        assert_eq!(key.family(), StorageFamily::Apfs);
        let expected: Vec<u8> = words[6..].iter().flat_map(|v| v.to_ne_bytes()).collect();
        assert_eq!(key.uuid().as_slice(), expected);
        for length in [0, 24, 39, 41, u32::MAX] {
            let mut wrong = words;
            wrong[0] = length;
            assert!(decode_uuid(&wrong).is_none());
        }
        for index in 1..6 {
            let mut wrong = words;
            wrong[index] ^= 1;
            assert!(decode_uuid(&wrong).is_none());
        }
        let mut wrong = words;
        wrong[2] |= 0x8000_0000; // request-only ATTR_VOL_INFO is not returned
        assert!(decode_uuid(&wrong).is_none());
        wrong = words;
        wrong[6..].fill(0);
        assert!(decode_uuid(&wrong).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sdk_masks_agree() {
        assert_eq!(RETURNED_ATTRS, libc::ATTR_CMN_RETURNED_ATTRS);
        assert_eq!(VOL_UUID, libc::ATTR_VOL_UUID);
    }
}
