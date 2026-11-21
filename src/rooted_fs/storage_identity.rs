//! Independent FD-native storage membership and qualified object coordinates.
//!
//! Different storage keys prove different live storage. Equal UUIDs (including
//! cloned/colliding UUIDs) establish only potential overlap, not unique storage.
//! Storage membership does not require a comparable object key or parent walk.
//! These observations grant no mutation authority, name ancestry, source closure,
//! or cross-subvolume topology proof. A single FD does not qualify the storage
//! frontier beneath a directory. Unequal object scopes are NOT a disjointness
//! certificate.
use super::local_source_effects::native_object::{object_key, NativeObjectKey};
use super::Result;
use std::os::fd::{AsRawFd, BorrowedFd};

#[cfg(any(test, target_os = "linux"))]
mod linux;
#[cfg(any(test, target_os = "macos"))]
mod macos;

/// Native UUID namespaces, not host, mount, device, or statfs identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageFamily {
    Ext,
    Xfs,
    Btrfs,
    Apfs,
}

/// A qualified 16-byte native filesystem UUID in its filesystem family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalStorageKey {
    family: StorageFamily,
    uuid: [u8; 16],
}

impl PhysicalStorageKey {
    /// Qualify the actual held FD's native storage domain, independently of
    /// export handles, object coordinates, mounted-view equivalence or ancestry.
    /// Never borrow a native parent's UUID for a translated/network backend.
    ///
    /// Unsupported backends, queries, descriptor modes, denied access and
    /// incomplete/invalid UUID responses return `Ok(None)` (unknown). Genuine
    /// I/O and bad-descriptor errors propagate. Linux O_PATH cannot perform the
    /// native UUID ioctls; use a readable FD rather than reopening a pathname.
    pub fn from_fd(fd: BorrowedFd<'_>) -> Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        {
            linux::storage_key(fd)
        }
        #[cfg(target_os = "macos")]
        {
            macos::storage_key(fd)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = fd;
            Ok(None)
        }
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn new(family: StorageFamily, uuid: [u8; 16]) -> Option<Self> {
        (uuid != [0; 16]).then_some(Self { family, uuid })
    }

    pub fn family(&self) -> StorageFamily {
        self.family
    }

    pub fn uuid(&self) -> &[u8; 16] {
        &self.uuid
    }
}

/// Numeric native coordinates, independent of host byte order and mount IDs.
/// Equality is potential object sameness, not original binding validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CanonicalObjectKey {
    storage: PhysicalStorageKey,
    scope: u64,
    inode: u64,
}

impl CanonicalObjectKey {
    pub fn storage(&self) -> PhysicalStorageKey {
        self.storage
    }

    /// Btrfs subvolume/root ID; zero for the other qualified families.
    /// Unequal scopes do not prove independent subtrees.
    pub fn scope(&self) -> u64 {
        self.scope
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }
}

/// Maps ONLY the exact local key24 domain qualified through a held native FD.
/// A mount or subvolume transition needs its own FD-native qualification.
#[derive(Clone, Copy, Debug)]
pub struct QualifiedLocalView {
    storage: PhysicalStorageKey,
    local_domain: [u8; 24],
    scope: u64,
}

impl QualifiedLocalView {
    /// Compose native storage membership with the held FD's exact local object
    /// domain. This stricter query may return `None` even when
    /// [`PhysicalStorageKey::from_fd`] qualifies storage: an unsupported object
    /// coordinate or mixed APFS view must not erase independent storage proof.
    /// Unknown evidence returns `Ok(None)`; genuine I/O errors propagate.
    pub fn from_fd(fd: BorrowedFd<'_>) -> Result<Option<Self>> {
        let Some(storage) = PhysicalStorageKey::from_fd(fd)? else {
            return Ok(None);
        };
        let key = match object_key(fd.as_raw_fd(), None) {
            Ok(Some(key)) => key,
            Ok(None) => return Ok(None),
            Err(super::RootedFsError::Io(ref error)) if unsupported(error) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Self::from_native(storage, key))
    }

    fn from_native(storage: PhysicalStorageKey, key: NativeObjectKey) -> Option<Self> {
        let domain: [u8; 24] = key.0[..24].try_into().ok()?;
        let family = match &domain[..4] {
            b"extN" => StorageFamily::Ext,
            b"xfs\0" => StorageFamily::Xfs,
            b"btrf" => StorageFamily::Btrfs,
            b"apfs" => StorageFamily::Apfs,
            _ => return None,
        };
        if storage.family != family {
            return None;
        }
        let scope = match storage.family {
            StorageFamily::Ext | StorageFamily::Xfs | StorageFamily::Btrfs => {
                let mount = u64::from_ne_bytes(domain[4..12].try_into().ok()?);
                let root = u64::from_ne_bytes(domain[12..20].try_into().ok()?);
                if mount == 0
                    || domain[20..24] != [0; 4]
                    || (storage.family == StorageFamily::Btrfs) != (root != 0)
                {
                    return None;
                }
                root
            }
            StorageFamily::Apfs => {
                // RETURN_REALDEV's physical FSID must equal the actual FD's
                // mounted FSID. A logical volume-group FILEID must not borrow
                // a physical volume's UUID qualification.
                if domain[8..16] == [0; 8] || domain[8..16] != domain[16..24] {
                    return None;
                }
                0
            }
        };
        let view = Self {
            storage,
            local_domain: domain,
            scope,
        };
        view.canonicalize(&key.0)?;
        Some(view)
    }

    /// Input must be an already observed/authenticated native object key.
    /// This mapping does not authenticate arbitrary caller-supplied bytes.
    pub fn canonicalize(&self, key: &[u8; 32]) -> Option<CanonicalObjectKey> {
        if key[..24] != self.local_domain {
            return None;
        }
        let inode = u64::from_ne_bytes(key[24..].try_into().ok()?);
        (inode != 0).then_some(CanonicalObjectKey {
            storage: self.storage,
            scope: self.scope,
            inode,
        })
    }
}

fn unsupported(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENOTTY
                | libc::EOPNOTSUPP
                | libc::ENOSYS
                | libc::EINVAL
                | libc::EPERM
                | libc::EACCES
        )
    )
}

#[cfg(test)]
mod tests;
