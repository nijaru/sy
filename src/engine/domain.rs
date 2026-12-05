use std::borrow::Borrow;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// What actually happened to an observed deletion candidate. Retention is not
/// a confirmed removal, and absence need not have been caused by this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RemovalOutcome {
    Removed,
    AlreadyAbsent,
    RetainedNonempty,
}

/// A canonical, non-empty path relative to an endpoint root.
///
/// This type prevents absolute paths and lexical traversal from entering the
/// engine. Endpoint implementations still own secure rooted resolution; this
/// invariant is not a substitute for directory-FD/openat-style confinement.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelativePath(PathBuf);

impl RelativePath {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, InvalidRelativePath> {
        let path = path.into();
        validate_relative_path(&path)?;
        Ok(Self(path))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    pub fn parent(&self) -> Option<Self> {
        let parent = self.0.parent()?;
        if parent.as_os_str().is_empty() {
            None
        } else {
            Some(Self(parent.to_path_buf()))
        }
    }
}

impl fmt::Debug for RelativePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("RelativePath")
            .field(&self.0)
            .finish()
    }
}

impl fmt::Display for RelativePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(formatter)
    }
}

impl AsRef<Path> for RelativePath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl Borrow<Path> for RelativePath {
    fn borrow(&self) -> &Path {
        self.as_path()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRelativePath {
    #[error("relative path is empty")]
    Empty,
    #[error("relative path contains an absolute/root component")]
    Absolute,
    #[error("relative path contains a parent-directory component")]
    ParentTraversal,
    #[error("relative path contains a current-directory component")]
    CurrentDirectory,
    #[error("relative path contains an unsupported platform prefix")]
    Prefix,
}

fn validate_relative_path(path: &Path) -> Result<(), InvalidRelativePath> {
    if path.as_os_str().is_empty() {
        return Err(InvalidRelativePath::Empty);
    }

    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::ParentDir => return Err(InvalidRelativePath::ParentTraversal),
            Component::CurDir => return Err(InvalidRelativePath::CurrentDirectory),
            Component::RootDir => return Err(InvalidRelativePath::Absolute),
            Component::Prefix(_) => return Err(InvalidRelativePath::Prefix),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    seconds: i64,
    nanoseconds: u32,
}

impl Timestamp {
    pub const UNIX_EPOCH: Self = Self {
        seconds: 0,
        nanoseconds: 0,
    };

    pub fn new(seconds: i64, nanoseconds: u32) -> Result<Self, InvalidTimestamp> {
        if nanoseconds >= 1_000_000_000 {
            return Err(InvalidTimestamp { nanoseconds });
        }
        Ok(Self {
            seconds,
            nanoseconds,
        })
    }

    pub fn from_system_time(time: std::time::SystemTime) -> Option<Self> {
        let (seconds, nanoseconds) = match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => (i128::from(duration.as_secs()), duration.subsec_nanos()),
            Err(before) => {
                let duration = before.duration();
                let seconds = -i128::from(duration.as_secs());
                if duration.subsec_nanos() == 0 {
                    (seconds, 0)
                } else {
                    (seconds - 1, 1_000_000_000 - duration.subsec_nanos())
                }
            }
        };
        Some(Self {
            seconds: i64::try_from(seconds).ok()?,
            nanoseconds,
        })
    }

    pub fn to_system_time(self) -> Option<std::time::SystemTime> {
        if self.seconds >= 0 {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
                u64::try_from(self.seconds).ok()?,
                self.nanoseconds,
            ))
        } else {
            let delta = std::time::Duration::from_secs(self.seconds.unsigned_abs())
                .checked_sub(std::time::Duration::from_nanos(u64::from(self.nanoseconds)))?;
            std::time::UNIX_EPOCH.checked_sub(delta)
        }
    }

    pub const fn seconds(self) -> i64 {
        self.seconds
    }

    pub const fn nanoseconds(self) -> u32 {
        self.nanoseconds
    }
}

