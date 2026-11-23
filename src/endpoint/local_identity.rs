use sy::engine::domain::{EntryIdentity, EntryKind};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// Build the opaque identity used to detect scan/open races for local entries.
///
/// The token deliberately includes metadata that changes when a regular file is
/// replaced or modified. Callers that opened the file securely should compute
/// the token from that opened handle's metadata rather than re-resolving a path.
///
/// For directories, the token includes device, inode, and mode, but deliberately
/// excludes child-modified timestamps (`mtime`/`ctime`) and size so that
/// delete-replay can validate the destination directory inode has not been
/// replaced even after unlinking children updates its timestamps.
#[cfg(unix)]
pub(crate) fn metadata_identity(
    metadata: &std::fs::Metadata,
    kind: EntryKind,
) -> Option<EntryIdentity> {
    Some(if kind == EntryKind::Directory {
        directory_identity(metadata.dev(), metadata.ino(), metadata.mode())
    } else {
        FileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
            links: metadata.nlink(),
            size: metadata.len(),
            mode: metadata.mode(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
        .token(kind)
    })
}

#[cfg(unix)]
fn directory_identity(dev: u64, ino: u64, mode: u32) -> EntryIdentity {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sy-entry-identity-v2\0");
    hasher.update(&dev.to_le_bytes());
    hasher.update(&ino.to_le_bytes());
    hasher.update(&mode.to_le_bytes());
    hasher.update(&[entry_kind_tag(EntryKind::Directory)]);
    EntryIdentity::from_bytes(*hasher.finalize().as_bytes())
}

/// Compare identically sourced metadata without hashing it. Token generation
/// uses these same fields when crossing the scan/operation boundary.
#[cfg(unix)]
#[derive(PartialEq, Eq)]
pub(crate) struct FileIdentity {
    dev: u64,
    ino: u64,
    links: u64,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl FileIdentity {
    #[allow(clippy::unnecessary_cast)] // libc widths differ by platform.
    pub(crate) fn from_stat(stat: &libc::stat) -> Option<Self> {
        Some(Self {
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u64,
            links: stat.st_nlink as u64,
            size: u64::try_from(stat.st_size).ok()?,
            mode: stat.st_mode as u32,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
        })
    }

    pub(crate) fn token(&self, kind: EntryKind) -> EntryIdentity {
        debug_assert_ne!(kind, EntryKind::Directory);
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"sy-entry-identity-v2\0");
        hasher.update(&self.dev.to_le_bytes());
        hasher.update(&self.ino.to_le_bytes());
        hasher.update(&self.links.to_le_bytes());
        hasher.update(&self.size.to_le_bytes());
        hasher.update(&self.mode.to_le_bytes());
        hasher.update(&self.modified.0.to_le_bytes());
        hasher.update(&self.modified.1.to_le_bytes());
        hasher.update(&self.changed.0.to_le_bytes());
        hasher.update(&self.changed.1.to_le_bytes());
        hasher.update(&[entry_kind_tag(kind)]);
        EntryIdentity::from_bytes(*hasher.finalize().as_bytes())
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // libc widths differ by platform.
pub(crate) fn stat_identity(stat: &libc::stat, kind: EntryKind) -> Option<EntryIdentity> {
    Some(if kind == EntryKind::Directory {
        directory_identity(stat.st_dev as u64, stat.st_ino as u64, stat.st_mode as u32)
    } else {
        FileIdentity::from_stat(stat)?.token(kind)
    })
}

#[cfg(not(unix))]
pub(crate) fn metadata_identity(
    _metadata: &std::fs::Metadata,
    _kind: EntryKind,
) -> Option<EntryIdentity> {
    // A robust Windows identity should use a file ID from an opened handle, not
    // a best-effort size/time fingerprint. Until that endpoint implementation is
    // added, do not advertise a token with stronger semantics than it has.
    None
}

/// Identity of an observed entry, deriving the kind from the metadata itself.
///
/// Race checks compare whole tokens, so the kind tag must describe what was
/// actually observed (a replaced symlink vs file must not compare equal).
pub(crate) fn identity_for_metadata(metadata: &std::fs::Metadata) -> Option<EntryIdentity> {
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Symlink
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    metadata_identity(metadata, kind)
}

#[cfg(not(unix))]
pub(crate) fn stat_identity(_stat: &(), _kind: EntryKind) -> Option<EntryIdentity> {
    None
}

#[cfg(unix)]
const fn entry_kind_tag(kind: EntryKind) -> u8 {
    match kind {
        EntryKind::File => 1,
        EntryKind::Directory => 2,
        EntryKind::Symlink => 3,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_stat_identity_agree() {
        let temp = tempfile::TempDir::new().unwrap();
        let file_path = temp.path().join("file");
        std::fs::write(&file_path, b"test content").unwrap();

        let metadata = std::fs::symlink_metadata(&file_path).unwrap();
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let c_path = std::ffi::CString::new(file_path.as_os_str().as_encoded_bytes()).unwrap();
        let ret = unsafe { libc::lstat(c_path.as_ptr(), stat.as_mut_ptr()) };
        assert_eq!(ret, 0);
        let stat = unsafe { stat.assume_init() };

        let from_meta = metadata_identity(&metadata, EntryKind::File).unwrap();
        let from_stat = stat_identity(&stat, EntryKind::File).unwrap();
        assert_eq!(from_meta, from_stat);

        let dir_metadata = std::fs::symlink_metadata(temp.path()).unwrap();
        let mut dir_stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let dir_c_path =
            std::ffi::CString::new(temp.path().as_os_str().as_encoded_bytes()).unwrap();
        let ret = unsafe { libc::lstat(dir_c_path.as_ptr(), dir_stat.as_mut_ptr()) };
        assert_eq!(ret, 0);
        let dir_stat = unsafe { dir_stat.assume_init() };

        let dir_from_meta = metadata_identity(&dir_metadata, EntryKind::Directory).unwrap();
        let dir_from_stat = stat_identity(&dir_stat, EntryKind::Directory).unwrap();
        assert_eq!(dir_from_meta, dir_from_stat);
    }
}
