#[cfg(all(unix, feature = "acl"))]
mod acl_state;
#[cfg(unix)]
pub(crate) mod dir_pins;
mod directory;
#[cfg(unix)]
mod namespace;
#[cfg(not(unix))]
#[path = "rooted_fs/namespace/unsupported.rs"]
mod namespace;
#[cfg(unix)]
pub use crate::fs_util::namespace::DestinationMountPolicy;
pub use namespace::DestinationNamespace;
mod file_metadata;
pub(crate) use file_metadata::MetadataObservation;
mod metadata;
mod metadata_io;
#[cfg(all(unix, feature = "acl"))]
use acl_state::{acl_matches_fd, apply_acl_fd, desired_acl_entries, read_acl_entries_fd};
mod group;
#[cfg(unix)]
mod group_links;
pub(crate) use group::{RootedFinalizedGroup, RootedStagedGroup};
pub mod backup;
#[cfg(unix)]
pub(crate) mod batch;
#[cfg(unix)]
pub(crate) mod fresh_copy;
#[cfg(all(test, unix))]
mod group_tests;
pub mod operand;
mod publication;
mod retained_metadata;
#[cfg(unix)]
mod source_access;
mod source_policy;
pub(crate) mod source_read;
#[cfg(target_os = "macos")]
mod spelling;
mod staged_file;
mod staging;
#[cfg(unix)]
mod staging_directory;
#[cfg(unix)]
use staging_directory::{
    create_private_destination_dir_at, create_private_staging_dir_at, next_temp_name,
    remove_owned_staging_dir_at, verify_staging_file_group,
};
#[cfg(unix)]
mod sys;
#[cfg(unix)]
use sys::*;
mod symlink;
mod transaction;
#[cfg(unix)]
use symlink::open_symlink_at;
#[cfg(all(test, unix))]
pub(crate) mod test_source;
pub use publication::{PublishedEntryProof, PublishedFileProof, RootedPublishedFile};
#[cfg(unix)]
use staging::OwnedStagingEntry;
use staging::VerifiedObservation;
#[cfg(unix)]
mod retirement;
pub(crate) use metadata::MetadataPreservation;
#[cfg(unix)]
use retirement::{OldDestinationObservation, RetirementLineage, RetirementStep};
#[cfg(all(test, unix))]
mod metadata_tests;
#[cfg(all(test, unix))]
mod mutation_tests;
#[cfg(all(test, unix))]
mod retirement_tests;
#[cfg(unix)]
mod scan;
#[cfg(all(test, unix))]
mod source_metadata_tests;
#[cfg(all(test, unix))]
mod staging_tests;
pub(crate) use directory::DirectoryAccess;
pub use directory::{DirectoryPreservation, DirectoryPreservationRequest};

#[cfg(all(target_os = "linux", feature = "acl"))]
mod acl_linux;
#[cfg(all(target_os = "macos", feature = "acl"))]
mod acl_macos;

use crate::endpoint::publication::PublicationAdmission;
#[cfg(unix)]
use crate::endpoint::publication::{AdmissionError, PublicationPermit};
use crate::endpoint::ExpectedDestination;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, RemovalOutcome, Timestamp};
use bounded_xattrs::read_from_file as read_xattrs_from_file;
mod bounded_xattrs;

use std::ffi::OsString;
use std::fs::File;
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use std::ffi::{CString, OsStr};
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
#[cfg(unix)]
const TEMP_CREATE_ATTEMPTS: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum RootedFsError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("destination entry changed between observation and mutation for {0}")]
    DestinationChanged(PathBuf),

    #[error("destination directory {path} is not writable for planned child changes: {source}")]
    DestinationDirectoryUnwritable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{source}. Use --exclude='._*' to skip macOS AppleDouble sidecars")]
    AppleDoubleChanged {
        #[source]
        source: Box<RootedFsError>,
    },

    #[error("backup source changed between observation and copy for {0}")]
    CopySourceChanged(PathBuf),

    #[error("source changed between observation and preservation read for {0}")]
    SourceMetadataChanged(PathBuf),

    #[error("backup destination aliases its source: {0}")]
    BackupAliasesSource(PathBuf),

    #[error("backup address reaches a different native spelling: {0}")]
    BackupAddressAlias(PathBuf),

    #[error(
        "hardlink group is empty or a member publication failed; no finalized proof is available"
    )]
    IncompleteStagedGroup,

    #[error("hardlink group partially committed {committed_members} member(s); publication at {path} failed: {source}")]
    PartialGroupPublication {
        path: PathBuf,
        committed_members: u64,
        #[source]
        source: Box<RootedFsError>,
    },

    #[error("hardlink group member count exhausted")]
    StagedGroupCountExhausted,

    #[error("in-place metadata update refused for shared regular file {path} ({links} links); group-aware staged replacement is required")]
    SharedFileMetadata { path: PathBuf, links: u64 },

    #[error("directory mutation requires an observed finalization request")]
    UnobservedDirectoryMutation,

    #[error("original root operator binding changed after acquisition: {0}")]
    RootChanged(PathBuf),

    #[error("original source binding changed: {0}")]
    SourceBindingChanged(PathBuf),

    #[error("source link following has no confined resolution authority: {0}")]
    SourceFollowUnsupported(PathBuf),

    #[error("cannot follow directory symlink {0} inside the source tree; only regular-file targets are supported")]
    SourceFollowDirectory(PathBuf),

    #[error("source work cut off by an already detected native source race")]
    SourceRaceCutoff,

    #[error("source run is terminal")]
    SourceRunTerminal,

    #[error("local SOURCE requires a held operand captured at initial acquisition")]
    SourceOperatorUncaptured,

    #[error("in-place metadata update refused for a shared symlink: {0}")]
    SharedSymlinkMetadata(PathBuf),

    #[error("overlapping local source and destination operands: {0}")]
    OverlappingLocalRoots(PathBuf),

    #[error("destination namespace catalogue is terminal")]
    NamespaceCatalogueTerminal,

    #[error("destination namespace qualification is not sealed")]
    NamespaceUnsealed,
    #[error("staged group link ownership is uncertain; retain private artifacts")]
    GroupLinkOwnershipUncertain,

    #[error("destination directory has no original namespace qualification: {0}")]
    NamespaceUnqualified(PathBuf),
    #[error("original backup root acquisition failed: {0}")]
    BackupRootCapture(#[source] Arc<RootedFsError>),

    #[error("destination was committed at {path}, but its parent no longer matches the rooted path: {reason}")]
    CommittedParentChanged { path: PathBuf, reason: String },

    #[error("destination was committed at {path}, but required finalization failed: {reason}")]
    CommittedFinalizationFailed { path: PathBuf, reason: String },

    #[error("destination was deleted at {path}, but required finalization failed: {reason}")]
    DeletionCommittedFinalizationFailed { path: PathBuf, reason: String },

    #[error("cannot safely retire shared entry {0}: no surviving hardlink could be verified within the rooted search")]
    RetirementWitnessUnavailable(PathBuf),

    #[error("surviving hardlink changed during retirement: {0}")]
    RetirementWitnessChanged(PathBuf),

    #[error("SOURCE name {path} was unlinked, but required finalization failed: {source}")]
    SourceUnlinkCommitted {
        path: PathBuf,
        #[source]
        source: Box<RootedFsError>,
    },

    #[error("rooted filesystem path must contain only normal relative components")]
    InvalidRelativePath,

    #[error("filesystem path contains a NUL byte")]
    PathContainsNul,

    #[error("rooted file is not a regular file: {0}")]
    NotRegularFile(PathBuf),

    #[error("rooted entry kind mismatch for {path}: expected {expected:?}")]
    EntryKindMismatch { path: PathBuf, expected: EntryKind },

    #[error("symlink permissions are not a mutable portable property")]
    UnsupportedSymlinkMode,

    #[error("timestamp seconds are not representable by this platform")]
    TimestampOutOfRange,

    #[error("extended attributes exceed the bounded set size: {len} bytes (maximum {max})")]
    XattrSetTooLarge { len: usize, max: usize },

    #[error("extended attribute count {count} exceeds maximum {max}")]
    XattrTooManyEntries { count: usize, max: usize },

    #[error("preservation changed the staged mode: expected {expected:#o}, observed {actual:#o}")]
    PreservationModeConflict { expected: u32, actual: u32 },

    #[error("extended attributes are not preserved for symlinks")]
    UnsupportedSymlinkXattrs,

    #[error("access control lists exceed the bounded text size: {len} bytes (maximum {max})")]
    AclSetTooLarge { len: usize, max: usize },

    #[error("access control lists are not preserved for symlinks")]
    UnsupportedSymlinkAcls,

    #[error("bsd flags are not preserved for symlinks")]
    UnsupportedSymlinkBsdFlags,

    #[error("access control lists are unsupported: {0}")]
    AclUnsupported(&'static str),

    #[error("could not allocate a unique staging entry after {0} attempts")]
    StagingNameExhausted(usize),

    #[error("destination was committed at {path}, but private staging cleanup failed: {reason}")]
    CommittedCleanupPending { path: PathBuf, reason: String },

    #[error("staging directory identity changed; refusing to remove an unowned directory")]
    StagingDirectoryChanged,

    #[error(
        "cannot establish a private directory {name:?}: expected owner uid {expected_uid}, found uid {actual_uid} (mode {mode:#06o}); the directory was left untouched"
    )]
    PrivateDirectoryOwnerMismatch {
        name: PathBuf,
        expected_uid: u32,
        actual_uid: u32,
        mode: u32,
    },

    #[error("private staging entry changed at {0}; refusing publication or unowned cleanup")]
    StagingEntryChanged(PathBuf),

    #[error("outcome uncertain for {operation} at {path}: {source}")]
    NamespaceMutationUncertain {
        operation: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("destination mount cannot perform an OLD-preserving exchange at {0}")]
    MountExchangeUnsupported(PathBuf),

    #[error("staging preparation failed ({operation}) and cleanup also failed ({cleanup})")]
    StagingPreparationCleanupFailed { operation: String, cleanup: String },

    #[error("staging abort cleanup failed (file: {file:?}, directory: {directory:?})")]
    StagingAbortFailed {
        file: Option<String>,
        directory: Option<String>,
    },

    #[error("staged operation failed ({operation}) and abort also failed ({abort})")]
    StagingOperationAbortFailed { operation: String, abort: String },

    #[error("nonempty directory replacement is not authorized at {0}")]
    NonEmptyDirectoryReplacement(PathBuf),

    #[error("rooted mutation was cancelled before admission")]
    CommitCancelled,

    #[error("rooted mutation admission count exhausted")]
    CommitAdmissionExhausted,

    #[error("mutations are forbidden on a read-only session root")]
    ReadOnlyRoot,

    #[error("held-root filesystem confinement is unsupported on this platform")]
    UnsupportedPlatform,

    #[error("rooted filesystem worker failed: {0}")]
    Worker(String),
}

pub type Result<T> = std::result::Result<T, RootedFsError>;

/// Filesystem authority pinned to one opened root directory.
///
/// Peer-influenced relative paths are resolved component-by-component from the
/// held root. Parent symlinks and a symlink leaf are never followed. The root
/// path itself is operator/session-selected and is resolved exactly once when
/// this handle is opened; later renames or symlink swaps of that pathname cannot
/// redirect operations performed through the held directory descriptor.
///
/// A server session binds this authority to its mutation admission state (or
/// makes a pull source read-only). Private file/symlink staging and owned abort
/// cleanup do not publish user data; namespace commits admit only after final
/// validation. Existing-inode metadata instead admits one in-place operation:
/// failures can leave fields partially applied, with no interruption or rollback.
#[derive(Clone)]
pub struct RootedFs {
    mutation_admission: RootedMutationAdmission,
    run_admission: Option<Arc<PublicationAdmission>>,
    // Local source runs reject a divergent configured name as well as retaining
    // the FD. Negotiated remote roots instead intentionally survive relocation.
    source_path_continuity: bool,
    #[cfg(unix)]
    direct_source_address: bool,
    #[cfg(unix)]
    source: Arc<source_access::SourceState>,
    // Clones retain their run's proof; beginning another run never rebinds them.
    #[cfg(unix)]
    destination_namespace: Option<namespace::Shared>,
    #[cfg(unix)]
    destination_mirror: Option<Arc<namespace::Mirror>>,
    namespace_qualification_required: bool,
    #[cfg(unix)]
    verify_destination_address: bool,
    #[cfg(unix)]
    staging_pool: Option<Arc<staging::Pool>>,
    #[cfg(unix)]
    mount_policy: DestinationMountPolicy,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unsupported_clone_pairs: Arc<fresh_copy::ClonePairHints>,
    // Catalogue key of this held root; acquisition retains the original index.
    #[cfg(unix)]
    namespace_prefix: PathBuf,
    #[cfg(all(test, unix))]
    mutation_pause: Arc<std::sync::Mutex<Option<(usize, PublicationPause)>>>,
    #[cfg(all(test, unix))]
    file_observation_pause: Arc<std::sync::Mutex<Option<FileObservationPause>>>,
    root_path: Arc<PathBuf>,
    #[cfg(unix)]
    root_fd: Arc<OwnedFd>,
    #[cfg(unix)]
    copied_root_slot: Option<Arc<operand::CopiedRootSlot>>,
    #[cfg(unix)]
    retirement: Arc<std::sync::Mutex<RetirementLineage>>,
}