impl serde::Serialize for Timestamp {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&(self.seconds, self.nanoseconds), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Timestamp {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (seconds, nanoseconds) = serde::Deserialize::deserialize(deserializer)?;
        Self::new(seconds, nanoseconds).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("timestamp nanoseconds must be below 1,000,000,000, got {nanoseconds}")]
pub struct InvalidTimestamp {
    nanoseconds: u32,
}

/// Opaque endpoint-owned identity for detecting scan/open/commit races.
///
/// The engine compares identity bytes for equality but does not interpret them.
/// A local endpoint can derive them from stable stat fields; a remote endpoint
/// can issue a server-side token and validate it again when opening a file.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntryIdentity {
    bytes: [u8; 32],
    // Scan-only sentinel, disjoint from all endpoint-issued identities.
    protected: bool,
}

impl EntryIdentity {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self {
            bytes,
            protected: false,
        }
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

impl fmt::Debug for EntryIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EntryIdentity(<opaque>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
}

/// Lean metadata required for ordered reconciliation.
///
/// Expensive preservation data such as xattrs, ACLs, sparse extents, and block
/// signatures deliberately do not live here. Those are requested on demand
/// after reconciliation/planning says they are needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: RelativePath,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Timestamp,
    pub unix_mode: Option<u32>,
    pub symlink_target: Option<PathBuf>,
    pub identity: Option<EntryIdentity>,
    pub hardlink_group: Option<EntryIdentity>,
}

impl Entry {
    pub fn file(path: RelativePath, size: u64, modified: Timestamp) -> Self {
        Self {
            path,
            kind: EntryKind::File,
            size,
            modified,
            unix_mode: None,
            symlink_target: None,
            identity: None,
            hardlink_group: None,
        }
    }

    pub fn directory(path: RelativePath, modified: Timestamp) -> Self {
        Self {
            path,
            kind: EntryKind::Directory,
            size: 0,
            modified,
            unix_mode: None,
            symlink_target: None,
            identity: None,
            hardlink_group: None,
        }
    }

    pub fn symlink(path: RelativePath, target: PathBuf, modified: Timestamp) -> Self {
        Self {
            path,
            kind: EntryKind::Symlink,
            size: 0,
            modified,
            unix_mode: None,
            symlink_target: Some(target),
            identity: None,
            hardlink_group: None,
        }
    }

    /// A scan observation used only to protect a pruned name in reconciliation.
    pub(crate) fn protected(path: RelativePath, kind: EntryKind) -> Self {
        let mut entry = Self::file(path, 0, Timestamp::UNIX_EPOCH);
        entry.kind = kind;
        entry.identity = Some(EntryIdentity {
            bytes: [0; 32],
            protected: true,
        });
        entry
    }

    pub fn is_protected(&self) -> bool {
        self.identity.is_some_and(|identity| identity.protected)
    }

    pub const fn is_file(&self) -> bool {
        matches!(self.kind, EntryKind::File)
    }

    pub const fn is_directory(&self) -> bool {
        matches!(self.kind, EntryKind::Directory)
    }

    pub const fn is_symlink(&self) -> bool {
        matches!(self.kind, EntryKind::Symlink)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Filtered,
    ExistingOnly,
    MissingDestination,
    DestinationNewer,
}

/// The actual comparison performed for one unchanged regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentComparison {
    Unverified,
    Blake3,
}

/// Semantic namespace observed by a synchronization. Endpoint roots are
/// operational handles, not an implicit authorization to synchronize siblings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SyncScope {
    #[default]
    Tree,
    SelectedLeaf {
        source: RelativePath,
        destination: RelativePath,
    },
}

