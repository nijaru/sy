//! SOURCE observation identity, distinct from strict destination/IO identity.
//!
//! An inode's link bookkeeping is not its byte or preservation version. A
//! distinct destination hardlink can be retired without changing this token.
//! Actual reads additionally need a strict opened-FD window; this token alone
//! is neither a snapshot nor permission to ignore changes during those reads.
use crate::engine::domain::{EntryIdentity, EntryKind};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(unix)]
struct State {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    flags: u32,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

#[cfg(unix)]
impl State {
    fn identity(self, kind: EntryKind) -> EntryIdentity {
        let mut hash = blake3::Hasher::new();
        hash.update(b"sy/source-semantic-identity/v1\0");
        hash.update(&self.device.to_le_bytes());
        hash.update(&self.inode.to_le_bytes());
        hash.update(&self.mode.to_le_bytes());
        hash.update(&self.uid.to_le_bytes());
        hash.update(&self.gid.to_le_bytes());
        hash.update(&self.flags.to_le_bytes());
        hash.update(&[match kind {
            EntryKind::File => 1,
            EntryKind::Directory => 2,
            EntryKind::Symlink => 3,
        }]);
        // Child changes do not replace a directory binding. Its requested
        // timestamps are observed separately, not used as subtree immutability.
        if kind != EntryKind::Directory {
            hash.update(&self.size.to_le_bytes());
            hash.update(&self.mtime.to_le_bytes());
            hash.update(&self.mtime_nsec.to_le_bytes());
        }
        EntryIdentity::from_bytes(*hash.finalize().as_bytes())
    }
}

#[cfg(unix)]
pub(crate) fn metadata_identity(
    metadata: &std::fs::Metadata,
    kind: EntryKind,
) -> Option<EntryIdentity> {
    Some(
        State {
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            #[cfg(target_os = "macos")]
            flags: std::os::macos::fs::MetadataExt::st_flags(metadata),
            #[cfg(not(target_os = "macos"))]
            flags: 0,
            size: metadata.len(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
        }
        .identity(kind),
    )
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // Native libc widths differ by platform.
pub(crate) fn stat_identity(stat: &libc::stat, kind: EntryKind) -> Option<EntryIdentity> {
    Some(
        State {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            mode: stat.st_mode as u32,
            uid: stat.st_uid as u32,
            gid: stat.st_gid as u32,
            #[cfg(target_os = "macos")]
            flags: stat.st_flags,
            #[cfg(not(target_os = "macos"))]
            flags: 0,
            size: u64::try_from(stat.st_size).ok()?,
            mtime: stat.st_mtime as i64,
            mtime_nsec: stat.st_mtime_nsec as i64,
        }
        .identity(kind),
    )
}

#[cfg(not(unix))]
pub(crate) fn metadata_identity(
    _metadata: &std::fs::Metadata,
    _kind: EntryKind,
) -> Option<EntryIdentity> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn stat(file: &std::fs::File) -> libc::stat {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: the FD is held and stat has writable storage for one result.
        assert_eq!(
            unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) },
            0
        );
        // SAFETY: reserved fields were zeroed; fstat initialized the result fields.
        unsafe { stat.assume_init() }
    }

    #[test]
    fn native_adapters_agree_and_keep_destination_tokens_distinct() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"data").unwrap();
        for (path, kind) in [
            (path.as_path(), EntryKind::File),
            (root.path(), EntryKind::Directory),
        ] {
            let file = std::fs::File::open(path).unwrap();
            let metadata = file.metadata().unwrap();
            assert_eq!(
                metadata_identity(&metadata, kind),
                stat_identity(&stat(&file), kind)
            );
            assert_ne!(
                metadata_identity(&metadata, kind),
                crate::endpoint::local_identity::metadata_identity(&metadata, kind)
            );
        }
    }

    #[test]
    fn link_bookkeeping_does_not_change_source_observation() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let alias = root.path().join("alias");
        std::fs::write(&source, b"source bytes").unwrap();
        let before = std::fs::metadata(&source).unwrap();
        std::fs::hard_link(&source, &alias).unwrap();
        let linked = std::fs::metadata(&source).unwrap();
        assert_eq!(
            metadata_identity(&before, EntryKind::File),
            metadata_identity(&linked, EntryKind::File)
        );
        assert_ne!(
            crate::endpoint::local_identity::metadata_identity(&before, EntryKind::File),
            crate::endpoint::local_identity::metadata_identity(&linked, EntryKind::File)
        );
        std::fs::remove_file(alias).unwrap();
        let retired = std::fs::metadata(&source).unwrap();
        assert_eq!(
            metadata_identity(&before, EntryKind::File),
            metadata_identity(&retired, EntryKind::File)
        );
        assert_eq!(std::fs::read(source).unwrap(), b"source bytes");
    }

    #[test]
    fn data_and_preservation_fields_remain_part_of_the_observation() {
        let root = tempfile::tempdir().unwrap();
        let file = tempfile::tempfile_in(root.path()).unwrap();
        let before = stat(&file);
        let original = stat_identity(&before, EntryKind::File);
        for mutate in [
            |s: &mut libc::stat| s.st_size += 1,
            |s: &mut libc::stat| s.st_mtime += 1,
            |s: &mut libc::stat| s.st_mtime_nsec += 1,
            |s: &mut libc::stat| s.st_mode ^= 0o100,
            |s: &mut libc::stat| s.st_uid += 1,
            |s: &mut libc::stat| s.st_gid += 1,
            |s: &mut libc::stat| s.st_ino += 1,
        ] {
            let mut after = before;
            mutate(&mut after);
            assert_ne!(stat_identity(&after, EntryKind::File), original);
        }
        let mut bookkeeping = before;
        bookkeeping.st_nlink += 1;
        bookkeeping.st_ctime += 1;
        bookkeeping.st_ctime_nsec += 1;
        assert_eq!(stat_identity(&bookkeeping, EntryKind::File), original);
    }
}