#[derive(Clone)]
enum RootedMutationAdmission {
    #[cfg(unix)]
    Unrestricted,
    Session(Arc<PublicationAdmission>),
    ReadOnly,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum RemovalAuthority {
    Source(EntryIdentity),
    Destination(Option<EntryIdentity>),
}

impl RemovalOutcome {
    /// Local callers require post-operation operator-path continuity. Remote
    /// held roots intentionally do not: relocation does not revoke their FD.
    pub(crate) fn verify_local_root(self, rooted: &RootedFs, path: &RelativePath) -> Result<()> {
        rooted.verify_root_path_blocking().map_err(|error| {
            if matches!(self, Self::Removed) {
                RootedFsError::DeletionCommittedFinalizationFailed {
                    path: path.as_path().to_path_buf(),
                    reason: error.to_string(),
                }
            } else {
                error
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HardlinkSourceState {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mode: u32,
    pub(crate) mtime: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) ctime: i64,
    pub(crate) ctime_nsec: i64,
    pub(crate) nlink: u64,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) flags: u32,
}

impl HardlinkSourceState {
    pub(crate) const ENCODED_BYTES: usize = 80;

    pub(crate) fn encode(self) -> [u8; Self::ENCODED_BYTES] {
        let mut bytes = [0; Self::ENCODED_BYTES];
        bytes[0..8].copy_from_slice(&self.dev.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.ino.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.size.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.mode.to_le_bytes());
        bytes[28..36].copy_from_slice(&self.mtime.to_le_bytes());
        bytes[36..44].copy_from_slice(&self.mtime_nsec.to_le_bytes());
        bytes[44..52].copy_from_slice(&self.ctime.to_le_bytes());
        bytes[52..60].copy_from_slice(&self.ctime_nsec.to_le_bytes());
        bytes[60..68].copy_from_slice(&self.nlink.to_le_bytes());
        bytes[68..72].copy_from_slice(&self.uid.to_le_bytes());
        bytes[72..76].copy_from_slice(&self.gid.to_le_bytes());
        bytes[76..80].copy_from_slice(&self.flags.to_le_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> std::io::Result<Self> {
        if bytes.len() != Self::ENCODED_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid hardlink source state length",
            ));
        }
        Ok(Self {
            dev: u64::from_le_bytes(bytes[0..8].try_into().map_err(|_| invalid_state())?),
            ino: u64::from_le_bytes(bytes[8..16].try_into().map_err(|_| invalid_state())?),
            size: u64::from_le_bytes(bytes[16..24].try_into().map_err(|_| invalid_state())?),
            mode: u32::from_le_bytes(bytes[24..28].try_into().map_err(|_| invalid_state())?),
            mtime: i64::from_le_bytes(bytes[28..36].try_into().map_err(|_| invalid_state())?),
            mtime_nsec: i64::from_le_bytes(bytes[36..44].try_into().map_err(|_| invalid_state())?),
            ctime: i64::from_le_bytes(bytes[44..52].try_into().map_err(|_| invalid_state())?),
            ctime_nsec: i64::from_le_bytes(bytes[52..60].try_into().map_err(|_| invalid_state())?),
            nlink: u64::from_le_bytes(bytes[60..68].try_into().map_err(|_| invalid_state())?),
            uid: u32::from_le_bytes(bytes[68..72].try_into().map_err(|_| invalid_state())?),
            gid: u32::from_le_bytes(bytes[72..76].try_into().map_err(|_| invalid_state())?),
            flags: u32::from_le_bytes(bytes[76..80].try_into().map_err(|_| invalid_state())?),
        })
    }
}

fn invalid_state() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "invalid hardlink source state",
    )
}

/// Keeps both the no-follow source handle and its namespace binding alive
/// until the backup commits. Identity checks detect races, not snapshot isolation.
#[cfg(unix)]
struct RootedCopySource<'a> {
    rooted: &'a RootedFs,
    path: &'a Path,
    parent: OwnedFd,
    leaf: OsString,
    file: File,
    expected: EntryIdentity,
}

/// A no-follow SOURCE unlink member, separate from effective DATA readers.
/// Only confirmed own unlinks can advance its native continuation state.
#[cfg(unix)]
struct SourceMember {
    parent: OwnedFd,
    leaf: OsString,
    file: File,
}

/// A client-owned OLD reader is not SOURCE catalogue authority. Retain its
/// opening parent independently; destination publication may use retirement
/// lineage, but delta signatures/COPY may never adopt another OLD description.
pub(crate) struct RootedOldFile {
    #[cfg(unix)]
    parent: OwnedFd,
    file: File,
}

impl RootedOldFile {
    pub(crate) fn file(&self) -> &File {
        &self.file
    }
}

#[cfg(unix)]
impl RootedCopySource<'_> {
    fn changed(&self) -> RootedFsError {
        backup::appledouble_conflict(
            self.path,
            RootedFsError::CopySourceChanged(self.path.to_path_buf()),
            || RootedFs::destination_mount(&self.parent),
        )
    }

    fn verify(&self) -> Result<()> {
        let actual = crate::endpoint::local_identity::identity_for_metadata(&self.file.metadata()?);
        let named = stat_at_optional(self.parent.as_raw_fd(), &self.leaf)?
            .and_then(|stat| identity_from_stat(&stat));
        let expected = self
            .rooted
            .retired_destination_identity_blocking(self.expected)?;
        if actual != Some(expected) || named != Some(expected) {
            return Err(self.changed());
        }
        let (parent, _) = self
            .rooted
            .open_parent_blocking(self.path)
            .map_err(|_| self.changed())?;
        let current = stat_fd(parent.as_raw_fd())?;
        let held = stat_fd(self.parent.as_raw_fd())?;
        if current.st_dev != held.st_dev || current.st_ino != held.st_ino {
            return Err(self.changed());
        }
        Ok(())
    }

    fn copy_to(self, rooted: &RootedFs, destination: &Path) -> Result<()> {
        self.verify()?;
        rooted.require_writable()?;
        if let Some(parent) = destination.parent() {
            rooted.ensure_directories_checked(parent, Some(destination))?;
        }
        rooted.verify_backup_address_blocking(destination)?;
        let (parent, leaf) = rooted.open_parent_blocking(destination)?;
        // Compare observations, not spellings: case/normalization aliases and
        // hardlinks must not let a backup overwrite the held source inode.
        let destination_identity =
            stat_at_optional(parent.as_raw_fd(), &leaf)?.and_then(|stat| identity_from_stat(&stat));
        if destination_identity
            == Some(
                self.rooted
                    .retired_destination_identity_blocking(self.expected)?,
            )
        {
            return Err(RootedFsError::BackupAliasesSource(
                destination.to_path_buf(),
            ));
        }

        let mut staged =
            rooted.begin_staged_path_blocking(destination, ExpectedDestination::SnapshotAtOpen)?;
        staged.namespace.backup_address = true;
        let mut prepare = || -> Result<()> {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = self.file.metadata()?;
            if crate::endpoint::local_identity::identity_for_metadata(&metadata)
                != Some(
                    self.rooted
                        .retired_destination_identity_blocking(self.expected)?,
                )
            {
                return Err(self.changed());
            }
            staged
                .namespace
                .mount
                .validate_size(destination, metadata.len())?;
            let mode = metadata.permissions().mode() & 0o7777;
            let nanos = u32::try_from(metadata.mtime_nsec())
                .map_err(|_| RootedFsError::TimestampOutOfRange)?;
            let modified = Timestamp::new(metadata.mtime(), nanos)
                .map_err(|_| RootedFsError::TimestampOutOfRange)?;
            use std::io::Read;
            let copied = std::io::copy(&mut (&self.file).take(metadata.len()), staged.file_mut())?;
            if copied != metadata.len() {
                return Err(self.changed());
            }
            staged.apply_metadata_blocking(Some(mode), Some(modified))?;
            staged.prepare_publication_blocking()?;
            // Validate the same held file and path after copying, before
            // publishing over an existing backup. The final check/rename is
            // not an atomic compare-and-swap against concurrent writers.
            self.verify()
        };
        if let Err(operation) = prepare() {
            return Err(staged
                .namespace
                .abort_file_after(&mut staged.file, operation));
        }
        staged.commit()?.finalize_blocking(None)?;
        Ok(())
    }
}

impl std::fmt::Debug for RootedFs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RootedFs")
            .field("root_path", &self.root_path)
            .finish_non_exhaustive()
    }
}

/// File staged inside a private same-filesystem directory held by descriptor.
///
/// The staging directory remains inaccessible to other users even after the
/// staged inode receives permissive final mode/ACL metadata. All namespace
/// operations stay relative to the held destination parent and staging dir.
pub struct RootedStagedFile {
    file: File,
    namespace: RootedNamespaceTransaction,
}

#[cfg(all(test, unix))]
#[derive(PartialEq, Eq)]
pub(crate) enum PublicationPausePoint {
    BeforeDestinationObservation,
    AfterDestinationObservation,
    AfterSourceBinding,
    AfterSourceValidation,
    AfterPrivateDirectoryCreation,
    AfterPrivateFileCreation,
    AfterFreshCopy,
    AfterSymlinkCreation,
    BeforeSymlinkMetadata,
    BeforeAdmission,
    AfterAdmission,
    AfterPublication,
}

#[cfg(all(test, unix))]
pub(crate) struct PublicationPause {
    pub(crate) point: PublicationPausePoint,
    pub(crate) reached: tokio::sync::oneshot::Sender<()>,
    pub(crate) resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, unix))]
struct FileObservationPause {
    reached: tokio::sync::oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

/// Owns private staging and publication independently of regular-file bytes.
/// Symlinks and files use the same expected-state, parent binding and cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamespaceDisposition {
    Owned,
    /// The native name publication succeeded, regardless of later checks.
    #[cfg(unix)]
    Published,
    /// A network error may follow a committed namespace mutation.
    #[cfg(unix)]
    Uncertain,
    /// Cleanup ownership was explicitly released; an error may retain artifacts.
    #[cfg(unix)]
    Released,
}

struct RootedNamespaceTransaction {
    #[cfg(all(test, unix))]
    publication_pause: Option<PublicationPause>,
    rooted: RootedFs,
    #[cfg(unix)]
    expected_destination: HeldDestinationExpectation,
    // Only explicit original absence plus a genuinely created staging inode
    // is independent of OLD retirement. Visible-inode aliases never qualify.
    #[cfg(unix)]
    independent_publication: bool,
    #[cfg(unix)]
    parent_fd: Arc<OwnedFd>,
    #[cfg(unix)]
    mount: crate::fs_util::namespace::MountCapabilities,
    #[cfg(unix)]
    batch_parent: Option<Arc<batch::BatchDirectory>>,
    #[cfg(unix)]
    staging_parent_fd: Arc<OwnedFd>,
    #[cfg(unix)]
    staging_dir_fd: Arc<OwnedFd>,
    #[cfg(unix)]
    staging_dir_name: OsString,
    #[cfg(unix)]
    reuse_staging_directory: bool,
    #[cfg(unix)]
    shared_staging_directory: bool,
    #[cfg(unix)]
    parent_is_setgid: bool,
    #[cfg(unix)]
    temp_name: OsString,
    #[cfg(unix)]
    destination_name: OsString,
    destination_path: PathBuf,
    #[cfg(unix)]
    retired_destination: Option<OldDestinationObservation>,
    #[cfg(unix)]
    staged: Option<OwnedStagingEntry>,
    #[cfg(unix)]
    cleanup_owned: Option<libc::stat>,
    sealed: Option<VerifiedObservation>,
    // Group aliases/anchor may already share a visible inode. Refuse cleanup
    // after foreign metadata edits and account only our verified own unlink.
    #[cfg(unix)]
    strict_cleanup: bool,
    #[cfg(unix)]
    group_links: Option<Arc<std::sync::Mutex<group_links::GroupLinks>>>,
    #[cfg(unix)]
    group_private_link: Option<group_links::PrivateLink>,
    // Backup-only spelling proof supplements SnapshotAtOpen, including late
    // same-inode case/normalization renames that identity cannot detect.
    #[cfg(unix)]
    backup_address: bool,
    disposition: NamespaceDisposition,
}