/// Semantic result of reconciliation. No byte-transfer strategy appears here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOp {
    Create {
        source: Entry,
        destination_path: RelativePath,
    },
    Update {
        source: Entry,
        destination: Entry,
    },
    Replace {
        source: Entry,
        destination: Entry,
    },
    Metadata {
        source: Entry,
        destination: Entry,
    },
    /// Change the name of a matched regular file in place, preserving OLD.
    Respell {
        source: Entry,
        destination: Entry,
        desired_path: RelativePath,
    },
    Unchanged {
        source: Entry,
        destination: Entry,
        comparison: ContentComparison,
    },
    Skip {
        source: Entry,
        reason: SkipReason,
    },
}

impl SyncOp {
    pub fn source(&self) -> &Entry {
        match self {
            Self::Create { source, .. }
            | Self::Update { source, .. }
            | Self::Replace { source, .. }
            | Self::Metadata { source, .. }
            | Self::Respell { source, .. }
            | Self::Unchanged { source, .. }
            | Self::Skip { source, .. } => source,
        }
    }

    /// Physical destination effect address (or the source address for a skip).
    pub fn path(&self) -> &RelativePath {
        match self {
            Self::Create {
                destination_path, ..
            } => destination_path,
            Self::Update { destination, .. }
            | Self::Replace { destination, .. }
            | Self::Metadata { destination, .. }
            | Self::Respell { destination, .. }
            | Self::Unchanged { destination, .. } => &destination.path,
            Self::Skip { source, .. } => &source.path,
        }
    }
}

/// Converts platform path bytes without requiring UTF-8. This helper is kept at
/// the domain boundary because protocol and endpoint adapters both need the
/// exact same path semantics.
#[cfg(unix)]
pub fn os_str_bytes(value: &OsStr) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_reject_escape_components() {
        assert_eq!(RelativePath::new(""), Err(InvalidRelativePath::Empty));
        assert_eq!(
            RelativePath::new("../file"),
            Err(InvalidRelativePath::ParentTraversal)
        );
        assert_eq!(
            RelativePath::new("dir/../file"),
            Err(InvalidRelativePath::ParentTraversal)
        );
        assert_eq!(
            RelativePath::new("./file"),
            Err(InvalidRelativePath::CurrentDirectory)
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_paths_preserve_non_utf8_names() {
        use std::os::unix::ffi::OsStringExt;

        let raw = std::ffi::OsString::from_vec(vec![b'f', 0x80, b'o']);
        let path = RelativePath::new(PathBuf::from(raw)).unwrap();
        assert_eq!(os_str_bytes(path.as_path().as_os_str()), [b'f', 0x80, b'o']);
    }

    #[test]
    fn timestamp_validates_fraction() {
        assert_eq!(
            Timestamp::new(1, 1_000_000_000),
            Err(InvalidTimestamp {
                nanoseconds: 1_000_000_000
            })
        );
        assert_eq!(Timestamp::new(-1, 999_999_999).unwrap().seconds(), -1);
    }

    #[test]
    fn system_time_conversion_preserves_signed_fraction_and_native_limits() {
        let before = std::time::UNIX_EPOCH
            .checked_sub(std::time::Duration::from_nanos(1))
            .unwrap();
        assert_eq!(
            Timestamp::from_system_time(before),
            Some(Timestamp::new(-1, 999_999_999).unwrap())
        );
        for seconds in [i64::MIN, -123, -1, 0, 1, 123, i64::MAX] {
            for nanos in [0, 1, 999_999_999] {
                let timestamp = Timestamp::new(seconds, nanos).unwrap();
                if let Some(native) = timestamp.to_system_time() {
                    assert_eq!(Timestamp::from_system_time(native), Some(timestamp));
                }
            }
        }
    }

    #[test]
    fn sync_operation_exposes_semantic_path() {
        let path = RelativePath::new("file").unwrap();
        let entry = Entry::file(path.clone(), 4, Timestamp::UNIX_EPOCH);
        let operation = SyncOp::Create {
            source: entry,
            destination_path: path.clone(),
        };
        assert_eq!(operation.path(), &path);
    }
}