#[cfg(unix)]
fn admit_publication<'a>(
    session: Option<&'a PublicationAdmission>,
    run: Option<&'a PublicationAdmission>,
    transaction: Option<&'a PublicationAdmission>,
) -> Result<[Option<PublicationPermit<'a>>; 3]> {
    // Session, run and writer authorities each admit before any native effect.
    // These are separate atomic admissions, not a combined CAS: closure cannot
    // revoke an acquired permit; a failed later admission releases prior ones.
    // Closing a run/writer must not close or be masked by a reusable session.
    let run = run.filter(|run| !session.is_some_and(|session| std::ptr::eq(session, *run)));
    let transaction = transaction.filter(|transaction| {
        ![session, run]
            .into_iter()
            .flatten()
            .any(|other| std::ptr::eq(other, *transaction))
    });
    let admit = |admission: Option<&'a PublicationAdmission>| {
        admission
            .map(PublicationAdmission::admit)
            .transpose()
            .map_err(|error| match error {
                AdmissionError::Closed => RootedFsError::CommitCancelled,
                AdmissionError::Exhausted => RootedFsError::CommitAdmissionExhausted,
            })
    };
    Ok([admit(session)?, admit(run)?, admit(transaction)?])
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum HeldDestinationExpectation {
    Unverified,
    Absent,
    Unchanged(EntryIdentity),
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum StagingOrigin {
    Created,
    VisibleAlias,
}

impl RootedFs {
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn respell_file_blocking(
        &self,
        _old: &RelativePath,
        _desired: &RelativePath,
        _expected: EntryIdentity,
        _verify_source: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "native spelling change requires APFS",
        )
        .into())
    }

    /// Bind the namespace authority, not individual byte workers, to the same
    /// atomic admission state that the router closes before terminal notification.
    pub(crate) fn bind_session_mutations(
        &mut self,
        admission: Arc<PublicationAdmission>,
        read_only: bool,
    ) {
        // Binding a destination owner must never upgrade an existing read-only
        // SOURCE authority into mutation permission.
        self.mutation_admission =
            if read_only || matches!(self.mutation_admission, RootedMutationAdmission::ReadOnly) {
                RootedMutationAdmission::ReadOnly
            } else {
                RootedMutationAdmission::Session(admission)
            };
    }

    /// A controller cutoff must not poison a reusable transport session.
    pub(crate) fn bind_run_mutations(&mut self, admission: Arc<PublicationAdmission>) {
        self.run_admission = Some(admission);
    }

    pub(crate) fn mutation_admission(&self) -> Option<Arc<PublicationAdmission>> {
        match &self.mutation_admission {
            RootedMutationAdmission::Session(admission) => Some(Arc::clone(admission)),
            _ => None,
        }
    }

    pub(crate) fn mutation_admission_closed(&self) -> bool {
        if self
            .run_admission
            .as_ref()
            .is_some_and(|run| run.is_closed())
        {
            return true;
        }
        match &self.mutation_admission {
            RootedMutationAdmission::Session(admission) => admission.is_closed(),
            RootedMutationAdmission::ReadOnly => true,
            #[cfg(unix)]
            RootedMutationAdmission::Unrestricted => false,
        }
    }

    /// Session/endpoint destination owners must require preflight before cloning
    /// handlers. An unstarted owner then cannot mutate by omitting NamespaceBegin.
    pub fn require_namespace_qualification(&mut self) {
        self.namespace_qualification_required = true;
    }

    #[cfg(unix)]
    fn require_writable(&self) -> Result<()> {
        if matches!(self.mutation_admission, RootedMutationAdmission::ReadOnly) {
            return Err(RootedFsError::ReadOnlyRoot);
        }
        #[cfg(unix)]
        self.require_namespace_sealed()?;
        Ok(())
    }

    #[cfg(unix)]
    fn admit_mutation_blocking(&self) -> Result<[Option<PublicationPermit<'_>>; 3]> {
        self.admit_mutation_with_transaction_blocking(None)
    }

    #[cfg(unix)]
    fn admit_mutation_with_transaction_blocking<'a>(
        &'a self,
        transaction: Option<&'a PublicationAdmission>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        self.admit_writable_root_blocking(transaction)
    }

    // Observation admission retains cancellation/session ordering but grants no
    // setter or namespace authority. Callers must remain read-only afterward.
    #[cfg(unix)]
    fn admit_validated_observation_blocking<'a>(
        &'a self,
        transaction: Option<&'a PublicationAdmission>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        self.admit_writable_root_blocking(transaction)
    }

    #[cfg(unix)]
    fn admit_writable_root_blocking<'a>(
        &'a self,
        transaction: Option<&'a PublicationAdmission>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        self.require_writable()?;
        let session = match &self.mutation_admission {
            RootedMutationAdmission::Session(admission) => Some(admission.as_ref()),
            _ => None,
        };
        #[cfg(test)]
        self.pause_mutation(PublicationPausePoint::BeforeAdmission);
        let permits = admit_publication(session, self.run_admission.as_deref(), transaction)?;
        #[cfg(test)]
        self.pause_mutation(PublicationPausePoint::AfterAdmission);
        Ok(permits)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn pause_mutation_at(&self, skip: usize, pause: PublicationPause) {
        *self.mutation_pause.lock().unwrap() = Some((skip, pause));
    }

    #[cfg(all(test, unix))]
    fn pause_mutation(&self, point: PublicationPausePoint) {
        let pause = {
            let mut slot = self.mutation_pause.lock().unwrap();
            match slot.as_mut() {
                Some((skip, pause)) if pause.point == point => {
                    if *skip == 0 {
                        slot.take().map(|(_, pause)| pause)
                    } else {
                        *skip -= 1;
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause
                .resume
                .recv_timeout(std::time::Duration::from_secs(15));
        }
    }

    /// Open and pin a root directory without blocking a Tokio worker thread.
    pub async fn open(root: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || Self::open_blocking(root))
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    /// Read-only namespace rules of this held directory, not a fresh pathname
    /// lookup or a uniform profile of all descendant directories/mounts.
    pub async fn namespace_semantics(
        &self,
    ) -> Result<crate::engine::namespace::NamespaceSemantics> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let rooted = self.clone();
            tokio::task::spawn_blocking(move || {
                crate::fs_util::namespace::directory_semantics(rooted.root_fd.as_fd())
                    .map_err(RootedFsError::Io)
            })
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            Ok(crate::engine::namespace::NamespaceSemantics::UNSPECIFIED)
        }
    }

    #[cfg(test)]
    pub(crate) fn open_blocking_for_worker(root: PathBuf) -> Result<Self> {
        Self::open_blocking(root)
    }

    #[cfg(unix)]
    pub(crate) fn open_local_source_blocking(root: PathBuf) -> Result<Self> {
        let source = operand::acquire_local_source(root, true, true)?;
        match source.shape {
            operand::SourceShape::Directory { .. } => Ok(source.rooted),
            operand::SourceShape::Leaf { .. } => {
                Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into())
            }
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn next_source_run_blocking(&self) -> Result<Self> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_run_cancellation(&self) -> Result<Arc<std::sync::atomic::AtomicBool>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn retry_source_run_blocking(&self) -> Result<Self> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn retire_failed_source_run_blocking(&self, _source_race: bool) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn open_local_source_blocking(_root: PathBuf) -> Result<Self> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    pub(crate) fn same_source_run(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            Arc::ptr_eq(&self.source, &other.source)
        }
        #[cfg(not(unix))]
        {
            let _ = other;
            false
        }
    }

    pub(crate) fn is_local_source_authority(&self) -> bool {
        self.source_path_continuity
    }

    #[cfg(not(unix))]
    pub(crate) fn check_source_removal_support_blocking(&self, _path: &RelativePath) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_source_path_blocking(&self, _path: &RelativePath) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn changed_source_read(&self, _path: &RelativePath) -> RootedFsError {
        RootedFsError::UnsupportedPlatform
    }

    #[cfg(not(unix))]
    pub(crate) fn source_input_binding_blocking(&self, _path: &RelativePath) -> Result<[u8; 32]> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn open_source_input_blocking(&self, _path: &RelativePath) -> Result<File> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_source_input_binding_blocking(
        &self,
        _path: &RelativePath,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_source_input_file_blocking(
        &self,
        _path: &RelativePath,
        _file: &File,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn capture_source_file_metadata_blocking(
        &self,
        _path: &RelativePath,
        _expected: EntryIdentity,
        _size: u64,
        _flags: bool,
    ) -> Result<(crate::endpoint::FileMetadata, Option<u32>)> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_metadata_following_blocking(
        &self,
        _path: &RelativePath,
    ) -> Result<crate::endpoint::FileMetadata> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_scan_metadata_blocking(
        &self,
        _path: &RelativePath,
        _follow: bool,
    ) -> Result<crate::endpoint::FileMetadata> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_input_identity_blocking(
        &self,
        _path: &RelativePath,
    ) -> Result<Option<EntryIdentity>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_entry_metadata_blocking(
        &self,
        _path: &RelativePath,
        _request: crate::engine::scan::ScanRequest,
    ) -> Result<crate::engine::domain::Entry> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    pub(crate) fn verify_source_root_path_blocking(&self) -> Result<()> {
        #[cfg(unix)]
        if self.is_source_authority() {
            self.check_source_run()?;
        }
        if self.source_path_continuity {
            if let Err(error) = self.verify_root_path_blocking() {
                #[cfg(unix)]
                self.source
                    .failed
                    .store(source_access::SourceState::ROOT_CHANGED, Ordering::Release);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) fn uses_direct_source_address(&self) -> bool {
        #[cfg(unix)]
        {
            self.direct_source_address
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    #[cfg(unix)]
    pub(crate) fn use_direct_source_address(&mut self) {
        self.direct_source_address = true;
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    #[cfg(not(unix))]
    pub(crate) fn entry_stream(
        &self,
        _request: crate::engine::scan::ScanRequest,
    ) -> crate::engine::reconcile::EntryStream {
        // Compile-only platforms must fail explicitly, never present an empty
        // successful scan that could authorize deletion.
        crate::engine::reconcile::EntryStream::new(futures::stream::once(async {
            Err(Box::new(RootedFsError::UnsupportedPlatform) as crate::engine::reconcile::BoxError)
        }))
    }

    #[cfg(not(unix))]
    pub(crate) fn protected_entry_stream(
        &self,
        request: crate::engine::scan::ScanRequest,
        _filter: crate::filter::FilterEngine,
    ) -> crate::engine::reconcile::EntryStream {
        self.entry_stream(request)
    }

    #[cfg(not(unix))]
    pub(crate) fn selected_entry_stream(
        &self,
        _path: RelativePath,
        request: crate::engine::scan::ScanRequest,
    ) -> crate::engine::reconcile::EntryStream {
        self.entry_stream(request)
    }

    /// Derive external ignore ancestry from the held directory, not a newly
    /// resolved root operand (which may transiently point at another tree).
    pub(crate) fn source_configuration_root_path_blocking(&self) -> Result<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            Ok(std::fs::read_link(format!(
                "/proc/self/fd/{}",
                self.root_fd.as_raw_fd()
            ))?)
        }
        #[cfg(target_os = "macos")]
        {
            let mut path = [0_u8; libc::PATH_MAX as usize];
            // SAFETY: the held directory FD remains live, and F_GETPATH writes
            // at most PATH_MAX bytes including its terminating NUL on success.
            if unsafe { libc::fcntl(self.root_fd.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) }
                < 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            let length = path
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(|| std::io::Error::other("unterminated held-root path"))?;
            Ok(PathBuf::from(OsStr::from_bytes(&path[..length])))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Translate only exact observations already advanced by this root's own
    /// native retirements. No filesystem stat can introduce a new identity here;
    /// callers must still bind the result to their path/held basis observation.
    #[cfg(unix)]
    pub(crate) fn retired_destination_identity_blocking(
        &self,
        scanned: EntryIdentity,
    ) -> Result<EntryIdentity> {
        Ok(self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?
            .resolve(scanned)?)
    }

    #[cfg(not(unix))]
    pub(crate) fn retired_destination_identity_blocking(
        &self,
        scanned: EntryIdentity,
    ) -> Result<EntryIdentity> {
        Ok(scanned)
    }

    /// Revalidate a destination name using only exact own retirement records.
    /// This does not turn the following cross-endpoint unlink into atomic CAS.
    #[cfg(unix)]
    pub(crate) fn verify_retired_destination_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        scanned: EntryIdentity,
    ) -> Result<()> {
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        let expected = lineage.resolve(scanned)?;
        if self.path_identity_blocking(relative)? != Some((kind, expected)) {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn verify_retired_destination_blocking(
        &self,
        _relative: &RelativePath,
        _kind: EntryKind,
        _scanned: EntryIdentity,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Validate a held regular-file observation and its rooted name against only
    /// recorded own retirements. Keep the short check under the same authority
    /// lock as native retirement, without holding it while hashing file bytes.
    #[cfg(unix)]
    pub(crate) fn observed_regular_metadata_blocking(
        &self,
        file: &File,
        relative: &RelativePath,
        scanned: EntryIdentity,
    ) -> Result<std::fs::Metadata> {
        if self.is_source_authority() {
            self.validate_source_input_file_blocking(relative, file)?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File)
                    != Some(scanned)
            {
                return Err(self.changed_source_read(relative));
            }
            #[cfg(test)]
            self.pause_file_observation();
            self.validate_source_input_file_blocking(relative, file)?;
            return Ok(metadata);
        }
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.validate_source_path_blocking(relative)?;
        let expected = lineage.resolve(scanned)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File)
                != Some(expected)
        {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        #[cfg(test)]
        self.pause_file_observation();
        // Compare the name with the same required version, not a fresh FD stat:
        // a foreign edit between the checks must not be adopted as ownership.
        if self.path_identity_blocking(relative)? != Some((EntryKind::File, expected)) {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        Ok(metadata)
    }

    #[cfg(all(test, unix))]
    fn pause_file_observation(&self) {
        let pause = self.file_observation_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause
                .resume
                .recv_timeout(std::time::Duration::from_secs(15));
        }
    }

    /// Use the observation contract of this retained root. SOURCE observations
    /// tolerate link bookkeeping; destination readers retain strict OLD tokens.
    pub(crate) fn source_file_identity_blocking(
        &self,
        file: &File,
    ) -> Result<Option<EntryIdentity>> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        if self.is_source_authority() {
            return Ok(crate::endpoint::source_identity::metadata_identity(
                &metadata,
                EntryKind::File,
            ));
        }
        Ok(crate::endpoint::local_identity::metadata_identity(
            &metadata,
            EntryKind::File,
        ))
    }

    #[cfg(not(unix))]
    pub(crate) fn observed_regular_metadata_blocking(
        &self,
        _file: &File,
        _relative: &RelativePath,
        _scanned: EntryIdentity,
    ) -> Result<std::fs::Metadata> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Open one regular file relative to the pinned root without following any
    /// peer-controlled symlink component.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn open_regular_blocking(&self, relative: &RelativePath) -> Result<File> {
        self.open_regular_path_blocking(relative.as_path())
    }

    /// Observation reads can use already-qualified SOURCE FILE DATA. This
    /// changes neither the no-follow API nor original-name unlink authority.
    pub(crate) fn open_observed_regular_blocking(&self, relative: &RelativePath) -> Result<File> {
        #[cfg(unix)]
        if self.is_source_authority() {
            return self.open_source_following_blocking(relative);
        }
        // Non-Unix keeps open_regular's explicit unsupported-platform result.
        self.open_regular_blocking(relative)
    }

    /// A scanner's active directory starts at this held authority, not a fresh
    /// resolution of the source pathname. Only its one active directory needs
    /// a separate descriptor; traversal continuations remain disk-backed.
    #[cfg(unix)]
    pub(crate) fn clone_root_directory_blocking(&self) -> std::io::Result<File> {
        Ok(self.root_fd.try_clone()?.into())
    }

    #[cfg(not(unix))]
    pub(crate) fn clone_root_directory_blocking(&self) -> std::io::Result<File> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "rooted source scan unsupported",
        ))
    }

    /// Read lean entry metadata through the held root without following links.
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // libc integer widths differ by platform.
    pub(crate) fn file_metadata_blocking(
        &self,
        relative: &RelativePath,
    ) -> Result<crate::endpoint::FileMetadata> {
        self.validate_source_path_blocking(relative)?;
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let stat = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
        self.validate_source_path_blocking(relative)?;
        Self::metadata_from_stat(&stat)
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // libc integer widths differ by platform.
    fn metadata_from_stat(stat: &libc::stat) -> Result<crate::endpoint::FileMetadata> {
        let seconds = stat.st_mtime as i64;
        let nanoseconds = u32::try_from(stat.st_mtime_nsec).map_err(std::io::Error::other)?;
        let duration = std::time::Duration::new(seconds.unsigned_abs(), nanoseconds);
        let modified = if seconds >= 0 {
            std::time::UNIX_EPOCH.checked_add(duration)
        } else {
            // POSIX negative seconds plus positive fractional nanoseconds.
            std::time::UNIX_EPOCH
                .checked_sub(std::time::Duration::from_secs(seconds.unsigned_abs()))
                .and_then(|time| {
                    time.checked_add(std::time::Duration::from_nanos(u64::from(nanoseconds)))
                })
        }
        .ok_or_else(|| std::io::Error::other("entry timestamp out of range"))?;
        Ok(crate::endpoint::FileMetadata {
            size: u64::try_from(stat.st_size).map_err(std::io::Error::other)?,
            modified,
            is_dir: stat.st_mode & libc::S_IFMT == libc::S_IFDIR,
            is_symlink: stat.st_mode & libc::S_IFMT == libc::S_IFLNK,
            mode: stat.st_mode as u32,
        })
    }

    /// Create a same-directory temporary file for one destination beneath the
    /// pinned root. No peer-controlled parent or leaf symlink is followed while
    /// resolving the parent. The returned writer owns that resolved parent until
    /// atomic commit or cleanup.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn begin_staged_file_blocking(&self, relative: &RelativePath) -> Result<RootedStagedFile> {
        self.begin_staged_file_with_expectation_blocking(relative, ExpectedDestination::Unverified)
    }

    /// Begin a staged write while binding destination expectations to the same
    /// held parent descriptor used by commit.
    pub fn begin_staged_file_with_expectation_blocking(
        &self,
        relative: &RelativePath,
        expected: ExpectedDestination,
    ) -> Result<RootedStagedFile> {
        self.begin_staged_path_blocking(relative.as_path(), expected)
    }

    /// Stage a local file, creating missing parent directories only if needed.
    pub(crate) fn begin_local_staged_file_blocking(
        &self,
        relative: &RelativePath,
        expected: ExpectedDestination,
    ) -> Result<RootedStagedFile> {
        #[cfg(unix)]
        {
            Self::create_regular_stage(self.begin_local_namespace_blocking(relative, expected)?)
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, expected);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    #[cfg(unix)]
    fn begin_local_namespace_blocking(
        &self,
        relative: &RelativePath,
        expected: ExpectedDestination,
    ) -> Result<RootedNamespaceTransaction> {
        self.verify_root_path_blocking()?;
        if let Some(parent) = relative.parent() {
            #[cfg(unix)]
            if self.verify_destination_address {
                self.require_writable()?;
                if let namespace::QualifiedDirectory::Open(directory) =
                    self.resolve_local_staging_parent_blocking(parent.as_path())?
                {
                    let path = relative.as_path();
                    let leaf = path.file_name().ok_or(RootedFsError::InvalidRelativePath)?;
                    let transaction = self.begin_namespace_at_blocking(
                        path,
                        expected,
                        StagingOrigin::Created,
                        directory,
                        leaf.to_os_string(),
                    )?;
                    return Ok(transaction);
                }
                // Only a qualified absence or the legacy unsealed case may
                // reach creation. A lost observed parent errors above.
            }
            self.create_directories_blocking(&parent)?;
        }
        self.begin_namespace_blocking(relative.as_path(), expected, StagingOrigin::Created)
    }

    /// Create all missing parent directories beneath this held root.
    #[cfg(unix)]
    pub fn create_directories_blocking(&self, relative: &RelativePath) -> Result<()> {
        self.ensure_directories_blocking(relative.as_path())
    }

    #[cfg(not(unix))]
    pub fn create_directories_blocking(&self, _relative: &RelativePath) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Check that the configured pathname still identifies the held root.
    /// Ordinary `RootedFs` operations stay pinned even if the pathname moves;
    /// adapters using a mixed rooted/path-based surface can use this to reject
    /// a divergent pathname.
    #[cfg(unix)]
    pub fn verify_root_path_blocking(&self) -> Result<()> {
        if self.copied_root_slot.is_some() {
            self.verify_copied_root_slot()?;
        }
        verify_root_path_identity(&self.root_path, self.root_fd.as_raw_fd())
    }

    #[cfg(not(unix))]
    pub fn verify_root_path_blocking(&self) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Namespace binding of a leaf: held parent device/inode plus native name.
    /// Distinct hardlink names have distinct bindings even when their inode is shared.
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // libc device/inode integer types differ by platform.
    pub(crate) fn entry_binding_blocking(&self, relative: &RelativePath) -> Result<[u8; 32]> {
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let stat = stat_fd(parent.as_raw_fd())?;
        let mut binding = blake3::Hasher::new();
        binding.update(b"sy-entry-binding-v1\0");
        binding.update(&(stat.st_dev as u64).to_le_bytes());
        binding.update(&(stat.st_ino as u64).to_le_bytes());
        binding.update(leaf.as_bytes());
        Ok(*binding.finalize().as_bytes())
    }

    #[cfg(not(unix))]
    pub(crate) fn entry_binding_blocking(&self, _relative: &RelativePath) -> Result<[u8; 32]> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Observe the identity of one root-relative entry without following a
    /// peer-controlled leaf symlink. `None` means the path is absent.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    #[cfg(unix)]
    pub fn path_identity_blocking(
        &self,
        relative: &RelativePath,
    ) -> Result<Option<(EntryKind, EntryIdentity)>> {
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let leaf_c = component_cstring(&leaf)?;
        let mut stat = MaybeUninit::<libc::stat>::zeroed();
        let stat_res = unsafe {
            // SAFETY: `parent` is live, `leaf_c` is a live single component, and
            // `stat` points to writable storage for one libc::stat value.
            libc::fstatat(
                parent.as_raw_fd(),
                leaf_c.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if stat_res < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(error.into());
        }
        let stat = unsafe {
            // SAFETY: successful fstatat initialized the stat structure.
            stat.assume_init()
        };
        let file_type = stat.st_mode & libc::S_IFMT;
        let kind = if file_type == libc::S_IFDIR {
            EntryKind::Directory
        } else if file_type == libc::S_IFLNK {
            EntryKind::Symlink
        } else {
            EntryKind::File
        };
        let identity = if self.is_source_authority() {
            crate::endpoint::source_identity::stat_identity(&stat, kind)
        } else {
            crate::endpoint::local_identity::stat_identity(&stat, kind)
        }
        .ok_or_else(|| RootedFsError::DestinationChanged(relative.as_path().to_path_buf()))?;
        Ok(Some((kind, identity)))
    }

    #[cfg(not(unix))]
    pub fn path_identity_blocking(
        &self,
        _relative: &RelativePath,
    ) -> Result<Option<(EntryKind, EntryIdentity)>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// The terminal snapshot is usable only if it still equals the actual
    /// closed input. Names and follow scope have independent qualification.
    #[cfg(unix)]
    pub(crate) fn capture_source_removal_state_blocking(
        &self,
        relative: &RelativePath,
        closed: EntryIdentity,
    ) -> Result<(EntryIdentity, HardlinkSourceState)> {
        let (version, state) = self.source_input_removal_state_blocking(relative)?;
        if version != closed {
            return Err(self.changed_source_read(relative));
        }
        Ok((closed, state))
    }

    #[cfg(not(unix))]
    pub(crate) fn capture_source_removal_state_blocking(
        &self,
        _relative: &RelativePath,
        _closed: EntryIdentity,
    ) -> Result<(EntryIdentity, HardlinkSourceState)> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Validate a name against an authenticated SOURCE-owned unlink snapshot.
    /// This does not adopt a new identity or consult destination retirement.
    #[cfg(unix)]
    pub(crate) fn validate_source_continuation_blocking(
        &self,
        relative: &RelativePath,
        current: &HardlinkSourceState,
    ) -> Result<()> {
        let (member, _) = self.open_source_member_blocking(relative.as_path(), current)?;
        self.verify_parent_binding_blocking(relative.as_path(), &member.parent)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_source_continuation_blocking(
        &self,
        _relative: &RelativePath,
        _current: &HardlinkSourceState,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Only confirmed own SOURCE unlinks advance this drained continuation.
    /// None means no SOURCE continuation is available or required, not a new inode state.
    /// A selected FILE link retires its LINK name, never the captured referent.
    #[cfg(unix)]
    pub(crate) fn remove_source_file_member_blocking(
        &self,
        relative: &RelativePath,
        expected: &HardlinkSourceState,
        _keep_continuation: bool,
    ) -> Result<Option<HardlinkSourceState>> {
        let after_unlink = |source| RootedFsError::SourceUnlinkCommitted {
            path: relative.as_path().to_path_buf(),
            source: Box::new(source),
        };
        self.verify_source_root_path_blocking()?;
        self.validate_source_input_binding_blocking(relative)?;
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let named = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
        if named.st_mode & libc::S_IFMT == libc::S_IFLNK {
            let target = self.open_source_input_blocking(relative)?;
            let link = open_symlink_at(parent.as_raw_fd(), &leaf)?;
            let link_version =
                identity_from_stat(&named).ok_or_else(|| self.changed_source_read(relative))?;
            if identity_from_stat(&stat_fd(link.as_raw_fd())?) != Some(link_version)
                || hardlink_state_from_stat(&stat_fd(target.as_raw_fd())?, relative.as_path())?
                    != *expected
            {
                return Err(self.changed_source_read(relative));
            }
            self.validate_source_input_file_blocking(relative, &target)?;
            self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
            let _permit = self.admit_mutation_blocking()?;
            self.verify_source_root_path_blocking()?;
            self.validate_source_input_file_blocking(relative, &target)?;
            if identity_from_stat(&stat_at_no_follow(parent.as_raw_fd(), &leaf)?)
                != Some(link_version)
                || hardlink_state_from_stat(&stat_fd(target.as_raw_fd())?, relative.as_path())?
                    != *expected
            {
                return Err(self.changed_source_read(relative));
            }
            self.unlink_source_at(&parent, &leaf, relative)?;
            let observed =
                (|| hardlink_state_from_stat(&stat_fd(target.as_raw_fd())?, relative.as_path()))();
            let after = observed.map_err(after_unlink)?;
            if after != *expected {
                return Err(after_unlink(self.changed_source_read(relative)));
            }
            return Ok(Some(after));
        }
        let (member, before) = self.open_source_member_blocking(relative.as_path(), expected)?;
        #[cfg(target_os = "linux")]
        if retirement::witness::has_deferred_unlink_semantics(member.parent.as_raw_fd())? {
            return self.remove_deferred_unlink_source_member(
                relative,
                member,
                expected,
                _keep_continuation,
            );
        }
        self.verify_parent_binding_blocking(relative.as_path(), &member.parent)?;
        let _permit = self.admit_mutation_blocking()?;
        self.verify_source_root_path_blocking()?;
        self.validate_source_input_file_blocking(relative, &member.file)?;
        if hardlink_state_from_stat(&stat_fd(member.file.as_raw_fd())?, relative.as_path())?
            != *expected
        {
            return Err(self.changed_source_read(relative));
        }
        self.unlink_source_at(&member.parent, &member.leaf, relative)?;
        let observed =
            (|| hardlink_state_from_stat(&stat_fd(member.file.as_raw_fd())?, relative.as_path()))();
        let after = observed.map_err(after_unlink)?;
        if !after_own_unlink(before, after) {
            return Err(after_unlink(self.changed_source_read(relative)));
        }
        Ok((after.nlink != 0).then_some(after))
    }

    #[cfg(target_os = "linux")]
    fn remove_deferred_unlink_source_member(
        &self,
        relative: &RelativePath,
        member: SourceMember,
        expected: &HardlinkSourceState,
        keep_continuation: bool,
    ) -> Result<Option<HardlinkSourceState>> {
        let SourceMember { parent, leaf, file } = member;
        let held = stat_fd(file.as_raw_fd())?;
        if hardlink_state_from_stat(&held, relative.as_path())? != *expected {
            return Err(self.changed_source_read(relative));
        }
        let witness = if keep_continuation {
            if expected.nlink <= 1 {
                return Err(RootedFsError::RetirementWitnessUnavailable(
                    relative.as_path().to_path_buf(),
                ));
            }
            Some(retirement::witness::Witness::find(
                self,
                relative.as_path(),
                &parent,
                &held,
            )?)
        } else {
            None
        };
        self.validate_source_input_file_blocking(relative, &file)?;
        // A data open on this mount can delay the very unlink we are
        // verifying. Close it before the final rooted binding and stat checks.
        drop(file);
        let _permit = self.admit_mutation_blocking()?;
        self.verify_source_root_path_blocking()?;
        self.validate_source_input_binding_blocking(relative)?;
        self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
        let named = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
        if !staging::same_observation(&held, &named)
            || if let Some(witness) = &witness {
                !staging::same_observation(&held, &witness.observe()?)
            } else {
                false
            }
        {
            return Err(self.changed_source_read(relative));
        }
        self.unlink_source_at(&parent, &leaf, relative)?;
        // With no later name to authorize, report just the native unlink.
        let Some(witness) = witness else {
            return Ok(None);
        };
        let observed = (|| {
            let after = hardlink_state_from_stat(&witness.observe()?, relative.as_path())?;
            if !after_own_unlink(*expected, after) {
                return Err(self.changed_source_read(relative));
            }
            Ok(Some(after))
        })();
        observed.map_err(|source| RootedFsError::SourceUnlinkCommitted {
            path: relative.as_path().to_path_buf(),
            source: Box::new(source),
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn remove_source_file_member_blocking(
        &self,
        _relative: &RelativePath,
        _expected: &HardlinkSourceState,
        _keep_continuation: bool,
    ) -> Result<Option<HardlinkSourceState>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Create one directory beneath the pinned root without following any
    /// peer-controlled parent symlink. The name must remain absent; existing
    /// entries are refused rather than adopted as our creation. The returned
    /// identity belongs to the held no-follow descriptor opened at creation.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn create_directory_blocking(&self, relative: &RelativePath) -> Result<EntryIdentity> {
        self.create_directory_with_access_blocking(relative, false)
    }

    pub(crate) fn create_directory_with_access_blocking(
        &self,
        relative: &RelativePath,
        private: bool,
    ) -> Result<EntryIdentity> {
        #[cfg(unix)]
        {
            self.create_directory_pinned_blocking(relative, private, None)
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, private);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Link one root-relative path to an existing root-relative regular file
    /// (`-H/--preserve-hardlinks`). The source is verified as a regular file
    /// through its no-follow parent before linking; a symlink source is
    /// refused. The link is staged privately and published through the common
    /// namespace transaction, so replacing a file/symlink is atomic. A directory
    /// destination remains unsupported rather than being recursed into.
    /// Destination parents are created
    /// root-confined, matching copy semantics.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn create_hardlink_blocking(
        &self,
        source: &RelativePath,
        destination: &RelativePath,
    ) -> Result<()> {
        let (_, identity) = self
            .path_identity_blocking(source)?
            .ok_or_else(|| RootedFsError::DestinationChanged(source.as_path().to_path_buf()))?;
        self.publish_hardlink_blocking(
            source,
            destination,
            identity,
            ExpectedDestination::SnapshotAtOpen,
        )
        .map(|_| ())
    }

    /// Observed group work must carry both the owned representative and scanned
    /// destination expectation. SnapshotAtOpen is not authority for such work.
    pub fn publish_hardlink_blocking(
        &self,
        source: &RelativePath,
        destination: &RelativePath,
        expected_source: EntryIdentity,
        expected_destination: ExpectedDestination,
    ) -> Result<PublishedEntryProof> {
        self.create_hardlink_path_blocking(
            source.as_path(),
            destination.as_path(),
            expected_source,
            expected_destination,
        )
    }

    /// Copy one regular file to another root-relative path (`--backup`). The
    /// source is opened with the same no-follow, root-confined resolution as
    /// transfers; the destination is written through staged rename so a
    /// failed copy never exposes a partial backup. Destination parent
    /// directories are created root-confined. The copy preserves the source's
    /// mode and mtime.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn copy_file_blocking(
        &self,
        source: &RelativePath,
        destination: &RelativePath,
        expected_source_identity: EntryIdentity,
    ) -> Result<()> {
        self.copy_file_path_blocking(
            source.as_path(),
            destination.as_path(),
            expected_source_identity,
        )
    }

    /// Local deletion backups may use an operator-selected directory outside
    /// the sync root. Validate and hold the source before creating any backup
    /// directories; the backup itself uses the same staged-copy transaction.
    #[cfg(test)]
    pub(crate) fn backup_file_blocking(
        &self,
        source: &RelativePath,
        destination: &Path,
        expected_source_identity: EntryIdentity,
    ) -> Result<()> {
        self.backup_file_with_root_blocking(source, destination, expected_source_identity, None)
    }

    pub(crate) fn backup_file_with_root_blocking(
        &self,
        source: &RelativePath,
        destination: &Path,
        expected_source_identity: EntryIdentity,
        backup_root: Option<&backup::BackupRoot>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            self.require_writable()?;
            let source = self.bind_copy_source(source.as_path(), expected_source_identity)?;
            let parent = destination
                .parent()
                .ok_or(RootedFsError::InvalidRelativePath)?;
            let leaf = destination
                .file_name()
                .ok_or(RootedFsError::InvalidRelativePath)?;
            if let Ok(relative) = destination.strip_prefix(self.root_path.as_path()) {
                // In-root backups share the held namespace and its admission;
                // reopening a pathname here would lose both authorities.
                return source.copy_to(self, relative);
            }
            let _ = (parent, leaf);
            let backup_root = backup_root
                .ok_or_else(|| RootedFsError::NamespaceUnqualified(destination.to_path_buf()))?;
            let root = backup_root.original_path()?;
            let relative = RelativePath::new(
                destination
                    .strip_prefix(root)
                    .map_err(|_| RootedFsError::InvalidRelativePath)?,
            )
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
            backup_root.copy_blocking(self, source, &relative)
        }
        #[cfg(not(unix))]
        {
            let _ = (source, destination, expected_source_identity, backup_root);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Remove one file-like or directory leaf beneath the pinned root. Parent
    /// components are opened with no-follow semantics and `unlinkat` never
    /// follows the destination leaf.
    ///
    /// Destination expectations may follow only this root's exact own old-inode
    /// retirements. Shared unlinks record their held old observation before
    /// another alias can use the advanced authority; consuming an unshared
    /// regular name creates no cleanup or retirement authority.
    pub(crate) fn remove_destination_blocking(
        &self,
        relative: &RelativePath,
        is_directory: bool,
        expected_identity: Option<EntryIdentity>,
    ) -> Result<RemovalOutcome> {
        #[cfg(unix)]
        {
            self.remove_path_blocking(
                relative.as_path(),
                is_directory,
                RemovalAuthority::Destination(expected_identity),
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, is_directory, expected_identity);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Source unlink requires the exact source observation; destination lineage
    /// cannot relax it. The caller must supply completed destination authority.
    pub(crate) fn remove_source_blocking(
        &self,
        relative: &RelativePath,
        expected_identity: EntryIdentity,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            self.verify_source_root_path_blocking()?;
            match self.remove_path_blocking(
                relative.as_path(),
                false,
                RemovalAuthority::Source(expected_identity),
            )? {
                RemovalOutcome::Removed => Ok(()),
                _ => Err(self.changed_source_read(relative)),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, expected_identity);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    #[cfg(unix)]
    fn open_blocking(root: PathBuf) -> Result<Self> {
        let root_c = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| RootedFsError::PathContainsNul)?;
        // The root is trusted session input. Follow any operator-selected root
        // symlink once, then pin the resulting directory inode by descriptor.
        let fd = unsafe {
            // SAFETY: `root_c` is a live NUL-terminated pathname. `open` only
            // borrows the pointer for the duration of this call.
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let root_fd = unsafe {
            // SAFETY: a successful `open` returned a fresh owned descriptor.
            OwnedFd::from_raw_fd(fd)
        };

        Ok(Self::from_operand_fd(root, root_fd))
    }

    #[cfg(unix)]
    fn from_operand_fd(root: PathBuf, root_fd: OwnedFd) -> Self {
        Self {
            mutation_admission: RootedMutationAdmission::Unrestricted,
            run_admission: None,
            verify_destination_address: false,
            staging_pool: None,
            mount_policy: DestinationMountPolicy::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            unsupported_clone_pairs: Arc::default(),
            source_path_continuity: false,
            direct_source_address: false,
            source: Arc::default(),
            destination_namespace: None,
            destination_mirror: None,
            namespace_qualification_required: false,
            namespace_prefix: PathBuf::new(),
            #[cfg(test)]
            mutation_pause: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, unix))]
            file_observation_pause: Arc::new(std::sync::Mutex::new(None)),
            root_path: Arc::new(root),
            root_fd: Arc::new(root_fd),
            copied_root_slot: None,
            retirement: Arc::new(std::sync::Mutex::new(RetirementLineage::default())),
        }
    }

    #[cfg(not(unix))]
    fn open_blocking(_root: PathBuf) -> Result<Self> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn open_regular_path_blocking(&self, relative: &Path) -> Result<File> {
        self.validate_source_binding_blocking(relative)?;
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let file = open_file_at(parent.as_raw_fd(), &leaf)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(relative.to_path_buf()));
        }
        let path = RelativePath::new(relative.to_path_buf())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        if self.is_source_authority() {
            self.validate_source_input_file_blocking(&path, &file)?;
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open_regular_path_blocking(&self, _relative: &Path) -> Result<File> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn begin_staged_path_blocking(
        &self,
        relative: &Path,
        expected: ExpectedDestination,
    ) -> Result<RootedStagedFile> {
        let namespace =
            self.begin_namespace_blocking(relative, expected, StagingOrigin::Created)?;
        Self::create_regular_stage(namespace)
    }

    #[cfg(unix)]
    fn create_regular_stage(mut namespace: RootedNamespaceTransaction) -> Result<RootedStagedFile> {
        let file = match namespace.create_regular_staging_file_blocking() {
            Ok(file) => file,
            Err(error) => return Err(namespace.abort_after(error)),
        };
        if namespace.parent_is_setgid {
            if let Err(error) = verify_staging_file_group(namespace.parent_fd.as_raw_fd(), &file) {
                return Err(namespace.abort_after(error));
            }
        }
        Ok(RootedStagedFile { file, namespace })
    }

    #[cfg(unix)]
    fn begin_namespace_blocking(
        &self,
        relative: &Path,
        expected: ExpectedDestination,
        origin: StagingOrigin,
    ) -> Result<RootedNamespaceTransaction> {
        // Private scratch may be prepared after cancellation, but never on a
        // pull source. Publication itself must still obtain late admission.
        self.require_writable()?;
        let (parent_fd, destination_name) = self.open_parent_blocking(relative)?;
        self.begin_namespace_at_blocking(relative, expected, origin, parent_fd, destination_name)
    }

    #[cfg(unix)]
    fn begin_namespace_at_blocking(
        &self,
        relative: &Path,
        expected: ExpectedDestination,
        origin: StagingOrigin,
        parent_fd: OwnedFd,
        destination_name: OsString,
    ) -> Result<RootedNamespaceTransaction> {
        let parent_fd = if relative.parent() == Some(Path::new("")) {
            // open_parent already checked this namespace. Its root duplicate
            // pins the same directory as the retained root, so share that pin.
            drop(parent_fd);
            Arc::clone(&self.root_fd)
        } else {
            Arc::new(parent_fd)
        };
        self.begin_namespace_in_parent_blocking(
            relative,
            expected,
            origin,
            parent_fd,
            destination_name,
        )
    }

    #[cfg(unix)]
    fn begin_namespace_in_parent_blocking(
        &self,
        relative: &Path,
        expected: ExpectedDestination,
        origin: StagingOrigin,
        parent_fd: Arc<OwnedFd>,
        destination_name: OsString,
    ) -> Result<RootedNamespaceTransaction> {
        let expected_destination = if matches!(expected, ExpectedDestination::Absent) {
            verify_absent_at(parent_fd.as_raw_fd(), &destination_name, relative)?;
            HeldDestinationExpectation::Absent
        } else if let ExpectedDestination::Unchanged(expected_id) = expected {
            let clean = {
                let lineage = self
                    .retirement
                    .lock()
                    .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                lineage.is_clean()
            };
            if clean {
                let observed = stat_at_optional(parent_fd.as_raw_fd(), &destination_name)?
                    .and_then(|stat| identity_from_stat(&stat));
                if observed == Some(expected_id) {
                    HeldDestinationExpectation::Unchanged(expected_id)
                } else {
                    let mut lineage = self
                        .retirement
                        .lock()
                        .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                    capture_destination_expectation(
                        parent_fd.as_raw_fd(),
                        &destination_name,
                        relative,
                        expected,
                        &mut lineage,
                    )?
                }
            } else {
                let mut lineage = self
                    .retirement
                    .lock()
                    .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                capture_destination_expectation(
                    parent_fd.as_raw_fd(),
                    &destination_name,
                    relative,
                    expected,
                    &mut lineage,
                )?
            }
        } else {
            let mut lineage = self
                .retirement
                .lock()
                .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
            capture_destination_expectation(
                parent_fd.as_raw_fd(),
                &destination_name,
                relative,
                expected,
                &mut lineage,
            )?
        };
        let mount = Self::destination_mount(parent_fd.as_ref())?;
        self.mount_policy
            .validate(mount, &self.root_path.join(relative))?;
        self.mount_policy.validate_name(mount, &destination_name)?;
        let reusable = mount.enforces_private_permissions
            && matches!(expected, ExpectedDestination::Absent)
            && matches!(origin, StagingOrigin::Created);
        let pool = self.staging_pool.as_ref().filter(|_| reusable);
        let allow_shared =
            mount.enforces_private_permissions && matches!(origin, StagingOrigin::Created);
        let checked =
            self.checkout_staging_directory(relative, &parent_fd, pool, allow_shared, mount)?;
        Ok(RootedNamespaceTransaction {
            #[cfg(test)]
            publication_pause: None,
            rooted: self.clone(),
            expected_destination,
            independent_publication: matches!(expected, ExpectedDestination::Absent)
                && matches!(origin, StagingOrigin::Created),
            parent_fd,
            mount,
            batch_parent: None,
            staging_parent_fd: checked.staging_parent_fd,
            staging_dir_fd: checked.staging_dir_fd,
            staging_dir_name: checked.staging_dir_name,
            reuse_staging_directory: checked.reuse_staging_directory,
            shared_staging_directory: checked.shared_staging_directory,
            parent_is_setgid: checked.parent_is_setgid,
            temp_name: checked.temp_name,
            destination_name,
            destination_path: relative.to_path_buf(),
            retired_destination: None,
            staged: None,
            cleanup_owned: None,
            sealed: None,
            strict_cleanup: false,
            group_links: None,
            group_private_link: None,
            backup_address: false,
            disposition: NamespaceDisposition::Owned,
        })
    }

    #[cfg(not(unix))]
    fn begin_staged_path_blocking(
        &self,
        _relative: &Path,
        _expected: ExpectedDestination,
    ) -> Result<RootedStagedFile> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn create_hardlink_path_blocking(
        &self,
        source: &Path,
        destination: &Path,
        expected_source: EntryIdentity,
        expected_destination: ExpectedDestination,
    ) -> Result<PublishedEntryProof> {
        self.require_writable()?;
        let (source_parent, source_leaf) = self.open_parent_blocking(source)?;
        let source_file = open_file_at(source_parent.as_raw_fd(), &source_leaf)?;
        if !source_file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(source.to_path_buf()));
        }
        if let Some(parent) = destination.parent() {
            self.ensure_directories_blocking(parent)?;
        }
        let initial = stat_fd(source_file.as_raw_fd())?;
        if identity_from_stat(&initial) != Some(expected_source) {
            return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
        }
        let before = hardlink_state_from_stat(&initial, source)?;
        let mut namespace = self.begin_namespace_blocking(
            destination,
            expected_destination,
            StagingOrigin::VisibleAlias,
        )?;
        namespace.verify_expected_destination()?;
        if let Some(dest) =
            stat_at_optional(namespace.parent_fd.as_raw_fd(), &namespace.destination_name)?
        {
            if dest.st_mode & libc::S_IFMT == libc::S_IFDIR {
                return Err(RootedFsError::EntryKindMismatch {
                    path: destination.to_path_buf(),
                    expected: EntryKind::File,
                });
            }
            let source_stat = stat_fd(source_file.as_raw_fd())?;
            // An existing group member already has the required topology.
            // Do not invalidate its captured ctime by staging another link.
            if dest.st_dev == source_stat.st_dev && dest.st_ino == source_stat.st_ino {
                namespace.abort()?;
                let proof = PublishedEntryProof {
                    path: RelativePath::new(destination.to_path_buf())
                        .map_err(|_| RootedFsError::InvalidRelativePath)?,
                    kind: EntryKind::File,
                    identity: expected_source,
                };
                proof.revalidate_blocking(self)?;
                return Ok(proof);
            }
        }
        let mut prepare = || -> Result<VerifiedObservation> {
            self.verify_parent_binding_blocking(source, &source_parent)?;
            let held = stat_fd(source_file.as_raw_fd())?;
            let named = stat_at_optional(source_parent.as_raw_fd(), &source_leaf)?
                .ok_or_else(|| RootedFsError::DestinationChanged(source.to_path_buf()))?;
            if identity_from_stat(&held) != Some(expected_source)
                || identity_from_stat(&named) != Some(expected_source)
            {
                return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
            }
            // Even a private hardlink changes the visible source inode's nlink
            // and ctime. Admit that syscall separately; it does not authorize
            // the later destination publication after cancellation.
            {
                let _permit = self.admit_mutation_blocking()?;
                link_at(
                    source_parent.as_raw_fd(),
                    &source_leaf,
                    namespace.staging_dir_fd.as_raw_fd(),
                    &namespace.temp_name,
                )?;
            }
            namespace.register_staging(&source_file)?;
            let staged =
                stat_at_optional(namespace.staging_dir_fd.as_raw_fd(), &namespace.temp_name)?
                    .ok_or_else(|| RootedFsError::DestinationChanged(source.to_path_buf()))?;
            if staged.st_dev != held.st_dev || staged.st_ino != held.st_ino {
                return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
            }
            let prepared = stat_fd(source_file.as_raw_fd())?;
            let after = hardlink_state_from_stat(&prepared, source)?;
            if !after_own_link(before, after)
                || !staging::same_preserved_state(&initial, &prepared)
                || !staging::same_observation(&staged, &prepared)
            {
                return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
            }
            namespace.sealed = Some(VerifiedObservation { stat: prepared });
            self.verify_parent_binding_blocking(source, &source_parent)?;
            Ok(VerifiedObservation { stat: prepared })
        };
        let prepared = match prepare() {
            Ok(observation) => observation,
            Err(error) => return Err(namespace.abort_after(error)),
        };
        let observed = namespace.commit_checked(|| {
            self.verify_parent_binding_blocking(source, &source_parent)?;
            let held = stat_fd(source_file.as_raw_fd())?;
            let named = stat_at_optional(source_parent.as_raw_fd(), &source_leaf)?;
            if !staging::same_observation(&prepared.stat, &held)
                || !named
                    .as_ref()
                    .is_some_and(|named| staging::same_observation(&prepared.stat, named))
            {
                return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
            }
            Ok(())
        })?;
        let finalize = || {
            let final_stat = stat_fd(source_file.as_raw_fd())?;
            let after = hardlink_state_from_stat(&final_stat, source)?;
            if !after_own_link(before, after)
                || !staging::same_observation(&observed.stat, &final_stat)
            {
                return Err(RootedFsError::DestinationChanged(source.to_path_buf()));
            }
            let proof = PublishedEntryProof {
                path: RelativePath::new(destination.to_path_buf())
                    .map_err(|_| RootedFsError::InvalidRelativePath)?,
                kind: EntryKind::File,
                identity: identity_from_stat(&observed.stat)
                    .ok_or_else(|| RootedFsError::DestinationChanged(destination.to_path_buf()))?,
            };
            proof.revalidate_blocking(self)?;
            Ok(proof)
        };
        finalize().map_err(|error| RootedFsError::CommittedFinalizationFailed {
            path: destination.to_path_buf(),
            reason: error.to_string(),
        })
    }

    #[cfg(not(unix))]
    fn create_hardlink_path_blocking(
        &self,
        _source: &Path,
        _destination: &Path,
        _expected_source: EntryIdentity,
        _expected_destination: ExpectedDestination,
    ) -> Result<PublishedEntryProof> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    pub(crate) fn capture_old_file_blocking(
        &self,
        relative: &RelativePath,
        expected: EntryIdentity,
    ) -> Result<RootedOldFile> {
        self.verify_root_path_blocking()?;
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let file = open_file_at(parent.as_raw_fd(), &leaf)?;
        let stat = stat_fd(file.as_raw_fd())?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || identity_from_stat(&stat) != Some(expected)
            || stat_at_optional(parent.as_raw_fd(), &leaf)?
                .and_then(|named| identity_from_stat(&named))
                != Some(expected)
        {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        let old = RootedOldFile { parent, file };
        self.validate_old_file_parent_blocking(relative, &old)?;
        Ok(old)
    }

    #[cfg(not(unix))]
    pub(crate) fn capture_old_file_blocking(
        &self,
        _relative: &RelativePath,
        _expected: EntryIdentity,
    ) -> Result<RootedOldFile> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    pub(crate) fn validate_old_file_parent_blocking(
        &self,
        relative: &RelativePath,
        old: &RootedOldFile,
    ) -> Result<()> {
        self.verify_root_path_blocking()?;
        self.verify_parent_binding_blocking(relative.as_path(), &old.parent)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_old_file_parent_blocking(
        &self,
        _relative: &RelativePath,
        _old: &RootedOldFile,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn open_source_member_blocking(
        &self,
        relative: &Path,
        expected: &HardlinkSourceState,
    ) -> Result<(SourceMember, HardlinkSourceState)> {
        if self.is_source_authority() {
            let path = RelativePath::new(relative.to_path_buf())
                .map_err(|_| RootedFsError::InvalidRelativePath)?;
            self.validate_source_input_binding_blocking(&path)?;
        }
        let changed = || RootedFsError::DestinationChanged(relative.to_path_buf());
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let file = open_file_at(parent.as_raw_fd(), &leaf)?;
        let state = hardlink_state_from_stat(&stat_fd(file.as_raw_fd())?, relative)?;
        let named = stat_at_optional(parent.as_raw_fd(), &leaf)?
            .ok_or_else(changed)
            .and_then(|stat| hardlink_state_from_stat(&stat, relative))?;
        if named != state || &state != expected {
            return Err(changed());
        }
        Ok((SourceMember { parent, leaf, file }, state))
    }

    #[cfg(unix)]
    fn bind_copy_source<'a>(
        &'a self,
        source: &'a Path,
        expected: EntryIdentity,
    ) -> Result<RootedCopySource<'a>> {
        let (parent, leaf) = self.open_parent_blocking(source)?;
        // A raced FIFO must not block the backup worker before type validation.
        let file = open_file_at(parent.as_raw_fd(), &leaf)?;
        if !file.metadata()?.is_file() {
            return Err(RootedFsError::NotRegularFile(source.to_path_buf()));
        }
        let binding = RootedCopySource {
            rooted: self,
            path: source,
            parent,
            leaf,
            file,
            expected,
        };
        binding.verify()?;
        Ok(binding)
    }

    #[cfg(unix)]
    fn copy_file_path_blocking(
        &self,
        source: &Path,
        destination: &Path,
        expected: EntryIdentity,
    ) -> Result<()> {
        self.require_writable()?;
        self.bind_copy_source(source, expected)?
            .copy_to(self, destination)
    }

    #[cfg(not(unix))]
    fn copy_file_path_blocking(
        &self,
        _source: &Path,
        _destination: &Path,
        _expected: EntryIdentity,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Create each missing ancestor directory of `relative` beneath the
    /// pinned root without following symlink components. Existing real
    /// directories are accepted; other leaf kinds are errors.
    #[cfg(unix)]
    fn ensure_directories_blocking(&self, relative: &Path) -> Result<()> {
        self.ensure_directories_checked(relative, None)
    }

    #[cfg(unix)]
    fn ensure_directories_checked(
        &self,
        relative: &Path,
        backup_address: Option<&Path>,
    ) -> Result<()> {
        self.require_writable()?;
        let gate = self.namespace_creation_gate()?;
        let _creation = gate
            .as_ref()
            .map(|gate| gate.write())
            .transpose()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        // A confirmed owned mkdir advances the catalogue before another backup
        // may validate that prediction; never observe our own in-progress mkdir
        // as a foreign winner.
        if let Some(address) = backup_address {
            self.verify_backup_address_blocking(address)?;
        }
        let mut current_fd = self.root_fd.try_clone()?;
        let mut prefix = PathBuf::new();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            prefix.push(name);
            let predicted = self.namespace_predicts_absent(&prefix, current_fd.as_raw_fd())?;
            current_fd = match open_dir_at(current_fd.as_raw_fd(), name) {
                Ok(_) if predicted => return Err(RootedFsError::DestinationChanged(prefix)),
                Ok(fd) => fd,
                Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
                    let name_c = component_cstring(name)?;
                    self.verify_parent_binding_blocking(&prefix, &current_fd)?;
                    if let Some(address) = backup_address {
                        self.verify_backup_address_blocking(address)?;
                    }
                    let _permit = self.admit_mutation_blocking()?;
                    if let Some(address) = backup_address {
                        self.verify_backup_address_blocking(address)?;
                    }
                    let result = unsafe {
                        // SAFETY: `current_fd` remains open and `name_c` is a
                        // live single component. mkdirat creates only beneath
                        // the already-resolved parent.
                        libc::mkdirat(current_fd.as_raw_fd(), name_c.as_ptr(), 0o777)
                    };
                    if result != 0 {
                        let error = std::io::Error::last_os_error();
                        // Never adopt a concurrent mkdir winner as our child.
                        return Err(error.into());
                    }
                    let child = open_dir_at(current_fd.as_raw_fd(), name)?;
                    self.advance_namespace_directory(
                        &prefix,
                        current_fd.as_raw_fd(),
                        child.as_raw_fd(),
                    )?;
                    child
                }
                Err(error) => return Err(error),
            };
            self.verify_namespace_directory(&prefix, current_fd.as_raw_fd())?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn create_directory_pinned_blocking(
        &self,
        path: &RelativePath,
        private: bool,
        pins: Option<&dir_pins::DirPinCache>,
    ) -> Result<EntryIdentity> {
        self.require_writable()?;
        // Other callers can overlap backup-directory acquisition, which still
        // uses the catalogue gate. Local directory prep runs before that work.
        let gate = if pins.is_none() {
            self.namespace_creation_gate()?
        } else {
            None
        };
        let relative = path.as_path();
        let parent_path = relative
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        // A predicted parent may be in the middle of its own mkdir. Wait
        // exclusively in that case; independent observed parents can proceed.
        let shared = gate.is_some() && self.mkdir_parent_is_observed(parent_path)?;
        let _shared = gate
            .as_ref()
            .filter(|_| shared)
            .map(|gate| gate.read())
            .transpose()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        let _exclusive = gate
            .as_ref()
            .filter(|_| !shared)
            .map(|gate| gate.write())
            .transpose()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        self.with_directory_parent(path, pins, |parent, leaf| {
            let leaf_c = component_cstring(leaf)?;
            let _creation = dir_pins::creation_lock(parent.raw())?;
            parent.verify(self, relative)?;
            let catalogue = parent.catalogue_at(self, path);
            catalogue.namespace_predicts_absent(Path::new(leaf), parent.raw())?;
            let _permit = self.admit_mutation_blocking()?;
            parent.verify(self, relative)?;
            if private {
                // Clear inherited ACLs while the directory is still empty. No
                // child operation is admitted before this receipt reaches the engine.
                let directory = create_private_destination_dir_at(self, parent.raw(), leaf)?;
                parent.verify(self, relative)?;
                let opened = identity_from_stat(&stat_fd(directory.as_raw_fd())?)
                    .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
                if identity_from_stat(&stat_at_no_follow(parent.raw(), leaf)?) != Some(opened) {
                    return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
                }
                catalogue.advance_namespace_directory(
                    Path::new(leaf),
                    parent.raw(),
                    directory.as_raw_fd(),
                )?;
                return Ok(opened);
            }
            let result = unsafe {
                // SAFETY: `parent` remains open and `leaf_c` is a live single
                // component. mkdirat creates only beneath the already-resolved
                // parent; the process umask applies to the requested default mode.
                libc::mkdirat(parent.raw(), leaf_c.as_ptr(), 0o777)
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let created = stat_at_optional(parent.raw(), leaf)?
                .and_then(|stat| identity_from_stat(&stat))
                .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
            let directory = open_dir_at(parent.raw(), leaf)?;
            let opened = identity_from_stat(&stat_fd(directory.as_raw_fd())?)
                .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
            if opened != created {
                return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
            }
            parent.verify(self, relative)?;
            catalogue.advance_namespace_directory(
                Path::new(leaf),
                parent.raw(),
                directory.as_raw_fd(),
            )?;
            Ok(opened)
        })
    }

    #[cfg(unix)]
    fn remove_path_blocking(
        &self,
        relative: &Path,
        is_directory: bool,
        authority: RemovalAuthority,
    ) -> Result<RemovalOutcome> {
        self.require_writable()?;
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.remove_path_with_lineage(relative, is_directory, authority, &mut lineage, || {
            self.admit_validated_observation_blocking(None)
        })
    }

    // Owned retired-tree cleanup already holds the namespace transaction's
    // lineage lock and publication permit. Reuse the same checks/effects without
    // reacquiring that mutex or opening a second cancellation admission window.
    // SOURCE exclusion is still checked for every child effect, even when the
    // enclosing transaction already owns the native publication permits.
    #[cfg(unix)]
    fn remove_path_with_lineage<'a>(
        &self,
        relative: &Path,
        is_directory: bool,
        authority: RemovalAuthority,
        lineage: &mut RetirementLineage,
        admit: impl FnOnce() -> Result<[Option<PublicationPermit<'a>>; 3]>,
    ) -> Result<RemovalOutcome> {
        let changed_source = || RootedFsError::SourceBindingChanged(relative.to_path_buf());
        let expected_identity = match authority {
            RemovalAuthority::Source(expected) => Some(expected),
            RemovalAuthority::Destination(expected) => expected
                .map(|identity| lineage.resolve(identity))
                .transpose()?,
        };
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let hint = |error| {
            if matches!(authority, RemovalAuthority::Destination(_)) {
                backup::appledouble_conflict(relative, error, || Self::destination_mount(&parent))
            } else {
                error
            }
        };
        let changed_destination =
            || hint(RootedFsError::DestinationChanged(relative.to_path_buf()));
        let leaf_c = component_cstring(&leaf)?;
        let mut stat = MaybeUninit::<libc::stat>::zeroed();
        let stat_res = unsafe {
            // SAFETY: `parent` is live, `leaf_c` is a live single component, and
            // `stat` points to writable storage for one libc::stat value.
            libc::fstatat(
                parent.as_raw_fd(),
                leaf_c.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if stat_res < 0 {
            let error = std::io::Error::last_os_error();
            // A vanished destination is idempotent success. A vanished
            // source was not retired by this operation.
            if error.raw_os_error() == Some(libc::ENOENT) {
                return if matches!(authority, RemovalAuthority::Source(_)) {
                    Err(changed_source())
                } else {
                    Ok(RemovalOutcome::AlreadyAbsent)
                };
            }
            return Err(error.into());
        }
        let stat = unsafe {
            // SAFETY: successful fstatat initialized the stat structure.
            stat.assume_init()
        };

        let file_type = stat.st_mode & libc::S_IFMT;
        let actual_is_dir = file_type == libc::S_IFDIR;
        if is_directory != actual_is_dir {
            return Err(changed_destination());
        }

        if let Some(expected) = expected_identity {
            let kind = if actual_is_dir {
                EntryKind::Directory
            } else if file_type == libc::S_IFLNK {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let actual_identity = match authority {
                RemovalAuthority::Source(_) if self.is_source_authority() => {
                    crate::endpoint::source_identity::stat_identity(&stat, kind)
                }
                _ => crate::endpoint::local_identity::stat_identity(&stat, kind),
            }
            .ok_or_else(changed_destination)?;
            if actual_identity != expected {
                return Err(changed_destination());
            }
        }

        self.verify_parent_binding_blocking(relative, &parent)?;
        let mut retired = match authority {
            RemovalAuthority::Source(_) => None,
            RemovalAuthority::Destination(expected) => OldDestinationObservation::capture(
                self,
                &parent,
                &leaf,
                relative,
                expected.map_or(
                    HeldDestinationExpectation::Unverified,
                    HeldDestinationExpectation::Unchanged,
                ),
                lineage,
                RetirementStep::Unlink,
            )
            .map_err(hint)?,
        };

        let _permit = admit()?;
        if let Some(old) = &retired {
            self.verify_parent_binding_blocking(relative, &parent)?;
            let named =
                stat_at_optional(parent.as_raw_fd(), &leaf)?.ok_or_else(changed_destination)?;
            old.verify(&named, relative).map_err(hint)?;
        }
        if matches!(authority, RemovalAuthority::Source(_)) {
            self.verify_source_root_path_blocking()?;
            self.verify_parent_binding_blocking(relative, &parent)?;
            let named = stat_at_optional(parent.as_raw_fd(), &leaf)?.ok_or_else(changed_source)?;
            if !staging::same_observation(&stat, &named) {
                return Err(changed_source());
            }
        }
        let mount = Self::destination_mount(&parent)?;
        match self.classify_namespace_result(
            mount,
            relative,
            "unlink",
            unlink_at(parent.as_raw_fd(), &leaf, is_directory),
        ) {
            Ok(()) => {
                if let Some(retired) = &mut retired {
                    retired
                        .record(lineage, RetirementStep::Unlink, relative)
                        .map_err(|error| RootedFsError::DeletionCommittedFinalizationFailed {
                            path: relative.to_path_buf(),
                            reason: error.to_string(),
                        })?;
                }
                Ok(RemovalOutcome::Removed)
            }
            Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
                if matches!(authority, RemovalAuthority::Source(_)) {
                    Err(changed_source())
                } else {
                    Ok(RemovalOutcome::AlreadyAbsent)
                }
            }
            // Report what the syscall observed without recursing. The engine
            // owns planned retention (including backup outputs); an unprotected
            // nonempty candidate is an error, not successful mirror deletion.
            Err(RootedFsError::Io(error))
                if is_directory
                    && (error.raw_os_error() == Some(libc::ENOTEMPTY)
                        || error.raw_os_error() == Some(libc::EEXIST)) =>
            {
                Ok(RemovalOutcome::RetainedNonempty)
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(unix)]
    fn classify_namespace_error(
        &self,
        mount: crate::fs_util::namespace::MountCapabilities,
        path: &Path,
        operation: &'static str,
        error: RootedFsError,
    ) -> RootedFsError {
        match error {
            RootedFsError::Io(source) if mount.ambiguous_mutation(&source) => {
                self.uncertain_namespace_mutation(path, operation, source)
            }
            other => other,
        }
    }

    #[cfg(unix)]
    fn uncertain_namespace_mutation(
        &self,
        path: &Path,
        operation: &'static str,
        source: std::io::Error,
    ) -> RootedFsError {
        if let Some(admission) = &self.run_admission {
            admission.close();
        }
        if let Some(admission) = self.mutation_admission() {
            admission.close();
        }
        RootedFsError::NamespaceMutationUncertain {
            operation,
            path: self.root_path.join(path),
            source,
        }
    }

    #[cfg(unix)]
    fn classify_namespace_result<T>(
        &self,
        mount: crate::fs_util::namespace::MountCapabilities,
        path: &Path,
        operation: &'static str,
        result: Result<T>,
    ) -> Result<T> {
        result.map_err(|error| self.classify_namespace_error(mount, path, operation, error))
    }

    #[cfg(unix)]
    fn unlink_source_at(&self, parent: &OwnedFd, leaf: &OsStr, path: &RelativePath) -> Result<()> {
        let mount = Self::destination_mount(parent)?;
        self.classify_namespace_result(
            mount,
            path.as_path(),
            "unlink source",
            unlink_at(parent.as_raw_fd(), leaf, false),
        )
    }

    #[cfg(unix)]
    fn verify_parent_binding_blocking(&self, relative: &Path, held: &OwnedFd) -> Result<()> {
        let parent = relative
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        if self.verify_qualified_namespace_directory(parent, held.as_raw_fd())? {
            return Ok(());
        }
        let (current, _) = self.open_parent_blocking(relative)?;
        let current = stat_fd(current.as_raw_fd())?;
        let held = stat_fd(held.as_raw_fd())?;
        if held.st_dev != current.st_dev || held.st_ino != current.st_ino {
            return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn open_parent_blocking(&self, relative: &Path) -> Result<(OwnedFd, OsString)> {
        let parent = relative
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        let Some(Component::Normal(leaf)) = relative.components().next_back() else {
            return Err(RootedFsError::InvalidRelativePath);
        };
        if let Some(directory) = self.open_qualified_namespace_directory(parent)? {
            return Ok((directory, leaf.to_os_string()));
        }

        let mut current_fd = self.root_fd.try_clone()?;
        for component in parent.components() {
            let Component::Normal(name) = component else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            current_fd = open_dir_at(current_fd.as_raw_fd(), name)?;
        }
        Ok((current_fd, leaf.to_os_string()))
    }
}

#[cfg(unix)]
fn capture_destination_expectation(
    parent: RawFd,
    component: &OsStr,
    relative: &Path,
    expected: ExpectedDestination,
    lineage: &mut RetirementLineage,
) -> Result<HeldDestinationExpectation> {
    if matches!(expected, ExpectedDestination::Unverified) {
        return Ok(HeldDestinationExpectation::Unverified);
    }
    let observed = stat_at_optional(parent, component)?;
    let observed_identity = observed.as_ref().and_then(identity_from_stat);
    let changed = || RootedFsError::DestinationChanged(relative.to_path_buf());

    match expected {
        ExpectedDestination::Absent if observed.is_none() => Ok(HeldDestinationExpectation::Absent),
        ExpectedDestination::Absent => Err(changed()),
        ExpectedDestination::Unchanged(expected)
            if observed_identity == Some(lineage.resolve(expected)?) =>
        {
            Ok(HeldDestinationExpectation::Unchanged(expected))
        }
        ExpectedDestination::Unchanged(_) => Err(changed()),
        ExpectedDestination::SnapshotAtOpen => match observed {
            None => Ok(HeldDestinationExpectation::Absent),
            Some(_) => observed_identity
                .map(HeldDestinationExpectation::Unchanged)
                .ok_or_else(changed),
        },
        ExpectedDestination::Unverified => Ok(HeldDestinationExpectation::Unverified),
    }
}

#[cfg(unix)]
fn verify_absent_at(parent: RawFd, component: &OsStr, path: &Path) -> Result<()> {
    if stat_at_optional(parent, component)?.is_none() {
        Ok(())
    } else {
        Err(RootedFsError::DestinationChanged(path.to_path_buf()))
    }
}

#[cfg(unix)]
fn identity_from_stat(metadata: &libc::stat) -> Option<EntryIdentity> {
    let kind = match metadata.st_mode & libc::S_IFMT {
        libc::S_IFDIR => EntryKind::Directory,
        libc::S_IFLNK => EntryKind::Symlink,
        _ => EntryKind::File,
    };
    crate::endpoint::local_identity::stat_identity(metadata, kind)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn hardlink_state_from_stat(metadata: &libc::stat, path: &Path) -> Result<HardlinkSourceState> {
    if metadata.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(RootedFsError::NotRegularFile(path.to_path_buf()));
    }
    Ok(HardlinkSourceState {
        dev: metadata.st_dev as u64,
        ino: metadata.st_ino as u64,
        size: u64::try_from(metadata.st_size)
            .map_err(|_| RootedFsError::DestinationChanged(path.to_path_buf()))?,
        mode: metadata.st_mode as u32,
        mtime: metadata.st_mtime as i64,
        mtime_nsec: metadata.st_mtime_nsec as i64,
        ctime: metadata.st_ctime as i64,
        ctime_nsec: metadata.st_ctime_nsec as i64,
        nlink: metadata.st_nlink as u64,
        uid: metadata.st_uid as u32,
        gid: metadata.st_gid as u32,
        #[cfg(target_os = "macos")]
        flags: metadata.st_flags,
        #[cfg(not(target_os = "macos"))]
        flags: 0,
    })
}

#[cfg(unix)]
fn same_hardlink_preserved_state(before: HardlinkSourceState, after: HardlinkSourceState) -> bool {
    // An owned namespace effect may advance ctime/nlink, never ownership,
    // bytes, permissions, timestamps, or cheap native stat flags.
    HardlinkSourceState {
        ctime: after.ctime,
        ctime_nsec: after.ctime_nsec,
        nlink: after.nlink,
        ..before
    } == after
}

#[cfg(unix)]
fn after_own_link(before: HardlinkSourceState, after: HardlinkSourceState) -> bool {
    same_hardlink_preserved_state(before, after) && before.nlink.checked_add(1) == Some(after.nlink)
}

#[cfg(unix)]
fn after_own_unlink(before: HardlinkSourceState, after: HardlinkSourceState) -> bool {
    same_hardlink_preserved_state(before, after) && before.nlink.checked_sub(1) == Some(after.nlink)
}

#[cfg(unix)]
fn verify_root_path_identity(path: &Path, fd: RawFd) -> Result<()> {
    let held = stat_fd(fd)?;
    verify_root_path_identity_values(path, held.st_dev, held.st_ino)
}

#[cfg(unix)]
fn verify_root_path_identity_values(
    path: &Path,
    device: libc::dev_t,
    inode: libc::ino_t,
) -> Result<()> {
    let path_c =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| RootedFsError::PathContainsNul)?;
    let mut metadata = MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe {
        // SAFETY: `path_c` is a live NUL-terminated path and `metadata` is
        // writable storage for one complete libc::stat value.
        libc::stat(path_c.as_ptr(), metadata.as_mut_ptr())
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Err(RootedFsError::RootChanged(path.to_path_buf()));
        }
        return Err(error.into());
    }
    let metadata = unsafe {
        // SAFETY: reserved fields were zeroed; stat initialized the result fields.
        metadata.assume_init()
    };
    if metadata.st_dev == device && metadata.st_ino == inode {
        Ok(())
    } else {
        Err(RootedFsError::RootChanged(path.to_path_buf()))
    }
}

/// Alias an already-open leaf as a `/proc/self/fd/N` path.
///
/// Linux resolves this magic link to the open file description for
/// `acl_get_file`/`acl_set_file`, which lets exacl operate on the held
/// no-follow descriptor without any path-based lookup. The caller must keep
/// `file` alive for the whole exacl call.
#[cfg(all(target_os = "linux", feature = "acl"))]
fn fd_alias_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn apply_bsd_flags_fd(file: &File, flags: u32) -> Result<bool> {
    if stat_fd(file.as_raw_fd())?.st_flags == flags {
        return Ok(false);
    }
    // SAFETY: file is a live held descriptor; no namespace lookup redirects flags.
    if unsafe { libc::fchflags(file.as_raw_fd(), flags) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(true)
}

// A destination inode can alias any source entry, including excluded ones.
// Checking just the matched pair is insufficient. Refuse shared regular-file
// writes until group-aware staging can preserve both bytes and hardlink topology.
// Like identity checks, this does not provide CAS against concurrent link creation.
#[cfg(unix)]
fn require_exclusive_file_metadata(file: &File, relative: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.nlink() > 1 {
        return Err(RootedFsError::SharedFileMetadata {
            path: relative.to_path_buf(),
            links: metadata.nlink(),
        });
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
